use pumpkin_util::{
    math::{position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::GenerationCache;
use crate::{generation::feature::placed_features::PlacedFeatureWrapper, world::WorldPortalExt};

pub struct RandomPatchFeature {
    pub tries: u8,
    pub xz_spread: u8,
    pub y_spread: u8,
    pub feature: PlacedFeatureWrapper,
}

impl RandomPatchFeature {
    #[expect(clippy::too_many_arguments)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        min_y: i8,
        height: u16,
        feature: pumpkin_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let Some(child) = self.feature.get() else {
            return false;
        };
        let feature = match self.feature {
            PlacedFeatureWrapper::Named(name) => name,
            PlacedFeatureWrapper::Direct(_) => feature,
        };
        let xz = i32::from(self.xz_spread) + 1;
        let y = i32::from(self.y_spread) + 1;
        let mut is_some = false;
        for _ in 0..self.tries {
            let pos = Vector3::new(
                pos.0.x + random.next_bounded_i32(xz) - random.next_bounded_i32(xz),
                pos.0.y + random.next_bounded_i32(y) - random.next_bounded_i32(y),
                pos.0.z + random.next_bounded_i32(xz) - random.next_bounded_i32(xz),
            );
            if !child.generate(
                chunk,
                block_registry,
                min_y,
                height,
                feature,
                random,
                BlockPos(pos),
            ) {
                continue;
            }
            is_some = true;
        }
        is_some
    }
}
