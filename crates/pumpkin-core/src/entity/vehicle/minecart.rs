mod behavior;
mod chest;
pub mod command_block;
pub(crate) mod container;
mod furnace;
mod hopper;
pub mod mounted;
mod new_behavior;
mod old_behavior;
mod rideable;
mod spawner;
mod tnt;

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{BlockDirection, BlockStateId, HorizontalFacingExt, tracked_data};
use pumpkin_inventory::Inventory;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::MinecartStep;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::block::BlockStateCodec;
use rand::RngExt;
use uuid::Uuid;

use crate::entity::projectile::abstract_arrow::is_abstract_arrow;
use crate::entity::vehicle::vehicle::{VehicleEntity, creative_attacker};
use crate::entity::velocity_transfer::{self, CartClass, ExchangeRule, Motion};
use crate::entity::{Entity, EntityBase, MoverType, living::LivingEntity, player::Player};
use crate::server::Server;
use crate::world::World;
use behavior::MinecartBehavior;
pub use behavior::{
    NativeRailAxis, NativeRailHooks, NativeRailPass, install_native_rail_hooks,
    registered_rail_axis,
};
use chest::ChestMinecart;
use command_block::CommandBlockMinecart;
use container::MinecartInventory;
use furnace::FurnaceMinecart;
use hopper::HopperMinecart;
use new_behavior::Snap;
use rideable::RideableMinecart;
use spawner::SpawnerMinecart;
use tnt::TntMinecart;

/// Rail top above the block floor.
pub(crate) const RAIL_HEIGHT: f64 = 0.0625;
/// Vanilla `AbstractMinecart.WATER_SLOWDOWN_FACTOR`.
const WATER_SLOWDOWN_FACTOR: f64 = 0.95f32 as f64;
const LOWERED_PASSENGER_ATTACHMENT: Vector3<f64> = Vector3::new(0.0, 0.0, 0.0);
const IN_WATER_GRAVITY: f64 = 0.005;
const DEFAULT_DISPLAY_OFFSET: i32 = 6;
const HOPPER_DISPLAY_OFFSET: i32 = 1;

/// Behavior supplied by a host for additional variants of existing minecart entities.
pub struct NativeMinecartHooks {
    /// Return true if this variant handled the activator rail.
    pub activate: fn(&AbstractMinecart, bool) -> bool,
    /// An explicit zero overrides container minecart output.
    pub detector_output: fn(&AbstractMinecart) -> Option<u8>,
    /// Replace the vehicle's item and optionally return a second stack.
    pub drop_items: fn(&AbstractMinecart, &DamageType, &mut ItemStack) -> Option<ItemStack>,
}

static NATIVE_MINECART_HOOKS: OnceLock<NativeMinecartHooks> = OnceLock::new();

/// Install the host's native minecart behavior once during startup.
pub fn install_native_minecart_hooks(hooks: NativeMinecartHooks) -> bool {
    NATIVE_MINECART_HOOKS.set(hooks).is_ok()
}

/// Narrow server hook before an otherwise admitted ordinary rideable cart is removed by damage.
pub type NativeCartPreDestroy = fn(&AbstractMinecart) -> bool;
static NATIVE_CART_PRE_DESTROY: OnceLock<NativeCartPreDestroy> = OnceLock::new();

/// Install the optional marked-cart release handler at host startup.
pub fn install_native_cart_pre_destroy(hook: NativeCartPreDestroy) -> bool {
    NATIVE_CART_PRE_DESTROY.set(hook).is_ok()
}

/// Every `AbstractMinecart` subclass.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MinecartType {
    Rideable,
    Chest,
    CommandBlock,
    Furnace,
    Hopper,
    Spawner,
    Tnt,
}

impl MinecartType {
    pub const ALL: [Self; 7] = [
        Self::Rideable,
        Self::Chest,
        Self::CommandBlock,
        Self::Furnace,
        Self::Hopper,
        Self::Spawner,
        Self::Tnt,
    ];

