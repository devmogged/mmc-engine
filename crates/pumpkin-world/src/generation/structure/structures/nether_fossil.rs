use std::sync::Arc;

use pumpkin_data::{
    Block, BlockDirection, BlockState, BlockStateId, Mirror, Rotation,
    structures::{Structure, StructureKeys},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    math::{block_box::BlockBox, position::BlockPos, vector3::Vector3},
    random::{RandomDeriverImpl, RandomGenerator, RandomImpl, legacy_rand::LegacyRand},
};

use crate::{
    ProtoChunk,
    generation::{
        positions::chunk_pos::{start_block_x, start_block_z},
        proto_chunk::GenerationCache,
        structure::{
            piece::StructurePieceType,
            structures::{
                StructureGenerator, StructureGeneratorContext, StructurePiece, StructurePieceBase,
                StructurePiecesCollector, StructurePosition, WorldPortalExt,
            },
            template::{
                BlockPlacer, StructurePlaceSettings, StructureTemplate, get_template,
                place_template,
                processor::{IgnoredBlock, StructureProcessor},
            },
        },
    },
};

pub const FOSSILS: [&str; 14] = [
    "nether_fossils/fossil_1",
    "nether_fossils/fossil_2",
    "nether_fossils/fossil_3",
    "nether_fossils/fossil_4",
    "nether_fossils/fossil_5",
    "nether_fossils/fossil_6",
    "nether_fossils/fossil_7",
    "nether_fossils/fossil_8",
    "nether_fossils/fossil_9",
    "nether_fossils/fossil_10",
    "nether_fossils/fossil_11",
    "nether_fossils/fossil_12",
    "nether_fossils/fossil_13",
    "nether_fossils/fossil_14",
];

pub struct NetherFossilGenerator;

impl StructureGenerator for NetherFossilGenerator {
    fn get_structure_position(
        &self,
        mut context: StructureGeneratorContext<'_>,
    ) -> Option<StructurePosition> {
        // Vanilla random call order (NetherFossilStructure.java):
        // 1. nextInt(16) for X offset within chunk
        // 2. nextInt(16) for Z offset within chunk
        // 3. height.sample(random, generationContext) for initial Y (uniform 32..125)
        // 4. Column scan downward to seaLevel (no random calls)
        //    If y <= seaLevel: return empty
        // 5. Rotation.getRandom(random) - nextInt(4)
        // 6. Util.getRandom(FOSSILS, random) - nextInt(14)

        let x = start_block_x(context.chunk_x) + context.random.next_bounded_i32(16);
        let z = start_block_z(context.chunk_z) + context.random.next_bounded_i32(16);

        let structure =
            Structure::get(&context.structure_key.unwrap_or(StructureKeys::NetherFossil));
        let initial_y =
            structure
                .start_height?
                .get(&mut context.random, context.min_y as i8, context.height);

        let mut y = initial_y;
        if let Some(sampler) = context.height_sampler.as_deref_mut() {
            let mut checked_column = false;
            while y > context.sea_level {
                let Some(current) = sampler.sample_column_block(x, z, y) else {
                    break;
                };
                checked_column = true;
                y -= 1;
                let below = sampler
                    .sample_column_block(x, z, y)
                    .unwrap_or(Block::AIR.default_state);
                if current.is_air()
                    && (Block::from_state_id(below.id) == &Block::SOUL_SAND
                        || below.is_side_solid(BlockDirection::Up))
                {
                    break;
                }
            }

            if checked_column && y <= context.sea_level {
                return None;
            }
        }

        let rotation_index = context.random.next_bounded_i32(4) as u8;
        let rotation = Rotation::from_index(rotation_index);

        let template_index = context.random.next_bounded_i32(FOSSILS.len() as i32) as usize;
        let template_name = FOSSILS[template_index];

        let template = get_template(template_name)?;
        let position = Vector3::new(x, y, z);

        let mut collector = StructurePiecesCollector::default();

        let piece = NetherFossilPiece::new(template, template_name.to_string(), position, rotation);

        collector.add_piece(Box::new(piece));

        Some(StructurePosition {
            start_pos: BlockPos::new(x, y, z),
            collector: Arc::new(collector.into()),
        })
    }
}

pub struct NetherFossilPiece {
    pub piece: StructurePiece,
    pub template: Arc<StructureTemplate>,
    pub template_name: String,
    pub place_settings: StructurePlaceSettings,
    pub template_position: Vector3<i32>,
}

