use std::sync::Arc;
use std::sync::atomic::Ordering;

use pumpkin_data::poi_type::PoiType;
use pumpkin_data::villager::VillagerProfession;

use super::super::super::BrainTick;
use super::super::super::memory::{GlobalPos, MemoryStatus, types};
use super::super::OneShot;
use crate::entity::EntityBase;
use crate::entity::living::LivingEntity;
use crate::entity::passive::villager::VillagerEntity;

#[must_use]
pub fn create() -> OneShot {
    OneShot::new(
        "PoiCompetitorScan",
        vec![
            (types::JOB_SITE.id(), MemoryStatus::ValuePresent),
            (
                types::NEAREST_LIVING_ENTITIES.id(),
                MemoryStatus::ValuePresent,
            ),
        ],
        move |tick| {
            if tick
                .mob
                .cast_any()
                .downcast_ref::<VillagerEntity>()
                .is_none()
            {
                return false;
            }
            let Some(pos) = tick.state.get(types::JOB_SITE).copied() else {
                return false;
            };
            let self_counted = u32::from(tick.mob.get_mob_entity().cached_job_site() == Some(pos));
            if tick.world.job_site_claimant_count(&pos) <= self_counted {
                return true;
            }
            let Some(poi_type) = tick.world.poi_get_type(&pos.pos) else {
                return true;
            };
            let Some(entities) = tick.state.get(types::NEAREST_LIVING_ENTITIES).cloned() else {
                return true;
            };
            let self_id = tick.mob.get_entity().entity_id;
            let mut winner: Option<Arc<dyn EntityBase>> = None;
            for entity in entities.iter() {
                if entity.get_entity().entity_id == self_id {
                    continue;
                }
                if !entity
                    .get_living_entity()
                    .is_some_and(LivingEntity::is_alive)
                {
                    continue;
                }
                let Some(nearby) = entity.cast_any().downcast_ref::<VillagerEntity>() else {
                    continue;
                };
                if !competes_for_same_jobsite(pos, poi_type, nearby) {
                    continue;
                }
                if winner.is_none() {
                    let Some(self_entity) = tick.world.get_entity_by_id(self_id) else {
                        return true;
                    };
                    winner = Some(self_entity);
                }
                if let Some(current) = winner.take() {
                    winner = Some(select_winner(current, entity.clone(), tick));
                }
            }
            true
        },
    )
}

fn select_winner(
    first: Arc<dyn EntityBase>,
    second: Arc<dyn EntityBase>,
    tick: &mut BrainTick<'_>,
) -> Arc<dyn EntityBase> {
    let (winner, loser) = if villager_xp(first.as_ref()) > villager_xp(second.as_ref()) {
        (first, second)
    } else {
        (second, first)
    };
    erase_job_site(&loser, tick);
    winner
}

fn villager_xp(entity: &dyn EntityBase) -> i32 {
    entity
        .cast_any()
        .downcast_ref::<VillagerEntity>()
        .map_or(0, |villager| villager.xp.load(Ordering::Relaxed))
}

fn erase_job_site(entity: &Arc<dyn EntityBase>, tick: &mut BrainTick<'_>) {
    if entity.get_entity().entity_id == tick.mob.get_entity().entity_id {
        tick.state.erase(types::JOB_SITE.id());
    } else if let Some(mob) = entity.get_mob() {
        mob.get_mob_entity()
            .with_brain(mob, |brain| brain.erase(types::JOB_SITE.id()));
    }
}

fn competes_for_same_jobsite(pos: GlobalPos, poi_type: PoiType, nearby: &VillagerEntity) -> bool {
    nearby.mob_entity.cached_job_site() == Some(pos)
        && has_matching_profession(poi_type, nearby.profession())
}

