use crate::entity::player::Player;
use crate::entity::{
    Entity, EntityBase, LeashLink, SuspendedKnotLeash, can_have_a_leash_attached_to,
    living::LivingEntity,
};
use crate::world::World;
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::EntityType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::Taggable;
use pumpkin_util::math::boundingbox::{BoundingBox, EntityDimensions};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use tokio::sync::MutexGuard;

const CHECK_INTERVAL: i32 = 100;

pub(in crate::entity) enum KnotRestore {
    Pending,
    Invalid,
    Attached,
}

pub struct LeashKnotEntity {
    pub(crate) last_damage: std::sync::OnceLock<super::LastDamage>,
    entity: Entity,
    ticks_since_last_check: AtomicI32,
}

impl LeashKnotEntity {
    pub const OFFSET_Y: f64 = 0.375;

    pub const fn new(entity: Entity) -> Self {
        Self {
            last_damage: std::sync::OnceLock::new(),
            entity,
            ticks_since_last_check: AtomicI32::new(0),
        }
    }

    /// Attach at an active post. The entity gate excludes activation and unload
    /// while the canonical knot is resolved or created.
    pub fn with_knot(
        world: &Arc<World>,
        pos: BlockPos,
        expected: Option<i32>,
        attach: impl FnOnce(&FenceKnot<'_>) -> bool,
    ) -> Option<i32> {
        let gate = world.try_entity_checkpoint()?;
        if !Self::entity_chunk_active(world, pos)
            || !world
                .get_block_state_id_if_loaded(&pos)
                .is_some_and(is_fence)
        {
            return None;
        }
        let existing = Self::get_knot(world, pos);
        if let Some(id) = expected
            && existing
                .as_ref()
                .is_none_or(|knot| knot.get_entity().entity_id != id)
        {
            return None;
        }
        Self::attach_at(world, pos, &gate, existing, attach)
    }

    pub(in crate::entity) fn restore(
        world: &Arc<World>,
        pos: BlockPos,
        leashee: &Entity,
        suspended: Option<SuspendedKnotLeash>,
    ) -> KnotRestore {
        let Some(gate) = world.try_entity_checkpoint() else {
            return KnotRestore::Pending;
        };
        if !Self::entity_chunk_active(world, pos) {
            return KnotRestore::Pending;
        }
        let Some((state, _)) = world.with_block_checkpoint(&gate, pos, |cell| cell.state()) else {
            return KnotRestore::Pending;
        };
        if !is_fence(state) {
            return KnotRestore::Invalid;
        }

        let existing = if let Some(knot) = suspended {
            let Some(holder) = world
                .get_entity_by_uuid(knot.uuid)
                .filter(|holder| Self::is_at(holder.get_entity(), pos))
            else {
                return KnotRestore::Invalid;
            };
            Some(holder)
        } else {
            Self::get_knot(world, pos)
        };

        let source = suspended.map_or(LeashSource::Holder(None), LeashSource::Suspended);
        if Self::attach_at(world, pos, &gate, existing, |knot| {
            knot.attach_from(leashee, source, || true)
        })
        .is_some()
        {
            KnotRestore::Attached
        } else {
            KnotRestore::Pending
        }
    }

    fn entity_chunk_active(world: &World, pos: BlockPos) -> bool {
        world
            .level
            .get_entity_chunk_sync(&pos.chunk_position())
            .is_some_and(|chunk| chunk.live.load(Ordering::Acquire))
    }

    fn attach_at(
        world: &Arc<World>,
        pos: BlockPos,
        gate: &MutexGuard<'_, ()>,
        existing: Option<Arc<dyn EntityBase>>,
        attach: impl FnOnce(&FenceKnot<'_>) -> bool,
    ) -> Option<i32> {
        let created = existing.is_none();
        let entity = existing.or_else(|| Self::create_knot(world, pos))?;
        let knot = FenceKnot {
            world,
            pos,
            gate,
            entity,
        };
        if attach(&knot) {
            return Some(knot.entity.get_entity().entity_id);
        }
        if created {
            knot.entity.notify_leashee_removed();
        }
        None
    }

    fn is_at(entity: &Entity, pos: BlockPos) -> bool {
        !entity.is_removed()
            && entity.entity_type == &EntityType::LEASH_KNOT
            && entity.block_pos.load() == pos
    }

    pub fn get_knot(world: &Arc<World>, pos: BlockPos) -> Option<Arc<dyn EntityBase>> {
        let center = Vector3::new(
            f64::from(pos.0.x) + 0.5,
            f64::from(pos.0.y) + Self::OFFSET_Y,
            f64::from(pos.0.z) + 0.5,
        );

        let search_dim = EntityDimensions {
            width: 2.0,
            height: 2.0,
            eye_height: 1.0,
        };

        let search_box = BoundingBox::new_from_pos(center.x, center.y, center.z, &search_dim);
        world
            .get_entities_of_type_at_box(&search_box, |kind| kind == &EntityType::LEASH_KNOT)
            .into_iter()
            .find(|entity| Self::is_at(entity.get_entity(), pos))
    }

    fn create_knot(world: &Arc<World>, pos: BlockPos) -> Option<Arc<dyn EntityBase>> {
        let raw_pos = Vector3::new(
            f64::from(pos.0.x) + 0.5,
            f64::from(pos.0.y) + Self::OFFSET_Y,
            f64::from(pos.0.z) + 0.5,
        );

        let entity = Entity::new(world.clone(), raw_pos, &EntityType::LEASH_KNOT);
        let knot: Arc<dyn EntityBase> = Arc::new(Self::new(entity));
        world.spawn_entity(knot.clone()).then_some(knot)
    }

    pub fn play_placement_sound(entity: &Entity) {
        entity.world.load().play_sound(
            Sound::ItemLeadTied,
            SoundCategory::Neutral,
            &entity.pos.load(),
        );
    }

    fn drop_item(&self) {
        self.entity.world.load().play_sound(
            Sound::ItemLeadUntied,
            SoundCategory::Neutral,
            &self.entity.pos.load(),
        );
    }

    fn has_leashee(&self, world: &World) -> bool {
        if !self.entity.leashable_leashed_to().is_empty() {
            return true;
        }

        // Suspended mobs can move while the knot is dormant.
        let pos = self.entity.block_pos.load();
        world.entities.load().iter().any(|entity| {
            let base = entity.get_entity();
            if base.is_removed() || entity.get_mob().is_none() {
                return false;
            }
            let Some(leashed_to) = base.cold_leashed_to() else {
                return false;
            };
            let link = leashed_to
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            matches!(link.as_ref(), Some(LeashLink::SuspendedKnot(knot))
                if knot.pos == pos && knot.uuid == self.entity.entity_uuid)
        })
    }
}

fn is_fence(state: pumpkin_data::BlockStateId) -> bool {
    state
        .to_block()
        .has_tag(&pumpkin_data::tag::Block::MINECRAFT_FENCES)
}

pub struct FenceKnot<'a> {
    world: &'a World,
    pos: BlockPos,
    gate: &'a MutexGuard<'a, ()>,
    entity: Arc<dyn EntityBase>,
}

#[derive(Clone, Copy)]
enum LeashSource {
    Holder(Option<i32>),
    Suspended(SuspendedKnotLeash),
}

impl FenceKnot<'_> {
    #[must_use]
    pub fn entity(&self) -> &dyn EntityBase {
        self.entity.as_ref()
    }

