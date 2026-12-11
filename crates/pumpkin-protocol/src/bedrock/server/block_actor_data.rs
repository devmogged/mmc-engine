use pumpkin_macros::packet;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;

use crate::serial::PacketRead;

/// Synchronizes block-actor updates from the client, such as edited sign text.
#[derive(PacketRead)]
#[packet(56)]
pub struct SBlockActorData {
    /// World coordinates of the block entity being updated.
    pub block_position: BlockPos,
    /// Network NBT compound containing all properties and state of the block entity.
    pub actor_data_tags: NbtCompound,
}
