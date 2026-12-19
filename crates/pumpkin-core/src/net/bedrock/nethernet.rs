#[cfg(feature = "bedrock")]
pub mod discovery;
#[cfg(feature = "bedrock")]
mod endpoint;
#[cfg(feature = "bedrock")]
mod ice_router;
#[cfg(feature = "bedrock")]
pub mod ice_socket;
#[cfg(feature = "bedrock")]
mod identity;
#[cfg(feature = "bedrock")]
mod peer;
#[cfg(feature = "bedrock")]
mod session;
#[cfg(feature = "bedrock")]
mod state;

#[cfg(feature = "bedrock")]
pub use endpoint::NetherNetListener;
#[cfg(feature = "bedrock")]
pub use ice_socket::IceSocket;
#[cfg(feature = "bedrock")]
pub use identity::load_or_create_identity_key;
#[cfg(feature = "bedrock")]
pub(crate) use session::MAX_FRAME_SIZE;
#[cfg(feature = "bedrock")]
pub use session::NetherNetSession;
/// Matches `session::MAX_FRAME_SIZE` for builds without the Bedrock transport.
#[cfg(not(feature = "bedrock"))]
pub(crate) const MAX_FRAME_SIZE: usize = 10_000 * 256;

#[cfg(not(feature = "bedrock"))]
pub struct NetherNetSession;

#[cfg(not(feature = "bedrock"))]
impl NetherNetSession {
    #[must_use]
    pub const fn client_public_key(&self) -> Option<&pumpkin_auth::p384::PublicKey> {
        None
    }

    pub async fn send(&self, _data: bytes::Bytes) -> Result<(), std::io::Error> {
        Ok(())
    }

    pub async fn flush_reliable(
        &self,
        _timeout: std::time::Duration,
    ) -> Result<(), std::io::Error> {
        Ok(())
    }

    pub async fn close(&self) {}

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        true
    }
}
