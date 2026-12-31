use crate::plugin::api::events::player::player_teleport::TeleportCause;
use pumpkin_data::particle::Particle;
use pumpkin_data::potion::Effect;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::tracked_data;
use pumpkin_inventory::build_equipment_slots;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_protocol::bedrock::client::take_item_actor::CTakeItemActor;
use pumpkin_protocol::bedrock::server::actor_event::{ActorEventID, SActorEvent};
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_util::Difficulty;
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8,
    Ordering::{Relaxed, SeqCst},
};
use tracing::warn;
use uuid::Uuid;

use super::experience_orb::ExperienceOrbEntity;
use super::{Entity, EntityBase, GearDamage, NBTStorageInit};
use crate::entity::NBTStorage;
use crate::entity::ai::util::RandomExt;
use crate::entity::attributes::Modifier;
use crate::entity::attributes::ModifierOperation;
use crate::entity::attributes::{
    AttributeInstance, LazyAttributes, apply_attributes, pack_attributes,
};
use crate::entity::breath::DROWNING_INTERVAL;
use crate::entity::combat::{
    CombatRules, CombatTracker, FallLocation, death_name, knockback_after_resistance,
    living_knockback_strength,
};
use crate::entity::mob::carrier_behavior;
use crate::entity::mob::neutral::find_by_uuid;
use crate::entity::mob::{Mob, equipment::DEFAULT_EQUIPMENT_DROP_CHANCE};
use crate::entity::player::statistics::{CustomStatistic, StatisticCategory};
use crate::server::Server;
use crate::world::loot::LootContextParameters;
use crossbeam::atomic::AtomicCell;
use pumpkin_data::AttributeModifierSlot;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::block_properties::{LadderLikeProperties, OakTrapdoorLikeProperties};
use pumpkin_data::data_component_impl::Operation;
use pumpkin_data::data_component_impl::food::{ConsumableImpl, ConsumeAnimation, ConsumeEffect};
use pumpkin_data::data_component_impl::{
    AttributeModifiersImpl, BlocksAttacksImpl, DeathProtectionImpl, EnchantmentsImpl,
    EquipmentSlot, EquippableImpl, FoodImpl, UseRemainderImpl,
};
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::{EntityPose, EntityStatus, EntityType};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::game_rules::{GameRule, GameRuleValue};
use pumpkin_data::item_stack::{DamageResult, ItemStack};
use pumpkin_data::sound::SoundCategory;
use pumpkin_data::{Block, Enchantment};
use pumpkin_data::{damage::DamageType, sound::Sound};
use pumpkin_inventory::entity_equipment::EntityEquipment;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CHurtAnimation, CSwingArm, CTakeItemEntity};
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{CSetEquipment, MetadataSerializer},
    ser::{NetworkWriteExt, WritingError},
};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use rand::RngExt;

mod potion_checkpoint;
pub use potion_checkpoint::{ConsumptionFeedback, PreparedConsumption};

/// Observe a real incoming living hit after immunity and fire rules, before mitigation.
type IncomingDamageObserver =
    fn(&dyn EntityBase, DamageType, f32, Option<&dyn EntityBase>, Option<&dyn EntityBase>);
static INCOMING_DAMAGE_OBSERVER: std::sync::OnceLock<IncomingDamageObserver> =
    std::sync::OnceLock::new();

pub fn install_incoming_damage_observer(observer: IncomingDamageObserver) -> bool {
    INCOMING_DAMAGE_OBSERVER.set(observer).is_ok()
}

/// Composition rule for a complete, actually worn armor set in head/chest/legs/feet order.
/// It must be read-only. No equipment lock is held while invoking it.
pub type ArmorSetFireImmunityHook = fn(&[ItemStack; 4]) -> bool;

static ARMOR_SET_FIRE_IMMUNITY: std::sync::OnceLock<ArmorSetFireImmunityHook> =
    std::sync::OnceLock::new();

pub fn install_armor_set_fire_immunity_hook(hook: ArmorSetFireImmunityHook) -> bool {
    ARMOR_SET_FIRE_IMMUNITY.set(hook).is_ok()
}

pub(super) fn armor_set_grants_fire_immunity(living: &LivingEntity) -> bool {
    let Some(hook) = ARMOR_SET_FIRE_IMMUNITY.get() else {
        return false;
    };
    let equipment = living
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let slots = [
        EquipmentSlot::HEAD,
        EquipmentSlot::CHEST,
        EquipmentSlot::LEGS,
        EquipmentSlot::FEET,
    ];
    let [Some(head), Some(chest), Some(legs), Some(feet)] =
        slots.map(|slot| equipment.equipment.get(&slot))
    else {
        return false;
    };
    let armor = [head.clone(), chest.clone(), legs.clone(), feet.clone()];
    drop(equipment);
    hook(&armor)
}

pub(super) fn same_equipped_stack(stack: &ItemStack, expected: &[u8]) -> bool {
    stack
        .to_nbt()
        .is_some_and(|value| pumpkin_nbt::Nbt::from(value).write_canonical().as_ref() == expected)
}

/// One ordinary wear attempt against an exact currently equipped armor stack.
pub fn damage_equipped_armor_exact(
    base: &dyn EntityBase,
    slot: &EquipmentSlot,
    expected: &[u8],
    amount: i32,
) -> bool {
    let Some(living) = base.get_living_entity() else {
        return false;
    };
    if !matches!(
        slot,
        EquipmentSlot::Head(_)
            | EquipmentSlot::Chest(_)
            | EquipmentSlot::Legs(_)
            | EquipmentSlot::Feet(_)
    ) || !(1..=1024).contains(&amount)
        || expected.is_empty()
        || !living.is_alive()
        || living.entity.is_removed()
    {
        return false;
    }
    if let Some(player) = base.get_player() {
        return player.damage_item_in_slot_matching(slot, amount, Some(expected));
    }
    living.damage_mob_equipment(&living.entity.world.load(), slot, amount, Some(expected))
}

fn wear_current_mob_slot(
    equipment: &mut EntityEquipment,
    slot: &EquipmentSlot,
    amount: i32,
    expected: Option<&[u8]>,
) -> Option<(ItemStack, DamageResult)> {
    let mut stack = equipment.get(slot);
    if expected.is_some_and(|saved| !same_equipped_stack(&stack, saved)) {
        return None;
    }
    let result = stack.damage_item(amount);
    if result == DamageResult::Untouched {
        return None;
    }
    equipment.put(slot, stack.clone());
    Some((stack, result))
}

#[test]
fn actual_armor_slot_refuses_replaced_damage_component_and_breaks_only_its_current_item() {
    use pumpkin_data::item::Item;
    let slot = EquipmentSlot::CHEST;
    let mut gear = EntityEquipment::default();
    let mut chest = ItemStack::new(1, &Item::IRON_CHESTPLATE);
    let old = pumpkin_nbt::Nbt::from(chest.to_nbt().unwrap()).write_canonical();
    chest.set_damage(chest.get_max_damage().unwrap() - 1);
    let current = pumpkin_nbt::Nbt::from(chest.to_nbt().unwrap()).write_canonical();
    gear.put(&slot, chest);
    gear.put(&EquipmentSlot::FEET, ItemStack::new(1, &Item::IRON_BOOTS));
    assert!(wear_current_mob_slot(&mut gear, &slot, 1, Some(&old)).is_none());
    assert!(same_equipped_stack(&gear.get(&slot), &current));
    assert!(matches!(
        wear_current_mob_slot(&mut gear, &slot, 1, Some(&current)),
        Some((_, DamageResult::Broken))
    ));
    assert!(gear.get(&slot).is_empty());
    assert_eq!(gear.get(&EquipmentSlot::FEET).item.id, Item::IRON_BOOTS.id);
}

/// Use the same bounds for ordinary health changes and an already-observed NBT reload.
const fn bounded_living_health(value: f32, maximum: f32) -> f32 {
    value.max(0.0).min(maximum)
}

/// Restore one bounded value to both native storage and Java tracking metadata.
fn restore_living_health(
    health: &AtomicCell<f32>,
    metadata: &super::synched_entity_data::SynchedEntityData,
    nbt: &NbtCompound,
    maximum: f32,
) {
    let saved = nbt.get_numeric_float("Health").unwrap_or(maximum);
    let value = bounded_living_health(saved, maximum);
    health.store(value);
    metadata.set(tracked_data::living_entity::DATA_HEALTH_ID, value);
}

#[test]
fn restored_living_health_keeps_exact_native_value_and_tracking_snapshot()
-> Result<(), WritingError> {
    use pumpkin_protocol::java::client::play::Metadata;
    use pumpkin_util::version::JavaMinecraftVersion;

    let version = JavaMinecraftVersion::V_26_3;
    let tracked = tracked_data::living_entity::DATA_HEALTH_ID;
    let expected = |value: f32| -> Result<Vec<u8>, WritingError> {
        let mut packet = Vec::new();
        Metadata::new(tracked, value).write(&mut packet, &version)?;
        packet.push(255);
        Ok(packet)
    };

    let health = AtomicCell::new(16.0f32);
    let metadata = super::synched_entity_data::SynchedEntityData::new();
    metadata.define(tracked, 16.0f32);
    let mut nbt = NbtCompound::new();
    // The loaded cap is 30, not the carrier/tracker's initial 16. Alternate values
    // so every iteration also verifies an actual dirty update to an existing observer.
    for (tag, value) in [
        (NbtTag::Float(30.0), 30.0f32),
        (NbtTag::Float(23.0), 23.0),
        (NbtTag::Float(0.0), 0.0),
        (NbtTag::Int(99), 30.0),
        (NbtTag::Float(-3.0), 0.0),
        (NbtTag::String("42".into()), 30.0),
        (NbtTag::Float(f32::NAN), 0.0),
        (NbtTag::Float(f32::INFINITY), 30.0),
        (NbtTag::Float(f32::NEG_INFINITY), 0.0),
    ] {
        nbt.put("Health", tag);
        restore_living_health(&health, &metadata, &nbt, 30.0);
        assert_eq!(health.load().to_bits(), value.to_bits());
        let packet = expected(value)?;
        assert_eq!(
            metadata.pack_dirty_for_version(&version).as_deref(),
            Some(packet.as_slice())
        );
        metadata.clear_dirty();
        assert!(!metadata.is_dirty());
        assert_eq!(
            metadata
                .get_non_default_values_for_version(&version)
                .as_deref(),
            Some(packet.as_slice())
        );
    }

    // A fresh tracker on cold load must publish the actual persisted value,
    // not a carrier default; a missing Health still uses the existing fallback.
    let cold = super::synched_entity_data::SynchedEntityData::new();
    nbt.put("Health", NbtTag::Float(23.0));
    restore_living_health(&health, &cold, &nbt, 30.0);
    let packet = expected(23.0)?;
    assert_eq!(health.load().to_bits(), 23.0f32.to_bits());
    assert_eq!(
        cold.get_non_default_values_for_version(&version).as_deref(),
        Some(packet.as_slice())
    );
    restore_living_health(&health, &cold, &NbtCompound::new(), 12.5);
    let packet = expected(12.5)?;
    assert_eq!(health.load().to_bits(), 12.5f32.to_bits());
    assert_eq!(
        cold.get_non_default_values_for_version(&version).as_deref(),
        Some(packet.as_slice())
    );
    Ok(())
}

/// A hit that passed native active-item, direction, damage-type and piercing checks.
pub struct ItemBlockingHit<'a> {
    pub defender: &'a dyn EntityBase,
    pub attacker: Option<&'a dyn EntityBase>,
    pub direct: Option<&'a dyn EntityBase>,
    pub item: &'static pumpkin_data::item::Item,
    pub hand: Hand,
    pub damage_type: &'a DamageType,
    pub incoming: f32,
    pub blocked: f32,
    pub wear: i32,
    pub disable_ticks: i32,
}

/// Native block adjustment and an optional separate hit without a source entity.
pub struct ItemBlockingResult {
    pub blocked: f32,
    pub wear: i32,
    pub secondary: Option<(DamageType, f32)>,
}

type ItemBlockingHook = fn(&ItemBlockingHit<'_>) -> ItemBlockingResult;
static ITEM_BLOCKING_HOOK: std::sync::OnceLock<ItemBlockingHook> = std::sync::OnceLock::new();

/// Register policy for a natively resolved blocking hit.
pub fn install_item_blocking_hook(hook: ItemBlockingHook) -> bool {
    ITEM_BLOCKING_HOOK.set(hook).is_ok()
}

type EquipmentDropHook =
    fn(&ItemStack, &EquipmentSlot, bool, u32, &mut dyn FnMut() -> u64) -> Option<bool>;
static EQUIPMENT_DROP_HOOK: std::sync::OnceLock<EquipmentDropHook> = std::sync::OnceLock::new();

/// Override the native drop decision for a saved equipment stack.
///
/// Returning None delegates to vanilla. True drops the stack intact, respecting vanishing.
/// The hook receives the lethal cause's player flag and looting level, and must be pure.
pub fn install_equipment_drop_hook(hook: EquipmentDropHook) -> bool {
    EQUIPMENT_DROP_HOOK.set(hook).is_ok()
}

type ArmorWearHook = fn(&dyn EntityBase, DamageType, f32);
static ARMOR_WEAR_HOOK: std::sync::OnceLock<ArmorWearHook> = std::sync::OnceLock::new();

/// Install the native hook for equipment stored outside the carrier's inventory.
pub fn install_armor_wear_hook(hook: ArmorWearHook) -> bool {
    ARMOR_WEAR_HOOK.set(hook).is_ok()
}

type DeathTickHook = fn(&dyn EntityBase, u8);
static DEATH_TICK_HOOK: std::sync::OnceLock<DeathTickHook> = std::sync::OnceLock::new();

type LivingFallHook = fn(&dyn EntityBase, f64) -> f64;
static LIVING_FALL_HOOK: std::sync::OnceLock<LivingFallHook> = std::sync::OnceLock::new();

/// Adjust a living entity's fall before immunity, passenger propagation and damage.
pub fn install_living_fall_hook(hook: LivingFallHook) -> bool {
    LIVING_FALL_HOOK.set(hook).is_ok()
}

type EquipmentDropPolicy = fn(&ItemStack, bool, u32) -> Option<f32>;
static EQUIPMENT_DROP_POLICY: std::sync::OnceLock<EquipmentDropPolicy> = std::sync::OnceLock::new();

/// A content item can override the default equipment drop chance and preserve its full stack.
pub fn install_equipment_drop_policy(hook: EquipmentDropPolicy) -> bool {
    EQUIPMENT_DROP_POLICY.set(hook).is_ok()
}

/// The actual lethal actor's native player class, not historical kill credit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EquipmentDropActorKind {
    NonPlayer,
    ClientBackedPlayer,
    SimulatedPlayer,
}

type EquipmentDropActorPolicy = fn(&ItemStack, EquipmentDropActorKind, u32) -> Option<f32>;
static EQUIPMENT_DROP_ACTOR_POLICY: std::sync::OnceLock<EquipmentDropActorPolicy> =
    std::sync::OnceLock::new();

/// A pure owned-equipment chance rule with the actual lethal actor class.
/// The original equipment override and legacy chance rule remain available.
pub fn install_equipment_drop_actor_policy(hook: EquipmentDropActorPolicy) -> bool {
    EQUIPMENT_DROP_ACTOR_POLICY.set(hook).is_ok()
}

const fn equipment_drop_actor_kind(
    client: Option<&crate::net::ClientPlatform>,
) -> EquipmentDropActorKind {
    use crate::net::ClientPlatform;
    match client {
        None => EquipmentDropActorKind::NonPlayer,
        Some(ClientPlatform::Java(_) | ClientPlatform::Bedrock(_)) => {
            EquipmentDropActorKind::ClientBackedPlayer
        }
        Some(ClientPlatform::SimulatedPlayer(_)) => EquipmentDropActorKind::SimulatedPlayer,
    }
}

fn resolve_equipment_drop_decision(
    content_item: bool,
    override_drop: impl FnOnce() -> Option<bool>,
    actor_chance: impl FnOnce() -> Option<f32>,
    legacy_chance: impl FnOnce() -> Option<f32>,
    random: impl FnOnce() -> f32,
) -> Option<bool> {
    override_drop().or_else(|| {
        if !content_item {
            return None;
        }
        actor_chance()
            .or_else(legacy_chance)
            .map(|chance| random() < chance.clamp(0.0, 1.0))
    })
}

/// Observe the native death animation counter before entity removal.
pub fn install_death_tick_hook(hook: DeathTickHook) -> bool {
    DEATH_TICK_HOOK.set(hook).is_ok()
}

pub(crate) fn notify_death_tick(caller: &dyn EntityBase, time: u8) {
    if !caller.get_entity().is_removed()
        && let Some(hook) = DEATH_TICK_HOOK.get()
    {
        hook(caller, time);
    }
}

/// Presentation of native mob loot released after the death animation.
#[derive(Clone, Copy)]
pub struct DeathDropOptions {
    pub no_gravity: bool,
    pub glowing: bool,
    pub unlimited_lifetime: bool,
    pub extended_lifetime: bool,
    pub pickup_delay: u8,
    pub experience_override: Option<u16>,
    /// Keep native XP at the kill even when the items are delayed.
    pub immediate_experience: bool,
}

/// Presentation applied to native item stacks published immediately during a mob's death.
#[derive(Clone, Copy, Default)]
pub struct ImmediateDeathDropOptions {
    pub glowing: bool,
    pub extended_lifetime: bool,
}

struct DelayedDeathLoot {
    options: DeathDropOptions,
    items: Vec<ItemStack>,
    experience: u32,
    position: Option<Vector3<f64>>,
}

impl DelayedDeathLoot {
    fn write(&self, duration: u8) -> NbtCompound {
        let mut tag = NbtCompound::new();
        tag.put_bool("NoGravity", self.options.no_gravity);
        tag.put_bool("Glowing", self.options.glowing);
        tag.put_bool("UnlimitedLifetime", self.options.unlimited_lifetime);
        tag.put_bool("ExtendedLifetime", self.options.extended_lifetime);
        tag.put_short("PickupDelay", i16::from(self.options.pickup_delay));
        tag.put_short("Duration", i16::from(duration));
        tag.put_long("Experience", i64::from(self.experience));
        tag.put_list(
            "Items",
            self.items
                .iter()
                .filter_map(ItemStack::to_nbt)
                .map(NbtTag::Compound)
                .collect(),
        );
        tag
    }

    fn read(tag: &NbtCompound) -> Self {
        Self {
            options: DeathDropOptions {
                no_gravity: tag.get_bool("NoGravity").unwrap_or_default(),
                glowing: tag.get_bool("Glowing").unwrap_or_default(),
                unlimited_lifetime: tag.get_bool("UnlimitedLifetime").unwrap_or_default(),
                extended_lifetime: tag.get_bool("ExtendedLifetime").unwrap_or_default(),
                experience_override: None,
                immediate_experience: false,
                pickup_delay: tag
                    .get_short("PickupDelay")
                    .and_then(|delay| u8::try_from(delay).ok())
                    .unwrap_or(super::item::ItemEntity::DEFAULT_PICKUP_DELAY),
            },
            items: tag
                .get_list("Items")
                .unwrap_or_default()
                .iter()
                .filter_map(NbtTag::extract_compound)
                .filter_map(ItemStack::read_item_stack)
                .collect(),
            experience: tag
                .get_long("Experience")
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or_default(),
            position: None,
        }
    }
}

#[derive(Clone, Copy)]
struct LastHurtByMob {
    uuid: Uuid,
    entity_id: i32,
    game_time: i64,
}

/// Rarely written `LivingEntity` state, boxed on first write.
#[derive(Default)]
pub(super) struct ColdLivingState {
    delayed_death_loot: Option<DelayedDeathLoot>,
    immediate_death_drop_options: Option<ImmediateDeathDropOptions>,
    pub(super) last_damage_type: Option<DamageType>,
    /// Modifier ids applied from the current item in each equipment slot.
    /// Used to remove them on unequip without the previous stack.
    equipment_attribute_modifier_ids: FxHashMap<EquipmentSlot, Vec<(u8, String)>>,
    recent_kinetic_enemies: FxHashMap<i32, i32>,
    /// Effects queued behind the active one of the same type, nearest first.
    /// Lock `cold` after `active_effects`.
    pub(super) hidden_effects: FxHashMap<&'static StatusEffect, Vec<Effect>>,
    auto_spin_attack_item_stack: Option<(ItemStack, Option<EquipmentSlot>)>,
    auto_spin_attack_ticks: i32,
    auto_spin_attack_dmg: f32,
    last_hurt_by_mob: Option<LastHurtByMob>,
    last_hurt_by_mob_timestamp: i32,
    last_hurt_mob: Option<(i32, i64)>,
    last_hurt_by_player: Option<Uuid>,
    last_hurt_by_player_memory_time: i32,
    current_impulse_impact_pos: Option<Vector3<f64>>,
    current_impulse_context_reset_grace_time: i32,
    /// Tracks combat entries, assisted falls, kill credit, and death messages.
    combat_tracker: CombatTracker,
}

pub type ActiveLocationEffects = FxHashMap<
    crate::enchantment::helper::ActiveLocationEffectKey,
    &'static pumpkin_data::Enchantment,
>;

/// Represents a living entity within the game world.
///
/// This struct encapsulates the core properties and behaviors of living entities, including players, mobs, and other creatures.
#[repr(C)]
pub struct LivingEntity {
    /// The underlying entity object, providing basic entity information and functionality.
    pub entity: Entity,
    /// Tracks the remaining time until the entity can regenerate health.
    pub hurt_cooldown: AtomicI32,
    /// Arrows sticking out of the entity, synced so the client renders them.
    arrow_count: AtomicI32,
    remove_arrow_time: AtomicI32,
    stinger_count: AtomicI32,
    remove_stinger_time: AtomicI32,
    /// Stores the amount of damage the entity last received.
    pub last_damage_taken: AtomicCell<f32>,
    /// The current health level of the entity.
    pub health: AtomicCell<f32>,
    /// The current absorption (yellow hearts) on the entity.
    pub absorption: AtomicCell<f32>,
    pub item_use_time: AtomicI32,
    /// Initial duration of the current use, for elapsed-tick callbacks.
    pub item_use_duration: AtomicI32,
    /// Original selected slot for a content main-hand use; MAX otherwise.
    pub content_use_slot: AtomicU8,
    /// A content block whose interaction continues while the native hand is active.
    pub content_block_use: AtomicCell<Option<(BlockPos, u32)>>,
    pub item_in_use: std::sync::Mutex<Option<ItemStack>>,
    pub active_hand: std::sync::Mutex<Option<Hand>>,
    pub death_time: AtomicU8,
    /// Cold per-mob state (delayed death loot, last damage type, equipment attribute modifier ids)
    /// allocated lazily on first write to keep `LivingEntity` compact.
    pub(super) cold: std::sync::OnceLock<Box<std::sync::Mutex<ColdLivingState>>>,
    /// Number of ticks before a dead non-player entity is removed.
    pub death_animation_ticks: AtomicU8,
    /// Indicates whether the entity is dead. (`on_death` called)
    pub dead: AtomicBool,
    pub active_effects: std::sync::Mutex<FxHashMap<&'static StatusEffect, Effect>>,
    // Only effects observed during Bedrock pairing need an identity. Lock after active_effects.
    pairing_effects: std::sync::Mutex<FxHashMap<u8, Arc<()>>>,
    pub active_location_effects: std::sync::Mutex<ActiveLocationEffects>,
    reported_equipment: std::sync::Mutex<FxHashMap<EquipmentSlot, ItemStack>>,
    refreshing_location_effects: AtomicBool,
    pending_location_refresh: std::sync::Mutex<Vec<EquipmentSlot>>,
    /// Effects queued behind the active one of the same type, nearest first. Lock after `active_effects`.
    pub hidden_effects: std::sync::Mutex<FxHashMap<&'static StatusEffect, Vec<Effect>>>,
    pub entity_equipment: Arc<std::sync::Mutex<EntityEquipment>>,
    pub equipment_drop_chances: std::sync::Mutex<FxHashMap<EquipmentSlot, f32>>,
    pub movement_input: AtomicCell<Vector3<f64>>,
    speed: AtomicCell<f32>,
    pub equipment_slots: Arc<FxHashMap<usize, EquipmentSlot>>,

    pub jumping: AtomicBool,
    pub(super) worn_lava_floor: AtomicBool,
    /// Air movement keeps its horizontal speed and skips drag, used during long jumps.
    pub discard_friction: AtomicBool,

    pub jumping_cooldown: AtomicU8,

    pub climbing: AtomicBool,

    /// The position where the entity was last climbing, used for death messages
    pub climbing_pos: AtomicCell<Option<BlockPos>>,

    /// Entity id of the last damage source's causing entity, 0 when it had none.
    last_damage_attacker: AtomicI32,
    last_damage_stamp: std::sync::atomic::AtomicI64,

    /// The entity ID of the living entity this one last hurt, 0 when there is none.
    pub last_attacking_id: AtomicI32,
    /// The tick at which this entity last attacked something (entity age).
    pub last_attack_time: AtomicI32,

    pub no_action_time: AtomicI32,

    water_movement_speed_multiplier: f32,
    livings_flags: AtomicU8,
    /// Bitmask of active optional combat/impulse/spin fields in `cold` for lock-free fast paths.
    cold_active: AtomicU8,

    /// The last block position the entity occupied, used to trigger location changed effects.
    pub last_block_pos: AtomicCell<Option<BlockPos>>,

    /// The attributes of the entity
    pub attributes: LazyAttributes,
}

#[derive(Clone)]
struct EffectParticle {
    particle_id: VarInt,
    color: Option<i32>,
}

#[derive(Clone)]
struct EffectParticles(Vec<EffectParticle>);

impl MetadataSerializer for EffectParticles {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &pumpkin_util::version::JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let count = i32::try_from(self.0.len())
            .map_err(|_| WritingError::Message("Too many effect particles".into()))?;
        writer.write_var_int(&VarInt(count))?;
        for particle in &self.0 {
            writer.write_var_int(&particle.particle_id)?;
            if let Some(color) = particle.color {
                writer.write_i32(color)?;
            }
        }
        Ok(())
    }
}

impl EffectParticle {
    fn from_effect(effect: &Effect) -> Self {
        let own_particle = [
            (&StatusEffect::FREEZING, Particle::Freezing),
            (&StatusEffect::INFESTED, Particle::Infested),
            (&StatusEffect::OOZING, Particle::ItemSlime),
            (&StatusEffect::WEAVING, Particle::ItemCobweb),
            (&StatusEffect::WIND_CHARGED, Particle::SmallGust),
            (&StatusEffect::TRIAL_OMEN, Particle::TrialOmen),
            (&StatusEffect::RAID_OMEN, Particle::RaidOmen),
        ]
        .into_iter()
        .find_map(|(effect_type, particle)| {
            (effect.effect_type == effect_type).then_some(particle)
        });

        own_particle.map_or(
            Self {
                particle_id: VarInt(Particle::EntityEffect as i32),
                color: Some(
                    (((if effect.ambient { 38 } else { 255 }) as u32) << 24
                        | effect.effect_type.color as u32) as i32,
                ),
            },
            |particle| Self {
                particle_id: VarInt(particle as i32),
                color: None,
            },
        )
    }
}

/// Apply the native entity-pushing rules for lightweight team collision snapshots.
#[must_use]
pub fn is_allowed_by_team_collision_rules(
    own_team: Option<&crate::world::scoreboard::TeamCollisionInfo>,
    their_team: Option<&crate::world::scoreboard::TeamCollisionInfo>,
) -> bool {
    use crate::world::scoreboard::CollisionRule;

    let own_rule = own_team.map_or(CollisionRule::Always, |team| team.collision_rule);
    let their_rule = their_team.map_or(CollisionRule::Always, |team| team.collision_rule);

    if own_rule == CollisionRule::Never || their_rule == CollisionRule::Never {
        return false;
    }

    let same_team = own_team
        .zip(their_team)
        .is_some_and(|(own, their)| own.name == their.name);

    if (own_rule == CollisionRule::PushOwnTeam || their_rule == CollisionRule::PushOwnTeam)
        && same_team
    {
        return false;
    }

    (own_rule != CollisionRule::PushOtherTeams && their_rule != CollisionRule::PushOtherTeams)
        || same_team
}

/// Apply the native entity-pushing rules for the two scoreboard teams.
#[must_use]
pub fn is_allowed_by_team_rules(
    own_team: Option<&crate::world::scoreboard::Team>,
    their_team: Option<&crate::world::scoreboard::Team>,
) -> bool {
    use crate::world::scoreboard::CollisionRule;

    let own_rule = own_team.map_or(CollisionRule::Always, |team| team.collision_rule);
    let their_rule = their_team.map_or(CollisionRule::Always, |team| team.collision_rule);

    if own_rule == CollisionRule::Never || their_rule == CollisionRule::Never {
        return false;
    }

    let same_team = own_team
        .zip(their_team)
        .is_some_and(|(own, their)| own.name == their.name);

    if (own_rule == CollisionRule::PushOwnTeam || their_rule == CollisionRule::PushOwnTeam)
        && same_team
    {
        return false;
    }

    (own_rule != CollisionRule::PushOtherTeams && their_rule != CollisionRule::PushOtherTeams)
        || same_team
}

/// Who an instant effect came from: the potion or cloud, and who threw or placed it.
#[derive(Clone, Copy)]
pub struct EffectSource<'a> {
    pub direct: &'a dyn EntityBase,
    pub owner: Option<&'a dyn EntityBase>,
}

fn default_equipment_slots() -> Arc<FxHashMap<usize, EquipmentSlot>> {
    static SLOTS: std::sync::LazyLock<Arc<FxHashMap<usize, EquipmentSlot>>> =
        std::sync::LazyLock::new(|| Arc::new(build_equipment_slots()));
    SLOTS.clone()
}

impl LivingEntity {
    pub(crate) const DEFAULT_OFF_GROUND_SPEED: f64 = 0.02;
    pub(crate) const FRICTION_SPEED_THRESHOLD: f64 = 0.6;

    pub fn is_dead_or_dying(&self) -> bool {
        self.health.load() <= 0.0 || self.dead.load(Relaxed)
    }

    pub fn get_speed(&self) -> f32 {
        self.speed.load()
    }

    pub fn set_speed(&self, speed: f32) {
        self.speed.store(speed);
    }

    const USING_ITEM_FLAG: u8 = 1;
    const OFF_HAND_ACTIVE_FLAG: u8 = 2;
    const RANDOM_TELEPORT_ATTEMPTS: usize = 16;
    const USING_RIPTIDE_FLAG: u8 = 4;

    const COLD_HURT_BY_MOB: u8 = 1 << 0;
    const COLD_HURT_MOB: u8 = 1 << 1;
    const COLD_HURT_BY_PLAYER: u8 = 1 << 2;
    const COLD_IMPULSE: u8 = 1 << 3;
    const COLD_AUTO_SPIN: u8 = 1 << 4;
    const COLD_ACTIVE_EFFECTS: u8 = 1 << 5;
    pub(crate) const COLD_LOCATION_EFFECTS: u8 = 1 << 6;

    #[inline]
    pub(crate) fn has_location_effects(&self) -> bool {
        (self.cold_active.load(Ordering::Acquire) & Self::COLD_LOCATION_EFFECTS) != 0
    }

    #[inline]
    pub(crate) fn set_has_location_effects(&self, has: bool) {
        if has {
            self.cold_active
                .fetch_or(Self::COLD_LOCATION_EFFECTS, Ordering::Release);
        } else {
            self.cold_active
                .fetch_and(!Self::COLD_LOCATION_EFFECTS, Ordering::Release);
        }
    }

    #[must_use]
    pub fn has_active_effects(&self) -> bool {
        (self.cold_active.load(Ordering::Acquire) & Self::COLD_ACTIVE_EFFECTS) != 0
    }

    pub(crate) fn set_has_active_effects(&self, has_effects: bool) {
        if has_effects {
            self.cold_active
                .fetch_or(Self::COLD_ACTIVE_EFFECTS, Ordering::Release);
        } else {
            self.cold_active
                .fetch_and(!Self::COLD_ACTIVE_EFFECTS, Ordering::Release);
        }
    }

    #[must_use]
    pub fn is_auto_spin_attack(&self) -> bool {
        (self.livings_flags.load(Relaxed) & Self::USING_RIPTIDE_FLAG) != 0
    }

    pub fn start_auto_spin_attack(
        &self,
        activation_ticks: i32,
        dmg: f32,
        item_stack: ItemStack,
        slot: Option<EquipmentSlot>,
    ) {
        let mut cold = self.cold_lock_or_init();
        cold.auto_spin_attack_ticks = activation_ticks;
        cold.auto_spin_attack_dmg = dmg;
        cold.auto_spin_attack_item_stack = Some((item_stack, slot));
        drop(cold);
        if activation_ticks > 0 {
            self.cold_active.fetch_or(Self::COLD_AUTO_SPIN, Relaxed);
        } else {
            self.cold_active.fetch_and(!Self::COLD_AUTO_SPIN, Relaxed);
        }
        self.set_living_flag(Self::USING_RIPTIDE_FLAG, true);
    }