fn has_matching_profession(poi_type: PoiType, profession: VillagerProfession) -> bool {
    profession.held_job_site().contains(&poi_type)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};

    use arc_swap::ArcSwap;
    use pumpkin_config::world::LevelConfig;
    use pumpkin_data::{
        Block, dimension::Dimension, entity::EntityType, environment_attribute::Activity,
        poi_type::PoiType,
    };
    use pumpkin_util::{
        math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
        world_seed::Seed,
    };
    use pumpkin_world::{chunk::ChunkData, level::Level, world::BlockFlags, world_info::LevelData};

    use super::*;
    use crate::block::registry::default_registry;
    use crate::entity::Entity;
    use crate::entity::ai::brain::{Brain, activity::ActivityData};
    use crate::entity::mob::Mob;
    use crate::entity::passive::villager::{VillagerData, VillagerType};
    use crate::world::World;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn fixture_world(folder: &tempfile::TempDir) -> std::io::Result<Arc<World>> {
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD.clone(),
        )?;
        let world = World::load(
            level,
            Arc::new(ArcSwap::from_pointee(LevelData::default(Seed(0)))),
            Dimension::OVERWORLD.clone(),
            default_registry(),
            Weak::new(),
        );
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        Ok(world)
    }

    fn spawn_villager(
        world: &Arc<World>,
        x: f64,
        z: f64,
        profession: VillagerProfession,
        xp: i32,
    ) -> Arc<VillagerEntity> {
        let villager = VillagerEntity::new(Entity::new(
            world.clone(),
            Vector3::new(x, 64.0, z),
            &EntityType::VILLAGER,
        ));
        villager.set_villager_data(VillagerData::new(VillagerType::Plains, profession, 1));
        villager.xp.store(xp, Ordering::Relaxed);
        world.add_entity_silent(villager.clone());
        villager
    }

    fn install_scan_brain(
        villager: &VillagerEntity,
        job_site: Option<GlobalPos>,
        nearby: Vec<Arc<dyn EntityBase>>,
    ) {
        let mut brain = Brain::default();
        brain.add_activity(ActivityData::with_priority_start(
            Activity::Core,
            0,
            vec![Box::new(create())],
        ));
        if let Some(site) = job_site {
            brain.set(types::JOB_SITE, site);
        }
        if !nearby.is_empty() {
            brain.set(types::NEAREST_LIVING_ENTITIES, Arc::from(nearby));
        }
        villager.get_mob_entity().set_brain(brain);
    }

    #[tokio::test]
    async fn uncontested_job_site_skips_scan_and_releases_claimant_on_removal() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = fixture_world(&folder)?;
        let poi_pos = BlockPos::new(8, 64, 8);
        let site = GlobalPos::new(&Dimension::OVERWORLD, poi_pos);
        world.set_block_state(
            &poi_pos,
            Block::COMPOSTER.default_state.id,
            BlockFlags::empty(),
        );
        world
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_poi(poi_pos, PoiType::Farmer);

        let farmer = spawn_villager(&world, 7.5, 8.5, VillagerProfession::Farmer, 0);
        let bystander = spawn_villager(&world, 9.5, 8.5, VillagerProfession::Farmer, 50);
        install_scan_brain(&bystander, None, Vec::new());
        install_scan_brain(&farmer, Some(site), vec![bystander]);

        assert_eq!(world.job_site_claimant_count(&site), 1);
        farmer.get_mob_entity().tick_brain(&*farmer);
        assert_eq!(farmer.get_mob_entity().cached_job_site(), Some(site));
        assert_eq!(world.job_site_claimant_count(&site), 1);

        assert!(world.discard_entity(farmer.as_ref()));
        assert_eq!(world.job_site_claimant_count(&site), 0);
        Ok(())
    }

    #[tokio::test]
    async fn competitor_xp_winner_and_tie_break_erase_loser_job_site() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = fixture_world(&folder)?;
        let poi_pos = BlockPos::new(8, 64, 8);
        let site = GlobalPos::new(&Dimension::OVERWORLD, poi_pos);
        world.set_block_state(
            &poi_pos,
            Block::COMPOSTER.default_state.id,
            BlockFlags::empty(),
        );
        world
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_poi(poi_pos, PoiType::Farmer);

        let veteran = spawn_villager(&world, 7.5, 8.5, VillagerProfession::Farmer, 10);
        let rookie = spawn_villager(&world, 9.5, 8.5, VillagerProfession::Farmer, 0);
        let librarian = spawn_villager(&world, 8.5, 9.5, VillagerProfession::Librarian, 100);
        install_scan_brain(&rookie, Some(site), Vec::new());
        install_scan_brain(&librarian, Some(site), Vec::new());
        install_scan_brain(
            &veteran,
            Some(site),
            vec![librarian.clone(), rookie.clone()],
        );

        assert_eq!(world.job_site_claimant_count(&site), 3);
        veteran.get_mob_entity().tick_brain(&*veteran);

        assert_eq!(veteran.get_mob_entity().cached_job_site(), Some(site));
        assert_eq!(rookie.get_mob_entity().cached_job_site(), None);
        assert_eq!(librarian.get_mob_entity().cached_job_site(), Some(site));
        assert_eq!(world.job_site_claimant_count(&site), 2);

        // Equal XP lets the competitor keep the site and erases self's job site.
        let tied = spawn_villager(&world, 7.5, 7.5, VillagerProfession::Farmer, 10);
        install_scan_brain(&tied, Some(site), vec![veteran.clone()]);
        assert_eq!(world.job_site_claimant_count(&site), 3);

        tied.get_mob_entity().tick_brain(&*tied);
        assert_eq!(tied.get_mob_entity().cached_job_site(), None);
        assert_eq!(veteran.get_mob_entity().cached_job_site(), Some(site));
        assert_eq!(world.job_site_claimant_count(&site), 2);
        Ok(())
    }
}
