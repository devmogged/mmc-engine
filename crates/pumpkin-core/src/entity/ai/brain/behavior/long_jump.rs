use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityPose;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_util::math::boundingbox::{BoundingBox, EntityDimensions};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;
use rand::seq::SliceRandom;

use super::super::BrainTick;
use super::super::memory::{
    MemoryModuleId, MemoryStatus,
    position_tracker::{BlockPosTracker, PositionTracker},
    types,
};
use super::Behavior;
use crate::entity::ai::pathfinder::BoundedReachability;
use crate::entity::ai::pathfinder::node::PathType;
use crate::entity::ai::pathfinder::pathfinding_context::PathfindingContext;
use crate::entity::mob::Mob;
use crate::world::World;

const LONG_JUMP_TIME_OUT_DURATION: i32 = 100;
const FIND_JUMP_TRIES: i32 = 20;
const PREPARE_JUMP_DURATION: i64 = 40;
const MIN_PATHFIND_DISTANCE_TO_VALID_JUMP: f32 = 8.0;
const TIME_OUT_DURATION: i32 = 200;
const ALLOWED_ANGLES: [i32; 4] = [65, 70, 75, 80];

/// Inclusive range sampled like `UniformInt`.
pub type TimeBetweenLongJumps = (i32, i32);

fn sample(tick: &BrainTick<'_>, range: TimeBetweenLongJumps) -> i32 {
    tick.mob.get_random().random_range(range.0..=range.1)
}

/// Keeps the mob in its jumping pose until it lands, then starts the cooldown.
pub struct LongJumpMidJump {
    time_between_long_jumps: TimeBetweenLongJumps,
    landing_sound: Sound,
}

impl LongJumpMidJump {
    #[must_use]
    pub const fn new(time_between_long_jumps: TimeBetweenLongJumps, landing_sound: Sound) -> Self {
        Self {
            time_between_long_jumps,
            landing_sound,
        }
    }
}

impl Behavior for LongJumpMidJump {
    fn entry_conditions(&self) -> &[(MemoryModuleId, MemoryStatus)] {
        const CONDITIONS: [(MemoryModuleId, MemoryStatus); 2] = [
            (types::LOOK_TARGET.id(), MemoryStatus::Registered),
            (types::LONG_JUMP_MID_JUMP.id(), MemoryStatus::ValuePresent),
        ];
        &CONDITIONS
    }

    fn min_duration(&self) -> i32 {
        LONG_JUMP_TIME_OUT_DURATION
    }

    fn max_duration(&self) -> i32 {
        LONG_JUMP_TIME_OUT_DURATION
    }

    fn can_still_use(&mut self, tick: &mut BrainTick<'_>) -> bool {
        !tick.mob.get_entity().on_ground.load(Relaxed)
    }

    fn start(&mut self, tick: &mut BrainTick<'_>) {
        tick.mob
            .get_mob_entity()
            .living_entity
            .discard_friction
            .store(true, Relaxed);
        tick.set_pose(EntityPose::LongJumping);
    }

    fn stop(&mut self, tick: &mut BrainTick<'_>, _timed_out: bool) {
        let entity = tick.mob.get_entity();
        let landing = entity.on_ground.load(Relaxed).then(|| {
            let velocity = entity.velocity.load();
            entity.velocity.store(Vector3::new(
                velocity.x * f64::from(0.1f32),
                velocity.y,
                velocity.z * f64::from(0.1f32),
            ));
            (self.landing_sound, entity.pos.load())
        });
        let world = tick.world.clone();
        let cooldown_range = self.time_between_long_jumps;
        tick.defer_with_update(
            move |mob| {
                let entity = mob.get_entity();
                if let Some((sound, position)) = landing {
                    // Both sends can synchronously call packet listeners.
                    entity.send_velocity();
                    world.play_sound_fine(sound, SoundCategory::Neutral, &position, 2.0, 1.0);
                }
                let living = &mob.get_mob_entity().living_entity;
                living.discard_friction.store(false, Relaxed);
                if !entity.is_removed() && Arc::ptr_eq(&entity.world.load(), &world) {
                    entity.set_pose(EntityPose::Standing);
                }
            },
            move |tick, ()| {
                tick.state.erase(types::LONG_JUMP_MID_JUMP.id());
                let cooldown = sample(tick, cooldown_range);
                tick.state.set(types::LONG_JUMP_COOLDOWN_TICKS, cooldown);
            },
        );
    }