    #[inline]
    pub(super) fn cold_lock(&self) -> Option<std::sync::MutexGuard<'_, ColdLivingState>> {
        self.cold.get().map(|cold| {
            cold.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    #[inline]
    pub(super) fn cold_lock_or_init(&self) -> std::sync::MutexGuard<'_, ColdLivingState> {
        self.cold
            .get_or_init(|| Box::new(std::sync::Mutex::new(ColdLivingState::default())))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn auto_spin_attack_dmg(&self) -> f32 {
        if (self.cold_active.load(Relaxed) & Self::COLD_AUTO_SPIN) == 0 {
            return 0.0;
        }
        self.cold_lock()
            .map_or(0.0, |cold| cold.auto_spin_attack_dmg)
    }

    #[must_use]
    pub fn auto_spin_attack_item_stack(&self) -> Option<(ItemStack, Option<EquipmentSlot>)> {
        self.cold_lock()
            .and_then(|cold| cold.auto_spin_attack_item_stack.clone())
    }

    pub fn stop_auto_spin_attack(&self) {
        self.cold_active.fetch_and(!Self::COLD_AUTO_SPIN, Relaxed);
        self.set_living_flag(Self::USING_RIPTIDE_FLAG, false);
        if let Some(mut cold) = self.cold_lock() {
            cold.auto_spin_attack_ticks = 0;
            cold.auto_spin_attack_dmg = 0.0;
            cold.auto_spin_attack_item_stack = None;
        }
    }

    fn decrement_auto_spin_attack_ticks(&self) -> bool {
        if (self.cold_active.load(Relaxed) & Self::COLD_AUTO_SPIN) == 0 {
            return false;
        }
        let Some(mut cold) = self.cold_lock() else {
            self.cold_active.fetch_and(!Self::COLD_AUTO_SPIN, Relaxed);
            return false;
        };
        if cold.auto_spin_attack_ticks > 0 {
            cold.auto_spin_attack_ticks -= 1;
            true
        } else {
            self.cold_active.fetch_and(!Self::COLD_AUTO_SPIN, Relaxed);
            false
        }
    }

    /// Vanilla `LivingEntity.checkAutoSpinAttack`.
    pub(crate) fn check_auto_spin_attack(
        &self,
        caller: &dyn EntityBase,
        old_box: BoundingBox,
        current_box: BoundingBox,
    ) {
        let minmax = old_box.minmax(&current_box);
        let world = self.entity.world.load();
        let mut saw_any = false;
        let mut hit_living: Option<Arc<dyn EntityBase>> = None;
        world.visit_entities_at_box(&minmax, |e| {
            let ent = e.get_entity();
            if ent.entity_id != self.entity.entity_id && !e.is_spectator() {
                saw_any = true;
                if e.get_living_entity().is_some() {
                    hit_living = Some(e);
                    return std::ops::ControlFlow::Break(());
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        if hit_living.is_none() {
            world.visit_players_at_box(&minmax, |player| {
                let ent = player.get_entity();
                if ent.entity_id != self.entity.entity_id && !player.is_spectator() {
                    saw_any = true;
                    hit_living = Some(player.clone() as Arc<dyn EntityBase>);
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            });
        }

        if let Some(entity) = hit_living {
            if let Some(player) = caller.get_player() {
                player.attack(&entity);
            }
            if let Some(mut cold) = self.cold_lock() {
                cold.auto_spin_attack_ticks = 0;
            }
            self.entity
                .velocity
                .store(self.entity.velocity.load() * -0.2);
            self.entity.velocity_dirty.store(true, SeqCst);
        } else if !saw_any
            && self.entity.horizontal_collision.load(Relaxed)
            && let Some(mut cold) = self.cold_lock()
        {
            cold.auto_spin_attack_ticks = 0;
        }

        let remaining = self
            .cold_lock()
            .map_or(0, |cold| cold.auto_spin_attack_ticks);
        if remaining <= 0 {
            self.stop_auto_spin_attack();
        }
    }

    /// Vanilla `LivingEntity.hasLandedInLiquid`.
    #[must_use]
    pub fn has_landed_in_liquid(&self) -> bool {
        self.entity.velocity.load().y < f64::from(1.0e-5f32) && self.entity.is_in_liquid()
    }

    pub fn set_ignore_fall_damage_from_current_impulse(
        &self,
        ignore_fall_damage: bool,
        new_impulse_impact_pos: Vector3<f64>,
    ) {
        if ignore_fall_damage {
            let mut cold = self.cold_lock_or_init();
            cold.current_impulse_context_reset_grace_time =
                cold.current_impulse_context_reset_grace_time.max(40);
            cold.current_impulse_impact_pos = Some(new_impulse_impact_pos);
            self.cold_active.fetch_or(Self::COLD_IMPULSE, Relaxed);
        } else if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) != 0
            && let Some(mut cold) = self.cold_lock()
        {
            cold.current_impulse_context_reset_grace_time = 0;
            if cold.current_impulse_impact_pos.is_none() {
                self.cold_active.fetch_and(!Self::COLD_IMPULSE, Relaxed);
            }
        }
    }

    pub fn apply_post_impulse_grace_time(&self, ticks: i32) {
        if ticks <= 0 {
            return;
        }
        let mut cold = self.cold_lock_or_init();
        cold.current_impulse_context_reset_grace_time =
            cold.current_impulse_context_reset_grace_time.max(ticks);
        self.cold_active.fetch_or(Self::COLD_IMPULSE, Relaxed);
    }

    #[must_use]
    pub fn is_ignoring_fall_damage_from_current_impulse(&self) -> bool {
        if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) == 0 {
            return false;
        }
        self.cold_lock()
            .is_some_and(|cold| cold.current_impulse_impact_pos.is_some())
    }

    pub fn try_reset_current_impulse_context(&self) {
        if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) == 0 {
            return;
        }
        if let Some(mut cold) = self.cold_lock()
            && cold.current_impulse_context_reset_grace_time == 0
        {
            cold.current_impulse_impact_pos = None;
            self.cold_active.fetch_and(!Self::COLD_IMPULSE, Relaxed);
        }
    }

    #[must_use]
    pub fn is_in_post_impulse_grace_time(&self) -> bool {
        if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) == 0 {
            return false;
        }
        self.cold_lock()
            .is_some_and(|cold| cold.current_impulse_context_reset_grace_time > 0)
    }

    pub fn reset_current_impulse_context(&self) {
        if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) == 0 {
            return;
        }
        self.cold_active.fetch_and(!Self::COLD_IMPULSE, Relaxed);
        if let Some(mut cold) = self.cold_lock() {
            cold.current_impulse_context_reset_grace_time = 0;
            cold.current_impulse_impact_pos = None;
        }
    }

    /// Mirrors `MaceItem.calculateImpactPosition`.
    #[must_use]
    pub fn calculate_impact_position(&self) -> Vector3<f64> {
        let current_pos = self.entity.pos.load();
        if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) == 0 {
            return current_pos;
        }
        let impact_pos = self
            .cold_lock()
            .and_then(|cold| cold.current_impulse_impact_pos);
        match impact_pos {
            Some(impact_pos) if impact_pos.y <= current_pos.y => impact_pos,
            _ => current_pos,
        }
    }

    const PREVENT_AREA_FALL_DAMAGE_BLOCKS: [&'static Block; 3] =
        [&Block::COBWEB, &Block::LADDER, &Block::POWDER_SNOW];

    fn hurt_sound_for_entity(entity_type: &'static EntityType) -> Sound {
        entity_type.hurt_sound.unwrap_or(Sound::EntityGenericHurt)
    }

    fn death_sound_for_entity(entity_type: &'static EntityType) -> Sound {
        entity_type.death_sound.unwrap_or(Sound::EntityGenericDeath)
    }

    #[must_use]
    pub fn is_baby(&self) -> bool {
        self.entity.age.load(Relaxed) < 0
    }

    #[must_use]
    pub fn should_drop_loot(&self) -> bool {
        !self.is_baby()
            && self
                .entity
                .world
                .load()
                .level_info
                .load()
                .game_rules
                .mob_drops
    }

    #[must_use]
    pub fn should_drop_experience(&self) -> bool {
        !self.is_baby()
    }

    pub fn make_sound(&self, sound: Sound, category: SoundCategory, volume: f32, pitch: f32) {
        if self.entity.is_silent() {
            return;
        }
        self.entity.world.load().play_sound_fine(
            sound,
            category,
            &self.entity.pos.load(),
            volume,
            pitch,
        );
    }

    fn make_voice_sound(&self, caller: &dyn EntityBase, sound: Sound) {
        let custom_sound = caller.get_mob().and_then(|mob| mob.as_custom_sound());
        self.make_sound(
            sound,
            custom_sound.map_or_else(
                || caller.sound_source(),
                super::custom_sound::CustomSound::sound_category,
            ),
            custom_sound.map_or(1.0, super::custom_sound::CustomSound::sound_volume),
            custom_sound.map_or_else(
                || self.get_pitch(),
                super::custom_sound::CustomSound::voice_pitch,
            ),
        );
    }

    pub(crate) fn get_pitch(&self) -> f32 {
        let mut rng = rand::rng();
        if self.is_baby() {
            (rng.random::<f32>() - rng.random::<f32>()) * 0.2 + 1.5
        } else {
            (rng.random::<f32>() - rng.random::<f32>()) * 0.2 + 1.0
        }
    }

    pub fn new(mut entity: Entity) -> Self {
        entity.blocks_building = true;
        let water_movement_speed_multiplier = if entity.entity_type == &EntityType::POLAR_BEAR {
            0.98
        } else if entity.entity_type == &EntityType::SKELETON_HORSE {
            0.96
        } else {
            0.8
        };
        let max_health: f32 = entity
            .entity_type
            .attributes
            .iter()
            .find(|(attr, _)| attr.id == Attributes::MAX_HEALTH.id)
            .map_or(20.0, |(_, base)| *base as f32);
        Self {
            attributes: LazyAttributes::new(entity.entity_type.attributes),
            health: AtomicCell::new(max_health), // Initial health value from attributes
            entity,
            hurt_cooldown: AtomicI32::new(0),
            arrow_count: AtomicI32::new(0),
            remove_arrow_time: AtomicI32::new(0),
            stinger_count: AtomicI32::new(0),
            remove_stinger_time: AtomicI32::new(0),
            last_damage_taken: AtomicCell::new(0.0),
            absorption: AtomicCell::new(0.0),
            death_time: AtomicU8::new(0),
            cold: std::sync::OnceLock::new(),
            death_animation_ticks: AtomicU8::new(20),
            dead: AtomicBool::new(false),
            item_use_time: AtomicI32::new(0),
            item_use_duration: AtomicI32::new(0),
            content_use_slot: AtomicU8::new(u8::MAX),
            content_block_use: AtomicCell::new(None),
            item_in_use: std::sync::Mutex::new(None),
            active_hand: std::sync::Mutex::new(None),
            livings_flags: AtomicU8::new(0),
            active_effects: std::sync::Mutex::new(FxHashMap::default()),
            pairing_effects: std::sync::Mutex::default(),
            active_location_effects: std::sync::Mutex::new(FxHashMap::default()),
            reported_equipment: std::sync::Mutex::new(FxHashMap::default()),
            refreshing_location_effects: AtomicBool::new(false),
            pending_location_refresh: std::sync::Mutex::default(),
            hidden_effects: std::sync::Mutex::new(FxHashMap::default()),
            entity_equipment: Arc::new(std::sync::Mutex::new(EntityEquipment::new())),
            equipment_drop_chances: std::sync::Mutex::new(FxHashMap::default()),
            equipment_slots: default_equipment_slots(),
            jumping: AtomicBool::new(false),
            worn_lava_floor: AtomicBool::new(false),
            discard_friction: AtomicBool::new(false),
            jumping_cooldown: AtomicU8::new(0),
            climbing: AtomicBool::new(false),
            climbing_pos: AtomicCell::new(None),
            last_damage_attacker: AtomicI32::new(0),
            last_damage_stamp: std::sync::atomic::AtomicI64::new(0),
            last_attacking_id: AtomicI32::new(0),
            last_attack_time: AtomicI32::new(0),
            no_action_time: AtomicI32::new(0),
            movement_input: AtomicCell::new(Vector3::default()),
            speed: AtomicCell::new(0.0),
            water_movement_speed_multiplier,
            cold_active: AtomicU8::new(0),
            last_block_pos: AtomicCell::new(None),
        }
    }

    fn load_last_hurt_by_mob_ref(&self) -> Option<LastHurtByMob> {
        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_MOB) == 0 {
            return None;
        }
        self.cold_lock().and_then(|cold| cold.last_hurt_by_mob)
    }

    pub fn get_last_hurt_by_mob(&self) -> Option<Arc<dyn EntityBase>> {
        let reference = self.load_last_hurt_by_mob_ref()?;
        let world = self.entity.world.load();
        if reference.entity_id != 0 {
            return world.get_entity_by_id(reference.entity_id);
        }
        let attacker = find_by_uuid(&world, reference.uuid)?;
        if let Some(mut cold) = self.cold_lock()
            && cold
                .last_hurt_by_mob
                .is_some_and(|r| r.uuid == reference.uuid)
        {
            cold.last_hurt_by_mob = Some(LastHurtByMob {
                entity_id: attacker.get_entity().entity_id,
                ..reference
            });
        }
        Some(attacker)
    }

    pub fn get_last_hurt_by_mob_id(&self) -> Option<i32> {
        match self.load_last_hurt_by_mob_ref()?.entity_id {
            0 => self
                .get_last_hurt_by_mob()
                .map(|attacker| attacker.get_entity().entity_id),
            entity_id => Some(entity_id),
        }
    }

    /// Still inside the hurt animation of the last hit taken.
    #[must_use]
    pub fn was_hurt_recently(&self) -> bool {
        self.hurt_cooldown.load(Relaxed) > HURT_DURATION
    }

    fn damage_cooldown_applies(&self, damage_type: &DamageType) -> bool {
        self.was_hurt_recently()
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_COOLDOWN)
    }

