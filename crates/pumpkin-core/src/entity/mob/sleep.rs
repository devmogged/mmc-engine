use pumpkin_data::HorizontalFacingExt;
use pumpkin_data::block_properties::{BedPart, WhiteBedLikeProperties};
use pumpkin_data::entity::EntityPose;
use pumpkin_data::tag::{Block as BlockTag, Taggable};
use pumpkin_data::{Block, BlockState, tracked_data};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_world::world::BlockFlags;
use std::sync::atomic::Ordering::Relaxed;

use crate::block::blocks::bed::BedBlock;
use crate::entity::EntityBase;
use crate::world::sleep;

use super::MobEntity;

const ADJUST_HEIGHT: f64 = 0.125;
const STAND_UP_HEIGHT: f64 = 0.1;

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
        let pos = entity.pos.load();
        if bed_pos.dist_to_center_sqr(pos.x, pos.y, pos.z) >= 4.0 {
            return false;
        }
        self.start_sleeping(sleeper, bed_pos, true)
    }

    pub(crate) fn start_sleeping(
        &self,
        sleeper: &dyn EntityBase,
        bed_pos: BlockPos,
        forced: bool,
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
        entity.set_pos(bed_pos.to_f64().add_raw(0.0, height + ADJUST_HEIGHT, 0.0));
        BedBlock::set_occupied(true, &world, block, &bed_pos, state.id);
        *sleeping = Some(bed_pos);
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
        let bed_pos = self
            .mob_cold()?
            .sleeping_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        self.set_internal_flag(super::MOB_INTERNAL_FORCED_SLEEP, false, Relaxed);
        if let Some(state_id) = world.get_block_state_id_if_loaded(&bed_pos) {
            let block = Block::from_state_id(state_id);
            if block.has_tag(&BlockTag::MINECRAFT_BEDS) {
                let mut props = WhiteBedLikeProperties::from_state_id(state_id);
                let foot = bed_pos.offset(props.facing.opposite().to_offset());
                if props.part == BedPart::Head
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
                } else if props.part == BedPart::Head {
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
        let Some(bed_pos) = *cold
            .sleeping_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        else {
            return false;
        };
        let world = self.living_entity.entity.world.load();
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
        if !night || !self.check_bed_exists() || !self.living_entity.is_alive() {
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