    fn debug_name(&self) -> &'static str {
        "LongJumpMidJump"
    }
}

#[derive(Clone, Copy)]
struct PossibleJump {
    target_pos: BlockPos,
    weight: i32,
}

enum ReachabilityState {
    Uncomputed,
    Unavailable,
    Ready(BoundedReachability),
}

struct JumpArcParams {
    mob_pos: Vector3<f64>,
    gravity: f64,
    dimensions: EntityDimensions,
    max_jump_velocity: f32,
}

/// Prefers landing on `tag` with chance `chance`, falling back to any other candidate.
pub struct PreferredBlock {
    pub tag: &'static tag::Tag,
    pub chance: f32,
}

/// Jumps to a random reachable spot the mob could not simply walk to.
pub struct LongJumpToRandomPos {
    time_between_long_jumps: TimeBetweenLongJumps,
    max_long_jump_height: i32,
    max_long_jump_width: i32,
    max_jump_velocity_multiplier: f32,
    jump_sound: fn(&dyn Mob) -> Sound,
    acceptable_landing_spot: fn(&dyn Mob, BlockPos) -> bool,
    preferred: Option<PreferredBlock>,
    jump_candidates: Vec<PossibleJump>,
    weight_tree: Vec<i32>,
    total_weight: i32,
    remaining_candidates: usize,
    bit_top: usize,
    not_preferred_jump_candidates: VecDeque<PossibleJump>,
    currently_wanting_preferred_ones: bool,
    initial_position: Option<Vector3<f64>>,
    chosen_jump: Option<Vector3<f64>>,
    find_jump_tries: i32,
    prepare_jump_start: i64,
}

impl LongJumpToRandomPos {
    #[must_use]
    pub const fn new(
        time_between_long_jumps: TimeBetweenLongJumps,
        max_long_jump_height: i32,
        max_long_jump_width: i32,
        max_jump_velocity_multiplier: f32,
        jump_sound: fn(&dyn Mob) -> Sound,
        acceptable_landing_spot: fn(&dyn Mob, BlockPos) -> bool,
        preferred: Option<PreferredBlock>,
    ) -> Self {
        Self {
            time_between_long_jumps,
            max_long_jump_height,
            max_long_jump_width,
            max_jump_velocity_multiplier,
            jump_sound,
            acceptable_landing_spot,
            preferred,
            jump_candidates: Vec::new(),
            weight_tree: Vec::new(),
            total_weight: 0,
            remaining_candidates: 0,
            bit_top: 0,
            not_preferred_jump_candidates: VecDeque::new(),
            currently_wanting_preferred_ones: false,
            initial_position: None,
            chosen_jump: None,
            find_jump_tries: 0,
            prepare_jump_start: 0,
        }
    }

    fn rebuild_weight_tree(&mut self) {
        let len = self.jump_candidates.len();
        self.remaining_candidates = len;
        self.weight_tree.clear();
        self.weight_tree.resize(len + 1, 0);
        let mut total = 0i32;
        for (idx, jump) in self.jump_candidates.iter().enumerate() {
            self.weight_tree[idx + 1] = jump.weight;
            total += jump.weight;
        }
        for i in 1..=len {
            let parent = i + i.isolate_lowest_one();
            if parent <= len {
                self.weight_tree[parent] += self.weight_tree[i];
            }
        }
        self.total_weight = total;
        self.bit_top = if len == 0 {
            0
        } else {
            1usize << (usize::BITS - 1 - len.leading_zeros())
        };
    }

    fn take_candidate_by_selection(&mut self, mut remaining: i32) -> Option<PossibleJump> {
        if self.total_weight <= 0 || self.remaining_candidates == 0 {
            return None;
        }
        let mut pos = 0usize;
        let mut step = self.bit_top;
        while step != 0 {
            let next = pos + step;
            if next < self.weight_tree.len() && self.weight_tree[next] <= remaining {
                remaining -= self.weight_tree[next];
                pos = next;
            }
            step >>= 1;
        }
        let jump = *self.jump_candidates.get(pos)?;
        let weight = jump.weight;
        let mut idx = pos + 1;
        let tree_len = self.weight_tree.len();
        while idx < tree_len {
            self.weight_tree[idx] -= weight;
            idx += idx.isolate_lowest_one();
        }
        self.total_weight -= weight;
        self.remaining_candidates -= 1;
        Some(jump)
    }