    pub fn get_last_hurt_by_mob_timestamp(&self) -> i32 {
        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_MOB) == 0 {
            return 0;
        }
        self.cold_lock()
            .map_or(0, |cold| cold.last_hurt_by_mob_timestamp)
    }

    /// Last living target damaged by this entity, with the world's game time of the hit.
    pub fn get_last_hurt_mob(&self) -> Option<(i32, i64)> {
        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_MOB) == 0 {
            return None;
        }
        self.cold_lock().and_then(|cold| cold.last_hurt_mob)
    }

    /// Remembered living attacker, with the world's game time of the hit.
    pub fn get_last_hurt_by_mob_game_time(&self) -> Option<(i32, i64)> {
        let reference = self.load_last_hurt_by_mob_ref()?;
        let id = if reference.entity_id == 0 {
            find_by_uuid(&self.entity.world.load(), reference.uuid)?
                .get_entity()
                .entity_id
        } else {
            reference.entity_id
        };
        Some((id, reference.game_time))
    }

    fn game_time(&self) -> i64 {
        let world = self.entity.world.load();
        world
            .server
            .upgrade()
            .and_then(|server| {
                server
                    .worlds
                    .load()
                    .iter()
                    .find(|world| {
                        world.dimension.minecraft_name
                            == pumpkin_data::dimension::Dimension::OVERWORLD.minecraft_name
                    })
                    .map(|world| world.get_world_age())
            })
            .unwrap_or_else(|| world.get_world_age())
    }

    pub(crate) fn resolve_mob_responsible_for_damage(
        &self,
        damage_type: DamageType,
        attacker: Option<&dyn EntityBase>,
    ) {
        if let Some(attacker) = attacker
            && attacker.get_living_entity().is_some()
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_ANGER)
            && (damage_type != DamageType::WIND_CHARGE
                || !self
                    .entity
                    .entity_type
                    .has_tag(&tag::EntityType::MINECRAFT_NO_ANGER_FROM_WIND_CHARGE))
        {
            self.set_last_hurt_by_mob(Some(attacker));
        }
    }

    pub fn set_last_hurt_by_mob(&self, attacker: Option<&dyn EntityBase>) {
        self.set_last_hurt_by_mob_at(attacker.map(|attacker| (attacker, self.game_time())));
    }

    fn set_last_hurt_by_mob_at(&self, attacker: Option<(&dyn EntityBase, i64)>) {
        let tick = self.entity.tick_count.load(Relaxed);
        if let Some((attacker, game_time)) = attacker {
            let entity = attacker.get_entity();
            let mut cold = self.cold_lock_or_init();
            cold.last_hurt_by_mob = Some(LastHurtByMob {
                uuid: entity.entity_uuid,
                entity_id: entity.entity_id,
                game_time,
            });
            cold.last_hurt_by_mob_timestamp = tick;
            self.cold_active.fetch_or(Self::COLD_HURT_BY_MOB, Relaxed);
        } else {
            if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_MOB) == 0 {
                return;
            }
            self.cold_active.fetch_and(!Self::COLD_HURT_BY_MOB, Relaxed);
            if let Some(mut cold) = self.cold_lock() {
                cold.last_hurt_by_mob = None;
                cold.last_hurt_by_mob_timestamp = tick;
            }
        }
    }

    /// Remembers `target` as the last mob this entity hurt, or none when it is not living.
    pub fn set_last_hurt_mob(&self, target: &dyn EntityBase) {
        let target_id = target
            .get_living_entity()
            .map_or(0, |living| living.entity.entity_id);
        self.last_attacking_id.store(target_id, Relaxed);
        self.last_attack_time
            .store(self.entity.tick_count.load(Relaxed), Relaxed);
    }

    fn tick_last_hurt_by_mob(&self) {
        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_MOB) == 0 {
            return;
        }
        if self.entity.tick_count.load(Relaxed) - self.get_last_hurt_by_mob_timestamp() > 100
            || self
                .get_last_hurt_by_mob()
                .is_some_and(|attacker| !attacker.get_living_entity().is_some_and(Self::is_alive))
        {
            self.set_last_hurt_by_mob(None);
        }
    }

    fn tick_last_hurt_mob(&self) {
        let Some((id, timestamp)) = self.get_last_hurt_mob() else {
            return;
        };
        if !self
            .entity
            .world
            .load()
            .get_entity_by_id(id)
            .is_some_and(|target| target.get_living_entity().is_some_and(Self::is_alive))
            && let Some(mut cold) = self.cold_lock()
            && cold.last_hurt_mob == Some((id, timestamp))
        {
            cold.last_hurt_mob = None;
            self.cold_active.fetch_and(!Self::COLD_HURT_MOB, Relaxed);
        }
    }

    pub fn remove_all_effects(&self) -> bool {
        let effects: Vec<_> = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();

        let mut succeeded = false;
        for effect in effects {
            if self.remove_effect(effect) {
                succeeded = true;
            }
        }

        succeeded
    }

    pub fn get_last_hurt_by_player(&self) -> Option<Arc<crate::entity::player::Player>> {
        let uuid = self.last_hurt_by_player_uuid()?;
        self.entity.world.load().get_player_by_uuid(uuid)
    }

    #[must_use]
    pub fn last_hurt_by_player_uuid(&self) -> Option<Uuid> {
        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_PLAYER) == 0 {
            return None;
        }
        self.cold_lock().and_then(|cold| cold.last_hurt_by_player)
    }

    pub(crate) fn set_last_hurt_by_player(&self, uuid: Option<Uuid>) {
        if let Some(uuid) = uuid {
            let mut cold = self.cold_lock_or_init();
            cold.last_hurt_by_player = Some(uuid);
            cold.last_hurt_by_player_memory_time = LAST_HURT_BY_PLAYER_MEMORY_TIME;
            self.cold_active
                .fetch_or(Self::COLD_HURT_BY_PLAYER, Relaxed);
        } else if let Some(mut cold) = self.cold_lock() {
            cold.last_hurt_by_player = None;
            cold.last_hurt_by_player_memory_time = 0;
            self.cold_active
                .fetch_and(!Self::COLD_HURT_BY_PLAYER, Relaxed);
        }
    }

    pub(crate) fn copy_last_hurt_by_player_to(&self, target: &Self) {
        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_PLAYER) == 0 {
            return;
        }
        let state = self.cold_lock().map(|cold| {
            (
                cold.last_hurt_by_player,
                cold.last_hurt_by_player_memory_time,
            )
        });
        if let Some((player, memory_time)) = state
            && (player.is_some() || memory_time > 0)
        {
            let mut cold = target.cold_lock_or_init();
            cold.last_hurt_by_player = player;
            cold.last_hurt_by_player_memory_time = memory_time;
            target
                .cold_active
                .fetch_or(Self::COLD_HURT_BY_PLAYER, Relaxed);
        }
    }

    /// Returns the entity that should receive kill credit for this entity's death.
    /// Following vanilla Java logic (`LivingEntity.getKillCredit`):
    /// 1. Prioritize `last_hurt_by_player`, which is forgotten 100 ticks after the hit.
    /// 2. Then `last_hurt_by_mob`, which is cleared 100 ticks after the hit.
    pub fn get_kill_credit(&self) -> Option<Arc<dyn EntityBase>> {
        if let Some(uuid) = self.last_hurt_by_player_uuid() {
            return self
                .entity
                .world
                .load()
                .get_player_by_uuid(uuid)
                .map(|player| player as Arc<dyn EntityBase>);
        }

        if let Some(mob) = self.get_last_hurt_by_mob() {
            return Some(mob);
        }

        None
    }

    /// Triggers location-based enchantment effects (e.g. Frost Walker) when the entity's block position changes.
    pub fn on_changed_block(&self, caller: &dyn EntityBase, pos: BlockPos) {
        if caller.is_spectator() {
            return;
        }
        crate::enchantment::EnchantmentHelper::run_location_changed_effects(caller);
        if let Some(mob) = caller.get_mob() {
            mob.on_changed_block(pos);
        }
    }

    pub fn send_equipment_changes(&self, equipment: &[(EquipmentSlot, ItemStack)]) {
        if equipment.is_empty() {
            return;
        }
        let (changed, replaced): (Vec<bool>, Vec<bool>) = {
            let mut reported = self
                .reported_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            equipment
                .iter()
                .map(|(slot, stack)| {
                    let previous = reported.insert(slot.clone(), stack.clone());
                    let previous = previous.as_ref().unwrap_or(ItemStack::EMPTY);
                    let replaced = stack.is_empty()
                        || stack.is_broken() != previous.is_broken()
                        || previous.item.id != stack.item.id
                        || previous.get_data_component::<EnchantmentsImpl>()
                            != stack.get_data_component::<EnchantmentsImpl>();
                    (!stack.are_equal(previous), replaced)
                })
                .unzip()
        };
        let any_changed = changed.contains(&true);
        let nested = any_changed && self.refreshing_location_effects.swap(true, Relaxed);
        self.apply_and_send_equipment_attribute_modifiers(equipment);

        let equipment_java: Vec<(i8, ItemStackSerializer)> = equipment
            .iter()
            .map(|(slot, stack)| {
                (
                    slot.discriminant(),
                    ItemStackSerializer::from(stack.clone()),
                )
            })
            .collect();
        let je_packet = CSetEquipment::new(self.entity_id().into(), equipment_java);
        let world = self.entity.world.load();
        world.send_to_tracking_players(&self.entity, &je_packet);

        let mut armor_changed = false;
        for (slot, stack) in equipment {
            if *slot == EquipmentSlot::MAIN_HAND || *slot == EquipmentSlot::OFF_HAND {
                let window_id = if *slot == EquipmentSlot::OFF_HAND {
                    pumpkin_protocol::bedrock::server::inventory_transaction::WINDOW_ID_OFF_HAND
                        as u8
                } else {
                    0
                };

                let be_packet = self.bedrock_hand_packet(stack, window_id);
                world.send_to_tracking_players_bedrock(&self.entity, &be_packet);
            } else if slot.is_armor_slot() || matches!(slot, EquipmentSlot::Body(_)) {
                armor_changed = true;
            }
        }

        if armor_changed {
            let armor_packet = self.bedrock_armor_packet(equipment);
            world.send_to_tracking_players_bedrock(&self.entity, &armor_packet);
        }

        if !any_changed {
            return;
        }
        if nested {
            for ((slot, _), _) in equipment
                .iter()
                .zip(changed.iter().zip(&replaced))
                .filter(|(_, (changed, replaced))| **changed && **replaced)
            {
                crate::enchantment::EnchantmentHelper::stop_location_based_effects_in_slot(
                    self, slot,
                );
                self.queue_location_refresh(slot);
            }
            return;
        }
        for ((slot, _), _) in equipment
            .iter()
            .zip(&changed)
            .filter(|(_, changed)| **changed)
        {
            self.queue_location_refresh(slot);
        }
        self.drain_location_refresh();
    }

    fn queue_location_refresh(&self, slot: &EquipmentSlot) {
        let mut pending = self
            .pending_location_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !pending.contains(slot) {
            pending.push(slot.clone());
        }
    }

    fn drain_location_refresh(&self) {
        let caller = self
            .entity
            .world
            .load_full()
            .get_entity_by_id(self.entity.entity_id);
        loop {
            let Some(slot) = self
                .pending_location_refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
            else {
                break;
            };
            let stack = self
                .reported_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&slot)
                .cloned();
            crate::enchantment::EnchantmentHelper::stop_location_based_effects_in_slot(self, &slot);
            if let Some(caller) = &caller
                && let Some(stack) = stack.filter(|stack| !stack.is_empty() && !stack.is_broken())
            {
                crate::enchantment::EnchantmentHelper::run_location_changed_effects_in_slot(
                    caller.as_ref(),
                    self,
                    &slot,
                    &stack,
                );
            }
        }
        self.refreshing_location_effects.store(false, Relaxed);
    }

    pub(crate) fn bedrock_hand_packet(
        &self,
        stack: &ItemStack,
        container_id: u8,
    ) -> pumpkin_protocol::bedrock::client::CMobEquipment {
        pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (self.entity_id() as u64).into(),
            item: stack.into(),
            slot: 0,
            selected_slot: 0,
            container_id,
        }
    }

    #[must_use]
    pub fn bedrock_armor_packet(
        &self,
        overrides: &[(EquipmentSlot, ItemStack)],
    ) -> pumpkin_protocol::bedrock::client::CMobArmorEquipment {
        let equipment_guard = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.bedrock_armor_from_equipment(&equipment_guard, overrides)
    }

    pub(crate) fn bedrock_armor_from_equipment(
        &self,
        equipment_guard: &EntityEquipment,
        overrides: &[(EquipmentSlot, ItemStack)],
    ) -> pumpkin_protocol::bedrock::client::CMobArmorEquipment {
        use pumpkin_protocol::bedrock::network_item::NetworkItemStackDescriptor;
        let slot_desc = |target: &EquipmentSlot| -> NetworkItemStackDescriptor {
            if let Some((_, stack)) = overrides.iter().rfind(|(slot, _)| slot == target) {
                NetworkItemStackDescriptor::from(stack)
            } else {
                let stack = equipment_guard.get(target);
                NetworkItemStackDescriptor::from(&stack)
            }
        };

        pumpkin_protocol::bedrock::client::CMobArmorEquipment {
            target_runtime_id: (self.entity_id() as u64).into(),
            head: slot_desc(&EquipmentSlot::HEAD),
            chest: slot_desc(&EquipmentSlot::CHEST),
            legs: slot_desc(&EquipmentSlot::LEGS),
            feet: slot_desc(&EquipmentSlot::FEET),
            body: slot_desc(&EquipmentSlot::BODY),
        }
    }

    /// Applies item `attribute_modifiers` for the given slots and notifies clients.
    ///
    /// The local HUD armor bar is driven by `minecraft:armor` / `minecraft:armor_toughness`
    /// on `UPDATE_ATTRIBUTES`, not by `SET_EQUIPMENT`.
    pub fn apply_and_send_equipment_attribute_modifiers(
        &self,
        equipment: &[(EquipmentSlot, ItemStack)],
    ) {
        let mut touched = Vec::new();
        for (slot, stack) in equipment {
            self.apply_equipment_slot_attribute_modifiers(slot, stack, &mut touched);
        }
        if !touched.is_empty() {
            crate::entity::attributes::send_attribute_updates_for_living(self, touched);
        }
    }

    /// Re-applies modifiers from every currently equipped stack without notifying clients.
    pub fn apply_current_equipment_attribute_modifiers(&self, main_hand: Option<ItemStack>) {
        let equipment = self.snapshot_equipped_stacks(main_hand);
        let mut touched = Vec::new();
        for (slot, stack) in &equipment {
            self.apply_equipment_slot_attribute_modifiers(slot, stack, &mut touched);
        }
    }

    /// Re-applies modifiers from every currently equipped stack and sends updates.
    pub fn send_current_equipment_attribute_modifiers(&self, main_hand: Option<ItemStack>) {
        self.apply_and_send_equipment_attribute_modifiers(
            &self.snapshot_equipped_stacks(main_hand),
        );
    }

    pub(crate) fn report_equipment_changes(&self, player: &crate::entity::player::Player) {
        let mut changed = Vec::new();
        let reported = self
            .reported_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::enchantment::EnchantmentHelper::visit_equipped_stacks(
            self,
            Some(player),
            |slot, stack| {
                if !stack.are_equal(reported.get(slot).unwrap_or(ItemStack::EMPTY)) {
                    changed.push((slot.clone(), stack.clone()));
                }
            },
        );
        drop(reported);
        self.send_equipment_changes(&changed);
    }

    fn snapshot_equipped_stacks(
        &self,
        main_hand: Option<ItemStack>,
    ) -> Vec<(EquipmentSlot, ItemStack)> {
        let guard = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut equipment: Vec<_> = guard
            .equipment
            .iter()
            .map(|(slot, stack)| (slot.clone(), stack.clone()))
            .collect();
        // A player's main hand lives in the selected hotbar slot, not EntityEquipment.
        if let Some(stack) = main_hand {
            equipment.retain(|(slot, _)| *slot != EquipmentSlot::MAIN_HAND);
            equipment.push((EquipmentSlot::MAIN_HAND, stack));
        }
        equipment
    }

    fn apply_equipment_slot_attribute_modifiers(
        &self,
        slot: &EquipmentSlot,
        stack: &ItemStack,
        touched: &mut Vec<Attributes>,
    ) {
        let previous = self
            .cold_lock()
            .and_then(|mut state| state.equipment_attribute_modifier_ids.remove(slot))
            .unwrap_or_default();
        for (attr_id, modifier_id) in previous {
            if let Some(attr) = attributes_by_id(attr_id) {
                self.update_attribute(attr, |inst| inst.remove_modifier(&modifier_id));
                push_unique_attribute(touched, attr);
            }
        }

        if stack.is_empty() || stack.is_broken() {
            return;
        }

        let mut applied = Vec::new();
        if let Some(modifiers) = stack.get_data_component::<AttributeModifiersImpl>() {
            for item_mod in modifiers.attribute_modifiers.iter() {
                if !attribute_modifier_slot_matches(&item_mod.slot, slot) {
                    continue;
                }
                let operation = match item_mod.operation {
                    Operation::AddValue => ModifierOperation::Add,
                    Operation::AddMultipliedBase => ModifierOperation::MultiplyBase,
                    Operation::AddMultipliedTotal => ModifierOperation::MultiplyTotal,
                };
                self.update_attribute(item_mod.r#type, |inst| {
                    inst.add_or_replace_modifier(Modifier {
                        id: item_mod.id.to_string(),
                        amount: item_mod.amount,
                        operation,
                    });
                });
                applied.push((item_mod.r#type.id, item_mod.id.to_string()));
                push_unique_attribute(touched, item_mod.r#type);
            }
        }

        if let Some(enchantments) = stack.get_data_component::<EnchantmentsImpl>() {
            for (enchantment, level) in enchantments.enchantment.iter() {
                if !enchantment
                    .slots
                    .iter()
                    .any(|modifier_slot| attribute_modifier_slot_matches(modifier_slot, slot))
                {
                    continue;
                }
                for effect in enchantment.effects.attributes {
                    let modifier = crate::enchantment::EnchantmentHelper::attribute_modifier(
                        effect.id,
                        &effect.amount,
                        &effect.operation,
                        *level,
                        slot,
                    );
                    applied.push((effect.attribute.id, modifier.id.clone()));
                    self.update_attribute(effect.attribute, |inst| {
                        inst.add_or_replace_modifier(modifier);
                    });
                    push_unique_attribute(touched, effect.attribute);
                }
            }
        }

        if !applied.is_empty() {
            self.cold_lock_or_init()
                .equipment_attribute_modifier_ids
                .insert(slot.clone(), applied);
        }
    }

    /// Vanilla `Mob.pickUpItem` steps shared by every mob: pickup event, `onItemPickup`, `take`,
    /// then shrinking or discarding the item entity.
    ///
    /// `take` moves items out of the ground stack under its lock, so a parallel pickup can't take
    /// the same items, and returns what the mob keeps. `planned` is the count the event reports.
    /// `None` when cancelled, already gone, or nothing moved.
    pub fn pick_up_from<R>(
        &self,
        item: &crate::entity::item::ItemEntity,
        planned: u8,
        take: impl FnOnce(&mut ItemStack) -> R,
    ) -> Option<R> {
        if planned == 0 {
            return None;
        }
        let approved = item
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if self.entity.world.load().cancelled_by_plugin(|| {
            crate::plugin::api::events::entity::entity_pickup_item::EntityPickupItemEvent::new(
                self.entity.entity_id,
                approved.item.registry_key.to_string(),
                planned,
            )
        }) {
            return None;
        }
        // A handler may have killed the collector or swapped the item the caller checked.
        if self.entity.is_removed() || self.is_dead_or_dying() {
            return None;
        }

        let (before, kept, taken, emptied) = {
            let mut ground = item
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ground.is_empty()
                || item.get_entity().is_removed()
                || !ground.are_items_and_components_equal(&approved)
            {
                return None;
            }
            let before = ground.clone();
            let kept = take(&mut ground);
            item.refresh_mergeable_cache(&ground);
            let left = if ground.is_empty() {
                0
            } else {
                ground.item_count
            };
            let taken = before.item_count.saturating_sub(left);
            (before, kept, taken, ground.is_empty())
        };
        if taken == 0 {
            return None;
        }

        self.on_item_pickup(item, &before);
        self.send_pickup_animation(item.get_entity(), u32::from(taken));
        if emptied {
            item.get_entity().remove();
        } else {
            item.on_count_changed();
        }
        Some(kept)
    }

    /// Vanilla `LivingEntity.onItemPickup`, with the ground stack as it was before the pickup.
    pub(crate) fn on_item_pickup(&self, item: &crate::entity::item::ItemEntity, stack: &ItemStack) {
        let Some(owner) = item.get_owner_entity() else {
            return;
        };
        let Some(player) = owner.get_player() else {
            return;
        };
        player.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::ThrownItemPickedUpByEntity {
            entity_type: format!("minecraft:{}", self.entity.entity_type.resource_name),
            item_id: stack.item.registry_key.to_string(),
            is_baby: self.is_baby(),
            player_wearing_safe_armor: crate::entity::mob::piglin_ai::PiglinAi::is_wearing_safe_armor(&player.living_entity),
        });
    }

    // TODO the XP orb, arrow and trident callers ignore the result and insert or apply before the event,
    // so a cancelled `EntityPickupItemEvent` still picks up. They should fire it first and stop on `false`.
    /// Picks up a non-item entity such as an XP orb or arrow.
    pub fn pickup(&self, item: &Entity, stack_amount: u32) -> bool {
        if self.entity.world.load().cancelled_by_plugin(|| {
            crate::plugin::api::events::entity::entity_pickup_item::EntityPickupItemEvent::new(
                self.entity.entity_id,
                item.entity_type.id.to_string(),
                stack_amount as u8,
            )
        }) {
            return false;
        }

        self.send_pickup_animation(item, stack_amount);
        true
    }

    /// The take-item packets after a pickup
    pub fn send_pickup_animation(&self, item: &Entity, stack_amount: u32) {
        let chunk_pos = self.entity.chunk_pos.load();
        self.entity.world.load().broadcast_to_chunk_editioned(
            chunk_pos,
            &CTakeItemEntity::new(
                item.entity_id.into(),
                self.entity.entity_id.into(),
                VarInt(stack_amount as i32),
            ),
            &CTakeItemActor {
                item_runtime_id: VarULong(item.entity_id as u64),
                actor_runtime_id: VarULong(self.entity.entity_id as u64),
            },
        );
    }

    /// Sends the Hand animation to all others, used when Eating for example
    /// Vanilla `ItemStack.causeUseVibration`: emits the game event only when `use_effects.interact_vibrations` is true.
    pub fn cause_use_vibration(
        &self,
        stack: &ItemStack,
        event: pumpkin_data::game_event::GameEvent,
    ) {
        if stack
            .get_data_component::<pumpkin_data::data_component_impl::UseEffectsImpl>()
            .is_none_or(|u| u.interact_vibrations)
        {
            self.entity
                .world
                .load()
                .emit_game_event(event.name(), self.entity.pos.load());
        }
    }

    pub fn set_active_hand(&self, hand: Hand, stack: ItemStack, duration: i32) {
        self.content_block_use.store(None);
        let is_blocking = stack.get_data_component::<BlocksAttacksImpl>().is_some();
        self.cause_use_vibration(
            &stack,
            pumpkin_data::game_event::GameEvent::ItemInteractStart,
        );
        self.item_use_time.store(duration, Ordering::Relaxed);
        self.item_use_duration.store(duration, Ordering::Relaxed);
        self.content_use_slot.store(u8::MAX, Ordering::Relaxed);
        *self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stack);
        *self
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hand);
        if let Some(mut cold) = self.cold_lock() {
            cold.recent_kinetic_enemies.clear();
        }
        self.set_living_flag(Self::USING_ITEM_FLAG, true);
        self.set_living_flag(Self::OFF_HAND_ACTIVE_FLAG, hand == Hand::Left);
        if is_blocking {
            self.set_bedrock_blocking(true);
        }
    }

    fn set_living_flag(&self, flag: u8, value: bool) {
        let index = flag;
        let mut b = self.livings_flags.load(Ordering::Relaxed);
        if value {
            b |= index;
        } else {
            b &= !index;
        }
        self.livings_flags.store(b, Ordering::Relaxed);

        let bedrock_flag = if flag == Self::USING_ITEM_FLAG {
            Some(pumpkin_protocol::bedrock::client::set_actor_data::entity_data_flag::USING_ITEM)
        } else if flag == Self::USING_RIPTIDE_FLAG {
            Some(
                pumpkin_protocol::bedrock::client::set_actor_data::entity_data_flag::DAMAGE_NEARBY_MOBS,
            )
        } else {
            None
        };
        let bedrock_meta = bedrock_flag.map(|index| {
            let mask = 1i64 << index;
            if value {
                self.entity.bedrock_flags.fetch_or(mask, Ordering::Relaxed);
            } else {
                self.entity
                    .bedrock_flags
                    .fetch_and(!mask, Ordering::Relaxed);
            }

            let mut meta =
                pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList::new();
            meta.set(
                pumpkin_protocol::bedrock::client::set_actor_data::entity_data_key::FLAGS,
                pumpkin_protocol::bedrock::client::set_actor_data::MetadataValue::Int64(
                    self.entity.bedrock_flags.load(Ordering::Relaxed),
                ),
            );
            meta
        });

        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_LIVING_ENTITY_FLAGS, b);
        if let Some(bedrock_meta) = &bedrock_meta {
            self.entity.send_bedrock_actor_data(bedrock_meta);
        }
    }

    pub fn set_bedrock_blocking(&self, blocking: bool) {
        let flag = pumpkin_protocol::bedrock::client::set_actor_data::entity_data_flag::BLOCKING;
        let index = (flag - 64) as u8;
        let mask = 1i64 << index;
        if blocking {
            self.entity
                .bedrock_flags_two
                .fetch_or(mask, Ordering::Relaxed);
        } else {
            self.entity
                .bedrock_flags_two
                .fetch_and(!mask, Ordering::Relaxed);
        }

        let mut meta =
            pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList::new();
        meta.set(
            pumpkin_protocol::bedrock::client::set_actor_data::entity_data_key::FLAGS_TWO,
            pumpkin_protocol::bedrock::client::set_actor_data::MetadataValue::Int64(
                self.entity.bedrock_flags_two.load(Ordering::Relaxed),
            ),
        );
        self.entity.send_bedrock_actor_data(&meta);
    }

    pub fn clear_active_hand(&self) {
        self.content_block_use.store(None);
        let prev = self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(ref stack) = prev {
            self.cause_use_vibration(
                stack,
                pumpkin_data::game_event::GameEvent::ItemInteractFinish,
            );
        }
        *self
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if let Some(mut cold) = self.cold_lock() {
            cold.recent_kinetic_enemies.clear();
        }
        self.item_use_time.store(0, Ordering::Relaxed);
        self.item_use_duration.store(0, Ordering::Relaxed);
        self.content_use_slot.store(u8::MAX, Ordering::Relaxed);

        self.set_living_flag(Self::USING_ITEM_FLAG, false);
        self.set_bedrock_blocking(false);
    }

    pub fn was_recently_stabbed(&self, target_id: i32, now: i32, allowed_ticks: i32) -> bool {
        self.cold_lock()
            .and_then(|cold| cold.recent_kinetic_enemies.get(&target_id).copied())
            .is_some_and(|stabbed_at| now - stabbed_at < allowed_ticks)
    }

    pub fn remember_stabbed_entity(&self, target_id: i32, now: i32) {
        self.cold_lock_or_init()
            .recent_kinetic_enemies
            .insert(target_id, now);
    }

    pub fn is_blocking(&self) -> bool {
        let item_in_use = self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = item_in_use.as_ref()
            && let Some(blocks_attacks) = item.get_data_component::<BlocksAttacksImpl>()
        {
            let use_time = self.item_use_time.load(Ordering::Relaxed);
            let required_time = if let Some(dyn_self) = self
                .entity
                .world
                .load()
                .get_entity_by_id(self.entity.entity_id)
                && let Some(player) = dyn_self
                    .cast_any()
                    .downcast_ref::<crate::entity::player::Player>()
                && matches!(
                    player.client.as_ref(),
                    crate::net::ClientPlatform::Bedrock(_)
                ) {
                0
            } else {
                blocks_attacks.block_delay_ticks()
            };
            return self
                .item_use_duration
                .load(Ordering::Relaxed)
                .saturating_sub(use_time)
                >= required_time;
        }
        false
    }

    /// Like vanilla, the dead are not healed and a negative amount takes health.
    ///
    /// A negative amount can only come from a splash or lingering instant health
    /// potion with a custom amplifier of 29 mod 32 (`4 << 29` overflows). In vanilla:
    /// 1. Health is clamped to 0, `die` is never called.
    /// 2. Mobs then play the death animation and vanish after 20 ticks, without drops.
    /// 3. A player at 0 health gets the death screen and respawns, without drops.
    ///
    /// Kept for parity, the tick and respawn paths already treat 0 health like vanilla.
    // TODO: config option to prevent this (clamp the amount or run the real death flow).
    pub fn heal(&self, additional_health: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        if self.health.load() <= 0.0 || additional_health == 0.0 {
            return;
        }
        if !self.allows_heal(additional_health) {
            return;
        }
        // A handler may have changed health, or killed the entity.
        let health = self.health.load();
        if health > 0.0 {
            self.set_health(health + additional_health);
        }
    }

    pub fn heal_naturally(&self, additional_health: f32) {
        if additional_health > 0.0 && self.can_heal_naturally() {
            self.heal(additional_health);
        }
    }

    #[must_use]
    pub fn can_heal_naturally(&self) -> bool {
        let health = self.health.load();
        health > 0.0 && health < self.get_max_health()
    }

    #[must_use]
    pub fn is_wearing_freeze_immune_wearables(&self) -> bool {
        self.entity_equipment.try_lock().is_ok_and(|equipment| {
            equipment.equipment.iter().any(|(slot, stack)| {
                slot.is_armor_slot()
                    && stack
                        .get_item()
                        .has_tag(&tag::Item::MINECRAFT_FREEZE_IMMUNE_WEARABLES)
            })
        })
    }

    fn allows_heal(&self, amount: f32) -> bool {
        use crate::plugin::api::events::entity::entity_regain_health::EntityRegainHealthEvent;
        self.entity
            .world
            .load()
            .server
            .upgrade()
            .is_none_or(|server| {
                let event = EntityRegainHealthEvent::new(self.entity.entity_id, amount);
                !server
                    .plugin_manager
                    .fire_blocking(&server, event)
                    .cancelled
            })
    }

    pub fn set_health(&self, health: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        // Clamp to [0, max_health]
        let max_health = self.get_max_health();
        let clamped = bounded_living_health(health, max_health);
        self.health.store(clamped);
        // tell everyone entities health changed
        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_HEALTH_ID, clamped);
    }

    /// Returns the current maximum health for this entity
    pub fn get_max_health(&self) -> f32 {
        self.get_attribute_value(&Attributes::MAX_HEALTH) as f32
    }

    /// Sets the maximum health for this entity
    pub fn set_max_health(&self, max_health: f32) {
        // Update base attribute
        self.set_attribute_base(&Attributes::MAX_HEALTH, max_health as f64);

        // Broadcast the attribute change
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MAX_HEALTH],
        );

        // Clamp current health to new max if needed and send metadata update
        let current_health = self.health.load();
        if current_health > max_health {
            self.set_health(max_health);
        }
    }

    /// Returns the current absorption amount for this entity (yellow hearts)
    pub fn get_absorption(&self) -> f32 {
        self.absorption.load()
    }

    pub fn get_max_absorption(&self) -> f32 {
        self.get_attribute_value(&Attributes::MAX_ABSORPTION) as f32
    }

    /// Sets the current absorption amount for this entity (yellow hearts)
    pub fn set_absorption(&self, new_abs: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        // Must be at least 0
        let new_abs = new_abs.max(0.0);

        // Set local state
        self.absorption.store(new_abs);

        // Broadcast attribute update for max_absorption so clients receive
        // the updated absorption value via the attribute packet.
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MAX_ABSORPTION],
        );

        // Send absorption metadata for players (visual yellow hearts)
        if self.entity.entity_type == &EntityType::PLAYER {
            self.entity
                .set_synced_data(tracked_data::player::DATA_PLAYER_ABSORPTION_ID, new_abs);
        }
    }

    /// Convenience helper to mutate an attribute instance. Automatically inserts
    /// a new instance populated from the registry base if needed.
    pub fn update_attribute<F: FnOnce(&mut AttributeInstance)>(
        &self,
        attribute: &Attributes,
        f: F,
    ) {
        let mut map = self
            .attributes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let inst = map.entry(attribute.id).or_insert_with(|| {
            let base = self
                .entity
                .entity_type
                .attributes
                .iter()
                .find(|a| a.0.id == attribute.id)
                .map_or_else(
                    || {
                        tracing::debug!(
                            "Entity type {} has no base value for attribute {}; falling back to default {}",
                            self.entity.entity_type.resource_name,
                            attribute.name,
                            attribute.default_value,
                        );
                        attribute.default_value
                    },
                    |a| a.1,
                );
            AttributeInstance::new(base)
        });

        f(inst);
        inst.mark_dirty();
    }

    /// Set a named modifier on an attribute and synchronize a changed value to clients.
    pub fn set_named_attribute_modifier(
        &self,
        attribute: &Attributes,
        id: &str,
        amount: f64,
        operation: ModifierOperation,
        permanent: bool,
    ) -> bool {
        let changed = {
            let mut map = self
                .attributes
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(instance) = map.get_mut(&attribute.id) else {
                return false;
            };
            instance.set_named_modifier(id, amount, operation, permanent)
        };
        if changed {
            crate::entity::attributes::send_attribute_updates_for_living(
                self,
                vec![attribute.clone()],
            );
        }
        true
    }

    /// Remove a named modifier without changing the base or other modifiers.
    pub fn remove_named_attribute_modifier(&self, attribute: &Attributes, id: &str) -> bool {
        let changed = {
            let mut map = self
                .attributes
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(instance) = map.get_mut(&attribute.id) else {
                return false;
            };
            if instance.modifiers.iter().any(|modifier| modifier.id == id) {
                instance.remove_modifier(id);
                true
            } else {
                false
            }
        };
        if changed {
            crate::entity::attributes::send_attribute_updates_for_living(
                self,
                vec![attribute.clone()],
            );
        }
        true
    }

    /// Vanilla `refreshDirtyAttributes`: reports every attribute modified since the last refresh.
    fn refresh_dirty_attributes(&self, caller: &dyn EntityBase) {
        let updated = self.attributes.drain_dirty();
        if updated.is_empty() {
            return;
        }
        if let Some(mob) = caller.get_mob() {
            for attribute in updated {
                mob.get_mob_entity().on_attribute_updated(attribute);
            }
        }
    }

    #[must_use]
    pub fn get_arrow_count(&self) -> i32 {
        self.arrow_count.load(Relaxed)
    }

    pub fn set_arrow_count(&self, count: i32) {
        self.arrow_count.store(count, Relaxed);
        self.entity.set_synced_data(
            tracked_data::living_entity::DATA_ARROW_COUNT_ID,
            VarInt(count),
        );
    }

    pub fn get_stinger_count(&self) -> i32 {
        self.stinger_count.load(Relaxed)
    }

    pub fn set_stinger_count(&self, count: i32) {
        self.stinger_count.store(count, Relaxed);
        self.entity.set_synced_data(
            tracked_data::living_entity::DATA_STINGER_COUNT_ID,
            VarInt(count),
        );
    }

    /// Stuck arrows and stingers fall out one at a time, faster the more there are.
    fn tick_stuck_count(count: i32, removal_time: &AtomicI32) -> bool {
        if count <= 0 {
            return false;
        }
        if removal_time.load(Relaxed) <= 0 {
            removal_time.store(20 * (30 - count), Relaxed);
        }
        removal_time.fetch_sub(1, Relaxed) - 1 <= 0
    }

    #[must_use]
    pub fn burning_ticks(&self, ticks: u32) -> u32 {
        (f64::from(ticks) * self.get_attribute_value(&Attributes::BURNING_TIME)).ceil() as u32
    }

    /// Returns the computed value for `attribute` using the local instance, falling back
    /// to `attribute.default_value` if no local instance exists.
    #[inline]
    pub fn get_attribute_value(&self, attribute: &Attributes) -> f64 {
        self.attributes.get_value(attribute)
    }

    /// Returns the base attribute value for `attribute` for this entity's type.
    #[inline]
    pub fn get_attribute_base(&self, attribute: &Attributes) -> f64 {
        self.attributes.get_base(attribute)
    }

    /// Undead: healing hurts them, harming heals them.
    #[must_use]
    pub fn is_inverted_heal_and_harm(&self) -> bool {
        self.entity
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_INVERTED_HEALING_AND_HARM)
    }

    /// Vanilla `HealOrHarmMobEffect`. False for other effects.
    /// `scale` from splash distance or 1 when drunk, `None` for an added effect,
    /// whose heal never goes negative. With a `source`, harm is indirect magic
    /// credited to it and its owner.
    pub fn apply_instant_effect(
        &self,
        effect_type: &StatusEffect,
        amplifier: u8,
        scale: Option<f64>,
        source: Option<EffectSource<'_>>,
    ) -> bool {
        let is_harm = if effect_type == &StatusEffect::INSTANT_DAMAGE {
            true
        } else if effect_type == &StatusEffect::INSTANT_HEALTH {
            false
        } else {
            return false;
        };
        // Java's int shift: wraps the count, so high amplifiers stay in range.
        let scaled = |base: i32| {
            let shifted = base.wrapping_shl(u32::from(amplifier));
            scale.map_or(shifted, |scale| (scale * f64::from(shifted) + 0.5) as i32) as f32
        };
        if is_harm == self.is_inverted_heal_and_harm() {
            let amount = scaled(4);
            self.heal(if scale.is_none() {
                amount.max(0.0)
            } else {
                amount
            });
        } else if let Some(dyn_self) = self
            .entity
            .world
            .load()
            .get_entity_by_id(self.entity.entity_id)
        {
            let (damage_type, direct, owner) = source
                .map_or((DamageType::MAGIC, None, None), |s| {
                    (DamageType::INDIRECT_MAGIC, Some(s.direct), s.owner)
                });
            dyn_self.damage_with_context(&*dyn_self, scaled(6), damage_type, None, direct, owner);
        }
        true
    }

    /// Update or insert the base value for an attribute on this entity.
    /// If the attribute doesn't exist locally yet, it will be inserted.
    pub fn set_attribute_base(&self, attribute: &Attributes, new_base: f64) {
        let mut map = self
            .attributes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(inst) = map.get_mut(&attribute.id) {
            inst.base_value = new_base;
            inst.mark_dirty();
        } else {
            let ai = AttributeInstance::new(new_base);
            ai.mark_dirty();
            map.insert(attribute.id, ai);
        }
    }

    /// Apply the effective attribute scale before publishing dimensions to clients.
    pub(crate) fn sync_attribute_scale(&self, mob: Option<&dyn super::mob::Mob>) {
        let raw_scale = self.get_attribute_value(&Attributes::SCALE) as f32;
        let scale = mob.map_or(raw_scale, |mob| mob.sanitize_scale(raw_scale));
        let scale = self
            .entity
            .behavior
            .as_ref()
            .map_or(scale, |behavior| behavior.sanitize_scale(scale));
        if (self.entity.scale.load() - scale).abs() > f32::EPSILON {
            self.entity.scale.store(scale);
            self.entity.refresh_dimensions();
        }
    }

    pub fn reset_effects_and_attributes(&self) {
        self.clear_effects_matching(|_| true);
    }

    fn clear_effects_matching(&self, predicate: impl Fn(&StatusEffect) -> bool) {
        if !self.has_active_effects() {
            return;
        }
        // Clear active effects and reset modified attributes
        let effects_to_remove: Vec<_> = {
            let lock = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.keys()
                .copied()
                .filter(|effect| predicate(effect))
                .collect()
        };

        for effect_type in effects_to_remove {
            self.remove_effect(effect_type);
        }
    }

    pub const fn entity_id(&self) -> i32 {
        self.entity.entity_id
    }

    // canBeAffected
    pub(crate) fn can_be_affected(&self, effect: &StatusEffect) -> bool {
        let entity_type = self.entity.entity_type;
        let immunities = [
            (
                &StatusEffect::INFESTED,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_INFESTED,
            ),
            (
                &StatusEffect::FREEZING,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_FREEZING,
            ),
            (
                &StatusEffect::OOZING,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_OOZING,
            ),
            (
                &StatusEffect::REGENERATION,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_REGENERATION,
            ),
            (
                &StatusEffect::POISON,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_POISON,
            ),
            (
                &StatusEffect::WITHER,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_WITHER,
            ),
            (
                &StatusEffect::WEAKNESS,
                &tag::EntityType::MINECRAFT_IMMUNE_TO_WEAKNESS,
            ),
        ];
        !immunities
            .iter()
            .any(|(status, tag)| effect == *status && entity_type.has_tag(tag))
    }

    pub fn add_effect(&self, effect: Effect) -> bool {
        self.add_effect_with_source(effect, None)
    }

    pub fn add_effect_with_source(&self, effect: Effect, source: Option<&dyn EntityBase>) -> bool {
        let _mutation = self.entity.checkpoint_mutation();
        if !self.allows_effect(&effect) {
            return false;
        }

        let effect_type = effect.effect_type;
        let amplifier = effect.amplifier;
        let merged = self.merge_effect(effect);

        if merged.changed {
            // The client only blends in a newly added effect.
            self.refresh_effect(&merged.active, merged.added);
        }

        // Runs on every add, after the new max absorption is in place.
        if effect_type == &StatusEffect::ABSORPTION {
            let granted = 4.0 * (f32::from(amplifier) + 1.0);
            self.set_absorption(
                self.absorption
                    .load()
                    .max(granted)
                    .min(self.get_max_absorption()),
            );
        }

        if !merged.changed {
            return false;
        }

        if effect_type == &StatusEffect::INVISIBILITY {
            self.entity.set_invisible(true);
        }
        if effect_type == &StatusEffect::GLOWING {
            self.entity.set_glowing_from_effect(true);
        }

        if merged.added
            && let Some(sound) = effect_type.apply_sound
        {
            let category = self.entity.entity_type.sound_source;
            self.entity.world.load().play_sound_fine(
                sound,
                category,
                &self.entity.pos.load(),
                1.0,
                1.0,
            );
        }
        if merged.added
            && let Some(mob_effect) = crate::entity::effect::get_mob_effect(effect_type)
        {
            mob_effect.on_effect_added(self, amplifier);
        }
        self.trigger_effects_changed(source);
        self.sync_effect_particles();

        true
    }

    fn allows_effect(&self, effect: &Effect) -> bool {
        use crate::plugin::api::events::entity::entity_potion_effect::EntityPotionEffectEvent;
        self.entity
            .behavior
            .as_ref()
            .is_none_or(|behavior| behavior.accepts_effects())
            && self.can_be_affected(effect.effect_type)
            && self
                .entity
                .world
                .load()
                .server
                .upgrade()
                .is_none_or(|server| {
                    let event = EntityPotionEffectEvent::new(
                        self.entity.entity_id,
                        effect.effect_type.translation_key.to_string(),
                        effect.duration,
                        effect.amplifier,
                    );
                    !server
                        .plugin_manager
                        .fire_blocking(&server, event)
                        .cancelled
                })
    }

    fn merge_effect(&self, effect: Effect) -> MergedEffect {
        let mut effects = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(current) = effects.get_mut(&effect.effect_type) else {
            effects.insert(effect.effect_type, effect.clone());
            self.set_has_active_effects(true);
            return MergedEffect {
                active: effect,
                changed: true,
                added: true,
            };
        };
        let mut chain = vec![current.clone()];
        if let Some(existing) = self
            .cold_lock()
            .and_then(|mut cold| cold.hidden_effects.remove(&effect.effect_type))
        {
            chain.extend(existing);
        }
        let changed = update_effect(&mut chain, 0, &effect);
        let mut chain = chain.into_iter();
        if let Some(updated) = chain.next() {
            *current = updated;
        }
        let hidden: Vec<_> = chain.collect();
        if !hidden.is_empty() {
            self.cold_lock_or_init()
                .hidden_effects
                .insert(effect.effect_type, hidden);
        }
        MergedEffect {
            active: current.clone(),
            changed,
            added: false,
        }
    }

    fn apply_effect_modifiers(&self, effect: &Effect) {
        for m in effect.effect_type.attribute_modifiers {
            let op = match m.operation {
                Operation::AddValue => ModifierOperation::Add,
                Operation::AddMultipliedBase => ModifierOperation::MultiplyBase,
                Operation::AddMultipliedTotal => ModifierOperation::MultiplyTotal,
            };
            let mod_inst = Modifier {
                id: m.id.to_string(),
                amount: m.base_value * (f64::from(effect.amplifier) + 1.),
                operation: op,
            };
            self.update_attribute(m.attribute, |inst| {
                if crate::entity::effect::is_custom_effect(effect.effect_type) {
                    // Derive custom modifiers from the saved effect on load.
                    // Removing a mod must not leave a permanent orphan modifier.
                    inst.add_or_replace_modifier(mod_inst);
                } else {
                    inst.add_or_replace_permanent_modifier(mod_inst);
                }
            });
        }
    }

    fn refresh_effect(&self, effect: &Effect, added: bool) {
        if !effect.effect_type.attribute_modifiers.is_empty() {
            self.apply_effect_modifiers(effect);

            let mut touched_attrs: Vec<pumpkin_data::attributes::Attributes> = Vec::new();
            for m in effect.effect_type.attribute_modifiers {
                if !touched_attrs.iter().any(|a| a.id == m.attribute.id) {
                    touched_attrs.push(m.attribute.clone());
                }
            }
            let touches_max_health = touched_attrs
                .iter()
                .any(|a| a.id == pumpkin_data::attributes::Attributes::MAX_HEALTH.id);
            let touches_max_absorption = touched_attrs
                .iter()
                .any(|a| a.id == pumpkin_data::attributes::Attributes::MAX_ABSORPTION.id);
            crate::entity::attributes::send_attribute_updates_for_living(self, touched_attrs);

            if touches_max_health {
                let max_health = self.get_max_health();
                if self.health.load() > max_health {
                    self.set_health(max_health);
                }
            }
            if touches_max_absorption {
                let max_absorption = self.get_max_absorption();
                if self.absorption.load() > max_absorption {
                    self.set_absorption(max_absorption);
                }
            }
        }

        self.send_effect_update(effect, added);
    }

    /// `added` marks a newly added effect, which the client blends in.
    fn send_effect_update(&self, effect: &Effect, added: bool) {
        if crate::entity::effect::is_custom_effect(effect.effect_type) {
            return;
        }
        let bedrock_event = if added {
            pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD
        } else {
            pumpkin_protocol::bedrock::client::CMobEffect::EVENT_MODIFY
        };
        let (je_packet, be_packet) = crate::entity::effect::effect_update_packets(
            self.entity.entity_id,
            effect,
            added,
            bedrock_event,
        );
        let chunk_pos = self.entity.chunk_pos.load();
        self.entity
            .world
            .load()
            .broadcast_to_chunk_editioned(chunk_pos, &je_packet, &be_packet);
    }

    /// Vanilla `onEffectUpdated` reaches only the entity's own player
    /// (`ServerPlayer.onEffectUpdated`) and players riding it (`sendEffectToPassengers`).
    fn send_effect_to_self_and_passengers(&self, effect: &Effect) {
        if crate::entity::effect::is_custom_effect(effect.effect_type) {
            return;
        }
        let (je_packet, be_packet) = crate::entity::effect::effect_update_packets(
            self.entity.entity_id,
            effect,
            false,
            pumpkin_protocol::bedrock::client::CMobEffect::EVENT_MODIFY,
        );
        if let Some(player) = self
            .entity
            .world
            .load()
            .get_player_by_id(self.entity.entity_id)
        {
            player.try_enqueue_packet_editioned(&je_packet, &be_packet);
        }
        let passengers = self
            .entity
            .passengers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            if let Some(player) = passenger.get_player() {
                player.try_enqueue_packet_editioned(&je_packet, &be_packet);
            }
        }
    }

    fn trigger_effects_changed(&self, source: Option<&dyn EntityBase>) {
        let world = self.entity.world.load();
        if let Some(player) = world.get_player_by_id(self.entity.entity_id) {
            player.trigger_effects_changed(source);
        }
    }

    fn sync_effect_particles(&self) {
        let effects = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let has_effects = !effects.is_empty();
        let particles = EffectParticles(
            effects
                .values()
                .filter(|effect| effect.show_particles)
                .map(EffectParticle::from_effect)
                .collect(),
        );
        let ambient = effects
            .values()
            .filter(|effect| effect.show_particles)
            .all(|effect| effect.ambient);
        drop(effects);

        self.entity
            .set_synced_data(tracked_data::living_entity::EFFECT_PARTICLES, particles);
        if has_effects {
            self.entity
                .set_synced_data(tracked_data::living_entity::EFFECT_AMBIENCE_ID, ambient);
        }
    }

    pub fn remove_effect(&self, effect_type: &'static StatusEffect) -> bool {
        let _mutation = self.entity.checkpoint_mutation();
        // Remove the effect
        let succeeded = {
            let mut active = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(mut cold) = self.cold_lock() {
                cold.hidden_effects.remove(&effect_type);
            }
            let removed = active.remove(&effect_type).is_some();
            if active.is_empty() {
                self.set_has_active_effects(false);
            }
            removed
        };

        // Broadcast effect removal
        self.entity
            .world
            .load()
            .send_remove_mob_effect(&self.entity, effect_type);

        // Remove attribute modifiers, if any
        if !effect_type.attribute_modifiers.is_empty() {
            let mut touched_attrs = Vec::new();

            for m in effect_type.attribute_modifiers {
                let id = m.id.to_string();

                // Clean local server state
                self.update_attribute(m.attribute, |inst| {
                    inst.remove_modifier(&id);
                });

                // Track unique attributes for the packet update
                if !touched_attrs
                    .iter()
                    .any(|a: &Attributes| a.id == m.attribute.id)
                {
                    touched_attrs.push(m.attribute.clone());
                }
            }

            // Sync the clean state to the client
            if !touched_attrs.is_empty() {
                crate::entity::attributes::send_attribute_updates_for_living(self, touched_attrs);
            }
        }

        // If absorption effect removed, clear current absorption amount and notify clients
        if effect_type == &StatusEffect::ABSORPTION {
            self.set_absorption(0.0);
        }

        // If health boost effect removed, clamp current health to new max and notify clients
        if effect_type == &StatusEffect::HEALTH_BOOST {
            let new_max = self.get_max_health();
            if self.health.load() > new_max {
                // Update local health and send both health and absorption metadata together
                self.set_health(new_max.max(0.0));
            }
        }

        // If invisible effect removed, disable invisibility
        if effect_type == &StatusEffect::INVISIBILITY {
            self.entity.set_invisible(false);
        }

        // If glowing effect removed, disable glowing
        if effect_type == &StatusEffect::GLOWING {
            self.entity.set_glowing_from_effect(false);
        }

        if succeeded {
            self.sync_effect_particles();
            self.trigger_effects_changed(None);
        }

        succeeded
    }

    pub fn has_effect(&self, effect: &'static StatusEffect) -> bool {
        if !self.has_active_effects() {
            return false;
        }
        self.active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&effect)
    }

    pub fn get_effect(&self, effect: &'static StatusEffect) -> Option<Effect> {
        if !self.has_active_effects() {
            return None;
        }
        self.active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&effect)
            .cloned()
    }

    pub fn is_in_fall_damage_resetting(&self) -> (bool, &Block) {
        let block_pos = self.entity.block_pos.load();
        let block = self.entity.world.load().get_block(&block_pos);
        (
            block.has_tag(&tag::Block::MINECRAFT_FALL_DAMAGE_RESETTING),
            block,
        )
    }

    // Check if the entity is in water
    pub fn is_in_water(&self) -> bool {
        self.entity.touching_water.load(Ordering::Relaxed)
    }

    // Check if the entity is in powder snow
    pub fn is_in_powder_snow(&self) -> bool {
        self.entity.is_in_powder_snow.load(Ordering::Relaxed)
    }

    pub fn should_prevent_fall_damage(&self) -> bool {
        let (prevents, block) = self.is_in_fall_damage_resetting();

        if block == &Block::SCAFFOLDING && !self.entity.is_sneaking() {
            return false;
        }

        if block == &Block::WATER {
            return true;
        }

        if self.entity.entity_type == &EntityType::PLAYER {
            if block == &Block::END_GATEWAY || block == &Block::END_PORTAL {
                return true;
            }

            if block == &Block::NETHER_PORTAL {
                let world = self.entity.world.load();
                let level_info = world.level_info.load();

                return level_info.game_rules.players_nether_portal_default_delay == 0;
            }
        }

        prevents
    }

    pub fn should_prevent_fall_damage_in_area(&self) -> bool {
        let world = self.entity.world.load();
        let block_pos = self.entity.block_pos.load().down();
        let entity_pos = self.entity.pos.load();

        let min = BlockPos(Vector3::new(
            block_pos.0.x - 1,
            block_pos.0.y,
            block_pos.0.z - 1,
        ));
        let max = BlockPos(Vector3::new(
            block_pos.0.x + 1,
            block_pos.0.y,
            block_pos.0.z + 1,
        ));
        let pos_iter = BlockPos::iterate(min, max);

        // FIXME: it seems the java server checks all blocks around with a raycast and check if miss or hit,
        // then added to a collision checker to handle in the tick handler
        for pos in pos_iter {
            let block = world.get_block(&pos);

            // Players report their own bounce. Reset the approach over slime
            // without protecting adjacent landings or changing mob restitution.
            if block == &Block::SLIME_BLOCK
                && pos == block_pos
                && self.entity.entity_type == &EntityType::PLAYER
            {
                return true;
            }

            if Self::PREVENT_AREA_FALL_DAMAGE_BLOCKS.contains(&block) {
                let block_center = Vector3::new(
                    f64::from(pos.0.x) + 0.5,
                    f64::from(pos.0.y) + 0.5,
                    f64::from(pos.0.z) + 0.5,
                );
                let distance = entity_pos.squared_distance_to_vec(&block_center);

                // Fetch safe fall distance from attribute
                let safe_distance = self.get_attribute_value(&Attributes::SAFE_FALL_DISTANCE);
                return distance.sqrt() <= safe_distance * safe_distance;
            }
        }

        false
    }

    pub fn is_immune_to_fall_damage(&self) -> bool {
        self.entity
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_FALL_DAMAGE_IMMUNE)
    }

    pub(crate) fn get_effective_gravity(&self, caller: &dyn EntityBase) -> f64 {
        let final_gravity = if self.entity.has_no_gravity() {
            0.0
        } else {
            caller.get_gravity()
        };

        if self.entity.velocity.load().y <= 0.0 && self.has_effect(&StatusEffect::SLOW_FALLING) {
            final_gravity.min(0.01)
        } else {
            final_gravity
        }
    }

    pub fn swing_hand(&self) {
        let world = self.entity.world.load();
        let entity_id = self.entity_id();

        let je_packet =
            pumpkin_protocol::java::client::play::CSwingArm::new(entity_id.into(), false);
        let be_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
            action: pumpkin_protocol::bedrock::server::animate::AnimateAction::SwingArm,
            target_actor_runtime_id: pumpkin_protocol::codec::var_ulong::VarULong(entity_id as u64),
            data: 0.0,
            swing_source: None,
            hand: 0,
        };

        world.broadcast_editioned(&je_packet, &be_packet);
    }

    pub fn swing_off_hand(&self) {
        let world = self.entity.world.load();
        let entity_id = self.entity_id();

        let je_packet = CSwingArm::new(entity_id.into(), true);
        let be_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
            action: pumpkin_protocol::bedrock::server::animate::AnimateAction::SwingArm,
            target_actor_runtime_id: pumpkin_protocol::codec::var_ulong::VarULong(entity_id as u64),
            data: 0.0,
            swing_source: None,
            hand: 1,
        };

        world.broadcast_editioned(&je_packet, &be_packet);
    }

    fn tick_movement(&self, caller: &dyn EntityBase) {
        if caller
            .get_mob()
            .is_some_and(|mob| mob.get_mob_entity().is_forced_sleeping())
        {
            self.entity.set_velocity(Vector3::default());
            return;
        }
        if let Some(mob) = caller.get_mob() {
            mob.before_mob_ai_step();
            if self.entity.is_removed() {
                return;
            }
            if mob.as_raider().is_some()
                || (mob.is_monster_class() && mob.get_light_level_dependent_magic_value() > 0.5)
            {
                self.no_action_time.fetch_add(2, Relaxed);
            }
        }
        let client_controlled = caller.get_mob().is_some()
            && caller
                .get_controlling_passenger()
                .is_some_and(|rider| rider.get_player().is_some());
        if self.jumping_cooldown.load(Relaxed) != 0 {
            self.jumping_cooldown.fetch_sub(1, Relaxed);
        }

        let should_swim_in_fluids = caller.get_player().is_none_or(|player| !player.is_flying());

        self.entity.check_zero_velo();

        let mut movement_input = self.movement_input.load();

        movement_input.x *= 0.98;

        movement_input.z *= 0.98;

        self.movement_input.store(movement_input);

        if caller.is_immobile() {
            self.jumping.store(false, Relaxed);
            let input = self.movement_input.load();
            self.movement_input.store(Vector3::new(0.0, input.y, 0.0));
        } else if let Some(mob) = caller.get_mob()
            && !mob.get_mob_entity().is_no_ai()
            && !client_controlled
        {
            // Prepare old motion before controllers produce this tick's inputs.
            mob.get_mob_entity().server_ai_step(mob, caller);
        }

        self.tick_jumping(caller, should_swim_in_fluids);

        if self.has_effect(&StatusEffect::SLOW_FALLING)
            || self.has_effect(&StatusEffect::LEVITATION)
        {
            self.entity.fall_distance.store(0.0);
        }

        // Vanilla Mob.isEffectiveAi / Mannequin.isEffectiveAi: non-effective AI entities don't travel.
        let effective_ai = caller.is_effective_ai() && !client_controlled;

        if client_controlled {
            self.entity.velocity.store(Vector3::default());
        } else if effective_ai {
            use crate::entity::mob::{EmbeddedTravel, embedded_mob_travel};
            match embedded_mob_travel(caller, self.movement_input.load()) {
                Some(EmbeddedTravel::Complete) => {}
                Some(EmbeddedTravel::Input(input)) => {
                    self.movement_input.store(input);
                    self.travel(caller);
                }
                None => {
                    // A mob with its own travel, e.g. the allay, replaces the default one.
                    if !caller.get_mob().is_some_and(|mob| mob.travel(caller)) {
                        self.travel(caller);
                    }
                }
            }
        }

        let suffocating = self.entity.apply_effects_from_blocks(caller);

        if suffocating && self.entity.pose.load() != EntityPose::Sleeping {
            caller.damage(caller, 1.0, DamageType::IN_WALL);
        }

        self.push_entities(caller);

        if caller.is_sensitive_to_water() && self.entity.is_in_water_or_rain() {
            caller.damage(caller, 1.0, DamageType::DROWN);
        }

        if let Some(ageable) = caller
            .get_mob()
            .filter(|mob| !mob.has_logical_breeding())
            .and_then(|mob| mob.as_ageable())
            && self.entity.is_alive()
            && !self.is_dead_or_dying()
        {
            ageable.ageable_ai_step();
        }

        if let Some(mob) = caller.get_mob() {
            mob.mob_ai_step();
            crate::entity::mob::pick_up_nearby_items(mob);
            if mob.ticks_body_rotation() {
                mob.tick_body_rotation(mob);
            }
        }
    }

    fn tick_jumping(&self, caller: &dyn EntityBase, should_swim_in_fluids: bool) {
        if self.jumping.load(SeqCst) && should_swim_in_fluids {
            let on_ground = self.entity.on_ground.load(SeqCst);
            let threshold = if on_ground {
                self.get_swim_height()
            } else {
                0.0
            };
            let in_lava = self.entity.lava_height.load() > threshold;
            let in_water = self.entity.water_height.load() > threshold;

            if in_water || in_lava {
                // Swim upward.
                let mut velo = self.entity.velocity.load();
                if let Some(mob) = caller.get_mob() {
                    mob.jump_in_liquid(&mut velo, in_lava && !in_water);
                } else {
                    velo.y += 0.04;
                }
                self.entity.velocity.store(velo);
            } else if on_ground && self.jumping_cooldown.load(SeqCst) == 0 {
                self.jump(caller);
                self.jumping_cooldown.store(10, SeqCst);
            }
        } else {
            self.jumping_cooldown.store(0, SeqCst);
        }
    }

    pub(crate) fn push_entities(&self, dyn_self: &dyn EntityBase) {
        let mob = dyn_self.get_mob();
        if mob.is_some_and(|mob| !mob.pushes_entities()) {
            return;
        }
        let push_filter = mob.and_then(crate::entity::mob::push_filter);

        let world = self.entity.world.load();
        let entity_bb = self.entity.bounding_box.load();
        if !world.has_other_entity_or_player_in_box(&entity_bb, self.entity.entity_id) {
            return;
        }
        let mut own_team: Option<Option<crate::world::scoreboard::TeamCollisionInfo>> = None;

        thread_local! {
            static PUSHABLE_SCRATCH: std::cell::RefCell<Vec<Arc<dyn EntityBase>>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        const MAX_RETAINED_PUSHABLE: usize = 64;

        let mut pushable = PUSHABLE_SCRATCH.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
        pushable.clear();
        world.collect_all_at_box_filtered_into(
            &entity_bb,
            |ty| {
                const SKIP_IDS: [u16; 5] = [
                    EntityType::ITEM.id,
                    EntityType::EXPERIENCE_ORB.id,
                    EntityType::BLOCK_DISPLAY.id,
                    EntityType::ITEM_DISPLAY.id,
                    EntityType::TEXT_DISPLAY.id,
                ];
                !SKIP_IDS.contains(&ty.id)
            },
            |entity| {
                let entity_ref = entity.get_entity();
                if entity_ref.entity_id == self.entity.entity_id
                    || entity.is_spectator()
                    || !entity.is_pushable()
                    || push_filter.is_some_and(|allows| !allows(&self.entity, entity_ref))
                {
                    return false;
                }
                let own = own_team.get_or_insert_with(|| dyn_self.get_team_collision_info());
                is_allowed_by_team_collision_rules(
                    own.as_ref(),
                    entity.get_team_collision_info().as_ref(),
                )
            },
            &mut pushable,
        );

        if pushable.is_empty() {
            PUSHABLE_SCRATCH.with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.capacity() < pushable.capacity() {
                    *slot = pushable;
                }
            });
            return;
        }

        // Entity cramming check
        let max_cramming = match world.get_game_rule(&GameRule::MaxEntityCramming) {
            GameRuleValue::Int(value) => value,
            GameRuleValue::Bool(_) => 0,
        };
        if max_cramming > 0
            && pushable.len() as i64 > max_cramming - 1
            && rand::random::<u32>().is_multiple_of(4)
        {
            let count = pushable
                .iter()
                .filter(|entity| !entity.is_passenger())
                .count();
            if count as i64 > max_cramming - 1 {
                dyn_self.damage(dyn_self, 6.0, DamageType::CRAMMING);
            }
        }

        for entity in &pushable {
            if let Some(mob) = mob {
                mob.do_push(entity);
            }
            if mob.is_none_or(|mob| mob.can_push_entity(entity.as_ref())) {
                entity.push(dyn_self);
            }
        }
        pushable.clear();
        if pushable.capacity() > MAX_RETAINED_PUSHABLE {
            pushable.shrink_to(MAX_RETAINED_PUSHABLE);
        }
        PUSHABLE_SCRATCH.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.capacity() < pushable.capacity() {
                *slot = pushable;
            }
        });
    }

    /// Vanilla `LivingEntity.travel`, without gliding yet. Returns the horizontal friction.
    fn travel(&self, caller: &dyn EntityBase) -> f64 {
        let should_swim_in_fluids = caller.get_player().is_none_or(|player| !player.is_flying());
        let touching_water = self.entity.touching_water.load(SeqCst);
        let can_stand_on_fluid = || {
            caller.get_mob().is_some_and(|mob| {
                let world = self.entity.world.load();
                crate::entity::mob::can_stand_on_fluid(
                    mob,
                    world.get_fluid(&self.entity.block_pos.load()),
                )
            })
        };
        if self.entity.is_in_liquid() && should_swim_in_fluids && !can_stand_on_fluid() {
            self.travel_in_fluid(caller, touching_water)
        } else {
            self.travel_in_air(caller)
        }
    }

    pub(crate) fn compute_modified_friction(friction: f32, modifier: f32) -> f64 {
        f64::from((1.0 - (1.0 - friction) * modifier).clamp(0.0, 1.0))
    }

    /// Vanilla `LivingEntity.getAirDrag`.
    pub(crate) fn get_air_drag(&self, caller: &dyn EntityBase) -> f64 {
        Self::compute_modified_friction(
            if caller.is_flutterer() { 0.91 } else { 0.98 },
            self.get_attribute_value(&Attributes::AIR_DRAG_MODIFIER) as f32,
        )
    }

    /// `getFrictionInfluencedSpeed`.
    pub(crate) fn friction_influenced_speed(speed: f64, block_friction: f64) -> f64 {
        if block_friction > Self::FRICTION_SPEED_THRESHOLD {
            speed * 0.216_000_02 / block_friction.powi(3)
        } else {
            speed
        }
    }

    fn get_block_friction(&self) -> f64 {
        if self.entity.on_ground.load(Relaxed) {
            Self::compute_modified_friction(
                self.entity
                    .world
                    .load()
                    .get_block(&self.entity.get_block_pos_below_that_affects_my_movement())
                    .slipperiness,
                self.get_attribute_value(&Attributes::FRICTION_MODIFIER) as f32,
            )
        } else {
            1.0
        }
    }

    fn travel_in_air(&self, caller: &dyn EntityBase) -> f64 {
        // applyMovementInput

        let effective_speed = if caller.get_mob().is_some() {
            f64::from(self.get_speed())
        } else {
            self.get_attribute_value(&Attributes::MOVEMENT_SPEED)
        };

        let air_drag_modifier = self.get_attribute_value(&Attributes::AIR_DRAG_MODIFIER) as f32;
        let air_drag = Self::compute_modified_friction(0.91, air_drag_modifier);
        let block_friction = self.get_block_friction();
        let speed = if self.entity.on_ground.load(Relaxed) {
            Self::friction_influenced_speed(effective_speed, block_friction)
        } else {
            caller.get_player().map_or(
                Self::DEFAULT_OFF_GROUND_SPEED,
                super::player::Player::get_off_ground_speed,
            )
        };
        let friction = block_friction * air_drag;

        self.entity
            .update_velocity_from_input(self.movement_input.load(), speed);

        self.apply_climbing_speed(caller);

        self.make_move(caller);

        let mut velo = self.entity.velocity.load();

        let can_powder_snow_climb = self.entity.was_in_powder_snow.load(Relaxed)
            && crate::block::blocks::powder_snow::can_entity_walk_on_powder_snow(caller);

        if (self.entity.horizontal_collision.load(SeqCst) || self.jumping.load(SeqCst))
            && (caller.on_climbable() || can_powder_snow_climb)
        {
            velo.y = 0.2;
        }

        let levitation = self.get_effect(&StatusEffect::LEVITATION);

        if let Some(lev) = levitation {
            velo.y += 0.05f64.mul_add(f64::from(lev.amplifier + 1), -velo.y) * 0.2;
        } else {
            velo.y -= self.get_effective_gravity(caller);

            // TODO: If world is not loaded: replace effective gravity with:

            // if below world's bottom y then -0.1, else 0.0
        }

        if !self.discard_friction.load(Relaxed) {
            velo.x *= friction;
            velo.z *= friction;
            velo.y *= caller.get_y_velocity_drag().unwrap_or_else(|| {
                if caller.is_flutterer() {
                    air_drag
                } else {
                    Self::compute_modified_friction(0.98, air_drag_modifier)
                }
            });
        }

        self.entity.velocity.store(velo);
        friction
    }

    pub(crate) fn travel_flying(&self, caller: &dyn EntityBase) {
        self.travel_flying_with_speed(caller, self.get_speed());
    }

    /// Flies with `air_speed` out of fluids, slowing down in water and lava.
    pub(crate) fn travel_flying_with_speed(&self, caller: &dyn EntityBase, air_speed: f32) {
        let (speed, drag) = if self.entity.is_in_water() {
            (f64::from(0.02f32), f64::from(0.8f32))
        } else if self.entity.touching_lava.load(Relaxed) {
            (f64::from(0.02f32), 0.5)
        } else {
            (f64::from(air_speed), f64::from(0.91f32))
        };
        self.entity
            .update_velocity_from_input(self.movement_input.load(), speed);
        self.make_move(caller);
        self.entity
            .velocity
            .store(self.entity.velocity.load() * drag);
    }

    /// Vanilla `LivingEntity.travelInWater`. Returns the horizontal friction.
    pub(crate) fn travel_in_water(
        &self,
        caller: &dyn EntityBase,
        gravity: f64,
        falling: bool,
    ) -> f64 {
        let old_y = self.entity.pos.load().y;
        let movement_input = self.movement_input.load();
        let effective_speed = if caller.get_mob().is_some() {
            f64::from(self.get_speed())
        } else {
            self.get_attribute_value(&Attributes::MOVEMENT_SPEED)
        };
        let mut friction = if self.entity.sprinting.load(Relaxed) {
            0.9
        } else {
            f64::from(self.water_movement_speed_multiplier)
        };

        let mut speed = 0.02;

        // Apply water movement efficiency attribute
        let mut water_movement_efficiency =
            self.get_attribute_value(&Attributes::WATER_MOVEMENT_EFFICIENCY);

        if water_movement_efficiency > 0.0 {
            if !self.entity.on_ground.load(SeqCst) {
                water_movement_efficiency *= 0.5;
            }

            friction += (0.546_000_06 - friction) * water_movement_efficiency;
            speed += (effective_speed - speed) * water_movement_efficiency;
        }

        if self.has_effect(&StatusEffect::DOLPHINS_GRACE) {
            friction = 0.96;
        }

        self.entity
            .update_velocity_from_input(movement_input, speed);

        self.make_move(caller);

        let mut velo = self.entity.velocity.load();
        if self.entity.horizontal_collision.load(SeqCst) && caller.on_climbable() {
            velo.y = 0.2;
        }

        velo = velo.multiply(friction, 0.8, friction);

        self.apply_fluid_moving_speed(&mut velo.y, gravity, falling);
        self.entity.velocity.store(velo);
        self.jump_out_of_fluid(caller, old_y);
        friction
    }

    fn travel_in_fluid(&self, caller: &dyn EntityBase, water: bool) -> f64 {
        let movement_input = self.movement_input.load();

        let falling = self.entity.velocity.load().y <= 0.0;
        let gravity = self.get_effective_gravity(caller);

        if water {
            // Only players read the friction, and they are never mobs.
            if let Some(mob) = caller.get_mob() {
                if mob
                    .get_mob_entity()
                    .carrier_behavior_disabled(carrier_behavior::WATER_TRAVEL)
                {
                    self.travel_in_water(caller, gravity, falling);
                } else {
                    mob.travel_in_water(caller, gravity, falling);
                }
                mob.mob_travel_in_fluid(caller);
                return 1.0;
            }
            return self.travel_in_water(caller, gravity, falling);
        }

        let old_y = self.entity.pos.load().y;
        self.entity.update_velocity_from_input(movement_input, 0.02);

        self.make_move(caller);
        super::worn_fluid::adjust(
            self,
            caller,
            super::worn_fluid::FluidTravelPhase::LavaAfterMove,
        );

        let mut velo = self.entity.velocity.load();

        if self.entity.lava_height.load() <= self.get_swim_height() {
            velo.x *= 0.5;
            velo.z *= 0.5;
            velo.y *= 0.8;

            self.apply_fluid_moving_speed(&mut velo.y, gravity, falling);
        } else {
            velo = velo * 0.5;
        }

        if gravity != 0.0 {
            velo.y -= gravity / 4.0; // Negative gravity = buoyancy
        }

        self.entity.velocity.store(velo);
        self.jump_out_of_fluid(caller, old_y);
        if let Some(mob) = caller.get_mob() {
            mob.mob_travel_in_fluid(caller);
        }
        0.5
    }

    fn jump_out_of_fluid(&self, caller: &dyn EntityBase, old_y: f64) {
        if !self.jumping.load(SeqCst)
            && !self.entity.is_swimming()
            && caller.get_controlling_passenger().is_none()
        {
            return;
        }
        let mut velo = self.entity.velocity.load();
        if !self.entity.horizontal_collision.load(SeqCst) {
            return;
        }
        let lift = velo.y + f64::from(0.6f32) - self.entity.pos.load().y + old_y;
        let bounding_box = self
            .entity
            .bounding_box
            .load()
            .shift(Vector3::new(velo.x, lift, velo.z));
        let world = self.entity.world.load();
        if world.is_space_empty(bounding_box) && !world.contains_any_liquid(bounding_box) {
            velo.y = f64::from(0.3f32);
            self.entity.velocity.store(velo);
        }
    }

    fn apply_fluid_moving_speed(&self, dy: &mut f64, gravity: f64, falling: bool) {
        if gravity != 0.0 && !self.entity.sprinting.load(Relaxed) {
            if falling && (*dy - 0.005).abs() >= 0.003 && (*dy - gravity / 16.0).abs() < 0.003 {
                *dy = -0.003;
            } else {
                *dy -= gravity / 16.0;
            }
        }
    }

    pub(crate) fn make_move(&self, caller: &dyn EntityBase) {
        if self.entity.entity_type == &EntityType::PLAYER {
            // The client owns the position, only the landing of `move` applies
            let mut velo = self.entity.velocity.load();
            if self.entity.on_ground.load(Relaxed) && velo.y < 0.0 {
                velo.y = 0.0;
            }
            // Vanilla `restituteMovementAfterCollisions`: a wall stops or bounces that axis
            let moved = if velo.horizontal_length_squared() > 0.0 {
                self.entity.collide(velo, caller).movement
            } else {
                velo
            };
            let x_hit = (velo.x - moved.x).abs() >= 1.0e-5;
            let z_hit = (velo.z - moved.z).abs() >= 1.0e-5;
            if x_hit || z_hit {
                let bounce = if caller.is_suppressing_bounce() {
                    0.0
                } else {
                    -super::bouncy::entity_bounciness(caller)
                };
                if x_hit {
                    velo.x *= bounce;
                }
                if z_hit {
                    velo.z *= bounce;
                }
            }
            self.entity.velocity.store(velo);
        } else {
            self.entity.move_entity(caller, self.entity.velocity.load());
        }

        self.check_climbing(caller);
    }

    /// Vanilla `LivingEntity.onClimbable` for the block at the feet. Read-only, since other
    /// entities query it from their own tick (`is_pushable`).
    pub fn on_climbable(&self) -> bool {
        let pos = self.entity.block_pos.load();
        let world = self.entity.world.load();
        let (block, state_id) = world.get_block_and_state_id(&pos);

        if self.entity.fall_flying.load(Relaxed)
            && block.has_tag(&tag::Block::MINECRAFT_CAN_GLIDE_THROUGH)
        {
            return false;
        }

        if block.has_tag(&tag::Block::MINECRAFT_CLIMBABLE) {
            return true;
        }

        if block.has_tag(&tag::Block::MINECRAFT_TRAPDOORS) {
            let trapdoor = OakTrapdoorLikeProperties::from_state_id(state_id);
            if trapdoor.open {
                let below = pos.down();
                let (below_block, below_id) = world.get_block_and_state_id(&below);
                if below_block == &Block::LADDER {
                    let ladder = LadderLikeProperties::from_state_id(below_id);
                    if ladder.facing == trapdoor.facing {
                        return true;
                    }
                }
            }
        }

        false
    }

    /// Vanilla `LivingEntity.isPushable` for the caller's own `onClimbable`, without the
    /// unloaded-chunk short circuit: Pumpkin only ticks entities in ticking chunks.
    pub fn can_be_pushed(&self, on_climbable: bool) -> bool {
        self.health.load() > 0.0 && !self.dead.load(Relaxed) && !on_climbable
    }

    /// Stores the climb state of the end position, only from this entity's own tick.
    fn check_climbing(&self, caller: &dyn EntityBase) {
        let climbing = caller.on_climbable();
        self.climbing.store(climbing, Relaxed);
        if climbing {
            self.climbing_pos.store(Some(self.entity.block_pos.load()));
        } else if self.entity.on_ground.load(SeqCst) {
            self.climbing_pos.store(None);
        }
    }

    fn apply_climbing_speed(&self, caller: &dyn EntityBase) {
        if caller.on_climbable() {
            self.entity.fall_distance.store(0.0);

            let mut velo = self.entity.velocity.load();

            let pos = 0.15;

            let neg = -0.15;

            if velo.x < neg {
                velo.x = neg;
            } else if velo.x > pos {
                velo.x = pos;
            }

            if velo.z < neg {
                velo.z = neg;
            } else if velo.z > pos {
                velo.z = pos;
            }

            velo.y = velo.y.max(neg);

            // TODO
            // if velo.y < 0.0
            //     && self.entity.entity_type == &EntityType::PLAYER
            //     && self.entity.sneaking.load(Relaxed)
            // {
            //     let block = self
            //         .entity
            //         .world
            //         .read()
            //         .await
            //         .get_block(&self.entity.block_pos.load())
            //         .await;

            //     if let Some(props) = block.properties(block.default_state.id) {
            //         if props.name() == "ScaffoldingLikeProperties" {
            //             velo.y = 0.0;
            //         }
            //     }
            // }

            self.entity.velocity.store(velo);
        }
    }

    pub fn get_swim_height(&self) -> f64 {
        let eye_height = self.entity.get_eye_height();

        if self.entity.entity_type == &EntityType::BREEZE {
            eye_height
        } else if self.entity.entity_type == &EntityType::SULFUR_CUBE {
            f64::from(self.entity.height()) * 0.2
        } else if eye_height < 0.4 {
            0.0
        } else {
            0.4
        }
    }

    pub(super) fn jump(&self, caller: &dyn EntityBase) {
        let mob = caller.get_mob();
        if let Some(cube) = mob.and_then(crate::entity::mob::Mob::as_cube_mob) {
            crate::entity::mob::cube_mob::jump_from_ground(cube);
            return;
        }
        self.jump_from_ground(mob.map_or(1.0, crate::entity::mob::Mob::jump_power_multiplier));
        if let Some(mob) = mob {
            mob.on_jump_from_ground();
        }
    }

    pub(crate) fn jump_from_ground(&self, multiplier: f32) {
        let jump = self.get_jump_velocity(f64::from(multiplier));

        if jump <= 1.0e-5 {
            return;
        }

        let mut velo = self.entity.velocity.load();

        velo.y = jump.max(velo.y);

        if self.entity.sprinting.load(Relaxed) {
            let yaw = f64::from(self.entity.yaw.load()).to_radians();

            velo.x -= yaw.sin() * 0.2;
            velo.z += yaw.cos() * 0.2;
        }

        self.entity.velocity.store(velo);

        self.entity.velocity_dirty.store(true, SeqCst);
    }

    pub(crate) fn get_jump_velocity(&self, mut strength: f64) -> f64 {
        strength *= self.get_attribute_value(&Attributes::JUMP_STRENGTH);
        strength *= f64::from(self.entity.get_jump_velocity_multiplier());
        strength + f64::from(self.get_jump_boost_power())
    }

    #[must_use]
    pub fn get_jump_boost_power(&self) -> f32 {
        self.get_effect(&StatusEffect::JUMP_BOOST)
            .map_or(0.0, |effect| 0.1 * (f32::from(effect.amplifier) + 1.0))
    }

    pub fn fall(&self, caller: &dyn EntityBase, height_difference: f64, ground: bool) {
        if caller
            .get_mob()
            .is_some_and(|mob| !mob.should_check_fall_damage())
        {
            return;
        }
        if !ground && height_difference >= 0.0 {
            return;
        }
        let reset = self.should_prevent_fall_damage();
        let prevent_fall_damage = reset || self.should_prevent_fall_damage_in_area();
        if !ground {
            let distance = if prevent_fall_damage {
                0.0
            } else {
                fall_distance_after_move(self.entity.fall_distance.load(), height_difference, false)
            };
            self.entity.fall_distance.store(distance);
            return;
        }
        let fall_distance = fall_distance_after_move(
            self.entity.fall_distance.swap(0.0),
            height_difference,
            prevent_fall_damage,
        );
        if fall_distance > 0.0 {
            self.on_changed_block(caller, self.entity.block_pos.load());
            if let Some(player) = caller.get_player() {
                let current_y = self.entity.pos.load().y;
                player.trigger_advancement(
                    crate::entity::player::advancement::trigger::AdvancementTrigger::FallFromHeight {
                        distance_y: fall_distance,
                        from_y: current_y + fall_distance,
                        to_y: current_y,
                    },
                );
            }
        }
        let world = self.entity.world.load();
        let position = self.entity.get_pos_with_y_offset(0.2).0;
        // Vanilla `fallOn` runs for creative players and fall immune mobs too (farmland,
        // turtle eggs); `cause_fall_damage` filters the damage itself
        if !prevent_fall_damage && fall_distance > 0.0 {
            let (block, state) = world.get_block_and_state(&position);
            world
                .block_registry
                .on_landed_upon(crate::block::OnLandedUponArgs {
                    world: &world,
                    block,
                    position,
                    state_id: state.id,
                    fall_distance,
                    entity: caller,
                });
            self.entity.emit_hit_ground(caller, &world, state);
        } else if !reset && prevent_fall_damage && (fall_distance > 0.0 || height_difference < 0.0)
        {
            // Nearby climbable blocks suppress damage even on a solid landing.
            self.entity
                .emit_hit_ground(caller, &world, world.get_block_state(&position));
        }
    }

    /// Applies fall damage through the mob's override when it has one.
    pub fn handle_fall_damage(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f64,
        damage_modifier: f32,
    ) -> bool {
        self.handle_fall_damage_from(caller, fall_distance, damage_modifier, DamageType::FALL)
    }

    /// `handle_fall_damage` with a damage source other than `fall`, such as `stalagmite`.
    pub fn handle_fall_damage_from(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f64,
        damage_modifier: f32,
        damage_type: DamageType,
    ) -> bool {
        caller.get_mob().map_or_else(
            || self.cause_fall_damage(caller, fall_distance, damage_modifier, damage_type),
            |mob| {
                crate::entity::mob::Mob::cause_fall_damage(
                    mob,
                    caller,
                    fall_distance,
                    damage_modifier,
                    damage_type,
                )
            },
        )
    }

    pub fn cause_fall_damage(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f64,
        damage_modifier: f32,
        damage_type: DamageType,
    ) -> bool {
        let fall_distance = LIVING_FALL_HOOK
            .get()
            .map_or(fall_distance, |hook| hook(caller, fall_distance));
        let may_fly = caller.get_player().is_some_and(|player| {
            player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .allow_flying
        });
        if may_fly || self.is_immune_to_fall_damage() {
            return false;
        }

        // Vanilla parity: the fall_damage gamerule only affects players.
        if caller.get_player().is_some()
            && !self
                .entity
                .world
                .load()
                .level_info
                .load()
                .game_rules
                .fall_damage
        {
            return false;
        }

        if fall_distance >= 2.0
            && let Some(player) = caller.get_player()
        {
            player.increment_stat(
                StatisticCategory::Custom,
                CustomStatistic::FallOneCm as i32,
                (fall_distance * 100.0).round() as i32,
            );
        }

        let impact_pos = if (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) == 0 {
            None
        } else {
            self.cold_lock()
                .and_then(|cold| cold.current_impulse_impact_pos)
        };
        let effective_fall_distance = impact_pos.map_or(fall_distance, |impact_pos| {
            let effective = fall_distance.min(impact_pos.y - self.entity.pos.load().y);
            if effective <= 0.0 {
                self.reset_current_impulse_context();
            } else {
                self.try_reset_current_impulse_context();
            }
            effective
        });

        self.entity.propagate_fall_to_passengers(
            effective_fall_distance,
            damage_modifier,
            damage_type,
        );
        let damage = self.calculate_fall_damage(caller, effective_fall_distance, damage_modifier);
        if damage <= 0 {
            return false;
        }
        self.reset_current_impulse_context();
        caller.play_entity_sound(Self::get_fall_damage_sound(caller, damage), 1.0, 1.0);
        self.play_block_fall_sound(caller);
        self.damage(caller, damage as f32, damage_type);
        true
    }

    fn calculate_fall_damage(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f64,
        damage_modifier: f32,
    ) -> i32 {
        caller.get_mob().map_or_else(
            || self.base_fall_damage(fall_distance, damage_modifier),
            |mob| {
                let damage = mob.calculate_fall_damage(fall_distance, damage_modifier);
                mob.get_mob_entity().reduce_physical_fall_damage(damage)
            },
        )
    }

    pub fn base_fall_damage(&self, fall_distance: f64, damage_modifier: f32) -> i32 {
        if self.is_immune_to_fall_damage() {
            return 0;
        }
        let fall_power =
            fall_distance + 1.0E-6 - self.get_attribute_value(&Attributes::SAFE_FALL_DISTANCE);
        (fall_power
            * f64::from(damage_modifier)
            * self.get_attribute_value(&Attributes::FALL_DAMAGE_MULTIPLIER))
        .floor() as i32
    }

    /// Vanilla `getFallDamageSound`.
    pub(crate) fn get_fall_damage_sound(caller: &dyn EntityBase, damage: i32) -> Sound {
        let (small, big) = caller.get_fall_sounds();
        if damage > 4 { big } else { small }
    }

    /// Vanilla `playBlockFallSound`: the fall sound of the block landed on.
    pub fn play_block_fall_sound(&self, caller: &dyn EntityBase) {
        if self.entity.is_silent() {
            return;
        }
        let pos = self.entity.pos.load();
        let block_pos = BlockPos::new(
            pos.x.floor() as i32,
            (pos.y - 0.2).floor() as i32,
            pos.z.floor() as i32,
        );
        let state = self.entity.world.load().get_block_state(&block_pos);
        if !state.is_air() {
            let sound_type = state.get_sound_type();
            if let Some(fall_sound) = sound_type.fall_sound {
                caller.play_entity_sound(
                    fall_sound,
                    sound_type.volume * 0.5,
                    sound_type.pitch * 0.75,
                );
            }
        }
    }

    #[allow(clippy::redundant_closure_for_method_calls)]
    /// Builds the chat death message for this entity: picks the
    /// `death.attack.<id>` (or the `.player` variant when a killer entity is
    /// known, or the kill-credit name when the killer is offline/removed)
    /// translation and fills in the victim and killer display names.
    pub fn get_death_message(
        dyn_self: &dyn EntityBase,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> TextComponent {
        let kill_credit = dyn_self.get_living_entity().and_then(Self::get_kill_credit);
        let kill_credit_name = kill_credit.as_deref().map(death_name);

        if let Some(living) = dyn_self.get_living_entity() {
            return match living.cold_lock() {
                Some(cold) => cold
                    .combat_tracker
                    .get_death_message(death_name(dyn_self), kill_credit_name),
                None => {
                    CombatTracker::new().get_death_message(death_name(dyn_self), kill_credit_name)
                }
            };
        }

        if let Some(cause) = cause
            && source.is_some()
        {
            TextComponent::translate_cross(
                format!("death.attack.{}", damage_type.message_id),
                format!("death.attack.{}", damage_type.message_id),
                [death_name(dyn_self), death_name(cause)],
            )
        } else if let Some(killer) = cause.or(source).map(death_name).or(kill_credit_name) {
            TextComponent::translate_cross(
                format!("death.attack.{}.player", damage_type.message_id),
                format!("death.attack.{}.player", damage_type.message_id),
                [death_name(dyn_self), killer],
            )
        } else {
            TextComponent::translate_cross(
                format!("death.attack.{}", damage_type.message_id),
                format!("death.attack.{}", damage_type.message_id),
                [death_name(dyn_self)],
            )
        }
    }

    /// Select delayed publication from the initial native death callback.
    pub fn defer_death_loot(&self, options: DeathDropOptions) -> bool {
        if self.health.load() > 0.0 || self.death_time.load(Relaxed) != 0 {
            return false;
        }
        let mut state = self.cold_lock_or_init();
        if state.delayed_death_loot.is_some() || state.immediate_death_drop_options.is_some() {
            return false;
        }
        state.delayed_death_loot = Some(DelayedDeathLoot {
            options,
            items: Vec::new(),
            experience: 0,
            position: None,
        });
        true
    }

    /// Customize native table/equipment item entities without delaying their publication or XP.
    /// This is accepted once, during the initial death callback, and conflicts with deferred loot.
    pub fn set_immediate_death_drop_options(&self, options: ImmediateDeathDropOptions) -> bool {
        if self.health.load() > 0.0 || self.death_time.load(Relaxed) != 0 {
            return false;
        }
        let mut state = self.cold_lock_or_init();
        if state.delayed_death_loot.is_some() || state.immediate_death_drop_options.is_some() {
            return false;
        }
        state.immediate_death_drop_options = Some(options);
        true
    }

    /// Set the publication position from the final death tick when items are pending.
    pub fn move_delayed_death_items(&self, position: Vector3<f64>) -> bool {
        let Some(mut state) = self.cold_lock() else {
            return false;
        };
        if self.death_time.load(Relaxed) < self.death_animation_ticks.load(Relaxed) {
            return false;
        }
        let Some(loot) = state
            .delayed_death_loot
            .as_mut()
            .filter(|loot| !loot.items.is_empty())
        else {
            return false;
        };
        loot.position = Some(position);
        true
    }

    /// Release one existing rolled stack during this native corpse's death animation.
    /// Never rolls loot again or consumes a stack if the destination cannot accept it.
    pub fn release_one_deferred_item(
        &self,
        position: Vector3<f64>,
        velocity: Vector3<f64>,
    ) -> bool {
        let time = self.death_time.load(Relaxed);
        if self.health.load() > 0.0
            || time == 0
            || time >= self.death_animation_ticks.load(Relaxed)
            || self.entity.removed.load(Relaxed)
        {
            return false;
        }
        let world = self.entity.world.load_full();
        let len = self
            .cold_lock()
            .and_then(|state| i32::try_from(state.delayed_death_loot.as_ref()?.items.len()).ok());
        let Some(index) = len.and_then(|len| self.entity.next_combat_int(len)) else {
            return false;
        };
        let Some((item, options)) = self.cold_lock().and_then(|mut state| {
            let loot = state.delayed_death_loot.as_mut()?;
            let index = usize::try_from(index)
                .ok()
                .filter(|&i| i < loot.items.len())?;
            Some((loot.items.remove(index), loot.options))
        }) else {
            return false;
        };
        let x = position.x.floor() as i32;
        let z = position.z.floor() as i32;
        if world.has_chunks_at(x, z, x, z)
            && world.spawn_directed_death_item(position, velocity, item.clone(), options)
        {
            return true;
        }
        // A denied item/entity spawn does not spend the corpse's original stack.
        if let Some(mut state) = self.cold_lock()
            && let Some(loot) = &mut state.delayed_death_loot
        {
            loot.items.push(item);
        }
        false
    }

    fn publish_delayed_death_loot(&self) {
        let Some(loot) = self
            .cold_lock()
            .and_then(|mut state| state.delayed_death_loot.take())
        else {
            return;
        };
        let world = self.entity.world.load_full();
        let position = self.entity.pos.load();
        if loot.experience > 0 {
            ExperienceOrbEntity::spawn(&world, position, loot.experience);
        }
        let drop_position = loot.position.unwrap_or(position);
        for item in loot.items {
            world.spawn_delayed_death_item(drop_position, item, loot.options);
        }
    }

    /// Marks the entity as dead exactly once and runs the server-side death
    /// flow: stop movement input, attribute the kill, drop loot, broadcast the
    /// `Death` (3) entity event, and hand out XP. Safe to call on every lethal
    /// damage event; only the first call has an effect.
    pub fn on_death(
        &self,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        self.on_death_with_sound(damage_type, source, cause, true);
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn on_death_with_sound(
        &self,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        play_death_sound: bool,
    ) {
        let world = self.entity.world.load();
        let Some(dyn_self) = world.get_entity_by_id(self.entity.entity_id) else {
            return;
        };
        if self
            .dead
            .compare_exchange(false, true, Relaxed, Relaxed)
            .is_ok()
        {
            let killer = cause.or(source);
            if let Some(mob) = dyn_self.get_mob() {
                if let Some(raider) = mob.as_raider() {
                    world
                        .raids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .on_raider_death(&world, raider, killer.and_then(EntityBase::get_player));
                }
                mob.on_die(killer);
            }
            self.movement_input.store(Vector3::default());
            self.jumping.store(false, Relaxed);

            // Like vanilla, stats go to the kill credit, loot and XP to the killing blow.
            let kill_credit = self.get_kill_credit();

            let detached_killer = killer.filter(|killer| {
                killer
                    .get_player()
                    .is_some_and(crate::entity::player::Player::is_connectionless_actor)
            });
            self.update_death_stats(
                &*dyn_self,
                detached_killer.or(kill_credit.as_deref()),
                damage_type,
                source,
            );

            if play_death_sound {
                if let Some((death, volume)) = self.entity.mob_sounds().and_then(|sounds| {
                    sounds
                        .death
                        .as_ref()
                        .map(|death| (death, sounds.voice_volume))
                }) {
                    death.play(
                        &self.entity,
                        dyn_self.sound_source(),
                        volume,
                        self.get_pitch(),
                    );
                } else {
                    self.make_voice_sound(&*dyn_self, self.death_sound(&*dyn_self));
                }
            }
            let perished = killer
                .and_then(EntityBase::get_mob)
                .is_none_or(|mob| mob.killed_entity(&*dyn_self));
            let emit_death_game_event = dyn_self
                .get_mob()
                .is_some_and(Mob::emits_entity_die_game_event);
            if emit_death_game_event {
                if perished {
                    self.entity.emit_own_game_event(
                        &*dyn_self,
                        pumpkin_data::game_event::GameEvent::EntityDie,
                    );
                }
            } else {
                world.send_entity_status(&self.entity, EntityStatus::Death, ActorEventID::Death);
            }
            let looting_level;
            let tool = if let Some(cause_ent) = cause {
                if let Some(player) = cause_ent
                    .cast_any()
                    .downcast_ref::<crate::entity::player::Player>()
                {
                    let hand_stack = player
                        .inventory()
                        .get_stack_in_hand(pumpkin_util::Hand::Right);
                    looting_level = hand_stack
                        .get_enchantment_level(&Enchantment::LOOTING)
                        .max(0) as u32;
                    (!hand_stack.is_empty()).then(|| hand_stack.clone())
                } else {
                    looting_level = 0;
                    None
                }
            } else {
                looting_level = 0;
                None
            };

            let is_raining = world.is_raining();
            let is_thundering = world.is_thundering();

            let has_player_kill = (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_PLAYER) != 0
                && self
                    .cold_lock()
                    .is_some_and(|cold| cold.last_hurt_by_player_memory_time > 0);

            let params = LootContextParameters {
                killed_by_player: Some(has_player_kill),
                world: Some(&world),
                this_entity: Some(dyn_self.as_ref()),
                killer_entity: killer,
                direct_killer_entity: source,
                position: Some(self.entity.pos.load()),
                world_time: world.level_info.load().day_time as u64,
                damage_type: Some(damage_type),
                tool,
                is_raining: Some(is_raining),
                is_thundering: Some(is_thundering),
                is_on_fire: Some(
                    self.entity
                        .fire_ticks
                        .load(std::sync::atomic::Ordering::Relaxed)
                        > 0,
                ),
                direct_attacker_weapon: source.and_then(|direct| {
                    direct
                        .get_living_entity()
                        .map(|living| living.held_item(direct))
                }),
                ..Default::default()
            };

            if perished && let Some(mob) = dyn_self.get_mob() {
                mob.pre_drop_death_loot();
            }

            let (mut delayed, immediate) = self.cold_lock().map_or((None, None), |mut state| {
                (
                    state.delayed_death_loot.take(),
                    state.immediate_death_drop_options.take(),
                )
            });
            let delay_experience = delayed
                .as_ref()
                .is_some_and(|loot| !loot.options.immediate_experience);
            let experience_override = delayed
                .as_ref()
                .and_then(|loot| loot.options.experience_override);
            let mut drop_stack = |stack| {
                if let Some(delayed) = &mut delayed {
                    delayed.items.push(stack);
                } else if let Some(options) = immediate {
                    world.drop_stack_with_options(&self.entity.block_pos.load(), stack, options);
                } else {
                    world.drop_stack(&self.entity.block_pos.load(), stack);
                }
            };

            let should_drop_loot = perished && dyn_self.should_drop_loot();
            if should_drop_loot {
                self.drop_loot(&*dyn_self, &params, &mut drop_stack);
                if (damage_type == DamageType::EXPLOSION
                    || damage_type == DamageType::PLAYER_EXPLOSION)
                    && let Some(creeper) = source.and_then(|direct| {
                        direct
                            .cast_any()
                            .downcast_ref::<crate::entity::mob::creeper::CreeperEntity>()
                    })
                {
                    creeper.drop_explosion_loot(dyn_self.as_ref(), &mut drop_stack);
                }
            }

            // Award experience
            let mut delayed_experience = 0;
            if perished
                && params.killed_by_player.unwrap_or(false)
                && world.level_info.load().game_rules.mob_drops
                && dyn_self.should_drop_experience()
            {
                let amount = experience_override
                    .map_or_else(|| dyn_self.get_experience_reward(killer), u32::from);
                if amount > 0 {
                    if delay_experience {
                        delayed_experience = amount;
                    } else {
                        ExperienceOrbEntity::spawn(&world, self.entity.pos.load(), amount);
                    }
                }
            }
            if !emit_death_game_event {
                self.entity.pose.store(EntityPose::Dying);
            }

            if should_drop_loot && self.entity.entity_type != &EntityType::PLAYER {
                self.drop_equipment(
                    cause.and_then(EntityBase::get_player).is_some(),
                    killer.is_some_and(|base| base.get_player().is_some()),
                    equipment_drop_actor_kind(
                        killer
                            .and_then(EntityBase::get_player)
                            .map(|player| player.client.as_ref()),
                    ),
                    looting_level,
                    crate::world::loot::looting_bonus(&params),
                    &mut drop_stack,
                );
            }
            if let Some(mut delayed) = delayed {
                delayed.experience = delayed_experience;
                self.cold_lock_or_init().delayed_death_loot = Some(delayed);
            }
            if perished && let Some(mob) = dyn_self.get_mob() {
                mob.drop_inventory();
            }

            if emit_death_game_event {
                world.send_entity_status(&self.entity, EntityStatus::Death, ActorEventID::Death);
                self.entity.pose.store(EntityPose::Dying);
            }

            // Broadcast death message if it's a player and the gamerule is enabled
            self.broadcast_death_message(&*dyn_self, damage_type, source, cause);

            // Trigger on_mob_death for active status effects
            let active_effects_vec: Vec<_> = {
                let effects = self
                    .active_effects
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                effects
                    .values()
                    .map(|e| (e.effect_type, e.amplifier))
                    .collect()
            };
            for (effect_type, amplifier) in active_effects_vec {
                if let Some(mob_effect) = crate::entity::effect::get_mob_effect(effect_type) {
                    mob_effect.on_mob_death(self, amplifier, &damage_type);
                }
            }

            // Vanilla keeps the effects until the removal, where split cubes copy them.
            if dyn_self
                .get_mob()
                .is_none_or(|mob| mob.as_cube_mob().is_none())
            {
                self.reset_effects_and_attributes();
            }
        }
    }

    pub(crate) fn trigger_on_death_mob_effects(&self, damage_type: DamageType) {
        let active_effects_vec: Vec<_> = {
            let effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            effects
                .values()
                .map(|e| (e.effect_type, e.amplifier))
                .collect()
        };
        for (effect_type, amplifier) in active_effects_vec {
            if let Some(mob_effect) = crate::entity::effect::get_mob_effect(effect_type) {
                mob_effect.on_mob_death(self, amplifier, &damage_type);
            }
        }
    }

    fn drop_equipment(
        &self,
        caused_by_player: bool,
        player_kill: bool,
        actor_kind: EquipmentDropActorKind,
        looting_level: u32,
        native_looting: u32,
        mut drop_stack: impl FnMut(ItemStack),
    ) {
        let total_looting = looting_level.saturating_add(native_looting);
        let drop_chances = self
            .equipment_drop_chances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let slots_to_drop: Vec<EquipmentSlot> = {
            let mut slots: Vec<_> = self.equipment_slots.values().cloned().collect();
            slots.extend([
                EquipmentSlot::MAIN_HAND,
                EquipmentSlot::BODY,
                EquipmentSlot::SADDLE,
            ]);
            slots
        };

        for slot in &slots_to_drop {
            let chance = drop_chances
                .get(slot)
                .copied()
                .unwrap_or(DEFAULT_EQUIPMENT_DROP_CHANCE);
            let mut equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(stack) = equipment
                .equipment
                .get(slot)
                .filter(|stack| !stack.is_empty())
            else {
                continue;
            };
            let decision = resolve_equipment_drop_decision(
                stack.item.id >= pumpkin_data::item::Item::VANILLA_COUNT,
                || {
                    EQUIPMENT_DROP_HOOK.get().and_then(|hook| {
                        hook(
                            stack,
                            slot,
                            caused_by_player,
                            looting_level,
                            &mut rand::random,
                        )
                    })
                },
                || EQUIPMENT_DROP_ACTOR_POLICY.get()?(stack, actor_kind, total_looting),
                || EQUIPMENT_DROP_POLICY.get()?(stack, player_kill, total_looting),
                rand::random::<f32>,
            );
            let preserved = if let Some(drop) = decision {
                if !drop {
                    continue;
                }
                true
            } else {
                if chance == 0.0 {
                    continue;
                }
                // A chance above 1.0 marks a guaranteed, undamaged drop.
                let preserved = chance > 1.0;
                // Vanilla approximation of EnchantmentHelper.processEquipmentDropChance.
                let chance = chance + total_looting as f32 * 0.01;
                if !preserved && rand::random::<f32>() >= chance.min(1.0) {
                    continue;
                }
                preserved
            };
            let Some(mut item) = equipment.equipment.remove(slot) else {
                continue;
            };
            drop(equipment);
            if item.is_empty() {
                continue;
            }
            if prevents_equipment_drop(&item) {
                continue;
            }
            // Vanilla approximation: Mob.dropCustomDeathLoot applies random
            // damage to dropped equipment using two chained random calls:
            // setDamageValue(maxDamage - random.nextInt(1 + random.nextInt(max(maxDamage - 3, 1))))
            if !preserved && let Some(max_damage) = item.get_max_damage() {
                let mut rng = rand::rng();
                let inner = rng.random_range(0..(max_damage - 3).max(1));
                let outer = rng.random_range(0..=inner);
                item.set_damage((max_damage - outer).max(0));
            }
            drop_stack(item);
        }
    }

    fn broadcast_death_message(
        &self,
        dyn_self: &dyn EntityBase,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        let world = self.entity.world.load();
        let show_death_messages = { world.level_info.load().game_rules.show_death_messages };
        if self.entity.entity_type == &EntityType::PLAYER {
            let position = self.entity.pos.load();
            let death_message = Self::get_death_message(dyn_self, damage_type, source, cause);
            let mut final_death_message = death_message;
            if let Some(player) = dyn_self.get_player() {
                if let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
                    && let Some(server) = world.server.upgrade()
                {
                    let mut event =
                        crate::plugin::api::events::entity::entity_death::PlayerDeathEvent::new(
                            player_arc,
                            final_death_message.clone(),
                            0,
                        );
                    event = server.plugin_manager.fire_blocking(&server, event);
                    if event.cancelled {
                        return;
                    }
                    final_death_message = event.death_message;
                }

                player.handle_killed(
                    &final_death_message,
                    &world,
                    position,
                    super::player::PlayerDeathCause {
                        damage_type,
                        causing_player: cause
                            .and_then(EntityBase::get_player)
                            .map(|player| player.gameprofile.id),
                    },
                );
            }

            if show_death_messages && let Some(server) = world.server.upgrade() {
                for player in server.get_all_players() {
                    player.send_system_message(&final_death_message);
                }
            }
            return;
        }

        if show_death_messages
            && let Some(owner) = dyn_self
                .get_mob()
                .and_then(|mob| mob.as_tamable())
                .and_then(super::passive::tamable::TamableAnimal::get_owner)
            && let Some(server) = world.server.upgrade()
            && let Some(player) = server.get_player_by_uuid(owner)
        {
            player.send_system_message(&Self::get_death_message(
                dyn_self,
                damage_type,
                source,
                cause,
            ));
        }
        if self.entity.custom_name.load().is_some() {
            let death_message = Self::get_death_message(dyn_self, damage_type, source, cause);
            tracing::info!(
                "Named entity {} died: {}",
                dyn_self.get_display_name().to_pretty_console(),
                death_message.to_pretty_console()
            );
        }
    }

    fn update_death_stats(
        &self,
        dyn_self: &dyn EntityBase,
        cause: Option<&dyn EntityBase>,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
    ) {
        if let Some(victim_player) = dyn_self.get_player() {
            victim_player.increment_custom_stat(CustomStatistic::Deaths, 1);
            victim_player.set_stat(
                StatisticCategory::Custom,
                CustomStatistic::TimeSinceDeath as i32,
                0,
            );
            victim_player.set_stat(
                StatisticCategory::Custom,
                CustomStatistic::TimeSinceRest as i32,
                0,
            );
            if let Some(killer_entity) = cause.map(EntityBase::get_entity) {
                victim_player.increment_stat(
                    StatisticCategory::KilledBy,
                    killer_entity.entity_type.id as i32,
                    1,
                );
            }
        }

        if let Some(killer_player) = cause.and_then(|c| c.get_player()) {
            killer_player.increment_stat(
                StatisticCategory::Killed,
                self.entity.entity_type.id as i32,
                1,
            );
            if dyn_self.get_player().is_some() {
                killer_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::PlayerKills as i32,
                    1,
                );
            } else {
                killer_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::MobKills as i32,
                    1,
                );

                // Player kill predicates distinguish horizontal range (Sniper Duel) from
                // absolute distance. Piercing kills are accumulated by the arrow itself.
                let criterion_key =
                    crate::entity::player::advancement::trigger::criterion_entity_type(dyn_self);
                let distance = killer_player.position() - self.entity.pos.load();
                killer_player.trigger_advancement(
                    crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerKilledEntity {
                        entity_type_resource: criterion_key,
                        horizontal_distance: distance.horizontal_length(),
                        absolute_distance: distance.length(),
                        damage_type,
                        direct_entity_type: source
                            .map(|entity| entity.get_entity().entity_type.resource_name),
                    },
                );

                killer_player.trigger_advancement(
                    crate::entity::player::advancement::trigger::AdvancementTrigger::KillMobNearSculkCatalyst,
                );
            }
        }
    }

    fn drop_loot(
        &self,
        dyn_self: &dyn EntityBase,
        params: &LootContextParameters,
        mut drop_stack: impl FnMut(ItemStack),
    ) {
        let mob = dyn_self
            .get_mob()
            .map(crate::entity::mob::Mob::get_mob_entity);
        let key = mob
            .and_then(|mob| {
                mob.death_loot_table
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            })
            .unwrap_or_else(|| {
                format!(
                    "minecraft:entities/{}",
                    self.get_entity().entity_type.resource_name
                )
            });
        let world = self.entity.world.load();
        let extra = mob.map_or_else(Vec::new, |mob| {
            std::mem::take(
                &mut *mob
                    .extra_death_loot_tables
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        });
        for key in std::iter::once(key).chain(extra) {
            let Some(loot_table) = world.get_loot_table(&key) else {
                continue;
            };
            let seed = mob
                .map(|mob| mob.death_loot_table_seed.load(Relaxed))
                .filter(|seed| *seed != 0)
                .unwrap_or_else(rand::random);
            for stack in crate::world::loot::generate_loot_from_handle(&loot_table, seed, params) {
                drop_stack(stack);
            }
        }
    }

    fn tick_hidden_effect(
        &self,
        effect_type: &'static StatusEffect,
        effect: &mut Effect,
    ) -> Option<Effect> {
        let mut cold = self.cold_lock()?;
        let hidden = cold.hidden_effects.get_mut(&effect_type)?;
        hidden.iter_mut().for_each(tick_down_duration);
        let downgraded = (effect.duration == 0 && !hidden.is_empty()).then(|| {
            *effect = hidden.remove(0);
            effect.clone()
        });
        if hidden.is_empty() {
            cold.hidden_effects.remove(&effect_type);
        }
        downgraded
    }

    fn tick_effects(&self, caller: Option<&dyn EntityBase>) {
        if !self.has_active_effects() {
            return;
        }
        let effect_types: Vec<&'static StatusEffect> = {
            let Ok(effects) = self.active_effects.try_lock() else {
                return;
            };
            if effects.is_empty() {
                return;
            }
            effects.keys().copied().collect()
        };

        let entity_age = self.entity.tick_count.load(Relaxed);
        let mut effects_changed = false;

        for effect_type in effect_types {
            let (mob_effect, amplifier, expired_before_tick, custom) = {
                let effects = self
                    .active_effects
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(effect) = effects.get(&effect_type) else {
                    continue;
                };
                if has_remaining_duration(effect) {
                    let tick_duration = if effect.duration == INFINITE_DURATION {
                        entity_age
                    } else {
                        effect.duration
                    };
                    let mob_effect = crate::entity::effect::get_mob_effect(effect_type)
                        .filter(|me| me.should_apply_effect_tick(tick_duration, effect.amplifier));
                    let custom = crate::entity::effect::is_custom_effect(effect_type)
                        .then(|| effect.clone());
                    (mob_effect, effect.amplifier, false, custom)
                } else {
                    (None, 0, true, None)
                }
            };

            if expired_before_tick {
                self.remove_effect(effect_type);
                continue;
            }

            // Call outside both effect locks: callbacks may inspect or apply effects.
            if let (Some(caller), Some(custom)) = (caller, custom)
                && !crate::entity::effect::tick_custom_effect(caller, &custom)
            {
                self.remove_effect(effect_type);
                continue;
            }

            if let Some(mob_effect) = mob_effect
                && !mob_effect.apply_effect_tick(self, amplifier)
            {
                self.remove_effect(effect_type);
                continue;
            }

            let downgraded;
            let mut resent = None;
            let mut expired = false;
            {
                let mut effects = self
                    .active_effects
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(effect) = effects.get_mut(&effect_type) else {
                    continue;
                };
                tick_down_duration(effect);
                downgraded = self.tick_hidden_effect(effect_type, effect);
                if !has_remaining_duration(effect) {
                    expired = true;
                } else if effect.duration % EFFECT_RESEND_INTERVAL == 0 {
                    resent = Some(effect.clone());
                }
            }

            if let Some(effect) = &downgraded {
                self.refresh_effect(effect, false);
                self.sync_effect_particles();
                effects_changed = true;
            }
            if let Some(effect) = &resent {
                self.send_effect_to_self_and_passengers(effect);
                effects_changed = true;
            }
            if expired {
                self.remove_effect(effect_type);
            }
        }

        if effects_changed {
            self.trigger_effects_changed(None);
        }
    }

    /// Vanilla `LivingEntity.checkTotemDeathProtection`: checks both hands in `MAIN_HAND`,
    /// `OFF_HAND` order for `minecraft:death_protection`, consumes 1 item, sets health to `1.0`,
    /// executes `DeathProtection.death_effects`, and broadcasts entity status `35`.
    fn check_totem_death_protection(
        &self,
        caller: &dyn EntityBase,
        damage_type: &DamageType,
    ) -> bool {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY) {
            return false;
        }

        for hand in Hand::all() {
            let stack = self.get_stack_in_hand(caller, hand);
            let Some(death_protection) = stack.get_data_component::<DeathProtectionImpl>().cloned()
            else {
                continue;
            };

            let mut resurrect_event =
                crate::plugin::api::events::entity::entity_resurrect::EntityResurrectEvent::new(
                    self.entity.entity_id,
                );
            if let Some(server) = self.entity.world.load().server.upgrade() {
                resurrect_event = server
                    .plugin_manager
                    .fire_blocking(&server, resurrect_event);
            }
            if resurrect_event.cancelled {
                return false;
            }

            let protection_item = stack.clone();
            let mut updated_stack = stack;
            updated_stack.decrement(1);

            if let Some(player) = caller.get_player() {
                player
                    .inventory
                    .set_stack_in_hand(hand, updated_stack.clone());
                let slot_index = match hand {
                    Hand::Right => player.inventory.get_selected_slot() as usize,
                    Hand::Left => PlayerInventory::OFF_HAND_SLOT,
                };
                player.sync_hand_slot(slot_index, updated_stack);
                player.increment_stat(
                    StatisticCategory::Used,
                    i32::from(protection_item.item.id),
                    1,
                );
                player.trigger_advancement(
                    crate::entity::player::advancement::trigger::AdvancementTrigger::UsedTotem {
                        item_id: protection_item.item.registry_key.to_string(),
                    },
                );
                self.cause_use_vibration(
                    &protection_item,
                    pumpkin_data::game_event::GameEvent::ItemInteractFinish,
                );
                player.set_health(1.0);
            } else {
                let slot = match hand {
                    Hand::Right => EquipmentSlot::MAIN_HAND,
                    Hand::Left => EquipmentSlot::OFF_HAND,
                };
                self.entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .equipment
                    .insert(slot.clone(), updated_stack.clone());
                self.send_equipment_changes(&[(slot, updated_stack)]);
                self.set_health(1.0);
            }

            self.apply_consume_effects_slice(caller, &death_protection.death_effects, false);
            self.entity.world.load().send_entity_status(
                &self.entity,
                EntityStatus::ProtectedFromDeath,
                ActorEventID::InstantDeath,
            );
            return true;
        }

        false
    }

    /// Test the same active item and source that native incoming damage would use.
    ///
    /// This has no wear, statistics, sound, cooldown or blocking-hook side effects.
    pub fn would_block_damage(
        &self,
        caller: &dyn EntityBase,
        damage_type: &DamageType,
        amount: f32,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
    ) -> bool {
        self.resolve_blocking_item(caller, damage_type, amount, position, source)
            .is_some()
    }

    fn resolve_blocking_item(
        &self,
        caller: &dyn EntityBase,
        damage_type: &DamageType,
        amount: f32,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
    ) -> Option<(Hand, ItemStack, f32, Vector3<f64>)> {
        if !self.is_blocking() {
            return None;
        }
        if source.is_some_and(|src| {
            src.cast_any()
                .downcast_ref::<crate::entity::projectile::arrow::ArrowEntity>()
                .is_some_and(|arrow| arrow.pierce_level.load(Ordering::Relaxed) > 0)
        }) {
            return None;
        }

        let active_hand = *self
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hand = active_hand?;
        let held = self.get_stack_in_hand(caller, hand);
        if held.is_empty()
            || !self
                .item_in_use
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|active| held.are_items_and_components_equal(active))
        {
            return None;
        }
        let blocks_attacks = held.get_data_component::<BlocksAttacksImpl>()?;

        if blocks_attacks
            .bypassed_by
            .as_ref()
            .is_some_and(|bypassed| bypassed.contains(damage_type))
        {
            return None;
        }

        let player_pos = self.entity.pos.load();
        let source_position = position.or_else(|| source.map(|src| src.get_entity().pos.load()));
        let angle_rad = source_position.map_or(std::f64::consts::PI, |pos| {
            let look_vec = Vector3::rotation_vector(0.0, f64::from(self.entity.head_yaw.load()));
            let mut to_source = pos - player_pos;
            to_source.y = 0.0;
            let len_sq = to_source.length_squared();
            if len_sq > 1.0e-12 {
                let dir = to_source * (1.0 / len_sq.sqrt());
                dir.dot(&look_vec).clamp(-1.0, 1.0).acos()
            } else {
                0.0
            }
        });

        // A hit without damage only counts when its weapon would still knock back.
        if amount <= 0.0 {
            let knocks_back = source_weapon_item(source).is_some_and(|weapon| {
                weapon
                    .get_item()
                    .has_tag(&tag::Item::MINECRAFT_KNOCKS_BACK_PLAYERS_EVEN_WITH_ZERO_DAMAGE)
            });
            if !knocks_back
                || blocks_attacks.resolve_blocked_damage(damage_type, 1.0, angle_rad) <= 0.0
            {
                return None;
            }
            return Some((hand, held, 0.0, player_pos));
        }

        let damage_blocked = blocks_attacks.resolve_blocked_damage(damage_type, amount, angle_rad);
        if damage_blocked <= 0.0 {
            return None;
        }
        Some((hand, held, damage_blocked, player_pos))
    }

    /// Vanilla `LivingEntity.applyItemBlocking`: resolves data-driven `minecraft:blocks_attacks`
    /// damage reduction, item durability loss, and attacker weapon disable cooldown.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn apply_item_blocking(
        &self,
        caller: &dyn EntityBase,
        world: &crate::world::World,
        damage_type: &DamageType,
        amount: f32,
        position: Option<Vector3<f64>>,
        (source, cause): (Option<&dyn EntityBase>, Option<&dyn EntityBase>),
    ) -> Option<f32> {
        let has_source_position = position.is_some() || source.is_some();
        let (hand, held, damage_blocked, player_pos) =
            self.resolve_blocking_item(caller, damage_type, amount, position, source)?;
        let blocks_attacks = held.get_data_component::<BlocksAttacksImpl>()?;
        let play_block_sound = || {
            if let Some(ref block_sound) = blocks_attacks.block_sound {
                world.play_sound_event(block_sound, SoundCategory::Players, &player_pos);
            }
            world.play_bedrock_level_sound("item.shield.block", &player_pos, 0);
        };
        if amount <= 0.0 {
            play_block_sound();
            return Some(0.0);
        }

        let wear = blocks_attacks.item_damage.apply(damage_blocked);
        let disable_ticks = blocks_attacks
            .disable_blocking_for_ticks(Self::attacker_shield_disable_seconds(damage_type, source));
        let mut resolution = ItemBlockingResult {
            blocked: damage_blocked,
            wear,
            secondary: None,
        };
        if let Some(hook) = ITEM_BLOCKING_HOOK.get() {
            let candidate = hook(&ItemBlockingHit {
                defender: caller,
                attacker: cause.or(source),
                direct: source,
                item: held.item,
                hand,
                damage_type,
                incoming: amount,
                blocked: damage_blocked,
                wear,
                disable_ticks,
            });
            if (0.0..=damage_blocked).contains(&candidate.blocked) && candidate.wear >= 0 {
                resolution = candidate;
            }
        }
        let ItemBlockingResult {
            blocked: damage_blocked,
            wear: durability_damage,
            secondary,
        } = resolution;
        // LivingEntity.hurtServer applies wear before the cooldown check, but
        // only calls BlocksAttacks.onBlocked for a full hit.
        if !self.damage_cooldown_applies(damage_type) {
            play_block_sound();
        }

        if let Some(player) = caller.get_player()
            && damage_blocked < f32::MAX
        {
            player.increment_stat(
                StatisticCategory::Custom,
                CustomStatistic::DamageBlockedByShield as i32,
                (damage_blocked * 10.0).round() as i32,
            );
        }

        if durability_damage > 0 {
            let slot = super::hand_equipment_slot(hand);
            if let Some(player) = caller.get_player() {
                let stack_before = player.inventory.get_stack_in_hand(hand);
                if !stack_before.is_empty() {
                    player.increment_stat(
                        StatisticCategory::Used,
                        i32::from(stack_before.item.id),
                        1,
                    );
                }
                player.damage_item_in_slot(&slot, durability_damage);
            } else {
                let mut equipment_guard = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(stack) = equipment_guard.equipment.get_mut(&slot) {
                    let break_sound = stack
                        .get_data_component::<pumpkin_data::data_component_impl::BreakSoundImpl>()
                        .map(|bs| bs.sound.clone());
                    if stack.damage_item(durability_damage) == DamageResult::Broken {
                        if let Some(ref sound) = break_sound {
                            world.play_sound_event(sound, SoundCategory::Neutral, &player_pos);
                        }
                        world.send_entity_status(
                            &self.entity,
                            crate::entity::equipment_break_status(&slot),
                            ActorEventID::None,
                        );
                        *stack = ItemStack::EMPTY.clone();
                    }
                    let updated = stack.clone();
                    drop(equipment_guard);
                    self.send_equipment_changes(&[(slot, updated)]);
                }
            }
            let updated = self.get_stack_in_hand(caller, hand);
            if updated.is_empty() || updated.item.id != held.item.id {
                self.clear_active_hand();
            } else {
                *self
                    .item_in_use
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(updated);
            }
        }

        if disable_ticks > 0 {
            if let Some(player) = caller.get_player() {
                let key = held
                    .get_use_cooldown()
                    .and_then(|cooldown| cooldown.cooldown_group.clone())
                    .unwrap_or_else(|| held.item.registry_key.to_string());
                player.start_cooldown(key, disable_ticks);
            }
            if self.item_use_time.load(Ordering::Relaxed) > 0 {
                self.clear_active_hand();
            }
            if let Some(ref disabled_sound) = blocks_attacks.disabled_sound {
                world.play_sound_event(disabled_sound, SoundCategory::Players, &player_pos);
            }
            world.play_bedrock_level_sound("item.shield.break", &player_pos, 0);
        }
        if damage_blocked > 0.0
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE)
            && let Some(attacker) = source.and_then(EntityBase::get_mob)
        {
            attacker.blocked_by_item(caller);
        }

        // Only a hit with a source position can start a follow-up. The follow-up
        // itself has no position or entities, so it cannot start another chain.
        if has_source_position
            && let Some((damage_type, extra)) = secondary
            && extra > 0.0
            && extra.is_finite()
            && extra <= amount
        {
            caller.damage_with_context(caller, extra, damage_type, None, None, None);
        }

        Some(damage_blocked)
    }

    fn attacker_shield_disable_seconds(
        damage_type: &DamageType,
        source: Option<&dyn EntityBase>,
    ) -> f32 {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE) {
            return 0.0;
        }
        let Some((attacker, living)) =
            source.and_then(|base| base.get_living_entity().map(|living| (base, living)))
        else {
            return 0.0;
        };
        if attacker.get_entity().entity_type == &EntityType::WARDEN {
            return 5.0;
        }
        living
            .held_item(attacker)
            .get_data_component::<pumpkin_data::data_component_impl::WeaponImpl>()
            .map_or(0.0, |weapon| weapon.disable_blocking_for_seconds)
    }

    pub fn do_hurt_equipment(&self, damage_type: DamageType, damage: f32, slots: &[EquipmentSlot]) {
        if damage <= 0.0 {
            return;
        }
        let durability_damage = (damage / 4.0).max(1.0) as i32;
        let world = self.entity.world.load();
        for slot in slots {
            let stack = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(slot);
            let damage_on_hurt = stack
                .get_data_component::<EquippableImpl>()
                .is_some_and(|equippable| equippable.damage_on_hurt);
            if !damage_on_hurt || !stack.is_damageable() || !stack.can_be_hurt_by(damage_type) {
                continue;
            }
            self.damage_equipped_item(&world, slot, durability_damage);
        }
    }

    /// Damages the item currently equipped in `slot`, or returns false when nothing changed.
    pub fn damage_equipped_item(
        &self,
        world: &crate::world::World,
        slot: &EquipmentSlot,
        amount: i32,
    ) -> bool {
        if amount <= 0 {
            return false;
        }
        if let Some(player) = world.get_player_by_id(self.entity.entity_id) {
            return player.damage_item_in_slot(slot, amount);
        }
        self.damage_mob_equipment(world, slot, amount, None)
    }

    pub(crate) fn is_invulnerable_to_with_armor(
        &self,
        damage_type: &DamageType,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.entity.is_invulnerable_to(damage_type, cause)
            || (damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE)
                && armor_set_grants_fire_immunity(self))
    }

    fn damage_mob_equipment(
        &self,
        world: &crate::world::World,
        slot: &EquipmentSlot,
        amount: i32,
        expected: Option<&[u8]>,
    ) -> bool {
        // For mobs the native wear roll is pure item logic. Keep it and the slot
        // comparison in one short equipment lock, then release it before notifying.
        let updated = wear_current_mob_slot(
            &mut self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            slot,
            amount,
            expected,
        );
        let Some((stack, result)) = updated else {
            return false;
        };
        self.send_equipment_changes(&[(slot.clone(), stack)]);
        if result == DamageResult::Broken {
            world.send_entity_status(
                &self.entity,
                super::equipment_break_status(slot),
                ActorEventID::None,
            );
        }
        true
    }

    /// Checks that `slot` still holds `expected` and damages it when `amount > 0`.
    /// Updates `expected` to the resulting stack and returns `false` if the slot no longer
    /// matches `expected`, broke, or is now empty.
    pub fn damage_equipped_item_matching(
        &self,
        world: &crate::world::World,
        slot: &EquipmentSlot,
        expected: &mut ItemStack,
        amount: i32,
    ) -> bool {
        let (matched, result, updated) = {
            let mut equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stack = equipment.get(slot);
            if stack.is_empty() || !stack.are_items_and_components_equal(expected) {
                (false, DamageResult::Untouched, stack)
            } else if amount <= 0 {
                (true, DamageResult::Untouched, stack)
            } else {
                let result = stack.damage_item(amount);
                if result != DamageResult::Untouched {
                    equipment.put(slot, stack.clone());
                }
                (true, result, stack)
            }
        };
        if !matched {
            return false;
        }
        if result != DamageResult::Untouched {
            if result == DamageResult::Broken {
                world.send_entity_status(
                    &self.entity,
                    super::equipment_break_status(slot),
                    ActorEventID::None,
                );
            }
            // The client looks up the old stack when handling the break event.
            self.send_equipment_changes(&[(slot.clone(), updated.clone())]);
        }
        *expected = updated;
        result != DamageResult::Broken && !expected.is_empty()
    }

    pub fn held_item(&self, caller: &dyn EntityBase) -> ItemStack {
        if let Some(player) = caller.get_player() {
            return player.inventory.held_item();
        }
        self.held_item_from_equipment()
    }

    pub fn weapon_item(&self, caller: &dyn EntityBase) -> ItemStack {
        if caller.get_player().is_some()
            && self.is_auto_spin_attack()
            && let Some((stack, _)) = self.auto_spin_attack_item_stack()
        {
            return stack;
        }
        self.held_item(caller)
    }

    pub fn held_item_from_equipment(&self) -> ItemStack {
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment
            .equipment
            .get(&EquipmentSlot::MAIN_HAND)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    pub fn get_stack_in_hand(&self, caller: &dyn EntityBase, hand: Hand) -> ItemStack {
        match hand {
            Hand::Left => self.off_hand_item(caller),
            Hand::Right => self.held_item(caller),
        }
    }

    /// getOffHandStack in source
    pub fn off_hand_item(&self, caller: &dyn EntityBase) -> ItemStack {
        if let Some(player) = caller.get_player() {
            return player.inventory.off_hand_item();
        }
        let Some(slot) = self.equipment_slots.get(&PlayerInventory::OFF_HAND_SLOT) else {
            return ItemStack::EMPTY.clone();
        };
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment
            .equipment
            .get(slot)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    /// Forgotten after 40 ticks.
    pub fn get_last_damage_type(&self) -> Option<DamageType> {
        self.get_last_damage_source()
            .map(|(damage_type, _)| damage_type)
    }

    /// Vanilla `getLastDamageSource`: the last damage type and the entity id of its causing
    /// entity (0 when none), forgotten after 40 ticks.
    pub fn get_last_damage_source(&self) -> Option<(DamageType, i32)> {
        let stamp = self.last_damage_stamp.load(Ordering::Relaxed);
        let mut state = self.cold_lock()?;
        if self.entity.world.load().get_world_age() - stamp > 40 {
            state.last_damage_type = None;
        }
        state
            .last_damage_type
            .map(|damage_type| (damage_type, self.last_damage_attacker.load(Relaxed)))
    }

    #[must_use]
    pub fn should_take_drowning_damage(&self) -> bool {
        self.entity.air_supply.load(Relaxed) <= -DROWNING_INTERVAL
    }

    pub(crate) fn tick_air_supply(&self, caller: &dyn crate::entity::mob::Mob) {
        if !self.is_alive() {
            return;
        }
        let entity = &self.entity;
        let current = entity.air_supply.load(Relaxed);
        let max_air = caller.get_max_air_supply();
        if caller.can_breathe_underwater() && current >= max_air {
            return;
        }
        if !entity.touching_water.load(Relaxed) && !entity.touching_native_fluid.load(Relaxed) {
            if current < max_air {
                entity.set_air_supply(caller.increase_air_supply(current));
            }
            return;
        }
        let pos = entity.pos.load();
        let eye_y = pos.y + entity.get_eye_height();
        let eye_pos = BlockPos::floored(pos.x, eye_y, pos.z);
        let world = entity.world.load();
        let state_id = world.get_block_state_id(&eye_pos);
        let (fluid, fluid_state) = pumpkin_data::fluid::Fluid::fluid_state_of(state_id);
        let is_water = fluid.matches_type(&pumpkin_data::fluid::Fluid::WATER);
        let can_drown = is_water
            || (fluid.id >= pumpkin_data::fluid::Fluid::VANILLA_COUNT
                && pumpkin_data::content::fluid_family(fluid.id)
                    .is_some_and(|family| family.physics.can_drown));
        let submerged_in_drowning_fluid = can_drown
            && eye_y
                <= f64::from(eye_pos.0.y)
                    + f64::from(world.get_fluid_height(&eye_pos, fluid, &fluid_state));
        let in_water_bubble_column = is_water
            && submerged_in_drowning_fluid
            && Block::from_state_id(state_id) == &Block::BUBBLE_COLUMN;
        if submerged_in_drowning_fluid && !in_water_bubble_column {
            let water_breathing = self.has_effect(&StatusEffect::WATER_BREATHING)
                || self.has_effect(&StatusEffect::CONDUIT_POWER);
            let nautilus_breathing = self.has_effect(&StatusEffect::BREATH_OF_THE_NAUTILUS);
            if !caller.can_breathe_underwater() && !water_breathing && !nautilus_breathing {
                entity.set_air_supply(caller.mob_decrease_air_supply(current));
                if self.should_take_drowning_damage() {
                    entity.set_air_supply(0);
                    world.send_entity_status(
                        entity,
                        EntityStatus::DrownParticles,
                        ActorEventID::None,
                    );
                    caller.damage(
                        caller,
                        crate::entity::breath::DROWNING_DAMAGE,
                        DamageType::DROWN,
                    );
                }
            } else if current < max_air && (!nautilus_breathing || water_breathing) {
                entity.set_air_supply(caller.increase_air_supply(current));
            }
        } else if current < max_air {
            entity.set_air_supply(caller.increase_air_supply(current));
        }
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.entity.is_alive() && self.health.load() > 0.0
    }

    pub fn can_attack(&self, target: &dyn EntityBase) -> bool {
        if target.get_player().is_some()
            && self.entity.world.load().level_info.load().difficulty == Difficulty::Peaceful
        {
            return false;
        }
        target.can_be_seen_as_enemy()
    }

    pub fn reset_state(&self) {
        self.entity.reset_state();

        // Restore to maximum health for this entity type
        let max_health = self.get_max_health();
        self.set_health(max_health);
        // Clear any absorption
        self.absorption.store(0.0);
        // Send health metadata
        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_HEALTH_ID, max_health);

        self.reset_effects_and_attributes();
        crate::enchantment::EnchantmentHelper::stop_location_based_effects(self);
        self.last_block_pos.store(None);

        // Fresh damage cooldown, as on a new vanilla player
        self.hurt_cooldown.store(0, Relaxed);
        self.last_damage_taken.store(0f32);

        self.entity.portal_cooldown.store(0, Relaxed);
        self.entity.clear_portal_manager();

        // Clear fall/fire state
        self.entity.fall_distance.store(0.0);
        self.reset_current_impulse_context();
        self.death_time.store(0, Relaxed);
        self.death_animation_ticks.store(20, Relaxed);
        if let Some(mut state) = self.cold_lock() {
            state.delayed_death_loot = None;
            state.immediate_death_drop_options = None;
        }
        self.entity.extinguish();
        self.entity.fire_ticks.store(0, Relaxed);

        // Clear velocity and movement input to remove persisted momentum
        self.entity.velocity.store(Vector3::default());
        self.entity.velocity_dirty.store(true, SeqCst);
        self.movement_input.store(Vector3::default());
        self.jumping.store(false, Relaxed);

        // If this LivingEntity corresponds to a Player, reset their hunger manager
        let world = self.entity.world.load();
        if let Some(player) = world.get_player_by_id(self.entity.entity_id) {
            player.hunger_manager.restart();
            player
                .spawn_extra_particles_on_fall
                .store(false, Ordering::Relaxed);
        }

        self.dead.store(false, Relaxed);
    }

    pub fn is_player(&self) -> bool {
        let world = self.entity.world.load();
        world.get_player_by_id(self.entity.entity_id).is_some()
    }

    pub fn get_movement(&self) -> Vector3<f64> {
        self.entity.movement.load()
    }

    fn death_sound(&self, entity: &dyn EntityBase) -> Sound {
        if let Some(sound_source) = entity.get_mob().and_then(|x| x.as_custom_sound())
            && let Some(audio) = sound_source.death_sound()
        {
            return audio;
        }

        Self::death_sound_for_entity(self.entity.entity_type)
    }

    fn hurt_sound(&self, entity: &dyn EntityBase, damage_type: DamageType) -> Sound {
        if let Some(sound_source) = entity.get_mob().and_then(|x| x.as_custom_sound())
            && let Some(audio) = sound_source.hurt_sound_for_damage(damage_type)
        {
            return audio;
        }

        Self::hurt_sound_for_entity(self.entity.entity_type)
    }
}

