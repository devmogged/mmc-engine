use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

use rustc_hash::{FxHashMap, FxHashSet};

use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::{
    EastRedstone, HorizontalFacing, NorthRedstone, ObserverLikeProperties,
    RedstoneWireLikeProperties, RepeaterLikeProperties, SouthRedstone, WestRedstone,
};
use pumpkin_data::block_rotation::{Mirror, Rotation};
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, BlockState, HorizontalFacingExt};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use pumpkin_world::world::{BlockAccessor, BlockFlags};

use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, CanPlaceAtArgs, EmitsRedstonePowerArgs, GetRedstonePowerArgs,
    GetStateForNeighborUpdateArgs, NormalUseArgs, OnNeighborUpdateArgs, OnPlaceArgs,
    OnStateReplacedArgs, PlacedArgs, PrepareArgs,
};
use crate::world::World;

use super::get_redstone_power_no_dust_from_wire;

type RedstoneWireProperties = RedstoneWireLikeProperties;

#[pumpkin_block("minecraft:redstone_wire")]
pub struct RedstoneWireBlock;

impl BlockBehaviour for RedstoneWireBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_survive(args.block_accessor, args.position)
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let initial_state = make_cross(0);
        let wire = get_connection_state(args.world, initial_state, args.position);
        wire.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        update_power_strength(args.world, args.position);

        for direction in [BlockDirection::Up, BlockDirection::Down] {
            let neighbor_pos = args.position.offset(direction.to_offset());
            update_neighbors_at(args.world, &neighbor_pos, &Block::REDSTONE_WIRE);
        }

        update_neighbors_of_neighboring_wires(args.world, args.position);
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        if !args.moved {
            for direction in BlockDirection::all() {
                let neighbor_pos = args.position.offset(direction.to_offset());
                update_neighbors_at(args.world, &neighbor_pos, &Block::REDSTONE_WIRE);
            }

            update_power_strength(args.world, args.position);
            update_neighbors_of_neighboring_wires(args.world, args.position);
        }
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Down {
            let (below_block, below_state) = args.world.get_block_and_state(args.neighbor_position);
            if !can_survive_on(below_block, below_state) {
                return Block::AIR.default_state.id;
            }
            return args.state_id;
        }

        let wire = RedstoneWireProperties::from_state_id(args.state_id);

        if args.direction == BlockDirection::Up {
            let new_wire = get_connection_state(args.world, wire, args.position);
            return new_wire.to_state_id(args.block);
        }

        let can_connect_up = !args
            .world
            .get_block_state(&args.position.up())
            .is_solid_block();
        let side_connection =
            get_connecting_side(args.world, args.position, args.direction, can_connect_up);

        let Some(horizontal) = args.direction.to_horizontal_facing() else {
            return args.state_id;
        };

        let current_side = get_side_connection(wire, horizontal);
        let is_connected_same = side_connection.is_connected() == current_side.is_connected();

        if is_connected_same && !is_cross(wire) {
            let mut new_wire = wire;
            set_side_connection(&mut new_wire, horizontal, side_connection);
            new_wire.to_state_id(args.block)
        } else {
            let mut cross = make_cross(wire.power);
            set_side_connection(&mut cross, horizontal, side_connection);
            let new_wire = get_connection_state(args.world, cross, args.position);
            new_wire.to_state_id(args.block)
        }
    }

    fn prepare(&self, args: PrepareArgs<'_>) {
        let wire = RedstoneWireProperties::from_state_id(args.state_id);

        for direction in BlockDirection::horizontal() {
            if is_side_connected_prop(wire, direction) {
                let dir_block_pos = args.position.offset(direction.to_offset());
                if args.world.get_block(&dir_block_pos) != &Block::REDSTONE_WIRE {
                    let down_pos = dir_block_pos.down();
                    if args.world.get_block(&down_pos) == &Block::REDSTONE_WIRE {
                        args.world.replace_with_state_for_neighbor_update(
                            &down_pos,
                            direction.opposite().to_block_direction(),
                            args.flags,
                        );
                    }

                    let up_pos = dir_block_pos.up();
                    if args.world.get_block(&up_pos) == &Block::REDSTONE_WIRE {
                        args.world.replace_with_state_for_neighbor_update(
                            &up_pos,
                            direction.opposite().to_block_direction(),
                            args.flags,
                        );
                    }
                }
            }
        }
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if !args.player.may_build() {
            return BlockActionResult::Pass;
        }
        let state = args.world.get_block_state(args.position);
        let wire = RedstoneWireProperties::from_state_id(state.id);

        if is_cross(wire) || is_dot(wire) {
            let mut new_wire = if is_cross(wire) {
                RedstoneWireProperties::default(&Block::REDSTONE_WIRE)
            } else {
                make_cross(wire.power)
            };
            new_wire.power = wire.power;
            new_wire = get_connection_state(args.world, new_wire, args.position);

            if wire != new_wire {
                args.world.set_block_state(
                    args.position,
                    new_wire.to_state_id(&Block::REDSTONE_WIRE),
                    BlockFlags::NOTIFY_ALL,
                );

                for direction in BlockDirection::horizontal() {
                    let relative_pos = args.position.offset(direction.to_offset());
                    let old_connected = is_side_connected_prop(wire, direction);
                    let new_connected = is_side_connected_prop(new_wire, direction);

                    if old_connected != new_connected
                        && args.world.get_block_state(&relative_pos).is_solid_block()
                    {
                        args.world.update_neighbors(
                            &relative_pos,
                            Some(direction.opposite().to_block_direction()),
                        );
                    }
                }

                return BlockActionResult::Success;
            }
        }

        BlockActionResult::Pass
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        if can_survive(args.world.as_ref(), args.position) {
            update_power_strength(args.world, args.position);
        } else {
            args.world
                .break_block(args.position, None, BlockFlags::NOTIFY_ALL);
        }
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        let wire = RedstoneWireProperties::from_state_id(args.state.id);
        if wire.power == 0 || args.direction == BlockDirection::Down {
            return 0;
        }
        if args.direction == BlockDirection::Up {
            return wire.power;
        }
        if let Some(horizontal) = args.direction.opposite().to_horizontal_facing()
            && is_connected_towards(args.world, wire, args.position, horizontal)
        {
            return wire.power;
        }
        0
    }

    fn get_strong_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        self.get_weak_redstone_power(args)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        let wire = RedstoneWireProperties::from_state_id(state_id);
        let new_wire = match rotation {
            Rotation::Rotate180 => RedstoneWireProperties {
                north: wire.south.to_wire_connection().to_north(),
                east: wire.west.to_wire_connection().to_east(),
                south: wire.north.to_wire_connection().to_south(),
                west: wire.east.to_wire_connection().to_west(),
                power: wire.power,
            },
            Rotation::CounterClockwise90 => RedstoneWireProperties {
                north: wire.east.to_wire_connection().to_north(),
                east: wire.south.to_wire_connection().to_east(),
                south: wire.west.to_wire_connection().to_south(),
                west: wire.north.to_wire_connection().to_west(),
                power: wire.power,
            },
            Rotation::Clockwise90 => RedstoneWireProperties {
                north: wire.west.to_wire_connection().to_north(),
                east: wire.north.to_wire_connection().to_east(),
                south: wire.east.to_wire_connection().to_south(),
                west: wire.south.to_wire_connection().to_west(),
                power: wire.power,
            },
            Rotation::None => wire,
        };
        BlockState::from_id(new_wire.to_state_id(block))
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        let wire = RedstoneWireProperties::from_state_id(state_id);
        let new_wire = match mirror {
            Mirror::LeftRight => RedstoneWireProperties {
                north: wire.south.to_wire_connection().to_north(),
                south: wire.north.to_wire_connection().to_south(),
                east: wire.east,
                west: wire.west,
                power: wire.power,
            },
            Mirror::FrontBack => RedstoneWireProperties {
                north: wire.north,
                south: wire.south,
                east: wire.west.to_wire_connection().to_east(),
                west: wire.east.to_wire_connection().to_west(),
                power: wire.power,
            },
            Mirror::None => wire,
        };
        BlockState::from_id(new_wire.to_state_id(block))
    }
}

