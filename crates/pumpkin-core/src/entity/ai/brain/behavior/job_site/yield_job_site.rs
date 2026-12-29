use std::sync::atomic::Ordering;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::poi_type::PoiType;
use pumpkin_data::villager::VillagerProfession;
use pumpkin_util::math::position::BlockPos;
use uuid::Uuid;

use super::super::super::memory::{GlobalPos, MemoryStatus, types};
use super::super::{OneShot, utils};
use crate::entity::ai::pathfinder::Navigator;
use crate::entity::living::LivingEntity;
use crate::entity::mob::MOB_INTERNAL_HAS_POTENTIAL_JOB_SITE;
use crate::entity::passive::villager::VillagerEntity;
use crate::world::World;

const UNREACHABLE_CACHE_CAPACITY: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReachabilitySnapshot {
    world_uuid: Uuid,
    block_change_gen: u64,
    loaded_chunks_gen: u64,
    tag_overlay_epoch: u64,
    pos_bits: [u64; 3],
    nav_flags: u8,
    width_bits: u32,
    height_bits: u32,
    step_height_bits: u32,
    max_path_length_bits: u32,
}

impl ReachabilitySnapshot {
    fn capture(living: &LivingEntity, world: &World, navigator: &Navigator) -> Self {
        let entity = &living.entity;
        let pos = entity.pos.load();
        let dim = entity.entity_dimension.load();
        let nav_flags = u8::from(entity.on_ground.load(Ordering::Relaxed))
            | (u8::from(living.is_in_water()) << 1)
            | (u8::from(entity.touching_lava.load(Ordering::Relaxed)) << 2)
            | (u8::from(entity.has_vehicle()) << 3)
            | (u8::from(navigator.can_float()) << 4)
            | (u8::from(navigator.can_path_to_targets_below_surface()) << 5);
        let step_height = living.get_attribute_value(&Attributes::STEP_HEIGHT) as f32;
        Self {
            world_uuid: world.uuid,
            block_change_gen: world.block_change_gen.load(Ordering::Acquire),
            loaded_chunks_gen: world.level.loaded_chunks_gen.load(Ordering::Acquire),
            tag_overlay_epoch: pumpkin_data::tag_overlay::epoch(),
            pos_bits: [pos.x.to_bits(), pos.y.to_bits(), pos.z.to_bits()],
            nav_flags,
            width_bits: dim.width.to_bits(),
            height_bits: dim.height.to_bits(),
            step_height_bits: step_height.to_bits(),
            max_path_length_bits: navigator.max_path_length(living).to_bits(),
        }
    }
}

pub(crate) struct UnreachableJobSiteCache {
    snapshot: Option<ReachabilitySnapshot>,
    entries: [(BlockPos, i32); UNREACHABLE_CACHE_CAPACITY],
    len: usize,
    next_slot: usize,
}

impl UnreachableJobSiteCache {
    pub(crate) const fn new() -> Self {
        Self {
            snapshot: None,
            entries: [(BlockPos::ZERO, 0); UNREACHABLE_CACHE_CAPACITY],
            len: 0,
            next_slot: 0,
        }
    }

    fn new_boxed() -> Box<std::sync::Mutex<Self>> {
        Box::new(std::sync::Mutex::new(Self::new()))
    }

    fn contains(&self, snapshot: &ReachabilitySnapshot, pos: BlockPos, reach_range: i32) -> bool {
        self.snapshot.as_ref() == Some(snapshot)
            && self.entries[..self.len].contains(&(pos, reach_range))
    }

    fn insert(&mut self, snapshot: ReachabilitySnapshot, pos: BlockPos, reach_range: i32) {
        if self.snapshot != Some(snapshot) {
            self.snapshot = Some(snapshot);
            self.entries[0] = (pos, reach_range);
            self.len = 1;
            self.next_slot = 1;
            return;
        }
        if self.entries[..self.len].contains(&(pos, reach_range)) {
            return;
        }
        if self.len < UNREACHABLE_CACHE_CAPACITY {
            self.entries[self.len] = (pos, reach_range);
            self.len += 1;
            self.next_slot = self.len % UNREACHABLE_CACHE_CAPACITY;
        } else {
            self.entries[self.next_slot] = (pos, reach_range);
            self.next_slot = (self.next_slot + 1) % UNREACHABLE_CACHE_CAPACITY;
        }
    }
}

