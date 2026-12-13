use crate::ProtoChunk;
use crate::generation::generator::WorldGenerator;
use crate::world::WorldPortalExt;
use pumpkin_config::lighting::LightingEngineConfig;

use super::{Cache, Chunk, StagedChunkEnum};

pub fn generate_single_chunk(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    chunk_x: i32,
    chunk_z: i32,
    target_stage: StagedChunkEnum,
) -> Chunk {
    generate_single_chunk_with_radius(
        generator,
        block_registry,
        chunk_x,
        chunk_z,
        target_stage,
        target_stage.get_direct_radius(),
    )
}

pub fn generate_single_chunk_with_lighting(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    lighting_config: &LightingEngineConfig,
    chunk_x: i32,
    chunk_z: i32,
    target_stage: StagedChunkEnum,
) -> Chunk {
    generate_single_chunk_with_radius_and_lighting(
        generator,
        block_registry,
        lighting_config,
        chunk_x,
        chunk_z,
        target_stage,
        target_stage.get_direct_radius(),
    )
}

pub fn generate_single_chunk_with_radius(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    chunk_x: i32,
    chunk_z: i32,
    target_stage: StagedChunkEnum,
    radius: i32,
) -> Chunk {
    generate_single_chunk_with_radius_and_lighting(
        generator,
        block_registry,
        &LightingEngineConfig::Default,
        chunk_x,
        chunk_z,
        target_stage,
        radius,
    )
}

pub fn generate_single_chunk_with_radius_and_lighting(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    lighting_config: &LightingEngineConfig,
    chunk_x: i32,
    chunk_z: i32,
    target_stage: StagedChunkEnum,
    radius: i32,
) -> Chunk {
    let mut cache = Cache::new(chunk_x - radius, chunk_z - radius, radius * 2 + 1);

    for dx in -radius..=radius {
        for dz in -radius..=radius {
            let new_x = chunk_x + dx;
            let new_z = chunk_z + dz;

            let proto_chunk = Box::new(ProtoChunk::new(new_x, new_z, generator));

            cache.chunks.push(Chunk::Proto(proto_chunk));
        }
    }

    let stages = [
        StagedChunkEnum::Biomes,
        StagedChunkEnum::StructureStart,
        StagedChunkEnum::StructureReferences,
        StagedChunkEnum::Noise,
        StagedChunkEnum::Surface,
        StagedChunkEnum::Carvers,
        StagedChunkEnum::Features,
        StagedChunkEnum::Lighting,
        StagedChunkEnum::Spawn,
        StagedChunkEnum::Full,
    ];

    for &stage in &stages {
        if stage as u8 > target_stage as u8 {
            break;
        }

        if matches!(
            stage,
            StagedChunkEnum::Biomes
                | StagedChunkEnum::StructureStart
                | StagedChunkEnum::StructureReferences
        ) {
            cache.advance_all(stage, generator, block_registry, lighting_config);
        } else {
            cache.advance(stage, generator, block_registry, lighting_config);
        }
    }

    let mid = ((cache.size * cache.size) >> 1) as usize;
    cache.chunks.swap_remove(mid)
}

