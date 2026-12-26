#![allow(clippy::print_stdout, clippy::needless_pass_by_value)]

use crate::{
    biome::seed_nether_cache_for_test,
    generation::{
        generator::WorldGenerator, get_world_gen,
        noise::router::multi_noise_sampler::MultiNoiseSampler, proto_chunk::ProtoChunk,
    },
};
use pumpkin_data::chunk::{BiomeTree, NETHER_BIOME_SOURCE};
use pumpkin_data::dimension::Dimension;
use pumpkin_util::world_seed::Seed;

#[derive(serde::Deserialize)]
struct BiomeHashesJson {
    seed: u64,
    overworld: DimensionBiomeHashes,
    the_nether: DimensionBiomeHashes,
    the_end: DimensionBiomeHashes,
}

#[derive(serde::Deserialize)]
struct DimensionBiomeHashes {
    min_section_y: i32,
    max_section_y: i32,
    hashes: Vec<(i32, i32, String)>,
}

fn verify_biome_hashes_for_dimension(dim: Dimension, data: &DimensionBiomeHashes, seed: u64) {
    use rayon::prelude::*;
    let is_nether = dim == Dimension::THE_NETHER;
    let world_gen = get_world_gen(Seed(seed), dim, false, Vec::new(), String::new());
    let WorldGenerator::Noise(generator) = &*world_gen else {
        unreachable!()
    };

    data.hashes.par_iter().for_each(|(cx, cz, expected_hash)| {
        if is_nether {
            seed_nether_cache_for_test(None);
        }
        let mut chunk = ProtoChunk::new(*cx, *cz, &world_gen);
        chunk.step_to_biomes(generator);
        let actual_hash =
            compute_proto_chunk_biome_hash(&chunk, data.min_section_y, data.max_section_y);
        if is_nether && &actual_hash != expected_hash {
            // Vanilla retains the previous R-tree leaf on an exact climate-distance tie.
            // The dump contains no previous-leaf history; Rayon scheduling must not choose it.
            let hashes = nether_hashes_for_cache_histories(&world_gen, *cx, *cz, data);
            assert!(
                hashes.contains(expected_hash),
                "Biome hash mismatch at chunk ({cx}, {cz}): expected {expected_hash}, got {hashes:?}"
            );
            return;
        }
        assert_eq!(
            &actual_hash, expected_hash,
            "Biome hash mismatch at chunk ({cx}, {cz})"
        );
    });
}

fn nether_hashes_for_cache_histories(
    world_gen: &WorldGenerator,
    cx: i32,
    cz: i32,
    data: &DimensionBiomeHashes,
) -> Vec<String> {
    let WorldGenerator::Noise(generator) = world_gen else {
        unreachable!()
    };
    let BiomeTree::Branch { nodes, .. } = &NETHER_BIOME_SOURCE else {
        unreachable!()
    };
    std::iter::once(None)
        .chain(nodes.iter().map(Some))
        .map(|previous| {
            seed_nether_cache_for_test(previous);
            let mut chunk = ProtoChunk::new(cx, cz, world_gen);
            chunk.step_to_biomes(generator);

            // Check every candidate against the original unflattened R-tree using scalar
            // climate samples in generation order, not just against an alternate hash.
            let mut reference_leaf = previous;
            let mut sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);
            for section_y in data.min_section_y..=data.max_section_y {
                for x in 0..4 {
                    for y in 0..4 {
                        for z in 0..4 {
                            let y = section_y * 4 + y;
                            let point = sampler.sample(cx * 4 + x, y, cz * 4 + z);
                            let reference = NETHER_BIOME_SOURCE
                                .get(&point.convert_to_list(), &mut reference_leaf);
                            assert_eq!(chunk.get_biome(x, y, z), reference,
                                "Nether R-tree mismatch at chunk ({cx}, {cz}), quart ({x}, {y}, {z})");
                        }
                    }
                }
            }
            compute_proto_chunk_biome_hash(&chunk, data.min_section_y, data.max_section_y)
        })
        .collect()
}

#[test]
fn nether_reported_chunk_preserves_vanilla_tie_history() {
    let json: BiomeHashesJson = include_json!("../../../../../assets/tests/biome_hashes.json");
    let (cx, cz, expected) = json
        .the_nether
        .hashes
        .iter()
        .find(|(cx, cz, _)| (*cx, *cz) == (121290, -208809))
        .unwrap();
    let world_gen = get_world_gen(
        Seed(json.seed),
        Dimension::THE_NETHER,
        false,
        Vec::new(),
        String::new(),
    );
    let hashes = nether_hashes_for_cache_histories(&world_gen, *cx, *cz, &json.the_nether);
    // 26.4 made climate maxima exclusive, which removed the 26.3 tie at this chunk: every
    // cache history must now reach the recorded vanilla hash.
    assert!(
        hashes.iter().all(|hash| hash == expected),
        "every cache history must reach the recorded vanilla hash: {hashes:?}"
    );
}

#[test]
fn nether_biome_hashes_match_vanilla() {
    let json: BiomeHashesJson = include_json!("../../../../../assets/tests/biome_hashes.json");
    verify_biome_hashes_for_dimension(Dimension::THE_NETHER, &json.the_nether, json.seed);
}

#[test]
fn end_biome_hashes_match_vanilla() {
    let json: BiomeHashesJson = include_json!("../../../../../assets/tests/biome_hashes.json");
    verify_biome_hashes_for_dimension(Dimension::THE_END, &json.the_end, json.seed);
}

#[test]
fn overworld_biome_hashes_match_vanilla() {
    let json: BiomeHashesJson = include_json!("../../../../../assets/tests/biome_hashes.json");
    verify_biome_hashes_for_dimension(Dimension::OVERWORLD, &json.overworld, json.seed);
}

fn compute_proto_chunk_biome_hash(
    chunk: &ProtoChunk,
    min_section_y: i32,
    max_section_y: i32,
) -> String {
    let mut ctx = md5::Context::new();
    for section_y in min_section_y..=max_section_y {
        ctx.consume([section_y as u8]);
        for y in 0..4i32 {
            for z in 0..4i32 {
                for x in 0..4i32 {
                    let biome = chunk.get_biome(x, section_y * 4 + y, z);
                    let name = biome
                        .registry_id
                        .strip_prefix("minecraft:")
                        .unwrap_or(biome.registry_id);
                    ctx.consume(name.as_bytes());
                }
            }
        }
    }
    format!("{:x}", ctx.finalize())
}