impl LivingEntity {
    pub fn write_living_nbt(&self, nbt: &mut NbtCompound) {
        // Avoid persisting a lethal fall distance when the entity is dead to prevent death loops
        if self.dead.load(Relaxed) {
            nbt.put_double("fall_distance", 0.0);
        }
        let invulnerable_time = self.hurt_cooldown.load(Relaxed);
        if invulnerable_time > 0 {
            nbt.put_int("invulnerable_time", invulnerable_time);
        }
        nbt.put("Health", NbtTag::Float(self.health.load()));
        nbt.put_short("DeathTime", i16::from(self.death_time.load(Relaxed)));
        if self.health.load() <= 0.0
            && let Some(state) = self.cold_lock()
            && let Some(loot) = state.delayed_death_loot.as_ref()
        {
            nbt.put_compound(
                "moddedmc:delayed_death_loot",
                loot.write(self.death_animation_ticks.load(Relaxed)),
            );
        }
        nbt.put("AbsorptionAmount", NbtTag::Float(self.absorption.load()));
        nbt.put_list("attributes", pack_attributes(self));
        self.write_effects_nbt(nbt);
        nbt.put_bool("FallFlying", self.entity.is_fall_flying());
        let cold_mask = self.cold_active.load(Relaxed);
        if (cold_mask & (Self::COLD_IMPULSE | Self::COLD_HURT_BY_PLAYER | Self::COLD_HURT_BY_MOB))
            == 0
        {
            nbt.put_int("current_impulse_context_reset_grace_time", 0);
        } else if let Some(cold) = self.cold_lock() {
            nbt.put_int(
                "current_impulse_context_reset_grace_time",
                cold.current_impulse_context_reset_grace_time,
            );
            if let Some(impact_pos) = cold.current_impulse_impact_pos {
                nbt.put(
                    "current_explosion_impact_pos",
                    NbtTag::List(vec![
                        impact_pos.x.into(),
                        impact_pos.y.into(),
                        impact_pos.z.into(),
                    ]),
                );
            }
            if let Some(player) = cold.last_hurt_by_player {
                nbt.put_uuid("last_hurt_by_player", player);
                nbt.put_int(
                    "last_hurt_by_player_memory_time",
                    cold.last_hurt_by_player_memory_time,
                );
            }
            if let Some(reference) = cold.last_hurt_by_mob {
                nbt.put_uuid("last_hurt_by_mob", reference.uuid);
                nbt.put_long("last_hurt_by_mob_game_time", reference.game_time);
                nbt.put_int(
                    "ticks_since_last_hurt_by_mob",
                    self.entity.tick_count.load(Relaxed) - cold.last_hurt_by_mob_timestamp,
                );
            }
        } else {
            nbt.put_int("current_impulse_context_reset_grace_time", 0);
        }
        let equipment = {
            let guard = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut compound = NbtCompound::new();
            for (slot, stack) in &guard.equipment {
                if let Some(item_nbt) = stack.to_nbt() {
                    compound.put(slot.to_name(), NbtTag::Compound(item_nbt));
                }
            }
            compound
        };
        if !equipment.child_tags.is_empty() {
            nbt.put("equipment", NbtTag::Compound(equipment));
        }
    }