    fn take_random_candidate(&mut self, tick: &BrainTick<'_>) -> Option<PossibleJump> {
        if self.total_weight <= 0 || self.remaining_candidates == 0 {
            return None;
        }
        let selection = tick.mob.get_random().random_range(0..self.total_weight);
        self.take_candidate_by_selection(selection)
    }

    fn get_jump_candidate(&mut self, tick: &BrainTick<'_>) -> Option<PossibleJump> {
        let Some(preferred_tag) = self
            .preferred
            .as_ref()
            .filter(|_| self.currently_wanting_preferred_ones)
            .map(|preferred| preferred.tag)
        else {
            return self.take_random_candidate(tick);
        };
        while self.remaining_candidates > 0 {
            if let Some(jump) = self.take_random_candidate(tick) {
                if tick
                    .world
                    .get_block(&jump.target_pos.down())
                    .has_tag(preferred_tag)
                {
                    return Some(jump);
                }
                self.not_preferred_jump_candidates.push_back(jump);
            }
        }
        self.not_preferred_jump_candidates.pop_front()
    }

    fn pick_candidate(&mut self, tick: &mut BrainTick<'_>) {
        let entity = tick.mob.get_entity();
        let body_pos = entity.block_pos.load();
        let living = &tick.mob.get_mob_entity().living_entity;
        let arc_params = JumpArcParams {
            mob_pos: entity.pos.load(),
            gravity: tick.mob.get_gravity(),
            dimensions: entity.get_dimensions(EntityPose::LongJumping),
            max_jump_velocity: (living.get_attribute_value(&Attributes::JUMP_STRENGTH)
                * f64::from(self.max_jump_velocity_multiplier))
                as f32,
        };
        let mut reachability = ReachabilityState::Uncomputed;
        let mut deferred_look_candidates: Vec<BlockPos> = Vec::new();

        while self.remaining_candidates > 0 {
            let Some(jump) = self.get_jump_candidate(tick) else {
                continue;
            };
            let target_pos = jump.target_pos;
            if (body_pos.0.x == target_pos.0.x && body_pos.0.z == target_pos.0.z)
                || !(self.acceptable_landing_spot)(tick.mob, target_pos)
            {
                continue;
            }
            if matches!(reachability, ReachabilityState::Uncomputed) {
                reachability = tick
                    .mob
                    .get_mob_entity()
                    .steered()
                    .navigator()
                    .compute_bounded_reachability(living, MIN_PATHFIND_DISTANCE_TO_VALID_JUMP)
                    .map_or(ReachabilityState::Unavailable, ReachabilityState::Ready);
            }
            if let ReachabilityState::Ready(cache) = &reachability
                && cache.is_definitely_reachable(tick.world, target_pos)
            {
                deferred_look_candidates.push(target_pos);
                continue;
            }
            let Some(jump_vector) = Self::calculate_optimal_jump_vector(
                tick.mob,
                tick.world,
                &arc_params,
                target_pos.to_centered_f64(),
            ) else {
                continue;
            };
            let tracker: Arc<dyn PositionTracker> = Arc::new(BlockPosTracker::new(target_pos));
            tick.state.set(types::LOOK_TARGET, tracker);
            let is_reachable = match &mut reachability {
                ReachabilityState::Ready(cache) => tick
                    .mob
                    .get_mob_entity()
                    .steered()
                    .navigator()
                    .is_reachable_within_cached(
                        living,
                        target_pos,
                        MIN_PATHFIND_DISTANCE_TO_VALID_JUMP,
                        cache,
                    ),
                ReachabilityState::Uncomputed | ReachabilityState::Unavailable => false,
            };
            if !is_reachable {
                self.chosen_jump = Some(jump_vector);
                self.prepare_jump_start = tick.time;
                return;
            }
        }

        if let ReachabilityState::Ready(cache) = &mut reachability {
            Self::restore_last_walkable_look_target(
                tick,
                &arc_params,
                &deferred_look_candidates,
                cache,
            );
        }
    }

