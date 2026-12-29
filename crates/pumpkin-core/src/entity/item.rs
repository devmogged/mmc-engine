use crate::entity::player::advancement::trigger::AdvancementTrigger;
use crate::entity::player::statistics::StatisticCategory;
use crate::plugin::api::events::player::player_teleport::TeleportCause;
use crate::server::Server;
use crate::world::World;
use core::f32;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::{BundleContentsImpl, ContainerImpl};
use pumpkin_data::entity::EntityType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::Taggable;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::client::CAddItemActor;
use pumpkin_protocol::bedrock::network_item::ItemStackWrapper;
use pumpkin_protocol::bedrock::server::actor_event::{ActorEventID, SActorEvent};
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_protocol::java::client::play::{CSetEntityMetadata, Metadata};
use pumpkin_util::math::atomic_f32::AtomicF32;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::sync::atomic::Ordering::{AcqRel, Relaxed};

use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{
        AtomicBool, AtomicI32, AtomicU32, AtomicU64,
        Ordering::{self},
    },
};

use super::{Entity, EntityBase, Teleported, living::LivingEntity, player::Player};
use crate::block::blocks::bubble_column::SURFACE_UPWARD_ACCELERATION;
use crate::world::entity_islands::{self, AuditedReach};

/// Observes a permanently lost dropped stack after the item entity has claimed it.
/// A missing damage type denotes age despawn.
pub type ItemDestroyedHook = fn(&Arc<World>, &ItemStack, Option<DamageType>);
static ITEM_DESTROYED_HOOK: OnceLock<ItemDestroyedHook> = OnceLock::new();

/// Runs after pickup eligibility and plugin cancellation, before native insertion.
/// A handled contact suppresses native insertion even when only part was moved.
pub type ItemPickupHook = fn(&ItemEntity, &Arc<Player>) -> bool;
static ITEM_PICKUP_HOOK: OnceLock<ItemPickupHook> = OnceLock::new();

pub fn install_item_pickup_hook(hook: ItemPickupHook) -> bool {
    ITEM_PICKUP_HOOK.set(hook).is_ok()
}

fn pickup_candidate(
    stack: &ItemStack,
    removed: bool,
    has_hook: bool,
    creative: bool,
    can_hold: impl FnOnce() -> bool,
) -> bool {
    !stack.is_empty() && !removed && (has_hook || creative || can_hold())
}

#[derive(Clone, Copy)]
pub enum ItemLossCause {
    Damage(DamageType),
    Despawn,
    Void,
}

pub type ItemLossVeto = fn(&Arc<World>, &ItemStack, ItemLossCause) -> bool;
static ITEM_LOSS_VETO: OnceLock<ItemLossVeto> = OnceLock::new();

type ItemBelowHook = fn(&Arc<World>, &ItemEntity) -> bool;
static ITEM_BELOW_HOOK: OnceLock<ItemBelowHook> = OnceLock::new();
static ITEM_BELOW_MAX_Y: AtomicI32 = AtomicI32::new(i32::MIN);

/// Installs the item action and extends its exclusive upper Y bound.
pub fn enable_item_below_hook(max_y: i32, hook: ItemBelowHook) {
    let _ = ITEM_BELOW_HOOK.set(hook);
    ITEM_BELOW_MAX_Y.fetch_max(max_y, Relaxed);
}

/// Optional live item callback at the native void-removal threshold.
pub type ItemVoidHook = fn(&Arc<World>, &ItemEntity) -> bool;
static ITEM_VOID_HOOK: OnceLock<ItemVoidHook> = OnceLock::new();

pub fn install_item_void_hook(hook: ItemVoidHook) -> bool {
    ITEM_VOID_HOOK.set(hook).is_ok()
}

/// Read-only decision over the dropped stack, before explosion damage or impulse.
pub type ItemExplosionImmunity = fn(&Arc<World>, &ItemStack) -> bool;
static ITEM_EXPLOSION_IMMUNITY: OnceLock<ItemExplosionImmunity> = OnceLock::new();

pub fn install_item_explosion_immunity(hook: ItemExplosionImmunity) -> bool {
    ITEM_EXPLOSION_IMMUNITY.set(hook).is_ok()
}

/// A registered item type may query additional fire immunity from its saved stack.
pub type ItemFireImmunityQuery = fn(&Arc<World>, &ItemStack) -> bool;
type ItemFireImmunityResolver = fn(u16) -> Option<ItemFireImmunityQuery>;
static ITEM_FIRE_IMMUNITY_RESOLVER: OnceLock<ItemFireImmunityResolver> = OnceLock::new();

pub fn install_item_fire_immunity_hooks(resolve: ItemFireImmunityResolver) -> bool {
    ITEM_FIRE_IMMUNITY_RESOLVER.set(resolve).is_ok()
}

pub fn install_item_loss_veto(hook: ItemLossVeto) -> bool {
    ITEM_LOSS_VETO.set(hook).is_ok()
}

pub fn install_item_destroyed_hook(hook: ItemDestroyedHook) -> bool {
    ITEM_DESTROYED_HOOK.set(hook).is_ok()
}

/// A pre-tick callback for one item type. Its filter is also used by entity-island planning.
pub struct ItemTickHook {
    pub item_id: u16,
    pub max_y_exclusive: f64,
    pub run: fn(u16, &ItemEntity),
}

impl ItemTickHook {
    const fn applies(&self, y: f64) -> bool {
        y < self.max_y_exclusive
    }
}

type ItemTickResolver = fn(u16) -> Option<&'static ItemTickHook>;
static ITEM_TICK_RESOLVER: OnceLock<ItemTickResolver> = OnceLock::new();

pub fn install_item_tick_hooks(resolve: ItemTickResolver) -> bool {
    ITEM_TICK_RESOLVER.set(resolve).is_ok()
}

fn item_tick_hook(stack: &ItemStack) -> Option<&'static ItemTickHook> {
    ITEM_TICK_RESOLVER.get()?(stack.item.id)
}

pub struct ItemEntity {
    entity: Entity,
    // Cache misses as well as hits. Refresh on stack replacement and NBT load.
    item_tick: crossbeam::atomic::AtomicCell<Option<&'static ItemTickHook>>,
    /// Vanilla `ItemEntity.age`, NBT `Age` as a short.
    item_age: AtomicI32,
    thrower: OnceLock<Box<Mutex<Option<uuid::Uuid>>>>,
    // These cannot be atomic values because we mutate their state based on what they are; we run
    // into the ABA problem
    item_stack: Mutex<ItemStack>,
    /// Lock-free stack state cache: `0` when empty, `u32::MAX` when non-empty & full/non-mergeable,
    /// otherwise `item_id + 1` when mergeable.
    mergeable_item_id: AtomicU32,
    /// Vanilla `ItemEntity.pickupDelay`, NBT `PickupDelay` as a short.
    pickup_delay: AtomicI32,
    health: AtomicF32,
    merge_reserved: AtomicBool,
    /// World `block_change_gen` when this item settled into a verified resting state,
    /// or `u64::MAX` when active/unverified.
    resting_block_gen: AtomicU64,
    /// True once a resting item has completed a neighbor merge scan without finding a match.
    resting_merged: AtomicBool,
}

struct ItemMergeReservation<'a> {
    low: &'a AtomicBool,
    high: &'a AtomicBool,
}

impl<'a> ItemMergeReservation<'a> {
    fn acquire(low: &'a ItemEntity, high: &'a ItemEntity) -> Option<Self> {
        if std::ptr::eq(low, high)
            || low
                .merge_reserved
                .compare_exchange(false, true, AcqRel, Ordering::Acquire)
                .is_err()
        {
            return None;
        }

        if high
            .merge_reserved
            .compare_exchange(false, true, AcqRel, Ordering::Acquire)
            .is_err()
        {
            low.merge_reserved.store(false, Ordering::Release);
            return None;
        }

        Some(Self {
            low: &low.merge_reserved,
            high: &high.merge_reserved,
        })
    }
}