// ---------------------------------------------------------------------------
// Evaluator Logic (O(N) bucket-queue wave evaluator with Vanilla parity)
// ---------------------------------------------------------------------------

/// Deduplicated 24 non-origin offsets within Manhattan distance 2 of a wire,
/// preserving the exact first-visit order of iterating
/// `[None, Down, Up, North, South, West, East]` x `BlockDirection::update_order()`.
const WIRE_NOTIFY_OFFSETS: [Vector3<i32>; 24] = [
    Vector3::new(-1, 0, 0),
    Vector3::new(1, 0, 0),
    Vector3::new(0, -1, 0),
    Vector3::new(0, 1, 0),
    Vector3::new(0, 0, -1),
    Vector3::new(0, 0, 1),
    Vector3::new(-1, -1, 0),
    Vector3::new(1, -1, 0),
    Vector3::new(0, -2, 0),
    Vector3::new(0, -1, -1),
    Vector3::new(0, -1, 1),
    Vector3::new(-1, 1, 0),
    Vector3::new(1, 1, 0),
    Vector3::new(0, 2, 0),
    Vector3::new(0, 1, -1),
    Vector3::new(0, 1, 1),
    Vector3::new(-1, 0, -1),
    Vector3::new(1, 0, -1),
    Vector3::new(0, 0, -2),
    Vector3::new(-1, 0, 1),
    Vector3::new(1, 0, 1),
    Vector3::new(0, 0, 2),
    Vector3::new(-2, 0, 0),
    Vector3::new(2, 0, 0),
];

