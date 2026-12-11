// Last verified for v2169

use pumpkin_macros::packet;
use pumpkin_util::math::position::BlockPos;

use crate::{codec::var_int::VarInt, serial::PacketWrite};

/// Updates a client-side block animation, such as a chest lid opening or closing.
#[derive(PacketWrite)]
#[packet(26)]
pub struct CBlockEvent {
    /// World coordinates of the block undergoing the event.
    pub block_position: BlockPos,
    /// Type identifier of the block action being executed.
    pub event_type: VarInt,
    /// Type-specific integer parameter (e.g. 1 to open a chest lid, 0 to close it).
    pub event_value: VarInt,
}
