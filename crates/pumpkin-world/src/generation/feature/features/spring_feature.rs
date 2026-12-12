use std::{collections::HashSet, sync::OnceLock};

use pumpkin_data::{
    Block, BlockDirection, BlockId, BlockState,
    fluid::Fluid,
    tag::{RegistryKey, get_registry_key_tags},
};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_util::{math::position::BlockPos, random::RandomGenerator};

use crate::generation::proto_chunk::GenerationCache;
use crate::tick::{ScheduledTick, TickPriority};
use crate::world::WorldPortalExt;

/// Called for named and inline springs before any terrain reads or tick scheduling.
pub type SpringFilter = fn(fluid: &'static Fluid, requires_block_below: bool) -> bool;

static FILTER: OnceLock<SpringFilter> = OnceLock::new();

pub fn install_spring_filter(filter: SpringFilter) -> Result<(), &'static str> {
    FILTER
        .set(filter)
        .map_err(|_| "spring filter already installed")
}

pub struct SpringFeatureFeature {
    pub state: &'static BlockState,
    pub requires_block_below: bool,
    pub rock_count: i32,
    pub hole_count: i32,
    pub valid_blocks: BlockWrapper,
}

pub enum BlockWrapper {
    Single(String),
    Multi(Vec<String>),
}

impl BlockWrapper {
    fn entries(&self) -> &[String] {
        match self {
            Self::Single(entry) => std::slice::from_ref(entry),
            Self::Multi(entries) => entries,
        }
    }

    fn tag_ids(tag: &str) -> &'static [u16] {
        let Some(tags) = get_registry_key_tags(JavaMinecraftVersion::V_26_3, RegistryKey::Block)
        else {
            return &[];
        };
        let found = if tag.contains(':') {
            tags.get(tag)
        } else {
            const PREFIX: &[u8] = b"minecraft:";
            let mut stack_buf = [0u8; 128];
            let total_len = PREFIX.len() + tag.len();
            if total_len <= stack_buf.len() {
                stack_buf[..PREFIX.len()].copy_from_slice(PREFIX);
                stack_buf[PREFIX.len()..total_len].copy_from_slice(tag.as_bytes());
                std::str::from_utf8(&stack_buf[..total_len])
                    .ok()
                    .and_then(|key| tags.get(key))
            } else {
                tags.get(format!("minecraft:{tag}").as_str())
            }
        };
        found.map_or(&[], |tag| tag.1)
    }

    /// Resolves block names and `#` block tags to block ids.
    #[must_use]
    pub fn block_ids(&self) -> HashSet<BlockId> {
        let mut ids = HashSet::new();
        for entry in self.entries() {
            if let Some(tag) = entry.strip_prefix('#') {
                ids.extend(Self::tag_ids(tag).iter().filter_map(|&id| BlockId::new(id)));
            } else if let Some(block) = Block::from_name(entry) {
                ids.insert(block.id);
            }
        }
        ids
    }

    fn contains(&self, block: &Block) -> bool {
        self.entries().iter().any(|entry| {
            entry.strip_prefix('#').map_or_else(
                || Block::from_name(entry).is_some_and(|entry| entry.id == block.id),
                |tag| Self::tag_ids(tag).contains(&block.id.as_u16()),
            )
        })
    }

    /// Resolves small plain-block lists (the common vanilla spring case: 1–16 block names
    /// without `#` tags) onto the stack once so all neighbor checks avoid repeated
    /// `Block::from_name` string-hash lookups.
    fn resolve_inline_ids(&self) -> Option<([BlockId; 16], usize)> {
        let entries = self.entries();
        if entries.len() > 16 {
            return None;
        }
        let mut ids = [BlockId::default(); 16];
        let mut len = 0;
        for entry in entries {
            if entry.starts_with('#') {
                return None;
            }
            if let Some(block) = Block::from_name(entry) {
                ids[len] = block.id;
                len += 1;
            }
        }
        Some((ids, len))
    }
}

impl SpringFeatureFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        _block_registry: &dyn WorldPortalExt,
        chunk: &mut T,
        _random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        if let Some(allow) = FILTER.get()
            && let Some(fluid) = Fluid::from_state_id(self.state.id)
            && !allow(fluid, self.requires_block_below)
        {
            return false;
        }
        let valid_blocks = &self.valid_blocks;
        let inline_ids = valid_blocks.resolve_inline_ids();
        let is_valid_block = |block: &Block| match &inline_ids {
            Some((ids, len)) => ids[..*len].contains(&block.id),
            None => valid_blocks.contains(block),
        };

        if !is_valid_block(GenerationCache::get_block_state(chunk, &pos.up().0).to_block()) {
            return false;
        }
        let down_state = GenerationCache::get_block_state(
            chunk,
            &pos.offset(BlockDirection::Down.to_offset()).0,
        );
        let down_valid = is_valid_block(down_state.to_block());
        if self.requires_block_below && !down_valid {
            return false;
        }
        let state = GenerationCache::get_block_state(chunk, &pos.0);
        if !state.to_state().is_air() && !is_valid_block(state.to_block()) {
            return false;
        }

        let mut valid = i32::from(down_valid);
        let mut air = i32::from(down_state.to_state().is_air());

        for dir in [
            BlockDirection::West,
            BlockDirection::East,
            BlockDirection::North,
            BlockDirection::South,
        ] {
            let neighbor = GenerationCache::get_block_state(chunk, &pos.offset(dir.to_offset()).0);
            if neighbor.to_state().is_air() {
                air += 1;
            }
            if is_valid_block(neighbor.to_block()) {
                valid += 1;
            }
        }

        if valid == self.rock_count && air == self.hole_count {
            chunk.set_block_state(&pos.0, self.state);
            if let Some(fluid) =
                Fluid::from_state_id(self.state.id).filter(|fluid| **fluid != Fluid::EMPTY)
            {
                chunk.schedule_fluid_tick(ScheduledTick {
                    position: pos,
                    delay: 0,
                    priority: TickPriority::Normal,
                    value: fluid,
                });
            }
            return true;
        }
        false
    }
}