struct WireEvalScratch {
    /// Wires visited during a wave: `pos -> (original_props, new_power)`
    wires: FxHashMap<BlockPos, (RedstoneWireProperties, u8)>,
    /// Stable insertion order so writes & neighbor updates are deterministic
    order: Vec<BlockPos>,
    /// 16 power-level buckets for O(N) decreasing-power propagation
    buckets: [Vec<BlockPos>; 16],
    /// BFS queue for falling-edge discovery: `(pos, old_power)`
    bfs: VecDeque<(BlockPos, u8)>,
    /// Deduplicated neighbor notification targets
    notify_seen: FxHashSet<BlockPos>,
    notify_order: Vec<BlockPos>,
}

impl WireEvalScratch {
    fn new() -> Self {
        Self {
            wires: FxHashMap::default(),
            order: Vec::new(),
            buckets: std::array::from_fn(|_| Vec::new()),
            bfs: VecDeque::new(),
            notify_seen: FxHashSet::default(),
            notify_order: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.wires.clear();
        self.order.clear();
        for b in &mut self.buckets {
            b.clear();
        }
        self.bfs.clear();
        self.notify_seen.clear();
        self.notify_order.clear();
    }
}

thread_local! {
    static WIRE_SCRATCH: RefCell<Option<WireEvalScratch>> = const { RefCell::new(None) };
}

fn take_scratch() -> WireEvalScratch {
    WIRE_SCRATCH
        .with(|cell| cell.borrow_mut().take())
        .unwrap_or_else(WireEvalScratch::new)
}

fn return_scratch(mut scratch: WireEvalScratch) {
    scratch.clear();
    if scratch.order.capacity() > 4096 {
        scratch.order.shrink_to(4096);
    }
    if scratch.notify_order.capacity() > 4096 {
        scratch.notify_order.shrink_to(4096);
    }
    WIRE_SCRATCH.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(scratch);
        }
    });
}

/// Calls `f(dst_pos, dst_wire_props)` for every neighboring `REDSTONE_WIRE` `dst`
/// that can receive wire signal FROM `src` (exact inverse of `get_incoming_wire_signal`).
fn for_each_outgoing_wire_neighbor(
    world: &World,
    src: &BlockPos,
    mut f: impl FnMut(BlockPos, RedstoneWireProperties),
) {
    if let Some((up_id, down_id, horiz_ids, horiz_up_ids, horiz_down_ids)) =
        world.get_wire_neighborhood_state_ids(src)
    {
        let is_up_solid = up_id.to_state().is_solid_block();
        let is_down_solid = down_id.to_state().is_solid_block();
        for (i, direction) in BlockDirection::horizontal().iter().enumerate() {
            let neighbor_pos = src.offset(direction.to_offset());
            let neighbor_id = horiz_ids[i];
            let neighbor_block = Block::from_state_id(neighbor_id);
            let neighbor_state = neighbor_id.to_state();

            if neighbor_block == &Block::REDSTONE_WIRE {
                f(
                    neighbor_pos,
                    RedstoneWireProperties::from_state_id(neighbor_id),
                );
            }
            if !is_up_solid && !neighbor_state.is_air() && neighbor_block != &Block::REDSTONE_WIRE {
                let up_id = horiz_up_ids[i];
                if Block::from_state_id(up_id) == &Block::REDSTONE_WIRE {
                    f(
                        neighbor_pos.up(),
                        RedstoneWireProperties::from_state_id(up_id),
                    );
                }
            }
            if is_down_solid && !neighbor_state.is_solid_block() {
                let down_id = horiz_down_ids[i];
                if Block::from_state_id(down_id) == &Block::REDSTONE_WIRE {
                    f(
                        neighbor_pos.down(),
                        RedstoneWireProperties::from_state_id(down_id),
                    );
                }
            }
        }
        return;
    }

    let is_up_solid = world.get_block_state(&src.up()).is_solid_block();
    let is_down_solid = world.get_block_state(&src.down()).is_solid_block();

    for direction in BlockDirection::horizontal() {
        let neighbor_pos = src.offset(direction.to_offset());
        let (neighbor_block, neighbor_state) = world.get_block_and_state(&neighbor_pos);

        // Same level
        if neighbor_block == &Block::REDSTONE_WIRE {
            f(
                neighbor_pos,
                RedstoneWireProperties::from_state_id(neighbor_state.id),
            );
        }

        // Going UP: dst = neighbor.up(); dst receives from src iff !is_solid(src.up()).
        // A redstone wire cannot sit on air or on another redstone wire, so skip those reads.
        if !is_up_solid && !neighbor_state.is_air() && neighbor_block != &Block::REDSTONE_WIRE {
            let up_pos = neighbor_pos.up();
            let (up_block, up_state) = world.get_block_and_state(&up_pos);
            if up_block == &Block::REDSTONE_WIRE {
                f(up_pos, RedstoneWireProperties::from_state_id(up_state.id));
            }
        }

        // Going DOWN: dst = neighbor.down(); dst receives from src iff !is_solid(neighbor) && is_solid(src.down())
        if is_down_solid && !neighbor_state.is_solid_block() {
            let down_pos = neighbor_pos.down();
            let (down_block, down_state) = world.get_block_and_state(&down_pos);
            if down_block == &Block::REDSTONE_WIRE {
                f(
                    down_pos,
                    RedstoneWireProperties::from_state_id(down_state.id),
                );
            }
        }
    }
}