    #[must_use]
    pub const fn entity_type(self) -> &'static EntityType {
        match self {
            Self::Rideable => &EntityType::MINECART,
            Self::Chest => &EntityType::CHEST_MINECART,
            Self::CommandBlock => &EntityType::COMMAND_BLOCK_MINECART,
            Self::Furnace => &EntityType::FURNACE_MINECART,
            Self::Hopper => &EntityType::HOPPER_MINECART,
            Self::Spawner => &EntityType::SPAWNER_MINECART,
            Self::Tnt => &EntityType::TNT_MINECART,
        }
    }

    #[must_use]
    pub fn of(entity_type: &EntityType) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.entity_type().id == entity_type.id)
    }

    /// The item that places this cart, `None` for the spawner cart, which has no item
    /// (MC-163800).
    #[must_use]
    pub const fn item(self) -> Option<&'static Item> {
        match self {
            Self::Rideable => Some(&Item::MINECART),
            Self::Chest => Some(&Item::CHEST_MINECART),
            Self::CommandBlock => Some(&Item::COMMAND_BLOCK_MINECART),
            Self::Furnace => Some(&Item::FURNACE_MINECART),
            Self::Hopper => Some(&Item::HOPPER_MINECART),
            Self::Tnt => Some(&Item::TNT_MINECART),
            Self::Spawner => None,
        }
    }

    /// Vanilla `MinecartItem.type`: the cart an item places.
    #[must_use]
    pub fn from_item(item: &Item) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.item().is_some_and(|placed| placed.id == item.id))
    }

    /// Vanilla `getDropItem`.
    #[must_use]
    pub const fn drop_item(self) -> &'static Item {
        match self {
            Self::Chest => &Item::CHEST_MINECART,
            Self::Furnace => &Item::FURNACE_MINECART,
            Self::Hopper => &Item::HOPPER_MINECART,
            Self::Tnt => &Item::TNT_MINECART,
            Self::Rideable | Self::CommandBlock | Self::Spawner => &Item::MINECART,
        }
    }

    /// Vanilla `isFurnace`, as the class used by `pushOtherMinecart`.
    const fn cart_class(self) -> CartClass {
        match self {
            Self::Furnace => CartClass::Furnace,
            _ => CartClass::Plain,
        }
    }

    /// Vanilla `getDefaultDisplayOffset`.
    const fn default_display_offset(self) -> i32 {
        match self {
            Self::Hopper => HOPPER_DISPLAY_OFFSET,
            _ => DEFAULT_DISPLAY_OFFSET,
        }
    }
}

/// Vanilla `instanceof AbstractMinecart`.
#[must_use]
pub fn is_minecart(entity_type: &EntityType) -> bool {
    MinecartType::of(entity_type).is_some()
}

/// Subclass state.
enum MinecartKind {
    Rideable(RideableMinecart),
    Chest(ChestMinecart),
    CommandBlock(Box<CommandBlockMinecart>),
    Furnace(FurnaceMinecart),
    Hopper(HopperMinecart),
    Spawner(Box<SpawnerMinecart>),
    Tnt(TntMinecart),
}

impl MinecartKind {
    fn new(kind: MinecartType) -> Self {
        match kind {
            MinecartType::Rideable => Self::Rideable(RideableMinecart),
            MinecartType::Chest => Self::Chest(ChestMinecart::new()),
            MinecartType::CommandBlock => Self::CommandBlock(Box::new(CommandBlockMinecart::new())),
            MinecartType::Furnace => Self::Furnace(FurnaceMinecart::new()),
            MinecartType::Hopper => Self::Hopper(HopperMinecart::new()),
            MinecartType::Spawner => Self::Spawner(Box::new(SpawnerMinecart::new())),
            MinecartType::Tnt => Self::Tnt(TntMinecart::new()),
        }
    }

    const fn minecart_type(&self) -> MinecartType {
        match self {
            Self::Rideable(_) => MinecartType::Rideable,
            Self::Chest(_) => MinecartType::Chest,
            Self::CommandBlock(_) => MinecartType::CommandBlock,
            Self::Furnace(_) => MinecartType::Furnace,
            Self::Hopper(_) => MinecartType::Hopper,
            Self::Spawner(_) => MinecartType::Spawner,
            Self::Tnt(_) => MinecartType::Tnt,
        }
    }

    const fn container(&self) -> Option<&Arc<MinecartInventory>> {
        match self {
            Self::Chest(minecart) => Some(minecart.inventory()),
            Self::Hopper(minecart) => Some(minecart.inventory()),
            _ => None,
        }
    }
}

/// Vanilla `AbstractMinecart`: state shared by the minecart family, the subclass lives in
/// `kind`, the movement in `behavior`.
pub struct AbstractMinecart {
    pub vehicle: VehicleEntity,
    kind: MinecartKind,
    behavior: MinecartBehavior,
    on_rails: AtomicBool,
    flipped: AtomicBool,
    custom_display_block: AtomicCell<Option<BlockStateId>>,
    display_offset: AtomicI32,
}

impl AbstractMinecart {
    #[must_use]
    pub fn new(world: Arc<World>, position: Vector3<f64>, kind: MinecartType) -> Self {
        Self::from_uuid(Uuid::new_v4(), world, position, kind)
    }

    #[must_use]
    pub fn from_uuid(
        uuid: Uuid,
        world: Arc<World>,
        position: Vector3<f64>,
        kind: MinecartType,
    ) -> Self {
        let behavior = MinecartBehavior::for_world(&world);
        let mut entity = Entity::from_uuid(uuid, world, position, kind.entity_type());
        entity.blocks_building = true;
        Self {
            vehicle: VehicleEntity::new(entity),
            kind: MinecartKind::new(kind),
            behavior,
            on_rails: AtomicBool::new(false),
            flipped: AtomicBool::new(false),
            custom_display_block: AtomicCell::new(None),
            display_offset: AtomicI32::new(kind.default_display_offset()),
        }
    }

