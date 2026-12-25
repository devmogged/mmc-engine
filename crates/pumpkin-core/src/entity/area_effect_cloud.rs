use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicI32, AtomicU32, Ordering},
};

use crate::{
    entity::{Entity, EntityBase, projectile::owner::EntityReference},
    server::Server,
};
use pumpkin_data::{effect::StatusEffect, potion::Effect};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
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
    registered: OnceLock<RegisteredCloud>,
}

/// Explicit read-only input to the native registered-effect cloud actor.
pub struct RegisteredCloudSpec {
    /// Flags are fixed for this actor and reload: non-ambient, particles and
    /// icon visible, no blend. Other flag combinations are not admitted.
    pub effect: Effect,
    pub effect_id: String,
    pub color: u32,
    pub lifetime: i32,
    pub radius: f32,
    pub wait: i32,
    pub reapply: i32,
}

/// Particles whose stock metadata shape is known to the registered cloud.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RegisteredCloudParticle {
    #[default]
    ColoredEffect,
    SquidInk,
    GlowSquidInk,
}

impl RegisteredCloudParticle {
    const fn key(self) -> &'static str {
        match self {
            Self::ColoredEffect => "minecraft:entity_effect",
            Self::SquidInk => "minecraft:squid_ink",
            Self::GlowSquidInk => "minecraft:glow_squid_ink",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "minecraft:entity_effect" => Some(Self::ColoredEffect),
            "minecraft:squid_ink" => Some(Self::SquidInk),
            "minecraft:glow_squid_ink" => Some(Self::GlowSquidInk),
            _ => None,
        }
    }

    fn metadata(self, color: u32) -> ParticleMeta {
        use pumpkin_data::particle::Particle;
        let (particle, data): (_, Box<[u8]>) = match self {
            Self::ColoredEffect => (
                Particle::EntityEffect,
                Box::new((0xff00_0000 | color).to_be_bytes()),
            ),
            Self::SquidInk => (Particle::SquidInk, Box::new([])),
            Self::GlowSquidInk => (Particle::GlowSquidInk, Box::new([])),
        };
        ParticleMeta {
            particle_id: pumpkin_protocol::codec::var_int::VarInt(particle as i32),
            data,
        }
    }
}

/// One applied group and one physical radius/reapplication lifecycle, not
/// a separate entity per effect. Every member uses the established timed flags.
pub struct RegisteredCloudGroup {
    pub effects: Vec<Effect>,
    pub particle: RegisteredCloudParticle,
    pub color: u32,
    pub lifetime: i32,
    pub radius: f32,
    pub wait: i32,
    pub reapply: i32,
}

pub const MAX_REGISTERED_CLOUD_EFFECTS: usize = 8;

struct RegisteredCloud {
    effects: Vec<Effect>,
    particle: RegisteredCloudParticle,
    color: u32,
}

fn valid_effect(effect: &Effect) -> bool {
    let id = effect.effect_type.minecraft_name;
    !effect.effect_type.instantaneous
        && !effect.ambient
        && effect.show_particles
        && effect.show_icon
        && !effect.blend
        && !id.is_empty()
        && id.len() <= 256
        && (1..=72_000).contains(&effect.duration)
}

fn valid_cloud(color: u32, lifetime: i32, radius: f32, wait: i32, reapply: i32) -> bool {
    color <= 0x00ff_ffff
        && (1..=72_000).contains(&lifetime)
        && (0..lifetime).contains(&wait)
        && (1..=1200).contains(&reapply)
        && (0.5..=32.0).contains(&radius)
}

impl RegisteredCloudSpec {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.effect.effect_type.minecraft_name == self.effect_id
            && valid_effect(&self.effect)
            && valid_cloud(
                self.color,
                self.lifetime,
                self.radius,
                self.wait,
                self.reapply,
            )
    }
}

impl RegisteredCloudGroup {
    #[must_use]
    pub fn valid(&self) -> bool {
        (1..=MAX_REGISTERED_CLOUD_EFFECTS).contains(&self.effects.len())
            && self.effects.iter().enumerate().all(|(index, effect)| {
                valid_effect(effect)
                    && self.effects[..index].iter().all(|previous| {
                        previous.effect_type.minecraft_name != effect.effect_type.minecraft_name
                    })
            })
            && valid_cloud(
                self.color,
                self.lifetime,
                self.radius,
                self.wait,
                self.reapply,
            )
    }
}