    fn restore_last_walkable_look_target(
        tick: &mut BrainTick<'_>,
        arc_params: &JumpArcParams,
        deferred_look_candidates: &[BlockPos],
        cache: &mut BoundedReachability,
    ) {
        let living = &tick.mob.get_mob_entity().living_entity;
        for &target_pos in deferred_look_candidates.iter().rev() {
            if Self::calculate_optimal_jump_vector(
                tick.mob,
                tick.world,
                arc_params,
                target_pos.to_centered_f64(),
            )
            .is_some()
            {
                let tracker: Arc<dyn PositionTracker> = Arc::new(BlockPosTracker::new(target_pos));
                tick.state.set(types::LOOK_TARGET, tracker);
                let _ = tick
                    .mob
                    .get_mob_entity()
                    .steered()
                    .navigator()
                    .is_reachable_within_cached(
                        living,
                        target_pos,
                        MIN_PATHFIND_DISTANCE_TO_VALID_JUMP,
                        cache,
                    );
                break;
            }
        }
    }

    fn calculate_optimal_jump_vector(
        mob: &dyn Mob,
        world: &World,
        params: &JumpArcParams,
        target: Vector3<f64>,
    ) -> Option<Vector3<f64>> {
        let mut angles = ALLOWED_ANGLES;
        angles.shuffle(&mut rand::rng());
        angles.into_iter().find_map(|angle| {
            calculate_jump_vector_for_angle_in_world(mob, world, params, target, angle, true)
        })
    }

    fn set_half_cooldown(&self, tick: &mut BrainTick<'_>) {
        let cooldown = sample(tick, self.time_between_long_jumps) / 2;
        tick.state.set(types::LONG_JUMP_COOLDOWN_TICKS, cooldown);
    }
}

impl Behavior for LongJumpToRandomPos {
    fn entry_conditions(&self) -> &[(MemoryModuleId, MemoryStatus)] {
        const CONDITIONS: [(MemoryModuleId, MemoryStatus); 3] = [
            (types::LOOK_TARGET.id(), MemoryStatus::Registered),
            (
                types::LONG_JUMP_COOLDOWN_TICKS.id(),
                MemoryStatus::ValueAbsent,
            ),
            (types::LONG_JUMP_MID_JUMP.id(), MemoryStatus::ValueAbsent),
        ];
        &CONDITIONS
    }

    fn min_duration(&self) -> i32 {
        TIME_OUT_DURATION
    }

    fn max_duration(&self) -> i32 {
        TIME_OUT_DURATION
    }

    fn check_extra_start_conditions(&mut self, tick: &mut BrainTick<'_>) -> bool {
        let entity = tick.mob.get_entity();
        let can_start = entity.on_ground.load(Relaxed)
            && !entity.is_in_water()
            && !entity.touching_lava.load(Relaxed)
            && tick.world.get_block(&entity.block_pos.load()) != &pumpkin_data::Block::HONEY_BLOCK;
        if !can_start {
            self.set_half_cooldown(tick);
        }
        can_start
    }

    fn can_still_use(&mut self, tick: &mut BrainTick<'_>) -> bool {
        let entity = tick.mob.get_entity();
        let is_valid = self.initial_position == Some(entity.pos.load())
            && self.find_jump_tries > 0
            && !entity.is_in_water()
            && (self.chosen_jump.is_some() || self.remaining_candidates > 0);
        if !is_valid && !tick.state.has_memory_value(types::LONG_JUMP_MID_JUMP.id()) {
            self.set_half_cooldown(tick);
            tick.state.erase(types::LOOK_TARGET.id());
        }
        is_valid
    }

    fn start(&mut self, tick: &mut BrainTick<'_>) {
        self.chosen_jump = None;
        self.find_jump_tries = FIND_JUMP_TRIES;
        let entity = tick.mob.get_entity();
        self.initial_position = Some(entity.pos.load());
        let mob_pos = entity.block_pos.load();
        let (width, height) = (self.max_long_jump_width, self.max_long_jump_height);
        self.jump_candidates.clear();
        for z in mob_pos.0.z - width..=mob_pos.0.z + width {
            for y in mob_pos.0.y - height..=mob_pos.0.y + height {
                for x in mob_pos.0.x - width..=mob_pos.0.x + width {
                    let pos = BlockPos::new(x, y, z);
                    if pos == mob_pos {
                        continue;
                    }
                    let (dx, dy, dz) = (x - mob_pos.0.x, y - mob_pos.0.y, z - mob_pos.0.z);
                    self.jump_candidates.push(PossibleJump {
                        target_pos: pos,
                        weight: dx * dx + dy * dy + dz * dz,
                    });
                }
            }
        }
        self.rebuild_weight_tree();
        if let Some(preferred) = &self.preferred {
            self.not_preferred_jump_candidates.clear();
            self.currently_wanting_preferred_ones =
                tick.mob.get_random().random::<f32>() < preferred.chance;
        }
    }