/// Computes `max(block_signal, incoming_wire_signal)` in a single pass over `pos`'s neighbors,
/// optionally excluding wires in `excluded` from incoming wire signal.
#[expect(
    clippy::too_many_lines,
    reason = "interior single-lock fast path plus border fallback"
)]
fn get_combined_signal(
    world: &World,
    pos: &BlockPos,
    excluded: Option<&FxHashMap<BlockPos, (RedstoneWireProperties, u8)>>,
) -> u8 {
    if WIRE_POWER_HOOK.get().is_some_and(|hook| hook(world, pos)) {
        return 15;
    }

    if let Some((up_id, down_id, horiz_ids, horiz_up_ids, horiz_down_ids)) =
        world.get_wire_neighborhood_state_ids(pos)
    {
        let up_pos = pos.up();
        let up_block = Block::from_state_id(up_id);
        let up_state = up_id.to_state();
        let is_up_conductor = up_state.is_solid_block();
        let mut max_block_signal = get_redstone_power_no_dust_from_wire(
            up_block,
            up_state,
            world,
            up_pos,
            BlockDirection::Up,
        );
        if max_block_signal == 15 {
            return 15;
        }

        let down_pos = pos.down();
        let down_block = Block::from_state_id(down_id);
        let down_state = down_id.to_state();
        let down_signal = get_redstone_power_no_dust_from_wire(
            down_block,
            down_state,
            world,
            down_pos,
            BlockDirection::Down,
        );
        if down_signal == 15 {
            return 15;
        }
        max_block_signal = max_block_signal.max(down_signal);

        let mut max_wire_signal = 0u8;
        for (i, direction) in BlockDirection::horizontal().iter().enumerate() {
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_id = horiz_ids[i];
            let neighbor_block = Block::from_state_id(neighbor_id);
            let neighbor_state = neighbor_id.to_state();

            if neighbor_block == &Block::REDSTONE_WIRE {
                if !excluded.is_some_and(|map| map.contains_key(&neighbor_pos)) {
                    let wire = RedstoneWireProperties::from_state_id(neighbor_id);
                    max_wire_signal = max_wire_signal.max(wire.power);
                }
                if max_block_signal < 14 && max_wire_signal < 15 {
                    let neighbor_down_pos = neighbor_pos.down();
                    if !excluded.is_some_and(|map| map.contains_key(&neighbor_down_pos)) {
                        let d_id = horiz_down_ids[i];
                        if Block::from_state_id(d_id) == &Block::REDSTONE_WIRE {
                            let wire = RedstoneWireProperties::from_state_id(d_id);
                            max_wire_signal = max_wire_signal.max(wire.power);
                        }
                    }
                }
            } else {
                let signal = get_redstone_power_no_dust_from_wire(
                    neighbor_block,
                    neighbor_state,
                    world,
                    neighbor_pos,
                    direction.to_block_direction(),
                );
                if signal == 15 {
                    return 15;
                }
                max_block_signal = max_block_signal.max(signal);

                if max_block_signal < 14 && max_wire_signal < 15 {
                    if !is_up_conductor && neighbor_state.is_solid_block() {
                        let neighbor_up_pos = neighbor_pos.up();
                        if !excluded.is_some_and(|map| map.contains_key(&neighbor_up_pos)) {
                            let u_id = horiz_up_ids[i];
                            if Block::from_state_id(u_id) == &Block::REDSTONE_WIRE {
                                let wire = RedstoneWireProperties::from_state_id(u_id);
                                max_wire_signal = max_wire_signal.max(wire.power);
                            }
                        }
                    } else if !neighbor_state.is_solid_block() {
                        let neighbor_down_pos = neighbor_pos.down();
                        if !excluded.is_some_and(|map| map.contains_key(&neighbor_down_pos)) {
                            let d_id = horiz_down_ids[i];
                            if Block::from_state_id(d_id) == &Block::REDSTONE_WIRE {
                                let wire = RedstoneWireProperties::from_state_id(d_id);
                                max_wire_signal = max_wire_signal.max(wire.power);
                            }
                        }
                    }
                }
            }
        }

        return max_block_signal.max(max_wire_signal.saturating_sub(1));
    }

    let up_pos = pos.up();
    let (up_block, up_state) = world.get_block_and_state(&up_pos);
    let is_up_conductor = up_state.is_solid_block();
    let mut max_block_signal =
        get_redstone_power_no_dust_from_wire(up_block, up_state, world, up_pos, BlockDirection::Up);
    if max_block_signal == 15 {
        return 15;
    }

    let down_pos = pos.down();
    let (down_block, down_state) = world.get_block_and_state(&down_pos);
    let down_signal = get_redstone_power_no_dust_from_wire(
        down_block,
        down_state,
        world,
        down_pos,
        BlockDirection::Down,
    );
    if down_signal == 15 {
        return 15;
    }
    max_block_signal = max_block_signal.max(down_signal);

    let mut max_wire_signal = 0u8;
    for direction in BlockDirection::horizontal() {
        let neighbor_pos = pos.offset(direction.to_offset());
        let (neighbor_block, neighbor_state) = world.get_block_and_state(&neighbor_pos);

        if neighbor_block == &Block::REDSTONE_WIRE {
            if !excluded.is_some_and(|map| map.contains_key(&neighbor_pos)) {
                let wire = RedstoneWireProperties::from_state_id(neighbor_state.id);
                max_wire_signal = max_wire_signal.max(wire.power);
            }
            if max_block_signal < 14 && max_wire_signal < 15 {
                let neighbor_down_pos = neighbor_pos.down();
                if !excluded.is_some_and(|map| map.contains_key(&neighbor_down_pos)) {
                    let (down_block, down_state) = world.get_block_and_state(&neighbor_down_pos);
                    if down_block == &Block::REDSTONE_WIRE {
                        let wire = RedstoneWireProperties::from_state_id(down_state.id);
                        max_wire_signal = max_wire_signal.max(wire.power);
                    }
                }
            }
        } else {
            let signal = get_redstone_power_no_dust_from_wire(
                neighbor_block,
                neighbor_state,
                world,
                neighbor_pos,
                direction.to_block_direction(),
            );
            if signal == 15 {
                return 15;
            }
            max_block_signal = max_block_signal.max(signal);

            if max_block_signal < 14 && max_wire_signal < 15 {
                if !is_up_conductor && neighbor_state.is_solid_block() {
                    let neighbor_up_pos = neighbor_pos.up();
                    if !excluded.is_some_and(|map| map.contains_key(&neighbor_up_pos)) {
                        let (up_block, up_state) = world.get_block_and_state(&neighbor_up_pos);
                        if up_block == &Block::REDSTONE_WIRE {
                            let wire = RedstoneWireProperties::from_state_id(up_state.id);
                            max_wire_signal = max_wire_signal.max(wire.power);
                        }
                    }
                } else if !neighbor_state.is_solid_block() {
                    let neighbor_down_pos = neighbor_pos.down();
                    if !excluded.is_some_and(|map| map.contains_key(&neighbor_down_pos)) {
                        let (down_block, down_state) =
                            world.get_block_and_state(&neighbor_down_pos);
                        if down_block == &Block::REDSTONE_WIRE {
                            let wire = RedstoneWireProperties::from_state_id(down_state.id);
                            max_wire_signal = max_wire_signal.max(wire.power);
                        }
                    }
                }
            }
        }
    }

    max_block_signal.max(max_wire_signal.saturating_sub(1))
}

