use pumpkin_data::{
    noise_settings::NoiseSettings,
    structures::{Structure, StructureKeys, StructureType},
    tag::{RegistryKey, get_tag_ids},
};
use pumpkin_util::math::position::BlockPos;

use crate::{
    ProtoChunk,
    biome::BiomeSupplier,
    generation::{
        biome_coords,
        generator::WorldGenerator,
        noise::router::multi_noise_sampler::MultiNoiseSampler,
        structure::structures::{
            StructureGenerator, StructureGeneratorContext, StructurePosition,
            buried_treasure::BuriedTreasureGenerator,
            create_chunk_random,
            desert_pyramid::DesertPyramidGenerator,
            end_city::EndCityGenerator,
            igloo::IglooGenerator,
            jigsaw::JigsawGenerator,
            jungle_temple::JungleTempleGenerator,
            mansion::MansionGenerator,
            mineshaft::MineshaftGenerator,
            nether_fortress::NetherFortressGenerator,
            nether_fossil::NetherFossilGenerator,
            ocean_monument::{OceanMonumentGenerator, has_valid_biomes},
            ocean_ruin::OceanRuinGenerator,
            ruined_portal::RuinedPortalGenerator,
            shipwreck::ShipwreckGenerator,
            stronghold::StrongholdGenerator,
            swamp_hut::SwampHutGenerator,
            template_layout,
        },
    },
};

pub(crate) mod height_sampler;
pub mod native;
pub mod piece;
pub mod placement;
pub mod replacement;
pub mod shiftable_piece;
pub mod structures;
pub mod template;

/// Generates the start requested by /place structure, bypassing placement and biome checks.
#[must_use]
pub fn generate_command_structure(
    key: &StructureKeys,
    structure: &Structure,
    generator: &WorldGenerator,
    pos: BlockPos,
) -> Option<StructurePosition> {
    let dimension = generator.dimension();
    let (settings, mut height_sampler) = match generator {
        WorldGenerator::Noise(noise) => (
            noise.settings,
            Some(height_sampler::NoiseHeightSampler::new(noise)),
        ),
        _ => (NoiseSettings::from_dimension(dimension), None),
    };
    let shape = settings.shape.trim_height(
        dimension.min_y as i8,
        (dimension.min_y + dimension.height) as u16,
    );
    let seed = generator.seed() as i64;
    let chunk_x = pos.0.x >> 4;
    let chunk_z = pos.0.z >> 4;
    let context = StructureGeneratorContext {
        seed,
        chunk_x,
        chunk_z,
        random: create_chunk_random(seed, chunk_x, chunk_z),
        sea_level: settings.sea_level,
        min_y: (shape.min_y as i32).max(dimension.min_y),
        height: shape.height.min(dimension.height as u16),
        height_sampler: height_sampler
            .as_mut()
            .map(|sampler| sampler as &mut dyn structures::HeightSampler),
        structure_key: Some(*key),
    };
    if let Some(handler) = native::get(*key)
        && let WorldGenerator::Noise(noise) = generator
    {
        let mut sampler = MultiNoiseSampler::generate(&noise.base_router.multi_noise);
        return native::find_start(handler, context, &mut |[x, y, z]| {
            Some(noise.biome_supplier.biome(x, y, z, &mut sampler))
        });
    }
    generate_structure_position(key, structure, context)
}

/// Creates a structure position by dispatching to the appropriate generator.
/// Does NOT perform biome validation — callers that require it should add
/// their own check after calling this function.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn generate_structure_position(
    key: &StructureKeys,
    structure: &Structure,
    context: StructureGeneratorContext<'_>,
) -> Option<StructurePosition> {
    generate_structure_position_checked(*key, structure, context, |_| true)
}

