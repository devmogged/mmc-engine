use std::sync::{
    Arc, Mutex, OnceLock, PoisonError, TryLockError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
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

pub struct InteractionEntity {
    pub entity: Entity,
    pub width: Mutex<f32>,
    pub height: Mutex<f32>,
    pub response: AtomicBool,
    pub attack: Mutex<Option<PlayerAction>>,
    pub interaction: Mutex<Option<PlayerAction>>,
    behavior: OnceLock<Arc<dyn InteractionBehavior>>,
    named_entity_type: OnceLock<String>,
    activity: Mutex<()>,
    pending_removal: Mutex<Option<RemovalReason>>,
    passenger_limit: AtomicUsize,
    projectile: OnceLock<ProjectileOwner>,
    arrow: AtomicBool,
    rider_input: Mutex<Option<(i32, i64, i32)>>,
    consumption: OnceLock<QueuedConsumption>,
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
            width: Mutex::new(width),
            height: Mutex::new(height),
            response: AtomicBool::new(false),
            attack: Mutex::new(None),
            interaction: Mutex::new(None),
            behavior: OnceLock::new(),
            named_entity_type: OnceLock::new(),
            activity: Mutex::new(()),
            pending_removal: Mutex::new(None),
            passenger_limit: AtomicUsize::new(0),
            projectile: OnceLock::new(),
            arrow: AtomicBool::new(false),
            rider_input: Mutex::new(None),
            consumption: OnceLock::new(),
        })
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
        *carrier.width.lock().unwrap_or_else(PoisonError::into_inner) = 0.0;
        *carrier
            .height
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = 0.0;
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
        *self
            .rider_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((rider, tick, keys));
    }

    /// Input is usable in the submission tick and the next tick, allowing
    /// either entity tick order without continuing an abandoned command.
    pub fn rider_input(&self, rider: i32) -> Option<i32> {
        let now = self.entity.world.load().get_world_age();
        let frame = *self
            .rider_input
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        frame.and_then(|(id, tick, keys)| {
            (id == rider && now >= tick && now.saturating_sub(tick) <= 1).then_some(keys)
        })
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
        let activity = match self.activity.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            // A callback may discard its own carrier. Let that callback finish first.
            Err(TryLockError::WouldBlock) => return,
        };
        let reason = self
            .pending_removal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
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
        *self
            .width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_width(&self, width: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        *self
            .width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = width;
        self.update_dimensions();
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::interaction::WIDTH, width);
    }

    pub fn get_height(&self) -> f32 {
        *self
            .height
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_height(&self, height: f32) {
        let _mutation = self.entity.checkpoint_mutation();
        *self
            .height
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = height;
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
        let width = *self
            .width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let height = *self
            .height
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.entity
            .set_default_dimensions(EntityDimensions::new(width, height, height * 0.85));
    }

    pub fn get_last_attacker(&self) -> Option<PlayerAction> {
        *self
            .attack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn get_target(&self) -> Option<PlayerAction> {
        *self
            .interaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        nbt.put_float(
            "width",
            *self
                .width
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        nbt.put_float(
            "height",
            *self
                .height
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        nbt.put_bool("response", self.response.load(Ordering::Relaxed));

        let attack = *self
            .attack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(attack) = attack {
            nbt.put("attack", NbtTag::Compound(attack.to_nbt()));
        }

        let interaction = *self
            .interaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

        *self
            .width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = width;
        *self
            .height
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = height;
        self.response.store(response, Ordering::Relaxed);
        self.update_dimensions();
        if let Some(pending) = QueuedConsumption::read(nbt) {
            let _ = self.consumption.set(pending);
        }

        if let Some(attack_compound) = nbt.get_compound("attack") {
            *self
                .attack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                PlayerAction::from_nbt(attack_compound);
        } else {
            *self
                .attack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }

        if let Some(interaction_compound) = nbt.get_compound("interaction") {
            *self
                .interaction
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                PlayerAction::from_nbt(interaction_compound);
        } else {
            *self
                .interaction
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
        let width = *self
            .width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let height = *self
            .height
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
            *self
                .attack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PlayerAction {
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
        *self
            .interaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PlayerAction {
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
        *carrier
            .pending_removal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason);
        carrier.deliver_removal();
    }
}

fn as_interaction(entity: &dyn EntityBase) -> Option<&InteractionEntity> {
    if entity.get_entity().entity_type.id != pumpkin_data::entity::EntityType::INTERACTION.id {
        return None;
    }
    entity.cast_any().downcast_ref::<InteractionEntity>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use pumpkin_data::entity::EntityType;

    struct Combat;

    impl InteractionBehavior for Combat {
        fn loaded(&self, _: &InteractionEntity) {}
        fn tick(&self, _: &InteractionEntity) {}
        fn interact(&self, _: &InteractionEntity, _: &Player) -> bool {
            false
        }
        fn removed(&self, _: &InteractionEntity, _: RemovalReason) {}
        fn accepts_damage(&self) -> bool {
            true
        }
    }

    #[derive(Default)]
    struct RegionCombat {
        hits: Mutex<Vec<(f32, Option<usize>)>>,
    }

    impl InteractionBehavior for RegionCombat {
        fn loaded(&self, _: &InteractionEntity) {}
        fn tick(&self, _: &InteractionEntity) {}
        fn interact(&self, _: &InteractionEntity, _: &Player) -> bool {
            false
        }
        fn removed(&self, _: &InteractionEntity, _: RemovalReason) {}
        fn accepts_damage(&self) -> bool {
            true
        }
        fn damage_region(
            &self,
            _: &InteractionEntity,
            amount: f32,
            _: DamageType,
            _: Option<Vector3<f64>>,
            _: Option<&dyn EntityBase>,
            _: Option<&dyn EntityBase>,
            region: Option<usize>,
        ) -> bool {
            self.hits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((amount, region));
            true
        }
    }

    #[tokio::test]
    async fn native_damage_keeps_region_and_rejects_invalid_amounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let carrier = InteractionEntity::new(Entity::new(
            world,
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        let combat = Arc::new(RegionCombat::default());
        carrier.attach(combat.clone());
        let actor = carrier.as_ref();
        assert!(actor.damage_with_region(
            actor,
            3.0,
            DamageType::PLAYER_ATTACK,
            None,
            None,
            None,
            Some(0)
        ));
        assert!(actor.damage_with_region(actor, 7.0, DamageType::ARROW, None, None, None, Some(4)));
        assert!(actor.damage_with_context(actor, 2.0, DamageType::MAGIC, None, None, None));
        assert!(!actor.damage_with_region(
            actor,
            f32::NAN,
            DamageType::ARROW,
            None,
            None,
            None,
            Some(2)
        ));
        assert!(!actor.damage_with_region(
            actor,
            0.0,
            DamageType::ARROW,
            None,
            None,
            None,
            Some(2)
        ));
        assert_eq!(
            *combat.hits.lock().unwrap_or_else(PoisonError::into_inner),
            vec![(3.0, Some(0)), (7.0, Some(4)), (2.0, None)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn physical_combat_actors_obey_base_damage_immunity()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let carrier = InteractionEntity::new(Entity::new(
            world(&folder),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        carrier.entity.no_physics.store(false, Ordering::Relaxed);
        carrier.attach(Arc::new(RegionCombat::default()));
        let actor = carrier.as_ref();
        let hit = |damage| actor.damage_with_context(actor, 3.0, damage, None, None, None);
        carrier.entity.set_invulnerable(true);
        assert!(!hit(DamageType::ARROW));
        assert!(hit(DamageType::GENERIC_KILL));
        carrier.entity.set_invulnerable(false);
        carrier.entity.fire_immune.store(true, Ordering::Relaxed);
        assert!(!hit(DamageType::LAVA));
        assert!(hit(DamageType::ARROW));
        Ok(())
    }

    #[tokio::test]
    async fn only_physical_combat_actors_admit_explosions() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let carrier = InteractionEntity::new(Entity::new(
            world,
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        assert!(carrier.is_immune_to_explosion());
        carrier.entity.no_physics.store(false, Ordering::Relaxed);
        assert!(carrier.is_immune_to_explosion());
        carrier.attach(Arc::new(Combat));
        assert!(!carrier.is_immune_to_explosion());
        carrier.entity.no_physics.store(true, Ordering::Relaxed);
        assert!(carrier.is_immune_to_explosion());
        Ok(())
    }
}
