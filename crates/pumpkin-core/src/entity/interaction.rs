use std::sync::{
    Arc, Mutex, OnceLock, PoisonError, TryLockError,
    atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};
use uuid::Uuid;

use pumpkin_data::{damage::DamageType, entity::EntityType, item::Item, item_stack::ItemStack};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::{
    Hand,
    math::{boundingbox::EntityDimensions, vector3::Vector3},
};

use crate::{
    entity::{
        Entity, EntityBase, RemovalReason, living::LivingEntity, player::Player,
        projectile::owner::ProjectileOwner,
    },
    server::Server,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayerAction {
    pub player: Uuid,
    pub timestamp: i64,
}

impl PlayerAction {
    #[must_use]
    pub fn to_nbt(&self) -> NbtCompound {
        let mut compound = NbtCompound::new();
        compound.put_uuid("player", self.player);
        compound.put_long("timestamp", self.timestamp);
        compound
    }

    #[must_use]
    pub fn from_nbt(compound: &NbtCompound) -> Option<Self> {
        let player = compound.get_uuid("player")?;
        let timestamp = compound.get_long("timestamp")?;
        Some(Self { player, timestamp })
    }
}

#[derive(Default)]
struct InteractionCold {
    attack: Option<PlayerAction>,
    interaction: Option<PlayerAction>,
    pending_removal: Option<RemovalReason>,
    rider_input: Option<(i32, i64, i32)>,
}

pub struct InteractionEntity {
    pub entity: Entity,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub response: AtomicBool,
    cold: OnceLock<Box<Mutex<InteractionCold>>>,
    behavior: OnceLock<Arc<dyn InteractionBehavior>>,
    named_entity_type: OnceLock<String>,
    activity: Mutex<()>,
    passenger_limit: AtomicUsize,
    projectile: OnceLock<ProjectileOwner>,
    arrow: AtomicBool,
    consumption: OnceLock<Box<QueuedConsumption>>,
}

const QUEUED_CONSUMPTION: &str = "moddedmc:queued_consumption";

struct QueuedConsumption {
    target: Uuid,
    item: ItemStack,
}

impl QueuedConsumption {
    fn read(nbt: &NbtCompound) -> Option<Self> {
        let record = nbt.get_compound(QUEUED_CONSUMPTION)?;
        let item = ItemStack::read_item_stack(record.get_compound("item")?)?;
        LivingEntity::checkpointed_consumable_info(&item)?;
        Some(Self {
            target: record.get_uuid("target")?,
            item,
        })
    }
}

/// Optional server-side behavior for an interaction entity. The vanilla
/// carrier handles its spawn packet, saved hitbox and reach checks.
pub trait InteractionBehavior: Send + Sync {
    /// The allowed stable seats for this rider, if the behavior restricts them.
    fn passenger_seats(
        &self,
        _carrier: &InteractionEntity,
        _passenger: &dyn EntityBase,
    ) -> Option<u64> {
        None
    }

    fn loaded(&self, carrier: &InteractionEntity);
    fn tick(&self, carrier: &InteractionEntity);
    fn interact(&self, carrier: &InteractionEntity, player: &Player) -> bool;
    fn interact_at(
        &self,
        carrier: &InteractionEntity,
        player: &Player,
        _hit: Option<Vector3<f64>>,
    ) -> bool {
        self.interact(carrier, player)
    }
    fn removed(&self, carrier: &InteractionEntity, reason: RemovalReason);
    fn accepts_damage(&self) -> bool {
        false
    }
    fn damage(
        &self,
        _carrier: &InteractionEntity,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn damage_region(
        &self,
        carrier: &InteractionEntity,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        _region: Option<usize>,
    ) -> bool {
        self.damage(carrier, amount, damage_type, position, source, cause)
    }
}

impl InteractionEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        entity.no_physics.store(true, Ordering::Relaxed);
        let width = 1.0;
        let height = 1.0;
        // Vanilla `Interaction.getDimensions`: the size moves and teleports with it
        entity.set_default_dimensions(EntityDimensions::new(width, height, height * 0.85));

        Arc::new(Self {
            entity,
            width: AtomicU32::new(width.to_bits()),
            height: AtomicU32::new(height.to_bits()),
            response: AtomicBool::new(false),
            cold: OnceLock::new(),
            behavior: OnceLock::new(),
            named_entity_type: OnceLock::new(),
            activity: Mutex::new(()),
            passenger_limit: AtomicUsize::new(0),
            projectile: OnceLock::new(),
            arrow: AtomicBool::new(false),
            consumption: OnceLock::new(),
        })
    }

    #[inline]
    fn cold_lock(&self) -> Option<std::sync::MutexGuard<'_, InteractionCold>> {
        self.cold
            .get()
            .map(|cold| cold.lock().unwrap_or_else(PoisonError::into_inner))
    }

    #[inline]
    fn cold_lock_or_init(&self) -> std::sync::MutexGuard<'_, InteractionCold> {
        self.cold
            .get_or_init(|| Box::new(Mutex::new(InteractionCold::default())))
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Persist an admitted detached item until the original living recipient can run native use.
    pub fn queued_consumption_record(
        world: &Arc<crate::world::World>,
        target: &dyn EntityBase,
        item: &ItemStack,
    ) -> Option<NbtCompound> {
        let actor = target.get_entity();
        if !target.get_living_entity()?.is_alive()
            || target.is_spectator()
            || !Arc::ptr_eq(world, &actor.world.load_full())
        {
            return None;
        }
        LivingEntity::checkpointed_consumable_info(item)?;
        let carrier = Self::new(Entity::new(
            world.clone(),
            actor.pos.load(),
            &EntityType::INTERACTION,
        ));
        carrier.width.store(0.0f32.to_bits(), Ordering::Relaxed);
        carrier.height.store(0.0f32.to_bits(), Ordering::Relaxed);
        let mut nbt = NbtCompound::new();
        carrier.write_nbt(&mut nbt);
        let mut use_record = NbtCompound::new();
        use_record.put_uuid("target", actor.entity_uuid);
        use_record.put_compound("item", item.to_nbt()?);
        nbt.put_compound(QUEUED_CONSUMPTION, use_record);
        Some(nbt)
    }

    #[must_use]
    pub fn is_queued_consumption_record(nbt: &NbtCompound) -> bool {
        nbt.get_float("width") == Some(0.0)
            && nbt.get_float("height") == Some(0.0)
            && QueuedConsumption::read(nbt).is_some()
    }

    /// Store transient input for a particular rider; never persisted.
    pub fn set_rider_input(&self, rider: i32, keys: i32) {
        let tick = self.entity.world.load().get_world_age();
        self.cold_lock_or_init().rider_input = Some((rider, tick, keys));
    }

    /// Input is usable in the submission tick and the next tick, allowing
    /// either entity tick order without continuing an abandoned command.
    pub fn rider_input(&self, rider: i32) -> Option<i32> {
        let frame = self.cold_lock().and_then(|cold| cold.rider_input)?;
        let now = self.entity.world.load().get_world_age();
        let (id, tick, keys) = frame;
        (id == rider && now >= tick && now.saturating_sub(tick) <= 1).then_some(keys)
    }

    /// Configure the number of riders for a native vehicle. Zero restores vanilla admission.
    pub fn set_passenger_limit(&self, limit: usize) {
        self.passenger_limit.store(limit, Ordering::Relaxed);
    }

    pub fn set_named_entity_type(&self, kind: String) {
        let _ = self.named_entity_type.set(kind);
    }

    pub fn attach(&self, behavior: Arc<dyn InteractionBehavior>) {
        let activity = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.entity.is_removed()
            && self.behavior.set(behavior).is_ok()
            && let Some(behavior) = self.behavior.get()
        {
            self.entity.wake_from_sleep();
            behavior.loaded(self);
        }
        drop(activity);
        self.deliver_removal();
    }

    fn run<R>(&self, inactive: R, call: impl FnOnce(&dyn InteractionBehavior) -> R) -> R {
        let activity = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        let result = match self.behavior.get() {
            Some(behavior) if !self.entity.is_removed() => call(behavior.as_ref()),
            _ => inactive,
        };
        drop(activity);
        self.deliver_removal();
        result
    }

    fn deliver_removal(&self) {
        if self.cold.get().is_none() {
            return;
        }
        let activity = match self.activity.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            // A callback may discard its own carrier. Let that callback finish first.
            Err(TryLockError::WouldBlock) => return,
        };
        let reason = self
            .cold_lock()
            .and_then(|mut cold| cold.pending_removal.take());
        drop(activity);
        if let Some(reason) = reason
            && let Some(behavior) = self.behavior.get()
        {
            behavior.removed(self, reason);
        }
    }

    /// Attach owner attribution for a mod-controlled projectile's native effects.
    pub fn set_projectile_context(&self, owner: Option<Uuid>, arrow: bool) {
        let context = self.projectile.get_or_init(ProjectileOwner::none);
        if context.uuid() != owner {
            context.set_uuid(owner);
        }
        self.arrow.store(arrow, Ordering::Relaxed);
    }

    pub fn get_width(&self) -> f32 {
        f32::from_bits(self.width.load(Ordering::Relaxed))
    }

    pub fn set_width(&self, width: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        self.width.store(width.to_bits(), Ordering::Relaxed);
        self.update_dimensions();
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::WIDTH, width);
    }

    pub fn get_height(&self) -> f32 {
        f32::from_bits(self.height.load(Ordering::Relaxed))
    }

    pub fn set_height(&self, height: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        self.height.store(height.to_bits(), Ordering::Relaxed);
        self.update_dimensions();
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::HEIGHT, height);
    }

    pub fn get_response(&self) -> bool {
        self.response.load(Ordering::Relaxed)
    }

    pub fn set_response(&self, response: bool) {
        let _mutation = self.entity.checkpoint_mutation();
        self.response.store(response, Ordering::Relaxed);
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::RESPONSE, response);
    }

    pub fn update_dimensions(&self) {
        let width = self.get_width();
        let height = self.get_height();
        self.entity
            .set_default_dimensions(EntityDimensions::new(width, height, height * 0.85));
    }

    pub fn get_last_attacker(&self) -> Option<PlayerAction> {
        self.cold_lock().and_then(|cold| cold.attack)
    }

    pub fn get_target(&self) -> Option<PlayerAction> {
        self.cold_lock().and_then(|cold| cold.interaction)
    }
}

