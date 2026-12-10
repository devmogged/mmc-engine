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
    entity: Entity,
    ticks_since_last_check: AtomicI32,
}

impl LeashKnotEntity {
    pub const OFFSET_Y: f64 = 0.375;

    pub const fn new(entity: Entity) -> Self {
        Self {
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
        let world = self.entity.world.load();
        if !world.level_info.load().game_rules.mob_griefing
            && cause.is_some_and(|cause| cause.get_mob().is_some())
        {
            return false;
        }
        if !self.entity.is_removed() {
            self.entity.remove();
            world.emit_game_event(GameEvent::EntityDie.name(), self.entity.pos.load());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        LeashTick,
        ai::test_support,
        r#type::{from_type, load_entity_from_nbt},
    };
    use crate::world::DISCARD_LEASH_CONTENTION;
    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_nbt::tag::NbtTag;
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};
    use std::{sync::mpsc, time::Duration};
    use uuid::Uuid;

    #[tokio::test]
    async fn fence_attachment_without_knot_id_rejects_the_current_knot()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let post = BlockPos::new(8, 64, 8);
        let other_post = BlockPos::new(10, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(post.chunk_position(), ChunkData::empty_sync(0, 0));
        let chunk = world.level.get_entity_chunk(post.chunk_position()).await;
        assert!(world.activate_entity_chunk(&chunk).await.is_some());
        for pos in [post, other_post] {
            world.set_block_state(&pos, Block::OAK_FENCE.default_state.id, BlockFlags::empty());
        }

        let actor = from_type(
            &EntityType::INTERACTION,
            Vector3::new(7.5, 64., 8.5),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(actor.clone()));
        let leashee = actor.get_entity();
        let id = LeashKnotEntity::with_knot(&world, post, None, |knot| knot.attach(leashee, None))
            .ok_or("initial knot was not attached")?;
        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, None, |knot| {
                knot.attach_with(leashee, Some(id), || {
                    panic!("the current knot must reject the data write")
                })
            }),
            None
        );
        assert_eq!(
            leashee
                .get_leash_holder()
                .map(|holder| holder.get_entity().entity_id),
            Some(id)
        );

        let moved = LeashKnotEntity::with_knot(&world, other_post, None, |knot| {
            knot.attach(leashee, Some(id))
        })
        .ok_or("leash did not move to the other post")?;
        assert_ne!(moved, id);
        assert_eq!(
            leashee
                .get_leash_holder()
                .map(|holder| holder.get_entity().entity_id),
            Some(moved)
        );
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn exact_fence_attachment_rejects_a_detached_player_with_a_live_weak_link()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let post = BlockPos::new(8, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(post.chunk_position(), ChunkData::empty_sync(0, 0));
        let chunk = world.level.get_entity_chunk(post.chunk_position()).await;
        assert!(world.activate_entity_chunk(&chunk).await.is_some());
        world.set_block_state(
            &post,
            Block::OAK_FENCE.default_state.id,
            BlockFlags::empty(),
        );

        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "LeashHolder")?;
        let actor = from_type(
            &EntityType::INTERACTION,
            Vector3::new(7.5, 64., 8.5),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(actor.clone()));
        let leashee = actor.get_entity();
        let holder: Arc<dyn EntityBase> = player.clone();
        assert!(leashee.attach_leash(&holder));
        leashee.set_custom_data("test", "saved_post", NbtTag::Int(0));

