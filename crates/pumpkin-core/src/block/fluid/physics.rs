use crate::block::blocks::ladder::ladder_properties;
use pumpkin_data::BlockState;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockId, fluid::Fluid, tag};

/// Check if a specific block can be replaced by fluid (based on block properties)
#[must_use]
pub fn can_be_replaced(block_state: &BlockState, block: &Block, fluid: &'static Fluid) -> bool {
    // A solid retaining a source is not an exposed liquid block.
    if block.is_waterlogged(block_state.id)
        || pumpkin_data::content::retained_source(block_state.id).is_some()
    {
        return false;
    }

    // An owner-declared dry inlet is not replaceable terrain for a wrong fluid.
    match pumpkin_data::content::retained_inlet(block_state.id, fluid) {
        pumpkin_data::content::RetainedInlet::Ordinary => (),
        pumpkin_data::content::RetainedInlet::Refused => return false,
        pumpkin_data::content::RetainedInlet::Fill(_) => return true,
    }

    // Fluid Logic
    if let Some((other, state)) = pumpkin_data::content::fluid_at_state(block_state.id) {
        return fluid.matches_type(other) && !state.is_source;
    }
    if let Some(other_fluid) = Fluid::from_state_id(block_state.id)
        && !fluid.matches_type(other_fluid)
    {
        return other_fluid.id == Fluid::EMPTY.id || fluid.id < Fluid::VANILLA_COUNT;
    }

    let id = block.id;

    // Blocks that fluid should never replace
    if block.has_tag(&tag::Block::MINECRAFT_DOORS)
        || block.has_tag(&tag::Block::MINECRAFT_BEDS)
        || block.has_tag(&tag::Block::MINECRAFT_LEAVES)
        || block.has_tag(&tag::Block::MINECRAFT_PRESSURE_PLATES)
        || block.has_tag(&tag::Block::C_CLUSTERS)
        || block.has_tag(&tag::Block::MINECRAFT_WALL_CORALS)
        || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
        || block.has_tag(&tag::Block::MINECRAFT_PORTALS)
        || id == Block::BELL.id
        || id == Block::BUBBLE_COLUMN.id
        || id == Block::BIG_DRIPLEAF.id
        || id == Block::BIG_DRIPLEAF_STEM.id
        || id == Block::SMALL_DRIPLEAF.id
        || id == Block::CAKE.id
        || id == Block::CONDUIT.id
        || id == Block::CAMPFIRE.id
        || id == Block::DRAGON_EGG.id
        || id == Block::KELP.id
        || id == Block::KELP_PLANT.id
        || id == Block::SEAGRASS.id
        || id == Block::TALL_SEAGRASS.id
        || id == Block::LADDER.id
        || (id.as_u16() >= BlockId::COUNT
            && block.has_tag(&tag::Block::MINECRAFT_CLIMBABLE)
            && ladder_properties(block, block_state.id).is_some())
        || id == Block::POINTED_DRIPSTONE.id
        || id == Block::SCAFFOLDING.id
        || (id.as_u16() >= BlockId::COUNT
            && pumpkin_data::content::state(block_state.id.as_u32())
                .is_some_and(|state| state.scaffolding.is_some()))
    {
        return false;
    }

    // Only replace air, explicitly replaceable blocks, or carpets
    block_state.replaceable()
        || id == Block::AIR.id
        || block.has_tag(&tag::Block::MINECRAFT_WOOL_CARPETS)
        // Only use PistonBehavior::Destroy if it didn't pass the checks above
        || block_state.piston_behavior == pumpkin_data::block_state::PistonBehavior::Destroy
}