#[expect(clippy::too_many_lines)]
pub fn update_power_strength(world: &Arc<World>, pos: &BlockPos) {
    let (block, state) = world.get_block_and_state(pos);
    if block != &Block::REDSTONE_WIRE {
        return;
    }

    let start_wire = RedstoneWireProperties::from_state_id(state.id);
    let target_strength = calculate_target_strength(world, pos);
    if start_wire.power == target_strength {
        return;
    }

    let mut scratch = take_scratch();

    if target_strength > start_wire.power {
        // Rising edge: power can only increase along outgoing wire edges.
        scratch.wires.insert(*pos, (start_wire, target_strength));
        scratch.order.push(*pos);
        scratch.buckets[usize::from(target_strength)].push(*pos);

        for power in (2..=15usize).rev() {
            let mut idx = 0;
            while idx < scratch.buckets[power].len() {
                let cur_pos = scratch.buckets[power][idx];
                idx += 1;
                let Some(&(_, cur_p)) = scratch.wires.get(&cur_pos) else {
                    continue;
                };
                if usize::from(cur_p) != power {
                    continue;
                }
                let next_p = cur_p - 1;
                for_each_outgoing_wire_neighbor(world, &cur_pos, |dst_pos, dst_wire| {
                    let existing = scratch
                        .wires
                        .get(&dst_pos)
                        .map_or(dst_wire.power, |&(_, p)| p);
                    if next_p > existing {
                        if let Some(entry) = scratch.wires.get_mut(&dst_pos) {
                            entry.1 = next_p;
                        } else {
                            scratch.wires.insert(dst_pos, (dst_wire, next_p));
                            scratch.order.push(dst_pos);
                        }
                        scratch.buckets[usize::from(next_p)].push(dst_pos);
                    }
                });
            }
        }
    } else {
        // Falling edge: Phase 1 collects every wire whose power could have depended on `pos`.
        scratch.wires.insert(*pos, (start_wire, 0));
        scratch.order.push(*pos);
        scratch.bfs.push_back((*pos, start_wire.power));

        while let Some((cur_pos, old_p)) = scratch.bfs.pop_front() {
            if old_p <= 1 {
                continue;
            }
            for_each_outgoing_wire_neighbor(world, &cur_pos, |dst_pos, dst_wire| {
                if dst_wire.power > 0
                    && dst_wire.power < old_p
                    && !scratch.wires.contains_key(&dst_pos)
                {
                    scratch.wires.insert(dst_pos, (dst_wire, 0));
                    scratch.order.push(dst_pos);
                    scratch.bfs.push_back((dst_pos, dst_wire.power));
                }
            });
        }

        // Phase 2: seed every visited wire with external block sources and unvisited wire neighbors.
        for i in 0..scratch.order.len() {
            let cur_pos = scratch.order[i];
            let seed = get_combined_signal(world, &cur_pos, Some(&scratch.wires));
            if seed > 0 {
                if let Some(entry) = scratch.wires.get_mut(&cur_pos) {
                    entry.1 = seed;
                }
                scratch.buckets[usize::from(seed)].push(cur_pos);
            }
        }

        // Re-propagate max power strictly within the visited subgraph.
        for power in (2..=15usize).rev() {
            let mut idx = 0;
            while idx < scratch.buckets[power].len() {
                let cur_pos = scratch.buckets[power][idx];
                idx += 1;
                let Some(&(_, cur_p)) = scratch.wires.get(&cur_pos) else {
                    continue;
                };
                if usize::from(cur_p) != power {
                    continue;
                }
                let next_p = cur_p - 1;
                for_each_outgoing_wire_neighbor(world, &cur_pos, |dst_pos, _| {
                    if let Some(entry) = scratch.wires.get_mut(&dst_pos)
                        && next_p > entry.1
                    {
                        entry.1 = next_p;
                        scratch.buckets[usize::from(next_p)].push(dst_pos);
                    }
                });
            }
        }
    }

    // Phase 3: write each changed wire state ONCE, and collect deduplicated non-wave neighbor updates.
    for i in 0..scratch.order.len() {
        let cur_pos = scratch.order[i];
        let Some(&(mut wire, new_power)) = scratch.wires.get(&cur_pos) else {
            continue;
        };
        if wire.power == new_power {
            continue;
        }
        wire.power = new_power;
        let new_state_id = wire.to_state_id(&Block::REDSTONE_WIRE);
        world.set_block_state(&cur_pos, new_state_id, BlockFlags::NOTIFY_LISTENERS);

        for offset in WIRE_NOTIFY_OFFSETS {
            let target = cur_pos.offset(offset);
            if !scratch.wires.contains_key(&target) && scratch.notify_seen.insert(target) {
                scratch.notify_order.push(target);
            }
        }
    }

    // Move notification targets out and return scratch to TLS before running callbacks,
    // so any nested redstone update reuses TLS cleanly without aliasing.
    let mut targets = std::mem::take(&mut scratch.notify_order);
    return_scratch(scratch);

    world.update_neighbors_batch(&targets, &Block::REDSTONE_WIRE);

    // Recycle the targets Vec capacity back into TLS scratch to avoid reallocating on the next wave.
    targets.clear();
    if targets.capacity() > 4096 {
        targets.shrink_to(4096);
    }
    WIRE_SCRATCH.with(|cell| {
        if let Some(scratch) = cell.borrow_mut().as_mut()
            && scratch.notify_order.capacity() < targets.capacity()
        {
            scratch.notify_order = targets;
        }
    });
}

