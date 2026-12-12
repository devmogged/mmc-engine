use crate::generation::proto_chunk::GenerationCache;
use crate::lighting::engine::{BlockLightProvider, LightProvider};
use pumpkin_data::block_properties::{
    BlockProperties, GrassBlockLikeProperties, SnowLikeProperties,
};
use pumpkin_data::tag;
use pumpkin_data::{Block, BlockId, BlockState, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::random::RandomGenerator;

pub struct FreezeTopLayerFeature;

impl FreezeTopLayerFeature {
    pub fn generate<T: GenerationCache>(
        chunk: &mut T,
        _min_y: i8,
        _height: u16,
        _feature_name: pumpkin_data::placed_feature::PlacedFeature,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let origin_x = pos.0.x;
        let origin_z = pos.0.z;
        let sea_level = chunk.get_sea_level();

        for dx in 0..16i32 {
            for dz in 0..16i32 {
                let x = origin_x + dx;
                let z = origin_z + dz;

                let y = chunk.top_motion_blocking_block_height_exclusive(x, z);
                let biome = chunk.get_biome_for_terrain_gen(x, y, z);

                let can_freeze = biome.weather.base_temperature() <= 0.15;
                let below_vec = BlockPos::new(x, y - 1, z).0;
                // Freeze check
                let cached_below = if can_freeze {
                    let below = GenerationCache::get_block_state(chunk, &below_vec);
                    if below.to_block_id() == BlockId::WATER {
                        chunk.set_block_state(&below_vec, Block::ICE.default_state);
                        continue;
                    }
                    Some(below)
                } else {
                    None
                };

                // Snow check: skip compute_temperature and block lookups when precipitation is disabled
                if !biome.weather.has_precipitation() {
                    continue;
                }
                let top_temp =
                    biome
                        .weather
                        .compute_temperature(f64::from(x), y, f64::from(z), sea_level);

                if top_temp < 0.15 {
                    let top_vec = BlockPos::new(x, y, z).0;
                    let top_raw = GenerationCache::get_block_state(chunk, &top_vec);
                    if !top_raw.to_state().is_air() {
                        continue;
                    }
                    let below = cached_below
                        .unwrap_or_else(|| GenerationCache::get_block_state(chunk, &below_vec));
                    let below_block = below.to_block_id();
                    // topPos must be air; belowPos must not be air (something to stand on)
                    // with a full top face (unless overridden), in darkness (vanilla
                    // only forms snow where block light is below 10).
                    if !below.to_state().is_air()
                        && !below_block.has_tag(tag::Block::MINECRAFT_CANNOT_SUPPORT_SNOW_LAYER)
                        && (below_block.has_tag(tag::Block::MINECRAFT_SUPPORT_OVERRIDE_SNOW_LAYER)
                            || is_top_face_full(below.to_state())
                            || is_full_snow_layer(below))
                        && block_light_at(chunk, x, y, z) < 10
                    {
                        chunk.set_block_state(&top_vec, Block::SNOW.default_state);

                        // Update the `snowy` block-state property on the block below if it has one
                        if GrassBlockLikeProperties::handles_block_id(below_block) {
                            let block = below_block.to_block();
                            let mut props = GrassBlockLikeProperties::from_state_id(below);
                            props.snowy = true;
                            chunk.set_block_state(&below_vec, props.to_state_id(block).to_state());
                        }
                    }
                }
            }
        }

        true
    }
}

// `Block.isFaceFull` equivalent: the union of the collision shapes
// must fully cover the top face (per-shape checks miss multipart blocks
// whose boxes only cover it together).
fn is_top_face_full(state: &BlockState) -> bool {
    if state.is_full_cube() {
        return true;
    }
    let mut boxes = Vec::new();
    let mut xs = Vec::new();
    let mut zs = Vec::new();
    for shape in state.get_block_collision_shapes() {
        if shape.max.y < 1.0 {
            continue;
        }
        let (x0, x1) = (shape.min.x.max(0.0), shape.max.x.min(1.0));
        let (z0, z1) = (shape.min.z.max(0.0), shape.max.z.min(1.0));
        if x0 < x1 && z0 < z1 {
            if x0 <= 0.0 && x1 >= 1.0 && z0 <= 0.0 && z1 >= 1.0 {
                return true;
            }
            if xs.is_empty() {
                xs.extend_from_slice(&[0.0, 1.0]);
                zs.extend_from_slice(&[0.0, 1.0]);
            }
            xs.push(x0);
            xs.push(x1);
            zs.push(z0);
            zs.push(z1);
            boxes.push((x0, x1, z0, z1));
        }
    }
    if boxes.is_empty() {
        return false;
    }
    xs.sort_by(f64::total_cmp);
    zs.sort_by(f64::total_cmp);
    xs.dedup();
    zs.dedup();
    xs.windows(2).all(|xw| {
        zs.windows(2).all(|zw| {
            boxes
                .iter()
                .any(|&(x0, x1, z0, z1)| x0 <= xw[0] && xw[1] <= x1 && z0 <= zw[0] && zw[1] <= z1)
        })
    })
}

// Vanilla's `SnowLayerBlock.canSurvive` also accepts a full eight-layer snow
// block as support, even though its collision shape is only 7/8 blocks tall.
fn is_full_snow_layer(state: BlockStateId) -> bool {
    state.to_block_id() == BlockId::SNOW && SnowLikeProperties::from_state_id(state).layers == 8
}

/// Block light at a world position during generation. Sections without
/// computed light read as 0, matching vanilla worldgen behavior.
fn block_light_at<T: GenerationCache>(chunk: &T, x: i32, y: i32, z: i32) -> u8 {
    let Some(proto) = chunk.get_chunk(x >> 4, z >> 4) else {
        return 0;
    };
    let Ok(section_idx) = usize::try_from((y - i32::from(proto.bottom_y())) / 16) else {
        return 0;
    };
    BlockLightProvider::get_light_proto(
        proto,
        section_idx,
        (x & 15) as usize,
        (y & 15) as usize,
        (z & 15) as usize,
    )
}
