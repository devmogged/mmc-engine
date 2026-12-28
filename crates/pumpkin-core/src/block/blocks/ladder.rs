use crate::block::{
    BlockBehaviour, BlockIsReplacing, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs,
    OnScheduledTickArgs,
};
use crate::entity::EntityBase;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::{BlockProperties, Facing, LadderLikeProperties};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::RegistryKey;
use pumpkin_data::{Block, BlockDirection, FacingExt, HorizontalFacingExt, tag_overlay};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::{BlockAccessor, BlockFlags};

#[pumpkin_block("minecraft:ladder")]
pub struct LadderBlock;

impl BlockBehaviour for LadderBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if args.replacing == BlockIsReplacing::None
            || matches!(args.replacing, BlockIsReplacing::Water(_))
        {
            let behind_pos = args.position.offset(args.direction.to_offset());
            let (behind_block, behind_state_id) = args.world.get_block_and_state_id(&behind_pos);
            if behind_block == args.block
                && ladder_properties(behind_block, behind_state_id).is_some_and(|props| {
                    props.facing.to_block_direction() == args.direction.opposite()
                })
            {
                return BlockStateId::AIR;
            }
        }
        let mut props = LadderLikeProperties::default(&Block::LADDER);
        props.waterlogged = args.replacing.water_source();

        let mut directions = args.player.get_entity().get_entity_facing_order();
        if args.replacing == BlockIsReplacing::None
            || matches!(args.replacing, BlockIsReplacing::Water(_))
        {
            let face = args.direction.to_facing();
            if let Some(i) = directions.iter().position(|&d| d == face)
                && i > 0
            {
                directions.copy_within(0..i, 1);
                directions[0] = face;
            }
        }

        for dir in directions {
            if dir == Facing::Up || dir == Facing::Down {
                continue;
            }
            if !can_place_ladder_at(
                args.world,
                args.position,
                dir.to_block_direction(),
                args.block,
            ) {
                continue;
            }
            if let Some(facing) = dir.opposite().to_horizontal_facing() {
                props.facing = facing;
                return if args.block == &Block::LADDER {
                    props.to_state_id(args.block)
                } else {
                    args.block
                        .from_properties(&props.to_props())
                        .to_state_id(args.block)
                };
            }
        }
        Block::AIR.default_state.id
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        if args.player.is_none() {
            let Some(props) = ladder_properties(args.block, args.state.id) else {
                return false;
            };
            return can_place_ladder_at(
                args.block_accessor,
                args.position,
                props.facing.to_block_direction().opposite(),
                args.block,
            );
        }
        if let Some(dir) = args.direction {
            let behind_pos = args.position.offset(dir.to_offset());
            let (behind_block, behind_state) = args.block_accessor.get_block_and_state(&behind_pos);
            if behind_block == args.block
                && ladder_properties(behind_block, behind_state.id)
                    .is_some_and(|props| props.facing.to_block_direction() == dir.opposite())
            {
                return false;
            }
        }
        for dir in BlockDirection::horizontal() {
            if can_place_ladder_at(
                args.block_accessor,
                args.position,
                dir.to_block_direction(),
                args.block,
            ) {
                return true;
            }
        }
        false
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let Some(props) = ladder_properties(args.block, args.state_id) else {
            return args.state_id;
        };
        let support = props.facing.to_block_direction().opposite();
        let managed = freestanding_member(args.block);
        if managed && freestanding_enabled(args.block) && args.direction == BlockDirection::Up {
            // Registered freestanding ladders deliberately lose upper support
            // one scheduled tick at a time, rather than an instant chain erase.
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
            return args.state_id;
        }
        if (support == args.direction || (!managed && args.block != &Block::LADDER))
            && !can_place_ladder_at(args.world, args.position, support, args.block)
        {
            return BlockStateId::AIR;
        }
        if props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                pumpkin_data::fluid::Fluid::WATER.flow.tick_delay,
                TickPriority::Normal,
            );
        }
        args.state_id
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !freestanding_member(args.block) || !freestanding_enabled(args.block) {
            return;
        }
        let (actual, state) = args.world.get_block_and_state_id(args.position);
        if actual != args.block {
            return;
        }
        let Some(props) = ladder_properties(actual, state) else {
            return;
        };
        if !can_place_ladder_at(
            args.world.as_ref(),
            args.position,
            props.facing.to_block_direction().opposite(),
            actual,
        ) {
            args.world
                .break_block(args.position, None, BlockFlags::NOTIFY_ALL);
        }
    }
}

#[must_use]
pub const fn horizontal_facing_from_offset(offset: Vector3<i32>) -> Option<BlockDirection> {
    match (offset.x, offset.y, offset.z) {
        (0, 0, -1) => Some(BlockDirection::North),
        (0, 0, 1) => Some(BlockDirection::South),
        (-1, 0, 0) => Some(BlockDirection::West),
        (1, 0, 0) => Some(BlockDirection::East),
        _ => None,
    }
}

// Two explicit datapack tags: the membership opts a ladder into ordinary
// or enabled mixed-group support; the active tag enables the feature. No
// registered ladder from an unrelated pack changes by default.
fn freestanding_member(block: &Block) -> bool {
    tag_overlay::contains_static(
        RegistryKey::Block,
        block.id.as_u16(),
        "moddedmc:freestanding_ladder_members",
    )
}

fn freestanding_enabled(block: &Block) -> bool {
    tag_overlay::contains_static(
        RegistryKey::Block,
        block.id.as_u16(),
        "moddedmc:freestanding_ladders",
    )
}

fn can_place_ladder_at(
    block_accessor: &dyn BlockAccessor,
    block_pos: &BlockPos,
    support: BlockDirection,
    block: &Block,
) -> bool {
    let managed = freestanding_member(block);
    let (backing, backing_state) =
        block_accessor.get_block_and_state(&block_pos.offset(support.to_offset()));
    if backing_state.is_side_solid(support.opposite())
        && (!managed || !freestanding_member(backing))
    {
        return true;
    }
    if managed {
        if !freestanding_enabled(block) {
            return false;
        }
        let (above, state) = block_accessor.get_block_and_state(&block_pos.up());
        return freestanding_member(above)
            && freestanding_enabled(above)
            && ladder_properties(above, state.id)
                .is_some_and(|props| props.facing.to_block_direction() == support.opposite());
    }
    if block == &Block::LADDER {
        return false;
    }
    let (above, state) = block_accessor.get_block_and_state(&block_pos.up());
    above == block
        && ladder_properties(above, state.id)
            .is_some_and(|props| props.facing.to_block_direction() == support.opposite())
}

/// Read the facing and waterlogging from a vanilla or registered ladder state.
#[must_use]
pub fn ladder_properties(block: &Block, state: BlockStateId) -> Option<LadderLikeProperties> {
    if block == &Block::LADDER {
        return Some(LadderLikeProperties::from_state_id(state));
    }
    let raw = block.properties(state)?.to_props();
    let props = LadderLikeProperties::from_props(&raw, &Block::LADDER);
    (raw == props.to_props()).then_some(props)
}