pub type WirePowerHook = fn(&World, &BlockPos) -> bool;
static WIRE_POWER_HOOK: OnceLock<WirePowerHook> = OnceLock::new();

pub fn install_wire_power_hook(hook: WirePowerHook) -> bool {
    WIRE_POWER_HOOK.set(hook).is_ok()
}

fn calculate_target_strength(world: &World, pos: &BlockPos) -> u8 {
    get_combined_signal(world, pos, None)
}

pub fn update_neighbors_at(world: &Arc<World>, pos: &BlockPos, source_block: &Block) {
    for direction in BlockDirection::update_order() {
        let neighbor_pos = pos.offset(direction.to_offset());
        world.update_neighbor(&neighbor_pos, source_block);
    }
}

fn check_corner_change_at(world: &Arc<World>, pos: &BlockPos) {
    if world.get_block(pos) == &Block::REDSTONE_WIRE {
        update_neighbors_at(world, pos, &Block::REDSTONE_WIRE);
        for direction in BlockDirection::all() {
            let neighbor_pos = pos.offset(direction.to_offset());
            update_neighbors_at(world, &neighbor_pos, &Block::REDSTONE_WIRE);
        }
    }
}

fn update_neighbors_of_neighboring_wires(world: &Arc<World>, pos: &BlockPos) {
    for direction in BlockDirection::horizontal() {
        let neighbor_pos = pos.offset(direction.to_offset());
        check_corner_change_at(world, &neighbor_pos);
    }

    for direction in BlockDirection::horizontal() {
        let target = pos.offset(direction.to_offset());
        if world.get_block_state(&target).is_solid_block() {
            check_corner_change_at(world, &target.up());
        } else {
            check_corner_change_at(world, &target.down());
        }
    }
}