#[must_use]
pub fn create(speed_modifier: f32) -> OneShot {
    OneShot::new(
        "YieldJobSite",
        vec![
            (types::POTENTIAL_JOB_SITE.id(), MemoryStatus::ValuePresent),
            (types::JOB_SITE.id(), MemoryStatus::ValueAbsent),
            (
                types::NEAREST_LIVING_ENTITIES.id(),
                MemoryStatus::ValuePresent,
            ),
            (types::WALK_TARGET.id(), MemoryStatus::Registered),
            (types::LOOK_TARGET.id(), MemoryStatus::Registered),
        ],
        move |tick| {
            let Some(villager) = tick.mob.cast_any().downcast_ref::<VillagerEntity>() else {
                return false;
            };
            if tick.mob.get_mob_entity().living_entity.is_baby() {
                return false;
            }
            if villager.profession() != VillagerProfession::None {
                return false;
            }
            let Some(potential_job_site) = tick.state.get(types::POTENTIAL_JOB_SITE).copied()
            else {
                return false;
            };
            let nearby_entity = {
                let Some(entities) = tick.state.get(types::NEAREST_LIVING_ENTITIES) else {
                    return true;
                };
                let self_id = tick.mob.get_entity().entity_id;
                let mut poi_type = CachedPoiType::Unchecked;
                let mut found = None;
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
                    if nearby_wants_jobsite(
                        tick.world,
                        &mut poi_type,
                        nearby,
                        potential_job_site.pos,
                    ) {
                        found = Some(entity.clone());
                        break;
                    }
                    if poi_type == CachedPoiType::Missing {
                        return true;
                    }
                }
                found
            };
            let Some(nearby_entity) = nearby_entity else {
                return true;
            };
            let Some(nearby) = nearby_entity.cast_any().downcast_ref::<VillagerEntity>() else {
                return true;
            };
            let Some(dimension) = Dimension::from_name(tick.world.dimension.minecraft_name) else {
                return true;
            };
            tick.state.erase(types::WALK_TARGET.id());
            tick.state.erase(types::LOOK_TARGET.id());
            tick.state.erase(types::POTENTIAL_JOB_SITE.id());
            nearby.mob_entity.with_brain(nearby, |brain| {
                if brain.get(types::JOB_SITE).is_none() {
                    utils::set_walk_and_look_target_memories_to_block(
                        brain,
                        potential_job_site.pos,
                        speed_modifier,
                        1,
                    );
                    brain.set(
                        types::POTENTIAL_JOB_SITE,
                        GlobalPos::new(dimension, potential_job_site.pos),
                    );
                }
            });
            true
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CachedPoiType {
    Unchecked,
    Missing,
    Found(PoiType),
}

fn nearby_wants_jobsite(
    world: &World,
    poi_type: &mut CachedPoiType,
    nearby: &VillagerEntity,
    poi_pos: BlockPos,
) -> bool {
    let profession = nearby.profession();
    if profession.held_job_site().is_empty() {
        return false;
    }
    let mob = &nearby.mob_entity;
    if mob.internal_flag(MOB_INTERNAL_HAS_POTENTIAL_JOB_SITE, Ordering::Acquire) {
        return false;
    }
    let job_site = mob.cached_job_site();
    if job_site.is_some_and(|job_site| job_site.pos != poi_pos) {
        return false;
    }
    let resolved = match *poi_type {
        CachedPoiType::Unchecked => {
            let resolved = world.poi_get_type(&poi_pos);
            *poi_type = resolved.map_or(CachedPoiType::Missing, CachedPoiType::Found);
            resolved
        }
        CachedPoiType::Missing => None,
        CachedPoiType::Found(resolved) => Some(resolved),
    };
    let Some(resolved) = resolved else {
        return false;
    };
    if !profession.held_job_site().contains(&resolved) {
        return false;
    }
    job_site.is_some() || can_reach_pos(nearby, poi_pos, resolved)
}

fn can_reach_pos(nearby: &VillagerEntity, poi_pos: BlockPos, poi_type: PoiType) -> bool {
    let mob_entity = &nearby.mob_entity;
    let living = &mob_entity.living_entity;
    let reach_range = poi_type.valid_range();
    let mut navigator = mob_entity
        .navigator
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let cacheable = navigator.is_idle() && navigator.is_done();
    let snapshot = cacheable.then(|| {
        let world = living.entity.world.load();
        ReachabilitySnapshot::capture(living, &world, &navigator)
    });
    if let Some(snapshot) = snapshot.as_ref()
        && let Some(cache) = nearby.unreachable_job_sites.get()
        && cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(snapshot, poi_pos, reach_range)
    {
        return false;
    }
    let reachable = navigator
        .create_path(living, poi_pos.0.to_f64(), reach_range)
        .is_some_and(|path| path.can_reach());
    if !reachable && let Some(snapshot) = snapshot {
        let slot = &nearby.unreachable_job_sites;
        let cache = slot.get_or_init(UnreachableJobSiteCache::new_boxed);
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(snapshot, poi_pos, reach_range);
    }
    reachable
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
    use crate::entity::ai::brain::{Brain, activity::ActivityData};
    use crate::entity::mob::Mob;
    use crate::entity::passive::villager::{VillagerData, VillagerType};
    use crate::entity::{Entity, EntityBase};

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
        for x in 2..=13 {
            for z in 2..=13 {
                world.set_block_state(
                    &BlockPos::new(x, 63, z),
                    Block::STONE.default_state.id,
                    BlockFlags::empty(),
                );
            }
        }
        Ok(world)
    }

    fn spawn_villager(
        world: &Arc<World>,
        x: f64,
        z: f64,
        profession: VillagerProfession,
    ) -> Arc<VillagerEntity> {
        let villager = VillagerEntity::new(Entity::new(
            world.clone(),
            Vector3::new(x, 64.0, z),
            &EntityType::VILLAGER,
        ));
        let entity = villager.get_entity();
        entity.on_ground.store(true, Ordering::Relaxed);
        villager.set_villager_data(VillagerData::new(VillagerType::Plains, profession, 1));
        world.add_entity_silent(villager.clone());
        villager
    }

    fn potential_job_site(villager: &VillagerEntity) -> Option<GlobalPos> {
        let mob = villager.get_mob_entity();
        mob.with_brain(villager, |brain| {
            brain.get(types::POTENTIAL_JOB_SITE).copied()
        })
    }

    fn install_yield_brain(
        villager: &VillagerEntity,
        potential_job_site: Option<GlobalPos>,
        nearby: Vec<Arc<dyn EntityBase>>,
    ) {
        let mut brain = Brain::default();
        brain.add_activity(ActivityData::with_priority_start(
            Activity::Core,
            0,
            vec![Box::new(create(0.5))],
        ));
        if let Some(site) = potential_job_site {
            brain.set(types::POTENTIAL_JOB_SITE, site);
        }
        if !nearby.is_empty() {
            brain.set(types::NEAREST_LIVING_ENTITIES, Arc::from(nearby));
        }
        villager.get_mob_entity().set_brain(brain);
    }

    fn enclose_cell(world: &Arc<World>, cx: i32, cz: i32) {
        let stone = Block::STONE.default_state.id;
        for (x, z) in [(cx - 1, cz), (cx + 1, cz), (cx, cz - 1), (cx, cz + 1)] {
            world.set_block_state(&BlockPos::new(x, 64, z), stone, BlockFlags::empty());
            world.set_block_state(&BlockPos::new(x, 65, z), stone, BlockFlags::empty());
        }
        world.set_block_state(&BlockPos::new(cx, 66, cz), stone, BlockFlags::empty());
    }

    #[tokio::test]
    async fn yields_potential_job_site_to_first_reachable_matching_villager() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = fixture_world(&folder)?;
        let poi_pos = BlockPos::new(8, 64, 8);
        let site = GlobalPos::new(&Dimension::OVERWORLD, poi_pos);
        world.set_block_state(
            &poi_pos,
            Block::LECTERN.default_state.id,
            BlockFlags::empty(),
        );
        world
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_poi(poi_pos, PoiType::Librarian);

        let farmer = spawn_villager(&world, 7.5, 7.5, VillagerProfession::Farmer);
        let busy = spawn_villager(&world, 8.5, 7.5, VillagerProfession::Librarian);
        let free = spawn_villager(&world, 9.5, 8.5, VillagerProfession::Librarian);
        let seeker = spawn_villager(&world, 6.5, 8.5, VillagerProfession::None);

        install_yield_brain(&farmer, None, Vec::new());
        install_yield_brain(&busy, Some(site), Vec::new());
        install_yield_brain(&free, None, Vec::new());
        install_yield_brain(&seeker, Some(site), vec![farmer, busy, free.clone()]);

        seeker.get_mob_entity().tick_brain(&*seeker);

        assert_eq!(potential_job_site(&seeker), None);
        assert_eq!(potential_job_site(&free), Some(site));
        let free_mob = free.get_mob_entity();
        assert!(free_mob.internal_flag(MOB_INTERNAL_HAS_POTENTIAL_JOB_SITE, Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn unreachable_cache_invalidates_on_block_change_and_mob_move() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = fixture_world(&folder)?;
        let poi_pos = BlockPos::new(8, 64, 8);
        let site = GlobalPos::new(&Dimension::OVERWORLD, poi_pos);
        world.set_block_state(
            &poi_pos,
            Block::LECTERN.default_state.id,
            BlockFlags::empty(),
        );
        world
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_poi(poi_pos, PoiType::Librarian);

        enclose_cell(&world, 4, 8);
        let boxed = spawn_villager(&world, 4.5, 8.5, VillagerProfession::Librarian);
        let seeker = spawn_villager(&world, 7.5, 8.5, VillagerProfession::None);
        install_yield_brain(&boxed, None, Vec::new());
        install_yield_brain(&seeker, Some(site), vec![boxed.clone()]);

        // First tick records the unreachable site; second tick hits the cache.
        seeker.get_mob_entity().tick_brain(&*seeker);
        assert!(boxed.unreachable_job_sites.get().is_some());
        seeker.get_mob_entity().tick_brain(&*seeker);
        assert_eq!(potential_job_site(&boxed), None);

        // Opening the cell bumps block_change_gen and immediately allows yielding.
        world.set_block_state(
            &BlockPos::new(5, 64, 8),
            Block::AIR.default_state.id,
            BlockFlags::empty(),
        );
        world.set_block_state(
            &BlockPos::new(5, 65, 8),
            Block::AIR.default_state.id,
            BlockFlags::empty(),
        );
        seeker.get_mob_entity().tick_brain(&*seeker);
        assert_eq!(potential_job_site(&boxed), Some(site));

        // Moving an unreachable villager out of its cell invalidates the cache without block edits.
        enclose_cell(&world, 4, 4);
        let moved = spawn_villager(&world, 4.5, 4.5, VillagerProfession::Librarian);
        let seeker_two = spawn_villager(&world, 7.5, 7.5, VillagerProfession::None);
        install_yield_brain(&moved, None, Vec::new());
        install_yield_brain(&seeker_two, Some(site), vec![moved.clone()]);

        seeker_two.get_mob_entity().tick_brain(&*seeker_two);
        assert!(moved.unreachable_job_sites.get().is_some());
        moved.get_entity().set_pos(Vector3::new(9.5, 64.0, 8.5));
        seeker_two.get_mob_entity().tick_brain(&*seeker_two);

        assert_eq!(potential_job_site(&moved), Some(site));
        Ok(())
    }
}
