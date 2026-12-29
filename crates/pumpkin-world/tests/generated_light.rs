#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Light that world generation produces for a fixed seed. Light engine optimisations must not
//! change it; a mismatch means generated lighting changed.
use pumpkin_data::BlockStateId;
use pumpkin_data::dimension::Dimension;
use pumpkin_util::world_seed::Seed;
use pumpkin_world::chunk_system::{Chunk, StagedChunkEnum, generate_single_chunk};
use pumpkin_world::generation::get_world_gen;
use pumpkin_world::world::WorldPortalExt;

// Re-recorded for 26.4 terrain; the light engine itself did not change.
const EXPECTED_LIGHT_HASH: u64 = 0xcca2_7814_36b6_882e;

struct BlockRegistry;

impl WorldPortalExt for BlockRegistry {
    fn can_place_at(
        &self,
        _block: &pumpkin_data::Block,
        _state: &pumpkin_data::BlockState,
        _block_accessor: &dyn pumpkin_world::world::BlockAccessor,
        _block_pos: &pumpkin_util::math::position::BlockPos,
    ) -> bool {
        true
    }

    fn mirror(
        &self,
        block: &pumpkin_data::Block,
        state_id: BlockStateId,
        mirror: pumpkin_data::Mirror,
    ) -> &'static pumpkin_data::BlockState {
        block.mirror(state_id, mirror)
    }

    fn rotate(
        &self,
        block: &pumpkin_data::Block,
        state_id: BlockStateId,
        rotation: pumpkin_data::Rotation,
    ) -> &'static pumpkin_data::BlockState {
        block.rotate(state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        _cache: &mut dyn pumpkin_world::generation::proto_chunk::GenerationCache,
        _biome: &'static pumpkin_data::chunk::Biome,
        _chunk_x: i32,
        _chunk_z: i32,
    ) {
    }
}

#[test]
fn generated_light_matches_recorded_output() {
    let world_gen = *get_world_gen(
        Seed(42),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
    );
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (chunk_x, chunk_z) in [(0, 0), (5, -3), (-9, 12)] {
        let Chunk::Proto(chunk) = generate_single_chunk(
            &world_gen,
            &BlockRegistry,
            chunk_x,
            chunk_z,
            StagedChunkEnum::Lighting,
        ) else {
            panic!("lighting stage should leave a proto chunk");
        };
        let light = &chunk.light;
        for section in light.sky_light.iter().chain(light.block_light.iter()) {
            for y in 0..16 {
                for z in 0..16 {
                    for x in 0..16 {
                        hash =
                            (hash ^ u64::from(section.get(x, y, z))).wrapping_mul(0x0100_0000_01b3);
                    }
                }
            }
        }
    }
    assert_eq!(
        hash, EXPECTED_LIGHT_HASH,
        "generated light changed: {hash:#018x}"
    );
}
