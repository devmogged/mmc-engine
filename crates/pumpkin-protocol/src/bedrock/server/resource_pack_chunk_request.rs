use pumpkin_macros::packet;

use crate::serial::{PacketRead, PacketWrite};

/// Sent by the client to request a specific chunk of a resource pack being downloaded.
#[derive(Clone, Debug, PartialEq, Eq, PacketRead, PacketWrite)]
#[packet(84)]
pub struct SResourcePackChunkRequest {
    /// Identifier of the resource pack being requested (`UUID` or `UUID_version`).
    pub pack_id: String,
    /// Sequential index of the requested chunk (starts at 0).
    pub chunk_index: u32,
}
