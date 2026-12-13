use super::BlockEntity;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use std::sync::atomic::{AtomicI32, Ordering};

pub struct SculkCatalystBlockEntity {
    pub position: BlockPos,
    pub decay_delay: AtomicI32,
}

impl BlockEntity for SculkCatalystBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let decay_delay = nbt.get_int("decay_delay").unwrap_or(0);
        Self {
            position,
            decay_delay: AtomicI32::new(decay_delay),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int("decay_delay", self.decay_delay.load(Ordering::Relaxed));
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        nbt.put_int("decay_delay", self.decay_delay.load(Ordering::Relaxed));
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SculkCatalystBlockEntity {
    pub const ID: &'static str = "minecraft:sculk_catalyst";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            decay_delay: AtomicI32::new(0),
        }
    }
}