    fn tick(&mut self, tick: &mut BrainTick<'_>) {
        let Some(chosen_jump) = self.chosen_jump else {
            self.find_jump_tries -= 1;
            self.pick_candidate(tick);
            return;
        };
        if tick.time - self.prepare_jump_start >= PREPARE_JUMP_DURATION {
            let entity = tick.mob.get_entity();
            entity.yaw.store(entity.body_yaw.load());
            let living = &tick.mob.get_mob_entity().living_entity;
            living.discard_friction.store(true, Relaxed);
            let length = chosen_jump.length();
            let length_with_jump_boost = length + f64::from(living.get_jump_boost_power());
            entity
                .velocity
                .store(chosen_jump * (length_with_jump_boost / length));
            tick.state.set(types::LONG_JUMP_MID_JUMP, true);
            let sound = (self.jump_sound)(tick.mob);
            let position = entity.pos.load();
            let world = tick.world.clone();
            tick.defer(move |mob| {
                mob.get_entity().send_velocity();
                world.play_sound_fine(sound, SoundCategory::Neutral, &position, 1.0, 1.0);
            });
        }
    }

    fn debug_name(&self) -> &'static str {
        "LongJumpToRandomPos"
    }
}

/// The landing check used when a mob passes none of its own.
#[must_use]
pub fn default_acceptable_landing_spot(mob: &dyn Mob, target_pos: BlockPos) -> bool {
    let entity = mob.get_entity();
    let world = entity.world.load_full();
    if !world.get_block_state(&target_pos.down()).is_solid_render() {
        return false;
    }
    let mut context = PathfindingContext::without_cache(entity.block_pos.load().0, world);
    let path_type = context.get_land_node_type(target_pos.0);
    mob.get_mob_entity()
        .steered()
        .navigator()
        .get_pathfinding_malus(path_type)
        == 0.0
}

/// Whether the landing cell is a trapdoor or the air above one.
#[must_use]
pub fn lands_on_trapdoor(mob: &dyn Mob, target_pos: BlockPos) -> bool {
    let entity = mob.get_entity();
    let world = entity.world.load_full();
    let target_is_air = world.get_block_state(&target_pos).is_air();
    let context = PathfindingContext::without_cache(entity.block_pos.load().0, world);
    context.compute_path_type_from_state(target_pos.0) == PathType::Trapdoor
        || (target_is_air
            && context.compute_path_type_from_state(target_pos.down().0) == PathType::Trapdoor)
}

/// Launch velocity reaching `target` at `angle` degrees, if one exists below the cap.
#[must_use]
pub fn calculate_jump_vector_for_angle(
    mob: &dyn Mob,
    target: Vector3<f64>,
    max_jump_velocity: f32,
    angle: i32,
    check_collision: bool,
) -> Option<Vector3<f64>> {
    let entity = mob.get_entity();
    let world = entity.world.load();
    let params = JumpArcParams {
        mob_pos: entity.pos.load(),
        gravity: mob.get_gravity(),
        dimensions: entity.get_dimensions(EntityPose::LongJumping),
        max_jump_velocity,
    };
    calculate_jump_vector_for_angle_in_world(mob, &world, &params, target, angle, check_collision)
}

