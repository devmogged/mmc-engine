// Last verified for v2169

use uuid::Uuid;

use crate::{
    codec::var_ulong::VarULong,
    serial::{PacketRead, PacketWrite},
};
use pumpkin_macros::packet;

/// Sent by the client to provide the server with a list of all emotes unlocked and equipped by the player.
#[derive(Debug, PacketRead, PacketWrite)]
#[packet(152)]
pub struct SEmoteList {
    /// Runtime entity ID of the player sending their emote inventory.
    pub runtime_id: VarULong,
    /// List of emote piece UUIDs unlocked by the player.
    pub emote_piece_ids: Vec<Uuid>,
}