        assert!(world.remove_player(&player, false).await.is_some());
        assert!(world.get_player_by_id(player.entity_id()).is_none());
        assert!(!player.get_entity().is_removed());
        assert!(leashee.get_leash_holder().is_some());
        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, None, |knot| {
                knot.attach_with(leashee, Some(player.entity_id()), || {
                    leashee.set_custom_data("test", "saved_post", NbtTag::Int(post.0.x));
                    true
                })
            }),
            None
        );
        assert_eq!(
            leashee.get_custom_data("test", "saved_post"),
            Some(NbtTag::Int(0))
        );
        assert!(
            leashee
                .get_leash_holder()
                .is_some_and(|current| Arc::ptr_eq(&current, &holder))
        );
        assert!(LeashKnotEntity::get_knot(&world, post).is_none());
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn fence_attachment_serializes_saved_data_with_leashee_discard()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let post = BlockPos::new(8, 64, 8);
        let other_post = BlockPos::new(10, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(post.chunk_position(), ChunkData::empty_sync(0, 0));
        let chunk = world.level.get_entity_chunk(post.chunk_position()).await;
        assert!(world.activate_entity_chunk(&chunk).await.is_some());
        for pos in [post, other_post] {
            world.set_block_state(&pos, Block::OAK_FENCE.default_state.id, BlockFlags::empty());
        }

        let actor = from_type(
            &EntityType::INTERACTION,
            Vector3::new(7.5, 64., 8.5),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(actor.clone()));
        let leashee = actor.get_entity();
        let id = std::thread::scope(|scope| {
            LeashKnotEntity::with_knot(&world, post, None, |knot| {
                knot.attach_with(leashee, None, || {
                    // Discard starts after the liveness check, at the saved-data write.
                    let (contended, contention) = mpsc::channel();
                    let world = world.as_ref();
                    let actor = actor.as_ref();
                    scope.spawn(move || {
                        DISCARD_LEASH_CONTENTION.set(Some(contended));
                        assert!(world.discard_entity(actor));
                    });
                    assert!(
                        contention.recv_timeout(Duration::from_secs(10)).is_ok(),
                        "discard never waited at the leash lock"
                    );
                    assert!(!leashee.is_removed());
                    leashee.set_custom_data("test", "saved_post", NbtTag::Int(post.0.x));
                    true
                })
            })
        })
        .ok_or("attachment did not commit before discard")?;

        assert!(leashee.is_removed());
        assert_eq!(
            LeashKnotEntity::with_knot(&world, other_post, None, |knot| {
                knot.attach_with(leashee, Some(id), || {
                    leashee.set_custom_data("test", "saved_post", NbtTag::Int(other_post.0.x));
                    true
                })
            }),
            None
        );
        assert_eq!(
            leashee.get_custom_data("test", "saved_post"),
            Some(NbtTag::Int(post.0.x))
        );
        assert_eq!(
            leashee
                .get_leash_holder()
                .map(|knot| knot.get_entity().entity_id),
            Some(id)
        );
        assert!(LeashKnotEntity::get_knot(&world, other_post).is_none());
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn cross_chunk_attachment_waits_for_the_saved_knot_to_activate()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = test_support::world(&folder);
        let post = BlockPos::new(16, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(post.chunk_position(), ChunkData::empty_sync(1, 0));
        world.set_block_state(
            &post,
            Block::OAK_FENCE.default_state.id,
            BlockFlags::empty(),
        );
        let actor_chunk = world.level.get_entity_chunk(Vector2::new(0, 0)).await;
        assert!(world.activate_entity_chunk(&actor_chunk).await.is_some());

        let holder_uuid = Uuid::new_v4();
        let saved_knot = from_type(
            &EntityType::LEASH_KNOT,
            Vector3::new(16.5, 64.375, 8.5),
            &world,
            holder_uuid,
        );
        let mut record = NbtCompound::new();
        saved_knot.write_nbt(&mut record);
        let post_chunk = world.level.get_entity_chunk(post.chunk_position()).await;
        post_chunk
            .data
            .lock()
            .map_err(|_| "poisoned test chunk")?
            .push(record);

        let actor = from_type(
            &EntityType::INTERACTION,
            Vector3::new(15.5, 64., 8.5),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(actor.clone()));
        let attach = |knot: &FenceKnot<'_>| knot.attach(actor.get_entity(), None);
        assert_eq!(LeashKnotEntity::with_knot(&world, post, None, attach), None);
        assert!(LeashKnotEntity::get_knot(&world, post).is_none());
        assert!(!actor.get_entity().has_leash_data());

        assert!(world.activate_entity_chunk(&post_chunk).await.is_some());
        let knot = world
            .get_entity_by_uuid(holder_uuid)
            .ok_or("saved knot did not activate")?;
        let id = knot.get_entity().entity_id;
        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, None, attach),
            Some(id)
        );
        let knots = world.get_entities_of_type_at_box(&BoundingBox::from_block(&post), |kind| {
            kind == &EntityType::LEASH_KNOT
        });
        assert_eq!(knots.len(), 1);
        assert_eq!(
            actor
                .get_entity()
                .get_leash_holder()
                .map(|knot| knot.get_entity().entity_id),
            Some(id)
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    #[expect(clippy::too_many_lines)]
    async fn unloading_the_knot_first_preserves_a_cross_chunk_cow_leash()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = test_support::world(&folder);
        let post = BlockPos::new(16, 64, 8);
        let cow_chunk_pos = Vector2::new(0, 0);
        world
            .level
            .loaded_chunks
            .insert(post.chunk_position(), ChunkData::empty_sync(1, 0));
        world
            .level
            .loaded_chunks
            .insert(cow_chunk_pos, ChunkData::empty_sync(0, 0));
        world.set_block_state(
            &post,
            Block::OAK_FENCE.default_state.id,
            BlockFlags::empty(),
        );
        let post_chunk = world.level.get_entity_chunk(post.chunk_position()).await;
        assert!(world.activate_entity_chunk(&post_chunk).await.is_some());
        let cow_chunk = world.level.get_entity_chunk(cow_chunk_pos).await;
        assert!(world.activate_entity_chunk(&cow_chunk).await.is_some());

        let cow = from_type(
            &EntityType::COW,
            Vector3::new(15.5, 64., 8.5),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(cow.clone()));
        let base = cow.get_entity();
        base.tick_count.store(1_000, Ordering::Relaxed);
        LeashKnotEntity::with_knot(&world, post, None, |knot| knot.attach(base, None))
            .ok_or("cow did not attach to the knot")?;
        let knot = base.get_leash_holder().ok_or("knot is missing")?;
        let knot_uuid = knot.get_entity().entity_uuid;
        let old_id = knot.get_entity().entity_id;
        let old_knot = Arc::downgrade(&knot);
        drop(knot);

        let mut cow_record = NbtCompound::new();
        cow.write_nbt(&mut cow_record);
        let restored_cow_uuid = Uuid::new_v4();
        cow_record.put_uuid("UUID", restored_cow_uuid);
        let restored_cow = load_entity_from_nbt(&cow_record, Vector3::default(), &world)
            .ok_or("could not load a second cow from NBT")?;
        assert!(world.spawn_entity(restored_cow.clone()));
        let restored_base = restored_cow.get_entity();

        world
            .remove_entities_in_chunks([post.chunk_position()])
            .await;
        assert!(old_knot.upgrade().is_none());
        assert!(world.get_entity_by_uuid(base.entity_uuid).is_some());

        for tick in 1..=102 {
            base.tick_count.store(1_000 + tick, Ordering::Relaxed);
            restored_base.tick_count.store(tick, Ordering::Relaxed);
            assert!(matches!(
                base.tick_leash(cow.as_ref()),
                LeashTick::NotLeashed
            ));
            assert!(matches!(
                restored_base.tick_leash(restored_cow.as_ref()),
                LeashTick::NotLeashed
            ));
        }

        world.save().await;
        world.level.save_and_flush().await?;
        let reopened = test_support::world(&folder);
        let disk_chunk = reopened
            .level
            .get_entity_chunk_checked(cow_chunk_pos)
            .await?;
        {
            let records = disk_chunk.data.lock().map_err(|_| "poisoned disk chunk")?;
            for uuid in [base.entity_uuid, restored_cow_uuid] {
                let saved = records
                    .iter()
                    .find(|record| record.get_uuid("UUID") == Some(uuid))
                    .ok_or("cow missing from the saved region")?;
                assert_eq!(
                    saved.get("leash"),
                    Some(&NbtTag::IntArray(vec![post.0.x, post.0.y, post.0.z])),
                    "cow {uuid} lost its leash while the knot was dormant"
                );
            }
        }
        reopened.level.shutdown().await;

        assert!(crate::world::entity_islands::links_of(cow.as_ref()).contains(&old_id));
        assert!(world.activate_entity_chunk(&post_chunk).await.is_some());
        let restored = world
            .get_entity_by_uuid(knot_uuid)
            .ok_or("original knot did not reactivate")?;
        assert!(
            crate::world::entity_islands::links_of(cow.as_ref())
                .contains(&restored.get_entity().entity_id)
        );
        {
            let _checkpoint = world.try_entity_checkpoint().ok_or("checkpoint is busy")?;
            for mob in [&cow, &restored_cow] {
                assert!(matches!(
                    mob.get_entity().tick_leash(mob.as_ref()),
                    LeashTick::NotLeashed
                ));
                let mut pending = NbtCompound::new();
                mob.write_nbt(&mut pending);
                assert!(pending.get("leash").is_some());
            }
        }

        let LeashTick::CloseRange(holder) = restored_base.tick_leash(restored_cow.as_ref()) else {
            panic!("the saved cow did not restore its leash");
        };
        assert!(Arc::ptr_eq(&holder, &restored));
        assert!(restored_base.remove_leash());
        assert!(world.get_entity_by_uuid(knot_uuid).is_some());

        let LeashTick::CloseRange(holder) = base.tick_leash(cow.as_ref()) else {
            panic!("cow did not resume its leash");
        };
        assert!(Arc::ptr_eq(&holder, &restored));
        drop(holder);
        drop(restored);

        // Publishing a new attachment resets the leash's angular momentum.
        base.cold_or_init().leash_angular_momentum.store(0.25);
        assert!(matches!(
            base.tick_leash(cow.as_ref()),
            LeashTick::CloseRange(_)
        ));
        assert!(base.cold_or_init().leash_angular_momentum.load() > 0.0);
        assert_eq!(
            world
                .entities
                .load()
                .iter()
                .filter(|entity| entity.get_entity().entity_type == &EntityType::LEASH_KNOT)
                .count(),
            1
        );
        assert!(
            !world
                .entities
                .load()
                .iter()
                .any(|entity| { entity.get_entity().entity_type == &EntityType::ITEM })
        );

        world
            .remove_entities_in_chunks([post.chunk_position()])
            .await;
        assert!(base.remove_leash());
        assert!(world.activate_entity_chunk(&post_chunk).await.is_some());
        assert!(matches!(
            base.tick_leash(cow.as_ref()),
            LeashTick::NotLeashed
        ));
        assert!(!base.has_leash_data());

        LeashKnotEntity::with_knot(&world, post, None, |knot| knot.attach(base, None))
            .ok_or("cow did not attach again")?;
        world
            .remove_entities_in_chunks([post.chunk_position()])
            .await;
        assert!(world.activate_entity_chunk(&post_chunk).await.is_some());
        let original = world
            .get_entity_by_uuid(knot_uuid)
            .ok_or("knot did not reactivate before explicit removal")?;
        assert!(world.discard_entity(original.as_ref()));
        LeashKnotEntity::with_knot(&world, post, None, |knot| knot.attach(restored_base, None))
            .ok_or("replacement knot did not attach")?;
        let replacement = restored_base
            .get_leash_holder()
            .ok_or("missing replacement knot")?;
        assert_ne!(replacement.get_entity().entity_uuid, knot_uuid);
        base.tick_count.fetch_add(102, Ordering::Relaxed);
        assert!(matches!(
            base.tick_leash(cow.as_ref()),
            LeashTick::NotLeashed
        ));
        assert!(!base.has_leash_data());

        assert!(restored_base.remove_leash());
        restored_base.read_leash_data(&cow_record);
        world.set_block_state(&post, Block::AIR.default_state.id, BlockFlags::empty());
        assert!(matches!(
            restored_base.tick_leash(restored_cow.as_ref()),
            LeashTick::NotLeashed
        ));
        let mut save = NbtCompound::new();
        restored_cow.write_nbt(&mut save);
        assert!(save.get("leash").is_none());
        assert_eq!(
            world
                .entities
                .load()
                .iter()
                .filter(|entity| entity.get_entity().entity_type == &EntityType::ITEM)
                .count(),
            2,
            "a missing original knot and an invalid saved post each return one lead"
        );

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_exact_fence_attachment_rejects_a_removed_knot_or_post()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = test_support::world(&folder);
        let post = BlockPos::new(8, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(post.chunk_position(), ChunkData::empty_sync(0, 0));
        let chunk = world.level.get_entity_chunk(post.chunk_position()).await;
        assert!(world.activate_entity_chunk(&chunk).await.is_some());
        world.set_block_state(
            &post,
            Block::OAK_FENCE.default_state.id,
            BlockFlags::empty(),
        );

        let actor = || {
            let actor = from_type(
                &EntityType::INTERACTION,
                Vector3::new(7.5, 64., 8.5),
                &world,
                Uuid::new_v4(),
            );
            assert!(world.spawn_entity(actor.clone()));
            actor
        };
        let holder = actor();
        let first = actor();
        let second = actor();
        let third = actor();
        assert!(second.get_entity().attach_leash(&holder));
        let expected = Some(holder.get_entity().entity_id);
        let id = LeashKnotEntity::with_knot(&world, post, None, |knot| {
            knot.attach(first.get_entity(), None)
        })
        .ok_or("initial knot was not attached")?;

        // The last leashee comes loose after the destination was resolved.
        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, Some(id), |knot| {
                assert!(first.get_entity().remove_leash());
                assert!(knot.entity().get_entity().is_removed());
                knot.attach_with(second.get_entity(), expected, || {
                    panic!("removed knot must reject the data write")
                })
            }),
            None
        );
        assert!(LeashKnotEntity::get_knot(&world, post).is_none());

        let replacement = LeashKnotEntity::with_knot(&world, post, None, |knot| {
            knot.attach(first.get_entity(), None)
        })
        .ok_or("replacement knot was not attached")?;
        assert_ne!(id, replacement);
        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, Some(id), |_| {
                panic!("stale ID matched the replacement knot")
            }),
            None
        );

        // Removing a previous leashee after publication must preserve the knot.
        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, Some(replacement), |knot| {
                assert!(!knot.attach_with(second.get_entity(), None, || {
                    panic!("unexpected live holder must reject the data write")
                }));
                assert!(!knot.attach_with(third.get_entity(), None, || false));
                assert!(!third.get_entity().has_leash_data());
                assert!(knot.attach_with(third.get_entity(), None, || {
                    third.get_entity().set_custom_data(
                        "test",
                        "saved_post",
                        pumpkin_nbt::tag::NbtTag::Int(post.0.x),
                    );
                    true
                }));
                assert!(first.get_entity().remove_leash());
                assert!(!knot.entity().get_entity().is_removed());
                true
            }),
            Some(replacement)
        );

        assert_eq!(
            LeashKnotEntity::with_knot(&world, post, Some(replacement), |knot| {
                world.set_block_state(&post, Block::AIR.default_state.id, BlockFlags::empty());
                knot.attach_with(second.get_entity(), expected, || {
                    panic!("removed fence must reject the data write")
                })
            }),
            None
        );
        assert_eq!(
            third.get_entity().get_custom_data("test", "saved_post"),
            Some(pumpkin_nbt::tag::NbtTag::Int(post.0.x))
        );
        assert_eq!(
            second
                .get_entity()
                .get_leash_holder()
                .map(|holder| holder.get_entity().entity_id),
            expected
        );
        world.level.shutdown().await;
        Ok(())
    }
}
