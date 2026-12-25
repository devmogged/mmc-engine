use crate::block::entities::{BlockEntity, bed::BedBlockEntity};
use crate::world::World;
use pumpkin_data::block_properties::{BedPart, WhiteBedLikeProperties};
use pumpkin_data::entity::EntityPose;
use pumpkin_data::tag::{Block as BlockTag, Taggable};
use pumpkin_data::{Block, BlockState, BlockStateId, tracked_data};
use pumpkin_data::{BlockDirection, HorizontalFacingExt};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_world::world::BlockFlags;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Weak};

use crate::block::blocks::bed::BedBlock;
use crate::entity::EntityBase;
use crate::world::sleep;

use super::MobEntity;

const ADJUST_HEIGHT: f64 = 0.125;
const STAND_UP_HEIGHT: f64 = 0.1;

/// The exception belongs to one concrete occupied bed; ordinary and AI-initiated
/// bed sleep never inherit it, even on a mob that previously received an order.
#[derive(Clone)]
pub(super) struct ActiveBed {
    pos: BlockPos,
    ordered: Option<Arc<OrderedHalves>>,
}

type OrderedPermit = fn(&dyn EntityBase) -> bool;

struct OrderedHalves {
    token: Arc<()>,
    permit: OrderedPermit,
    head_object: Weak<dyn BlockEntity>,
    foot_object: Weak<dyn BlockEntity>,
    head_state: BlockStateId,
    foot_pos: BlockPos,
    foot_state: BlockStateId,
}

/// The world can replace a bed with the same material, facing and state.
fn same_bed_object(world: &World, pos: BlockPos, object: &Weak<dyn BlockEntity>) -> bool {
    world
        .block_entities
        .get(&pos.chunk_position())
        .and_then(|cells| cells.get(&pos).cloned())
        .is_some_and(|present| object.ptr_eq(&Arc::downgrade(&present)))
}

fn holds_ordered_object(object: &Weak<dyn BlockEntity>, token: &Arc<()>) -> bool {
    object.upgrade().is_some_and(|object| {
        object
            .as_any()
            .downcast_ref::<BedBlockEntity>()
            .is_some_and(|bed| bed.holds_ordered(token))
    })
}

/// An ordinary bed mirrors the occupied bit to the other half during shape updates.
/// This claim writes each half after its own identity check, so skip only that mirror
/// and notify every other neighboring cell in the usual shape order.
fn set_ordered_half_if(
    world: &Arc<World>,
    pos: BlockPos,
    other: BlockPos,
    object: &Weak<dyn BlockEntity>,
    starting_ordered_use: bool,
    next: BlockStateId,
    expected: impl Fn(BlockStateId) -> bool,
) -> Option<BlockStateId> {
    let listen = BlockFlags::NOTIFY_LISTENERS;
    let previous = world.set_bed_half_if(
        &pos,
        Some(object),
        starting_ordered_use,
        next,
        listen | BlockFlags::UPDATE_KNOWN_SHAPE,
        |state, _bed| expected(state),
    )?;
    for direction in BlockDirection::abstract_block_update_order() {
        let neighbor = pos.offset(direction.to_offset());
        if neighbor != other {
            world.replace_with_state_for_neighbor_update(&neighbor, direction.opposite(), listen);
        }
    }
    Some(previous)
}

