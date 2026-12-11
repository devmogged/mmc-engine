//! Block state resolution from template palette entries.
//!
//! This module handles converting NBT palette entries (block name + properties)
//! to the runtime block state IDs used by the world, with support for rotation
//! and mirroring transformations.

use pumpkin_data::{Block, BlockState, Mirror, Rotation};
use tracing::warn;

use super::PaletteEntry;

fn has_transformable_property(properties: &[pumpkin_data::Property]) -> bool {
    use pumpkin_data::block_properties::Property;
    properties.iter().any(|prop| {
        matches!(
            prop,
            Property::Facing(_)
                | Property::StairsShape(_)
                | Property::Hinge(_)
                | Property::RailShape(_)
                | Property::North(_)
                | Property::South(_)
                | Property::East(_)
                | Property::West(_)
                | Property::NorthWall(_)
                | Property::SouthWall(_)
                | Property::EastWall(_)
                | Property::WestWall(_)
                | Property::NorthRedstone(_)
                | Property::SouthRedstone(_)
                | Property::EastRedstone(_)
                | Property::WestRedstone(_)
                | Property::Orientation(_)
                | Property::Axis(_)
                | Property::Rotation(_)
        )
    })
}

/// Resolves template palette entries to block state IDs.
///
/// This resolver handles:
/// - Looking up blocks by name
/// - Applying block state properties
/// - Rotating/mirroring directional properties (facing, axis, rotation)
pub struct BlockStateResolver;

impl BlockStateResolver {
    /// Resolves a palette entry to a block state, applying rotation and mirror transforms.
    ///
    /// Returns the resolved `BlockState` or `None` if the block is not found.
    #[must_use]
    pub fn resolve(
        entry: &PaletteEntry,
        rotation: Rotation,
        mirror: Mirror,
    ) -> Option<&'static BlockState> {
        if let Some(state_id) = entry.state_id {
            if (rotation == Rotation::None && mirror == Mirror::None)
                || !has_transformable_property(&entry.properties)
            {
                return Some(BlockState::from_id(state_id));
            }
            let block = Block::from_state_id(state_id);
            let transformed_props = pumpkin_data::transform_block_properties(
                &entry.name,
                &entry.properties,
                rotation,
                mirror,
            );
            let rotated_id = block.from_properties(&transformed_props).to_state_id(block);
            return Some(BlockState::from_id(rotated_id));
        }

        // Strip minecraft: prefix if present
        let block_name = entry.name.strip_prefix("minecraft:").unwrap_or(&entry.name);

        // Find the block
        let block = Block::from_name(&entry.name).or_else(|| Block::from_registry_key(block_name));

        let Some(block) = block else {
            warn!("Unknown block in template: {}", entry.name);
            return None;
        };

        // If no properties, return default state
        if entry.properties.is_empty() {
            return Some(block.default_state);
        }

        // Transform properties for rotation/mirror using the unified vanilla logic
        let state_id = if rotation == Rotation::None && mirror == Mirror::None {
            block.from_properties(&entry.properties).to_state_id(block)
        } else {
            let transformed_props = pumpkin_data::transform_block_properties(
                &entry.name,
                &entry.properties,
                rotation,
                mirror,
            );
            block.from_properties(&transformed_props).to_state_id(block)
        };

        Some(BlockState::from_id(state_id))
    }

    /// Resolves a palette entry without any transformation.
    #[must_use]
    pub fn resolve_simple(entry: &PaletteEntry) -> Option<&'static BlockState> {
        Self::resolve(entry, Rotation::None, Mirror::None)
    }
}
