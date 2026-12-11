// Last verified for v2169
// Bidirectional. The server sends `from_server = true`, then the client echoes it. A client
// may also send `from_server = false` as its own ping, which the server echoes.

use pumpkin_macros::packet;

use crate::serial::{PacketRead, PacketWrite};

#[derive(Debug, Clone, Copy, PacketRead, PacketWrite)]
#[packet(115)]
pub struct NetworkStackLatency {
    pub timestamp: u64,
    pub from_server: bool,
}