impl EntityBase for InteractionEntity {
    fn named_entity_type(&self) -> Option<&str> {
        self.named_entity_type.get().map(String::as_str)
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        self.projectile.get()
    }

    fn is_arrow_projectile(&self) -> bool {
        self.arrow.load(Ordering::Relaxed)
    }

    fn passenger_seats(&self, passenger: &dyn EntityBase) -> Option<u64> {
        self.behavior
            .get()
            .and_then(|behavior| behavior.passenger_seats(self, passenger))
    }

    fn max_passengers(&self) -> usize {
        self.passenger_limit.load(Ordering::Relaxed).max(1)
    }

    fn forced_passenger_limit(&self) -> Option<usize> {
        let limit = self.passenger_limit.load(Ordering::Relaxed);
        (limit != 0).then_some(limit)
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_float("width", self.get_width());
        nbt.put_float("height", self.get_height());
        nbt.put_bool("response", self.response.load(Ordering::Relaxed));

        let (attack, interaction) = self
            .cold_lock()
            .map_or((None, None), |cold| (cold.attack, cold.interaction));
        if let Some(attack) = attack {
            nbt.put("attack", NbtTag::Compound(attack.to_nbt()));
        }
        if let Some(interaction) = interaction {
            nbt.put("interaction", NbtTag::Compound(interaction.to_nbt()));
        }
        if let Some(use_) = self.consumption.get()
            && let Some(item) = use_.item.to_nbt()
        {
            let mut record = NbtCompound::new();
            record.put_uuid("target", use_.target);
            record.put_compound("item", item);
            nbt.put_compound(QUEUED_CONSUMPTION, record);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        let _mutation = self.entity.checkpoint_mutation();
        let width = nbt.get_float("width").unwrap_or(1.0);
        let height = nbt.get_float("height").unwrap_or(1.0);
        let response = nbt.get_bool("response").unwrap_or(false);

        self.width.store(width.to_bits(), Ordering::Relaxed);
        self.height.store(height.to_bits(), Ordering::Relaxed);
        self.response.store(response, Ordering::Relaxed);
        self.update_dimensions();
        if let Some(pending) = QueuedConsumption::read(nbt) {
            let _ = self.consumption.set(Box::new(pending));
        }

        let attack = nbt.get_compound("attack").and_then(PlayerAction::from_nbt);
        let interaction = nbt
            .get_compound("interaction")
            .and_then(PlayerAction::from_nbt);
        if attack.is_some() || interaction.is_some() {
            let mut cold = self.cold_lock_or_init();
            cold.attack = attack;
            cold.interaction = interaction;
        } else if let Some(mut cold) = self.cold_lock() {
            cold.attack = None;
            cold.interaction = None;
        }
    }

    fn is_trivially_isolated(&self) -> bool {
        self.consumption.get().is_none()
            && !self.entity.has_vehicle()
            && !self.entity.has_passengers()
    }

    fn try_sleep_schedule(
        &self,
        _world: &crate::world::World,
        _current_tick: u64,
    ) -> Option<crate::world::sleeping_entities::SleepSchedule> {
        (self.consumption.get().is_none()
            && self.behavior.get().is_none()
            && !self.entity.has_vehicle()
            && !self.entity.has_passengers())
        .then_some(crate::world::sleeping_entities::SleepSchedule {
            wake_tick: u64::MAX,
            player_proximity: None,
            wake_on_block_change: false,
        })
    }

    fn catch_up_sleep(&self, current_tick: u64) {
        if let Some(elapsed) = self.entity.claim_sleep_elapsed(current_tick) {
            self.entity
                .tick_count
                .fetch_add(elapsed as i32, Ordering::Relaxed);
        }
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {
        let Some(use_) = self.consumption.get() else {
            return;
        };
        let world = self.entity.world.load();
        let target = world
            .get_player_by_uuid(use_.target)
            .map(|player| player as Arc<dyn EntityBase>)
            .or_else(|| world.get_entity_by_uuid(use_.target));
        let Some(target) = target else {
            return;
        };
        if use_.item.item == &Item::GOLDEN_APPLE
            && let Some(villager) = target.cast_any().downcast_ref::<crate::entity::mob::zombie::zombie_villager::ZombieVillagerEntity>()
        {
            villager.cure_without_player();
        } else if let Some(living) = target.get_living_entity() {
            // The source has already exchanged the item and its native remainder.
            living.finish_detached_consumable(target.as_ref(), &use_.item);
        }
        self.entity.remove();
    }

    fn init_data_tracker(&self) {
        let width = self.get_width();
        let height = self.get_height();
        let response = self.response.load(Ordering::Relaxed);

        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::WIDTH, width);
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::HEIGHT, height);
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::RESPONSE, response);
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_pushable(&self) -> bool {
        false
    }