impl OrderedHalves {
    fn acquire(
        world: &Arc<World>,
        bed_pos: BlockPos,
        head_state: BlockStateId,
        foot: BlockPos,
        foot_state: BlockStateId,
        permit: OrderedPermit,
    ) -> Option<Arc<Self>> {
        // Two independently unloaded halves need a durable deferred release.
        // Until that path is proved, refuse daytime rest on a boundary bed.
        // Ordinary beds keep their existing behavior.
        if bed_pos.chunk_position() != foot.chunk_position() {
            return None;
        }
        let head_obj = world
            .get_block_entity(&bed_pos)
            .filter(|value| value.as_any().is::<BedBlockEntity>())?;
        let foot_obj = world
            .get_block_entity(&foot)
            .filter(|value| value.as_any().is::<BedBlockEntity>())?;
        let head_bed = head_obj.as_any().downcast_ref::<BedBlockEntity>()?;
        let foot_bed = foot_obj.as_any().downcast_ref::<BedBlockEntity>()?;
        let head_epoch = head_bed.ordered_epoch();
        let foot_epoch = foot_bed.ordered_epoch();
        let block = Block::from_state_id(head_state);
        let mut head = WhiteBedLikeProperties::from_state_id(head_state);
        let mut other = WhiteBedLikeProperties::from_state_id(foot_state);
        head.occupied = true;
        other.occupied = true;
        let claim = Arc::new(Self {
            token: Arc::new(()),
            permit,
            head_object: Arc::downgrade(&head_obj),
            foot_object: Arc::downgrade(&foot_obj),
            head_state: head.to_state_id(block),
            foot_pos: foot,
            foot_state: other.to_state_id(block),
        });
        // Only start if both original free halves are still present. Undo the exact
        // head if the foot changed without touching the new occupant or loading chunks.
        set_ordered_half_if(
            world,
            bed_pos,
            foot,
            &claim.head_object,
            true,
            claim.head_state,
            |current| {
                current == head_state
                    && head_bed.mark_ordered(head_epoch, &claim.token, claim.head_state, head_state)
            },
        )?;
        if set_ordered_half_if(
            world,
            foot,
            bed_pos,
            &claim.foot_object,
            true,
            claim.foot_state,
            |current| {
                current == foot_state
                    && foot_bed.mark_ordered(foot_epoch, &claim.token, claim.foot_state, foot_state)
            },
        )
        .is_none()
        {
            let _ = set_ordered_half_if(
                world,
                bed_pos,
                foot,
                &claim.head_object,
                false,
                head_state,
                |current| current == claim.head_state && head_bed.release_ordered(&claim.token),
            );
            return None;
        }
        Some(claim)
    }
}

impl MobEntity {
    #[must_use]
    pub fn is_bed_sleeping(&self) -> bool {
        self.mob_cold().is_some_and(|cold| {
            cold.sleeping_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        })
    }

    #[must_use]
    pub fn is_forced_sleeping(&self) -> bool {
        self.internal_flag(super::MOB_INTERNAL_FORCED_SLEEP, Relaxed)
    }

    /// Put a nearby, living mob to bed until it wakes, takes damage or daylight returns.
    pub fn start_bed_sleep(&self, sleeper: &dyn EntityBase, bed_pos: BlockPos) -> bool {
        let entity = &self.living_entity.entity;
        let world = entity.world.load();
        if !world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_night()
        {
            return false;
        }
        self.start_nearby_bed(sleeper, bed_pos, None)
    }

    /// Entry point for a host-validated explicit order on an opted-in registered mob.
    /// Unlike ordinary bed sleep the order may stay active in daylight. All actual
    /// bed, occupant, life, and riding checks are shared with ordinary sleep.
    pub fn start_ordered_bed_sleep(
        &self,
        sleeper: &dyn EntityBase,
        bed_pos: BlockPos,
        permit: fn(&dyn EntityBase) -> bool,
    ) -> bool {
        std::ptr::eq(&raw const self.living_entity.entity, sleeper.get_entity())
            && permit(sleeper)
            && self.start_nearby_bed(sleeper, bed_pos, Some(permit))
    }

    fn start_nearby_bed(
        &self,
        sleeper: &dyn EntityBase,
        bed_pos: BlockPos,
        ordered: Option<OrderedPermit>,
    ) -> bool {
        let pos = self.living_entity.entity.pos.load();
        if bed_pos.dist_to_center_sqr(pos.x, pos.y, pos.z) >= 4.0 {
            return false;
        }
        self.start_bed_with_policy(sleeper, bed_pos, true, ordered)
    }

    pub(crate) fn start_sleeping(
        &self,
        sleeper: &dyn EntityBase,
        bed_pos: BlockPos,
        forced: bool,
    ) -> bool {
        self.start_bed_with_policy(sleeper, bed_pos, forced, None)
    }

