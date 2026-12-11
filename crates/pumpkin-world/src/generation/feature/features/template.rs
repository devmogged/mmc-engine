use std::sync::Arc;

use pumpkin_data::{BlockState, BlockStateId, Rotation};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    math::{position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::{
    proto_chunk::GenerationCache,
    structure::template::{BlockPlacer, StructureProcessor, get_template, place_template},
};

/// Vanilla `TemplateFeature`: places a structure template centred on the origin.
pub struct TemplateFeature {
    pub templates: Vec<TemplateEntry>,
    pub total_weight: i32,
    pub processors: Arc<[StructureProcessor]>,
}

pub struct TemplateEntry {
    pub id: &'static str,
    pub rotations: Vec<Rotation>,
    pub weight: i32,
}

struct CachePlacer<'a, T>(&'a mut T);

impl<T: GenerationCache> BlockPlacer for CachePlacer<'_, T> {
    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        GenerationCache::get_block_state(self.0, pos)
    }

    fn set_block_state(&mut self, pos: &Vector3<i32>, state: &BlockState) {
        GenerationCache::set_block_state(self.0, pos, state);
    }

    fn add_block_entity(&mut self, nbt: NbtCompound) {
        if let (Some(x), Some(y), Some(z)) = (nbt.get_int("x"), nbt.get_int("y"), nbt.get_int("z"))
        {
            GenerationCache::add_block_entity(self.0, &Vector3::new(x, y, z), nbt);
        }
    }

    fn get_height(&self, heightmap: pumpkin_util::HeightMap, x: i32, z: i32) -> Option<i32> {
        Some(GenerationCache::get_top_y(&*self.0, &heightmap, x, z))
    }
}

impl TemplateFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        origin: BlockPos,
    ) -> bool {
        self.place(&mut CachePlacer(chunk), random, origin)
    }

    fn place(
        &self,
        placer: &mut impl BlockPlacer,
        random: &mut RandomGenerator,
        origin: BlockPos,
    ) -> bool {
        // WeightedList.getRandomOrThrow, then Util.getRandom over the rotations.
        let mut selection = random.next_bounded_i32(self.total_weight);
        let Some(entry) = self.templates.iter().find(|entry| {
            selection -= entry.weight;
            selection < 0
        }) else {
            return false;
        };
        let rotation =
            entry.rotations[random.next_bounded_i32(entry.rotations.len() as i32) as usize];
        let Some(template) = get_template(entry.id) else {
            return false;
        };
        // StructurePlaceSettings.getRandomPalette rolls the feature random even for one palette.
        random.next_bounded_i32(template.palettes.len().max(1) as i32);

        // Vanilla rotates around the corner it places at, after shifting that corner back by half
        // the template's X and Z size. Pumpkin rotates within the template's bounds, so cancel
        // that shift to land on the same blocks.
        let corner = rotation.transform_pos(Vector3::new(0, 0, 0), template.size);
        place_template(
            placer,
            &template,
            origin.0 - corner,
            (-(template.size.x / 2), -(template.size.z / 2)),
            rotation,
            false,
            true,
            &self.processors,
            None,
        );
        !template.blocks.is_empty()
    }
}
