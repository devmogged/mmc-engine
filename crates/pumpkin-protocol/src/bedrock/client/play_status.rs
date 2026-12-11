// Last verified for v2169

use pumpkin_macros::packet;

use crate::serial::PacketWrite;

/// Sent by the server to inform the client of login results, version compatibility, or player spawn readiness.
#[derive(Clone, Copy, PacketWrite)]
#[repr(i32)]
#[serial(big_endian)]
#[packet(2)]
pub enum CPlayStatus {
    /// Authentication and login succeeded; client proceeds to resource pack handshake.
    LoginSuccess = 0,
    /// Client protocol version is older than required by the server.
    OutdatedClient = 1,
    /// Server protocol version is older than the client version.
    OutdatedServer = 2,
    /// Server is ready for the player to spawn into the world.
    PlayerSpawn = 3,
    /// Client tenant ID is invalid.
    InvalidTenant = 4,
    /// Educational edition client attempting to join a vanilla server.
    EditionMismatchEduToVanilla = 5,
    /// Vanilla client attempting to join an educational server.
    EditionMismatchVanillaToEdu = 6,
    /// Server is full for local split-screen sub-clients.
    ServerFullSubClient = 7,
    /// Editor mode client attempting to join a vanilla world.
    EditorMismatchEditorToVanilla = 8,
    /// Vanilla client attempting to join an editor world.
    EditorMismatchVanillaToEditor = 9,
}