    fn write_effects_nbt(&self, nbt: &mut NbtCompound) {
        if !self.has_active_effects() {
            return;
        }
        let effects_vec: Vec<(Effect, Vec<Effect>)> = {
            let effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cold_guard = self.cold_lock();
            effects
                .values()
                .map(|effect| {
                    let hidden = cold_guard
                        .as_deref()
                        .and_then(|cold| cold.hidden_effects.get(&effect.effect_type))
                        .cloned()
                        .unwrap_or_default();
                    (effect.clone(), hidden)
                })
                .collect()
        };
        if !effects_vec.is_empty() {
            let mut effects_list = Vec::with_capacity(effects_vec.len());
            for (effect, hidden) in effects_vec {
                let mut effect_nbt = pumpkin_nbt::compound::NbtCompound::new();
                effect.write_nbt(&mut effect_nbt);
                crate::entity::effect::write_hidden_effects(&mut effect_nbt, &hidden);
                effects_list.push(NbtTag::Compound(effect_nbt));
            }
            nbt.put("active_effects", NbtTag::List(effects_list));
        }
    }

    fn read_effects_nbt(&self, nbt: &NbtCompound) {
        let mut read_effects = Vec::new();
        for effect in nbt.get_list("active_effects").unwrap_or_default() {
            if let NbtTag::Compound(effect_nbt) = effect {
                if let Some(effect) = Effect::create_from_nbt(&mut effect_nbt.clone()) {
                    let hidden =
                        crate::entity::effect::read_hidden_effects(effect.effect_type, effect_nbt);
                    read_effects.push((effect, hidden));
                } else {
                    warn!("Unable to read effect from nbt");
                }
            }
        }
        let mut active_effects = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old_custom: Vec<_> = active_effects
            .keys()
            .copied()
            .filter(|effect| crate::entity::effect::is_custom_effect(effect))
            .collect();
        active_effects.clear();
        if let Some(mut cold) = self.cold_lock() {
            cold.hidden_effects.clear();
        }
        for (effect, hidden) in read_effects {
            if !hidden.is_empty() {
                self.cold_lock_or_init()
                    .hidden_effects
                    .insert(effect.effect_type, hidden);
            }
            active_effects.insert(effect.effect_type, effect);
        }
        self.set_has_active_effects(!active_effects.is_empty());
        self.entity
            .set_glowing_from_effect(active_effects.contains_key(&StatusEffect::GLOWING));
        self.entity
            .set_invisible(active_effects.contains_key(&StatusEffect::INVISIBILITY));
        let restored_custom: Vec<_> = active_effects
            .values()
            .filter(|effect| crate::entity::effect::is_custom_effect(effect.effect_type))
            .cloned()
            .collect();
        drop(active_effects);
        for effect in old_custom {
            for modifier in effect.attribute_modifiers {
                self.update_attribute(modifier.attribute, |inst| inst.remove_modifier(modifier.id));
            }
        }
        for effect in restored_custom {
            self.apply_effect_modifiers(&effect);
        }
    }

