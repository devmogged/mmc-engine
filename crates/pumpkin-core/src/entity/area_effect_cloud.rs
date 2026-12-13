use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, AtomicU32, Ordering},
};

use crate::{
    entity::{Entity, EntityBase, projectile::owner::EntityReference},
    server::Server,
};
use pumpkin_data::effect::StatusEffect;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::vector3::Vector3;

type EffectEntry = (&'static StatusEffect, i32, u8, bool, bool, bool);
use pumpkin_data::item_stack::ItemStack;

#[derive(Clone)]
struct ParticleMeta {
    particle_id: pumpkin_protocol::codec::var_int::VarInt,
    data: Box<[u8]>,
}

impl pumpkin_protocol::java::client::play::MetadataSerializer for ParticleMeta {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &pumpkin_util::version::JavaMinecraftVersion,
    ) -> Result<(), pumpkin_protocol::ser::WritingError> {
        use pumpkin_protocol::ser::NetworkWriteExt;
        writer.write_var_int(&self.particle_id)?;
        writer.write_slice(&self.data)
    }
}

/// The effect cloud entity that is spawned where a lingering potion lands.
pub struct AreaEffectCloudEntity {
    pub entity: Entity,
    /// Stored potion item stack (may be empty) to read effects from.
    pub item_stack: Mutex<ItemStack>,
    /// Active potion effects as tuples: (`StatusEffect`, `duration_ticks`, `amplifier`, `ambient`, `show_particles`, `show_icon`)
    pub effects: Mutex<Vec<EffectEntry>>,
    pub radius: AtomicU32,
    pub duration: AtomicI32,
    pub age: AtomicI32,
    /// ticks between reapplications to the same entity
    pub reapplication_delay: AtomicI32,
    /// map of `entity_id` -> ticks remaining until that entity can be affected again
    pub reapplication_map: Mutex<HashMap<i32, i32>>,
    /// linear radius change per tick
    pub radius_on_tick: AtomicU32,
    /// radius change when an entity is affected
    pub radius_on_use: AtomicU32,
    /// duration change (ticks) when an entity is affected
    pub duration_on_use: AtomicI32,
    /// ticks to wait before the cloud becomes active and applies effects (grace period)
    pub wait_time: AtomicI32,
    pub owner: EntityReference,
}

impl AreaEffectCloudEntity {
    pub const DRAGON_BREATH_RADIUS: f32 = 3.0;
    pub const DRAGON_BREATH_END_RADIUS: f32 = 7.0;
    pub const DRAGON_BREATH_DURATION: i32 = 600;
    const MAX_RADIUS: f32 = 32.0;
    const MINIMAL_RADIUS: f32 = 0.5;

    #[allow(clippy::new_ret_no_self)]
    pub fn new(entity: Entity) -> Arc<dyn EntityBase> {
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let cloud = Self {
            entity,
            item_stack: Mutex::new(ItemStack::new(0, &pumpkin_data::item::Item::GLASS_BOTTLE)),
            effects: Mutex::new(Vec::new()),
            radius: AtomicU32::new(3.0f32.to_bits()),
            duration: AtomicI32::new(600), // default for lingering potions
            age: AtomicI32::new(0),
            reapplication_delay: AtomicI32::new(20),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: AtomicU32::new((-3.0f32 / 600.0f32).to_bits()), // default for lingering potions
            radius_on_use: AtomicU32::new(0.0f32.to_bits()),
            duration_on_use: AtomicI32::new(0),
            wait_time: AtomicI32::new(20),
            owner: EntityReference::none(),
        };

        Arc::new(cloud)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        entity: Entity,
        item_stack: ItemStack,
        effects_in: Vec<EffectEntry>,
        duration_in: i32,
        radius_in: f32,
        reapplication_delay_in: i32,
        wait_time_in: i32,
        radius_on_use_in: f32,
        duration_on_use_in: i32,
    ) -> Arc<dyn EntityBase> {
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let cloud = Self {
            entity,
            item_stack: Mutex::new(item_stack),
            effects: Mutex::new(effects_in),
            radius: AtomicU32::new(radius_in.to_bits()),
            duration: AtomicI32::new(duration_in),
            age: AtomicI32::new(0),
            reapplication_delay: AtomicI32::new(reapplication_delay_in),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: AtomicU32::new((-radius_in / (duration_in as f32).max(1.0)).to_bits()),
            radius_on_use: AtomicU32::new(radius_on_use_in.to_bits()),
            duration_on_use: AtomicI32::new(duration_on_use_in),
            wait_time: AtomicI32::new(wait_time_in),
            owner: EntityReference::none(),
        };

        Arc::new(cloud)
    }

