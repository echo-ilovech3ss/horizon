//! Explicit `layout(offset = N)` qualifiers on buffer-block members (GLSL 4.60, 4.4.5).
//!
//! Naga's GLSL frontend rejects any `layout(...)` qualifier inside a block body. This pass
//! computes each member's byte offset under `std430` or `std140` (matching naga's
//! `front/glsl/offset.rs`), strips the member's `layout(...)` qualifier, and inserts `hz_pad_*`
//! padding members so every following member stays at the requested byte offset. Invalid,
//! misaligned, overlapping, or unresolvable offsets are rejected with the member's file and line.
//! No newline is added or removed, so later diagnostics still map back to the pack's source.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use super::scan::{is_ident, significant};
use super::{Error, collect_int_consts, eval_int_const};
use crate::Preprocessed;
use crate::macros::lex;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockLayout {
    Std430,
    Std140,
}

#[derive(Clone, Copy)]
struct MemberLayout {
    align: u32,
    size: u32,
}

/// A parsed struct definition's member token spans (each without its trailing `;`).
struct StructDef {
    members: Vec<(usize, usize)>,
}

/// `pp` with `layout(offset = N)` on buffer/uniform block members lowered to padding, plus any
/// errors found while validating or computing the offsets.
pub(super) fn rewrite(pp: &Preprocessed) -> (Option<Preprocessed>, Vec<Error>) {
    if !pp.code.contains("offset") || (!pp.code.contains("buffer") && !pp.code.contains("uniform"))
    {
        return (None, Vec::new());
    }
    let tokens = lex(&pp.code);
    let next = |i: usize| (i + 1..tokens.len()).find(|&j| significant(tokens[j]));
    let matching = |open: usize| -> Option<usize> {
        let (up, down) = match tokens[open] {
            "{" => ("{", "}"),
            "[" => ("[", "]"),
            _ => ("(", ")"),
        };
        let mut depth = 0usize;
        for (j, &t) in tokens.iter().enumerate().skip(open) {
            if t == up {
                depth += 1;
            } else if t == down {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
        }
        None
    };
    let line_of = |at: usize, message: String| -> Error {
        let line: usize = tokens[..at.min(tokens.len())]
            .iter()
            .map(|t| t.matches('\n').count())
            .sum();
        let o = pp.lines.get(line).copied().unwrap_or_default();
        Error {
            file: pp.files.get(o.file as usize).cloned().unwrap_or_default(),
            line: o.line,
            message,
        }
    };

    let mut errors = Vec::new();
    let mut before: BTreeMap<usize, String> = BTreeMap::new();
    let mut blanked: Vec<std::ops::RangeInclusive<usize>> = Vec::new();
    let mut changed = false;
    let mut pad_counter = 0usize;
    let used_names: BTreeSet<&str> = tokens.iter().copied().filter(|t| is_ident(t)).collect();

    // Global struct definitions seen so far, keyed by name.
    let mut structs: BTreeMap<&str, StructDef> = BTreeMap::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i];
        if t == "{" {
            depth += 1;
            i += 1;
            continue;
        }
        if t == "}" {
            depth = depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if depth != 0 {
            i += 1;
            continue;
        }
        // Track global `struct Name { ... }` definitions for computing block member layouts.
        if t == "struct"
            && let Some(name_at) = next(i)
            && is_ident(tokens[name_at])
            && let Some(open) = next(name_at).filter(|&j| tokens[j] == "{")
            && let Some(close) = matching(open)
        {
            let members = split_statements(&tokens, open + 1, close);
            structs.insert(tokens[name_at], StructDef { members });
            i = close + 1;
            continue;
        }
        if t != "buffer" && t != "uniform" {
            i += 1;
            continue;
        }
        let Some(open) = (i + 1..tokens.len())
            .take_while(|&j| !matches!(tokens[j], ";" | "(" | "}" | "="))
            .find(|&j| tokens[j] == "{")
        else {
            i += 1;
            continue;
        };
        let Some(close) = matching(open) else {
            i += 1;
            continue;
        };
        let members = split_statements(&tokens, open + 1, close);
        // Fast skip if no member in this block contains a `layout(...)` qualifier with `offset`.
        let has_offset = members.iter().any(|&(s, e)| {
            (s..e).any(|j| tokens[j] == "layout") && (s..e).any(|j| tokens[j] == "offset")
        });
        if !has_offset {
            i = close + 1;
            continue;
        }

        let block_start = (0..i)
            .rev()
            .find(|&j| matches!(tokens[j], ";" | "}"))
            .map_or(0, |j| j + 1);
        let layout = if tokens[block_start..i].contains(&"std140") {
            BlockLayout::Std140
        } else if tokens[block_start..i].contains(&"std430") || t == "buffer" {
            BlockLayout::Std430
        } else {
            BlockLayout::Std140
        };
        let consts = collect_int_consts(&tokens[..block_start]);
        let mut cur: Option<u32> = Some(0);

        for (stmt_start, stmt_end) in members {
            let words: Vec<usize> = (stmt_start..stmt_end)
                .filter(|&j| significant(tokens[j]))
                .collect();
            if words.is_empty() {
                continue;
            }
            let Some(parsed) = parse_member_decl(&tokens, &words, &matching, &consts) else {
                cur = None;
                continue;
            };
            let first_name = parsed.declarators.first().map_or("<member>", |d| d.name);

            if let Some(ref qual) = parsed.layout_qual
                && qual.has_offset
            {
                let mut offset_err = false;
                let explicit_offset = match &qual.offset {
                    Some(expr) => match eval_int_const(expr, &consts, false) {
                        Some(v) => Some(v),
                        None => {
                            errors.push(line_of(
                                qual.offset_at,
                                format!(
                                    "buffer member `{first_name}`: `offset` is not a constant non-negative byte offset"
                                ),
                            ));
                            offset_err = true;
                            None
                        }
                    },
                    None => {
                        errors.push(line_of(
                            qual.offset_at,
                            format!(
                                "buffer member `{first_name}`: `offset` qualifier needs a value"
                            ),
                        ));
                        offset_err = true;
                        None
                    }
                };
                let explicit_align = match &qual.align {
                    None => Some(1u32),
                    Some(Some(expr)) => match eval_int_const(expr, &consts, false) {
                        Some(a) if a > 0 && a.is_power_of_two() => Some(a),
                        _ => {
                            errors.push(line_of(
                                qual.align_at.unwrap_or(qual.open),
                                format!(
                                    "buffer member `{first_name}`: `align` must be a positive power of two constant"
                                ),
                            ));
                            offset_err = true;
                            None
                        }
                    },
                    Some(None) => {
                        errors.push(line_of(
                            qual.align_at.unwrap_or(qual.open),
                            format!(
                                "buffer member `{first_name}`: `align` qualifier needs a value"
                            ),
                        ));
                        offset_err = true;
                        None
                    }
                };
                if offset_err {
                    cur = None;
                    continue;
                }
                let target = explicit_offset.expect("checked above");
                let extra_align = explicit_align.expect("checked above");

                let Some(prev_end) = cur else {
                    errors.push(line_of(
                        qual.offset_at,
                        format!(
                            "buffer member `{first_name}`: cannot apply `layout(offset = {target})` after a member with unknown size"
                        ),
                    ));
                    cur = None;
                    continue;
                };
                let mut visiting = Vec::new();
                let Some(base_layout) = type_layout(
                    &tokens,
                    &parsed.type_spec,
                    layout,
                    &structs,
                    &consts,
                    &matching,
                    &mut visiting,
                ) else {
                    errors.push(line_of(
                        parsed.type_at,
                        format!(
                            "buffer member `{first_name}`: cannot compute alignment for `layout(offset = {target})`"
                        ),
                    ));
                    cur = None;
                    continue;
                };
                let first_decl = &parsed.declarators[0];
                let first_align =
                    array_align(base_layout.align, layout, !first_decl.array_dims.is_empty())
                        .max(extra_align);
                if !target.is_multiple_of(first_align) {
                    errors.push(line_of(
                        qual.offset_at,
                        format!(
                            "buffer member `{first_name}`: `layout(offset = {target})` is not aligned to {first_align} bytes"
                        ),
                    ));
                    cur = None;
                    continue;
                }
                if target < prev_end {
                    errors.push(line_of(
                        qual.offset_at,
                        format!(
                            "buffer member `{first_name}`: `layout(offset = {target})` overlaps previous member ending at byte {prev_end}"
                        ),
                    ));
                    cur = None;
                    continue;
                }
                let gap = target - prev_end;
                if !gap.is_multiple_of(4) {
                    errors.push(line_of(
                        qual.offset_at,
                        format!(
                            "buffer member `{first_name}`: cannot pad {gap} bytes to `layout(offset = {target})`"
                        ),
                    ));
                    cur = None;
                    continue;
                }
                if gap > 0 {
                    let pad = emit_padding(layout, prev_end, target, &mut pad_counter, &used_names);
                    before.entry(words[0]).or_default().push_str(&pad);
                }
                blanked.push(qual.layout_at..=qual.close);
                changed = true;

                // Advance `cur` past all declarators in this statement.
                cur = advance_declarators(
                    Some(target),
                    base_layout,
                    &parsed.declarators,
                    layout,
                    &consts,
                );
            } else {
                // Non-offset member: advance `cur` using standard layout rules.
                let mut visiting = Vec::new();
                cur = match (
                    cur,
                    type_layout(
                        &tokens,
                        &parsed.type_spec,
                        layout,
                        &structs,
                        &consts,
                        &matching,
                        &mut visiting,
                    ),
                ) {
                    (Some(pos), Some(base_layout)) => advance_declarators(
                        Some(pos),
                        base_layout,
                        &parsed.declarators,
                        layout,
                        &consts,
                    ),
                    _ => None,
                };
            }
        }
        i = close + 1;
    }

    if !changed {
        return (None, errors);
    }
    let mut out: Vec<String> = tokens.iter().map(|t| (*t).to_owned()).collect();
    for range in blanked {
        for idx in range {
            out[idx].retain(|c| c == '\n');
        }
    }
    for (idx, text) in before {
        out[idx].insert_str(0, &text);
    }
    (
        Some(Preprocessed {
            code: out.concat(),
            ..pp.clone()
        }),
        errors,
    )
}