    /// Vanilla `AbstractMinecart.createMinecart`: a placed or dispensed cart, which takes the
    /// stack's name and data first and is then snapped onto the rail by the experimental
    /// movement.
    #[must_use]
    pub fn create(
        world: Arc<World>,
        position: Vector3<f64>,
        kind: MinecartType,
        stack: &ItemStack,
        player: Option<&Player>,
    ) -> Self {
        let minecart = Self::new(world, position, kind);
        crate::item::items::spawn_egg::apply_entity_variant(stack, &minecart, player);
        if let Some(behavior) = minecart.behavior.new_behavior() {
            let (pos, rail) = minecart.current_rail(&minecart.vehicle.entity.world.load());
            minecart.adjust_to_rails(behavior, pos, rail, Snap::Instant);
        }
        minecart
    }

    /// Vanilla `useExperimentalMovement`.
    #[must_use]
    pub const fn uses_experimental_movement(&self) -> bool {
        self.behavior.new_behavior().is_some()
    }

    #[must_use]
    pub const fn minecart_type(&self) -> MinecartType {
        self.kind.minecart_type()
    }

    #[must_use]
    pub fn command_block(&self) -> Option<&CommandBlockMinecart> {
        match &self.kind {
            MinecartKind::CommandBlock(minecart) => Some(minecart.as_ref()),
            _ => None,
        }
    }

    const fn container(&self) -> Option<&Arc<MinecartInventory>> {
        self.kind.container()
    }

    /// Only a chest cart with a deferred, unexposed loot source may be claimed.
    pub fn deferred_private_source(&self) -> Option<(String, i64)> {
        if self.minecart_type() != MinecartType::Chest {
            return None;
        }
        self.container()?.deferred_source()
    }

    pub fn reserve_private_source(&self, expected: &(String, i64), owner: &str) -> bool {
        self.minecart_type() == MinecartType::Chest
            && self
                .container()
                .is_some_and(|inventory| inventory.reserve_private(expected, owner))
    }

    pub fn private_source(&self) -> Option<(String, String, i64)> {
        self.container()?.private_source()
    }

    /// Vanilla `unpackChestVehicleLootTable`, which every item read runs first.
    fn unpack_container_loot(&self, container: &Arc<MinecartInventory>) {
        if container.has_loot_table() {
            let world = self.vehicle.entity.world.load();
            container.unpack_loot(&crate::world::loot::LootContextParameters {
                world: Some(&world),
                position: Some(self.vehicle.entity.pos.load()),
                ..Default::default()
            });
        }
    }

    /// Vanilla `getRedstoneSignalFromContainer` of a container cart, `None` for other carts.
    #[must_use]
    pub fn container_signal(&self) -> Option<u8> {
        let container = self.container()?;
        if !container.claim_vanilla() {
            return Some(0);
        }
        self.unpack_container_loot(container);
        Some(u8::try_from(container.redstone_signal()).unwrap_or(u8::MAX))
    }

    /// Vanilla `MinecartBehavior.getMaxSpeed`.
    fn behavior_max_speed(&self) -> f64 {
        let entity = &self.vehicle.entity;
        let in_water = entity.is_in_water();
        match self.behavior {
            MinecartBehavior::Old if in_water => old_behavior::MAX_SPEED_IN_WATER,
            MinecartBehavior::Old => old_behavior::MAX_SPEED,
            MinecartBehavior::New(_) => {
                let blocks_per_second = entity
                    .world
                    .load()
                    .level_info
                    .load()
                    .game_rules
                    .max_minecart_speed as f64;
                blocks_per_second * if in_water { 0.5 } else { 1.0 } / 20.0
            }
        }
    }

    /// Vanilla `AbstractMinecart.getMaxSpeed` and the furnace override.
    fn max_speed(&self) -> f64 {
        let speed = self.behavior_max_speed();
        match self.kind {
            MinecartKind::Furnace(_) if self.vehicle.entity.is_in_water() => speed * 0.75,
            MinecartKind::Furnace(_) => speed * 0.5,
            _ => speed,
        }
    }

    /// Vanilla `applyNaturalSlowdown` and its overrides.
    fn apply_natural_slowdown(&self, velocity: Vector3<f64>) -> Vector3<f64> {
        let entity = &self.vehicle.entity;
        match &self.kind {
            MinecartKind::Chest(minecart) => {
                container::slowdown(entity, minecart.inventory(), velocity)
            }
            MinecartKind::Hopper(minecart) => {
                container::slowdown(entity, minecart.inventory(), velocity)
            }
            MinecartKind::Furnace(minecart) => {
                self.base_slowdown(minecart.slowdown(entity, velocity))
            }
            _ => self.base_slowdown(velocity),
        }
    }