    fn start_bed_with_policy(
        &self,
        sleeper: &dyn EntityBase,
        bed_pos: BlockPos,
        forced: bool,
        ordered: Option<OrderedPermit>,
    ) -> bool {
        let entity = &self.living_entity.entity;
        if !self.living_entity.is_alive() || entity.has_vehicle() || entity.has_passengers() {
            return false;
        }
        let mut sleeping = self
            .mob_cold_or_init()
            .sleeping_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sleeping.is_some() {
            return false;
        }
        let world = entity.world.load();
        if world.get_block_state_id_if_loaded(&bed_pos).is_none() {
            return false;
        }
        let (block, state) = world.get_block_and_state(&bed_pos);
        if !block.has_tag(&BlockTag::MINECRAFT_BEDS) {
            return false;
        }
        let props = WhiteBedLikeProperties::from_state_id(state.id);
        if props.occupied || props.part != BedPart::Head {
            return false;
        }
        let foot = bed_pos.offset(props.facing.opposite().to_offset());
        let Some(foot_state) = world.get_block_state_id_if_loaded(&foot) else {
            return false;
        };
        if Block::from_state_id(foot_state) != block {
            return false;
        }
        let foot_props = WhiteBedLikeProperties::from_state_id(foot_state);
        if foot_props.occupied
            || foot_props.part != BedPart::Foot
            || foot_props.facing != props.facing
        {
            return false;
        }
        let Some(height) = get_sleep_height(state) else {
            return false;
        };
        let resting_position = bed_pos.to_f64().add_raw(0.0, height + ADJUST_HEIGHT, 0.0);
        let ordered = if let Some(permit) = ordered {
            let Some(claim) =
                OrderedHalves::acquire(&world, bed_pos, state.id, foot, foot_state, permit)
            else {
                return false;
            };
            entity.set_pos(resting_position);
            Some(claim)
        } else {
            entity.set_pos(resting_position);
            BedBlock::set_occupied(true, &world, block, &bed_pos, state.id);
            None
        };
        *sleeping = Some(ActiveBed {
            pos: bed_pos,
            ordered,
        });
        self.set_internal_flag(super::MOB_INTERNAL_FORCED_SLEEP, forced, Relaxed);
        drop(sleeping);
        entity.set_pose(EntityPose::Sleeping);
        if forced && entity.pose.load() != EntityPose::Sleeping {
            self.clear_bed_sleep();
            return false;
        }
        entity.set_synced_data(tracked_data::living_entity::SLEEPING_POS_ID, Some(bed_pos));
        entity.set_velocity(Vector3::default());
        if forced {
            self.navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stop();
        }
        sleep::notify(&world, sleeper, bed_pos, true);
        true
    }

    pub fn stop_bed_sleep(&self, sleeper: &dyn EntityBase) -> bool {
        let Some(bed_pos) = self.clear_bed_sleep() else {
            return false;
        };
        let world = self.living_entity.entity.world.load();
        sleep::notify(&world, sleeper, bed_pos, false);
        true
    }