/// Split `{ ... }` body tokens into `(start, end)` statement ranges (excluding the `;`),
/// ignoring `;` nested inside inner `{ ... }` (e.g. inline struct definitions).
fn split_statements(tokens: &[&str], open_after: usize, close: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = open_after;
    let mut depth = 0usize;
    for (j, &t) in tokens.iter().enumerate().take(close).skip(open_after) {
        match t {
            "{" => depth += 1,
            "}" => depth = depth.saturating_sub(1),
            ";" if depth == 0 => {
                out.push((start, j));
                start = j + 1;
            }
            _ => {}
        }
    }
    if start < close && tokens[start..close].iter().any(|t| significant(t)) {
        out.push((start, close));
    }
    out
}

struct LayoutQual<'a> {
    layout_at: usize,
    open: usize,
    close: usize,
    has_offset: bool,
    offset_at: usize,
    offset: Option<Vec<&'a str>>,
    align_at: Option<usize>,
    align: Option<Option<Vec<&'a str>>>,
}

enum TypeSpec {
    Named {
        name_at: usize,
        dims: Vec<Option<u32>>,
    },
    InlineStruct {
        open: usize,
        close: usize,
        dims: Vec<Option<u32>>,
    },
}

struct Declarator<'a> {
    name: &'a str,
    array_dims: Vec<Option<u32>>,
}