    // Restore related fields in their existing load order.
    #[allow(clippy::too_many_lines)]
    pub fn read_living_nbt_non_mut(&self, nbt: &NbtCompound) {
        // A dead entity must not restore a lethal fall distance that re-kills it on spawn.
        if self.dead.load(Relaxed) {
            self.entity.fall_distance.store(0.0);
        }
        self.hurt_cooldown
            .store(nbt.get_int("invulnerable_time").unwrap_or(0), Relaxed);

        let absorption = nbt.get_numeric_float("AbsorptionAmount").unwrap_or(0.0);
        self.absorption.store(absorption);
        // Vanilla loads through `setAbsorptionAmount`, which also syncs the player's yellow hearts.
        if self.entity.entity_type == &EntityType::PLAYER {
            self.entity
                .set_synced_data(tracked_data::player::DATA_PLAYER_ABSORPTION_ID, absorption);
        }

        // The base entity has already restored its namespaced identity. Saved
        // attributes may include slots that the vanilla carrier does not have.
        crate::entity::named_entity::prepare_attributes(self);
        if let Some(packed) = nbt.get_list("attributes") {
            apply_attributes(self, packed);
        }

        self.read_effects_nbt(nbt);

        // Vanilla LivingEntity.readAdditionalSaveData defaults to the mob's own max health,
        // not a flat 20; a hoglin (40 max) or iron golem (100 max) with no saved Health would
        // otherwise be silently reset to 20 here.
        restore_living_health(
            &self.health,
            &self.entity.synched_data,
            nbt,
            self.get_max_health(),
        );
        if let Some(death_time) = nbt.get_short("DeathTime") {
            self.death_time.store(death_time as u8, Relaxed);
        }
        if self.health.load() <= 0.0
            && let Some(loot) = nbt
                .get_compound("moddedmc:delayed_death_loot")
                .or_else(|| nbt.get_compound("DeferredDeathDrops"))
        {
            let duration = loot
                .get_short("Duration")
                .or_else(|| loot.get_short("AnimationTicks"))
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or(20);
            self.death_animation_ticks.store(duration.max(1), Relaxed);
            self.dead.store(true, Relaxed);
            let mut loot = DelayedDeathLoot::read(loot);
            if nbt.get_compound("moddedmc:delayed_death_loot").is_none() {
                loot.options.no_gravity = true;
                loot.options.glowing = true;
                loot.options.unlimited_lifetime = true;
            }
            self.cold_lock_or_init().delayed_death_loot = Some(loot);
        }
        self.entity
            .fall_flying
            .store(nbt.get_bool("FallFlying").unwrap_or(false), Relaxed);
        let grace_time = nbt
            .get_int("current_impulse_context_reset_grace_time")
            .unwrap_or(0)
            .max(0);
        let impact_pos = nbt
            .get_list("current_explosion_impact_pos")
            .and_then(|list| {
                if list.len() != 3 {
                    return None;
                }
                let x = list[0].extract_double()?;
                let y = list[1].extract_double()?;
                let z = list[2].extract_double()?;
                (x.is_finite() && y.is_finite() && z.is_finite()).then_some(Vector3::new(x, y, z))
            });
        let last_hurt_by_player = nbt.get_uuid("last_hurt_by_player");
        let last_hurt_by_player_memory_time =
            nbt.get_int("last_hurt_by_player_memory_time").unwrap_or(0);
        let last_hurt_by_mob = nbt.get_uuid("last_hurt_by_mob").map(|uuid| LastHurtByMob {
            uuid,
            entity_id: 0,
            game_time: nbt
                .get_long("last_hurt_by_mob_game_time")
                .unwrap_or_else(|| {
                    self.game_time().saturating_sub(i64::from(
                        nbt.get_int("ticks_since_last_hurt_by_mob").unwrap_or(0),
                    ))
                }),
        });
        let mut new_bits = 0u8;
        if grace_time > 0 || impact_pos.is_some() {
            new_bits |= Self::COLD_IMPULSE;
        }
        if last_hurt_by_player.is_some() || last_hurt_by_player_memory_time > 0 {
            new_bits |= Self::COLD_HURT_BY_PLAYER;
        }
        if last_hurt_by_mob.is_some() {
            new_bits |= Self::COLD_HURT_BY_MOB;
        }
        if new_bits != 0 {
            let mut cold = self.cold_lock_or_init();
            cold.current_impulse_context_reset_grace_time = grace_time;
            cold.current_impulse_impact_pos = impact_pos;
            cold.last_hurt_by_player = last_hurt_by_player;
            cold.last_hurt_by_player_memory_time = last_hurt_by_player_memory_time;
            cold.last_hurt_by_mob = last_hurt_by_mob;
            cold.last_hurt_by_mob_timestamp = self.entity.tick_count.load(Relaxed)
                - nbt.get_int("ticks_since_last_hurt_by_mob").unwrap_or(0);
            self.cold_active.fetch_or(new_bits, Relaxed);
        } else {
            let clear_mask =
                Self::COLD_IMPULSE | Self::COLD_HURT_BY_PLAYER | Self::COLD_HURT_BY_MOB;
            if (self.cold_active.load(Relaxed) & clear_mask) != 0 {
                self.cold_active.fetch_and(!clear_mask, Relaxed);
                if let Some(mut cold) = self.cold_lock() {
                    cold.current_impulse_context_reset_grace_time = 0;
                    cold.current_impulse_impact_pos = None;
                    cold.last_hurt_by_player = None;
                    cold.last_hurt_by_player_memory_time = 0;
                    cold.last_hurt_by_mob = None;
                    cold.last_hurt_by_mob_timestamp = 0;
                }
            }
        }

        let previous = self.snapshot_equipped_stacks(None);
        let mut equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment.clear();
        for (name, tag) in nbt
            .get_compound("equipment")
            .map_or_else(Default::default, |equipment| equipment.child_tags.iter())
        {
            if let Some(slot) = EquipmentSlot::get_from_name(name)
                && let Some(compound) = tag.extract_compound()
                && let Some(stack) = ItemStack::read_item_stack(compound)
            {
                equipment.put(slot, stack);
            }
        }
        drop(equipment);
        let current = self.snapshot_equipped_stacks(None);
        for (slot, _) in previous.iter().chain(&current) {
            let find = |stacks: &[(EquipmentSlot, ItemStack)]| {
                stacks
                    .iter()
                    .find(|(other, _)| other == slot)
                    .map_or_else(|| ItemStack::EMPTY.clone(), |(_, stack)| stack.clone())
            };
            if !find(&previous).are_items_and_components_equal(&find(&current)) {
                crate::enchantment::EnchantmentHelper::stop_location_based_effects_in_slot(
                    self, slot,
                );
                self.last_block_pos.store(None);
            }
        }
    }

    /// Calculates damage after armor reduction, mirroring vanilla `LivingEntity.getDamageAfterArmorAbsorb`.
    pub fn get_damage_after_armor_absorb(
        &self,
        caller: &dyn EntityBase,
        damage: f32,
        damage_type: &DamageType,
        source: Option<&dyn EntityBase>,
    ) -> f32 {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_ARMOR) {
            return damage;
        }

        if let Some(hook) = ARMOR_WEAR_HOOK.get() {
            hook(caller, *damage_type, damage);
        }
        self.do_hurt_equipment(
            *damage_type,
            damage,
            caller.hurt_gear_slots(GearDamage::Armor),
        );
        let armor = self.get_attribute_value(&Attributes::ARMOR).floor() as f32;
        let toughness = self.get_attribute_value(&Attributes::ARMOR_TOUGHNESS) as f32;

        let weapon = source_weapon_item(source);

