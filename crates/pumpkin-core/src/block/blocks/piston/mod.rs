use std::sync::OnceLock;

use piston::PistonBlock;
use pumpkin_data::block_state::PistonBehavior;
use pumpkin_data::{Block, BlockDirection, BlockState};
use pumpkin_util::math::position::BlockPos;

use crate::world::World;

#[expect(clippy::module_inception)]
pub mod piston;
pub mod piston_extension;
pub mod piston_head;

const MAX_MOVABLE_BLOCKS: usize = 12;

#[derive(Clone, Copy)]
pub enum PistonConnection {
    Default,
    Connect,
    Deny,
}

pub type PistonConnectionPolicy = fn(&BlockState, &BlockState, BlockDirection) -> PistonConnection;
static CONNECTION_POLICY: OnceLock<PistonConnectionPolicy> = OnceLock::new();

/// Install the resolver's optional conditional connection policy.
pub fn install_piston_connection_policy(policy: PistonConnectionPolicy) -> bool {
    CONNECTION_POLICY.set(policy).is_ok()
}

pub struct PistonHandler<'a> {
    world: &'a World,
    pos_from: BlockPos,
    retracted: bool,
    pos_to: BlockPos,
    motion_direction: BlockDirection,
    pub moved_blocks: Vec<BlockPos>,
    pub broken_blocks: Vec<BlockPos>,
    piston_direction: BlockDirection,
}

impl<'a> PistonHandler<'a> {
    pub fn new(world: &'a World, pos: BlockPos, dir: BlockDirection, retracted: bool) -> Self {
        let motion_direction;
        let pos_to = if retracted {
            motion_direction = dir;
            pos.offset(dir.to_offset())
        } else {
            motion_direction = dir.opposite();
            pos.offset_dir(dir.to_offset(), 2)
        };
        PistonHandler {
            world,
            pos_from: pos,
            piston_direction: dir,
            retracted,
            motion_direction,
            pos_to,
            moved_blocks: Vec::new(),
            broken_blocks: Vec::new(),
        }
    }

    pub fn calculate_push(&mut self) -> bool {
        self.moved_blocks.clear();
        self.broken_blocks.clear();
        let (block, block_state) = self.world.get_block_and_state(&self.pos_to);

        if !PistonBlock::is_movable(
            block,
            block_state,
            self.motion_direction,
            false,
            self.piston_direction,
        ) {
            if self.retracted && block_state.piston_behavior == PistonBehavior::Destroy {
                self.broken_blocks.push(self.pos_to);
                return true;
            }
            return false;
        }
        if !self.try_move(self.pos_to, self.motion_direction) {
            return false;
        }
        let scan_limit = if CONNECTION_POLICY.get().is_some() {
            MAX_MOVABLE_BLOCKS
        } else {
            self.moved_blocks.len()
        };
        for i in 0..scan_limit {
            let Some(&pos) = self.moved_blocks.get(i) else {
                break;
            };
            if !self.try_move_adjacent_blocks(pos) {
                return false;
            }
        }
        true
    }

    fn is_block_sticky(block: &Block) -> bool {
        block == &Block::SLIME_BLOCK || block == &Block::HONEY_BLOCK
    }

    fn is_adjacent_block_stuck(state: &Block, adjacent_state: &Block) -> bool {
        if state == &Block::HONEY_BLOCK && adjacent_state == &Block::SLIME_BLOCK {
            return false;
        }
        if state == &Block::SLIME_BLOCK && adjacent_state == &Block::HONEY_BLOCK {
            return false;
        }
        Self::is_block_sticky(state) || Self::is_block_sticky(adjacent_state)
    }

    fn is_piston_head_or_base(&self, pos: BlockPos) -> bool {
        pos == self.pos_from
            || (!self.retracted && pos == self.pos_from.offset(self.piston_direction.to_offset()))
    }