impl Drop for ItemMergeReservation<'_> {
    fn drop(&mut self) {
        self.high.store(false, Ordering::Release);
        self.low.store(false, Ordering::Release);
    }
}

/// Vanilla `ItemEntity.LIFETIME`.
const LIFETIME: i32 = 6000; // 5 minutes in ticks
/// Vanilla `ItemEntity.INFINITE_PICKUP_DELAY`.
const INFINITE_PICKUP_DELAY: i32 = 32767;
/// Vanilla `ItemEntity.INFINITE_LIFETIME`.
const INFINITE_LIFETIME: i32 = -32768;
/// Vanilla `ItemEntity.merge(to, from, 64)`: cap on top of `getMaxStackSize`.
const MERGE_MAX_COUNT: u8 = 64;

/// Horizontal search distance of `mergeWithNeighbours`.
const MERGE_DISTANCE: f64 = 0.5;

impl ItemEntity {
    pub const DEFAULT_PICKUP_DELAY: u8 = 10;

    /// Only newly created, collectible drops may be replaced before publication.
    pub fn eligible_for_spawn_replacement(&self) -> bool {
        replaceable_spawn(self.item_age.load(Relaxed), self.pickup_delay.load(Relaxed))
    }

    pub fn new(entity: Entity, item_stack: ItemStack) -> Self {
        // TODO: vanilla rolls velocity and yaw from the entity `random`; not seed-reproducible.
        entity.velocity.store(Vector3::new(
            rand::random::<f64>().mul_add(0.2, -0.1),
            0.2,
            rand::random::<f64>().mul_add(0.2, -0.1),
        ));
        entity.yaw.store(rand::random::<f32>() * 360.0);
        Self::update_fire_immune(&entity, &item_stack);

        let mergeable_item_id = AtomicU32::new(Self::encode_mergeable(&item_stack));
        Self {
            entity,
            item_tick: crossbeam::atomic::AtomicCell::new(item_tick_hook(&item_stack)),
            item_stack: Mutex::new(item_stack),
            mergeable_item_id,
            item_age: AtomicI32::new(0),
            thrower: OnceLock::new(),
            pickup_delay: AtomicI32::new(i32::from(Self::DEFAULT_PICKUP_DELAY)),
            health: AtomicF32::new(5.0),
            merge_reserved: AtomicBool::new(false),
            resting_block_gen: AtomicU64::new(u64::MAX),
            resting_merged: AtomicBool::new(false),
        }
    }

    pub fn new_with_velocity(
        entity: Entity,
        item_stack: ItemStack,
        velocity: Vector3<f64>,
        pickup_delay: u8,
    ) -> Self {
        entity.velocity.store(velocity);
        // TODO: vanilla rolls yaw from the entity `random`; same odds, not seed-reproducible.
        entity.yaw.store(rand::random::<f32>() * 360.0);
        Self::update_fire_immune(&entity, &item_stack);

        let mergeable_item_id = AtomicU32::new(Self::encode_mergeable(&item_stack));
        Self {
            entity,
            item_tick: crossbeam::atomic::AtomicCell::new(item_tick_hook(&item_stack)),
            item_stack: Mutex::new(item_stack),
            mergeable_item_id,
            item_age: AtomicI32::new(0),
            thrower: OnceLock::new(),
            pickup_delay: AtomicI32::new(i32::from(pickup_delay)),
            health: AtomicF32::new(5.0),
            merge_reserved: AtomicBool::new(false),
            resting_block_gen: AtomicU64::new(u64::MAX),
            resting_merged: AtomicBool::new(false),
        }
    }

    /// Creates an `ItemEntity` for restoring from NBT without random velocity.
    /// The velocity and position will be set by `Entity::read_nbt_non_mut`.
    pub fn new_empty(entity: Entity) -> Self {
        Self {
            entity,
            item_tick: crossbeam::atomic::AtomicCell::new(None),
            item_stack: Mutex::new(ItemStack::new(1, &pumpkin_data::item::Item::AIR)),
            mergeable_item_id: AtomicU32::new(0),
            item_age: AtomicI32::new(0),
            thrower: OnceLock::new(),
            pickup_delay: AtomicI32::new(0),
            health: AtomicF32::new(5.0),
            merge_reserved: AtomicBool::new(false),
            resting_block_gen: AtomicU64::new(u64::MAX),
            resting_merged: AtomicBool::new(false),
        }
    }

    pub const fn get_item_stack(&self) -> &Mutex<ItemStack> {
        &self.item_stack
    }

    fn encode_mergeable(stack: &ItemStack) -> u32 {
        if stack.is_empty() {
            0
        } else if stack.item_count < stack.get_max_stack_size() {
            u32::from(stack.item.id) + 1
        } else {
            u32::MAX
        }
    }

    pub fn refresh_mergeable_cache(&self, stack: &ItemStack) {
        self.mergeable_item_id
            .store(Self::encode_mergeable(stack), Relaxed);
    }