struct MemberDecl<'a> {
    layout_qual: Option<LayoutQual<'a>>,
    type_at: usize,
    type_spec: TypeSpec,
    declarators: Vec<Declarator<'a>>,
}

fn parse_member_decl<'a>(
    tokens: &[&'a str],
    words: &[usize],
    matching: &impl Fn(usize) -> Option<usize>,
    consts: &BTreeMap<&'a str, Vec<&'a str>>,
) -> Option<MemberDecl<'a>> {
    let mut k = 0usize;
    let mut layout_qual = None;
    while let Some(&tok_idx) = words.get(k) {
        match tokens[tok_idx] {
            "layout" => {
                let open = *words.get(k + 1).filter(|&&j| tokens[j] == "(")?;
                let close = matching(open)?;
                let close_pos = words.iter().position(|&x| x == close)?;
                let qual = parse_layout_qual(tokens, tok_idx, open, close);
                layout_qual = Some(qual);
                k = close_pos + 1;
            }
            "readonly" | "writeonly" | "coherent" | "volatile" | "restrict" | "highp"
            | "mediump" | "lowp" | "precise" | "row_major" | "column_major" => {
                k += 1;
            }
            _ => break,
        }
    }
    let &type_at = words.get(k)?;
    let (type_spec, mut at) = if tokens[type_at] == "struct" {
        let mut cursor = k + 1;
        // Optional struct name before `{`.
        if words.get(cursor).is_some_and(|&j| is_ident(tokens[j])) {
            cursor += 1;
        }
        let open = *words.get(cursor).filter(|&&j| tokens[j] == "{")?;
        let close = matching(open)?;
        let close_pos = words.iter().position(|&x| x == close)?;
        let (dims, next_pos) = parse_array_dims(tokens, words, close_pos + 1, matching, consts)?;
        (TypeSpec::InlineStruct { open, close, dims }, next_pos)
    } else if is_ident(tokens[type_at]) {
        let (dims, next_pos) = parse_array_dims(tokens, words, k + 1, matching, consts)?;
        (
            TypeSpec::Named {
                name_at: type_at,
                dims,
            },
            next_pos,
        )
    } else {
        return None;
    };

    let mut declarators = Vec::new();
    while at < words.len() {
        let &name_tok = words.get(at)?;
        let name = tokens[name_tok];
        if !is_ident(name) {
            return None;
        }
        let (dims, next_pos) = parse_array_dims(tokens, words, at + 1, matching, consts)?;
        declarators.push(Declarator {
            name,
            array_dims: dims,
        });
        at = next_pos;
        if words.get(at).is_some_and(|&j| tokens[j] == ",") {
            at += 1;
        } else {
            break;
        }
    }
    if declarators.is_empty() {
        return None;
    }
    Some(MemberDecl {
        layout_qual,
        type_at,
        type_spec,
        declarators,
    })
}

