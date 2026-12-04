use pumpkin_data::{
    Block, BlockDirection, BlockState, FacingExt,
    block_properties::ShulkerBoxProperties,
    block_support,
    tag::{self, Taggable},
};
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

use crate::block::entities::{piston::PistonBlockEntity, shulker_box::ShulkerBoxBlockEntity};

use super::World;

impl World {
    /// Only the vanilla blocks whose support depends on live block entities
    /// need world context beyond their exact state and coordinates.
    fn dynamic_support_shape(
        &self,
        state: &BlockState,
        pos: &BlockPos,
    ) -> Option<Vec<BoundingBox>> {
        if !state.id.is_vanilla() {
            return None;
        }
        let block = state.id.to_block();
        if block == &Block::MOVING_PISTON {
            return Some(
                self.get_block_entity(pos)
                    .and_then(|entity| {
                        entity
                            .as_any()
                            .downcast_ref::<PistonBlockEntity>()
                            .map(PistonBlockEntity::support_shape)
                    })
                    .unwrap_or_default(),
            );
        }
        if block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
            && self.get_block_entity(pos).is_some_and(|entity| {
                entity
                    .as_any()
                    .downcast_ref::<ShulkerBoxBlockEntity>()
                    .is_some_and(|shulker| !shulker.is_closed_for_support())
            })
        {
            let facing = ShulkerBoxProperties::from_state_id(state.id)
                .facing
                .to_block_direction();
            return Some(vec![open_shulker_support(facing)]);
        }
        None
    }

    /// Block-local support face geometry; never generates or loads chunks.
    pub fn support_face_shape_if_loaded(
        &self,
        pos: &BlockPos,
        face: BlockDirection,
    ) -> Option<Vec<BoundingBox>> {
        let state = self.get_block_state_if_loaded(pos)?;
        let shape = self
            .dynamic_support_shape(state, pos)
            .unwrap_or_else(|| block_support::support_shape(state, pos));
        Some(block_support::face_shape(&shape, face))
    }

    /// SupportType.CENTER and optionally Block.canSupportCenter's tag guard.
    pub fn center_support_if_loaded(
        &self,
        pos: &BlockPos,
        face: BlockDirection,
        tag_guard: bool,
    ) -> Option<bool> {
        let state = self.get_block_state_if_loaded(pos)?;
        if tag_guard
            && face == BlockDirection::Down
            && state
                .id
                .to_block()
                .has_tag(&tag::Block::MINECRAFT_UNSTABLE_BOTTOM_CENTER)
        {
            return Some(false);
        }
        Some(match self.dynamic_support_shape(state, pos) {
            Some(shape) => {
                block_support::face_covers_center(&block_support::face_shape(&shape, face), face)
            }
            None => block_support::center_support(state, pos, face),
        })
    }
}

fn open_shulker_support(facing: BlockDirection) -> BoundingBox {
    let mut min = Vector3::new(0.0, 0.0, 0.0);
    let mut max = Vector3::new(1.0, 1.0, 1.0);
    match facing {
        BlockDirection::Down => min.y = 15.0 / 16.0,
        BlockDirection::Up => max.y = 1.0 / 16.0,
        BlockDirection::North => min.z = 15.0 / 16.0,
        BlockDirection::South => max.z = 1.0 / 16.0,
        BlockDirection::West => min.x = 15.0 / 16.0,
        BlockDirection::East => max.x = 1.0 / 16.0,
    }
    BoundingBox::new(min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_face_has_no_support_but_opposite_face_is_full() {
        for facing in BlockDirection::all() {
            let shape = [open_shulker_support(facing)];
            assert!(block_support::face_shape(&shape, facing).is_empty());
            assert!(block_support::face_covers_center(
                &block_support::face_shape(&shape, facing.opposite()),
                facing.opposite()
            ));
        }
    }
}