    /// Compare the leash while the exact knot and fence cell cannot be removed.
    /// An absent expected holder admits a free leash, including saved restoration.
    pub fn attach(&self, leashee: &Entity, expected: Option<i32>) -> bool {
        self.attach_with(leashee, expected, || true)
    }

    /// Commit a host-owned data update immediately before replacing the live leash.
    /// The update must only write the leashee's data and leave it untouched on failure.
    pub fn attach_with(
        &self,
        leashee: &Entity,
        expected: Option<i32>,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        self.attach_from(leashee, LeashSource::Holder(expected), commit)
    }

    fn attach_from(
        &self,
        leashee: &Entity,
        source: LeashSource,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        if matches!(source, LeashSource::Holder(Some(id)) if id == self.entity.get_entity().entity_id)
            || !Arc::ptr_eq(
                &leashee.world.load(),
                &self.entity.get_entity().world.load(),
            )
            || !leashee.leave_vehicle_for_leash()
        {
            return false;
        }
        let Some((old, _)) = self
            .world
            .with_block_checkpoint(self.gate, self.pos, |cell| {
                if !cell.state().is_some_and(is_fence) {
                    return None;
                }
                let _mutation = leashee.checkpoint_mutation();
                let mut transfer = None;
                let old = leashee.swap_leash(&self.entity, |current| {
                    let matches = match source {
                        LeashSource::Holder(expected) => Entity::matches_leash(current, expected),
                        LeashSource::Suspended(expected) => {
                            matches!(current, Some(LeashLink::SuspendedKnot(knot)) if *knot == expected)
                        }
                    };
                    if !LeashKnotEntity::is_at(self.entity.get_entity(), self.pos) || !matches {
                        return false;
                    }
                    if let LeashSource::Holder(Some(_)) = source {
                        let Some(holder) = current.and_then(LeashLink::holder) else {
                            return false;
                        };
                        if let Some(player) = holder.get_player() {
                            // Departure takes this lock, and transfer can also take chunk
                            // gates. Only try the lock while the fence and leash are pinned.
                            let Ok(guard) = player.dimension_transfer.clone().try_lock_owned()
                            else {
                                return false;
                            };
                            if !std::ptr::eq(player.world().as_ref(), self.world)
                                || !self
                                    .world
                                    .players
                                    .load()
                                    .iter()
                                    .any(|active| std::ptr::eq(active.as_ref(), player))
                            {
                                return false;
                            }
                            transfer = Some(guard);
                        }
                    }
                    commit()
                });
                drop(transfer);
                old.ok()
            })
        else {
            return false;
        };
        leashee.publish_leash_change(&self.entity, old.as_ref());
        true
    }
}