    /// Vanilla `AbstractMinecart.applyNaturalSlowdown`.
    fn base_slowdown(&self, velocity: Vector3<f64>) -> Vector3<f64> {
        let entity = &self.vehicle.entity;
        // `getSlowdownFactor` of the behaviour
        let factor = match (&self.behavior, entity.has_passengers()) {
            (_, true) => 0.997,
            (MinecartBehavior::Old, false) => 0.96,
            (MinecartBehavior::New(_), false) => 0.975,
        };
        let slowed = velocity.multiply(factor, 0.0, factor);
        if entity.is_in_water() {
            slowed * WATER_SLOWDOWN_FACTOR
        } else {
            slowed
        }
    }

    /// Vanilla `getMotionDirection`: old movement rides sideways, a flipped cart backwards.
    fn motion_direction(&self) -> BlockDirection {
        let facing = self
            .vehicle
            .entity
            .get_horizontal_facing()
            .to_block_direction();
        match self.behavior {
            MinecartBehavior::Old if self.flipped.load(Ordering::Relaxed) => {
                facing.opposite().rotate_clockwise()
            }
            MinecartBehavior::Old => facing.rotate_clockwise(),
            MinecartBehavior::New(_) => facing,
        }
    }

    /// Vanilla `activateMinecart`: the cart is on an activator rail.
    fn activate(&self, powered: bool) {
        if NATIVE_MINECART_HOOKS
            .get()
            .is_some_and(|hooks| (hooks.activate)(self, powered))
        {
            return;
        }
        let entity = &self.vehicle.entity;
        match &self.kind {
            MinecartKind::Rideable(_) if powered => {
                RideableMinecart::eject_passengers(entity);
                if self.vehicle.get_hurt_time() == 0 {
                    self.vehicle.wobble(50.0);
                }
            }
            MinecartKind::CommandBlock(minecart) if powered => minecart.activate(entity),
            MinecartKind::Tnt(minecart) if powered && !minecart.is_primed() => {
                minecart.prime_fuse(entity);
            }
            MinecartKind::Hopper(minecart) => minecart.set_enabled(!powered),
            _ => {}
        }
    }

    /// Return the detector rail signal supplied by an additional minecart variant.
    pub(crate) fn native_detector_output(&self) -> Option<u8> {
        (NATIVE_MINECART_HOOKS.get()?.detector_output)(self)
    }

    /// Subclass `tick` after `super.tick()`.
    fn tick_subclass(&self) {
        let entity = &self.vehicle.entity;
        match &self.kind {
            MinecartKind::Furnace(minecart) => minecart.tick(entity),
            MinecartKind::Spawner(minecart) => minecart.tick(entity),
            MinecartKind::Tnt(minecart) => minecart.tick(self),
            MinecartKind::Rideable(_)
            | MinecartKind::Chest(_)
            | MinecartKind::CommandBlock(_)
            | MinecartKind::Hopper(_) => {}
        }
    }

    pub(crate) fn tick_hopper_inventory(&self) {
        if let MinecartKind::Hopper(hopper) = &self.kind {
            hopper.tick(self);
        }
    }

    fn set_custom_display_block(&self, state: Option<BlockStateId>) {
        self.custom_display_block.store(state);
        let value = state.map_or(VarInt(0), |id| VarInt(i32::from(id.as_u16())));
        self.vehicle.entity.set_synced_data(
            tracked_data::abstract_minecart::DATA_ID_CUSTOM_DISPLAY_BLOCK,
            value,
        );
    }

    fn set_display_offset(&self, offset: i32) {
        self.display_offset.store(offset, Ordering::Relaxed);
        self.vehicle.entity.set_synced_data(
            tracked_data::abstract_minecart::DATA_ID_DISPLAY_OFFSET,
            VarInt(offset),
        );
    }

    /// Vanilla `discard`.
    fn discard(&self) {
        self.vehicle.entity.remove();
    }

    fn private_break(
        &self,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if !self
            .container()
            .is_some_and(|container| container.is_private())
        {
            return true;
        }
        self.private_source().is_some_and(|(owner, _, _)| {
            crate::entity::private_container::cart_break(self, &owner, damage_type, source, cause)
        })
    }

    /// Exact native source represented in the persistent chest cart.
    pub fn private_source_matches_record(&self, record: &NbtCompound) -> bool {
        self.private_source().is_some_and(|(owner, table, seed)| {
            record.get_string("PumpkinPrivateContainerOwner") == Some(owner.as_str())
                && record.get_string("LootTable") == Some(table.as_str())
                && record.get_long("LootTableSeed").unwrap_or(0) == seed
        })
    }