// ---------------------------------------------------------------------------
// Connection & Shape Helper Functions
// ---------------------------------------------------------------------------

pub fn get_connection_state(
    world: &World,
    state: RedstoneWireProperties,
    pos: &BlockPos,
) -> RedstoneWireProperties {
    let was_dot = is_dot(state);
    let mut default_state = RedstoneWireProperties::default(&Block::REDSTONE_WIRE);
    default_state.power = state.power;

    let mut new_state = get_missing_connections(world, default_state, pos);
    if was_dot && is_dot(new_state) {
        return new_state;
    }

    let north = new_state.north.to_wire_connection().is_connected();
    let south = new_state.south.to_wire_connection().is_connected();
    let east = new_state.east.to_wire_connection().is_connected();
    let west = new_state.west.to_wire_connection().is_connected();

    let north_south_empty = !north && !south;
    let east_west_empty = !east && !west;

    if !west && north_south_empty {
        new_state.west = WestRedstone::Side;
    }
    if !east && north_south_empty {
        new_state.east = EastRedstone::Side;
    }
    if !north && east_west_empty {
        new_state.north = NorthRedstone::Side;
    }
    if !south && east_west_empty {
        new_state.south = SouthRedstone::Side;
    }

    new_state
}

fn get_missing_connections(
    world: &World,
    mut state: RedstoneWireProperties,
    pos: &BlockPos,
) -> RedstoneWireProperties {
    let can_connect_up = !world.get_block_state(&pos.up()).is_solid_block();

    for direction in BlockDirection::horizontal() {
        if !is_side_connected_prop(state, direction) {
            let side_connection =
                get_connecting_side(world, pos, direction.to_block_direction(), can_connect_up);
            set_side_connection(&mut state, direction, side_connection);
        }
    }

    state
}

/// Short-circuiting equivalent of `is_side_connected_prop(get_connection_state(world, state, pos), target)`.
fn is_connected_towards(
    world: &World,
    state: RedstoneWireProperties,
    pos: &BlockPos,
    target: HorizontalFacing,
) -> bool {
    let can_connect_up = !world.get_block_state(&pos.up()).is_solid_block();
    if get_connecting_side(world, pos, target.to_block_direction(), can_connect_up).is_connected() {
        return true;
    }
    // `get_connection_state` only forces `target` to `Side` when both perpendicular sides are unconnected.
    if get_connecting_side(
        world,
        pos,
        target.rotate_clockwise().to_block_direction(),
        can_connect_up,
    )
    .is_connected()
    {
        return false;
    }
    if get_connecting_side(
        world,
        pos,
        target.rotate_counter_clockwise().to_block_direction(),
        can_connect_up,
    )
    .is_connected()
    {
        return false;
    }
    if !is_dot(state) {
        return true;
    }
    // A dot only expands into a line if its opposite side connects; otherwise all 4 are empty and it stays a dot.
    get_connecting_side(
        world,
        pos,
        target.opposite().to_block_direction(),
        can_connect_up,
    )
    .is_connected()
}

fn get_connecting_side(
    world: &World,
    pos: &BlockPos,
    direction: BlockDirection,
    can_connect_up: bool,
) -> WireConnection {
    let relative_pos = pos.offset(direction.to_offset());
    let (relative_block, relative_state) = world.get_block_and_state(&relative_pos);

    if can_connect_up
        && (is_trapdoor(relative_block) || can_survive_on(relative_block, relative_state))
    {
        let (above_block, above_state) = world.get_block_and_state(&relative_pos.up());
        if should_connect_to(world, above_block, above_state, None) {
            if relative_state.is_side_solid(direction.opposite()) {
                return WireConnection::Up;
            }
            return WireConnection::Side;
        }
    }

    if should_connect_to(world, relative_block, relative_state, Some(direction)) {
        return WireConnection::Side;
    }
    if relative_state.is_solid_block() {
        return WireConnection::None;
    }
    let (below_block, below_state) = world.get_block_and_state(&relative_pos.down());
    if should_connect_to(world, below_block, below_state, None) {
        WireConnection::Side
    } else {
        WireConnection::None
    }
}

fn should_connect_to(
    world: &World,
    block: &Block,
    state: &BlockState,
    direction: Option<BlockDirection>,
) -> bool {
    if block == &Block::REDSTONE_WIRE {
        return true;
    }
    if block == &Block::REPEATER {
        let repeater_props = RepeaterLikeProperties::from_state_id(state.id);
        let repeater_facing = repeater_props.facing.to_block_direction();
        return direction
            .is_some_and(|dir| repeater_facing == dir || repeater_facing == dir.opposite());
    }
    if block == &Block::OBSERVER {
        let observer_props = ObserverLikeProperties::from_state_id(state.id);
        let observer_facing = observer_props.facing;
        return direction.is_some_and(|dir| dir.to_facing() == observer_facing);
    }
    direction.is_some_and(|dir| world.block_registry.emits_redstone_power(block, state, dir))
}