use crate::server::Server;

impl EntityBase for LeashKnotEntity {
    fn ignore_explosion(
        &self,
        explosion: &crate::world::Explosion<'_>,
        world: &crate::world::World,
    ) -> bool {
        super::attachment_ignores_explosion(explosion, world)
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn notify_leashee_removed(&self) {
        let world = self.entity.world.load();
        world.discard_entity_if(self, || !self.has_leashee(&world));
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {
        if self.ticks_since_last_check.fetch_add(1, Ordering::Relaxed) < CHECK_INTERVAL {
            return;
        }
        self.ticks_since_last_check.store(0, Ordering::Relaxed);
        let world = self.entity.world.load();
        let block = world.get_block(&self.entity.block_pos.load());
        if self.entity.is_removed() || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_FENCES) {
            return;
        }
        self.entity.remove();
        self.drop_item();
    }

    fn interact(&self, player: &Arc<Player>, _item_stack: &mut ItemStack) -> bool {
        let world = player.world();

        let Some(knot) = Self::get_knot(&world, self.entity.block_pos.load())
            .filter(|knot| knot.get_entity().entity_id == self.entity.entity_id)
        else {
            return false;
        };

        let player_entity = player.get_entity();
        let mut attached_mob = false;
        for leashable in player_entity.leashable_leashed_to() {
            if leashable.get_entity().entity_type != &EntityType::INTERACTION
                && can_have_a_leash_attached_to(leashable.as_ref(), knot.as_ref())
                && leashable
                    .get_entity()
                    .leash_to_if_held_by(player_entity.entity_id, &knot)
            {
                attached_mob = true;
            }
        }

        let mut any_dropped = false;
        if !attached_mob && !player_entity.is_sneaking() {
            let player_holder = player.clone() as Arc<dyn EntityBase>;
            for mob in self.entity.leashable_leashed_to() {
                if mob.get_entity().entity_type != &EntityType::INTERACTION
                    && can_have_a_leash_attached_to(mob.as_ref(), player.as_ref())
                    && mob
                        .get_entity()
                        .leash_to_if_held_by(self.entity.entity_id, &player_holder)
                {
                    any_dropped = true;
                }
            }
        }

        if !attached_mob && !any_dropped {
            return false;
        }

        world.emit_game_event(GameEvent::BlockAttach.name(), self.entity.pos.load());
        Self::play_placement_sound(&self.entity);
        true
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if self.entity.is_invulnerable_to(&damage_type, cause) {
            return false;
        }
        if super::mob_damage_blocked(&self.entity, cause) {
            return false;
        }
        if super::kill_with_damage(self, &self.last_damage, cause) {
            self.drop_item();
        }
        true
    }

    fn can_hit(&self) -> bool {
        self.entity.is_alive()
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