    /// Clear a reserved source in its exact saved image for journaled vanilla replacement.
    pub fn empty_replacement_record(&self, record: &NbtCompound) -> Option<NbtCompound> {
        if !self.private_source_matches_record(record) || record.get("Items").is_some() {
            return None;
        }
        let mut after = record.clone();
        for key in ["PumpkinPrivateContainerOwner", "LootTable", "LootTableSeed"] {
            after.child_tags.remove(key);
        }
        Some(after)
    }

    /// Publish the empty saved inventory while the caller holds the entity mutation fence.
    pub fn publish_empty_replacement(&self) {
        if let Some(container) = self.container() {
            container.clear_private();
        }
    }

    fn prepare_native_cart_removal(&self) -> bool {
        !matches!(self.kind, MinecartKind::Rideable(_))
            || NATIVE_CART_PRE_DESTROY.get().is_none_or(|hook| hook(self))
    }

    /// Vanilla `VehicleEntity.destroy(level, source)` and the `MinecartTNT` override.
    fn destroy(
        &self,
        damage_type: &DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        let entity = &self.vehicle.entity;
        if let MinecartKind::Tnt(minecart) = &self.kind
            && (tnt::damage_source_ignites_tnt(damage_type, source)
                || entity.velocity.load().horizontal_length_squared() >= tnt::IGNITE_SPEED_SQUARED)
        {
            if !minecart.is_primed() {
                minecart.prime_fuse(entity);
                let mut rng = rand::rng();
                minecart.set_fuse(rng.random_range(0..20) + rng.random_range(0..20));
            }
            return;
        }

        // `destroy(level, dropItem)`
        if !self.vehicle.destroy_event_allows(source)
            || !self.private_break(*damage_type, source, cause)
            || !self.prepare_native_cart_removal()
        {
            return;
        }
        self.vehicle.kill();
        let world = entity.world.load();
        if world.level_info.load().game_rules.entity_drops {
            let mut stack = ItemStack::new(1, self.minecart_type().drop_item());
            let extra = NATIVE_MINECART_HOOKS
                .get()
                .and_then(|hooks| (hooks.drop_items)(self, damage_type, &mut stack));
            if let Some(custom_name) = entity.custom_name.load().as_ref() {
                stack.set_data_component(pumpkin_data::data_component_impl::CustomNameImpl {
                    name: custom_name.clone(),
                });
            }
            // Vanilla `spawnAtLocation`; `spawn_item_at` also keeps firing `ItemSpawnEvent`.
            let position = entity.pos.load();
            world.spawn_item_at(position, stack);
            if let Some(extra) = extra {
                world.spawn_item_at(position, extra);
            }
        }
        if self.container().is_some()
            && let Some(player) = source.and_then(EntityBase::get_player)
        {
            crate::entity::mob::piglin_ai::PiglinAi::anger_nearby_piglins(&world, player, true);
        }
    }
}

impl EntityBase for AbstractMinecart {
    /// Vanilla `AbstractMinecart.getDefaultGravity`.
    fn get_gravity(&self) -> f64 {
        if self.vehicle.entity.is_in_water() {
            IN_WATER_GRAVITY
        } else {
            super::DEFAULT_GRAVITY
        }
    }

    fn get_air_drag(&self) -> f64 {
        f64::from(0.95f32)
    }

    fn on_remove(&self, reason: crate::entity::RemovalReason) {
        if let Some(container) = self.container() {
            container.drop_on_removal(&self.vehicle.entity, reason);
        }
    }

    fn passenger_attachment_point(
        &self,
        passenger: &dyn EntityBase,
        _index: usize,
    ) -> Option<Vector3<f64>> {
        let passenger_type = passenger.get_entity().entity_type;
        (passenger_type == &EntityType::VILLAGER || passenger_type == &EntityType::WANDERING_TRADER)
            .then_some(LOWERED_PASSENGER_ATTACHMENT)
    }