fn calculate_jump_vector_for_angle_in_world(
    mob: &dyn Mob,
    world: &World,
    params: &JumpArcParams,
    target: Vector3<f64>,
    angle: i32,
    check_collision: bool,
) -> Option<Vector3<f64>> {
    let mob_pos = params.mob_pos;
    let direction_plane =
        Vector3::new(target.x - mob_pos.x, 0.0, target.z - mob_pos.z).normalize() * 0.5;
    let direction = target - direction_plane - mob_pos;
    let angrad = angle as f32 * std::f32::consts::PI / 180.0;
    let xz_ang = direction.z.atan2(direction.x);
    let r2 = direction.x * direction.x + direction.z * direction.z;
    let r = r2.sqrt();
    let y = direction.y;
    let g = params.gravity;
    let sin2ang = f64::from(2.0 * angrad).sin();
    let cosangsqr = f64::from(angrad).cos().powi(2);
    let sinangrad = f64::from(angrad).sin();
    let cosangrad = f64::from(angrad).cos();
    let sin_xz_ang = xz_ang.sin();
    let cos_xz_ang = xz_ang.cos();
    let v0sqr = r2 * g / (r * sin2ang - 2.0 * y * cosangsqr);
    if v0sqr < 0.0 {
        return None;
    }
    let v0 = v0sqr.sqrt();
    if v0 > f64::from(params.max_jump_velocity) {
        return None;
    }
    let v0r = v0 * cosangrad;
    let v0y = v0 * sinangrad;
    if check_collision {
        let samples = (r / v0r).ceil() as i32 * 2;
        let mut ri = 0.0;
        let mut previous: Option<Vector3<f64>> = None;
        for _ in 0..samples - 1 {
            ri += r / f64::from(samples);
            let yi =
                sinangrad / cosangrad * ri - ri.powi(2) * g / (2.0 * v0sqr * cosangrad.powi(2));
            let sample = Vector3::new(
                mob_pos.x + ri * cos_xz_ang,
                mob_pos.y + yi,
                mob_pos.z + ri * sin_xz_ang,
            );
            if let Some(previous) = previous
                && !is_clear_transition(mob, world, &params.dimensions, previous, sample)
            {
                return None;
            }
            previous = Some(sample);
        }
    }
    Some(Vector3::new(v0r * cos_xz_ang, v0y, v0r * sin_xz_ang) * f64::from(0.95f32))
}