        CombatRules::get_damage_after_absorb(damage, armor, toughness, weapon.as_ref())
    }

    /// Calculates damage after magic/resistance/enchantment reduction, mirroring vanilla `LivingEntity.getDamageAfterMagicAbsorb`.
    pub fn get_damage_after_magic_absorb(
        &self,
        mut damage: f32,
        damage_type: &DamageType,
        caller: &dyn EntityBase,
        cause: Option<&dyn EntityBase>,
    ) -> f32 {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_EFFECTS) {
            return damage;
        }

        // 1. Resistance Effect (evaluated before enchantments)
        if !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_RESISTANCE)
            && let Some(effect) = self.get_effect(&StatusEffect::RESISTANCE)
        {
            let absorb_value = (i32::from(effect.amplifier) + 1) * 5;
            let absorb = 25 - absorb_value;
            let v = damage * absorb as f32;
            let old_damage = damage;
            damage = (v / 25.0).max(0.0);
            let damage_resisted = old_damage - damage;
            if damage_resisted > 0.0 {
                if let Some(victim_player) = caller.get_player() {
                    victim_player.increment_stat(
                        StatisticCategory::Custom,
                        CustomStatistic::DamageResisted as i32,
                        (damage_resisted * 10.0).round() as i32,
                    );
                } else if let Some(attacker_player) = cause.and_then(|c| c.get_player()) {
                    attacker_player.increment_stat(
                        StatisticCategory::Custom,
                        CustomStatistic::DamageDealtResisted as i32,
                        (damage_resisted * 10.0).round() as i32,
                    );
                }
            }
        }

        if damage <= 0.0 {
            return 0.0;
        }

        // 2. Enchantment Protection
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_ENCHANTMENTS) {
            return damage;
        }

        let mut epf = 0.0f32;
        {
            let equipment_lock = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for slot in [
                EquipmentSlot::HEAD,
                EquipmentSlot::CHEST,
                EquipmentSlot::LEGS,
                EquipmentSlot::FEET,
                EquipmentSlot::BODY,
            ] {
                if let Some(stack) = equipment_lock.equipment.get(&slot)
                    && !stack.is_empty()
                    && let Some(enchantments) = stack.get_data_component::<EnchantmentsImpl>()
                {
                    for (enchantment, level) in enchantments.enchantment.iter() {
                        enchantment.modify_damage_protection_against(*level, damage_type, &mut epf);
                    }
                }
            }
        }

        if epf > 0.0 {
            damage = CombatRules::get_damage_after_magic_absorb(damage, epf);
        }

        damage
    }

    pub(crate) fn fire_damage_events(
        &self,
        mut amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        region: Option<usize>,
    ) -> Option<(
        f32,
        crate::plugin::api::events::entity::entity_damage::EntityDamageEvent,
    )> {
        // Like vanilla, negative damage is still a hit, just of zero.
        amount = amount.max(0.0);

        let mut damage_event =
            crate::plugin::api::events::entity::entity_damage::EntityDamageEvent::new(
                self.entity.world.load_full(),
                self.entity.entity_id,
                damage_type,
                amount,
            )
            .with_source(
                cause.map(|entity| entity.get_entity().entity_id),
                source.map(|entity| entity.get_entity().entity_id),
            )
            .with_hit_region(region);
        if let Some(server) = self.entity.world.load().server.upgrade() {
            damage_event = server.plugin_manager.fire_blocking(&server, damage_event);
        }
        if damage_event.cancelled {
            return None;
        }
        amount = damage_event.damage;

        if let Some(damager) = source.or(cause) {
            let mut by_entity_event =
                crate::plugin::api::events::entity::entity_damage_by_entity::EntityDamageByEntityEvent {
                    world: self.entity.world.load_full(),
                    entity_id: self.entity.entity_id,
                    damager_id: damager.get_entity().entity_id,
                    shooter_uuid: cause
                        .filter(|c| {
                            source.is_some_and(|s| {
                                s.get_entity().entity_id != c.get_entity().entity_id
                            })
                        })
                        .map(|c| c.get_entity().entity_uuid),
                    damage: amount,
                    cause: format!("{damage_type:?}"),
                    cancelled: false,
                };
            if let Some(server) = self.entity.world.load().server.upgrade() {
                by_entity_event = server
                    .plugin_manager
                    .fire_blocking(&server, by_entity_event);
            }
            if by_entity_event.cancelled {
                return None;
            }
            amount = by_entity_event.damage;
        } else if position.is_some()
            || matches!(
                damage_type,
                DamageType::CACTUS
                    | DamageType::SWEET_BERRY_BUSH
                    | DamageType::CAMPFIRE
                    | DamageType::HOT_FLOOR
                    | DamageType::STALAGMITE
            )
        {
            let damager_pos = position.map(|p| {
                BlockPos(Vector3::new(
                    p.x.floor() as i32,
                    p.y.floor() as i32,
                    p.z.floor() as i32,
                ))
            });
            let mut by_block_event =
                crate::plugin::api::events::entity::entity_damage_by_block::EntityDamageByBlockEvent {
                    world: self.entity.world.load_full(),
                    entity_id: self.entity.entity_id,
                    damager_pos,
                    damage: amount,
                    cause: format!("{damage_type:?}"),
                    cancelled: false,
                };
            if let Some(server) = self.entity.world.load().server.upgrade() {
                by_block_event = server.plugin_manager.fire_blocking(&server, by_block_event);
            }
            if by_block_event.cancelled {
                return None;
            }
            amount = by_block_event.damage;
        }
        Some((amount, damage_event))
    }

    pub fn damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.damage_with_region(caller, amount, damage_type, position, source, cause, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn damage_with_region(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        region: Option<usize>,
    ) -> bool {
        if caller.get_player().is_some_and(|player| {
            super::player::player_damage_vetoed(player, &damage_type, amount, source, cause)
        }) {
            return false;
        }
        self.damage_after_player_veto(caller, amount, damage_type, position, source, cause, region)
    }

    // Player::damage_with_context already checked its veto before player-specific processing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn damage_after_player_veto(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        region: Option<usize>,
    ) -> bool {
        let _mutation = self.entity.checkpoint_mutation();
        let accepted = self.apply_damage_with_context(
            caller,
            amount,
            damage_type,
            position,
            source,
            cause,
            region,
        );
        if !accepted
            && let Some(server) = self.entity.world.load().server.upgrade()
            && server
                .plugin_manager
                .has_handlers::<crate::plugin::api::events::entity::EntityDamageRejectedEvent>()
        {
            let event = crate::plugin::api::events::entity::EntityDamageRejectedEvent {
                hit: crate::plugin::api::events::entity::EntityDamageEvent::new(
                    self.entity.world.load_full(),
                    self.entity.entity_id,
                    damage_type,
                    amount,
                )
                .with_source(
                    cause.map(|entity| entity.get_entity().entity_id),
                    source.map(|entity| entity.get_entity().entity_id),
                )
                .with_hit_region(region),
            };
            server.plugin_manager.fire_blocking(&server, event);
        }
        accepted
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn apply_damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        region: Option<usize>,
    ) -> bool {
        let mut amount = amount;

        if let Some(server) = self.entity.world.load().server.upgrade()
            && server
                .plugin_manager
                .has_handlers::<crate::plugin::api::events::entity::EntityDamageObservedEvent>()
        {
            let observed = crate::plugin::api::events::entity::EntityDamageObservedEvent {
                hit: crate::plugin::api::events::entity::EntityDamageEvent::new(
                    self.entity.world.load_full(),
                    self.entity.entity_id,
                    damage_type,
                    amount.max(0.0),
                )
                .with_source(
                    cause.map(|entity| entity.get_entity().entity_id),
                    source.map(|entity| entity.get_entity().entity_id),
                )
                .with_hit_region(region),
            };
            server.plugin_manager.fire_blocking(&server, observed);
        }

        // Check invulnerability before applying damage
        if caller.is_invulnerable_to(&damage_type, source, cause)
            || (damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE)
                && armor_set_grants_fire_immunity(self))
        {
            return false;
        }

        if self.health.load() <= 0.0 || self.dead.load(Relaxed) {
            return false; // Dying or dead
        }

        let Some((adjusted, damage_event)) =
            self.fire_damage_events(amount, damage_type, position, source, cause, region)
        else {
            return false;
        };
        amount = adjusted;
        if let Some(mob) = caller.get_mob() {
            mob.on_damage_attempt_with_context(damage_type, source, cause);
        }

        let world = self.entity.world.load();
        let is_fire_damage = damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE);

        // Fire damage can be prevented by either game rules or fire resistance
        if is_fire_damage {
            // Check game rule for fire damage (only for players)
            if self.entity.entity_type == &EntityType::PLAYER
                && !world.level_info.load().game_rules.fire_damage
            {
                return false;
            }

            // Check for fire resistance effect
            if self.has_effect(&StatusEffect::FIRE_RESISTANCE)
                && !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_EFFECTS)
            {
                return false;
            }
        }

        // Only harm admitted by the native invulnerability, life and fire gates
        // reaches a read-only incoming observation, as distinct from an attempted hit.
        if let Some(observer) = INCOMING_DAMAGE_OBSERVER.get() {
            observer(caller, damage_type, amount, source, cause);
        }

        // Vanilla `LivingEntity.hurtServer`, through the `Player.stopSleeping` override;
        // villagers wake in `on_damage_with_context`.
        if let Some(player) = caller.get_player()
            && player.is_sleeping()
        {
            player.stop_sleep_in_bed(true, true);
        }

        // Vanilla parity: entities in FREEZE_HURTS_EXTRA_TYPES take 5x freezing damage.
        if damage_type == DamageType::FREEZE
            && self
                .entity
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_FREEZE_HURTS_EXTRA_TYPES)
        {
            amount *= 5.0;
        }

        // Check for item blocking (`LivingEntity.applyItemBlocking`) before armor/magic/cooldown
        let pre_block_amount = amount;
        let damage_blocked = self.apply_item_blocking(
            caller,
            &world,
            &damage_type,
            amount,
            position,
            (source, cause),
        );
        let was_blocked = damage_blocked.is_some();
        if let Some(damage_blocked) = damage_blocked {
            amount = (amount - damage_blocked).max(0.0);
            if amount <= 0.0 {
                if let Some(attacker_player) = cause.or(source).and_then(EntityBase::get_player) {
                    attacker_player.trigger_advancement(
                        crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerHurtEntity {
                            is_blocked: true,
                            is_projectile: damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE),
                            is_mace_smash: damage_type.has_tag(&tag::DamageType::MINECRAFT_MACE_SMASH),
                            damage: f64::from(pre_block_amount),
                            direct_entity_type: source
                                .map(|s| s.get_entity().entity_type.resource_name.to_string()),
                            target_type: crate::entity::player::advancement::trigger::criterion_entity_type(caller),
                            target_is_baby: self.entity.age.load(Ordering::Relaxed) < 0,
                        },
                    );
                }
                return false;
            }
        }

        if damage_type.has_tag(&tag::DamageType::MINECRAFT_DAMAGES_HELMET)
            && !self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&EquipmentSlot::HEAD)
                .is_empty()
        {
            self.do_hurt_equipment(
                damage_type,
                amount,
                caller.hurt_gear_slots(GearDamage::Helmet),
            );
            amount *= 0.75;
        }

        // Vanilla `hurtServer` damage cooldown, on the damage before armor: within it only
        // the part above the last hit lands
        let last_damage = self.last_damage_taken.load();
        let (incoming, took_full_damage) = if self.damage_cooldown_applies(&damage_type) {
            if amount <= last_damage {
                return false;
            }
            (amount - last_damage, false)
        } else {
            self.hurt_cooldown.store(20, Relaxed);
            (amount, true)
        };
        self.last_damage_taken.store(amount);

        // Record the source once the hit is confirmed.
        self.cold_lock_or_init().last_damage_type = Some(damage_type);
        self.last_damage_attacker.store(
            cause
                .or(source)
                .map_or(0, |attacker| attacker.get_entity().entity_id),
            Relaxed,
        );
        self.last_damage_stamp.store(world.get_world_age(), Relaxed);

        let Some(server) = world.server.upgrade() else {
            return false;
        };

        // Vanilla `actuallyHurt`: armor, absorption and health come before the hurt animation,
        // the sound and the knockback.
        let (dmg_to_health, absorbed_damage) = caller.get_mob().map_or_else(
            || self.actually_hurt(caller, damage_type, source, cause, incoming, region),
            |mob| mob.actually_hurt(caller, damage_type, source, cause, incoming, region),
        );
        let play_sound = took_full_damage && self.health.load() > 0.0;

        if let Some(attacker) = cause.or(source)
            && let Some(living) = attacker.get_living_entity()
        {
            let game_time = self.game_time();
            living.cold_lock_or_init().last_hurt_mob = Some((self.entity.entity_id, game_time));
            living.cold_active.fetch_or(Self::COLD_HURT_MOB, Relaxed);
            living
                .last_attacking_id
                .store(self.entity.entity_id, Relaxed);
            living
                .last_attack_time
                .store(living.entity.tick_count.load(Relaxed), Relaxed);
            if !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_ANGER)
                && (damage_type != DamageType::WIND_CHARGE
                    || !self
                        .entity
                        .entity_type
                        .has_tag(&tag::EntityType::MINECRAFT_NO_ANGER_FROM_WIND_CHARGE))
            {
                self.set_last_hurt_by_mob_at(Some((attacker, game_time)));
            }
        }
        let config = &server.advanced_config.pvp;

        // Vanilla flashes only for a full hit, not the rest landing within the cooldown
        if config.hurt_animation && took_full_damage {
            let entity_id = self.entity.entity_id;
            let hurt_yaw = source.map_or(0.0, |source| {
                let src = source.get_entity().pos.load();
                let tgt = self.entity.pos.load();
                (src.z - tgt.z).atan2(src.x - tgt.x).to_degrees() as f32 - self.entity.yaw.load()
            });
            let hurt_event = SActorEvent {
                target_runtime_id: VarULong(entity_id as u64),
                event_id: ActorEventID::Hurt,
                data: VarInt(0),
                fire_at_position: None,
            };
            let hurt_animation = CHurtAnimation::new(entity_id.into(), hurt_yaw);
            world.send_to_tracking_players_and_self_editioned(
                &self.entity,
                &hurt_animation,
                &hurt_event,
            );
        }

        if took_full_damage {
            world.broadcast_damage_event(
                &self.entity,
                i32::from(damage_type.id),
                source.map(|e| e.get_entity().entity_id),
                cause.map(|e| e.get_entity().entity_id),
                position,
            );
        }

        self.no_action_time.store(0, Relaxed);
        if play_sound {
            if let Some(mob) = caller.get_mob() {
                mob.reset_ambient_sound_time();
            }
            if damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_HURT_SOUND) {
                // Only the secondary sound below plays.
            } else if let Some((hurt, volume)) = self.entity.mob_sounds().and_then(|sounds| {
                sounds
                    .hurt_sound(|| self.is_blocking())
                    .map(|hurt| (hurt, sounds.voice_volume))
            }) {
                hurt.play(
                    &self.entity,
                    caller.sound_source(),
                    volume,
                    self.get_pitch(),
                );
            } else {
                self.make_voice_sound(caller, self.hurt_sound(caller, damage_type));
            }
            // Vanilla `playSecondaryHurtSound`.
            if damage_type == DamageType::THORNS {
                let category = if caller.get_player().is_some() {
                    SoundCategory::Players
                } else {
                    SoundCategory::Hostile
                };
                self.make_sound(Sound::EnchantThornsHit, category, 1.0, 1.0);
            }
        }

        // Full blocks returned early, so `!blocked || damage > 0` always holds here
        if took_full_damage {
            if !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_IMPACT) {
                self.entity.mark_hurt();
            }
            // Vanilla knocks back lethal hits too -> `pvp.knockback` turns it off for player hits
            let knockback_allowed =
                config.knockback || cause.or(source).and_then(EntityBase::get_player).is_none();
            if knockback_allowed && !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_KNOCKBACK) {
                self.deal_default_knockback(caller, position, source, cause, amount);
            }
        }

        let lethal =
            self.health.load() <= 0.0 && !self.check_totem_death_protection(caller, &damage_type);
        if lethal && let Some(mob) = caller.get_mob() {
            mob.mob_handle_killing_blow();
        }
        if lethal && self.health.load() <= 0.0 {
            if let Some(player) = caller.get_player() {
                player.set_health(0.0);
            } else {
                self.set_health(0.0);
            }
            let mut death_event =
                crate::plugin::api::events::entity::entity_death::EntityDeathEvent::new(
                    self.entity.entity_id,
                    0,
                );
            death_event.damage_type = Some(damage_type);
            death_event.direct_entity_id = source.map(|entity| entity.get_entity().entity_id);
            death_event.causing_entity_id = cause.map(|entity| entity.get_entity().entity_id);
            if let Some(server) = world.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, death_event);
            }
            self.on_death(damage_type, source, cause);
        }

        if let Some(attacker_player) = cause.or(source).and_then(EntityBase::get_player) {
            attacker_player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerHurtEntity {
                    is_blocked: was_blocked,
                    is_projectile: damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE),
                    is_mace_smash: damage_type.has_tag(&tag::DamageType::MINECRAFT_MACE_SMASH),
                    damage: f64::from(amount),
                    direct_entity_type: source
                        .map(|s| s.get_entity().entity_type.resource_name.to_string()),
                    target_type: crate::entity::player::advancement::trigger::criterion_entity_type(
                        caller,
                    ),
                    target_is_baby: self.entity.age.load(Ordering::Relaxed) < 0,
                },
            );
        }

        if server
            .plugin_manager
            .has_handlers::<crate::plugin::api::events::entity::EntityDamageAcceptedEvent>()
        {
            let event = crate::plugin::api::events::entity::EntityDamageAcceptedEvent {
                hit: damage_event,
                health_damage: dmg_to_health,
                absorbed_damage,
            };
            server.plugin_manager.fire_blocking(&server, event);
        }
        true
    }

    /// Vanilla `LivingEntity.actuallyHurt`: armor, enchantments and effects, then absorption and
    /// health. A mob that overrides it through `Mob::actually_hurt` calls this first.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn actually_hurt(
        &self,
        caller: &dyn EntityBase,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        damage: f32,
        region: Option<usize>,
    ) -> (f32, f32) {
        let world = self.entity.world.load();
        let damage_after_armor =
            self.get_damage_after_armor_absorb(caller, damage, &damage_type, source);
        let mut effective_amount = self.get_damage_after_magic_absorb(
            damage_after_armor,
            &damage_type,
            caller,
            cause.or(source),
        );
        if let Some(server) = world.server.upgrade()
            && server
                .plugin_manager
                .has_handlers::<crate::plugin::api::events::entity::EntityDamageFinalEvent>()
        {
            let absorption = self.absorption.load();
            let event = crate::plugin::api::events::entity::EntityDamageFinalEvent {
                hit: crate::plugin::api::events::entity::EntityDamageEvent::new(
                    self.entity.world.load_full(),
                    self.entity.entity_id,
                    damage_type,
                    effective_amount,
                )
                .with_source(
                    cause.map(|entity| entity.get_entity().entity_id),
                    source.map(|entity| entity.get_entity().entity_id),
                )
                .with_hit_region(region),
                lethal: effective_amount >= self.health.load() + absorption,
                absorption,
            };
            let event = server.plugin_manager.fire_blocking(&server, event);
            if event.hit.damage.is_finite() {
                effective_amount = event.hit.damage.max(0.0);
            }
        }
        let damage_amount = effective_amount.max(0.0);
        let dmg_to_health = (damage_amount - self.absorption.load()).max(0.0);

        let original_damage = damage_amount;
        let current_abs = self.absorption.load();
        let absorbed_damage = original_damage - dmg_to_health;

        if absorbed_damage > 0.0 {
            let new_abs = (current_abs - absorbed_damage).max(0.0);
            self.set_absorption(new_abs);

            if let Some(player) = caller.get_player() {
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageAbsorbed as i32,
                    (absorbed_damage * 10.0).round() as i32,
                );
            }

            if let Some(attacker_player) = cause.or(source).and_then(|c| c.get_player()) {
                attacker_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageDealtAbsorbed as i32,
                    (absorbed_damage * 10.0).round() as i32,
                );
            }
        }

        let max_h = self.get_max_health();
        let new_health = (self.health.load() - dmg_to_health).clamp(0.0, max_h);

        if dmg_to_health > 0.0 {
            if let Some(player) = caller.get_player() {
                if damage_type.exhaustion > 0.0 {
                    player.add_exhaustion(damage_type.exhaustion);
                }
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageTaken as i32,
                    (dmg_to_health * 10.0).round() as i32,
                );
            }

            if new_health > 0.0 {
                self.set_health(new_health);
            } else {
                // Defer network sync of `0.0` until `check_totem_death_protection` runs, so a
                // Totem rescue sends `1.0` directly without a spurious `0.0` death packet.
                self.health.store(0.0);
            }

            if let Some(attacker_player) = cause.or(source).and_then(|c| c.get_player()) {
                attacker_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageDealt as i32,
                    (dmg_to_health * 10.0).round() as i32,
                );
                self.set_last_hurt_by_player(Some(attacker_player.gameprofile.id));
            }
        }

        if dmg_to_health > 0.0 || absorbed_damage > 0.0 {
            let current_tick = world.get_world_age();
            let fall_location = FallLocation::get_current_fall_location(self, &world);
            let fall_distance = self.entity.fall_distance.load();

            self.cold_lock_or_init().combat_tracker.record_damage(
                current_tick,
                self.health.load() > 0.0 && !self.dead.load(Relaxed),
                fall_distance,
                fall_location,
                damage_type,
                effective_amount,
                source,
                cause,
            );
        }
        (dmg_to_health, absorbed_damage)
    }

    pub fn damage(&self, caller: &dyn EntityBase, amount: f32, damage_type: DamageType) -> bool {
        self.damage_with_context(caller, amount, damage_type, None, None, None)
    }

    /// Vanilla `LivingEntity.knockback`.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn knockback(
        &self,
        caller: &dyn EntityBase,
        strength: f64,
        x: f64,
        z: f64,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        damage: f32,
    ) {
        if caller.get_mob().is_some_and(|mob| {
            mob.mob_knockback(
                strength,
                x,
                z,
                cause.or(source).map(EntityBase::get_entity),
                damage,
                false,
            )
        }) {
            return;
        }
        let resistance = self.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
        let adjusted = living_knockback_strength(caller, strength);
        let adjusted =
            super::combat::source_knockback_strength(caller, source, cause, strength, adjusted);
        self.entity.apply_knockback(
            knockback_after_resistance(adjusted, resistance),
            x,
            z,
            source.map(EntityBase::get_entity),
        );
    }

    /// Vanilla `LivingEntity.dealDefaultKnockback`.
    // Callers pass the hit point as `position` for projectiles, so the source entity goes first.
    pub(crate) fn deal_default_knockback(
        &self,
        caller: &dyn EntityBase,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        damage: f32,
    ) {
        let target_pos = self.entity.pos.load();
        let (dx, dz) = if let Some((x, z)) =
            source.and_then(|source| source.hurt_knockback_direction(&self.entity))
        {
            (-x, -z)
        } else {
            source
                .map(|source| source.get_entity().pos.load())
                .or(position)
                .map_or((0.0, 0.0), |pos| {
                    (pos.x - target_pos.x, pos.z - target_pos.z)
                })
        };
        self.knockback(caller, 0.4, dx, dz, source, cause, damage);
    }
}

impl EntityBase for LivingEntity {
    fn damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.damage_with_context(caller, amount, damage_type, position, source, cause)
    }

    fn tick_in_void(&self, dyn_self: &dyn EntityBase) {
        dyn_self.damage(dyn_self, 4.0, DamageType::OUT_OF_WORLD);
    }

    fn get_gravity(&self) -> f64 {
        self.get_attribute_value(&Attributes::GRAVITY)
    }

    /// Advances the living entity by one tick: base entity tick, movement and
    /// physics while alive (still applied during the 20-tick death animation so
    /// knockback lands), velocity coalescing, status effects, void damage, and
    /// death-animation completion.
    #[allow(clippy::too_many_lines)]
    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let is_player = self.entity.entity_type == &EntityType::PLAYER;
        // Vanilla `ServerEntity.sendChanges` runs after this tick's travel. Leave
        // `velocity_dirty` / `sync_velocity` for the tracker so knockback sends
        // post-friction motion together with the new position.

        // Vanilla `LivingEntity.onAttributeUpdated(SCALE)`: resize when the attribute moves.
        self.sync_attribute_scale(caller.get_mob());

        let pre_tick_pos = self.entity.last_pos.load();
        self.entity.tick(caller, server);
        self.tick_last_hurt_by_mob();
        self.tick_last_hurt_mob();
        if let Some(mob) = caller.get_mob() {
            mob.tick_ambient_sound();
            mob.base_tick();
        }
        let arrow_count = self.get_arrow_count();
        if Self::tick_stuck_count(arrow_count, &self.remove_arrow_time) {
            self.set_arrow_count(arrow_count - 1);
        }
        let stinger_count = self.get_stinger_count();
        if Self::tick_stuck_count(stinger_count, &self.remove_stinger_time) {
            self.set_stinger_count(stinger_count - 1);
        }

        // Only tick movement if the entity is alive. This prevents a dead "corpse"
        // from continuing to be simulated (accumulating fall_distance/velocity).
        // We allow movement during death animation so knockback is applied.
        let is_alive = !self.dead.load(Relaxed) && self.health.load() > 0.0;
        let in_death_animation = self.health.load() <= 0.0
            && self.death_time.load(Relaxed) < self.death_animation_ticks.load(Relaxed);
        if (is_alive || in_death_animation)
            && (self.cold_active.load(Relaxed) & Self::COLD_IMPULSE) != 0
        {
            if let Some(mut cold) = self.cold_lock() {
                if cold.current_impulse_context_reset_grace_time > 0 {
                    cold.current_impulse_context_reset_grace_time -= 1;
                }
                if cold.current_impulse_context_reset_grace_time == 0
                    && cold.current_impulse_impact_pos.is_none()
                {
                    self.cold_active.fetch_and(!Self::COLD_IMPULSE, Relaxed);
                }
            } else {
                self.cold_active.fetch_and(!Self::COLD_IMPULSE, Relaxed);
            }
        }
        if is_alive {
            super::worn_fluid::adjust(
                self,
                caller,
                super::worn_fluid::FluidTravelPhase::WaterBeforeTravel,
            );
        }
        if (is_alive || in_death_animation) && !is_player {
            let before_travel_box = self.entity.bounding_box.load();
            if !caller.get_mob().is_some_and(Mob::override_ai_step) {
                self.tick_movement(caller);
            }
            if self.entity.is_removed() {
                return;
            }
            // Vanilla-like order: freeze logic runs after movement/collisions.
            self.entity.tick_frozen(caller);
            if self.decrement_auto_spin_attack_ticks() {
                self.check_auto_spin_attack(
                    caller,
                    before_travel_box,
                    self.entity.bounding_box.load(),
                );
            }
        } else if is_alive {
            // Vanilla `aiStep`: tiny leftovers stop before travel
            self.entity.check_zero_velo();
            // Vanilla server `travel` for a player, which has no input. Unsent knockback
            // goes out undecayed.
            if !self.entity.sync_velocity.load(Ordering::SeqCst) {
                let old_y = self.entity.velocity.load().y;
                let friction = self.travel(caller);
                let player = caller.get_player();
                if let Some(player) = player {
                    player.tick_push_residual(friction);
                }
                // Vanilla `Player.travel` while flying keeps 0.6 of the old vertical speed
                if player.is_some_and(super::player::Player::is_flying) {
                    let velo = self.entity.velocity.load();
                    self.entity
                        .velocity
                        .store(Vector3::new(velo.x, old_y * 0.6, velo.z));
                }
            }

            let suffocating = self.entity.apply_effects_from_blocks(caller);
            // Vanilla `LivingEntity.isInWall`: sleeping entities are never in a wall.
            if suffocating
                && !caller
                    .get_player()
                    .is_some_and(super::player::Player::is_sleeping)
            {
                caller.damage(caller, 1.0, DamageType::IN_WALL);
            }

            // Players push from `World::tick` once all players ticked
            self.entity.tick_frozen(caller);
            if self.decrement_auto_spin_attack_ticks() {
                let before_travel_box = BoundingBox::new_from_pos(
                    pre_tick_pos.x,
                    pre_tick_pos.y,
                    pre_tick_pos.z,
                    &self.entity.entity_dimension.load(),
                );
                self.check_auto_spin_attack(
                    caller,
                    before_travel_box,
                    self.entity.bounding_box.load(),
                );
            }
        } else if self.is_auto_spin_attack() {
            self.stop_auto_spin_attack();
        }

        crate::enchantment::EnchantmentHelper::tick_effects(caller, self);
        crate::enchantment::EnchantmentHelper::stop_stale_location_effects(caller, self);

        let current_block_pos = self.entity.block_pos.load();
        if is_alive && self.last_block_pos.load() != Some(current_block_pos) {
            self.last_block_pos.store(Some(current_block_pos));
            self.on_changed_block(caller, current_block_pos);
        }

        self.tick_effects(Some(caller));

        let remaining_use_ticks = self.item_use_time.load(Ordering::Relaxed);
        if remaining_use_ticks > 0 {
            let item_in_use = self
                .item_in_use
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(item) = item_in_use.as_ref() {
                server
                    .item_registry
                    .on_use_tick(item, caller, remaining_use_ticks);
            }
        }

        if caller.get_player().is_none() {
            let remaining_use_ticks = self.item_use_time.load(Ordering::Relaxed);
            if remaining_use_ticks > 0 {
                let item_in_use = self
                    .item_in_use
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(item) = item_in_use
                    && item
                        .get_data_component::<ConsumableImpl>()
                        .is_some_and(|consumable| {
                            consumable.should_emit_particles_and_sounds(remaining_use_ticks)
                        })
                {
                    self.play_consume_sound(caller, &item);
                }
            }
        }

        // Current active item
        self.tick_active_item_stack(
            caller,
            crate::item::registry::ItemRegistry::reset_time_since_rest_at_hand_finish,
        );

        if self.hurt_cooldown.load(Relaxed) > 0 {
            self.hurt_cooldown.fetch_sub(1, Relaxed);
        }

        if (self.cold_active.load(Relaxed) & Self::COLD_HURT_BY_PLAYER) != 0 {
            if let Some(mut cold) = self.cold_lock() {
                if cold.last_hurt_by_player_memory_time > 0 {
                    cold.last_hurt_by_player_memory_time -= 1;
                } else {
                    cold.last_hurt_by_player = None;
                    self.cold_active
                        .fetch_and(!Self::COLD_HURT_BY_PLAYER, Relaxed);
                }
            } else {
                self.cold_active
                    .fetch_and(!Self::COLD_HURT_BY_PLAYER, Relaxed);
            }
        }

        self.refresh_dirty_attributes(caller);

        if self.health.load() <= 0.0 && caller.get_mob().is_none_or(Mob::uses_default_death_timer) {
            let time = self
                .death_time
                .fetch_update(Relaxed, Relaxed, |time| Some(time.saturating_add(1)))
                .unwrap_or_else(|time| time)
                .saturating_add(1);
            if caller.get_mob().is_some_and(|mob| mob.mob_tick_death(time)) {
                return;
            }
            if self.entity.entity_type == &EntityType::PLAYER {
                // Bedrock keeps a dead remote player actor in its death pose.
                // Remove Java players after the animation so respawn can
                // recreate a live, interactable actor with the same identity.
                if time == 10 {
                    self.entity
                        .world
                        .load()
                        .despawn_dead_java_player_for_bedrock(&self.entity);
                }
                // Players remain part of the world until their client requests a
                // respawn. Removing one here breaks reconnecting while dead.
                return;
            }
            // The dragon reports its own saved DragonDeathTime from tick_death.
            if self.entity.entity_type != &EntityType::ENDER_DRAGON {
                notify_death_tick(caller, time);
            }
            // Vanilla `LivingEntity.tickDeath` sends the POOF (60) particle event
            // once the death animation finished; the death event (3) was already
            // broadcast in `on_death`. Sending it again here would restart the
            // client-side death animation.
            if time >= self.death_animation_ticks.load(Relaxed)
                && !self.entity.removed.swap(true, Ordering::Relaxed)
            {
                self.publish_delayed_death_loot();
                self.entity.world.load().send_entity_status(
                    &self.entity,
                    EntityStatus::Poof,
                    ActorEventID::GroundDust,
                );
                self.entity.remove();
            }
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        Some(self)
    }

    fn is_pushable(&self) -> bool {
        self.can_be_pushed(EntityBase::on_climbable(self))
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

const LAST_HURT_BY_PLAYER_MEMORY_TIME: i32 = 100;
/// Ticks of the hurt animation; the damage cooldown runs twice as long.
const HURT_DURATION: i32 = 10;

pub const SPEED_MODIFIER_SPRINTING_ID: &str = "minecraft:sprinting";
pub const SPEED_MODIFIER_SPRINTING_AMOUNT: f64 = 0.300_000_011_920_928_96;

impl LivingEntity {
    pub fn set_sprinting(&self, is_sprinting: bool) {
        self.entity.set_sprinting(is_sprinting);
        self.update_attribute(&Attributes::MOVEMENT_SPEED, |speed| {
            speed.remove_modifier(SPEED_MODIFIER_SPRINTING_ID);
            if is_sprinting {
                speed.add_or_replace_modifier(Modifier {
                    id: SPEED_MODIFIER_SPRINTING_ID.to_string(),
                    amount: SPEED_MODIFIER_SPRINTING_AMOUNT,
                    operation: ModifierOperation::MultiplyTotal,
                });
            }
        });
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MOVEMENT_SPEED],
        );
    }

    #[must_use]
    pub fn get_block_speed_factor(&self) -> f32 {
        let efficiency = self.get_attribute_value(&Attributes::MOVEMENT_EFFICIENCY) as f32;
        let super_factor = self.entity.get_block_speed_factor();
        super_factor + efficiency * (1.0 - super_factor)
    }

    /// Complete one externally supplied consumable and return its native remainder.
    /// The caller retains ownership of the backing inventory and its debit.
    pub fn finish_detached_consumable(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
    ) -> Option<ItemStack> {
        if item.is_empty()
            || item.item_count != 1
            || !self.is_alive()
            || item.get_data_component::<ConsumableImpl>().is_none()
        {
            return None;
        }
        let player = caller.get_player();
        if player.is_some_and(|player| {
            player.is_spectator()
                || item
                    .get_data_component::<FoodImpl>()
                    .is_some_and(|food| !player.can_eat(food.can_always_eat))
        }) {
            return None;
        }
        if let Some(player) = player {
            player.increment_stat(StatisticCategory::Used, i32::from(item.item.id), 1);
        }
        self.complete_consumption(caller, item, item);
        Some(Self::detached_use_remainder(
            item,
            player.is_some_and(super::player::Player::is_creative),
        ))
    }

    fn complete_consumption(&self, caller: &dyn EntityBase, item: &ItemStack, potion: &ItemStack) {
        if caller.get_player().is_some() && item.get_data_component::<FoodImpl>().is_none() {
            self.play_consume_sound(caller, item);
        }
        self.consume_food_and_effects_from(caller, item, potion);
        self.notify_consumption(caller, item);
    }

    /// Notify a successful external food checkpoint. Its hunger and effects
    /// have already been published by the transaction.
    pub fn publish_checkpointed_food(&self, player: &super::player::Player, item: &ItemStack) {
        self.play_food_sounds(item);
        player.increment_stat(StatisticCategory::Used, i32::from(item.item.id), 1);
        self.notify_consumption(player, item);
    }

    fn notify_consumption(&self, caller: &dyn EntityBase, item: &ItemStack) {
        if let Some(player) = caller.get_player() {
            player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::ConsumeItem {
                    item_id: item.item.identifier().into_owned(),
                },
            );
            if let Some(cooldown) = item.get_use_cooldown() {
                let group = cooldown
                    .cooldown_group
                    .clone()
                    .unwrap_or_else(|| item.item.registry_key.to_string());
                player.start_cooldown(group, (cooldown.seconds * 20.0) as i32);
            }
        }
        let event = if item
            .get_data_component::<ConsumableImpl>()
            .is_some_and(|consumable| consumable.animation == ConsumeAnimation::Drink)
        {
            pumpkin_data::game_event::GameEvent::Drink
        } else {
            pumpkin_data::game_event::GameEvent::Eat
        };
        self.entity
            .world
            .load()
            .emit_game_event(event.name(), self.entity.pos.load());
    }

    fn tick_active_item_stack(
        &self,
        caller: &dyn EntityBase,
        reset_rest: impl FnOnce(u16) -> bool,
    ) {
        if self.item_use_time.load(Ordering::Relaxed) > 0
            && self.item_use_time.fetch_sub(1, Ordering::Relaxed) <= 1
        {
            let item_in_use = self
                .item_in_use
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let hand = *self
                .active_hand
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let (Some(item), Some(hand)) = (item_in_use.as_ref(), hand) {
                let handled = caller.get_player().is_some_and(|player| {
                    crate::item::registry::ItemRegistry::content_use(
                        item,
                        player,
                        hand,
                        crate::item::ContentItemUse::Finish,
                    )
                });
                if !handled {
                    self.finish_active_consumable(caller, hand, item, reset_rest(item.item.id));
                }
            }
            self.clear_active_hand();
        }
    }

    fn finish_active_consumable(
        &self,
        caller: &dyn EntityBase,
        hand: Hand,
        expected: &ItemStack,
        reset_time_since_rest: bool,
    ) {
        if expected.get_data_component::<ConsumableImpl>().is_none() {
            return;
        }
        let held = self.get_stack_in_hand(caller, hand);
        if !held.are_items_and_components_equal(expected) || held.is_empty() {
            return;
        }
        let player = caller.get_player();
        let updated = Self::apply_use_remainder(
            expected,
            held,
            player.is_some_and(super::player::Player::is_creative),
            |mut extra| {
                if let Some(player) = player {
                    if !player.inventory.insert_stack_anywhere(&mut extra) && !extra.is_empty() {
                        player.drop_item(extra);
                    }
                } else {
                    self.entity
                        .world
                        .load()
                        .drop_stack(&self.entity.block_pos.load(), extra);
                }
            },
        );
        if let Some(player) = player {
            player.inventory.set_stack_in_hand(hand, updated);
        } else {
            let slot = super::hand_equipment_slot(hand);
            self.entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(&slot, updated.clone());
            self.send_equipment_changes(&[(slot, updated)]);
        }
        // The native hand/remainder write above is complete. Preserve the actual item for
        // sound, hunger and notifications; the registered drink chooses its completion effects.
        let use_registered = player.is_some()
            && crate::item::registry::ItemRegistry::fixed_potion_at_hand_finish(expected.item.id);
        if use_registered && let Some(player) = player {
            player.increment_stat(StatisticCategory::Used, i32::from(expected.item.id), 1);
        }
        let potion = completed_hand_potion_source(expected, use_registered);
        self.complete_consumption(caller, expected, &potion);
        if reset_time_since_rest
            && let Some(player) = player
            && !player.is_connectionless_actor()
        {
            player.set_custom_stat(CustomStatistic::TimeSinceRest, 0);
        }
    }

    pub(crate) fn consume_food_and_effects(&self, caller: &dyn EntityBase, item: &ItemStack) {
        self.consume_food_and_effects_from(caller, item, item);
    }

    fn consume_food_and_effects_from(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
        potion: &ItemStack,
    ) {
        self.on_consume_food(caller, item);

        if caller.get_player().is_none() && item.get_data_component::<ConsumableImpl>().is_some() {
            self.play_consume_sound(caller, item);
        }
        self.consume_effects_without_food_from(caller, item, potion);
    }

    /// Effects that can be resumed from the player's own checkpoint.
    pub fn supports_checkpointed_food_effects(
        &self,
        player: &super::player::Player,
        item: &ItemStack,
    ) -> bool {
        use crate::plugin::api::events::{
            entity::entity_potion_effect::EntityPotionEffectEvent,
            player::player_teleport::PlayerTeleportEvent,
        };
        use pumpkin_data::data_component_impl::PotionContentsImpl;

        let Some(server) = player.world().server.upgrade() else {
            return false;
        };
        // Direct potion damage can leave a corpse and independent item drops.
        if item.get_data_component::<PotionContentsImpl>().is_some()
            || server
                .plugin_manager
                .has_plugin_handlers::<EntityPotionEffectEvent>()
        {
            return false;
        }
        let teleport = item
            .get_data_component::<ConsumableImpl>()
            .is_some_and(|consumable| {
                consumable
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, ConsumeEffect::TeleportRandomly(_)))
            });
        !teleport
            || (!self.entity.has_vehicle()
                && !server.plugin_manager.has_handlers::<PlayerTeleportEvent>())
    }

    pub(crate) fn consume_effects_without_food(&self, caller: &dyn EntityBase, item: &ItemStack) {
        self.consume_effects_without_food_from(caller, item, item);
    }

    fn consume_effects_without_food_from(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
        potion: &ItemStack,
    ) {
        self.apply_consumable_effects(caller, item);

        // A registered fixed drink overrides only PotionContents. Independent
        // consumable, ominous-bottle and stew components belong to the real stack.
        if potion
            .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
            .is_some()
        {
            let effects = crate::item::potion::PotionContents::read_potion_effects(potion);
            crate::item::potion::PotionContents::apply_effects_to(
                self,
                effects,
                1.0,
                crate::item::potion::PotionApplicationSource::Normal,
                None,
                None,
            );
        }

        if let Some(ominous) = item
            .get_data_component::<pumpkin_data::data_component_impl::OminousBottleAmplifierImpl>()
        {
            self.add_effect(Effect {
                effect_type: &StatusEffect::BAD_OMEN,
                duration: 120_000,
                amplifier: ominous.amplifier.clamp(0, 4) as u8,
                ambient: false,
                show_particles: false,
                show_icon: true,
                blend: false,
            });
        }

        if let Some(stew) = item
            .get_data_component::<pumpkin_data::data_component_impl::SuspiciousStewEffectsImpl>()
        {
            for entry in stew.effects.iter() {
                if let Some(effect_type) = StatusEffect::from_minecraft_name(&entry.effect) {
                    self.add_effect(Effect {
                        effect_type,
                        duration: entry.duration,
                        amplifier: 0,
                        ambient: false,
                        show_particles: true,
                        show_icon: true,
                        blend: false,
                    });
                }
            }
        }
    }

    /// Compute the exact remainder of a detached, one-count use.
    #[must_use]
    pub fn detached_use_remainder(item: &ItemStack, creative: bool) -> ItemStack {
        Self::apply_use_remainder(item, item.clone(), creative, |_| {})
    }

    pub(crate) fn apply_use_remainder(
        consumed_template: &ItemStack,
        mut stack: ItemStack,
        is_creative: bool,
        on_extra: impl FnMut(ItemStack),
    ) -> ItemStack {
        let stack_count_before_using = stack.item_count;
        if !is_creative {
            stack.decrement(1);
        }
        match consumed_template.get_data_component::<UseRemainderImpl>() {
            Some(use_remainder) => use_remainder.convert_into_remainder(
                stack,
                stack_count_before_using,
                is_creative,
                on_extra,
            ),
            None => stack,
        }
    }

    fn play_consume_sound(&self, caller: &dyn EntityBase, item: &ItemStack) {
        let Some(consumable) = item.get_data_component::<ConsumableImpl>() else {
            return;
        };
        if self.entity.is_silent() {
            return;
        }
        let mut rng = rand::rng();
        let (volume, pitch) = if consumable.animation == ConsumeAnimation::Drink {
            (0.5, 0.9 + rng.random::<f32>() * 0.1)
        } else {
            (
                if rng.random::<bool>() { 0.5 } else { 1.0 },
                0.2f32.mul_add(rng.random::<f32>() - rng.random::<f32>(), 1.0),
            )
        };
        let world = self.entity.world.load();
        let pos = self.entity.pos.load();
        let category = caller.sound_source();
        match caller.get_mob().and_then(|mob| mob.mob_consume_sound(item)) {
            Some(sound) => world.play_sound_fine(sound, category, &pos, volume, pitch),
            None => {
                if let Some(sound_event) = &consumable.sound_event {
                    world.play_sound_event_fine(sound_event, category, &pos, volume, pitch);
                }
            }
        }
    }

    fn on_consume_food(&self, caller: &dyn EntityBase, item: &ItemStack) {
        let Some(food) = item.get_data_component::<FoodImpl>() else {
            return;
        };
        if let Some(player) = caller.get_player() {
            player
                .hunger_manager
                .eat(player, food.nutrition as u8, food.saturation);
            self.play_food_sounds(item);
        }
    }

    fn play_food_sounds(&self, item: &ItemStack) {
        let world = self.entity.world.load();
        let pos = self.entity.pos.load();
        let mut rng = rand::rng();
        if let Some(consumable) = item.get_data_component::<ConsumableImpl>()
            && let Some(sound_event) = &consumable.sound_event
        {
            world.play_sound_event_fine(
                sound_event,
                SoundCategory::Neutral,
                &pos,
                1.0,
                rng.triangle(1.0, 0.4) as f32,
            );
        }
        world.play_sound_fine(
            Sound::EntityPlayerBurp,
            SoundCategory::Players,
            &pos,
            0.5,
            rng.random_range(0.9..1.0),
        );
        world.play_bedrock_level_sound("burp", &pos, -1);
    }

    /// Applies data-driven `apply_effects` consume effects after an item completes use.
    /// Vanilla: `Consumable.onConsume` invokes every configured effect server-side.
    fn apply_consumable_effects(&self, caller: &dyn EntityBase, item: &ItemStack) {
        let Some(consumable) = item.get_data_component::<ConsumableImpl>() else {
            return;
        };
        self.apply_consume_effects_slice(caller, &consumable.effects, true);
    }

    /// Executes a slice of `ConsumeEffect`s on `self` (shared by `Consumable` and `DeathProtection`).
    fn apply_consume_effects_slice(
        &self,
        caller: &dyn EntityBase,
        effects: &[ConsumeEffect],
        consumable: bool,
    ) {
        for consume_effect in effects {
            match consume_effect {
                ConsumeEffect::ApplyEffects((effects, probability)) => {
                    if !consume_effect_probability_applies(*probability, rand::random()) {
                        continue;
                    }

                    for effect in effects.iter() {
                        let Some(effect_type) =
                            crate::entity::effect::resolve_status_effect(&effect.effect_id)
                        else {
                            continue;
                        };
                        let Ok(amplifier) = u8::try_from(effect.amplifier) else {
                            continue;
                        };

                        self.add_effect(Effect {
                            effect_type,
                            duration: effect.duration,
                            amplifier,
                            ambient: effect.ambient,
                            show_particles: effect.show_particles,
                            show_icon: effect.show_icon,
                            blend: false,
                        });
                    }
                }
                ConsumeEffect::ClearAllEffects => {
                    if consumable {
                        self.clear_effects_matching(crate::entity::effect::is_consumable_curable);
                    } else {
                        self.reset_effects_and_attributes();
                    }
                }
                ConsumeEffect::RemoveEffects(idset) => match idset {
                    pumpkin_data::data_component_impl::IDSet::IDs(ids) => {
                        for effect_type in ids.iter() {
                            self.remove_effect(effect_type);
                        }
                    }
                    pumpkin_data::data_component_impl::IDSet::Tag(tag) => {
                        if let Some(server) = self.entity.world.load().server.upgrade() {
                            for effect_type in self.active_effects_in_tag(&server, tag) {
                                self.remove_effect(effect_type);
                            }
                        }
                    }
                },
                ConsumeEffect::TeleportRandomly(diameter) => {
                    // Java Edition dismounts the consumer before random teleport attempts.
                    if let Some(vehicle) = caller.get_entity().get_vehicle() {
                        vehicle
                            .get_entity()
                            .remove_passenger_sync(caller.get_entity().entity_id);
                        if caller.get_entity().has_vehicle() {
                            continue;
                        }
                    }

                    let center = self.entity.pos.load();
                    let Some(pos) = self.find_random_teleport_target(center, *diameter) else {
                        continue;
                    };
                    let (yaw, pitch) = (self.entity.yaw.load(), self.entity.pitch.load());
                    let world = self.entity.world.load_full();
                    let Some(destination) = caller.teleport_with_cause(
                        pos,
                        Some(yaw),
                        Some(pitch),
                        world.clone(),
                        TeleportCause::ConsumableEffect,
                    ) else {
                        continue;
                    };
                    if destination != center {
                        self.entity.fall_distance.store(0.0);
                        self.reset_current_impulse_context();
                        self.publish_consume_teleport(caller, &world, center, destination);
                    }
                }
                ConsumeEffect::PlaySound(sound) => {
                    if let pumpkin_data::data_component_impl::IdOr::Id(sound) = sound {
                        self.entity.world.load().play_sound(
                            *sound,
                            SoundCategory::Neutral,
                            &self.entity.pos.load(),
                        );
                    }
                }
            }
        }
    }

    fn active_effects_in_tag(&self, server: &Server, tag: &str) -> Vec<&'static StatusEffect> {
        self.active_effect_types()
            .into_iter()
            .filter(|effect| {
                server
                    .datapack_manager
                    .status_effect_tag_contains(tag, effect)
            })
            .collect()
    }

    // Snapshot before consulting datapacks; don't hold the effects lock across that lookup.
    fn active_effect_types(&self) -> Vec<&'static StatusEffect> {
        if !self.has_active_effects() {
            return Vec::new();
        }
        self.active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    fn publish_consume_teleport(
        &self,
        caller: &dyn EntityBase,
        world: &crate::world::World,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) {
        world.send_entity_status(&self.entity, EntityStatus::Teleport, ActorEventID::None);
        world.emit_game_event("teleport", from);
        let (sound, category) = if caller.get_entity().entity_type == &EntityType::FOX {
            (Sound::EntityFoxTeleport, SoundCategory::Neutral)
        } else {
            (Sound::ItemChorusFruitTeleport, SoundCategory::Players)
        };
        world.play_sound(sound, category, &to);
    }

    /// Teleports to the first standable block at or below the target, when the spot is free.
    pub fn random_teleport(
        &self,
        caller: &dyn EntityBase,
        target: Vector3<f64>,
        show_particles: bool,
        is_invalid: impl Fn(&pumpkin_data::Block) -> bool,
    ) -> bool {
        let entity = &self.entity;
        let world = entity.world.load_full();
        let (x, z) = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clamp_to_bound(target.x, target.z);
        let block_x = x.floor() as i32;
        let block_z = z.floor() as i32;
        let min_y = world.dimension.min_y;
        let mut block_y = target.y.floor() as i32;
        let column_pos = BlockPos::new(
            block_x,
            block_y.clamp(min_y, min_y + world.dimension.height - 1),
            block_z,
        );
        if !world.is_loaded(&column_pos) {
            return false;
        }

        // Walks down to the first block an entity can stand on, keeping the fractional Y.
        let mut y = target.y;
        let ground = loop {
            if block_y <= min_y {
                return false;
            }
            block_y -= 1;
            let block = world.get_block(&BlockPos::new(block_x, block_y, block_z));
            if block.has_tag(&tag::Block::MINECRAFT_ENTITIES_CAN_TELEPORT_TO) {
                break block;
            }
            y -= 1.0;
        };
        if is_invalid(ground) {
            return false;
        }
        let bounding_box = BoundingBox::new_from_pos(x, y, z, &entity.entity_dimension.load());
        if !world.is_space_empty(bounding_box)
            || !world.no_entity_collision(Some(caller), bounding_box)
            || world.contains_any_liquid(bounding_box)
            || BlockPos::iterate(bounding_box.min_block_pos(), bounding_box.max_block_pos())
                .any(|pos| is_invalid(world.get_block(&pos)))
        {
            return false;
        }
        if caller
            .get_mob()
            .is_some_and(|mob| !mob.can_randomly_teleport_to(x, y, z))
        {
            return false;
        }

        let new_pos = Vector3::new(x, y, z);
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::entity_teleport::EntityTeleportEvent::new(
                    entity.entity_id,
                    entity.pos.load(),
                    new_pos,
                );
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return false;
            }
        }
        entity.teleport(new_pos, None, None, &world);
        if show_particles {
            world.send_entity_status(entity, EntityStatus::Teleport, ActorEventID::None);
        }
        if let Some(mob) = caller.get_mob() {
            mob.get_mob_entity().steered().navigator().stop();
        }
        true
    }

    fn find_random_teleport_target(
        &self,
        center: Vector3<f64>,
        diameter: f32,
    ) -> Option<Vector3<f64>> {
        let world = self.entity.world.load();
        let bottom_y = world.get_bottom_y();
        let top_y = world.get_top_y();
        let dimensions = self.entity.entity_dimension.load();
        let mut rng = rand::rng();

        'attempts: for _ in 0..Self::RANDOM_TELEPORT_ATTEMPTS {
            let target_x = random_teleport_coordinate(center.x, diameter, rng.random());
            let target_z = random_teleport_coordinate(center.z, diameter, rng.random());
            let sampled_y = random_teleport_coordinate(center.y, diameter, rng.random())
                .clamp(f64::from(bottom_y + 1), f64::from(top_y));
            let mut block_y = sampled_y.floor() as i32;
            let block_x = target_x.floor() as i32;
            let block_z = target_z.floor() as i32;

            loop {
                if block_y <= bottom_y {
                    continue 'attempts;
                }

                let below = BlockPos::new(block_x, block_y - 1, block_z);
                let Some(below_state) = world.get_block_state_if_loaded(&below) else {
                    continue 'attempts;
                };
                if below_state.is_solid() {
                    break;
                }
                block_y -= 1;
            }

            let target = Vector3::new(target_x, f64::from(block_y), target_z);
            let bounding_box = BoundingBox::new_from_pos(target.x, target.y, target.z, &dimensions);

            for block_pos in
                BlockPos::iterate(bounding_box.min_block_pos(), bounding_box.max_block_pos())
            {
                if world.get_block_state_if_loaded(&block_pos).is_none()
                    || world.get_fluid(&block_pos).id != Fluid::EMPTY.id
                {
                    continue 'attempts;
                }
            }

            if world.is_space_empty(bounding_box) {
                return Some(target);
            }
        }

        None
    }

    /// Mirrors vanilla `LivingEntity.getVisibilityPercent`.
    #[must_use]
    pub fn visibility_percent(&self, targeting_entity_type: Option<&'static EntityType>) -> f64 {
        use pumpkin_data::data_component_impl::{IDSet, MobVisibilityImpl};

        let mut percent = 1.0;
        if self.entity.is_sneaking() {
            percent *= 0.8;
        }
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .entity
            .invisible
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let worn = [
                EquipmentSlot::HEAD,
                EquipmentSlot::CHEST,
                EquipmentSlot::LEGS,
                EquipmentSlot::FEET,
            ]
            .iter()
            .filter(|slot| !equipment.get(slot).is_empty())
            .count();
            // Clamped in f32 like vanilla's `0.1F`.
            let cover = (worn as f32 / 4.0).max(0.1);
            percent *= 0.7 * f64::from(cover);
        }
        if let Some(target_type) = targeting_entity_type {
            for slot in [
                EquipmentSlot::MAIN_HAND,
                EquipmentSlot::OFF_HAND,
                EquipmentSlot::FEET,
                EquipmentSlot::LEGS,
                EquipmentSlot::CHEST,
                EquipmentSlot::HEAD,
                EquipmentSlot::BODY,
                EquipmentSlot::SADDLE,
            ] {
                let stack = equipment.get(&slot);
                if let Some(mob_visibility) = stack.get_data_component::<MobVisibilityImpl>()
                    && let Some(equippable) = stack.get_data_component::<EquippableImpl>()
                    && *equippable.slot == slot
                {
                    let matches_target = match &mob_visibility.targeting_entity_types {
                        IDSet::Tag(tag) => target_type.is_tagged_with(tag).unwrap_or(false),
                        IDSet::IDs(ids) => ids.iter().any(|id| id.id == target_type.id),
                    };
                    if matches_target {
                        percent *= f64::from(mob_visibility.visibility);
                    }
                }
            }
        }
        percent.clamp(0.0, 10.0)
    }
}