    /// Creates a Dragon's Breath cloud matching `DragonFireball.onHit`:
    /// radius grows from `3.0` to `7.0` over `600` ticks and applies Instant Damage II.
    pub fn create_dragon_breath(entity: Entity, owner: Option<&Entity>) -> Arc<dyn EntityBase> {
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let radius_per_tick = (Self::DRAGON_BREATH_END_RADIUS - Self::DRAGON_BREATH_RADIUS)
            / Self::DRAGON_BREATH_DURATION as f32;
        Arc::new(Self {
            entity,
            item_stack: Mutex::new(ItemStack::new(0, &pumpkin_data::item::Item::DRAGON_BREATH)),
            effects: Mutex::new(vec![(
                &StatusEffect::INSTANT_DAMAGE,
                1,
                1,
                false,
                true,
                true,
            )]),
            radius: AtomicU32::new(Self::DRAGON_BREATH_RADIUS.to_bits()),
            duration: AtomicI32::new(Self::DRAGON_BREATH_DURATION),
            age: AtomicI32::new(0),
            reapplication_delay: AtomicI32::new(20),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: AtomicU32::new(radius_per_tick.to_bits()),
            radius_on_use: AtomicU32::new(0.0f32.to_bits()),
            duration_on_use: AtomicI32::new(0),
            wait_time: AtomicI32::new(20),
            owner: EntityReference::new(owner),
        })
    }