/// Generates a contiguous batch of chunks using a shared 1-chunk border halo.
///
/// `Biomes`, `StructureStart`, and `StructureReferences` run once per halo chunk
/// (`(w+2)*(h+2)` instead of `9*w*h`, a 4x reduction on a 4x4 Pump v3 group),
/// while interior features and lighting share the tile grid without cloning.
#[allow(clippy::too_many_lines)]
pub fn generate_tile_with_lighting(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    lighting_config: &LightingEngineConfig,
    coords: &[pumpkin_util::math::vector2::Vector2<i32>],
) -> Vec<(
    pumpkin_util::math::vector2::Vector2<i32>,
    crate::level::SyncChunk,
)> {
    use rayon::prelude::*;

    if coords.is_empty() {
        return Vec::new();
    }

    let mut min_x = i32::MAX;
    let mut max_x = i32::MIN;
    let mut min_z = i32::MAX;
    let mut max_z = i32::MIN;
    for pos in coords {
        min_x = min_x.min(pos.x);
        max_x = max_x.max(pos.x);
        min_z = min_z.min(pos.y);
        max_z = max_z.max(pos.y);
    }

    let w = max_x - min_x + 1;
    let h = max_z - min_z + 1;
    if coords.len() <= 1 || w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > 64 {
        return coords
            .par_iter()
            .filter_map(|&pos| {
                let chunk = generate_single_chunk_with_lighting(
                    generator,
                    block_registry,
                    lighting_config,
                    pos.x,
                    pos.y,
                    StagedChunkEnum::Full,
                );
                match chunk {
                    Chunk::Level(data) => Some((pos, data)),
                    Chunk::Proto(_) => None,
                }
            })
            .collect();
    }

    let origin_x = min_x - 1;
    let origin_z = min_z - 1;
    let gw = (w + 2) as usize;
    let gh = (h + 2) as usize;
    let total = gw * gh;

    // Phase 1 (parallel): build the shared (w+2)x(h+2) halo through Biomes,
    // StructureStart, and StructureReferences once per chunk.
    let mut grid: Vec<Option<Chunk>> = (0..total)
        .into_par_iter()
        .map(|idx| {
            let gx = (idx / gh) as i32;
            let gz = (idx % gh) as i32;
            let cx = origin_x + gx;
            let cz = origin_z + gz;
            let mut single = Cache::new(cx, cz, 1);
            single
                .chunks
                .push(Chunk::Proto(Box::new(ProtoChunk::new(cx, cz, generator))));
            single.advance_index(
                0,
                StagedChunkEnum::Biomes,
                generator,
                block_registry,
                lighting_config,
            );
            single.advance_index(
                0,
                StagedChunkEnum::StructureStart,
                generator,
                block_registry,
                lighting_config,
            );
            single.advance_index(
                0,
                StagedChunkEnum::StructureReferences,
                generator,
                block_registry,
                lighting_config,
            );
            single.chunks.pop()
        })
        .collect();

    let grid_idx = |cx: i32, cz: i32| -> usize {
        ((cx - origin_x) as usize) * gh + ((cz - origin_z) as usize)
    };

    // Deduplicate requested coordinates in deterministic order.
    let mut unique_coords: Vec<pumpkin_util::math::vector2::Vector2<i32>> =
        Vec::with_capacity(coords.len());
    for &pos in coords {
        if !unique_coords.contains(&pos) {
            unique_coords.push(pos);
        }
    }

    // Build SurfaceBiomeNeighborhood for every requested chunk BEFORE taking any
    // chunks out of `grid`, so adjacent requested chunks see each other's biomes.
    let neighborhoods: Vec<Option<super::generation_cache::SurfaceBiomeNeighborhood>> =
        unique_coords
            .iter()
            .map(|&pos| {
                let mut neighborhood =
                    super::generation_cache::SurfaceBiomeNeighborhood::new(pos.x, pos.y);
                for dx in -1..=1 {
                    for dz in -1..=1 {
                        let idx = grid_idx(pos.x + dx, pos.y + dz);
                        let chunk = grid[idx].as_ref()?;
                        if !neighborhood.push_chunk(chunk) {
                            return None;
                        }
                    }
                }
                Some(neighborhood)
            })
            .collect();

    let mut surface_tasks: Vec<(
        pumpkin_util::math::vector2::Vector2<i32>,
        Chunk,
        Option<super::generation_cache::SurfaceBiomeNeighborhood>,
    )> = Vec::with_capacity(unique_coords.len());

    for (&pos, nb) in unique_coords.iter().zip(neighborhoods) {
        let center_idx = grid_idx(pos.x, pos.y);
        if let Some(chunk) = grid[center_idx].take() {
            surface_tasks.push((pos, chunk, nb));
        }
    }

    // Phase 2 (parallel): advance requested chunks through Noise -> Surface -> Carvers.
    let stepped: Vec<(pumpkin_util::math::vector2::Vector2<i32>, Chunk)> = surface_tasks
        .into_par_iter()
        .map(|(pos, chunk, biomes)| {
            let mut single = Cache::new(pos.x, pos.y, 1);
            single.chunks.push(chunk);
            if let Some(nb) = biomes {
                single.set_surface_biomes(nb);
            }
            single.advance(
                StagedChunkEnum::Noise,
                generator,
                block_registry,
                lighting_config,
            );
            single.advance(
                StagedChunkEnum::Surface,
                generator,
                block_registry,
                lighting_config,
            );
            single.advance(
                StagedChunkEnum::Carvers,
                generator,
                block_registry,
                lighting_config,
            );
            (pos, single.chunks.pop().expect("single cache has 1 chunk"))
        })
        .collect();

    for (pos, chunk) in stepped {
        let idx = grid_idx(pos.x, pos.y);
        grid[idx] = Some(chunk);
    }

    // Phase 3: advance requested chunks through Features -> Lighting -> Spawn -> Full
    // stage-by-stage on the shared tile grid (zero cloning via Option::take).
    let shared_stages = [
        StagedChunkEnum::Features,
        StagedChunkEnum::Lighting,
        StagedChunkEnum::Spawn,
        StagedChunkEnum::Full,
    ];
    for stage in shared_stages {
        for &pos in &unique_coords {
            let mut window = Cache::new(pos.x - 1, pos.y - 1, 3);
            for dx in -1..=1 {
                for dz in -1..=1 {
                    let idx = grid_idx(pos.x + dx, pos.y + dz);
                    window
                        .chunks
                        .push(grid[idx].take().expect("halo cell present"));
                }
            }
            window.advance(stage, generator, block_registry, lighting_config);
            let mut iter = window.chunks.into_iter();
            for dx in -1..=1 {
                for dz in -1..=1 {
                    let idx = grid_idx(pos.x + dx, pos.y + dz);
                    grid[idx] = iter.next();
                }
            }
        }
    }

    let mut out = Vec::with_capacity(unique_coords.len());
    for pos in unique_coords {
        let idx = grid_idx(pos.x, pos.y);
        if let Some(Chunk::Level(data)) = grid[idx].take() {
            out.push((pos, data));
        }
    }
    out
}
