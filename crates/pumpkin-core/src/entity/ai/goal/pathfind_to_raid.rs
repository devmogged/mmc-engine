use std::sync::atomic::AtomicI32;

use pumpkin_util::math::vector3::Vector3;

use crate::entity::ai::goal::{Controls, Goal};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::ai::util::default_random_pos;
use crate::entity::mob::Mob;

pub struct PathfindToRaidGoal {
    recruitment_tick: AtomicI32,
    speed_modifier: f64,
}

impl Default for PathfindToRaidGoal {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl PathfindToRaidGoal {
    #[must_use]
    pub const fn new(speed_modifier: f64) -> Self {
        Self {
            recruitment_tick: AtomicI32::new(0),
            speed_modifier,
        }
    }
}

impl PathfindToRaidGoal {
    /// An active raid that is still running, with the raider outside a village.
    fn raid_is_calling(mob: &dyn Mob) -> bool {
        let Some(raider) = mob.as_raider() else {
            return false;
        };
        if raider.raid_id().is_none() {
            return false;
        }
        let entity = mob.get_entity();
        let world = entity.world.load();
        let ongoing = world.raids.try_lock().is_ok_and(|raids| {
            raids
                .active_raid_for(raider)
                .is_some_and(|raid| !raid.is_over())
        });
        ongoing && !world.is_village(&entity.block_pos.load())
    }
}

impl Goal for PathfindToRaidGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        mob.get_mob_entity().get_target().is_none()
            && !mob.get_entity().has_passengers()
            && Self::raid_is_calling(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        // Keep pathing to the raid even once a target appears.
        Self::raid_is_calling(mob)
    }

    fn controls(&self) -> Controls {
        Controls::MOVE
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(raider) = mob.as_raider() else {
            return;
        };

        let entity = mob.get_entity();
        let world = entity.world.load();
        let current_age = entity.tick_count.load(std::sync::atomic::Ordering::Relaxed);
        let recruit = current_age
            >= self
                .recruitment_tick
                .load(std::sync::atomic::Ordering::Relaxed);
        let nearby = if recruit {
            let bb = entity.bounding_box.load().expand(16.0, 16.0, 16.0);
            world.get_entities_at_box(&bb)
        } else {
            Vec::new()
        };

        let raid_center = {
            let Ok(mut raids) = world.raids.try_lock() else {
                return;
            };
            let Some(raid) = raids.active_raid_for(raider).filter(|raid| !raid.is_over()) else {
                return;
            };
            let (raid_id, center) = (raid.id, raid.center);
            for candidate in nearby {
                if candidate.get_entity().entity_id != entity.entity_id
                    && let Some(candidate_raider) =
                        candidate.get_mob().and_then(|mob| mob.as_raider())
                    && candidate_raider.can_join_raid()
                    && candidate_raider.raid_id().is_none()
                    && let Some(raid) = raids.get_mut(raid_id)
                {
                    raid.join_raid(raid.groups_spawned, candidate.as_ref());
                }
                raid.update_bossbar(&world);
            }
            if recruit {
                self.recruitment_tick
                    .store(current_age + 20, std::sync::atomic::Ordering::Relaxed);
            }
            center
        };

        // Pathfind towards raid center if idle
        let is_idle = mob.is_navigator_idle();

        if is_idle {
            let raid_center = Vector3::new(
                f64::from(raid_center.0.x) + 0.5,
                f64::from(raid_center.0.y),
                f64::from(raid_center.0.z) + 0.5,
            );
            if let Some(dest) = default_random_pos::get_pos_towards(
                mob,
                15,
                4,
                raid_center,
                std::f64::consts::FRAC_PI_2,
            ) {
                mob.get_mob_entity()
                    .steered()
                    .navigator()
                    .set_progress(NavigatorGoal::new(
                        mob.get_entity().pos.load(),
                        dest,
                        self.speed_modifier,
                    ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use crate::entity::mob::raider::Raider;
    use crate::entity::r#type::from_type;
    use crate::world::raid::Raid;
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::{Difficulty, math::position::BlockPos};
    use uuid::Uuid;

    #[tokio::test]
    async fn recruits_count_in_the_current_wave() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let [member, recruit] = [0.5, 3.5].map(|x| {
            let vindicator = from_type(
                &EntityType::VINDICATOR,
                Vector3::new(x, 64.0, 0.5),
                &world,
                Uuid::new_v4(),
            );
            world.add_entity_silent(vindicator.clone());
            vindicator
        });
        let mut raid = Raid::new(1, BlockPos::new(0, 64, 0), Difficulty::Hard);
        raid.groups_spawned = 2;
        raid.join_raid(2, member.get_entity().entity_uuid, &member);
        world
            .raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .raid_map
            .insert(1, raid);
        if let Some(raider) = recruit.get_mob().and_then(Mob::as_raider) {
            raider.set_can_join_raid(true);
        }

        if let Some(mob) = member.get_mob() {
            PathfindToRaidGoal::default().tick(mob);
        }

        {
            let raids = world
                .raids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let raid = raids.get(1).ok_or("raid is gone")?;
            assert!(raid.group_raider_map[&2].contains(&recruit.get_entity().entity_uuid));
            assert_eq!(raid.get_total_raiders_alive(), 2);
        };
        let recruit = recruit.get_mob().and_then(Mob::as_raider);
        assert_eq!(recruit.map(Raider::get_wave), Some(2));
        world.level.shutdown().await;
        Ok(())
    }
}
