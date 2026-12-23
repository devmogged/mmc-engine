use std::sync::Arc;

use pumpkin_data::{
    Block, BlockState, BlockStateId,
    biome::Biome,
    block_properties::blocks_movement,
    fluid::{Fluid, FluidState},
    placed_feature::PlacedFeature,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    HeightMap,
    math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
    random::RandomGenerator,
};
use pumpkin_world::{
    ProtoChunk,
    chunk::ChunkHeightmapType,
    generation::{
        blender::blending_data::BlendingData, configured_feature_by_name,
        height_limit::HeightLimitView, native_features::native_entity_payload,
        proto_chunk::GenerationCache,
    },
    tick::ScheduledTick,
    world::{BlockAccessor, BlockFlags},
};
use rustc_hash::FxHashMap;

use crate::block::entities::block_entity_from_nbt;
use crate::world::World;

pub struct WorldGenerationCache {
    world: Arc<World>,
    center: ProtoChunk,
    pending: Vec<(BlockPos, BlockStateId)>,
    overlay: FxHashMap<BlockPos, BlockStateId>,
    block_entities: Vec<(Option<BlockStateId>, NbtCompound)>,
}

impl WorldGenerationCache {
    /// Place a named configured feature with the caller's random stream.
    pub fn place_configured_feature(
        world: &Arc<World>,
        name: &str,
        pos: BlockPos,
        random: &mut RandomGenerator,
    ) -> bool {
        let portal = world.level.world_portal.load_full();
        let (Some(feature), Some(portal)) = (configured_feature_by_name(name), portal.as_ref())
        else {
            return false;
        };
        if !world.is_loaded(&pos) {
            return false;
        }
        let mut cache = Self::new(world.clone(), &pos);
        let (bottom_y, height) = (cache.bottom_y(), cache.height());
        if !feature.generate(
            &mut cache,
            &**portal,
            bottom_y,
            height,
            PlacedFeature::Runtime("moddedmc:live_configured_feature"),
            random,
            pos,
        ) {
            return false;
        }
        cache.apply();
        true
    }

    #[must_use]
    pub fn new(world: Arc<World>, pos: &BlockPos) -> Self {
        let generator = world.level.world_gen();
        let center = ProtoChunk::new(pos.0.x >> 4, pos.0.z >> 4, &generator);
        Self {
            world,
            center,
            pending: Vec::new(),
            overlay: FxHashMap::default(),
            block_entities: Vec::new(),
        }
    }

    fn read(&self, pos: &BlockPos) -> BlockStateId {
        self.overlay
            .get(pos)
            .copied()
            .unwrap_or_else(|| self.world.get_block_state_id(pos))
    }

    fn heightmap(&self, heightmap: ChunkHeightmapType, x: i32, z: i32) -> i32 {
        let min_y = self.world.dimension.min_y;
        self.world
            .level
            .loaded_chunks
            .get(&Vector2::new(x >> 4, z >> 4))
            .map_or(min_y, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(heightmap, x & 15, z & 15, min_y)
                    + 1
            })
    }

    pub fn apply(self) {
        self.apply_while(|| true);
    }

    pub(super) fn apply_while(self, current: impl Fn() -> bool) {
        for (pos, state_id) in self.pending {
            if !current() {
                return;
            }
            self.world
                .set_block_state(&pos, state_id, BlockFlags::NOTIFY_ALL);
        }
        for tick in self.center.block_ticks {
            self.world.schedule_block_tick_with_delay(
                tick.value,
                tick.position,
                tick.delay,
                tick.priority,
            );
        }
        for tick in self.center.fluid_ticks {
            self.world.schedule_fluid_tick(
                tick.value,
                tick.position,
                tick.delay.clamp(0, i32::from(u8::MAX)) as u8,
                tick.priority,
            );
        }
        for (target, nbt) in self.block_entities {
            if !current() {
                return;
            }
            if let Some(expected) = target {
                let (Some(x), Some(y), Some(z)) =
                    (nbt.get_int("x"), nbt.get_int("y"), nbt.get_int("z"))
                else {
                    continue;
                };
                let pos = BlockPos(Vector3::new(x, y, z));
                if self.world.get_block_state_id_if_loaded(&pos) != Some(expected) {
                    continue;
                }
            }
            if let Some(block_entity) = block_entity_from_nbt(&nbt) {
                self.world.add_block_entity(block_entity);
            }
        }
    }
}

impl HeightLimitView for WorldGenerationCache {
    fn height(&self) -> u16 {
        self.world.dimension.height as u16
    }

    fn bottom_y(&self) -> i8 {
        self.world.dimension.min_y as i8
    }
}

impl BlockAccessor for WorldGenerationCache {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        Block::from_state_id(self.read(position))
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        BlockState::from_id(self.read(position))
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.read(position)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        BlockState::from_id_with_block(self.read(position))
    }
}

