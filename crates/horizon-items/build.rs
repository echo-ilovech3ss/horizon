//! `HORIZON_ITEMS_SOURCES`: a hash of this crate's sources and manifest, the
//! code that decodes the block facts kept in the game folder's snapshot
//! (`src/blocks/snapshot.rs`). The snapshot's key also holds
//! `horizon-world`'s own build hash (its sources, `horizon-core`'s,
//! `Cargo.lock` and the profile), so a build that decodes the facts
//! differently never reads another build's snapshot.

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let mut files = Vec::new();
    walk(&manifest.join("src"), &mut files);
    println!("cargo:rerun-if-changed={}", manifest.join("src").display());
    let toml = manifest.join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", toml.display());
    files.push(toml);
    files.sort();

    // Two differently seeded hashes: 128 bits, so two builds never share a key by chance.
    let mut hashers = [DefaultHasher::new(), DefaultHasher::new()];
    1u8.hash(&mut hashers[1]);
    for file in &files {
        let relative = file.strip_prefix(&manifest).unwrap_or(file);
        let bytes = fs::read(file).unwrap_or_default();
        for hasher in &mut hashers {
            relative.to_string_lossy().replace('\\', "/").hash(hasher);
            bytes.hash(hasher);
        }
    }
    println!(
        "cargo:rustc-env=HORIZON_ITEMS_SOURCES={:016x}{:016x}",
        hashers[0].finish(),
        hashers[1].finish()
    );
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}