    pub fn set_item_stack(&self, stack: ItemStack) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.resting_merged.store(false, Relaxed);
        Self::update_fire_immune(&self.entity, &stack);
        self.item_tick.store(item_tick_hook(&stack));
        self.refresh_mergeable_cache(&stack);
        *self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = stack;
    }

    fn store_thrower(&self, uuid: Option<uuid::Uuid>) {
        if let Some(uuid) = uuid {
            let slot = self.thrower.get_or_init(|| Box::new(Mutex::new(None)));
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(uuid);
        } else if let Some(slot) = self.thrower.get() {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    pub fn set_thrower(&self, uuid: uuid::Uuid) {
        let _mutation = self.entity.checkpoint_mutation();
        self.store_thrower(Some(uuid));
    }

    pub fn get_thrower(&self) -> Option<uuid::Uuid> {
        self.thrower.get().and_then(|slot| {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    pub fn get_pickup_delay(&self) -> u8 {
        self.pickup_delay
            .load(Ordering::Relaxed)
            .clamp(0, i32::from(u8::MAX)) as u8
    }

    /// Exact remaining pickup delay, including the vanilla never-pickup sentinel.
    pub fn pickup_delay_ticks(&self) -> i32 {
        self.pickup_delay.load(Ordering::Relaxed)
    }

    pub fn set_unlimited_lifetime(&self) {
        let _mutation = self.entity.checkpoint_mutation();
        self.item_age.store(INFINITE_LIFETIME, Relaxed);
    }

    /// Apply the requested outline and vanilla finite extended lifetime before publication.
    pub fn set_drop_presentation(&self, glowing: bool, extended_lifetime: bool) {
        if glowing {
            self.entity.set_glowing(true);
        }
        if extended_lifetime {
            let _mutation = self.entity.checkpoint_mutation();
            self.item_age.store(-LIFETIME, Relaxed);
        }
    }

    pub(super) fn set_extended_lifetime(&self) {
        self.item_age.store(-LIFETIME, Ordering::Relaxed);
    }

    pub fn set_pickup_delay(&self, pickup_delay: u8) {
        let _mutation = self.entity.checkpoint_mutation();
        self.pickup_delay
            .store(i32::from(pickup_delay), Ordering::Relaxed);
    }

    pub const fn get_entity(&self) -> &Entity {
        &self.entity
    }

    /// Vanilla `HopperBlockEntity.addItem(Container, ItemEntity)`, locked throughout. True once the whole stack moved.
    pub fn insert_into(&self, insert: impl FnOnce(ItemStack) -> ItemStack) -> bool {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        let _mutation = self.entity.checkpoint_mutation();
        let mut stack = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // TODO: vanilla reports an empty stack as moved (`addItem` returns EMPTY) and discards the entity.
        if stack.is_empty() || self.entity.removed.load(Ordering::SeqCst) {
            return false;
        }
        let rest = insert(stack.clone()).item_count;
        let changed = rest != stack.item_count;
        stack.set_count(rest);
        self.refresh_mergeable_cache(&stack);
        drop(stack);

        if rest == 0 {
            self.entity.remove();
            true
        } else {
            if changed {
                self.on_count_changed();
            }
            false
        }
    }

    /// Vanilla `ItemEntity.fireImmune`, cached since the item only changes on load.
    fn update_fire_immune(entity: &Entity, stack: &ItemStack) {
        entity.fire_immune.store(
            !stack.can_be_hurt_by(DamageType::IN_FIRE),
            Ordering::Relaxed,
        );
    }

    /// Vanilla `ItemEntity.areMergable`.
    #[must_use]
    pub fn are_mergeable(stack: &ItemStack, other: &ItemStack) -> bool {
        u16::from(stack.item_count) + u16::from(other.item_count)
            <= u16::from(other.get_max_stack_size())
            && stack.are_items_and_components_equal(other)
    }

    /// Vanilla `ItemEntity.merge`: moves `min(min(max stack, max_count) - to.count, from.count)`.
    ///
    /// Not clamped at zero: a `to` above the limit is cut back and the excess goes into `from`.
    pub fn merge(to: &mut ItemStack, from: &mut ItemStack, max_count: u8) {
        let limit = i16::from(to.get_max_stack_size().min(max_count));
        let delta = (limit - i16::from(to.item_count)).min(i16::from(from.item_count));
        to.item_count = (i16::from(to.item_count) + delta).clamp(0, i16::from(u8::MAX)) as u8;
        from.item_count = (i16::from(from.item_count) - delta).clamp(0, i16::from(u8::MAX)) as u8;
    }

    /// Vanilla `ItemEntity.isMergable`, returning the item's numeric id when mergeable
    /// so `merge_with_neighbours` can skip `try_merge_with` for mismatched item types.
    fn mergeable_item_id(&self) -> Option<u16> {
        let age = self.item_age.load(Ordering::Relaxed);
        if self.entity.removed.load(Ordering::SeqCst)
            || self.pickup_delay.load(Ordering::Relaxed) == INFINITE_PICKUP_DELAY
            || age == INFINITE_LIFETIME
            || age >= LIFETIME
        {
            return None;
        }
        let encoded = self.mergeable_item_id.load(Ordering::Relaxed);
        if encoded == 0 || encoded == u32::MAX {
            None
        } else {
            u16::try_from(encoded - 1).ok()
        }
    }

    /// Vanilla `ItemEntity.mergeWithNeighbours`.
    fn merge_with_neighbours(&self) {
        let Some(self_item_id) = self.mergeable_item_id() else {
            return;
        };

        let bounding_box =
            self.entity
                .bounding_box
                .load()
                .expand(MERGE_DISTANCE, 0.0, MERGE_DISTANCE);
        let world = self.entity.world.load();
        world.visit_entities_at_box(&bounding_box, |other| {
            let Some(item) = other.get_item_entity() else {
                return std::ops::ControlFlow::Continue(());
            };
            if item.entity.entity_id == self.entity.entity_id
                || item.mergeable_item_id() != Some(self_item_id)
            {
                return std::ops::ControlFlow::Continue(());
            }

            self.try_merge_with(item);
            if self.entity.removed.load(Ordering::SeqCst) {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });
    }

    #[expect(clippy::too_many_lines)]
    fn try_merge_with(&self, other: &Self) {
        // Always lock in entity_id order to prevent deadlock when two
        // items try to merge with each other concurrently.
        let (low, high) = if self.entity.entity_id < other.entity.entity_id {
            (self, other)
        } else {
            (other, self)
        };
        let _low_mutation = low.entity.checkpoint_mutation();
        let _high_mutation = high.entity.checkpoint_mutation();
        let Some(_reservation) = ItemMergeReservation::acquire(low, high) else {
            return;
        };

        let (expected_low, expected_high, target_is_self) = {
            let low_stack = low
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let high_stack = high
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (self_stack, other_stack) = if self.entity.entity_id < other.entity.entity_id {
                (&*low_stack, &*high_stack)
            } else {
                (&*high_stack, &*low_stack)
            };

            if !Self::are_mergeable(self_stack, other_stack) {
                return;
            }

            (
                low_stack.clone(),
                high_stack.clone(),
                other_stack.item_count < self_stack.item_count,
            )
        };
        let (target, source) = if target_is_self {
            (self, other)
        } else {
            (other, self)
        };
        if self.entity.removed.load(Ordering::SeqCst) || other.entity.removed.load(Ordering::SeqCst)
        {
            return;
        }

        let cancelled = self.entity.world.load().cancelled_by_plugin(|| {
            crate::plugin::api::events::entity::item_merge::ItemMergeEvent::new(
                target.entity.entity_id,
                source.entity.entity_id,
            )
        });
        if cancelled
            || self.entity.removed.load(Ordering::SeqCst)
            || other.entity.removed.load(Ordering::SeqCst)
        {
            return;
        }

        let low_stack = low
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let high_stack = high
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if low_stack.uid != expected_low.uid
            || !low_stack.are_equal(&expected_low)
            || high_stack.uid != expected_high.uid
            || !high_stack.are_equal(&expected_high)
            || self.entity.removed.load(Ordering::SeqCst)
            || other.entity.removed.load(Ordering::SeqCst)
        {
            return;
        }

        let (self_stack, other_stack) = if self.entity.entity_id < other.entity.entity_id {
            (low_stack, high_stack)
        } else {
            (high_stack, low_stack)
        };
        if !Self::are_mergeable(&self_stack, &other_stack)
            || (other_stack.item_count < self_stack.item_count) != target_is_self
        {
            return;
        }
        let (mut stack1, mut stack2) = if target_is_self {
            (self_stack, other_stack)
        } else {
            (other_stack, self_stack)
        };

        Self::merge(&mut stack1, &mut stack2, MERGE_MAX_COUNT);
        target.refresh_mergeable_cache(&stack1);
        source.refresh_mergeable_cache(&stack2);
        let source_empty = stack2.is_empty();
        drop(stack1);
        drop(stack2);

        // Catch up any sleeping age before taking the younger age across merged stacks.
        let sleep_tick = self.entity.world.load().current_sleep_tick();
        target.catch_up_sleep(sleep_tick);
        source.catch_up_sleep(sleep_tick);
        target.resting_merged.store(false, Relaxed);
        source.resting_merged.store(false, Relaxed);
        // Vanilla `ItemEntity.merge`: keep the larger delay and the younger age.
        target.pickup_delay.fetch_max(
            source.pickup_delay.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        target
            .item_age
            .fetch_min(source.item_age.load(Ordering::Relaxed), Ordering::Relaxed);

        target.on_count_changed();
        if source_empty {
            source.entity.remove();
        } else {
            source.on_count_changed();
        }
    }

    /// Vanilla `Item.onDestroyed`: containers (`BlockItem`, e.g. shulker boxes and bundles
    /// spill their contents where the item died, whatever the damage type was).
    fn on_destroyed(&self, world: &Arc<World>, damage_type: DamageType) {
        let (original, contents) = {
            let mut stack = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // in a parallel batch -> the player already has the contents.
            if stack.is_empty() {
                return;
            }
            let original = ITEM_DESTROYED_HOOK.get().map(|_| stack.clone());
            // Claims the item -> a pickup waiting on the lock sees an empty stack.
            stack.set_count(0);
            self.refresh_mergeable_cache(&stack);
            let mut contents = Vec::new();
            if let Some(container) = stack.get_data_component::<ContainerImpl>()
                && !container.items.is_empty()
            {
                contents.extend(container.items.iter().map(|(_, item)| item.clone()));
                stack.set_data_component(ContainerImpl { items: Vec::new() });
            }
            if let Some(bundle) = stack.get_data_component::<BundleContentsImpl>()
                && !bundle.items.is_empty()
            {
                contents.extend(bundle.items.iter().cloned());
                stack.set_data_component(BundleContentsImpl::EMPTY);
            }
            (original, contents)
        };

        if let (Some(hook), Some(original)) = (ITEM_DESTROYED_HOOK.get(), original) {
            hook(world, &original, Some(damage_type));
        }
        // no pickup delay.
        let pos = self.entity.pos.load();
        for item in contents.into_iter().filter(|item| !item.is_empty()) {
            let spilled = Self::new(Entity::new(world.clone(), pos, &EntityType::ITEM), item);
            spilled.set_pickup_delay(0);
            world.spawn_entity(Arc::new(spilled));
        }
    }

    /// Resends the stack after its count changed. Bedrock item actors ignore the `ITEM`
    /// metadata, so they get the count as `UpdateStackSize`
    pub(crate) fn on_count_changed(&self) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.resting_merged.store(false, Relaxed);
        self.init_data_tracker();

        let count = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item_count;
        let packet = SActorEvent {
            target_runtime_id: VarULong(self.entity.entity_id as u64),
            event_id: ActorEventID::UpdateStackSize,
            data: VarInt(i32::from(count)),
            fire_at_position: None,
        };
        self.entity
            .world
            .load()
            .send_to_tracking_players_bedrock(&self.entity, &packet);
    }

    /// Publish pickup feedback after a fenced durable source debit. The item
    /// stack has already been replaced; this does not insert anything.
    pub fn finish_transfer_pickup(&self, player: &Player, before: &ItemStack, remaining: u8) {
        let removed = before.item_count.saturating_sub(remaining);
        if removed == 0 {
            return;
        }
        if let Some(thrower) = self
            .get_thrower()
            .and_then(|uuid| self.entity.world.load().get_entity_by_uuid(uuid))
        {
            player.trigger_advancement(AdvancementTrigger::ThrownItemPickedUpByPlayer {
                thrower_type: format!(
                    "minecraft:{}",
                    thrower.get_entity().entity_type.resource_name
                ),
            });
        }
        player.increment_stat(
            StatisticCategory::PickedUp,
            before.item.id as i32,
            i32::from(removed),
        );
        player
            .living_entity
            .send_pickup_animation(&self.entity, removed.into());
        if remaining == 0 {
            self.entity.remove();
        } else {
            self.on_count_changed();
        }
    }

    fn decrement_pickup_delay(&self) {
        // Vanilla: decrement when `pickupDelay > 0 && pickupDelay != INFINITE_PICKUP_DELAY`.
        // Atomic, a merge raising the delay concurrently must not be overwritten.
        let _ = self
            .pickup_delay
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |delay| {
                (delay > 0 && delay != INFINITE_PICKUP_DELAY).then_some(delay - 1)
            });
    }

    fn apply_fluid_drag_or_gravity(&self, mut velo: Vector3<f64>) -> Vector3<f64> {
        let entity = &self.entity;

        if entity.touching_water.load(Relaxed) && entity.water_height.load() > 0.1 {
            velo.x *= 0.99;
            velo.z *= 0.99;
            if velo.y < 0.06 {
                velo.y += 5.0e-4;
            }
        } else if entity.touching_lava.load(Relaxed) && entity.lava_height.load() > 0.1 {
            velo.x *= 0.95;
            velo.z *= 0.95;
            if velo.y < 0.06 {
                velo.y += 5.0e-4;
            }
        } else if !entity.has_no_gravity() {
            velo.y -= <Self as EntityBase>::get_gravity(self);
        }

        velo
    }

    fn update_no_physics_and_push_out(&self, caller: &dyn EntityBase) {
        let entity = &self.entity;
        let pos = entity.pos.load();
        let bounding_box = entity.bounding_box.load();

        let no_physics = !entity
            .world
            .load()
            .is_space_empty_for_entity(bounding_box.expand(-1.0e-7, -1.0e-7, -1.0e-7), caller);

        entity.no_physics.store(no_physics, Ordering::Relaxed);

        if no_physics {
            entity.push_out_of_blocks(Vector3::new(
                pos.x,
                f64::midpoint(bounding_box.min.y, bounding_box.max.y),
                pos.z,
            ));
        }
    }

    /// a resting item only moves every 4th `tickCount`, offset by its id.
    fn should_tick_move(&self, move_velo: Vector3<f64>) -> bool {
        let entity = &self.entity;

        !entity.on_ground.load(Relaxed)
            || move_velo.horizontal_length_squared() > 1.0e-5
            || entity
                .tick_count
                .load(Ordering::Relaxed)
                .wrapping_add(entity.entity_id)
                % 4
                == 0
    }

    fn move_and_apply_friction(&self, caller: &dyn EntityBase, move_velo: Vector3<f64>) {
        let entity = &self.entity;

        entity.move_entity(caller, move_velo);
        entity.apply_effects_from_blocks(caller);

        // air drag
        let air_drag = 0.98;
        let mut friction = air_drag;
        let on_ground = entity.on_ground.load(Relaxed);

        let mut velo = entity.velocity.load();
        if on_ground {
            let block_affecting_velo = entity.get_block_with_y_offset(0.999_999).1;
            friction *= f64::from(block_affecting_velo.slipperiness);
        }

        velo = velo.multiply(friction, air_drag, friction);

        // a landing item bounces back up with half its speed
        if on_ground && velo.y < 0.0 {
            velo.y *= -0.5;
        }
        if on_ground && velo.y.abs() <= 0.0 && velo.horizontal_length_squared() < 1.0e-12 {
            velo.x = 0.0;
            velo.z = 0.0;
        }

        entity.velocity.store(velo);
    }

    #[inline]
    fn can_rest_pos(&self, world: &World) -> Option<Vector3<f64>> {
        let entity = &self.entity;
        // Check cheap relaxed atomics first before any multi-word AtomicCell (SeqLock) loads.
        if !entity.on_ground.load(Relaxed)
            || entity.removed.load(Relaxed)
            || entity.no_physics.load(Relaxed)
            || entity.first_tick.load(Relaxed)
            || entity.yaw.load().to_bits() != entity.last_yaw.load().to_bits()
            || entity.touching_water.load(Relaxed)
            || entity.touching_lava.load(Relaxed)
            || entity.touching_native_fluid.load(Relaxed)
            || entity.is_in_powder_snow.load(Relaxed)
            || entity.was_in_powder_snow.load(Relaxed)
            || entity.fire_ticks.load(Relaxed) > 0
            || entity.has_visual_fire.load(Relaxed)
            || (entity.flags.load(Relaxed) & 1) != 0
            || entity.has_any_internal_flag(
                super::INTERNAL_FLAG_HAS_PORTAL_MANAGER
                    | super::INTERNAL_FLAG_HAS_VEHICLE
                    | super::INTERNAL_FLAG_HAS_PASSENGERS,
                Relaxed,
            )
            || entity.portal_cooldown.load(Relaxed) != 0
            || entity.riding_cooldown.load(Relaxed) != 0
        {
            return None;
        }
        if entity.velocity.load() != Vector3::default() || entity.has_movement_multiplier() {
            return None;
        }
        if world.collidable_entity_count.load(Relaxed) != 0
            && world.has_collidable_entity_near(&entity.bounding_box.load().expand(1.5, 1.5, 1.5))
        {
            return None;
        }
        let pos = entity.pos.load();
        (pos == entity.last_pos.load() && pos.y >= f64::from(world.get_bottom_y()) - 64.0)
            .then_some(pos)
    }

    #[inline]
    fn can_rest(&self, world: &World) -> bool {
        self.can_rest_pos(world).is_some()
    }

    #[inline]
    fn resting_pos(&self, world: &World) -> Option<Vector3<f64>> {
        let packed_section = self.entity.packed_section_pos.load(Relaxed);
        if self.resting_block_gen.load(Relaxed) == world.section_block_change_gen(packed_section) {
            self.can_rest_pos(world)
        } else {
            None
        }
    }

    fn loss_vetoed(&self, world: &Arc<World>, cause: ItemLossCause) -> bool {
        let Some(hook) = ITEM_LOSS_VETO.get() else {
            return false;
        };
        let snapshot = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Do not hold inventory locks while entering a mod callback.
        !snapshot.is_empty() && hook(world, &snapshot, cause)
    }

    fn process_age_and_merge(&self) -> bool {
        let entity = &self.entity;

        // merge rate on `tickCount`: 2 while the item changes block cell, else 40.
        let moved =
            BlockPos::floored_v(entity.last_pos.load()) != BlockPos::floored_v(entity.pos.load());
        let rate = if moved { 2 } else { 40 };
        let tick_count = entity.tick_count.load(Ordering::Relaxed);
        self.process_age_and_merge_inner(tick_count, rate, false)
    }

    fn process_age_and_merge_inner(&self, tick_count: i32, rate: i32, resting: bool) -> bool {
        let entity = &self.entity;

        if tick_count % rate == 0 && !(resting && self.resting_merged.load(Relaxed)) {
            self.merge_with_neighbours();
            if entity.removed.load(Ordering::SeqCst) {
                return false;
            }
            if self.resting_block_gen.load(Relaxed) != u64::MAX {
                self.resting_merged.store(true, Relaxed);
            }
        }

        // Vanilla leaves `Age == -32768` alone. Other negatives (extended lifetime) count up to 6000.
        let age = self.item_age.load(Ordering::Relaxed);
        if age == INFINITE_LIFETIME {
            return true;
        }
        let age = self.item_age.fetch_add(1, Ordering::Relaxed) + 1;
        if age >= LIFETIME {
            let entity_id = entity.entity_id;
            let world = entity.world.load_full();
            if self.loss_vetoed(&world, ItemLossCause::Despawn) {
                self.item_age.fetch_min(LIFETIME - 1, Ordering::Relaxed);
                return true;
            }
            if !world.cancelled_by_plugin(|| {
                crate::plugin::api::events::entity::item_despawn::ItemDespawnEvent::new(entity_id)
            }) && !entity.is_removed()
            {
                if let Some(hook) = ITEM_DESTROYED_HOOK.get() {
                    if world.get_entity_by_id(entity_id).is_some() {
                        let original = {
                            let mut stack = self
                                .item_stack
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if stack.is_empty() {
                                None
                            } else {
                                let original = stack.clone();
                                stack.set_count(0);
                                self.refresh_mergeable_cache(&stack);
                                Some(original)
                            }
                        };
                        if let Some(original) = original {
                            hook(&world, &original, None);
                        }
                        entity.remove();
                    }
                } else {
                    entity.remove();
                }
            }
            return false;
        }

        true
    }

    /// Vanilla `ItemEntity.tick` `needsSync`: fluid contact or velocity change.
    fn mark_needs_sync(&self, caller: &dyn EntityBase, original_velo: Vector3<f64>, moved: bool) {
        let entity = &self.entity;

        // Vanilla runs `updateFluidInteraction` again here, but the fluid damage only
        // comes from the block effects, so it must not be applied a second time.
        // If the item did not move since `entity.tick()` and was not already in fluid,
        // its bounding box occupies the exact same dry blocks.
        let in_fluid = (moved
            || entity.touching_water.load(Ordering::Relaxed)
            || entity.touching_lava.load(Ordering::Relaxed))
            && !entity.update_fluid_interaction(caller).is_empty();

        if in_fluid || entity.velocity.load().sub(&original_velo).length_squared() > 0.01 {
            entity.velocity_dirty.store(true, Ordering::SeqCst);
        }
    }
}

const fn replaceable_spawn(age: i32, pickup_delay: i32) -> bool {
    age == 0 && pickup_delay != INFINITE_PICKUP_DELAY
}

#[test]
fn spawn_replacement_excludes_fake_and_aged_items() {
    assert!(replaceable_spawn(0, 10));
    assert!(replaceable_spawn(0, 0));
    assert!(!replaceable_spawn(0, INFINITE_PICKUP_DELAY));
    assert!(!replaceable_spawn(LIFETIME - 1, INFINITE_PICKUP_DELAY));
    assert!(!replaceable_spawn(1, 10));
}

fn fire_immunity_snapshot_matches(snapshot: &ItemStack, current: &ItemStack) -> bool {
    !current.is_empty() && snapshot.uid == current.uid && snapshot.are_equal(current)
}

// The host may replace the physical stack without refreshing the legacy native
// flag. For registered items only, evaluate the same native criterion live.
fn registered_item_raw_fire_immunity(inherent: bool, stack: &ItemStack) -> bool {
    inherent || (!stack.is_empty() && !stack.can_be_hurt_by(DamageType::IN_FIRE))
}

fn finish_registered_item_fire_query(
    inherent: bool,
    snapshot: &ItemStack,
    current: &ItemStack,
    granted: bool,
    same_live_world: bool,
) -> bool {
    registered_item_raw_fire_immunity(inherent, current)
        || (granted && same_live_world && fire_immunity_snapshot_matches(snapshot, current))
}

#[test]
fn registered_fire_immunity_rejects_replaced_or_changed_stack() {
    use pumpkin_data::item::Item;

    let original = ItemStack::new(1, &Item::DIAMOND_PICKAXE);
    assert!(fire_immunity_snapshot_matches(&original, &original.clone()));

    let replacement = original.copy_with_count(1);
    assert!(original.are_equal(&replacement));
    assert!(!fire_immunity_snapshot_matches(&original, &replacement));

    let mut changed_count = original.clone();
    changed_count.set_count(2);
    assert!(!fire_immunity_snapshot_matches(&original, &changed_count));

    let mut changed_component = original.clone();
    changed_component.set_damage(1);
    assert!(!fire_immunity_snapshot_matches(&original, &changed_component));

    let mut changed_item = original.clone();
    changed_item.item = &Item::IRON_PICKAXE;
    assert!(!fire_immunity_snapshot_matches(&original, &changed_item));

    let mut emptied = original.clone();
    emptied.set_count(0);
    assert!(!fire_immunity_snapshot_matches(&original, &emptied));
}

#[test]
fn registered_fire_immunity_uses_current_native_resistance_on_false_or_stale_query() {
    use pumpkin_data::{
        data_component_impl::{DamageResistantImpl, IDSet},
        item::Item,
    };
    use std::borrow::Cow;

    let ordinary = ItemStack::new(1, &Item::DIAMOND_PICKAXE);
    let mut resistant = ordinary.clone();
    resistant.set_data_component(DamageResistantImpl {
        types: IDSet::IDs(Cow::Owned(vec![&DamageType::IN_FIRE])),
    });
    assert!(!registered_item_raw_fire_immunity(false, &ordinary));
    assert!(registered_item_raw_fire_immunity(false, &resistant));
    assert!(registered_item_raw_fire_immunity(true, &ordinary));

    assert!(!finish_registered_item_fire_query(false, &ordinary, &ordinary, false, true));
    assert!(finish_registered_item_fire_query(false, &ordinary, &ordinary, true, true));
    assert!(!finish_registered_item_fire_query(false, &ordinary, &ordinary, true, false));
    assert!(!finish_registered_item_fire_query(false, &resistant, &ordinary, true, true));
    assert!(finish_registered_item_fire_query(false, &ordinary, &resistant, false, false));

    let replacement = ordinary.copy_with_count(1);
    assert!(!finish_registered_item_fire_query(false, &ordinary, &replacement, true, true));
}

impl EntityBase for ItemEntity {
    fn fire_immune(&self) -> bool {
        let Some(resolve) = ITEM_FIRE_IMMUNITY_RESOLVER.get() else {
            return self.entity.is_fire_immune();
        };
        let world = self.entity.world.load_full();
        let inherent = self.entity.entity_type.fire_immune;
        let (snapshot, query) = {
            let stack = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(query) = resolve(stack.item.id) else {
                return self.entity.is_fire_immune();
            };
            let raw_immune = registered_item_raw_fire_immunity(inherent, &stack);
            if raw_immune || stack.is_empty() || self.entity.is_removed() {
                return raw_immune;
            }
            (stack.clone(), query)
        };
        // A pure package query may need world/archive locks. Never retain
        // the item's mutex across it, and never persist its answer.
        let granted = query(&world, &snapshot);
        let current = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if resolve(current.item.id).is_none() {
            return self.entity.is_fire_immune();
        }
        finish_registered_item_fire_query(
            inherent,
            &snapshot,
            &current,
            granted,
            !self.entity.is_removed() && Arc::ptr_eq(&world, &self.entity.world.load_full()),
        )
    }

    fn ignore_explosion(
        &self,
        explosion: &crate::world::Explosion<'_>,
        world: &crate::world::World,
    ) -> bool {
        if let Some(hook) = ITEM_EXPLOSION_IMMUNITY.get() {
            let snapshot = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if !snapshot.is_empty() && hook(&self.entity.world.load(), &snapshot) {
                return true;
            }
        }
        !explosion.should_affect_blocklike_entities(world)
    }

    fn dampens_vibrations(&self) -> bool {
        self.item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_DAMPENS_VIBRATIONS)
    }

    /// Vanilla `ItemEntity.getOwner`: the thrower.
    fn get_owner_entity(&self) -> Option<Arc<dyn EntityBase>> {
        let uuid = self.get_thrower()?;
        let world = self.entity.world.load();
        world.get_entity_by_uuid(uuid).or_else(|| {
            world
                .get_player_by_uuid(uuid)
                .map(|player| player as Arc<dyn EntityBase>)
        })
    }

    fn is_trivially_isolated(&self) -> bool {
        if self.resting_block_gen.load(Relaxed) == u64::MAX
            || self.mergeable_item_id.load(Relaxed) == 0
        {
            return false;
        }
        let entity = &self.entity;
        let next_tick = entity.tick_count.load(Relaxed).wrapping_add(1);
        if next_tick % 40 == 0
            && !self.resting_merged.load(Relaxed)
            && self.mergeable_item_id().is_some()
        {
            return false;
        }
        let age = self.item_age.load(Relaxed);
        if age != INFINITE_LIFETIME && age >= LIFETIME - 1 {
            return false;
        }
        let world = entity.world.load();
        let Some(pos) = self.resting_pos(&world) else {
            return false;
        };
        !self
            .item_tick
            .load()
            .is_some_and(|hook| hook.applies(pos.y))
            && pos.y >= f64::from(ITEM_BELOW_MAX_Y.load(Relaxed))
    }

    fn tick_isolated(&self, _caller: &dyn EntityBase, _server: &Server) {
        self.decrement_pickup_delay();
        let age = self.item_age.load(Relaxed);
        if age != INFINITE_LIFETIME {
            self.item_age.store(age + 1, Relaxed);
        }
    }

    fn try_sleep_schedule(
        &self,
        world: &World,
        current_tick: u64,
    ) -> Option<crate::world::sleeping_entities::SleepSchedule> {
        if self.resting_block_gen.load(Relaxed) == u64::MAX
            || self.mergeable_item_id.load(Relaxed) == 0
        {
            return None;
        }
        let pickup_delay = self.pickup_delay.load(Relaxed);
        if pickup_delay != 0 && pickup_delay != INFINITE_PICKUP_DELAY {
            return None;
        }
        let age = self.item_age.load(Relaxed);
        let despawn_wake_tick = if age == INFINITE_LIFETIME {
            u64::MAX
        } else {
            let remaining = i64::from(LIFETIME - 1) - i64::from(age);
            if remaining <= 0 {
                return None;
            }
            current_tick.saturating_add(u64::try_from(remaining).unwrap_or(0))
        };
        let pos = self.resting_pos(world)?;
        if self
            .item_tick
            .load()
            .is_some_and(|hook| hook.applies(pos.y))
            || pos.y < f64::from(ITEM_BELOW_MAX_Y.load(Relaxed))
        {
            return None;
        }
        let merge_wake_tick =
            if !self.resting_merged.load(Relaxed) && self.mergeable_item_id().is_some() {
                let tc = self.entity.tick_count.load(Relaxed);
                let rem = tc.rem_euclid(40);
                let ticks_until_merge =
                    u64::from(u32::try_from((39 - rem).rem_euclid(40)).unwrap_or(0));
                if ticks_until_merge == 0 {
                    return None;
                }
                current_tick.saturating_add(ticks_until_merge)
            } else {
                u64::MAX
            };
        let wake_tick = despawn_wake_tick.min(merge_wake_tick);
        if wake_tick <= current_tick {
            return None;
        }
        Some(crate::world::sleeping_entities::SleepSchedule {
            wake_tick,
            player_proximity: None,
        })
    }

    fn catch_up_sleep(&self, current_tick: u64) {
        if let Some(elapsed) = self.entity.claim_sleep_elapsed(current_tick)
            && elapsed > 0
        {
            let delta = i32::try_from(elapsed).unwrap_or(i32::MAX);
            self.entity.tick_count.fetch_add(delta, Relaxed);
            let age = self.item_age.load(Relaxed);
            if age != INFINITE_LIFETIME {
                self.item_age.store(age.saturating_add(delta), Relaxed);
            }
        }
    }

    fn audited_reach(&self) -> Option<AuditedReach> {
        let entity = &self.entity;
        let world = entity.world.load();
        if let Some(pos) = self.resting_pos(&world) {
            let next_tick = entity.tick_count.load(Relaxed).wrapping_add(1);
            let entities = if next_tick % 40 == 0
                && !self.resting_merged.load(Relaxed)
                && self.mergeable_item_id().is_some()
            {
                MERGE_DISTANCE
            } else {
                -1.0
            };
            let y = pos.y;
            return Some(AuditedReach {
                bounding_box: entity.bounding_box.load(),
                motion: (0.0, 0.0),
                entities,
                players: 0.0,
                block_reads: 1.0,
                route: None,
                changes_blocks: false,
                pushable: false,
                full_column_block_reads: false,
                global: self.item_tick.load().is_some_and(|hook| hook.applies(y))
                    || y < f64::from(ITEM_BELOW_MAX_Y.load(Relaxed)),
                links: entity_islands::links_of_simple(self),
            });
        }
        let pushes =
            super::MAX_PUSH_OUT_SPEED + super::max_fluid_push_speed(world.dimension.fast_lava);
        let velocity = entity.velocity.load();
        let horizontal = velocity.x.hypot(velocity.z) + pushes;
        let vertical = velocity.y.abs() + pushes + self.get_gravity() + SURFACE_UPWARD_ACCELERATION;
        let mut links = entity_islands::links_of_simple(self);
        // Entering water splashes, wherever the item ends up.
        if world.has_game_event_listeners.load(Relaxed) {
            let moved = entity
                .bounding_box
                .load()
                .expand(horizontal, vertical, horizontal);
            super::mob::game_event_listener_links(&world, false, &moved, &mut links);
        }
        let next_tick = entity.tick_count.load(Relaxed).wrapping_add(1);
        let on_ground = entity.on_ground.load(Relaxed);
        let moved_block =
            BlockPos::floored_v(entity.last_pos.load()) != BlockPos::floored_v(entity.pos.load());
        let will_merge = !on_ground
            || velocity.horizontal_length_squared() > 1.0e-5
            || moved_block
            || next_tick % 40 == 0;
        let moved_box = entity
            .bounding_box
            .load()
            .expand(horizontal, vertical, horizontal);
        let entities = if will_merge
            || (world.collidable_entity_count.load(Relaxed) > 0
                && world.has_collidable_entity_near(&moved_box.expand(1.0, 1.0, 1.0)))
        {
            MERGE_DISTANCE
        } else {
            -1.0
        };
        let mut reach = AuditedReach {
            bounding_box: entity.bounding_box.load(),
            motion: (horizontal, vertical),
            entities,
            players: 0.0,
            block_reads: 2.0,
            route: None,
            changes_blocks: false,
            pushable: false,
            full_column_block_reads: false,
            global: self
                .item_tick
                .load()
                .is_some_and(|hook| hook.applies(entity.pos.load().y - vertical))
                || entity.pos.load().y < f64::from(ITEM_BELOW_MAX_Y.load(Relaxed))
                || (ITEM_VOID_HOOK.get().is_some()
                    && entity.pos.load().y - vertical < f64::from(world.dimension.min_y) - 64.0),
            links,
        };
        reach.scan_contact_blocks(&world);
        Some(reach)
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let entity = &self.entity;
        let mut known_non_empty = false;
        if let Some(hook) = self.item_tick.load()
            && hook.applies(entity.pos.load().y)
            && !entity.is_removed()
        {
            let (is_empty, matches_stack) = {
                let stack = self
                    .item_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (
                    stack.is_empty(),
                    !stack.is_empty() && stack.item.id == hook.item_id,
                )
            };
            if is_empty {
                let _mutation = entity.checkpoint_mutation();
                entity.remove();
                return;
            }
            if matches_stack {
                // Callbacks can acquire their own checkpoint and inventory locks.
                (hook.run)(hook.item_id, self);
                if entity.is_removed() {
                    return;
                }
            } else {
                known_non_empty = true;
            }
        }

        let _mutation = entity.checkpoint_mutation();
        if !known_non_empty
            && self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            entity.remove();
            return;
        }

        let below_max_y = ITEM_BELOW_MAX_Y.load(Relaxed);
        if below_max_y > i32::MIN
            && entity.pos.load().y < f64::from(below_max_y)
            && let Some(hook) = ITEM_BELOW_HOOK.get()
            && hook(&entity.world.load_full(), self)
        {
            entity.remove();
            return;
        }

        let world = entity.world.load();
        let packed_section = entity.packed_section_pos.load(Relaxed);
        let block_gen = world.section_block_change_gen(packed_section);
        if self.resting_block_gen.load(Relaxed) == block_gen && self.can_rest(&world) {
            let tick_count = entity.tick_count.load(Relaxed);
            self.decrement_pickup_delay();
            let _ = self.process_age_and_merge_inner(tick_count, 40, true);
            return;
        }
        if self.resting_block_gen.load(Relaxed) != u64::MAX {
            self.resting_block_gen.store(u64::MAX, Relaxed);
            self.resting_merged.store(false, Relaxed);
        }

        // Vanilla `super.tick()`: `xo/yo/zo`, fluids, fire, portals and the void.
        entity.tick(caller, server);
        if entity.removed.load(Relaxed) {
            return;
        }

        self.decrement_pickup_delay();

        let original_velo = entity.velocity.load();
        entity
            .velocity
            .store(self.apply_fluid_drag_or_gravity(original_velo));

        self.update_no_physics_and_push_out(caller);

        let move_velo = entity.velocity.load(); // In case push_out_of_blocks modifies it

        let moved = self.should_tick_move(move_velo);
        if moved {
            self.move_and_apply_friction(caller, move_velo);
        }

        if self.process_age_and_merge() {
            self.mark_needs_sync(caller, original_velo, moved);
            let post_section = entity.packed_section_pos.load(Relaxed);
            if moved
                && post_section == packed_section
                && world.section_block_change_gen(post_section) == block_gen
                && self.can_rest(&world)
                && world
                    .is_box_pure_air(entity.bounding_box.load().expand(-1.0e-7, -1.0e-7, -1.0e-7))
            {
                self.resting_block_gen.store(block_gen, Relaxed);
            }
        }
    }

    fn teleport_with_cause(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
        cause: TeleportCause,
    ) -> Option<Vector3<f64>> {
        let position = self.entity.fire_teleport_event(position)?;
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.resting_block_gen.store(u64::MAX, Relaxed);
        self.resting_merged.store(false, Relaxed);
        // Vanilla `ItemEntity.teleport`: merge at the destination, as itself or as the
        // copy made when the item changed world.
        match self
            .entity
            .teleport_and_return(position, yaw, pitch, &world, cause)?
        {
            Teleported::WithinWorld => self.merge_with_neighbours(),
            Teleported::ToWorld(transferred) => {
                if let Some(new_item) = transferred.cast_any().downcast_ref::<Self>() {
                    new_item.merge_with_neighbours();
                }
            }
        }
        Some(position)
    }

    fn init_data_tracker(&self) {
        let stack = {
            let stack = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The host also calls this after replacing an item's stack.
            self.item_tick.store(item_tick_hook(&stack));
            stack.clone()
        };
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::item::ITEM,
            ItemStackSerializer::from(stack),
        );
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
        // Vanilla `ItemEntity.hurtServer`.
        let entity = &self.entity;
        let _mutation = entity.checkpoint_mutation();
        if entity.is_invulnerable_to(&damage_type, cause) {
            return false;
        }
        let world = entity.world.load_full();
        if !world.level_info.load().game_rules.mob_griefing
            && cause.is_some_and(|cause| cause.get_mob().is_some())
        {
            return false;
        }
        // E.g. netherite ignores fire, the nether star explosions.
        let can_be_hurt = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .can_be_hurt_by(damage_type);
        if !can_be_hurt {
            return false;
        }
        if self.loss_vetoed(&world, ItemLossCause::Damage(damage_type)) {
            return false;
        }

        let damage = match world.plugin_event(|| {
            crate::plugin::api::events::entity::entity_damage::EntityDamageEvent::new(
                world.clone(),
                entity.entity_id,
                damage_type,
                amount,
            )
            .with_source(
                cause.map(|entity| entity.get_entity().entity_id),
                source.map(|entity| entity.get_entity().entity_id),
            )
        }) {
            Some(event) if event.cancelled => return false,
            Some(event) => event.damage,
            None => amount,
        };

        // Vanilla `markHurt`: resend the motion.
        entity.velocity_dirty.store(true, Ordering::SeqCst);

        // Vanilla keeps item health as an int: `(int)(health - damage)`.
        let destroyed = loop {
            let current = self.health.load(Relaxed);
            let new = (current - damage).trunc();
            if self
                .health
                .compare_exchange(current, new, AcqRel, Relaxed)
                .is_ok()
            {
                break current > 0.0 && new <= 0.0;
            }
        };

        world.emit_game_event(GameEvent::EntityDamage.name(), entity.pos.load());
        if destroyed {
            self.on_destroyed(&world, damage_type);
            entity.remove();
        }
        true
    }

    fn tick_in_void(&self, _caller: &dyn EntityBase) {
        let world = self.entity.world.load_full();
        if ITEM_VOID_HOOK.get().is_some_and(|hook| hook(&world, self)) {
            return;
        }
        if !self.loss_vetoed(&world, ItemLossCause::Void) {
            self.entity.remove();
        }
    }

    fn receives_player_touch(&self) -> bool {
        true
    }

    fn on_player_collision(&self, player: &Arc<Player>) {
        // Vanilla `playerTouch`: pickup only when `pickupDelay == 0`.
        if self.pickup_delay.load(Ordering::Relaxed) != 0 {
            return;
        }

        // No event while the pickup cannot happen, this runs every tick of contact.
        let (item_name, count) = {
            let stack = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !pickup_candidate(
                &stack,
                self.entity.is_removed(),
                ITEM_PICKUP_HOOK.get().is_some(),
                player.is_creative(),
                || player.inventory.can_hold_any(&stack),
            ) {
                return;
            }
            (stack.item.registry_key.to_string(), stack.item_count)
        };
        if self.entity.world.load().cancelled_by_plugin(|| {
            crate::plugin::api::events::entity::entity_pickup_item::EntityPickupItemEvent::new(
                player.entity_id(),
                item_name,
                count,
            )
        }) {
            return;
        }

        // No entity or inventory locks are held across the callback: a
        // durable transfer needs to acquire its own exclusive fences.
        if ITEM_PICKUP_HOOK
            .get()
            .is_some_and(|hook| hook(self, player))
        {
            return;
        }
        let _mutation = self.entity.checkpoint_mutation();
        if self.pickup_delay.load(Ordering::Relaxed) != 0 {
            return;
        }
        // Inserted in place under the lock; an empty stack was already destroyed or merged away.
        let (item_id, count_before, inserted, count_after, is_empty) = {
            let mut stack = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A plugin or another thread may have removed the entity while the event fired.
            if stack.is_empty()
                || self.entity.removed.load(Ordering::SeqCst)
                || !(player.is_creative() || player.inventory.can_hold_any(&stack))
            {
                return;
            }
            let (item_id, count_before) = (stack.item.id, stack.item_count);
            let inserted = player.inventory.insert_stack_anywhere(&mut stack);
            // Vanilla `Inventory.add`: the loop ends on a pass that inserts nothing, so creative
            // voids whatever is left of a stack that did not fully fit, even after a partial insert.
            if !stack.is_empty() && player.is_creative() {
                stack.set_count(0);
            }
            self.refresh_mergeable_cache(&stack);
            (
                item_id,
                count_before,
                inserted,
                stack.item_count,
                stack.is_empty(),
            )
        };

        if inserted || player.is_creative() {
            // TODO: vanilla `playerTouch` reports the full original count (stat and pickup animation) even when
            // only part fit, so the rest is counted again on the next touch. Here only the removed part counts.
            // A creative stack that fit nowhere is voided, so `count_after` is already 0.
            let amount_picked_up = count_before - count_after;

            if amount_picked_up > 0 {
                if inserted
                    && let Some(thrower) = self
                        .get_thrower()
                        .and_then(|uuid| self.entity.world.load().get_entity_by_uuid(uuid))
                {
                    player.trigger_advancement(AdvancementTrigger::ThrownItemPickedUpByPlayer {
                        thrower_type: format!(
                            "minecraft:{}",
                            thrower.get_entity().entity_type.resource_name
                        ),
                    });
                }
                player.increment_stat(
                    StatisticCategory::PickedUp,
                    item_id as i32,
                    amount_picked_up as i32,
                );
            }

            player
                .living_entity
                .send_pickup_animation(&self.entity, amount_picked_up.into());

            player
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();

            if is_empty {
                self.entity.remove();
            } else {
                self.on_count_changed();
            }
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn get_item_entity(&self) -> Option<&ItemEntity> {
        Some(self)
    }

    fn get_gravity(&self) -> f64 {
        0.04
    }

    fn bedrock_y_offset(&self) -> f64 {
        0.125
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        let item = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item_compound) = item.to_nbt() {
            nbt.put_compound("Item", item_compound);
        }

        // Vanilla writes these as shorts: `(short) this.age` / `(short) this.pickupDelay`.
        nbt.put_short("Age", self.item_age.load(Ordering::Relaxed) as i16);
        nbt.put_short(
            "PickupDelay",
            self.pickup_delay.load(Ordering::Relaxed) as i16,
        );
        nbt.put_short("Health", self.health.load(Relaxed) as i16);
        if let Some(thrower) = self.get_thrower() {
            nbt.put_uuid("Thrower", thrower);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.resting_block_gen.store(u64::MAX, Relaxed);
        self.resting_merged.store(false, Relaxed);
        self.store_thrower(nbt.get_uuid("Thrower"));
        // Restore the item stack from the "Item" compound
        if let Some(item_compound) = nbt.get_compound("Item")
            && let Some(stack) = ItemStack::read_item_stack(item_compound)
        {
            // `new_empty` had no item yet to derive this from.
            self.set_item_stack(stack);
        }

        // Vanilla stores `Age` / `PickupDelay` as shorts, including -32768 and -6000.
        self.item_age.store(
            i32::from(nbt.get_numeric_short("Age").unwrap_or(0)),
            Ordering::Relaxed,
        );
        self.pickup_delay.store(
            i32::from(nbt.get_numeric_short("PickupDelay").unwrap_or(0)),
            Ordering::Relaxed,
        );

        // Vanilla stores Health as a short
        if let Some(health) = nbt.get_numeric_short("Health") {
            self.health.store(health as f32, Relaxed);
        }
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn send_bedrock_spawn_packets(
        &self,
        client: &crate::net::bedrock::BedrockClient,
        send: &mut dyn FnMut(bytes::Bytes),
    ) {
        let entity = &self.entity;
        let runtime_id = entity.entity_id as u64;
        let data = {
            let item_stack = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let packet = CAddItemActor {
                target_actor_id: VarLong(runtime_id as i64),
                target_runtime_id: VarULong(runtime_id),
                item: ItemStackWrapper::from(&*item_stack),
                position: self.bedrock_pos().to_f32_lossy(),
                velocity: entity.velocity.load().to_f32_lossy(),
                entity_data: entity.bedrock_metadata(),
                is_from_fishing: false,
            };
            client.serialize_packet(&packet).ok()
        };
        if let Some(data) = data {
            send(data);
        }
    }

    fn send_java_spawn_packets(
        &self,
        client: &crate::net::java::JavaClient,
        send: &mut dyn FnMut(bytes::Bytes),
    ) {
        let spawn_packet = self.entity.create_spawn_packet();
        if let Ok(data) = client.serialize_packet(&spawn_packet) {
            send(data);
        }

        let metadata = Metadata::new(
            pumpkin_data::tracked_data::item::ITEM,
            ItemStackSerializer::from(
                self.item_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
        );
        let mut data = Vec::new();
        if metadata
            .write(&mut data, &pumpkin_data::packet::CURRENT_MC_VERSION)
            .is_ok()
        {
            data.push(255);
            let meta_packet = CSetEntityMetadata::new(self.entity.entity_id.into(), data.into());
            if let Ok(meta_data) = client.serialize_packet(&meta_packet) {
                send(meta_data);
            }
        }
    }
}