fn random_teleport_coordinate(center: f64, diameter: f32, random: f64) -> f64 {
    center + (random - 0.5) * f64::from(diameter)
}

pub(crate) fn attributes_by_id(id: u8) -> Option<&'static Attributes> {
    Attributes::ALL.iter().find(|attr| attr.id == id)
}

fn push_unique_attribute(touched: &mut Vec<Attributes>, attr: &Attributes) {
    if !touched.iter().any(|existing| existing.id == attr.id) {
        touched.push(attr.clone());
    }
}

pub(crate) const fn attribute_modifier_slot_matches(
    modifier_slot: &AttributeModifierSlot,
    equipment_slot: &EquipmentSlot,
) -> bool {
    match modifier_slot {
        AttributeModifierSlot::Any => true,
        AttributeModifierSlot::MainHand => matches!(equipment_slot, EquipmentSlot::MainHand(_)),
        AttributeModifierSlot::OffHand => matches!(equipment_slot, EquipmentSlot::OffHand(_)),
        AttributeModifierSlot::Hand => {
            matches!(
                equipment_slot,
                EquipmentSlot::MainHand(_) | EquipmentSlot::OffHand(_)
            )
        }
        AttributeModifierSlot::Feet => matches!(equipment_slot, EquipmentSlot::Feet(_)),
        AttributeModifierSlot::Legs => matches!(equipment_slot, EquipmentSlot::Legs(_)),
        AttributeModifierSlot::Chest => matches!(equipment_slot, EquipmentSlot::Chest(_)),
        AttributeModifierSlot::Head => matches!(equipment_slot, EquipmentSlot::Head(_)),
        AttributeModifierSlot::Armor => matches!(
            equipment_slot,
            EquipmentSlot::Feet(_)
                | EquipmentSlot::Legs(_)
                | EquipmentSlot::Chest(_)
                | EquipmentSlot::Head(_)
                | EquipmentSlot::Body(_)
        ),
        AttributeModifierSlot::Body => matches!(equipment_slot, EquipmentSlot::Body(_)),
        AttributeModifierSlot::Saddle => matches!(equipment_slot, EquipmentSlot::Saddle(_)),
    }
}

pub const INFINITE_DURATION: i32 = -1;
const EFFECT_RESEND_INTERVAL: i32 = 600;

struct MergedEffect {
    active: Effect,
    changed: bool,
    added: bool,
}

const fn is_shorter_duration_than(effect: &Effect, other: &Effect) -> bool {
    effect.duration != INFINITE_DURATION
        && (effect.duration < other.duration || other.duration == INFINITE_DURATION)
}

/// `chain` holds the active effect followed by its hidden effects.
fn update_effect(chain: &mut Vec<Effect>, index: usize, take_over: &Effect) -> bool {
    let mut changed = false;
    if take_over.amplifier > chain[index].amplifier {
        if is_shorter_duration_than(take_over, &chain[index]) {
            let hidden = chain[index].clone();
            chain.insert(index + 1, hidden);
        }
        chain[index].amplifier = take_over.amplifier;
        chain[index].duration = take_over.duration;
        changed = true;
    } else if is_shorter_duration_than(&chain[index], take_over) {
        if take_over.amplifier == chain[index].amplifier {
            chain[index].duration = take_over.duration;
            changed = true;
        } else if index + 1 == chain.len() {
            chain.push(take_over.clone());
        } else {
            update_effect(chain, index + 1, take_over);
        }
    }

    let effect = &mut chain[index];
    if (!take_over.ambient && effect.ambient) || changed {
        effect.ambient = take_over.ambient;
        changed = true;
    }
    if take_over.show_particles != effect.show_particles {
        effect.show_particles = take_over.show_particles;
        changed = true;
    }
    if take_over.show_icon != effect.show_icon {
        effect.show_icon = take_over.show_icon;
        changed = true;
    }
    changed
}

/// Vanilla `MobEffectInstance.endsWithin`.
#[must_use]
pub(crate) const fn ends_within(duration: i32, ticks: i32) -> bool {
    duration != INFINITE_DURATION && duration <= ticks
}

const fn has_remaining_duration(effect: &Effect) -> bool {
    effect.duration == INFINITE_DURATION || effect.duration > 0
}

const fn tick_down_duration(effect: &mut Effect) {
    if effect.duration > 0 {
        effect.duration -= 1;
    }
}

/// Mirrors vanilla's strict `random < probability` consume-effect gate.
const fn consume_effect_probability_applies(probability: f32, random: f32) -> bool {
    random < probability
}

/// Both airborne and landing moves use the same float-rounded actual downward delta.
/// A protected landing retains the old completed distance, rather than manufacturing a
/// new landing callback or advancement from the protected final segment.
fn fall_distance_after_move(accumulated: f64, height_difference: f64, protected: bool) -> f64 {
    if height_difference < 0.0 && !protected {
        accumulated - f64::from(height_difference as f32)
    } else {
        accumulated
    }
}

/// The shadow stack is only a default-component view, never an inventory item or packet.
const fn completed_hand_potion_source(
    expected: &ItemStack,
    use_registered: bool,
) -> std::borrow::Cow<'_, ItemStack> {
    if use_registered {
        std::borrow::Cow::Owned(ItemStack::static_new_java(1, expected.item))
    } else {
        std::borrow::Cow::Borrowed(expected)
    }
}

pub(crate) fn prevents_armor_change(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<EnchantmentsImpl>()
        .is_some_and(|enchantments| {
            enchantments
                .enchantment
                .iter()
                .any(|(enchantment, level)| *level > 0 && enchantment.effects.prevent_armor_change)
        })
}

pub(crate) fn prevents_equipment_drop(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<EnchantmentsImpl>()
        .is_some_and(|enchantments| {
            enchantments.enchantment.iter().any(|(enchantment, level)| {
                *level > 0 && enchantment.effects.prevent_equipment_drop
            })
        })
}

#[must_use]
pub fn source_weapon_item(source: Option<&dyn EntityBase>) -> Option<ItemStack> {
    let source = source?;
    if let Some(arrow) = source
        .cast_any()
        .downcast_ref::<crate::entity::projectile::arrow::ArrowEntity>()
    {
        return arrow.get_weapon_item();
    }
    if let Some(trident) = source
        .cast_any()
        .downcast_ref::<crate::entity::projectile::trident::TridentEntity>()
    {
        return Some(
            trident
                .item_stack
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        );
    }
    if let Some(snowball) = source
        .cast_any()
        .downcast_ref::<crate::entity::projectile::snowball::SnowballEntity>()
    {
        return Some(snowball.item());
    }
    if let Some(ice_ball) = source
        .cast_any()
        .downcast_ref::<crate::entity::projectile::ice_ball::IceBallEntity>()
    {
        return Some(ice_ball.item());
    }
    source
        .get_living_entity()
        .map(|living| living.weapon_item(source))
}

#[cfg(test)]
mod hand_rest_reset_tests {
    use super::{CustomStatistic, Hand, NbtCompound};
    use crate::entity::EntityBase;
    use crate::entity::ai::test_support::{java_sound_recipient, server};
    use crate::entity::player::statistics::Statistics;
    use crate::item::registry::ItemRegistry;
    use pumpkin_data::{dimension::Dimension, item::Item, item_stack::ItemStack};
    use pumpkin_inventory::Inventory;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rest_reset_requires_committed_native_player_hand_finish()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "RestFinish")?;
        let (other, _other_peer) = java_sound_recipient(&server, &world, "RestControl")?;
        let living = &player.living_entity;
        let drink = ItemStack::new(1, &Item::HONEY_BOTTLE);
        let not_drink = ItemStack::new(1, &Item::STONE);

        assert_eq!(player.get_custom_stat(CustomStatistic::TimeSinceRest), 0);
        assert!(!ItemRegistry::reset_time_since_rest_at_hand_finish(
            drink.item.id
        ));
        player.set_custom_stat(CustomStatistic::TimeSinceRest, 600);
        player.set_custom_stat(CustomStatistic::PlayTime, 900);
        other.set_custom_stat(CustomStatistic::TimeSinceRest, 700);

        player.inventory.set_stack(0, drink.clone());
        living.set_active_hand(Hand::Right, drink.clone(), 40);
        for _ in 0..16 {
            living.tick_active_item_stack(player.as_ref(), |_| true);
        }
        living.clear_active_hand();
        for _ in 0..40 {
            living.tick_active_item_stack(player.as_ref(), |_| true);
        }
        assert_eq!(player.get_custom_stat(CustomStatistic::TimeSinceRest), 600);
        assert_eq!(player.inventory.get_stack(0).item, &Item::HONEY_BOTTLE);

        player.inventory.set_stack(0, not_drink.clone());
        living.finish_active_consumable(player.as_ref(), Hand::Right, &drink, true);
        living.finish_active_consumable(player.as_ref(), Hand::Right, &not_drink, true);
        assert_eq!(player.get_custom_stat(CustomStatistic::TimeSinceRest), 600);
        assert_eq!(player.inventory.get_stack(0).item, &Item::STONE);

        player.inventory.set_stack(0, drink.clone());
        living.set_active_hand(Hand::Right, drink.clone(), 40);
        for _ in 0..40 {
            living.tick_active_item_stack(
                player.as_ref(),
                ItemRegistry::reset_time_since_rest_at_hand_finish,
            );
        }
        assert_eq!(player.inventory.get_stack(0).item, &Item::GLASS_BOTTLE);
        assert_eq!(player.get_custom_stat(CustomStatistic::TimeSinceRest), 600);

        // Exercise the exact same private native timer/finish with a selected policy.
        // The actual vanilla registration above is the default-off control.
        player.inventory.set_stack(0, drink.clone());
        living.set_active_hand(Hand::Right, drink, 40);
        for _ in 0..39 {
            living.tick_active_item_stack(player.as_ref(), |_| true);
        }
        assert_eq!(player.inventory.get_stack(0).item, &Item::HONEY_BOTTLE);
        assert_eq!(player.get_custom_stat(CustomStatistic::TimeSinceRest), 600);
        living.tick_active_item_stack(player.as_ref(), |_| true);
        assert_eq!(player.inventory.get_stack(0).item, &Item::GLASS_BOTTLE);
        assert_eq!(player.get_custom_stat(CustomStatistic::TimeSinceRest), 0);
        assert_eq!(player.get_custom_stat(CustomStatistic::PlayTime), 900);
        assert_eq!(other.get_custom_stat(CustomStatistic::TimeSinceRest), 700);

        let mut saved = NbtCompound::new();
        player.write_custom_nbt(&mut saved);
        let mut restored = Statistics::default();
        restored.read_nbt(&saved);
        assert_eq!(
            restored.get(
                super::StatisticCategory::Custom,
                CustomStatistic::TimeSinceRest as i32,
            ),
            0
        );
        assert_eq!(
            restored.get(
                super::StatisticCategory::Custom,
                CustomStatistic::PlayTime as i32,
            ),
            900
        );
        assert_eq!(
            saved
                .get_compound("Statistics")
                .and_then(|stats| stats.get_int("8:4")),
            Some(0)
        );
        Ok(())
    }
}

#[cfg(test)]
mod equipment_enchantment_tests {
    use pumpkin_data::{
        Enchantment, attributes::Attributes, data_component_impl::EquipmentSlot,
        dimension::Dimension, item::Item, item_stack::ItemStack,
    };

    use crate::enchantment::EnchantmentHelper;
    use crate::entity::EntityBase;
    use crate::entity::ai::test_support::{java_sound_recipient, server};
    use pumpkin_inventory::Inventory;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_preview_tracks_activation_and_snowballs_without_wear() -> TestResult {
        use super::{DamageType, Hand, Ordering};
        use crate::entity::{Entity, projectile::snowball::SnowballEntity};
        use pumpkin_data::entity::EntityType;

        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "ShieldPreview")?;
        let living = &player.living_entity;
        let shield = ItemStack::new(1, &Item::SHIELD);
        player.inventory.set_stack(0, shield.clone());
        living.set_active_hand(Hand::Right, shield, 100);
        let snowball = SnowballEntity::new(Entity::new(
            world.clone(),
            player.position(),
            &EntityType::SNOWBALL,
        ));
        let preview = |amount, source: Option<&dyn EntityBase>| {
            living.would_block_damage(player.as_ref(), &DamageType::THROWN, amount, None, source)
        };
        assert!(!preview(6.0, Some(&snowball)));
        living.item_use_time.store(80, Ordering::Relaxed);
        assert!(preview(6.0, Some(&snowball)));
        assert!(!preview(0.0, Some(player.as_ref())));
        assert!(preview(0.0, Some(&snowball)));
        assert_eq!(player.inventory.get_stack(0).get_damage(), 0);
        assert_eq!(
            living.apply_item_blocking(
                player.as_ref(),
                &world,
                &DamageType::THROWN,
                0.0,
                None,
                (Some(&snowball), None),
            ),
            Some(0.0)
        );
        assert_eq!(player.inventory.get_stack(0).get_damage(), 0);
        player.inventory.set_stack(0, ItemStack::EMPTY.clone());
        assert!(!preview(6.0, Some(&snowball)));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unreported_armor_change_updates_enchantment_effects() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "EquipmentSwapTest")?;
        let living = &player.living_entity;
        let slot = player
            .inventory
            .equipment_slot_index(&EquipmentSlot::CHEST)
            .ok_or("no chest slot")?;

        let mut chestplate = ItemStack::new(1, &Item::DIAMOND_CHESTPLATE);
        chestplate.enchant(&Enchantment::FIRE_PROTECTION, 4);
        player.inventory.set_stack(slot, chestplate);
        living.report_equipment_changes(&player);
        assert!(living.get_attribute_value(&Attributes::BURNING_TIME) < 0.5);

        player.set_on_fire_for_ticks(300);
        assert_eq!(
            player
                .get_entity()
                .fire_ticks
                .load(std::sync::atomic::Ordering::Relaxed),
            120
        );

        let mut broken = player.inventory.get_stack(slot);
        broken.set_damage(broken.get_max_damage().ok_or("missing durability")?);
        player.inventory.set_stack(slot, broken);
        living.report_equipment_changes(&player);
        assert!((living.get_attribute_value(&Attributes::BURNING_TIME) - 1.0).abs() < 1.0e-6);

        player.inventory.set_stack(slot, ItemStack::EMPTY.clone());
        living.report_equipment_changes(&player);
        assert!((living.get_attribute_value(&Attributes::BURNING_TIME) - 1.0).abs() < 1.0e-6);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mending_skips_damaged_unbreakable_items() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "MendingTest")?;
        let mut sword = ItemStack::new(1, &Item::IRON_SWORD);
        sword.enchant(&Enchantment::MENDING, 1);
        sword.set_damage(4);
        sword.set_data_component(pumpkin_data::data_component_impl::UnbreakableImpl);
        player.inventory.set_stack(0, sword);
        assert_eq!(player.apply_mending_from_xp(2), 2);
        assert_eq!(player.inventory.get_stack(0).get_damage(), 4);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sprint_knockback_stops_sprinting() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "SprintTest")?;
        let target = crate::entity::r#type::from_type(
            &pumpkin_data::entity::EntityType::COW,
            player.position(),
            &world,
            uuid::Uuid::new_v4(),
        );
        player
            .last_attacked_ticks
            .store(40, std::sync::atomic::Ordering::Relaxed);
        player.set_sprinting(true);
        player.attack(&target);
        assert!(!player.get_entity().is_sprinting());
        Ok(())
    }

    #[test]
    fn punch_does_not_add_melee_knockback() {
        let mut bow = ItemStack::new(1, &Item::BOW);
        bow.enchant(&Enchantment::PUNCH, 2);
        assert_eq!(EnchantmentHelper::modify_melee_knockback(&bow, 0.0), 0.0);
        assert!(EnchantmentHelper::modify_knockback(&bow, 0.0) > 0.0);
    }
}

#[cfg(test)]
mod completed_hand_potion_tests {
    use super::completed_hand_potion_source;
    use pumpkin_data::{
        data_component_impl::PotionContentsImpl, item::Item, item_stack::ItemStack,
    };

    #[test]
    fn fixed_source_reads_defaults_without_rewriting_the_submitted_stack() {
        let mut submitted = ItemStack::new(1, &Item::POTION);
        let baseline = submitted
            .get_data_component::<PotionContentsImpl>()
            .cloned();
        let override_ = PotionContentsImpl {
            potion_id: Some(i32::from(pumpkin_data::potion::Potion::POISON.id)),
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: Some("caller-supplied".into()),
        };
        submitted.set_data_component(override_.clone());
        let fixed = completed_hand_potion_source(&submitted, true);
        assert_eq!(
            fixed.get_data_component::<PotionContentsImpl>(),
            baseline.as_ref()
        );
        assert_eq!(
            submitted.get_data_component::<PotionContentsImpl>(),
            Some(&override_)
        );
        let ordinary = completed_hand_potion_source(&submitted, false);
        assert!(std::ptr::eq(ordinary.as_ref(), &raw const submitted));
        assert_eq!(
            ordinary.get_data_component::<PotionContentsImpl>(),
            Some(&override_)
        );
        let has_poison = |source: &ItemStack| {
            crate::item::potion::PotionContents::read_potion_effects(source)
                .iter()
                .any(|(effect, ..)| effect.id == pumpkin_data::effect::StatusEffect::POISON.id)
        };
        assert!(has_poison(&ordinary));
        assert!(!has_poison(&fixed));
    }
}

#[cfg(test)]
mod fall_distance_tests {
    use super::fall_distance_after_move;

    #[test]
    fn final_downward_segment_counts_in_a_ten_block_fall() {
        // Reproduction: the last airborne sample was y=150.33293275542408,
        // followed by an on-ground sample at y=150.
        let airborne_y = 150.332_932_755_424_08f64;
        let accumulated = 160.0 - airborne_y;
        let landed = fall_distance_after_move(accumulated, 150.0 - airborne_y, false);
        assert!((landed - 10.0).abs() < 1.0e-6);
        assert!(((accumulated + 1.0e-6 - 3.0).floor() - 6.0).abs() < f64::EPSILON);
        assert!(((landed + 1.0e-6 - 3.0).floor() - 7.0).abs() < f64::EPSILON);
    }

    #[test]
    fn only_downward_movement_accumulates_and_rounds_like_airborne_motion() {
        assert_eq!(
            fall_distance_after_move(0.0, -0.25, false).to_bits(),
            0.25f64.to_bits()
        );
        for delta in [0.0, 0.5, f64::NAN] {
            assert_eq!(
                fall_distance_after_move(2.0, delta, false).to_bits(),
                2.0f64.to_bits()
            );
        }
        let dy = -0.332_932_755_424_08f64;
        assert_eq!(
            fall_distance_after_move(3.0, dy, false).to_bits(),
            (3.0 - f64::from(dy as f32)).to_bits()
        );
    }

    #[test]
    fn protected_landing_does_not_add_a_segment_or_manufacture_a_positive_distance() {
        for accumulated in [0.0f64, 8.5] {
            assert_eq!(
                fall_distance_after_move(accumulated, -0.25, true).to_bits(),
                accumulated.to_bits()
            );
        }
    }
}

#[cfg(test)]
mod equipment_drop_actor_tests {
    use super::*;
    use crate::net::ClientPlatform;
    use std::cell::Cell;

    #[test]
    fn absent_and_native_simulated_clients_are_distinct_actor_kinds() {
        assert_eq!(
            equipment_drop_actor_kind(None),
            EquipmentDropActorKind::NonPlayer
        );
        for persistent in [false, true] {
            let client = ClientPlatform::simulated_player(persistent);
            assert_eq!(
                equipment_drop_actor_kind(Some(&client)),
                EquipmentDropActorKind::SimulatedPlayer
            );
        }
    }

    #[test]
    fn existing_override_and_vanilla_items_do_not_consult_new_chance() {
        for decision in [false, true] {
            assert_eq!(
                resolve_equipment_drop_decision(
                    true,
                    || Some(decision),
                    || panic!("actor chance after explicit override"),
                    || panic!("legacy chance after explicit override"),
                    || panic!("random draw after explicit override"),
                ),
                Some(decision)
            );
        }
        assert_eq!(
            resolve_equipment_drop_decision(
                false,
                || None,
                || panic!("actor chance on vanilla item"),
                || panic!("legacy chance on vanilla item"),
                || panic!("random draw on vanilla item"),
            ),
            None
        );
    }

    #[test]
    fn actor_chance_precedes_legacy_and_fallback_draws_once() {
        let draws = Cell::new(0);
        for (chance, expected) in [(0.0, false), (1.0, true)] {
            assert_eq!(
                resolve_equipment_drop_decision(
                    true,
                    || None,
                    || Some(chance),
                    || panic!("legacy chance after actor decision"),
                    || {
                        draws.set(draws.get() + 1);
                        0.5
                    },
                ),
                Some(expected)
            );
        }
        assert_eq!(draws.get(), 2);
        assert_eq!(
            resolve_equipment_drop_decision(
                true,
                || None,
                || None,
                || Some(0.75),
                || {
                    draws.set(draws.get() + 1);
                    0.5
                },
            ),
            Some(true)
        );
        assert_eq!(draws.get(), 3);
        assert_eq!(
            resolve_equipment_drop_decision(
                true,
                || None,
                || None,
                || None,
                || { panic!("random draw without a chance rule") }
            ),
            None
        );
    }
}