    fn dismount_location_for_passenger(&self, passenger: &dyn EntityBase) -> Vector3<f64> {
        crate::entity::dismount_helper::minecart_dismount_location(
            &self.vehicle.entity,
            self.motion_direction(),
            passenger,
        )
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(state) = self.custom_display_block.load() {
            nbt.put_compound("DisplayState", BlockStateCodec::state_to_nbt(state));
        }
        let offset = self.display_offset.load(Ordering::Relaxed);
        if offset != self.minecart_type().default_display_offset() {
            nbt.put_int("DisplayOffset", offset);
        }
        nbt.put_bool("FlippedRotation", self.flipped.load(Ordering::Relaxed));
        // Vanilla stores `firstTick` under this name.
        nbt.put_bool(
            "HasTicked",
            self.vehicle.entity.first_tick.load(Ordering::Relaxed),
        );

        match &self.kind {
            MinecartKind::Chest(minecart) => minecart.write_nbt(nbt),
            MinecartKind::CommandBlock(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Furnace(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Hopper(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Spawner(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Tnt(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Rideable(_) => {}
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.vehicle.entity.wake_from_sleep();
        let display = nbt
            .get_compound("DisplayState")
            .and_then(BlockStateCodec::state_from_nbt);
        if display.is_some() || self.custom_display_block.load().is_some() {
            self.set_custom_display_block(display);
        }
        let default_offset = self.minecart_type().default_display_offset();
        let offset = nbt.get_int("DisplayOffset").unwrap_or(default_offset);
        if offset != self.display_offset.load(Ordering::Relaxed) {
            self.set_display_offset(offset);
        }
        self.flipped.store(
            nbt.get_bool("FlippedRotation").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.vehicle.entity.first_tick.store(
            nbt.get_bool("HasTicked").unwrap_or(false),
            Ordering::Relaxed,
        );

        let entity = &self.vehicle.entity;
        match &self.kind {
            MinecartKind::Chest(minecart) => minecart.read_nbt(nbt),
            MinecartKind::CommandBlock(minecart) => minecart.read_nbt(entity, nbt),
            MinecartKind::Furnace(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Hopper(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Spawner(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Tnt(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Rideable(_) => {}
        }
    }

    fn try_sleep_schedule(
        &self,
        world: &World,
        _current_tick: u64,
    ) -> Option<crate::world::sleeping_entities::SleepSchedule> {
        let entity = &self.vehicle.entity;
        if !matches!(self.kind, MinecartKind::Chest(_))
            || !matches!(self.behavior, MinecartBehavior::Old)
            || entity.has_any_custom_data()
            || entity.first_tick.load(Ordering::Relaxed)
            || !self.on_rails.load(Ordering::Relaxed)
            || entity.has_vehicle()
            || entity.has_passengers()
            || entity.is_leashed()
            || self.vehicle.get_hurt_time() != 0
            || entity.fire_ticks.load(Ordering::Relaxed) > 0
            || entity.portal_cooldown.load(Ordering::Relaxed) != 0
            || entity.is_in_water()
            || entity.touching_lava.load(Ordering::Relaxed)
            || entity.is_in_powder_snow.load(Ordering::Relaxed)
        {
            return None;
        }
        let velocity = entity.velocity.load();
        if velocity.x != 0.0 || velocity.z != 0.0 {
            return None;
        }
        let pos = entity.pos.load();
        if pos.y < f64::from(world.get_bottom_y()) {
            return None;
        }
        let (_, rail) = self.current_rail(world);
        let rail = rail?;
        if rail.block != &pumpkin_data::Block::RAIL
            || rail.shape.is_ascending()
            || rail.native_axis.is_some()
        {
            return None;
        }
        let expected_y = rail.point(pos).y;
        if (pos.y - expected_y).abs() > 1.0e-6 {
            return None;
        }
        let check_box = entity.bounding_box.load().expand(0.25, 0.25, 0.25);
        if world.has_other_entity_or_player_in_box(&check_box, entity.entity_id) {
            return None;
        }
        Some(crate::world::sleeping_entities::SleepSchedule {
            wake_tick: u64::MAX,
            player_proximity: None,
        })
    }

    fn catch_up_sleep(&self, current_tick: u64) {
        if let Some(elapsed) = self.vehicle.entity.claim_sleep_elapsed(current_tick)
            && elapsed > 0
        {
            let delta = i32::try_from(elapsed).unwrap_or(i32::MAX);
            self.vehicle
                .entity
                .tick_count
                .fetch_add(delta, Ordering::Relaxed);
        }
    }

    fn audited_reach(&self) -> Option<crate::world::entity_islands::AuditedReach> {
        let entity = &self.vehicle.entity;
        if !matches!(
            self.kind,
            MinecartKind::Chest(_) | MinecartKind::Rideable(_)
        ) || (NATIVE_MINECART_HOOKS.get().is_some() && entity.has_any_custom_data())
        {
            return None;
        }
        if entity.has_vehicle() || entity.has_passengers() || entity.is_leashed() {
            return None;
        }
        let world = entity.world.load();
        let velocity = entity.velocity.load();
        let horizontal = velocity.x.hypot(velocity.z)
            + crate::entity::max_fluid_push_speed(world.dimension.fast_lava)
            + 0.5;
        let vertical = velocity.y.abs()
            + self.get_gravity()
            + crate::entity::max_fluid_push_speed(world.dimension.fast_lava)
            + 1.0;
        let mut links = crate::world::entity_islands::links_of_simple(self);
        if world.has_game_event_listeners.load(Ordering::Relaxed) {
            let moved = entity
                .bounding_box
                .load()
                .expand(horizontal, vertical, horizontal);
            crate::entity::mob::game_event_listener_links(&world, true, &moved, &mut links);
        }
        let mut reach = crate::world::entity_islands::AuditedReach {
            bounding_box: entity.bounding_box.load(),
            motion: (horizontal, vertical),
            entities: 0.25,
            players: 0.25,
            block_reads: 2.0,
            route: None,
            changes_blocks: false,
            pushable: true,
            full_column_block_reads: false,
            global: false,
            links,
        };
        reach.scan_contact_blocks(&world);
        Some(reach)
    }

    /// Vanilla `AbstractMinecart.tick`, then the subclass tick.
    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        let entity = &self.vehicle.entity;
        if let MinecartKind::CommandBlock(minecart) = &self.kind {
            minecart.step_tick();
        }
        entity.update_last_pos();
        let last_yaw = entity.yaw.load();

        self.vehicle.tick();
        entity.check_out_of_world(caller);
        if entity.is_removed() {
            return;
        }
        entity.tick_portal(caller);
        match &self.behavior {
            MinecartBehavior::Old => self.tick_old(caller, last_yaw),
            MinecartBehavior::New(behavior) => self.tick_new(caller, behavior),
        }
        // Lava's ignite, hurt and fall distance halving run in `update_fluid_state`.
        entity.update_fluid_state(caller);
        entity.first_tick.store(false, Ordering::Relaxed);

        if entity.is_removed() {
            return;
        }
        self.tick_subclass();
    }

    /// Vanilla `MinecartTNT.causeFallDamage`: a long fall sets the cart off.
    fn cause_fall_damage_from(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f64,
        damage_modifier: f32,
        damage_type: DamageType,
    ) -> bool {
        if let MinecartKind::Tnt(minecart) = &self.kind
            && fall_distance >= tnt::FALL_EXPLODE_DISTANCE
        {
            let power = fall_distance / 10.0;
            minecart.explode(caller, power * power, None);
        }
        // Passengers take the fall too, even when the cart lands off the rails (MC-275743).
        self.vehicle
            .entity
            .cause_fall_damage(fall_distance, damage_modifier, damage_type)
    }

    fn get_entity(&self) -> &Entity {
        &self.vehicle.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn has_container_inventory(&self) -> bool {
        self.container()
            .is_some_and(|inventory| !inventory.is_private())
    }

    fn get_container_inventory(&self) -> Option<Arc<dyn Inventory>> {
        let container = self.container()?;
        if !container.claim_vanilla() {
            return None;
        }
        self.unpack_container_loot(container);
        Some(container.clone() as Arc<dyn Inventory>)
    }

    fn checkpoint_container_inventory(&self) -> Option<Arc<dyn Inventory>> {
        let container = self.container()?;
        (!container.has_loot_table()).then(|| container.clone() as Arc<dyn Inventory>)
    }

    fn is_pushable(&self) -> bool {
        true
    }

    fn is_on_rails(&self) -> bool {
        self.on_rails.load(Ordering::Relaxed)
    }

    /// Vanilla `AbstractMinecart.getBlockSpeedFactor`: rails never slow a cart.
    fn get_block_speed_factor(&self) -> f32 {
        let entity = &self.vehicle.entity;
        let (block, state) = entity
            .world
            .load()
            .get_block_and_state_id(&entity.block_pos.load());
        if block.has_tag(&tag::Block::MINECRAFT_RAILS) || registered_rail_axis(state).is_some() {
            1.0
        } else {
            entity.get_block_speed_factor()
        }
    }

    /// Vanilla `AbstractMinecart.push`.
    fn push(&self, other: &dyn EntityBase) {
        let this = &self.vehicle.entity;
        this.wake_from_sleep();
        let other_entity = other.get_entity();
        if this.no_physics.load(Ordering::Relaxed)
            || other_entity.no_physics.load(Ordering::Relaxed)
            || this.has_passenger(other_entity.entity_id)
        {
            return;
        }

        let this_motion = Motion::of(this);
        let other_motion = Motion::of(other_entity);
        let Some(push) = velocity_transfer::minecart_push(&this_motion, &other_motion) else {
            return;
        };

        if let Some(other_type) = MinecartType::of(other_entity.entity_type) {
            let rule = match self.behavior {
                MinecartBehavior::Old => ExchangeRule::HeadOn {
                    this_yaw: this.yaw.load(),
                },
                MinecartBehavior::New(_) => ExchangeRule::Always,
            };
            if let Some((mine, theirs)) = velocity_transfer::minecart_exchange(
                (&this_motion, self.minecart_type().cart_class()),
                (&other_motion, other_type.cart_class()),
                rule,
                push,
            ) {
                mine.apply(this);
                theirs.apply(other_entity);
            }
        } else {
            self.push_by(push * -1.0);
            other.push_by(push * 0.25);
        }
    }

    fn init_data_tracker(&self) {
        let entity = &self.vehicle.entity;
        match &self.kind {
            MinecartKind::CommandBlock(minecart) => minecart.init_data_tracker(entity),
            MinecartKind::Furnace(minecart) => minecart.init_data_tracker(entity),
            _ => {}
        }
    }

    /// Vanilla `isPickable`.
    fn can_hit(&self) -> bool {
        !self.vehicle.entity.is_removed()
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        let entity = &self.vehicle.entity;
        entity.wake_from_sleep();
        if !entity.is_alive() {
            return true;
        }
        // Plugins cancel the hit before a TNT cart can prime or explode.
        if !self.vehicle.damage_event_allows(amount, source) {
            return false;
        }
        if self
            .container()
            .is_some_and(|inventory| inventory.is_private())
            && !self.private_source().is_some_and(|(owner, _, _)| {
                crate::entity::private_container::damage(
                    self,
                    &owner,
                    amount,
                    damage_type,
                    source,
                    cause,
                )
            })
        {
            return false;
        }
        // Vanilla `MinecartTNT.hurtServer`: a burning arrow sets the cart off even before the
        // invulnerability check. Only arrows do (MC-119000), whatever `mobGriefing` says
        // (MC-312790), and the arrow's speed powers the blast (MC-312963).
        if let MinecartKind::Tnt(minecart) = &self.kind
            && let Some(arrow) = source.filter(|source| {
                is_abstract_arrow(source.get_entity().entity_type) && source.is_on_fire()
            })
        {
            let world = entity.world.load();
            let credit =
                cause.and_then(|cause| world.get_entity_by_id(cause.get_entity().entity_id));
            minecart.explode(
                self,
                arrow.get_entity().velocity.load().length_squared(),
                credit,
            );
            if entity.is_removed() {
                return true;
            }
        }
        if entity.is_invulnerable_to(&damage_type, cause) {
            return false;
        }

        // `MinecartTNT.shouldSourceDestroy`
        let should_source_destroy = matches!(self.kind, MinecartKind::Tnt(_))
            && tnt::damage_source_ignites_tnt(&damage_type, source);
        if self.vehicle.hurt(amount, cause, should_source_destroy) {
            self.destroy(&damage_type, source, cause);
        } else if creative_attacker(cause)
            && self.vehicle.destroy_event_allows(source)
            && self.private_break(damage_type, source, cause)
            && self.prepare_native_cart_removal()
        {
            // A creative player's projectile discards the cart too (MC-21098).
            self.discard();
        }
        true
    }

    /// Vanilla `Entity.kill`; a container cart's contents drop in `on_remove`.
    fn kill(&self, _caller: &dyn EntityBase) {
        self.vehicle.entity.wake_from_sleep();
        self.vehicle.kill();
    }

    fn interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        let entity = &self.vehicle.entity;
        entity.wake_from_sleep();
        match &self.kind {
            MinecartKind::Chest(minecart) => {
                if minecart.inventory().is_private() {
                    if let Some((owner, _, _)) = self.private_source() {
                        crate::entity::private_container::interact(
                            self,
                            &owner,
                            player,
                            !item_stack.is_empty(),
                        );
                    }
                    return true;
                }
                minecart.interact(entity, player);
                true
            }
            MinecartKind::CommandBlock(_) => CommandBlockMinecart::interact(player),
            MinecartKind::Furnace(minecart) => minecart.interact(entity, player, item_stack),
            MinecartKind::Hopper(minecart) => {
                minecart.interact(entity, player);
                true
            }
            MinecartKind::Rideable(_) => RideableMinecart::interact(entity, player),
            // Flint and steel can't light a TNT cart (MC-108558).
            MinecartKind::Spawner(_) | MinecartKind::Tnt(_) => false,
        }
    }

    /// Vanilla `AbstractMinecart.move`.
    fn move_by(&self, caller: &dyn EntityBase, mover: MoverType, motion: Vector3<f64>) {
        let entity = &self.vehicle.entity;
        entity.wake_from_sleep();
        match self.behavior {
            // Old movement: block effects follow every move.
            MinecartBehavior::Old => {
                entity.move_by(caller, mover, motion);
                entity.apply_effects_from_blocks(caller);
            }
            MinecartBehavior::New(_) => {
                self.move_new(caller, mover, motion);
                if mover == MoverType::Piston {
                    self.on_rails.store(false, Ordering::Relaxed);
                }
            }
        }
    }

    /// Vanilla `AbstractMinecart.getKnownMovement`.
    fn known_movement(&self) -> Vector3<f64> {
        let velocity = self.vehicle.entity.velocity.load();
        match self.behavior {
            MinecartBehavior::Old => old_behavior::known_movement(velocity),
            MinecartBehavior::New(_) => velocity,
        }
    }

    fn ignored_block_collisions(&self) -> Option<(BlockPos, Option<BlockPos>)> {
        self.behavior.new_behavior()?;
        self.ignored_collisions()
    }

    fn minecart_lerp_steps(&self) -> Option<&std::sync::Mutex<Vec<MinecartStep>>> {
        self.behavior
            .new_behavior()
            .map(|behavior| &behavior.lerp_steps)
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