impl GenerationCache for WorldGenerationCache {
    fn get_center_chunk_mut(&mut self) -> &mut ProtoChunk {
        &mut self.center
    }

    fn get_center_chunk(&self) -> &ProtoChunk {
        &self.center
    }

    fn get_chunk_mut(&mut self, _chunk_x: i32, _chunk_z: i32) -> Option<&mut ProtoChunk> {
        None
    }

    fn get_chunk(&self, _chunk_x: i32, _chunk_z: i32) -> Option<&ProtoChunk> {
        None
    }

    fn try_get_proto_chunk(&self, _chunk_x: i32, _chunk_z: i32) -> Option<&ProtoChunk> {
        None
    }

    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        self.read(&BlockPos(*pos))
    }

    fn native_feature_state(&self, pos: &Vector3<i32>) -> Option<BlockStateId> {
        let pos = BlockPos(*pos);
        self.overlay
            .get(&pos)
            .copied()
            .or_else(|| self.world.get_block_state_id_if_loaded(&pos))
    }

    fn native_feature_replace(
        &mut self,
        pos: &Vector3<i32>,
        current: BlockStateId,
        next: BlockStateId,
    ) -> bool {
        let next_state = next.to_state();
        if current == next
            || [current, next].into_iter().any(|id| {
                id.to_state().has_block_entity()
                    && pumpkin_data::content::state(id.as_u32())
                        .and_then(|entry| entry.entity)
                        .is_none()
            })
        {
            return false;
        }
        self.set_block_state(pos, next_state);
        true
    }

    fn native_feature_replace_with_block_entity(
        &mut self,
        pos: Vector3<i32>,
        current: BlockStateId,
        next: BlockStateId,
        payload: NbtCompound,
    ) -> bool {
        if self.block_entities.iter().any(|(_, nbt)| {
            nbt.get_int("x") == Some(pos.x)
                && nbt.get_int("y") == Some(pos.y)
                && nbt.get_int("z") == Some(pos.z)
        }) {
            return false;
        }
        let Some(payload) = native_entity_payload(pos, current, next, payload) else {
            return false;
        };
        self.set_block_state(&pos, next.to_state());
        self.block_entities.push((Some(next), payload));
        true
    }

    fn native_feature_ocean_floor_height(&self, x: i32, z: i32) -> Option<i32> {
        let bottom = i32::from(self.bottom_y());
        self.native_feature_state(&Vector3::new(x, bottom, z))?;
        let top = bottom + i32::from(self.height());
        Some(
            (bottom..top)
                .rev()
                .find(|&y| {
                    self.native_feature_state(&Vector3::new(x, y, z))
                        .is_some_and(|id| blocks_movement(id.to_state(), id.to_block_id()))
                })
                .map_or(bottom, |y| y + 1),
        )
    }

    fn schedule_block_tick(&mut self, tick: ScheduledTick<&'static Block>) {
        self.center.block_ticks.push(tick);
    }

    fn schedule_fluid_tick(&mut self, tick: ScheduledTick<&'static Fluid>) {
        self.center.fluid_ticks.push(tick);
    }

    fn get_fluid_and_fluid_state(&self, position: &Vector3<i32>) -> (&'static Fluid, FluidState) {
        Fluid::fluid_state_of(self.read(&BlockPos(*position)))
    }

    fn set_block_state(&mut self, pos: &Vector3<i32>, block_state: &BlockState) {
        let position = BlockPos(*pos);
        self.overlay.insert(position, block_state.id);
        self.pending.push((position, block_state.id));
    }

    fn add_block_entity(&mut self, pos: &Vector3<i32>, mut nbt: NbtCompound) {
        nbt.put_int("x", pos.x);
        nbt.put_int("y", pos.y);
        nbt.put_int("z", pos.z);
        self.block_entities.push((None, nbt));
    }

    fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::MotionBlocking, x, z)
    }

    fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::MotionBlockingNoLeaves, x, z)
    }

    fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32 {
        match heightmap {
            HeightMap::WorldSurfaceWg
            | HeightMap::WorldSurface
            | HeightMap::OceanFloorWg
            | HeightMap::OceanFloor => self.top_block_height_exclusive(x, z),
            HeightMap::MotionBlocking => self.top_motion_blocking_block_height_exclusive(x, z),
            HeightMap::MotionBlockingNoLeaves => {
                self.top_motion_blocking_block_no_leaves_height_exclusive(x, z)
            }
        }
    }

    fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::WorldSurface, x, z)
    }

    fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::WorldSurface, x, z)
    }

    fn is_air(&self, local_pos: &Vector3<i32>) -> bool {
        BlockState::from_id(self.read(&BlockPos(*local_pos))).is_air()
    }

    fn get_biome_for_terrain_gen(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        self.world.get_biome(&BlockPos::new(x, y, z))
    }

    fn get_blending_data(&self, _chunk_x: i32, _chunk_z: i32) -> Option<&BlendingData> {
        None
    }
}