fn is_trapdoor(block: &Block) -> bool {
    block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_TRAPDOORS)
}

fn can_survive(world: &dyn BlockAccessor, pos: &BlockPos) -> bool {
    let below = pos.down();
    let (below_block, below_state) = world.get_block_and_state(&below);
    can_survive_on(below_block, below_state)
}

fn can_survive_on(relative_block: &Block, relative_state: &BlockState) -> bool {
    relative_state.is_side_solid(BlockDirection::Up) || relative_block == &Block::HOPPER
}

#[must_use]
pub fn is_dot(wire: RedstoneWireProperties) -> bool {
    !wire.north.to_wire_connection().is_connected()
        && !wire.south.to_wire_connection().is_connected()
        && !wire.east.to_wire_connection().is_connected()
        && !wire.west.to_wire_connection().is_connected()
}

#[must_use]
pub fn is_cross(wire: RedstoneWireProperties) -> bool {
    wire.north.to_wire_connection().is_connected()
        && wire.south.to_wire_connection().is_connected()
        && wire.east.to_wire_connection().is_connected()
        && wire.west.to_wire_connection().is_connected()
}

#[must_use]
pub const fn make_cross(power: u8) -> RedstoneWireProperties {
    RedstoneWireProperties {
        north: NorthRedstone::Side,
        south: SouthRedstone::Side,
        east: EastRedstone::Side,
        west: WestRedstone::Side,
        power,
    }
}

fn get_side_connection(
    wire: RedstoneWireProperties,
    direction: HorizontalFacing,
) -> WireConnection {
    match direction {
        HorizontalFacing::North => wire.north.to_wire_connection(),
        HorizontalFacing::South => wire.south.to_wire_connection(),
        HorizontalFacing::East => wire.east.to_wire_connection(),
        HorizontalFacing::West => wire.west.to_wire_connection(),
    }
}

const fn set_side_connection(
    wire: &mut RedstoneWireProperties,
    direction: HorizontalFacing,
    connection: WireConnection,
) {
    match direction {
        HorizontalFacing::North => wire.north = connection.to_north(),
        HorizontalFacing::South => wire.south = connection.to_south(),
        HorizontalFacing::East => wire.east = connection.to_east(),
        HorizontalFacing::West => wire.west = connection.to_west(),
    }
}

fn is_side_connected_prop(wire: RedstoneWireProperties, direction: HorizontalFacing) -> bool {
    get_side_connection(wire, direction).is_connected()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireConnection {
    Up,
    Side,
    None,
}

impl WireConnection {
    #[must_use]
    pub const fn is_connected(self) -> bool {
        !matches!(self, Self::None)
    }

    #[must_use]
    pub const fn to_north(self) -> NorthRedstone {
        match self {
            Self::Up => NorthRedstone::Up,
            Self::Side => NorthRedstone::Side,
            Self::None => NorthRedstone::None,
        }
    }

    #[must_use]
    pub const fn to_south(self) -> SouthRedstone {
        match self {
            Self::Up => SouthRedstone::Up,
            Self::Side => SouthRedstone::Side,
            Self::None => SouthRedstone::None,
        }
    }

    #[must_use]
    pub const fn to_east(self) -> EastRedstone {
        match self {
            Self::Up => EastRedstone::Up,
            Self::Side => EastRedstone::Side,
            Self::None => EastRedstone::None,
        }
    }

    #[must_use]
    pub const fn to_west(self) -> WestRedstone {
        match self {
            Self::Up => WestRedstone::Up,
            Self::Side => WestRedstone::Side,
            Self::None => WestRedstone::None,
        }
    }
}

pub trait CardinalWireConnectionExt {
    fn to_wire_connection(&self) -> WireConnection;
}

impl CardinalWireConnectionExt for NorthRedstone {
    fn to_wire_connection(&self) -> WireConnection {
        match self {
            Self::Side => WireConnection::Side,
            Self::Up => WireConnection::Up,
            Self::None => WireConnection::None,
        }
    }
}

impl CardinalWireConnectionExt for SouthRedstone {
    fn to_wire_connection(&self) -> WireConnection {
        match self {
            Self::Side => WireConnection::Side,
            Self::Up => WireConnection::Up,
            Self::None => WireConnection::None,
        }
    }
}

impl CardinalWireConnectionExt for EastRedstone {
    fn to_wire_connection(&self) -> WireConnection {
        match self {
            Self::Side => WireConnection::Side,
            Self::Up => WireConnection::Up,
            Self::None => WireConnection::None,
        }
    }
}

impl CardinalWireConnectionExt for WestRedstone {
    fn to_wire_connection(&self) -> WireConnection {
        match self {
            Self::Side => WireConnection::Side,
            Self::Up => WireConnection::Up,
            Self::None => WireConnection::None,
        }
    }
}