    fn clear_bed_sleep(&self) -> Option<BlockPos> {
        let entity = &self.living_entity.entity;
        let world = entity.world.load();
        let active = self
            .mob_cold()?
            .sleeping_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        self.set_internal_flag(super::MOB_INTERNAL_FORCED_SLEEP, false, Relaxed);
        let bed_pos = active.pos;
        // Only release halves that still belong to this ordered rest. Never
        // clear occupancy on a replacement bed of another type or facing.
        if let Some(claim) = &active.ordered {
            for (pos, other, expected, original) in [
                (
                    bed_pos,
                    claim.foot_pos,
                    claim.head_state,
                    &claim.head_object,
                ),
                (
                    claim.foot_pos,
                    bed_pos,
                    claim.foot_state,
                    &claim.foot_object,
                ),
            ] {
                let mut props = WhiteBedLikeProperties::from_state_id(expected);
                props.occupied = false;
                let _ = set_ordered_half_if(
                    &world,
                    pos,
                    other,
                    original,
                    false,
                    props.to_state_id(Block::from_state_id(expected)),
                    |current| {
                        current == expected
                            && original.upgrade().is_some_and(|object| {
                                object
                                    .as_any()
                                    .downcast_ref::<BedBlockEntity>()
                                    .is_some_and(|bed| bed.release_ordered(&claim.token))
                            })
                    },
                );
            }
        }
        if let Some(state_id) = world.get_block_state_id_if_loaded(&bed_pos) {
            let block = Block::from_state_id(state_id);
            if block.has_tag(&BlockTag::MINECRAFT_BEDS) {
                let mut props = WhiteBedLikeProperties::from_state_id(state_id);
                let foot = bed_pos.offset(props.facing.opposite().to_offset());
                if active.ordered.is_none()
                    && props.part == BedPart::Head
                    && world
                        .get_block_state_id_if_loaded(&foot)
                        .is_some_and(|state| {
                            Block::from_state_id(state) == block
                                && WhiteBedLikeProperties::from_state_id(state).part
                                    == BedPart::Foot
                                && WhiteBedLikeProperties::from_state_id(state).facing
                                    == props.facing
                        })
                {
                    BedBlock::set_occupied(false, &world, block, &bed_pos, state_id);
                } else if active.ordered.is_none() && props.part == BedPart::Head {
                    props.occupied = false;
                    world.set_block_state(
                        &bed_pos,
                        props.to_state_id(block),
                        BlockFlags::NOTIFY_LISTENERS,
                    );
                }
                let facing = props.facing.to_block_direction();
                let stand_up = BedBlock::find_stand_up_position(
                    entity.entity_type,
                    &world,
                    &bed_pos,
                    facing,
                    entity.yaw.load(),
                )
                .unwrap_or_else(|| bed_pos.up().to_f64().add_raw(0.0, STAND_UP_HEIGHT, 0.0));
                let look_direction = bed_pos.to_f64().sub(&stand_up).normalize();
                let yaw = wrap_degrees(
                    look_direction.z.atan2(look_direction.x).to_degrees() as f32 - 90.0,
                );
                entity.set_pos(stand_up);
                entity.set_rotation(yaw, 0.0);
            }
        }
        let position = entity.pos.load();
        entity.set_pose(EntityPose::Standing);
        entity.set_pos(position);
        entity.set_synced_data(
            tracked_data::living_entity::SLEEPING_POS_ID,
            None::<BlockPos>,
        );
        Some(bed_pos)
    }

    #[must_use]
    pub(crate) fn check_bed_exists(&self) -> bool {
        let Some(cold) = self.mob_cold() else {
            return false;
        };
        let Some(active) = cold
            .sleeping_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return false;
        };
        let world = self.living_entity.entity.world.load();
        let bed_pos = active.pos;
        if let Some(claim) = active.ordered {
            return world.get_block_state_id_if_loaded(&bed_pos) == Some(claim.head_state)
                && world.get_block_state_id_if_loaded(&claim.foot_pos) == Some(claim.foot_state)
                && same_bed_object(&world, bed_pos, &claim.head_object)
                && same_bed_object(&world, claim.foot_pos, &claim.foot_object)
                && holds_ordered_object(&claim.head_object, &claim.token)
                && holds_ordered_object(&claim.foot_object, &claim.token);
        }
        let Some(state_id) = world.get_block_state_id_if_loaded(&bed_pos) else {
            return false;
        };
        Block::from_state_id(state_id).has_tag(&BlockTag::MINECRAFT_BEDS)
    }

    pub(super) fn tick_bed_sleep(&self, sleeper: &dyn EntityBase) {
        if !self.is_forced_sleeping() {
            return;
        }
        let world = self.living_entity.entity.world.load();
        let night = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_night();
        // Do not invoke mod code while holding the bed-state or world-time locks.
        let permit = self.mob_cold().and_then(|cold| {
            cold.sleeping_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|bed| bed.ordered.as_ref().map(|claim| claim.permit))
        });
        if !self.living_entity.is_alive()
            || !self.check_bed_exists()
            || !permit.map_or(night, |check| check(sleeper))
        {
            self.stop_bed_sleep(sleeper);
        }
    }
}

fn get_sleep_height(state: &BlockState) -> Option<f64> {
    state
        .get_block_collision_shapes()
        .map(|shape| shape.max.y)
        .reduce(f64::max)
}
