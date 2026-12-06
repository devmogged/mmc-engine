use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::{EnderDragonEntity, Vector3Ext};
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::chunk::ChunkHeightmapType;
use std::sync::atomic::Ordering::Relaxed;

pub struct DyingPhase;

impl super::Phase for DyingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Dying
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        *dragon
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn get_fly_speed(&self) -> f32 {
        3.0
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let living = &dragon.mob_entity.living_entity;
        let entity = &living.entity;
        let mut target = dragon
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target = *target.get_or_insert_with(|| {
            let origin = *dragon
                .fight_origin
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (x, z) = (origin.0.x, origin.0.z);
            let y =
                entity
                    .world
                    .load()
                    .get_heightmap_height(ChunkHeightmapType::MotionBlocking, x, z);
            Vector3::new(f64::from(x) + 0.5, f64::from(y + 1), f64::from(z) + 0.5)
        });
        let dist_sq = entity.pos.load().distance_squared(target);
        if !(100.0..=22500.0).contains(&dist_sq)
            || entity.horizontal_collision.load(Relaxed)
            || entity.vertical_collision.load(Relaxed)
        {
            living.set_health(0.0);
        }
    }
}