fn parse_layout_qual<'a>(
    tokens: &[&'a str],
    layout_at: usize,
    open: usize,
    close: usize,
) -> LayoutQual<'a> {
    let mut has_offset = false;
    let mut offset_at = layout_at;
    let mut offset = None;
    let mut align_at = None;
    let mut align = None;

    let inner: Vec<usize> = (open + 1..close)
        .filter(|&j| significant(tokens[j]))
        .collect();
    let mut start = 0usize;
    let mut pdepth = 0usize;
    let mut parts = Vec::new();
    for (idx, &tok_idx) in inner.iter().enumerate() {
        match tokens[tok_idx] {
            "(" => pdepth += 1,
            ")" => pdepth = pdepth.saturating_sub(1),
            "," if pdepth == 0 => {
                parts.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < inner.len() {
        parts.push(&inner[start..]);
    }

    for part in parts {
        let Some(&first) = part.first() else {
            continue;
        };
        match tokens[first] {
            "offset" => {
                has_offset = true;
                offset_at = first;
                if part.get(1).is_some_and(|&eq| tokens[eq] == "=") && part.len() > 2 {
                    offset = Some(part[2..].iter().map(|&j| tokens[j]).collect());
                } else {
                    offset = None;
                }
            }
            "align" => {
                align_at = Some(first);
                if part.get(1).is_some_and(|&eq| tokens[eq] == "=") && part.len() > 2 {
                    align = Some(Some(part[2..].iter().map(|&j| tokens[j]).collect()));
                } else {
                    align = Some(None);
                }
            }
            _ => {}
        }
    }

    LayoutQual {
        layout_at,
        open,
        close,
        has_offset,
        offset_at,
        offset,
        align_at,
        align,
    }
}

/// Parse zero or more trailing `[...]` array specifiers starting at `words[pos]`.
/// Returns `None` inside the `Vec` for a runtime-sized `[]` or non-constant length.
fn parse_array_dims<'a>(
    tokens: &[&'a str],
    words: &[usize],
    mut pos: usize,
    matching: &impl Fn(usize) -> Option<usize>,
    consts: &BTreeMap<&'a str, Vec<&'a str>>,
) -> Option<(Vec<Option<u32>>, usize)> {
    let mut dims = Vec::new();
    while let Some(&open) = words.get(pos).filter(|&&j| tokens[j] == "[") {
        let close = matching(open)?;
        let close_pos = words.iter().position(|&x| x == close)?;
        let len_words: Vec<&str> = words[pos + 1..close_pos]
            .iter()
            .map(|&j| tokens[j])
            .collect();
        let size = if len_words.is_empty() {
            None
        } else {
            eval_int_const(&len_words, consts, false)
        };
        dims.push(size);
        pos = close_pos + 1;
    }
    Some((dims, pos))
}

fn array_align(elem_align: u32, layout: BlockLayout, is_array: bool) -> u32 {
    if is_array && layout == BlockLayout::Std140 {
        elem_align.max(16)
    } else {
        elem_align
    }
}

fn apply_array_dims(
    mut elem: MemberLayout,
    dims: &[Option<u32>],
    layout: BlockLayout,
) -> Option<MemberLayout> {
    // Innermost dimension applies first.
    for &dim in dims.iter().rev() {
        let count = dim?;
        let align = array_align(elem.align, layout, true);
        let stride = elem.size.next_multiple_of(align);
        let size = count.checked_mul(stride)?;
        elem = MemberLayout { align, size };
    }
    Some(elem)
}

fn advance_declarators(
    mut cur: Option<u32>,
    base_layout: MemberLayout,
    declarators: &[Declarator<'_>],
    layout: BlockLayout,
    _consts: &BTreeMap<&str, Vec<&str>>,
) -> Option<u32> {
    for decl in declarators {
        let pos = cur?;
        let m_align = array_align(base_layout.align, layout, !decl.array_dims.is_empty());
        let start = pos.checked_next_multiple_of(m_align)?;
        let total = apply_array_dims(base_layout, &decl.array_dims, layout)?;
        cur = start.checked_add(total.size);
    }
    cur
}

fn type_layout<'a>(
    tokens: &[&'a str],
    spec: &TypeSpec,
    layout: BlockLayout,
    structs: &BTreeMap<&'a str, StructDef>,
    consts: &BTreeMap<&'a str, Vec<&'a str>>,
    matching: &impl Fn(usize) -> Option<usize>,
    visiting: &mut Vec<&'a str>,
) -> Option<MemberLayout> {
    let (base, dims) = match spec {
        TypeSpec::Named { name_at, dims } => {
            let name = tokens[*name_at];
            let b = if let Some(b) = builtin_layout(name, layout) {
                b
            } else if let Some(def) = structs.get(name) {
                if visiting.contains(&name) {
                    return None;
                }
                visiting.push(name);
                let result = struct_body_layout(
                    tokens,
                    &def.members,
                    layout,
                    structs,
                    consts,
                    matching,
                    visiting,
                );
                visiting.pop();
                result?
            } else {
                return None;
            };
            (b, dims.as_slice())
        }
        TypeSpec::InlineStruct { open, close, dims } => {
            let members = split_statements(tokens, open + 1, *close);
            let b = struct_body_layout(
                tokens, &members, layout, structs, consts, matching, visiting,
            )?;
            (b, dims.as_slice())
        }
    };
    apply_array_dims(base, dims, layout)
}

fn struct_body_layout<'a>(
    tokens: &[&'a str],
    members: &[(usize, usize)],
    layout: BlockLayout,
    structs: &BTreeMap<&'a str, StructDef>,
    consts: &BTreeMap<&'a str, Vec<&'a str>>,
    matching: &impl Fn(usize) -> Option<usize>,
    visiting: &mut Vec<&'a str>,
) -> Option<MemberLayout> {
    let mut span = 0u32;
    let mut align = 1u32;
    for &(stmt_start, stmt_end) in members {
        let words: Vec<usize> = (stmt_start..stmt_end)
            .filter(|&j| significant(tokens[j]))
            .collect();
        if words.is_empty() {
            continue;
        }
        let parsed = parse_member_decl(tokens, &words, matching, consts)?;
        if parsed.layout_qual.as_ref().is_some_and(|q| q.has_offset) {
            return None;
        }
        let base = type_layout(
            tokens,
            &parsed.type_spec,
            layout,
            structs,
            consts,
            matching,
            visiting,
        )?;
        for decl in &parsed.declarators {
            let m = apply_array_dims(base, &decl.array_dims, layout)?;
            span = span.checked_next_multiple_of(m.align)?;
            align = align.max(m.align);
            span = span.checked_add(m.size)?;
        }
    }
    span = span.checked_next_multiple_of(align)?;
    Some(MemberLayout { align, size: span })
}

/// Scalar, vector, and column-major matrix base alignment and size matching naga 30.0.1's
/// `front/glsl/offset.rs`.
fn builtin_layout(ty: &str, layout: BlockLayout) -> Option<MemberLayout> {
    let vec_align = |n: u32, width: u32| -> Option<(u32, u32)> {
        let align = match n {
            2 => 2 * width,
            3 | 4 => 4 * width,
            _ => return None,
        };
        Some((align, n * width))
    };
    let (align, size) = match ty {
        "int" | "uint" | "float" | "bool" => (4, 4),
        "double" | "int64_t" | "uint64_t" => (8, 8),
        "float16_t" | "int16_t" | "uint16_t" => (2, 2),
        _ if ty.starts_with("mat") || ty.starts_with("dmat") => {
            let (width, dims) = if let Some(d) = ty.strip_prefix("dmat") {
                (8u32, d)
            } else {
                (4u32, &ty[3..])
            };
            let (cols, rows) = match dims.split_once('x') {
                Some((c, r)) => (c.parse::<u32>().ok()?, r.parse::<u32>().ok()?),
                None => {
                    let n = dims.parse::<u32>().ok()?;
                    (n, n)
                }
            };
            if !(2..=4).contains(&cols) {
                return None;
            }
            let (mut a, _) = vec_align(rows, width)?;
            if layout == BlockLayout::Std140 {
                a = a.max(16);
            }
            (a, a * cols)
        }
        _ => {
            let (width, rest) = if let Some(r) = ty.strip_prefix("dvec") {
                (8u32, r)
            } else if let Some(r) = ty
                .strip_prefix("f16vec")
                .or_else(|| ty.strip_prefix("i16vec"))
                .or_else(|| ty.strip_prefix("u16vec"))
            {
                (2u32, r)
            } else {
                let r = ty
                    .strip_prefix(['i', 'u', 'b'])
                    .unwrap_or(ty)
                    .strip_prefix("vec")?;
                (4u32, r)
            };
            vec_align(rest.parse::<u32>().ok()?, width)?
        }
    };
    Some(MemberLayout { align, size })
}

fn fresh_pad_name(counter: &mut usize, suffix: &str, used_names: &BTreeSet<&str>) -> String {
    loop {
        let id = *counter;
        *counter += 1;
        let name = if suffix.is_empty() {
            format!("hz_pad_{id}")
        } else {
            format!("hz_pad_{id}_{suffix}")
        };
        if !used_names.contains(name.as_str()) {
            return name;
        }
    }
}

/// Emit `hz_pad_*` members on a single line covering `[cur, target)`.
fn emit_padding(
    layout: BlockLayout,
    cur: u32,
    target: u32,
    counter: &mut usize,
    used_names: &BTreeSet<&str>,
) -> String {
    let gap = target - cur;
    let mut out = String::new();
    match layout {
        BlockLayout::Std430 => {
            let count = gap / 4;
            let name = fresh_pad_name(counter, "", used_names);
            if count == 1 {
                write!(out, "uint {name}; ").unwrap();
            } else {
                write!(out, "uint {name}[{count}]; ").unwrap();
            }
        }
        BlockLayout::Std140 => {
            let mut pos = cur;
            let head_end = target.min(pos.next_multiple_of(16));
            while pos < head_end {
                let name = fresh_pad_name(counter, "s", used_names);
                write!(out, "uint {name}; ").unwrap();
                pos += 4;
            }
            let vecs = (target - pos) / 16;
            if vecs == 1 {
                let name = fresh_pad_name(counter, "v", used_names);
                write!(out, "uvec4 {name}; ").unwrap();
                pos += 16;
            } else if vecs > 1 {
                let name = fresh_pad_name(counter, "v", used_names);
                write!(out, "uvec4 {name}[{vecs}]; ").unwrap();
                pos += vecs * 16;
            }
            while pos < target {
                let name = fresh_pad_name(counter, "s", used_names);
                write!(out, "uint {name}; ").unwrap();
                pos += 4;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::rewrite;
    use crate::pack::tests::zip;
    use crate::{Macros, Pack, preprocess};

    fn run(source: &str) -> (Option<String>, Vec<super::Error>) {
        let pack =
            Pack::from_zip_bytes("P.zip", zip(&[("shaders/deferred_a.csh", source)])).unwrap();
        let stage = preprocess(&pack, "deferred_a.csh", &Macros::standard());
        let (rewritten, errors) = rewrite(&stage);
        (rewritten.map(|p| p.code), errors)
    }

    #[test]
    fn preserves_line_count_on_multiline_layout_qualifier() {
        let source = "#version 460\n\
                      layout(local_size_x = 64) in;\n\
                      layout(std430, binding = 1) buffer Lists {\n\
                          uint count;\n\
                          layout(\n\
                              offset = 1024\n\
                          ) uint items[];\n\
                      } lists;\n\
                      void main() {}\n";
        let (out, errors) = run(source);
        assert!(errors.is_empty(), "{errors:?}");
        let out = out.unwrap();
        assert_eq!(out.lines().count(), source.lines().count(), "{out}");
        assert!(out.contains("uint hz_pad_0[255];"), "{out}");
        assert!(!out.contains("offset"), "{out}");
    }

    #[test]
    fn rejects_invalid_misaligned_and_overlapping_offsets() {
        let cases = [
            (
                "layout(std430, binding = 1) buffer B { uint a; layout(offset = -4) uint b; };",
                "not a constant non-negative byte offset",
            ),
            (
                "layout(std430, binding = 1) buffer B { uint a; layout(offset = UNDEF) uint b; };",
                "not a constant non-negative byte offset",
            ),
            (
                "layout(std430, binding = 1) buffer B { uint a; layout(offset = 1025) uint b; };",
                "not aligned to 4 bytes",
            ),
            (
                "layout(std430, binding = 1) buffer B { uint a; layout(offset = 8) vec4 b; };",
                "not aligned to 16 bytes",
            ),
            (
                "layout(std140, binding = 1) buffer B { uint a; layout(offset = 8) uint b[2]; };",
                "not aligned to 16 bytes",
            ),
            (
                "layout(std430, binding = 1) buffer B { vec3 a; layout(offset = 8) uint b; };",
                "overlaps previous member ending at byte 12",
            ),
            (
                "layout(std430, binding = 1) buffer B { uint a[]; layout(offset = 64) uint b; };",
                "unknown size",
            ),
            (
                "layout(std430, binding = 1) buffer B { uint a; layout(offset) uint b; };",
                "needs a value",
            ),
            (
                "layout(std430, binding = 1) buffer B { uint a; layout(offset = 16, align = 3) uint b; };",
                "positive power of two",
            ),
        ];
        for (block, expected) in cases {
            let src =
                format!("#version 460\nlayout(local_size_x = 1) in;\n{block}\nvoid main() {{}}\n");
            let (_, errors) = run(&src);
            assert!(
                errors.iter().any(|e| e.message.contains(expected)),
                "expected {expected:?} for {block}, got {errors:?}"
            );
        }
    }

    #[test]
    fn no_change_without_offset_qualifier() {
        let src = "#version 460\nlayout(local_size_x = 1) in;\n\
                   layout(std430, binding = 1) buffer B { uint a; uint b[]; };\nvoid main() {}\n";
        let (out, errors) = run(src);
        assert!(out.is_none());
        assert!(errors.is_empty());
    }

    #[test]
    fn std140_uniform_block_offset_uses_exact_scalar_and_vec4_padding() {
        let src = "#version 460\n\
                   layout(std140, binding = 0) uniform Frame {\n\
                       uint count;\n\
                       layout(offset = 12) uint small;\n\
                       layout(offset = 1024) vec4 items[2];\n\
                   } frame;\n\
                   void main() {}\n";
        let (out, errors) = run(src);
        assert!(errors.is_empty(), "{errors:?}");
        let out = out.unwrap();
        assert_eq!(out.lines().count(), src.lines().count(), "{out}");
        assert!(out.contains("uint hz_pad_0_s; uint hz_pad_1_s;"), "{out}");
        assert!(out.contains("uvec4 hz_pad_2_v[63];"), "{out}");
        assert!(!out.contains("offset"), "{out}");
    }
}