    fn try_move(&mut self, pos: BlockPos, dir: BlockDirection) -> bool {
        let (mut block, mut block_state) = self.world.get_block_and_state(&pos);
        if block_state.is_air() {
            return true;
        }
        if !PistonBlock::is_movable(block, block_state, self.motion_direction, false, dir) {
            return true;
        }
        if self.is_piston_head_or_base(pos) {
            return true;
        }
        if self.moved_blocks.contains(&pos) {
            return true;
        }
        let mut i = 1;
        if i + self.moved_blocks.len() > MAX_MOVABLE_BLOCKS {
            return false;
        }
        let opposite = self.motion_direction.opposite();
        while Self::is_block_sticky(block) || CONNECTION_POLICY.get().is_some() {
            let block_pos = pos.offset_dir(opposite.to_offset(), i as i32);
            let (next_block, next_state) = self.world.get_block_and_state(&block_pos);
            let vanilla =
                Self::is_block_sticky(block) && Self::is_adjacent_block_stuck(block, next_block);
            if next_state.is_air()
                || (CONNECTION_POLICY.get().is_some() && self.moved_blocks.contains(&block_pos))
                || !Self::connects(block_state, next_state, opposite, vanilla)
                || !PistonBlock::is_movable(
                    next_block,
                    next_state,
                    self.motion_direction,
                    false,
                    self.motion_direction.opposite(),
                )
                || self.is_piston_head_or_base(block_pos)
            {
                break;
            }
            block = next_block;
            block_state = next_state;
            i += 1;
            if i + self.moved_blocks.len() > MAX_MOVABLE_BLOCKS {
                return false;
            }
        }
        let mut j = 0;
        for k in (0..i).rev() {
            self.moved_blocks
                .push(pos.offset_dir(self.motion_direction.opposite().to_offset(), k as i32));
            j += 1;
        }
        let mut k = 1;
        loop {
            let block_pos2 = pos.offset_dir(self.motion_direction.to_offset(), k);
            if let Some(l) = self.moved_blocks.iter().position(|&p| p == block_pos2) {
                self.set_moved_blocks(j, l);
                for m in 0..=(l + j) {
                    if !self.try_move_adjacent_blocks(self.moved_blocks[m]) {
                        return false;
                    }
                }
                return true;
            }
            let (block, block_state) = self.world.get_block_and_state(&block_pos2);
            if block_state.is_air()
                || (!self.retracted
                    && block_pos2 == self.pos_from.offset(self.piston_direction.to_offset()))
            {
                return true;
            }
            if !PistonBlock::is_movable(
                block,
                block_state,
                self.motion_direction,
                true,
                self.motion_direction,
            ) || self.is_piston_head_or_base(block_pos2)
            {
                return false;
            }
            if block_state.piston_behavior == PistonBehavior::Destroy {
                self.broken_blocks.push(block_pos2);
                return true;
            }
            if self.moved_blocks.len() >= MAX_MOVABLE_BLOCKS {
                return false;
            }
            self.moved_blocks.push(block_pos2);
            j += 1;
            k += 1;
        }
    }

    fn set_moved_blocks(&mut self, from: usize, to: usize) {
        let mut list = Vec::new();
        let mut list2 = Vec::new();
        let mut list3 = Vec::new();
        list.extend_from_slice(&self.moved_blocks[0..to]);
        list2.extend_from_slice(&self.moved_blocks[self.moved_blocks.len() - from..]);
        list3.extend_from_slice(&self.moved_blocks[to..self.moved_blocks.len() - from]);
        self.moved_blocks.clear();
        self.moved_blocks.extend(list);
        self.moved_blocks.extend(list2);
        self.moved_blocks.extend(list3);
    }

    fn connects(from: &BlockState, to: &BlockState, side: BlockDirection, vanilla: bool) -> bool {
        match CONNECTION_POLICY.get().map(|policy| policy(from, to, side)) {
            Some(PistonConnection::Connect) => true,
            Some(PistonConnection::Deny) => false,
            Some(PistonConnection::Default) | None => vanilla,
        }
    }

    fn try_move_adjacent_blocks(&mut self, pos: BlockPos) -> bool {
        let (block, state) = self.world.get_block_and_state(&pos);
        let sticky = Self::is_block_sticky(block);
        let custom_connections = CONNECTION_POLICY.get().is_some();
        if !sticky && !custom_connections {
            return true;
        }
        for side in BlockDirection::all() {
            let can_branch = sticky && side.to_axis() != self.motion_direction.to_axis();
            if !can_branch && !custom_connections {
                continue;
            }
            let neighbor_pos = pos.offset(side.to_offset());
            let (neighbor, neighbor_state) = self.world.get_block_and_state(&neighbor_pos);
            let vanilla = can_branch && Self::is_adjacent_block_stuck(block, neighbor);
            if Self::connects(state, neighbor_state, side, vanilla)
                && !self.try_move(neighbor_pos, side)
            {
                return false;
            }
        }
        true
    }
}
