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

/// Drains the packets queued for `client`.
#[cfg(all(test, feature = "bedrock"))]
pub(crate) async fn test_packets(client: &super::BedrockClient) -> Vec<bytes::Bytes> {
    let mut packets = Vec::new();
    let mut guard = client.outgoing_packet_queue_recv.lock().await;
    let queue = guard.as_mut().unwrap();
    while let Ok(packet) = queue.try_recv() {
        packets.push(packet.data);
    }
    packets
}

/// A Bedrock client on a local, unconnected WebRTC peer.
#[cfg(all(test, feature = "bedrock"))]
pub(crate) async fn test_client(
    server: &std::sync::Arc<crate::server::Server>,
) -> Result<std::sync::Arc<super::BedrockClient>, Box<dyn std::error::Error>> {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use webrtc::peer_connection::{PeerConnectionBuilder, PeerConnectionEventHandler};

    struct TestPeerHandler;

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for TestPeerHandler {}

    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let peer = Box::pin(
        PeerConnectionBuilder::new()
            .with_udp_addrs(vec![address])
            .with_handler(Arc::new(TestPeerHandler))
            .build(),
    )
    .await?;
    let (incoming, _) = tokio::sync::mpsc::channel(1);
    let session = Arc::new(NetherNetSession::new(
        Arc::new(peer),
        None,
        address,
        incoming,
    ));
    Ok(Arc::new(super::BedrockClient::new(
        1,
        session,
        address,
        Arc::default(),
        crate::net::PacketRateLimiter::new(false, 0.0, 0.0),
        Arc::downgrade(server),
    )))
}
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