#[must_use]
#[allow(clippy::too_many_lines)]
fn generate_structure_position_checked(
    key: StructureKeys,
    structure: &Structure,
    context: StructureGeneratorContext<'_>,
    is_valid_biome: impl FnOnce(pumpkin_util::math::position::BlockPos) -> bool,
) -> Option<StructurePosition> {
    if let StructureKeys::Custom(_) = key
        && let Some(layout) = pumpkin_data::structure_registry::template_layout(key)
    {
        return template_layout::generate(layout, context, is_valid_biome);
    }
    // A datapack structure runs the generator of its codec type, configured by its own fields.
    let key = match key {
        StructureKeys::Custom(_) => match structure.structure_type {
            StructureType::Jigsaw => StructureKeys::VillagePlains,
            StructureType::BuriedTreasure => StructureKeys::BuriedTreasure,
            StructureType::DesertPyramid => StructureKeys::DesertPyramid,
            StructureType::EndCity => StructureKeys::EndCity,
            StructureType::Fortress => StructureKeys::Fortress,
            StructureType::Igloo => StructureKeys::Igloo,
            StructureType::JungleTemple => StructureKeys::JunglePyramid,
            StructureType::WoodlandMansion => StructureKeys::Mansion,
            StructureType::Mineshaft => StructureKeys::Mineshaft,
            StructureType::OceanMonument => StructureKeys::Monument,
            StructureType::NetherFossil => StructureKeys::NetherFossil,
            StructureType::OceanRuin => StructureKeys::OceanRuinCold,
            StructureType::Shipwreck => StructureKeys::Shipwreck,
            StructureType::Stronghold => StructureKeys::Stronghold,
            StructureType::SwampHut => StructureKeys::SwampHut,
            StructureType::RuinedPortal => StructureKeys::RuinedPortal,
            StructureType::Unknown => return None,
        },
        key => key,
    };
    match key {
        StructureKeys::Custom(_) => None,
        StructureKeys::BuriedTreasure => {
            BuriedTreasureGenerator::get_structure_position(&BuriedTreasureGenerator, context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::SwampHut => {
            SwampHutGenerator::get_structure_position(&SwampHutGenerator, context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::Stronghold => {
            StrongholdGenerator::get_structure_position(&StrongholdGenerator, context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::Fortress => {
            NetherFortressGenerator::get_structure_position(&NetherFortressGenerator, context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::NetherFossil => {
            NetherFossilGenerator::get_structure_position(&NetherFossilGenerator, context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::Igloo => IglooGenerator::get_structure_position(&IglooGenerator, context)
            .filter(|pos| is_valid_biome(pos.start_pos)),
        StructureKeys::DesertPyramid => DesertPyramidGenerator
            .get_structure_position(context)
            .filter(|pos| is_valid_biome(pos.start_pos)),
        StructureKeys::JunglePyramid => JungleTempleGenerator
            .get_structure_position(context)
            .filter(|pos| is_valid_biome(pos.start_pos)),
        StructureKeys::VillagePlains
        | StructureKeys::VillageDesert
        | StructureKeys::VillageSavanna
        | StructureKeys::VillageSnowy
        | StructureKeys::VillageTaiga
        | StructureKeys::AbandonedCampBambooJungle
        | StructureKeys::AbandonedCampBirchForest
        | StructureKeys::AbandonedCampCherryGrove
        | StructureKeys::AbandonedCampDappledForest
        | StructureKeys::AbandonedCampFlowerForest
        | StructureKeys::AbandonedCampForest
        | StructureKeys::AbandonedCampMeadow
        | StructureKeys::AbandonedCampOldGrowthBirchForest
        | StructureKeys::AbandonedCampOldGrowthPineTaiga
        | StructureKeys::AbandonedCampOldGrowthSpruceTaiga
        | StructureKeys::AbandonedCampPaleGarden
        | StructureKeys::AbandonedCampSavanna
        | StructureKeys::AbandonedCampSnowyTaiga
        | StructureKeys::AbandonedCampSparseJungle
        | StructureKeys::AbandonedCampSwamp
        | StructureKeys::AbandonedCampTaiga
        | StructureKeys::AbandonedCampWindsweptForest
        | StructureKeys::AbandonedCampWoodedBadlands
        | StructureKeys::AncientCity
        | StructureKeys::BastionRemnant
        | StructureKeys::PillagerOutpost
        | StructureKeys::TrailRuins
        | StructureKeys::TrialChambers => {
            let (Some(start_pool), Some(size)) = (structure.start_pool, structure.size) else {
                return None;
            };
            let mut generator =
                JigsawGenerator::new(start_pool, size).with_pool_aliases(structure.pool_aliases);
            if structure.use_expansion_hack.unwrap_or(false) {
                generator = generator.with_expansion_hack(true);
            }
            if let Some(start_jigsaw_name) = structure.start_jigsaw_name {
                generator = generator.with_start_jigsaw(start_jigsaw_name);
            }
            generator.get_structure_position_checked(context, is_valid_biome)
        }
        StructureKeys::Shipwreck | StructureKeys::ShipwreckBeached => {
            let generator = ShipwreckGenerator {
                is_beached: structure
                    .is_beached
                    .unwrap_or(key == StructureKeys::ShipwreckBeached),
            };
            generator
                .get_structure_position(context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::RuinedPortal
        | StructureKeys::RuinedPortalDesert
        | StructureKeys::RuinedPortalJungle
        | StructureKeys::RuinedPortalSwamp
        | StructureKeys::RuinedPortalMountain
        | StructureKeys::RuinedPortalOcean
        | StructureKeys::RuinedPortalNether => {
            let generator = RuinedPortalGenerator {
                setups: structure.setups,
            };
            generator
                .get_structure_position(context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::OceanRuinCold | StructureKeys::OceanRuinWarm => {
            let generator = OceanRuinGenerator {
                is_warm: structure
                    .biome_temp
                    .map_or(key == StructureKeys::OceanRuinWarm, |t| t == "warm"),
            };
            generator
                .get_structure_position(context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
        StructureKeys::EndCity => EndCityGenerator
            .get_structure_position(context)
            .filter(|pos| is_valid_biome(pos.start_pos)),
        StructureKeys::Mansion => MansionGenerator
            .get_structure_position(context)
            .filter(|pos| is_valid_biome(pos.start_pos)),
        StructureKeys::Monument => OceanMonumentGenerator
            .get_structure_position(context)
            .filter(|pos| is_valid_biome(pos.start_pos)),
        StructureKeys::Mineshaft | StructureKeys::MineshaftMesa => {
            let generator = MineshaftGenerator {
                is_mesa: structure
                    .mineshaft_type
                    .map_or(key == StructureKeys::MineshaftMesa, |t| t == "mesa"),
            };
            generator
                .get_structure_position(context)
                .filter(|pos| is_valid_biome(pos.start_pos))
        }
    }
}

/// The biomes a structure may start in (vanilla `Structure.biomes()`), resolved against the
/// datapack biome tags when a datapack registry is installed.
#[must_use]
pub fn structure_biome_ids(key: StructureKeys, structure: &Structure) -> Option<&'static [u16]> {
    pumpkin_data::structure_registry::biomes(key).or_else(|| {
        get_tag_ids(
            RegistryKey::WorldgenBiome,
            structure
                .biomes
                .strip_prefix('#')
                .unwrap_or(structure.biomes),
        )
    })
}

/// A biome tag's members, including the biomes datapacks added to it.
#[must_use]
pub fn biome_tag_ids(tag: &str) -> Option<&'static [u16]> {
    let tag = tag.strip_prefix('#').unwrap_or(tag);
    pumpkin_data::structure_registry::biome_tag(tag)
        .or_else(|| get_tag_ids(RegistryKey::WorldgenBiome, tag))
}

#[must_use]
pub fn try_generate_structure(
    key: &StructureKeys,
    structure: &Structure,
    seed: i64,
    chunk: &ProtoChunk,
    sea_level: i32,
    height_sampler: Option<&mut dyn crate::generation::structure::structures::HeightSampler>,
) -> Option<StructurePosition> {
    let biomes = structure_biome_ids(*key, structure)?;
    let random = create_chunk_random(seed, chunk.x, chunk.z);
    let context = StructureGeneratorContext {
        seed,
        chunk_x: chunk.x,
        chunk_z: chunk.z,
        random,
        sea_level,
        min_y: (chunk.generation_bottom_y() as i32).max(chunk.bottom_y() as i32),
        height: chunk.generation_height().min(chunk.height()),
        height_sampler,
        structure_key: Some(*key),
    };
    generate_structure_position_checked(*key, structure, context, |start_pos| {
        let biome_y = biome_coords::from_block(start_pos.0.y);
        let biome_height = (chunk.height() >> 2) as i32;
        let biome_bottom = biome_coords::from_block(chunk.bottom_y() as i32);
        let clamped_biome_y = biome_y.clamp(biome_bottom, biome_bottom + biome_height - 1);

        let current_biome = chunk.get_biome_id(
            biome_coords::from_block(start_pos.0.x),
            clamped_biome_y,
            biome_coords::from_block(start_pos.0.z),
        ) as u16;

        biomes.contains(&current_biome)
    })
}

#[must_use]
pub fn lazily_generate_structure(
    key: &StructureKeys,
    structure: &Structure,
    mut context: StructureGeneratorContext, // Replaces 5 separate arguments!
    biome_supplier: &dyn BiomeSupplier,
    multi_noise_sampler: &mut MultiNoiseSampler,
) -> Option<StructurePosition> {
    let biomes = structure_biome_ids(*key, structure)?;
    if let Some(handler) = native::get(*key) {
        let position = native::find_start(handler, context, &mut |[x, y, z]| {
            Some(biome_supplier.biome(x, y, z, multi_noise_sampler))
        })?;
        let [x, y, z] = [
            position.start_pos.0.x,
            position.start_pos.0.y,
            position.start_pos.0.z,
        ]
        .map(biome_coords::from_block);
        let biome = biome_supplier.biome(x, y, z, multi_noise_sampler);
        return biomes.contains(&u16::from(biome.id)).then_some(position);
    }
    if *key == StructureKeys::Monument {
        let center_x = crate::generation::positions::chunk_pos::get_center_x(context.chunk_x);
        let center_z = crate::generation::positions::chunk_pos::get_center_z(context.chunk_z);
        let start_y = context
            .height_sampler
            .as_deref_mut()
            .map_or(context.sea_level, |sampler| {
                sampler.estimate_ocean_floor_height(center_x, center_z)
            });
        if !has_valid_biomes(
            biome_supplier,
            multi_noise_sampler,
            context.chunk_x,
            context.chunk_z,
            context.sea_level,
            start_y,
        ) {
            return None;
        }
    }

    generate_structure_position_checked(*key, structure, context, |start_pos| {
        let biome_x = biome_coords::from_block(start_pos.0.x);
        let biome_y = biome_coords::from_block(start_pos.0.y);
        let biome_z = biome_coords::from_block(start_pos.0.z);

        let biome = biome_supplier.biome(biome_x, biome_y, biome_z, multi_noise_sampler);
        biomes.contains(&(biome.id as u16))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::{Seed, generator::VanillaGenerator};
    use pumpkin_data::dimension::Dimension;

    #[test]
    fn command_fortress_start_matches_natural_generation() {
        let seed = 20_261_120;
        let generator = WorldGenerator::Noise(Box::new(VanillaGenerator::new_with_settings(
            Seed(seed as u64),
            Dimension::THE_NETHER,
            None,
        )));
        let key = StructureKeys::Fortress;
        let structure = Structure::get(&key);
        let command =
            generate_command_structure(&key, structure, &generator, BlockPos::new(1074, 64, 258))
                .unwrap();
        let same_chunk =
            generate_command_structure(&key, structure, &generator, BlockPos::new(1087, 90, 271))
                .unwrap();
        let WorldGenerator::Noise(noise) = &generator else {
            unreachable!()
        };
        let chunk = ProtoChunk::new(67, 16, &generator);
        let mut sampler = height_sampler::NoiseHeightSampler::new(noise);
        let mut multi_noise = MultiNoiseSampler::generate(&noise.base_router.multi_noise);
        let natural = lazily_generate_structure(
            &key,
            structure,
            StructureGeneratorContext {
                seed,
                chunk_x: chunk.x,
                chunk_z: chunk.z,
                random: create_chunk_random(seed, chunk.x, chunk.z),
                sea_level: noise.settings.sea_level,
                min_y: (chunk.generation_bottom_y() as i32).max(chunk.bottom_y() as i32),
                height: chunk.generation_height().min(chunk.height()),
                height_sampler: Some(&mut sampler),
                structure_key: Some(key),
            },
            &noise.biome_supplier,
            &mut multi_noise,
        )
        .unwrap();
        let layout = |position: &StructurePosition| {
            let collector = position.collector.lock().unwrap();
            collector
                .pieces
                .iter()
                .map(|piece| {
                    (
                        piece.as_any().type_id(),
                        piece.bounding_box(),
                        piece.get_structure_piece().facing,
                    )
                })
                .collect::<Vec<_>>()
        };
        let expected = layout(&natural);
        assert!(!expected.is_empty());
        assert_eq!(command.start_pos, natural.start_pos);
        assert_eq!(layout(&command), expected);
        assert_eq!(layout(&same_chunk), expected);
    }
}