    fn is_pushed_by_fluids(&self) -> bool {
        false
    }

    fn can_hit(&self) -> bool {
        true
    }

    fn can_be_hit_by_projectile(&self) -> bool {
        !self.entity.is_removed()
            && self
                .behavior
                .get()
                .is_some_and(|behavior| behavior.accepts_damage())
    }

    fn is_immune_to_explosion(&self) -> bool {
        // Vanilla interaction boxes and nonphysical mod actors stay immune.
        // A physical actor with a native damage callback participates in the
        // same exposure, damage and knockback calculation as other entities.
        self.entity.no_physics.load(Ordering::Relaxed) || !self.can_be_hit_by_projectile()
    }

    fn damage_with_context(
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

    fn damage_with_region(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
        region: Option<usize>,
    ) -> bool {
        if self
            .behavior
            .get()
            .is_some_and(|behavior| behavior.accepts_damage())
        {
            return amount.is_finite()
                && amount > 0.0
                && (self.entity.no_physics.load(Ordering::Relaxed)
                    || !self.entity.is_invulnerable_to(&damage_type, cause))
                && self.run(false, |behavior| {
                    behavior.damage_region(
                        self,
                        amount,
                        damage_type,
                        position,
                        source,
                        cause,
                        region,
                    )
                });
        }
        let _mutation = self.entity.checkpoint_mutation();
        let player = source
            .or(cause)
            .and_then(|e| e.cast_any().downcast_ref::<Player>());
        if let Some(player) = player {
            let timestamp = self.entity.world.load().get_world_age();
            self.cold_lock_or_init().attack = Some(PlayerAction {
                player: player.gameprofile.id,
                timestamp,
            });
        }
        false
    }

    fn interact(&self, player: &Arc<Player>, _item_stack: &mut ItemStack) -> bool {
        if self.behavior.get().is_some() {
            return self.run(false, |behavior| behavior.interact(self, player));
        }
        let _mutation = self.entity.checkpoint_mutation();
        let timestamp = self.entity.world.load().get_world_age();
        self.cold_lock_or_init().interaction = Some(PlayerAction {
            player: player.gameprofile.id,
            timestamp,
        });
        true
    }

    fn interact_with_hand(&self, player: &Arc<Player>, _: &mut ItemStack, _: Hand) -> Option<bool> {
        self.behavior.get()?;
        Some(self.run(false, |behavior| behavior.interact(self, player)))
    }

    fn interact_with_hand_at(
        &self,
        player: &Arc<Player>,
        _: &mut ItemStack,
        _: Hand,
        hit: Option<Vector3<f64>>,
    ) -> Option<bool> {
        self.behavior.get()?;
        Some(self.run(false, |behavior| behavior.interact_at(self, player, hit)))
    }
}

pub fn tick_behavior(entity: &dyn EntityBase) {
    if let Some(carrier) = as_interaction(entity)
        && carrier.behavior.get().is_some()
    {
        // Damage callbacks may re-enter the carrier. Run native environmental
        // checks on the serial world thread before taking its behavior lock.
        if carrier.can_be_hit_by_projectile() {
            carrier.entity.base_tick(entity);
            carrier.entity.tick_block_collisions(entity);
        }
        carrier.run((), |behavior| behavior.tick(carrier));
    }
}

pub fn begin_unload(entity: &dyn EntityBase) {
    if let Some(carrier) = as_interaction(entity) {
        let _activity = carrier
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = carrier
            .entity
            .removal_reason
            .compare_exchange(None, Some(RemovalReason::UnloadedToChunk));
    }
}

pub fn finish_removal(entity: &dyn EntityBase, reason: RemovalReason) {
    if let Some(carrier) = as_interaction(entity) {
        carrier.cold_lock_or_init().pending_removal = Some(reason);
        carrier.deliver_removal();
    }
}

fn as_interaction(entity: &dyn EntityBase) -> Option<&InteractionEntity> {
    if entity.get_entity().entity_type.id != pumpkin_data::entity::EntityType::INTERACTION.id {
        return None;
    }
    entity.cast_any().downcast_ref::<InteractionEntity>()
}