fn is_clear_transition(
    mob: &dyn Mob,
    world: &World,
    dimensions: &EntityDimensions,
    from: Vector3<f64>,
    to: Vector3<f64>,
) -> bool {
    let direction = to - from;
    let min_dimension = f64::from(dimensions.width.min(dimensions.height));
    let checks = (direction.length() / min_dimension).ceil() as i32;
    let step = direction.normalize() * (min_dimension * f64::from(0.9f32));
    let mut next = from;
    for i in 0..checks {
        next = if i == checks - 1 { to } else { next + step };
        let bounding_box = BoundingBox::new_from_pos(next.x, next.y, next.z, dimensions);
        if !world.no_collision(mob, bounding_box) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};

    use arc_swap::ArcSwap;
    use pumpkin_config::world::LevelConfig;
    use pumpkin_data::{
        Block, dimension::Dimension, entity::EntityType, environment_attribute::Activity,
    };
    use pumpkin_util::{
        math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
        world_seed::Seed,
    };
    use pumpkin_world::{chunk::ChunkData, level::Level, world::BlockFlags, world_info::LevelData};

    use super::*;
    use crate::block::registry::default_registry;
    use crate::entity::ai::brain::{Brain, activity::ActivityData, behavior::Timed};
    use crate::entity::passive::goat::GoatEntity;
    use crate::entity::{Entity, EntityBase};

    fn fixture_world(folder: &tempfile::TempDir) -> Arc<World> {
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD.clone(),
        );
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
        world
    }

    #[test]
    fn fenwick_weighted_selection_matches_linear_removal_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut behavior = LongJumpToRandomPos::new(
            (40, 40),
            2,
            2,
            1.5,
            |_| Sound::EntityGoatLongJump,
            default_acceptable_landing_spot,
            None,
        );
        let mut reference = Vec::with_capacity(60);
        for i in 0..60i32 {
            let jump = PossibleJump {
                target_pos: BlockPos::new(i, 64, -i),
                weight: (i % 17) + 1,
            };
            behavior.jump_candidates.push(jump);
            reference.push(jump);
        }
        behavior.rebuild_weight_tree();

        let mut state: u64 = 0x517c_c1b7_2722_0a95;
        while !reference.is_empty() {
            let total: i32 = reference.iter().map(|jump| jump.weight).sum();
            assert_eq!(behavior.total_weight, total);
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let selection = ((state >> 33) as i32).rem_euclid(total);

            let mut rem = selection;
            let idx = reference
                .iter()
                .position(|jump| {
                    rem -= jump.weight;
                    rem < 0
                })
                .ok_or("selection within total weight")?;
            let expected = reference.remove(idx);
            let actual = behavior
                .take_candidate_by_selection(selection)
                .ok_or("fenwick draw failed")?;
            assert_eq!(actual.target_pos, expected.target_pos);
            assert_eq!(actual.weight, expected.weight);
        }
        assert_eq!(behavior.remaining_candidates, 0);
        assert_eq!(behavior.total_weight, 0);
        assert!(behavior.take_candidate_by_selection(0).is_none());
        Ok(())
    }

    fn install_goat_long_jump_brain(goat: &GoatEntity, width: i32) {
        let mut brain = Brain::default();
        brain.add_activity(ActivityData::with_priority_start(
            Activity::Core,
            0,
            vec![Box::new(Timed::new(LongJumpToRandomPos::new(
                (40, 40),
                2,
                width,
                3.571_428_8,
                |_| Sound::EntityGoatLongJump,
                default_acceptable_landing_spot,
                None,
            )))],
        ));
        brain.register_memory(types::LOOK_TARGET.id());
        brain.register_memory(types::LONG_JUMP_COOLDOWN_TICKS.id());
        brain.register_memory(types::LONG_JUMP_MID_JUMP.id());
        goat.mob_entity.set_brain(brain);
    }

    #[tokio::test]
    async fn long_jump_skips_walkable_flat_ground_and_jumps_across_gap()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let flat_world = fixture_world(&folder);
        let stone = Block::STONE.default_state.id;
        for x in 2..=13 {
            for z in 2..=13 {
                flat_world.set_block_state(&BlockPos::new(x, 63, z), stone, BlockFlags::empty());
            }
        }
        let goat = GoatEntity::new(Entity::new(
            flat_world.clone(),
            Vector3::new(7.5, 64.0, 7.5),
            &EntityType::GOAT,
        ));
        goat.get_entity().on_ground.store(true, Relaxed);
        flat_world.add_entity_silent(goat.clone());

        flat_world.set_block_state(
            &BlockPos::new(3, 64, 3),
            Block::OAK_TRAPDOOR.default_state.id,
            BlockFlags::empty(),
        );
        flat_world.set_block_state(
            &BlockPos::new(4, 64, 3),
            Block::LILY_PAD.default_state.id,
            BlockFlags::empty(),
        );
        assert!(lands_on_trapdoor(goat.as_ref(), BlockPos::new(3, 64, 3)));
        assert!(lands_on_trapdoor(goat.as_ref(), BlockPos::new(3, 65, 3)));
        assert!(lands_on_trapdoor(goat.as_ref(), BlockPos::new(4, 64, 3)));
        assert!(!lands_on_trapdoor(goat.as_ref(), BlockPos::new(7, 64, 7)));
        flat_world.set_block_state(
            &BlockPos::new(3, 64, 3),
            Block::AIR.default_state.id,
            BlockFlags::empty(),
        );
        flat_world.set_block_state(
            &BlockPos::new(4, 64, 3),
            Block::AIR.default_state.id,
            BlockFlags::empty(),
        );

        install_goat_long_jump_brain(&goat, 3);
        goat.mob_entity.tick_brain(goat.as_ref());
        goat.mob_entity.with_brain(goat.as_ref(), |brain| {
            assert!(brain.get(types::LOOK_TARGET).is_some());
            assert!(brain.get(types::LONG_JUMP_COOLDOWN_TICKS).is_none());
        });
        goat.mob_entity.tick_brain(goat.as_ref());
        goat.mob_entity.with_brain(goat.as_ref(), |brain| {
            assert!(brain.get(types::LOOK_TARGET).is_none());
            assert_eq!(brain.get(types::LONG_JUMP_COOLDOWN_TICKS), Some(&20));
        });

        let gap_folder = tempfile::tempdir()?;
        let gap_world = fixture_world(&gap_folder);
        gap_world.set_block_state(&BlockPos::new(7, 63, 7), stone, BlockFlags::empty());
        gap_world.set_block_state(&BlockPos::new(10, 63, 7), stone, BlockFlags::empty());
        let jumper = GoatEntity::new(Entity::new(
            gap_world.clone(),
            Vector3::new(7.5, 64.0, 7.5),
            &EntityType::GOAT,
        ));
        jumper.get_entity().on_ground.store(true, Relaxed);
        gap_world.add_entity_silent(jumper.clone());

        install_goat_long_jump_brain(&jumper, 4);
        jumper.mob_entity.tick_brain(jumper.as_ref());
        jumper.mob_entity.tick_brain(jumper.as_ref());
        jumper.mob_entity.with_brain(jumper.as_ref(), |brain| {
            let look = brain
                .get(types::LOOK_TARGET)
                .map(|tracker| tracker.current_block_position());
            assert_eq!(look, Some(BlockPos::new(10, 64, 7)));
            assert!(brain.get(types::LONG_JUMP_COOLDOWN_TICKS).is_none());
        });
        Ok(())
    }
}