fn effect_nbt(effect: &Effect, data: &mut NbtCompound) {
    data.put_string("Effect", effect.effect_type.minecraft_name.to_owned());
    data.put_int("EffectDuration", effect.duration);
    data.put_int("Amplifier", i32::from(effect.amplifier));
}

fn saved_effect(data: &NbtCompound) -> Option<Effect> {
    let id = data.get_string("Effect")?;
    let effect_type = super::effect::resolve_status_effect(id)?;
    if effect_type.minecraft_name != id {
        return None;
    }
    Some(Effect {
        effect_type,
        duration: data.get_int("EffectDuration")?,
        amplifier: u8::try_from(data.get_int("Amplifier")?).ok()?,
        ambient: false,
        show_particles: true,
        show_icon: true,
        blend: false,
    })
}

fn decode_registered_cloud(data: &NbtCompound) -> Option<(RegisteredCloudGroup, i32, f32)> {
    let (effects, particle) = match (data.get("Effects"), data.get("Particle")) {
        (None, None) => (
            vec![saved_effect(data)?],
            RegisteredCloudParticle::ColoredEffect,
        ),
        (Some(NbtTag::List(effects)), Some(NbtTag::String(particle)))
            if (1..=MAX_REGISTERED_CLOUD_EFFECTS).contains(&effects.len()) =>
        {
            let effects = effects
                .iter()
                .map(|entry| match entry {
                    NbtTag::Compound(row) => saved_effect(row),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            (effects, RegisteredCloudParticle::from_key(particle)?)
        }
        _ => return None,
    };
    let spec = RegisteredCloudGroup {
        effects,
        particle,
        color: u32::try_from(data.get_int("Color")?).ok()?,
        lifetime: data.get_int("Lifetime")?,
        radius: data.get_float("Radius")?,
        wait: data.get_int("Wait")?,
        reapply: data.get_int("Reapply")?,
    };
    let age = data.get_int("Age")?;
    let delta = data.get_float("RadiusPerTick")?;
    (spec.valid()
        && (0..spec.lifetime.saturating_add(spec.wait)).contains(&age)
        && (-32.0..=0.0).contains(&delta))
    .then_some((spec, age, delta))
}

fn encode_registered_cloud(registered: &RegisteredCloud, data: &mut NbtCompound) {
    if registered.effects.len() == 1
        && registered.particle == RegisteredCloudParticle::ColoredEffect
    {
        effect_nbt(&registered.effects[0], data);
    } else {
        data.put_list(
            "Effects",
            registered
                .effects
                .iter()
                .map(|effect| {
                    let mut row = NbtCompound::new();
                    effect_nbt(effect, &mut row);
                    NbtTag::Compound(row)
                })
                .collect(),
        );
        data.put_string("Particle", registered.particle.key().to_owned());
    }
    data.put_int("Color", registered.color as i32);
}

fn cloud_tracker_is_waiting(wait: i32, saved_age: Option<i32>) -> bool {
    saved_age.unwrap_or_default() < wait
}

impl AreaEffectCloudEntity {
    /// Create a managed cloud without publishing it to the world.
    pub fn create_registered(
        entity: Entity,
        spec: RegisteredCloudSpec,
    ) -> Option<Arc<dyn EntityBase>> {
        if !spec.valid() {
            return None;
        }
        Self::create_registered_group(
            entity,
            RegisteredCloudGroup {
                effects: vec![spec.effect],
                particle: RegisteredCloudParticle::ColoredEffect,
                color: spec.color,
                lifetime: spec.lifetime,
                radius: spec.radius,
                wait: spec.wait,
                reapply: spec.reapply,
            },
        )
    }

    /// Publish all effects and particle metadata together when the caller admits this actor.
    pub fn create_registered_group(
        entity: Entity,
        spec: RegisteredCloudGroup,
    ) -> Option<Arc<dyn EntityBase>> {
        if !spec.valid() {
            return None;
        }
        let cloud = Self::create(
            entity,
            ItemStack::EMPTY.clone(),
            Vec::new(),
            spec.lifetime,
            spec.radius,
            spec.reapply,
            spec.wait,
            0.0,
            0,
        );
        let cloud_data = cloud.cast_any().downcast_ref::<Self>()?;
        cloud_data
            .registered
            .set(RegisteredCloud {
                effects: spec.effects,
                particle: spec.particle,
                color: spec.color,
            })
            .ok()?;
        Some(cloud)
    }

    fn apply_registered(&self, registered: &RegisteredCloud, age: i32, radius: f64) {
        if age % 5 != 0 {
            return;
        }
        let pos = self.entity.pos.load();
        let aabb = BoundingBox::new(
            Vector3::new(pos.x - radius, pos.y, pos.z - radius),
            Vector3::new(pos.x + radius, pos.y + 0.5, pos.z + radius),
        );
        let world = self.entity.world.load();
        let mut candidates = world.get_entities_at_box(&aabb);
        candidates.extend(
            world
                .get_players_at_box(&aabb)
                .into_iter()
                .map(|player| player as Arc<dyn EntityBase>),
        );
        let reapply = self.reapplication_delay.load(Ordering::Relaxed);
        for candidate in candidates {
            if candidate.is_spectator() || !candidate.get_entity().is_alive() {
                continue;
            }
            let Some(living) = candidate.get_living_entity() else {
                continue;
            };
            let id = candidate.get_entity().entity_id;
            let nearby = candidate.get_entity().pos.load();
            if (nearby.x - pos.x).powi(2) + (nearby.z - pos.z).powi(2) > radius * radius {
                continue;
            }
            {
                let mut victims = self
                    .reapplication_map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if victims.contains_key(&id) {
                    continue;
                }
                victims.insert(id, reapply)
            };
            for effect in &registered.effects {
                living.add_effect_with_source(effect.clone(), Some(self));
            }
        }
    }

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
            registered: OnceLock::new(),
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
            registered: OnceLock::new(),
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
            registered: OnceLock::new(),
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

        let meta = if let Some(registered) = self.registered.get() {
            registered.particle.metadata(registered.color)
        } else if stack.item.id == pumpkin_data::item::Item::DRAGON_BREATH.id {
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
        let is_waiting = cloud_tracker_is_waiting(
            wait_time,
            self.registered
                .get()
                .map(|_| self.age.load(Ordering::Relaxed)),
        );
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
        let expired = if self.registered.get().is_some() {
            age >= self
                .wait_time
                .load(Ordering::Relaxed)
                .saturating_add(duration)
        } else {
            age > duration
        };
        if expired {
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

        if let Some(registered) = self.registered.get() {
            self.apply_registered(registered, age, f64::from(current_radius));
            return;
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

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        let Some(registered) = self.registered.get() else {
            return;
        };
        let mut data = NbtCompound::new();
        encode_registered_cloud(registered, &mut data);
        data.put_int("Age", self.age.load(Ordering::Relaxed));
        data.put_int("Lifetime", self.duration.load(Ordering::Relaxed));
        data.put_int("Wait", self.wait_time.load(Ordering::Relaxed));
        data.put_int("Reapply", self.reapplication_delay.load(Ordering::Relaxed));
        data.put_float("Radius", self.radius());
        data.put_float(
            "RadiusPerTick",
            f32::from_bits(self.radius_on_tick.load(Ordering::Relaxed)),
        );
        nbt.put(
            "moddedmc:registered_cloud",
            pumpkin_nbt::tag::NbtTag::Compound(data),
        );
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        let Some(data) = nbt.get_compound("moddedmc:registered_cloud") else {
            return;
        };
        let Some((spec, age, delta)) = decode_registered_cloud(data) else {
            // Do not silently resurrect invalid registered data as a stock cloud.
            self.duration.store(0, Ordering::Relaxed);
            return;
        };
        if self
            .registered
            .set(RegisteredCloud {
                effects: spec.effects,
                particle: spec.particle,
                color: spec.color,
            })
            .is_err()
        {
            return;
        }
        self.radius.store(spec.radius.to_bits(), Ordering::Relaxed);
        self.duration.store(spec.lifetime, Ordering::Relaxed);
        self.age.store(age, Ordering::Relaxed);
        self.wait_time.store(spec.wait, Ordering::Relaxed);
        self.reapplication_delay
            .store(spec.reapply, Ordering::Relaxed);
        self.radius_on_tick
            .store(delta.to_bits(), Ordering::Relaxed);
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

#[test]
fn registered_cloud_accepts_exact_timed_effect_and_rejects_invalid_config() {
    let mut definition = StatusEffect::POISON.clone();
    definition.minecraft_name = "test:precise_cloud";
    let custom = super::effect::register_custom_effect(definition).unwrap();
    let mut spec = RegisteredCloudSpec {
        effect: Effect {
            effect_type: custom,
            duration: 9600,
            amplifier: 1,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        },
        effect_id: "test:precise_cloud".into(),
        color: 7_853_582,
        lifetime: 12_000,
        radius: 2.0,
        wait: 0,
        reapply: 20,
    };
    assert!(spec.valid());
    spec.effect.ambient = true;
    assert!(!spec.valid());
    spec.effect.ambient = false;
    spec.effect.show_particles = false;
    assert!(!spec.valid());
    spec.effect.show_particles = true;
    spec.effect.show_icon = false;
    assert!(!spec.valid());
    spec.effect.show_icon = true;
    spec.effect.blend = true;
    assert!(!spec.valid());
    spec.effect.blend = false;
    assert!(std::ptr::eq(
        super::effect::resolve_status_effect(&spec.effect_id).unwrap(),
        custom
    ));
    spec.radius = f32::NAN;
    assert!(!spec.valid());
    spec.radius = 2.0;
    spec.effect_id = "test:wrong_effect".into();
    assert!(!spec.valid());
    spec.effect_id = "test:precise_cloud".into();
    spec.effect.effect_type = &StatusEffect::INSTANT_DAMAGE;
    assert!(!spec.valid());
}

#[test]
fn registered_cloud_tracker_resumes_full_radius_after_elapsed_wait() {
    assert!(cloud_tracker_is_waiting(10, None));
    assert!(cloud_tracker_is_waiting(10, Some(9)));
    assert!(!cloud_tracker_is_waiting(10, Some(10)));
    assert!(!cloud_tracker_is_waiting(10, Some(11)));
    assert!(!cloud_tracker_is_waiting(0, Some(0)));
}

#[test]
fn registered_cloud_round_trips_group_and_legacy_cold_records() {
    fn timed(effect_type: &'static StatusEffect, duration: i32) -> Effect {
        Effect {
            effect_type,
            duration,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        }
    }

    let mut data = NbtCompound::new();
    data.put_int("Age", 12);
    data.put_int("Lifetime", 60);
    data.put_int("Wait", 0);
    data.put_int("Reapply", 20);
    data.put_float("Radius", 1.6);
    data.put_float("RadiusPerTick", -2.0 / 60.0);
    let mut registered = RegisteredCloud {
        effects: vec![timed(&StatusEffect::BLINDNESS, 100)],
        particle: RegisteredCloudParticle::ColoredEffect,
        color: 0x001f_1f26,
    };
    let mut legacy = data.clone();
    encode_registered_cloud(&registered, &mut legacy);
    assert_eq!(legacy.get_string("Effect"), Some("minecraft:blindness"));
    assert!(legacy.get("Effects").is_none());
    let (old, age, _) = decode_registered_cloud(&legacy).unwrap();
    assert_eq!(old.effects.len(), 1);
    assert_eq!(old.effects[0].duration, 100);
    assert_eq!(age, 12);

    registered.effects.push(timed(&StatusEffect::GLOWING, 300));
    registered.particle = RegisteredCloudParticle::GlowSquidInk;
    let mut saved = data.clone();
    encode_registered_cloud(&registered, &mut saved);
    assert!(saved.get("Effect").is_none());
    let (loaded, age, delta) = decode_registered_cloud(&saved).unwrap();
    assert_eq!(loaded.particle, RegisteredCloudParticle::GlowSquidInk);
    assert_eq!(loaded.effects[1].effect_type.id, StatusEffect::GLOWING.id);
    assert_eq!(loaded.effects[1].duration, 300);
    assert_eq!(age, 12);
    assert_eq!(loaded.radius.to_bits(), 1.6f32.to_bits());
    assert_eq!(delta.to_bits(), (-2.0f32 / 60.0).to_bits());
    assert!(loaded.particle.metadata(0).data.is_empty());

    let mut bad_particle = saved.clone();
    bad_particle.put_string("Particle", "minecraft:item".into());
    assert!(decode_registered_cloud(&bad_particle).is_none());
    registered.effects.push(timed(&StatusEffect::GLOWING, 10));
    encode_registered_cloud(&registered, &mut data);
    assert!(decode_registered_cloud(&data).is_none());
}
