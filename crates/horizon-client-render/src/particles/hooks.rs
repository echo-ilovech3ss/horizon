//! The particle engine's hook point for native mods. It fires from the engine
//! itself, where vanilla's `ParticleEngine.createParticle` runs, with the
//! client's [`LoopContext`](mod_api::LoopContext): no game is at hand there,
//! and particles are created from inside the engine's own ticks.
use super::{ParticleEngine, ParticleOptions};

/// Hook point for native mods (declared in `hooks/` with the game's): a
/// particle is about to be created on this client
/// (`ClientParticleAddedEvent`, vanilla's `ParticleEngine.createParticle`).
/// `options` is the particle and its parameters, `position` where it starts
/// and `velocity` its starting velocity; set `cancel` to keep it from being
/// created. It is asked for every particle the game creates, after the
/// distance and Particles-setting thinning, so answer fast.
#[inline(never)]
pub fn native_client_particle_added(
    context: &horizon_world::native_load_context::LoopContext,
    options: &mod_api::ParticleOptions,
    position: [f64; 3],
    velocity: [f64; 3],
    cancel: &mut bool,
) {
    if !mod_api::__private::listened(mod_api::HookId::ClientParticleAdded) {
        return;
    }
    mod_api::dispatch_client_particle_added(
        &crate::api_context::LoopReader(context).context(),
        options,
        position,
        velocity,
        cancel,
    );
}

/// The API view of an engine particle's options, for `client_particle_added`.
/// None when the particle registry has not resolved this provider (before the
/// client's load publishes it, or a provider it does not know): the hook is
/// not asked then, and the particle is created as vanilla does. The engine
/// never reads `item_stack` when creating, so the view leaves it out; the
/// item sprites it does read are in `item`.
fn api_options(options: &ParticleOptions) -> Option<mod_api::ParticleOptions> {
    let ty = match options.mod_particle.as_deref() {
        Some(name) => mod_api::__private::particle_named_key(name),
        None => mod_api::__private::particle_vanilla_key(options.ty as u32),
    }?;
    Some(mod_api::ParticleOptions {
        ty,
        block: options.block.clone(),
        color: options.color,
        scale: options.scale,
        to_color: options.to_color,
        trail: options.trail,
        item: options.item.clone(),
        item_stack: None,
        geyser: options.geyser,
        vibration: options.vibration.clone(),
        legacy_entity_effect: options.legacy_entity_effect,
        legacy_trail_lifetime: options.legacy_trail_lifetime,
    })
}

impl ParticleEngine {
    /// The loop context of this client's current resource generation.
    pub fn loop_context(&self) -> Option<&horizon_world::native_load_context::LoopContext> {
        self.loop_context.as_ref()
    }

    /// Replace the loop context when a resource generation starts or reloads.
    pub fn set_loop_context(&mut self, context: horizon_world::native_load_context::LoopContext) {
        self.loop_context = Some(context);
    }

    /// `client_particle_added`: false when a mod cancelled the particle. With
    /// no listener, or on a side with no context (a server, a screen scene),
    /// it costs this one check.
    pub(super) fn particle_added_allowed(
        &self,
        options: &ParticleOptions,
        position: [f64; 3],
        velocity: [f64; 3],
    ) -> bool {
        let Some(context) = &self.loop_context else {
            return true;
        };
        if !mod_api::__private::listened(mod_api::HookId::ClientParticleAdded) {
            return true;
        }
        let Some(options) = api_options(options) else {
            return true;
        };
        let mut cancel = false;
        native_client_particle_added(context, &options, position, velocity, &mut cancel);
        !cancel
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::particles::ParticleType;
    use horizon_assets::resource_source::ResourceSource;
    use horizon_world::native_load_context::{DataLoadOrigin, LoadContext, LoadInputs, LoopSide};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    /// What the mod heard: (is smoke, position, velocity) per particle.
    type Log = Arc<Mutex<Vec<(bool, [f64; 3], [f64; 3])>>>;

    /// Records every particle and cancels the smoke.
    struct NoSmoke(Log);
    #[mod_api::__subscriptions]
    impl mod_api::Hooks for NoSmoke {
        fn client_particle_added(
            &self,
            _context: &dyn mod_api::LoopContext,
            event: &mut mod_api::ClientParticleAddedEvent<'_>,
        ) -> mod_api::Flow {
            let smoke = mod_api::__private::particle_named_key("minecraft:smoke")
                .is_some_and(|key| event.options.ty == key);
            self.0
                .lock()
                .unwrap()
                .push((smoke, event.position, event.velocity));
            event.cancelled = smoke;
            mod_api::Flow::Continue
        }
    }

    fn engine() -> ParticleEngine {
        // The registry table is process-global and resolved once; a second
        // resolve is refused and leaves the first in place.
        let _ =
            mod_api::__private::resolve_particles(["minecraft:smoke", "minecraft:flame"], |id| {
                Some(horizon_mod_runtime::registry_keys::ParticleKind::Vanilla(
                    match id {
                        "minecraft:smoke" => ParticleType::Smoke as u32,
                        _ => ParticleType::Flame as u32,
                    },
                ))
            });
        let mut engine = ParticleEngine::new(
            &ResourceSource::indexed(Default::default()),
            &HashMap::new(),
            &HashSet::new(),
        );
        let inputs = Arc::new(LoadInputs::new(BTreeMap::new(), std::env::temp_dir()));
        let context = LoadContext::new(DataLoadOrigin::ClientPreload, inputs, []);
        engine.set_loop_context(context.loop_context(LoopSide::Client, []));
        engine
    }

    #[test]
    fn a_mod_cancels_a_particle_by_kind_and_hears_the_rest() {
        let log: Log = Log::default();
        let mods: Vec<mod_api::ModEntry> = vec![mod_api::ModEntry::new(
            "no-smoke",
            Box::new(NoSmoke(log.clone())),
        )];
        mod_platform::testing::with_mods(mods.into(), || {
            let mut engine = engine();
            // Through `add`, as the game and a mod's `add_particle` both do:
            // the hook is asked either way.
            engine.add(
                &ParticleOptions::simple(ParticleType::Smoke),
                [1.0, 2.0, 3.0],
                [0.1, 0.2, 0.3],
            );
            engine.add(
                &ParticleOptions::simple(ParticleType::Flame),
                [4.0, 5.0, 6.0],
                [0.0, 0.05, 0.0],
            );
            assert_eq!(engine.pending.len(), 1, "only the flame was made");
            assert_eq!(engine.made().get("smoke"), None);
            assert_eq!(engine.made().get("flame"), Some(&1));
        });
        assert_eq!(
            *log.lock().unwrap(),
            [
                (true, [1.0, 2.0, 3.0], [0.1, 0.2, 0.3]),
                (false, [4.0, 5.0, 6.0], [0.0, 0.05, 0.0]),
            ]
        );
    }

    #[test]
    fn with_no_listener_a_particle_is_created_as_asked() {
        let mut engine = engine();
        engine.add(
            &ParticleOptions::simple(ParticleType::Smoke),
            [1.0, 2.0, 3.0],
            [0.0; 3],
        );
        assert_eq!(engine.pending.len(), 1);
        assert_eq!(engine.made().get("smoke"), Some(&1));
    }
}
