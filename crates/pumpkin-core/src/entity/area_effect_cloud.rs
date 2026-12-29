use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::{
    block_state::PistonBehavior,
    data_component_impl::{DataComponentImpl, PotionContentsImpl, StatusEffectInstance},
    effect::StatusEffect,
    item::Item,
    item_stack::ItemStack,
    particle::Particle,
    potion::{Effect, Potion},
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList;
use pumpkin_util::math::{boundingbox::BoundingBox, vector3::Vector3};

use crate::{
    entity::{Entity, EntityBase, projectile::owner::EntityReference},
    item::potion::{PotionApplicationSource, PotionContents},
    plugin::api::events::entity::AreaEffectCloudApplyEvent,
    server::Server,
};

type EffectEntry = (&'static StatusEffect, i32, u8, bool, bool, bool);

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

/// A lingering potion or dragon breath cloud.
pub struct AreaEffectCloudEntity {
    pub entity: Entity,
    /// Stored potion item stack (may be empty) to read effects from.
    pub item_stack: Mutex<ItemStack>,
    /// Active potion effects as tuples: (`StatusEffect`, `duration_ticks`, `amplifier`, `ambient`, `show_particles`, `show_icon`)
    pub effects: Mutex<Vec<EffectEntry>>,
    // Changing the radius also changes the hitbox and tracked data. Serialize
    // those updates with bottle use, then release the guard before notifying observers.
    pub radius: Mutex<f32>,
    pub duration: AtomicI32,
    pub age: AtomicI32,
    /// ticks between reapplications to the same entity
    pub reapplication_delay: AtomicI32,
    /// map of `entity_id` -> ticks remaining until that entity can be affected again
    pub reapplication_map: Mutex<HashMap<i32, i32>>,
    /// linear radius change per tick
    pub radius_on_tick: AtomicCell<f32>,
    /// radius change when an entity is affected
    pub radius_on_use: AtomicCell<f32>,
    /// duration change (ticks) when an entity is affected
    pub duration_on_use: AtomicI32,
    /// ticks to wait before the cloud becomes active and applies effects (grace period)
    pub wait_time: AtomicI32,
    pub owner: EntityReference,
    potion_duration_scale: AtomicCell<f32>,
    particle_power: AtomicCell<f32>,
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

    fn apply_registered(&self, registered: &RegisteredCloud, radius: f64) {
        let pos = self.entity.pos.load();
        let aabb = BoundingBox::new(
            Vector3::new(pos.x - radius, pos.y, pos.z - radius),
            Vector3::new(pos.x + radius, pos.y + 0.5, pos.z + radius),
        );
        let world = self.entity.world.load();
        let reapply = self.reapplication_delay.load(Ordering::Relaxed);
        let apply_to = |candidate: &dyn EntityBase| {
            if candidate.is_spectator() || !candidate.get_entity().is_alive() {
                return;
            }
            let Some(living) = candidate.get_living_entity() else {
                return;
            };
            let id = candidate.get_entity().entity_id;
            let nearby = candidate.get_entity().pos.load();
            if (nearby.x - pos.x).powi(2) + (nearby.z - pos.z).powi(2) > radius * radius {
                return;
            }
            {
                let mut victims = self
                    .reapplication_map
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if victims.contains_key(&id) {
                    return;
                }
                victims.insert(id, reapply)
            };
            for effect in &registered.effects {
                living.add_effect_with_source(effect.clone(), Some(self));
            }
        };
        world.visit_entities_of_type_at_box(
            &aabb,
            crate::entity::is_living_entity_type,
            |candidate| {
                apply_to(candidate.as_ref());
                std::ops::ControlFlow::Continue(())
            },
        );
        world.visit_players_at_box(&aabb, |player| {
            apply_to(player.as_ref());
            std::ops::ControlFlow::Continue(())
        });
    }

    fn write_registered_nbt(&self, nbt: &mut NbtCompound) {
        let Some(registered) = self.registered.get() else {
            return;
        };
        let mut data = NbtCompound::new();
        encode_registered_cloud(registered, &mut data);
        data.put_int("Age", self.age.load(Ordering::Relaxed));
        data.put_int("Lifetime", self.duration.load(Ordering::Relaxed));
        data.put_int("Wait", self.wait_time.load(Ordering::Relaxed));
        data.put_int("Reapply", self.reapplication_delay.load(Ordering::Relaxed));
        data.put_float(
            "Radius",
            *self.radius.lock().unwrap_or_else(PoisonError::into_inner),
        );
        data.put_float("RadiusPerTick", self.radius_on_tick.load());
        nbt.put_compound("moddedmc:registered_cloud", data);
    }

    fn read_registered_nbt(&self, nbt: &NbtCompound) {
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
        *self.radius.lock().unwrap_or_else(PoisonError::into_inner) = spec.radius;
        self.duration.store(spec.lifetime, Ordering::Relaxed);
        self.age.store(age, Ordering::Relaxed);
        self.wait_time.store(spec.wait, Ordering::Relaxed);
        self.reapplication_delay
            .store(spec.reapply, Ordering::Relaxed);
        self.radius_on_tick.store(delta);
    }

    fn effect_color(effects: &[EffectEntry]) -> i32 {
        let mut rgb = [0i64; 3];
        let mut total = 0i64;
        for &(effect, _, amplifier, _, visible, _) in effects {
            if visible {
                let weight = i64::from(amplifier) + 1;
                for (sum, shift) in rgb.iter_mut().zip([16, 8, 0]) {
                    *sum += weight * i64::from((effect.color >> shift) & 0xff);
                }
                total += weight;
            }
        }
        if total == 0 {
            return 0x385dc6;
        }
        let [r, g, b] = rgb.map(|value| (value / total) as i32);
        (r << 16) | (g << 8) | b
    }

    pub const DRAGON_BREATH_RADIUS: f32 = 3.0;
    pub const DRAGON_BREATH_END_RADIUS: f32 = 7.0;
    pub const DRAGON_BREATH_DURATION: i32 = 600;
    const MAX_RADIUS: f32 = 32.0;
    const MINIMAL_RADIUS: f32 = 0.5;

    const DEFAULT_WAIT_TIME: i32 = 20;
    const DEFAULT_REAPPLICATION_DELAY: i32 = 20;
    const DEFAULT_RADIUS: f32 = 3.0;
    const INFINITE_DURATION: i32 = -1;
    const LINGERING_DURATION_SCALE: f32 = 0.25;

    fn base(entity: Entity) -> Self {
        entity.no_physics.store(true, Ordering::Relaxed);
        Self {
            entity,
            item_stack: Mutex::new(ItemStack::new(0, &Item::GLASS_BOTTLE)),
            effects: Mutex::default(),
            radius: Mutex::new(Self::DEFAULT_RADIUS),
            duration: AtomicI32::new(Self::INFINITE_DURATION),
            age: AtomicI32::default(),
            reapplication_delay: AtomicI32::new(Self::DEFAULT_REAPPLICATION_DELAY),
            reapplication_map: Mutex::default(),
            radius_on_tick: AtomicCell::default(),
            radius_on_use: AtomicCell::default(),
            duration_on_use: AtomicI32::default(),
            wait_time: AtomicI32::new(Self::DEFAULT_WAIT_TIME),
            potion_duration_scale: AtomicCell::new(1.0),
            particle_power: AtomicCell::new(1.0),
            owner: EntityReference::none(),
            registered: OnceLock::new(),
        }
    }

    #[allow(clippy::new_ret_no_self)]
    pub fn new(entity: Entity) -> Arc<dyn EntityBase> {
        Arc::new(Self::base(entity))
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
        Arc::new(Self {
            item_stack: Mutex::new(item_stack),
            effects: Mutex::new(effects_in),
            radius: Mutex::new(radius_in),
            duration: AtomicI32::new(duration_in),
            reapplication_delay: AtomicI32::new(reapplication_delay_in),
            radius_on_tick: AtomicCell::new(-radius_in / (duration_in as f32).max(1.0)),
            radius_on_use: AtomicCell::new(radius_on_use_in),
            duration_on_use: AtomicI32::new(duration_on_use_in),
            wait_time: AtomicI32::new(wait_time_in),
            potion_duration_scale: AtomicCell::new(Self::LINGERING_DURATION_SCALE),
            ..Self::base(entity)
        })
    }

    /// Creates a Dragon's Breath cloud matching `DragonFireball.onHit`:
    /// radius grows from `3.0` to `7.0` over `600` ticks and applies Instant Damage II.
    pub fn create_dragon_breath(entity: Entity, owner: Option<&Entity>) -> Arc<dyn EntityBase> {
        let radius_per_tick = (Self::DRAGON_BREATH_END_RADIUS - Self::DRAGON_BREATH_RADIUS)
            / Self::DRAGON_BREATH_DURATION as f32;
        Self::dragon_cloud(
            entity,
            owner,
            Self::DRAGON_BREATH_DURATION,
            Self::DRAGON_BREATH_RADIUS,
            radius_per_tick,
            (1, 1),
        )
    }

    pub(crate) fn create_dragon_flame(
        entity: Entity,
        owner: &Entity,
        duration: i32,
        radius: f32,
    ) -> Arc<dyn EntityBase> {
        Self::dragon_cloud(entity, Some(owner), duration, radius, 0.0, (0, 0))
    }

    fn dragon_cloud(
        entity: Entity,
        owner: Option<&Entity>,
        duration: i32,
        radius: f32,
        radius_per_tick: f32,
        (effect_duration, amplifier): (i32, u8),
    ) -> Arc<dyn EntityBase> {
        Arc::new(Self {
            item_stack: Mutex::new(ItemStack::new(0, &Item::DRAGON_BREATH)),
            effects: Mutex::new(vec![(
                &StatusEffect::INSTANT_DAMAGE,
                effect_duration,
                amplifier,
                false,
                true,
                true,
            )]),
            radius: Mutex::new(radius),
            duration: AtomicI32::new(duration),
            radius_on_tick: AtomicCell::new(radius_per_tick),
            potion_duration_scale: AtomicCell::new(Self::LINGERING_DURATION_SCALE),
            owner: EntityReference::new(owner),
            ..Self::base(entity)
        })
    }

    pub(crate) fn shrink_for_bottle(&self) {
        self.adjust_radius(-Self::MINIMAL_RADIUS);
    }

    fn adjust_radius(&self, delta: f32) -> f32 {
        let mut radius = self.radius.lock().unwrap_or_else(PoisonError::into_inner);
        *radius = (*radius + delta).clamp(0.0, Self::MAX_RADIUS);
        self.sync_radius(radius)
    }

    fn sync_radius(&self, radius: MutexGuard<'_, f32>) -> f32 {
        let value = *radius;
        let mut dimensions = Entity::type_dimensions(self.entity.entity_type);
        dimensions.width = value * 2.0;
        let resized = self.entity.entity_dimension.load().width != dimensions.width;
        let mut metadata = SyncedActorDataList::new();
        if resized {
            self.entity
                .cold_or_init()
                .default_dimensions
                .store(Some(dimensions));
            self.entity.refresh_dimensions_into(&mut metadata, false);
        }
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::area_effect_cloud::RADIUS, value);
        // Bedrock packet observers can re-enter bottle collection.
        drop(radius);
        if resized
            && self
                .entity
                .cold()
                .and_then(|cold| cold.default_dimensions.load())
                == Some(dimensions)
        {
            self.entity.send_bedrock_actor_data(&metadata);
        }
        value
    }
}

impl EntityBase for AreaEffectCloudEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        for (name, value) in [
            ("Age", &self.age),
            ("Duration", &self.duration),
            ("WaitTime", &self.wait_time),
            ("ReapplicationDelay", &self.reapplication_delay),
            ("DurationOnUse", &self.duration_on_use),
        ] {
            nbt.put_int(name, value.load(Ordering::Relaxed));
        }
        for (name, value) in [
            ("RadiusOnUse", &self.radius_on_use),
            ("RadiusPerTick", &self.radius_on_tick),
        ] {
            nbt.put_float(name, value.load());
        }
        nbt.put_float(
            "Radius",
            *self.radius.lock().unwrap_or_else(PoisonError::into_inner),
        );
        self.owner.write_nbt(nbt, "Owner");
        let scale = self.potion_duration_scale.load();
        if scale != 1.0 {
            nbt.put_float("potion_duration_scale", scale);
        }

        let stack = self
            .item_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if stack.item.id == Item::DRAGON_BREATH.id {
            let mut particle = NbtCompound::new();
            particle.put_string(
                "type",
                format!("minecraft:{}", Particle::DragonBreath.to_name()),
            );
            particle.put_float("power", self.particle_power.load());
            nbt.put_compound("custom_particle", particle);
        }
        let contents = stack
            .get_data_component::<PotionContentsImpl>()
            .cloned()
            .unwrap_or_else(|| {
                let effects = self.effects.lock().unwrap_or_else(PoisonError::into_inner);
                PotionContentsImpl {
                    potion_id: None,
                    custom_color: None,
                    custom_effects: effects
                        .iter()
                        .map(
                            |&(effect, duration, amplifier, ambient, show_particles, show_icon)| {
                                StatusEffectInstance {
                                    effect_id: effect.minecraft_name.into(),
                                    duration,
                                    amplifier: i32::from(amplifier),
                                    ambient,
                                    show_particles,
                                    show_icon,
                                }
                            },
                        )
                        .collect(),
                    custom_name: None,
                }
            });
        if let NbtTag::Compound(mut potion) = contents.write_data() {
            if let Some(base) = contents
                .potion_id
                .and_then(|id| u8::try_from(id).ok())
                .and_then(Potion::from_id)
            {
                potion.put_string("potion", format!("minecraft:{}", base.name));
            }
            if !potion.is_empty() {
                nbt.put_compound("potion_contents", potion);
            }
        }
        self.write_registered_nbt(nbt);
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        for (name, value, default) in [
            ("Age", &self.age, 0),
            ("Duration", &self.duration, Self::INFINITE_DURATION),
            ("WaitTime", &self.wait_time, Self::DEFAULT_WAIT_TIME),
            (
                "ReapplicationDelay",
                &self.reapplication_delay,
                Self::DEFAULT_REAPPLICATION_DELAY,
            ),
            ("DurationOnUse", &self.duration_on_use, 0),
        ] {
            value.store(
                nbt.get_numeric_int(name).unwrap_or(default),
                Ordering::Relaxed,
            );
        }
        for (name, value) in [
            ("RadiusOnUse", &self.radius_on_use),
            ("RadiusPerTick", &self.radius_on_tick),
        ] {
            value.store(
                nbt.get_numeric_float(name)
                    .filter(|v| v.is_finite())
                    .unwrap_or_default(),
            );
        }
        let radius = nbt
            .get_numeric_float("Radius")
            .filter(|r| r.is_finite())
            .unwrap_or(Self::DEFAULT_RADIUS)
            .clamp(0.0, Self::MAX_RADIUS);
        *self.radius.lock().unwrap_or_else(PoisonError::into_inner) = radius;
        self.owner.set_uuid(nbt.get_uuid("Owner"));
        self.potion_duration_scale.store(
            nbt.get_numeric_float("potion_duration_scale")
                .filter(|v| v.is_finite())
                .unwrap_or(1.0),
        );
        let dragon = nbt.get_compound("custom_particle").filter(|particle| {
            particle.get_string("type").is_some_and(|name| {
                name.strip_prefix("minecraft:").unwrap_or(name) == Particle::DragonBreath.to_name()
            })
        });
        self.particle_power.store(
            dragon
                .and_then(|p| p.get_numeric_float("power"))
                .filter(|v| v.is_finite())
                .unwrap_or(1.0),
        );
        let mut stack = ItemStack::new(
            0,
            if dragon.is_some() {
                &Item::DRAGON_BREATH
            } else {
                &Item::GLASS_BOTTLE
            },
        );
        if let Some(contents) = nbt
            .get("potion_contents")
            .and_then(PotionContentsImpl::read_data)
        {
            stack.set_data_component(contents);
        }
        *self.effects.lock().unwrap_or_else(PoisonError::into_inner) =
            PotionContents::read_potion_effects(&stack);
        *self
            .item_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = stack;
        self.read_registered_nbt(nbt);
        self.init_data_tracker();
    }

    fn piston_push_reaction(&self) -> PistonBehavior {
        PistonBehavior::Ignore
    }
    fn do_water_splash_effect(&self, _caller: &dyn EntityBase) {}

    fn init_data_tracker(&self) {
        // Compute particle color
        let stack = self
            .item_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let effects = self
            .effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        let color = self.registered.get().map_or_else(
            || {
                stack
                    .get_data_component::<PotionContentsImpl>()
                    .and_then(|pc| pc.custom_color)
                    .unwrap_or_else(|| Self::effect_color(&effects))
            },
            |registered| registered.color as i32,
        ) | (0xFFi32 << 24);

        let meta = if let Some(registered) = self.registered.get() {
            registered.particle.metadata(registered.color)
        } else if stack.item.id == Item::DRAGON_BREATH.id {
            ParticleMeta {
                particle_id: pumpkin_protocol::codec::var_int::VarInt(
                    Particle::DragonBreath as i32,
                ),
                data: Box::new(self.particle_power.load().to_be_bytes()),
            }
        } else {
            // Build raw particle option bytes for ENTITY_EFFECT
            let data_bytes = color.to_be_bytes();
            ParticleMeta {
                particle_id: pumpkin_protocol::codec::var_int::VarInt(
                    Particle::EntityEffect as i32,
                ),
                data: Box::new(data_bytes),
            }
        };

        self.entity.set_synced_data(
            pumpkin_data::tracked_data::area_effect_cloud::PARTICLE,
            meta,
        );

        self.sync_radius(self.radius.lock().unwrap_or_else(PoisonError::into_inner));

        // Initial waiting flag
        let wait_time = self.wait_time.load(Ordering::Relaxed);
        let is_waiting =
            cloud_tracker_is_waiting(wait_time, Some(self.age.load(Ordering::Relaxed)));
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::area_effect_cloud::WAITING,
            is_waiting,
        );
    }

    #[allow(clippy::too_many_lines)]
    #[allow(clippy::semicolon_outside_block)]
    fn tick(&self, _caller: &dyn EntityBase, server: &Server) {
        let wait_time = self.wait_time.load(Ordering::Relaxed);
        let age = self.age.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let duration = self.duration.load(Ordering::Relaxed);
        if duration != Self::INFINITE_DURATION && age.wrapping_sub(wait_time) >= duration {
            self.entity.remove();
            return;
        }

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

        let delta = self.radius_on_tick.load();
        if delta != 0.0 && self.adjust_radius(delta) < Self::MINIMAL_RADIUS {
            self.entity.remove();
            return;
        }

        // Tick down reapplication map
        {
            let mut map = self
                .reapplication_map
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.retain(|_, v| {
                *v = v.saturating_sub(1);
                *v > 0
            });
        }

        if age % 5 != 0 {
            return;
        }
        if let Some(registered) = self.registered.get() {
            let radius = *self.radius.lock().unwrap_or_else(PoisonError::into_inner);
            self.apply_registered(registered, f64::from(radius));
            return;
        }
        let effects = self
            .effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if effects.is_empty() {
            return;
        }
        let pos = self.entity.pos.load();
        let r = *self.radius.lock().unwrap_or_else(PoisonError::into_inner) as f64;
        let world = self.entity.world.load();
        let bounds = self.entity.bounding_box.load();
        let mut candidates: Vec<Arc<dyn EntityBase>> = Vec::new();
        {
            let victims = self
                .reapplication_map
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut consider =
                |candidate: &dyn EntityBase, clone_fn: &dyn Fn() -> Arc<dyn EntityBase>| {
                    let Some(living) = candidate.get_living_entity() else {
                        return;
                    };
                    let target = living.entity.pos.load();
                    let dx = target.x - pos.x;
                    let dz = target.z - pos.z;
                    if dx * dx + dz * dz <= r * r
                        && !victims.contains_key(&living.entity.entity_id)
                        && living.is_alive()
                        && !candidate.is_spectator()
                        && living.entity.entity_type
                            != &pumpkin_data::entity::EntityType::ARMOR_STAND
                        && effects
                            .iter()
                            .any(|effect| living.can_be_affected(effect.0))
                    {
                        candidates.push(clone_fn());
                    }
                };
            world.visit_entities_of_type_at_box(
                &bounds,
                |ty| {
                    crate::entity::is_living_entity_type(ty)
                        && ty != &pumpkin_data::entity::EntityType::ARMOR_STAND
                },
                |candidate| {
                    consider(candidate.as_ref(), &|| candidate.clone());
                    std::ops::ControlFlow::Continue(())
                },
            );
            world.visit_players_at_box(&bounds, |player| {
                consider(player.as_ref(), &|| player.clone() as Arc<dyn EntityBase>);
                std::ops::ControlFlow::Continue(())
            });
        }
        if !candidates.is_empty()
            && server
                .plugin_manager
                .has_handlers::<AreaEffectCloudApplyEvent>()
            && let Some(server) = world.server.upgrade()
        {
            let ids = candidates
                .iter()
                .map(|e| e.get_entity().entity_id)
                .collect();
            let event = server.plugin_manager.fire_blocking(
                &server,
                AreaEffectCloudApplyEvent::new(self.entity.entity_id, ids),
            );
            if event.cancelled {
                return;
            }
            candidates.retain(|e| event.affected_entities.contains(&e.get_entity().entity_id));
        }

        for candidate in candidates {
            let Some(living) = candidate
                .get_living_entity()
                .filter(|living| living.is_alive())
            else {
                continue;
            };
            let ent_id = living.entity.entity_id;
            // Earlier contacts can shrink the radius before the next victim.
            let radius = f64::from(*self.radius.lock().unwrap_or_else(PoisonError::into_inner));
            let target = living.entity.pos.load();
            let dx = target.x - pos.x;
            let dz = target.z - pos.z;
            if dx * dx + dz * dz > radius * radius {
                continue;
            }

            // AreaEffectCloud applies a fixed potency throughout the disk, unlike splash potions.
            let owner = self.owner.get(&world);
            PotionContents::apply_effects_to(
                living,
                effects.clone(),
                self.potion_duration_scale.load(),
                PotionApplicationSource::AreaEffectCloud,
                Some(crate::entity::living::EffectSource {
                    direct: self,
                    owner: owner.as_deref(),
                }),
                Some(self),
            );

            // Set reapplication delay for this entity
            let delay = self.reapplication_delay.load(Ordering::Relaxed);
            self.reapplication_map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(ent_id, delay);

            // Apply radius-on-use (shrink)
            let radius_on_use = self.radius_on_use.load();
            if radius_on_use != 0.0 && self.adjust_radius(radius_on_use) < Self::MINIMAL_RADIUS {
                self.entity.remove();
                return;
            }

            // Apply duration-on-use (shorten lifespan)
            let duration_on_use = self.duration_on_use.load(Ordering::Relaxed);
            if duration_on_use != 0
                && let Ok(previous) =
                    self.duration
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |duration| {
                            (duration != Self::INFINITE_DURATION)
                                .then(|| duration.wrapping_add(duration_on_use))
                        })
                && previous.wrapping_add(duration_on_use) <= 0
            {
                self.entity.remove();
                return;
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