    #[inline]
    #[must_use]
    pub fn radius(&self) -> f32 {
        f32::from_bits(self.radius.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn adjust_radius(&self, delta: f32) -> f32 {
        let mut current = self.radius.load(Ordering::Relaxed);
        loop {
            let next = (f32::from_bits(current) + delta).min(Self::MAX_RADIUS);
            match self.radius.compare_exchange_weak(
                current,
                next.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }
}

impl EntityBase for AreaEffectCloudEntity {
    fn init_data_tracker(&self) {
        // Send initial radius and particle (color) so clients render correctly
        let radius = self.radius();

        // Compute particle color
        let stack = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let effects = self
            .effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // Use ARGB format
        let mut color: i32 = (0xFFi32 << 24) | 0x385dc6; // default water-like color

        if let Some(pc) =
            stack.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        {
            if let Some(c) = pc.custom_color {
                color = c | (0xFFi32 << 24);
            } else if !effects.is_empty() {
                let mut r_sum = 0.0f32;
                let mut g_sum = 0.0f32;
                let mut b_sum = 0.0f32;
                let count = effects.len() as f32;
                for (eff, _, _, _, _, _) in &effects {
                    let c = eff.color;
                    r_sum += ((c >> 16) & 0xFF) as f32;
                    g_sum += ((c >> 8) & 0xFF) as f32;
                    b_sum += (c & 0xFF) as f32;
                }
                let r = (r_sum / count) as i32;
                let g = (g_sum / count) as i32;
                let b = (b_sum / count) as i32;
                color = (0xFFi32 << 24) | (r << 16) | (g << 8) | b;
            }
        } else if !effects.is_empty() {
            let mut r_sum = 0.0f32;
            let mut g_sum = 0.0f32;
            let mut b_sum = 0.0f32;
            let count = effects.len() as f32;
            for (eff, _, _, _, _, _) in &effects {
                let c = eff.color;
                r_sum += ((c >> 16) & 0xFF) as f32;
                g_sum += ((c >> 8) & 0xFF) as f32;
                b_sum += (c & 0xFF) as f32;
            }
            let r = (r_sum / count) as i32;
            let g = (g_sum / count) as i32;
            let b = (b_sum / count) as i32;
            color = (0xFFi32 << 24) | (r << 16) | (g << 8) | b;
        }

        let meta = if stack.item.id == pumpkin_data::item::Item::DRAGON_BREATH.id {
            ParticleMeta {
                particle_id: pumpkin_protocol::codec::var_int::VarInt(
                    pumpkin_data::particle::Particle::DragonBreath as i32,
                ),
                data: Box::new(1.0f32.to_be_bytes()),
            }
        } else {
            // Build raw particle option bytes for ENTITY_EFFECT
            let data_bytes = color.to_be_bytes();
            ParticleMeta {
                particle_id: pumpkin_protocol::codec::var_int::VarInt(
                    pumpkin_data::particle::Particle::EntityEffect as i32,
                ),
                data: Box::new(data_bytes),
            }
        };

        self.entity.set_synced_data(
            pumpkin_data::tracked_data::area_effect_cloud::PARTICLE,
            meta,
        );

        self.entity.set_synced_data(
            pumpkin_data::tracked_data::area_effect_cloud::RADIUS,
            radius,
        );

        // Initial waiting flag
        let wait_time = self.wait_time.load(Ordering::Relaxed);
        let is_waiting = 0 < wait_time;
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::area_effect_cloud::WAITING,
            is_waiting,
        );
    }

    #[allow(clippy::too_many_lines)]
    #[allow(clippy::semicolon_outside_block)]
    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {
        // Age & duration handling
        let age = self.age.fetch_add(1, Ordering::Relaxed) + 1;
        let duration = self.duration.load(Ordering::Relaxed);
        if age > duration {
            // Remove old entities
            self.entity.remove();
            return;
        }

        // Get waiting period
        let wait_time = self.wait_time.load(Ordering::Relaxed);

        // When the waiting period ends, notify clients so they render full particles
        if age == wait_time && wait_time > 0 {
            self.entity.set_synced_data(
                pumpkin_data::tracked_data::area_effect_cloud::WAITING,
                false,
            );
        }

        if age < wait_time {
            // Respect waiting/grace period
            return;
        }

        // Update radius
        let delta = f32::from_bits(self.radius_on_tick.load(Ordering::Relaxed));
        let current_radius = self.adjust_radius(delta);
        if current_radius < Self::MINIMAL_RADIUS {
            self.entity.remove();
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::area_effect_cloud::RADIUS,
            current_radius,
        );

        // Tick down reapplication map
        {
            let mut map = self
                .reapplication_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.retain(|_, v| {
                *v -= 1;
                *v > 0
            });
        }

        // Apply effects to nearby entities if eligible
        let pos = self.entity.pos.load();
        let r = f64::from(self.radius());
        let min = Vector3::new(pos.x - r, pos.y - r, pos.z - r);
        let max = Vector3::new(pos.x + r, pos.y + r, pos.z + r);
        let aabb = BoundingBox::new(min, max);
        let world = self.entity.world.load();

        let mut candidates = world.get_entities_at_box(&aabb);
        let players = world.get_players_at_box(&aabb);
        for p in players {
            candidates.push(p as Arc<dyn EntityBase>);
        }

        for cand in candidates {
            let cand_clone = cand.clone();

            // Skip self and other `AreaEffectCloud` entities
            if cand_clone.get_entity().entity_id == self.get_entity().entity_id {
                continue;
            }
            if *cand_clone.get_entity().entity_type
                == pumpkin_data::entity::EntityType::AREA_EFFECT_CLOUD
                || *cand_clone.get_entity().entity_type
                    == pumpkin_data::entity::EntityType::ENDER_DRAGON
                || !cand_clone.get_entity().is_alive()
                || cand_clone.is_spectator()
            {
                continue;
            }

            // Determine candidate id early
            let ent_id = cand_clone.get_entity().entity_id;

            {
                let map = self
                    .reapplication_map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if map.contains_key(&ent_id) {
                    continue;
                }
            }

            let radius_f = f64::from(self.radius());
            let pos_e = cand_clone.get_entity().pos.load();
            let dx = pos_e.x - pos.x;
            let dy = pos_e.y - pos.y;
            let dz = pos_e.z - pos.z;
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();
            if dist > radius_f {
                continue;
            }

            let scale = 1.0f32 - (dist as f32 / radius_f as f32);

            // Decide whether this contact will actually apply an effect
            let effs_clone = self
                .effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let mut will_apply = false;

            // Only living entities can receive effects
            if let Some(living_ref) = cand_clone.get_living_entity() {
                for (eff, _, _, _, _, _) in &effs_clone {
                    // Instant effects always apply
                    let is_instant = eff.id
                        == pumpkin_data::effect::StatusEffect::INSTANT_DAMAGE.id
                        || eff.id == pumpkin_data::effect::StatusEffect::INSTANT_HEALTH.id;
                    if is_instant {
                        will_apply = true;
                        break;
                    }

                    // Only apply if entity does not already have that effect
                    if !living_ref.has_effect(eff) {
                        will_apply = true;
                        break;
                    }
                }
            }

            // If nothing would be applied, skip
            if !will_apply {
                continue;
            }

            // Apply scaled effects
            if let Some(living) = cand_clone.get_living_entity() {
                let owner = self.owner.get(&world);
                crate::item::potion::PotionContents::apply_effects_to(
                    living,
                    effs_clone,
                    scale,
                    crate::item::potion::PotionApplicationSource::AreaEffectCloud,
                    Some(crate::entity::living::EffectSource {
                        direct: self,
                        owner: owner.as_deref(),
                    }),
                    Some(self),
                );
            }

            // Set reapplication delay for this entity
            let delay = self.reapplication_delay.load(Ordering::Relaxed);
            self.reapplication_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(ent_id, delay);

            // Apply radius-on-use (shrink)
            let radius_on_use = f32::from_bits(self.radius_on_use.load(Ordering::Relaxed));
            if radius_on_use != 0.0 {
                let current_radius = self.adjust_radius(radius_on_use);
                if current_radius < 0.5 {
                    self.entity.remove();
                    return;
                }

                // Send updated radius to clients
                self.entity.set_synced_data(
                    pumpkin_data::tracked_data::area_effect_cloud::RADIUS,
                    current_radius,
                );
            }

            // Apply duration-on-use (shorten lifespan)
            let duration_on_use = self.duration_on_use.load(Ordering::Relaxed);
            if duration_on_use != 0 {
                let mut current = self.duration.load(Ordering::Relaxed);
                while current != -1 {
                    let next = current + duration_on_use;
                    match self.duration.compare_exchange_weak(
                        current,
                        next,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            if next <= 0 {
                                self.entity.remove();
                                return;
                            }
                            break;
                        }
                        Err(actual) => current = actual,
                    }
                }
            }
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