impl NetherFossilPiece {
    #[must_use]
    pub fn new(
        template: Arc<StructureTemplate>,
        template_name: String,
        template_position: Vector3<i32>,
        rotation: Rotation,
    ) -> Self {
        let place_settings = make_settings(rotation);
        let bounding_box = template.get_bounding_box(&place_settings, template_position);

        Self {
            piece: StructurePiece::new(StructurePieceType::NetherFossil, bounding_box, 0),
            template,
            template_name,
            place_settings,
            template_position,
        }
    }

    fn place_fossil(&self, cache: &mut dyn GenerationCache, seed: i64, chunk_box: &BlockBox) {
        let fossil_box = self.piece.bounding_box;
        let mut enlarged_box = *chunk_box;
        enlarged_box.encompass(&fossil_box);
        place_template(
            &mut FossilPlacer(cache),
            &self.template,
            // place_template normalizes rotated coordinates to the minimum corner.
            fossil_box.min,
            (0, 0),
            self.place_settings.get_rotation(),
            true,
            false,
            self.place_settings.get_processors(),
            Some(&enlarged_box),
        );
        Self::place_dried_ghast(cache, seed, &fossil_box, &enlarged_box);
    }

    fn place_dried_ghast(
        cache: &mut dyn GenerationCache,
        seed: i64,
        fossil_box: &BlockBox,
        chunk_box: &BlockBox,
    ) {
        let size = fossil_box.max - fossil_box.min + Vector3::new(1, 1, 1);
        let center = fossil_box.min + Vector3::new(size.x / 2, size.y / 2, size.z / 2);
        let splitter = LegacyRand::from_seed(seed as u64).next_splitter();
        let mut random = splitter.split_pos(center.x, center.y, center.z);

        if random.next_f32() < 0.5 {
            let pos = Vector3::new(
                fossil_box.min.x + random.next_bounded_i32(size.x),
                fossil_box.min.y,
                fossil_box.min.z + random.next_bounded_i32(size.z),
            );
            if cache.is_air(&pos) && chunk_box.contains_pos(&pos) {
                let rotation = Rotation::from_index(random.next_bounded_i32(4) as u8);
                cache.set_block_state(&pos, Block::DRIED_GHAST.default_state.rotate(rotation));
            }
        }
    }
}

impl StructurePieceBase for NetherFossilPiece {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn get_structure_piece(&self) -> &StructurePiece {
        &self.piece
    }
    fn get_structure_piece_mut(&mut self) -> &mut StructurePiece {
        &mut self.piece
    }
    fn place(
        &mut self,
        chunk: &mut ProtoChunk,
        _block_registry: &dyn WorldPortalExt,
        _random: &mut RandomGenerator,
        seed: i64,
        chunk_box: &BlockBox,
    ) {
        self.place_fossil(chunk, seed, chunk_box);
    }

    fn place_in_cache(
        &mut self,
        cache: &mut dyn GenerationCache,
        _block_registry: &dyn WorldPortalExt,
        _random: &mut RandomGenerator,
        seed: i64,
        chunk_box: &BlockBox,
    ) {
        self.place_fossil(cache, seed, chunk_box);
    }
}

struct FossilPlacer<'a>(&'a mut dyn GenerationCache);

impl BlockPlacer for FossilPlacer<'_> {
    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        GenerationCache::get_block_state(self.0, pos)
    }

    fn set_block_state(&mut self, pos: &Vector3<i32>, state: &BlockState) {
        self.0.set_block_state(pos, state);
    }

    fn add_block_entity(&mut self, nbt: NbtCompound) {
        if let (Some(x), Some(y), Some(z)) = (nbt.get_int("x"), nbt.get_int("y"), nbt.get_int("z"))
        {
            self.0.add_block_entity(&Vector3::new(x, y, z), nbt);
        }
    }

    fn get_height(&self, heightmap: pumpkin_util::HeightMap, x: i32, z: i32) -> Option<i32> {
        Some(GenerationCache::get_top_y(&*self.0, &heightmap, x, z))
    }
}

fn make_settings(rotation: Rotation) -> StructurePlaceSettings {
    StructurePlaceSettings::new()
        .set_rotation(rotation)
        .set_mirror(Mirror::None)
        .add_processor(StructureProcessor::BlockIgnore(vec![
            IgnoredBlock {
                block_id: Block::STRUCTURE_BLOCK.id,
                properties: None,
            },
            IgnoredBlock {
                block_id: Block::AIR.id,
                properties: None,
            },
        ]))
}
