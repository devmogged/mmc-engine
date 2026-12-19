use pumpkin_data::chunk::{
    Biome, NETHER_FLAT_BIOME_TREE, OVERWORLD_FLAT_BIOME_TREE, StaticFlatBiomeTree,
};
use pumpkin_data::dimension::Dimension;
use pumpkin_util::math::position::BlockPos;
use rustc_hash::FxHashSet;

use crate::biome::BiomeSupplier;
use crate::generation::biome_coords;
use crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler;

use super::{VanillaGenerator, WorldGenerator};

/// Finds the closest position whose sampled biome id is contained in
/// `targets`, mirroring vanilla's `BiomeSource.findClosestBiome3d`.
///
/// The search spirals outwards from `origin` ring by ring in steps of
/// `horizontal_step` blocks up to `horizontal_radius`, probing each column at
/// y levels spreading out from the origin y in steps of `vertical_step`
/// (staying within the dimension's build height). The first match wins, which
/// approximates the nearest one just like vanilla.
///
/// Returns the block position of the sample point plus the concrete biome
/// found there.
#[must_use]
#[expect(clippy::implicit_hasher)]
pub fn find_closest_biome_3d(
    world_gen: &WorldGenerator,
    origin: BlockPos,
    targets: &FxHashSet<u8>,
    horizontal_radius: i32,
    horizontal_step: i32,
    vertical_step: i32,
) -> Option<(BlockPos, &'static Biome)> {
    match world_gen {
        WorldGenerator::Flat(flat) => {
            // Superflat worlds use a single fixed biome everywhere, matching
            // the resolution in `FlatGenerator::step_to_biomes`.
            let name = flat.biome.strip_prefix("minecraft:").unwrap_or(&flat.biome);
            let biome = Biome::from_name(name).unwrap_or(&Biome::PLAINS);
            targets.contains(&biome.id).then_some((origin, biome))
        }
        WorldGenerator::Noise(generator) => find_in_noise_world(
            generator,
            origin,
            targets,
            horizontal_radius,
            horizontal_step,
            vertical_step,
        ),
        WorldGenerator::Hybrid(hybrid) if hybrid.uses_vanilla_biomes_only() => {
            hybrid.vanilla.as_deref().and_then(|generator| {
                find_in_noise_world(
                    generator,
                    origin,
                    targets,
                    horizontal_radius,
                    horizontal_step,
                    vertical_step,
                )
            })
        }
        // Plugin generators only expose biomes by generating a whole chunk, so
        // there is no sampler to search against.
        WorldGenerator::Custom(_) | WorldGenerator::Hybrid(_) => None,
    }
}

fn find_in_noise_world(
    generator: &VanillaGenerator,
    origin: BlockPos,
    targets: &FxHashSet<u8>,
    horizontal_radius: i32,
    horizontal_step: i32,
    vertical_step: i32,
) -> Option<(BlockPos, &'static Biome)> {
    // Vanilla intersects the request with `BiomeSource#possibleBiomes` first,
    // so asking for a biome that cannot generate in this dimension returns
    // immediately instead of scanning the whole search radius.
    if !targets
        .iter()
        .any(|target| generator.possible_biomes.contains(&u16::from(*target)))
    {
        return None;
    }

    let supplier = &generator.biome_supplier;

    let mut sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);

    // `level.getMinY() + 1` to `level.getMaxY() + 1` in vanilla.
    let min_y = i32::from(generator.settings.shape.min_y) + 1;
    let max_y =
        i32::from(generator.settings.shape.min_y) + i32::from(generator.settings.shape.height);
    let ys = out_from_origin(origin.0.y, min_y, max_y, vertical_step);

    let check_column = |x: i32, z: i32, sampler: &mut MultiNoiseSampler| {
        let biome_x = biome_coords::from_block(x);
        let biome_z = biome_coords::from_block(z);
        for &y in &ys {
            let biome = supplier.biome(biome_x, biome_coords::from_block(y), biome_z, sampler);
            if targets.contains(&biome.id) {
                return Some((BlockPos::new(x, y, z), biome));
            }
        }
        None
    };

    let rings = horizontal_radius / horizontal_step;
    for radius in 0..=rings {
        if radius == 0 {
            if let Some(found) = check_column(origin.0.x, origin.0.z, &mut sampler) {
                return Some(found);
            }
            continue;
        }

        // Perimeter of the square ring at Chebyshev distance `radius`.
        for dx in -radius..=radius {
            for dz in [-radius, radius] {
                let x = origin.0.x + dx * horizontal_step;
                let z = origin.0.z + dz * horizontal_step;
                if let Some(found) = check_column(x, z, &mut sampler) {
                    return Some(found);
                }
            }
        }
        for dz in (1 - radius)..radius {
            for dx in [-radius, radius] {
                let x = origin.0.x + dx * horizontal_step;
                let z = origin.0.z + dz * horizontal_step;
                if let Some(found) = check_column(x, z, &mut sampler) {
                    return Some(found);
                }
            }
        }
    }

    None
}

/// The ids of every biome the given dimension's biome source can produce.
#[must_use]
pub fn possible_biomes(dimension: &Dimension) -> FxHashSet<u8> {
    let mut out = FxHashSet::default();
    if *dimension == Dimension::THE_END {
        // Matches the fixed set in `TheEndBiomeSupplier`.
        for biome in [
            &Biome::THE_END,
            &Biome::END_HIGHLANDS,
            &Biome::END_MIDLANDS,
            &Biome::SMALL_END_ISLANDS,
            &Biome::END_BARRENS,
        ] {
            out.insert(biome.id);
        }
    } else if *dimension == Dimension::THE_NETHER {
        collect_tree_biomes(&NETHER_FLAT_BIOME_TREE, &mut out);
    } else {
        collect_tree_biomes(&OVERWORLD_FLAT_BIOME_TREE, &mut out);
    }
    out
}

fn collect_tree_biomes(tree: &StaticFlatBiomeTree, out: &mut FxHashSet<u8>) {
    for node in tree.nodes {
        if node.child_or_leaf < 0 {
            out.insert((!node.child_or_leaf) as u8);
        }
    }
}

/// Y levels to probe, ordered outwards from `origin` (upwards first) and
/// clamped to `[min, max]`, mirroring vanilla's `Mth.outFromOrigin`.
fn out_from_origin(origin: i32, min: i32, max: i32, step: i32) -> Vec<i32> {
    let start = origin.clamp(min, max);
    let mut ys = vec![start];
    let mut distance = step;
    loop {
        let up = start + distance;
        let down = start - distance;
        if up > max && down < min {
            break;
        }
        if up <= max {
            ys.push(up);
        }
        if down >= min {
            ys.push(down);
        }
        distance += step;
    }
    ys
}
