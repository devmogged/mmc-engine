use std::{
    future::Future,
    net::SocketAddr,
    num::NonZero,
    pin::Pin,
    sync::{Arc, Weak},
    time::Duration,
};

use bytes::Bytes;
use crossbeam::atomic::AtomicCell;
use pumpkin_config::networking::compression::CompressionInfo;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::{
    ClientPacket, ConnectionState, PacketDecodeError, RawPacket, ServerPacket,
    codec::var_int::VarInt,
    java::{
        client::config::{CConfigDisconnect, CConfigKeepAlive, CPluginMessage},
        client::login::CLoginDisconnect,
        client::play::CPlayDisconnect,
        packet_decoder::TCPNetworkDecoder,
        packet_encoder::TCPNetworkEncoder,
        server::config::{
            SAcceptCodeOfConduct, SAcknowledgeFinishConfig, SClientInformationConfig,
            SConfigCookieResponse, SConfigPong, SConfigResourcePack, SKeepAlive, SKnownPacks,
            SPluginMessage,
        },
    },
    packet::MultiVersionJavaPacket,
    ser::{NetworkReadExt, NetworkReadSliceExt, NetworkWriteExt, ReadingError},
};
use pumpkin_util::{Hand, text::TextComponent, version::JavaMinecraftVersion};
use tokio::{
    io::{BufReader, BufWriter},
    net::TcpStream,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::{
    entity::player::ChatMode,
    net::{
        EncryptionError, GameProfile, PacketHandlerResult, PacketRateLimiter, PlayerConfig,
        can_not_join,
    },
    plugin::server::packet::{JavaConnectionPacketReceivedEvent, JavaConnectionPacketSentEvent},
    server::{
        Server,
        session_key_exchange::{SessionKeyExchange, StreamKeys},
    },
};

use super::{JavaClient, JavaReadHalf, JavaWriteHalf};

const BRAND_CHANNEL_PREFIX: &str = "minecraft:brand";
pub(super) const CONFIGURATION_EXTENSION_PING: i32 = i32::MIN;

/// Each object is prepared outside the game tick and emitted in bounded packets.
pub struct ConfigurationPackFrame {
    pub data: Vec<u8>,
    /// Verified by the producing host: encoded payload (not framing or an empty/refusal marker).
    pub content_bytes: usize,
}

pub type ConfigurationPackFrames = Box<dyn Iterator<Item = ConfigurationPackFrame> + Send>;
/// A host-stable content identity and its frames. Retrying the same bytes with
/// a different wire request ID is not new progress toward an assembled pack.
pub type ConfigurationPackObject = ([u8; 32], ConfigurationPackFrames);
pub type ConfigurationPackResponse =
    Pin<Box<dyn Future<Output = Option<ConfigurationPackObject>> + Send>>;

pub struct JavaConfigurationPackTransfer {
    pub channel: &'static str,
    /// A capability negotiated in the normal configuration hello.
    pub capability: u32,
    pub respond: fn(Vec<u8>) -> ConfigurationPackResponse,
    /// Actionable hint for a failed download on a client without this capability.
    pub legacy_failure: &'static str,
}

const MAX_PACK_REQUESTS: u32 = 120_001;
const MAX_PACK_REQUEST_BYTES: usize = 128;
const MAX_PACK_REPLY_BYTES: usize = 65_548;
const MAX_PACK_TOTAL_BYTES: u64 = 284 * 1024 * 1024;
const PACK_OBJECT_TIMEOUT: Duration = Duration::from_secs(18);
// Fixed by this capability, independently enforced by the matching Companion.
const PACK_TRANSFER_LIFETIME: Duration = Duration::from_mins(20);
const PACK_TRANSFER_NO_PROGRESS: Duration = Duration::from_secs(20);
// The client may verify a warm cache or assemble a ZIP locally without asking for bytes.
const PACK_CLIENT_VERIFY_GRACE: Duration = Duration::from_secs(90);
// A changed catalog can require rebuilding thousands of already-cached files on disk.
const PACK_CLIENT_ASSEMBLY_GRACE: Duration = Duration::from_mins(5);
const PACK_APPLY_LIFETIME: Duration = Duration::from_secs(120);

#[derive(Default)]
enum PackTransferPhase {
    #[default]
    AwaitingConsent,
    Fetching {
        absolute: Instant,
        progress: Instant,
    },
    Applying(Instant),
}

#[derive(Default)]
struct PackTransferState {
    // Populated only after bytes actually leave the server; bounded by MAX_PACK_REQUESTS.
    delivered: std::collections::HashSet<[u8; 32]>,
    phase: PackTransferPhase,
    requests: u32,
    bytes: u64,
}

impl PackTransferState {
    const fn negotiated(flags: u32, capability: u32) -> bool {
        capability != 0 && flags & capability == capability
    }

    const fn deadline(&self) -> Option<Instant> {
        match self.phase {
            PackTransferPhase::Fetching { absolute, .. } => Some(absolute),
            _ => None,
        }
    }

    fn read_deadline(&self) -> Option<Instant> {
        match self.phase {
            PackTransferPhase::Fetching { absolute, progress } => Some(absolute.min(progress)),
            PackTransferPhase::Applying(deadline) => Some(deadline),
            PackTransferPhase::AwaitingConsent => None,
        }
    }

    fn sent_content(&mut self, content_bytes: usize, now: Instant) {
        if let PackTransferPhase::Fetching { absolute, progress } = &mut self.phase
            && content_bytes > 0
            && now < *absolute
            && now < *progress
        {
            *progress = now + PACK_CLIENT_ASSEMBLY_GRACE;
        }
    }

    fn first_delivery(&self, key: &[u8; 32]) -> bool {
        !self.delivered.contains(key)
    }

    fn packet_budget(&self, now: Instant) -> Duration {
        match self.phase {
            PackTransferPhase::Fetching { .. } => {
                self.read_deadline().map_or(Duration::ZERO, |deadline| {
                    deadline.saturating_duration_since(now)
                })
            }
            PackTransferPhase::Applying(deadline) => deadline
                .saturating_duration_since(now)
                .min(HANDSHAKE_IDLE_TIMEOUT),
            PackTransferPhase::AwaitingConsent => HANDSHAKE_IDLE_TIMEOUT,
        }
    }

    fn stage_budget(&self, now: Instant, last_content: Instant) -> Duration {
        self.packet_budget(now)
            .min(PACK_OBJECT_TIMEOUT)
            .min((last_content + PACK_TRANSFER_NO_PROGRESS).saturating_duration_since(now))
    }

    fn accepted(&mut self, now: Instant) {
        if matches!(self.phase, PackTransferPhase::AwaitingConsent) {
            self.phase = PackTransferPhase::Fetching {
                absolute: now + PACK_TRANSFER_LIFETIME,
                progress: now + PACK_CLIENT_VERIFY_GRACE,
            };
        }
    }

    fn downloaded(&mut self, now: Instant) {
        // Reload has its own bounded window; it must not consume the final seconds
        // of download time. Repeated status packets cannot extend either phase.
        if !matches!(self.phase, PackTransferPhase::Applying(_)) {
            self.delivered = std::collections::HashSet::new();
            self.phase = PackTransferPhase::Applying(now + PACK_APPLY_LIFETIME);
        }
    }

    const fn has_consent(&self, still_pending: bool, flags: u32, capability: u32) -> bool {
        self.deadline().is_some() && still_pending && Self::negotiated(flags, capability)
    }

    fn request_allowed(&self, size: usize, now: Instant) -> bool {
        self.deadline().is_some()
            && self.read_deadline().is_some_and(|deadline| deadline > now)
            && (1..=MAX_PACK_REQUEST_BYTES).contains(&size)
            && self.requests < MAX_PACK_REQUESTS
            && self.bytes < MAX_PACK_TOTAL_BYTES
    }
}

/// An optional, server-initiated configuration exchange for current Java clients.
pub struct JavaConfigurationExtension {
    pub channel: &'static str,
    pub answer: fn(&[u8]) -> Option<Vec<u8>>,
    /// Disconnect message when a successful exchange is required before play.
    pub required: Option<&'static str>,
    /// Optional namespaced metadata for clients discovering this extension through status.
    pub status: Option<(&'static str, serde_json::Value)>,
}

/// How long a connection may stay silent before login finishes.
///
/// Once a player is in game, [`JavaClient::progress_player_packets`] keeps the
/// connection honest with keep-alives. Nothing plays that role beforehand, and
/// accepted sockets have no TCP keep-alive either, so a peer that stops talking
/// without closing would otherwise hold its descriptor for the lifetime of the
/// server. The timer covers silence rather than the whole handshake: it is reset
/// on every packet, so a slow but progressing login is never cut off.
const HANDSHAKE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Vanilla's interval. A client that hears nothing for 30 seconds disconnects, and
/// downloading and loading a server resource pack can take longer than that.
const CONFIG_KEEP_ALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

pub struct PendingConnection {
    pub id: u64,
    pub address: SocketAddr,
    pub server_address: String,
    pub version: AtomicCell<JavaMinecraftVersion>,
    pub connection_state: AtomicCell<ConnectionState>,
    pub close_token: CancellationToken,
    pub network_writer: TCPNetworkEncoder<BufWriter<JavaWriteHalf>>,
    pub network_reader: TCPNetworkDecoder<BufReader<JavaReadHalf>>,
    pub gameprofile: Option<GameProfile>,
    pub config: Option<PlayerConfig>,
    pub brand: Option<String>,
    pub packet_limiter: PacketRateLimiter,
    pub verify_token: Option<[u8; 4]>,
    pub session_key_exchange: Option<SessionKeyExchange>,
    pub vine_challenge: Option<[u8; 16]>,
    pub velocity_message_id: Option<i32>,
    /// Whether a login was started. Used to reject a second `SLoginStart`, which
    /// would otherwise replace an already authenticated profile.
    pub login_started: bool,
    /// Whether `CLoginSuccess` has been sent, mirroring vanilla's
    /// `State::PROTOCOL_SWITCHING`. Login acknowledgement is only valid after it.
    pub login_success_sent: bool,
    pub(super) pending_pack: Option<uuid::Uuid>,
    pack_transfer: PackTransferState,
    pub(super) waiting_for_extension: bool,
    extension_answered: bool,
    pub(super) logical_shapes: bool,
    pub(super) logical_shape_runs: bool,
    pub(super) extension_flags: u32,
    /// The verified stream keys, switched on once the client answers `CApplyOptions`.
    pub pending_stream_keys: Option<StreamKeys>,
    /// Compression announced to the client, switched on at login acknowledgement.
    pub requested_compression: Option<CompressionInfo>,
    /// Whether the known packs exchange was started. It runs once, like a vanilla config task.
    pub known_packs_started: bool,
    /// Whether `CKnownPacks` was sent and its answer is still awaited.
    pub awaiting_known_packs: bool,
    /// Whether `CFinishConfig` was sent. `SAcknowledgeFinishConfig` is only valid after it.
    pub finish_config_sent: bool,
    /// For the connection packet events.
    server: Weak<Server>,
}

impl PendingConnection {
    #[must_use]
    pub fn new(
        tcp_stream: TcpStream,
        address: SocketAddr,
        id: u64,
        packet_limiter: PacketRateLimiter,
        server: Weak<Server>,
    ) -> Self {
        let (read, write) = tcp_stream.into_split();
        Self::from_transport(
            Box::new(read),
            Box::new(write),
            address,
            id,
            packet_limiter,
            server,
        )
    }

    /// A connection over any byte stream, such as the in-memory pipe of an integrated server.
    #[must_use]
    pub fn from_transport(
        read: JavaReadHalf,
        write: JavaWriteHalf,
        address: SocketAddr,
        id: u64,
        packet_limiter: PacketRateLimiter,
        server: Weak<Server>,
    ) -> Self {
        Self {
            id,
            address,
            server_address: String::new(),
            version: AtomicCell::new(CURRENT_MC_VERSION),
            connection_state: AtomicCell::new(ConnectionState::HandShake),
            close_token: CancellationToken::new(),
            network_writer: TCPNetworkEncoder::new(BufWriter::new(write)),
            network_reader: TCPNetworkDecoder::new(BufReader::new(read)),
            gameprofile: None,
            config: None,
            brand: None,
            packet_limiter,
            login_started: false,
            login_success_sent: false,
            pending_pack: None,
            pack_transfer: PackTransferState::default(),
            waiting_for_extension: false,
            extension_answered: false,
            logical_shapes: false,
            logical_shape_runs: false,
            extension_flags: 0,
            known_packs_started: false,
            awaiting_known_packs: false,
            finish_config_sent: false,
            pending_stream_keys: None,
            requested_compression: None,
            verify_token: None,
            session_key_exchange: None,
            vine_challenge: None,
            velocity_message_id: None,
            server,
        }
    }

    pub fn close(&self) {
        self.close_token.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.close_token.is_cancelled()
    }

    pub async fn await_close_interrupt(&self) {
        self.close_token.cancelled().await;
    }

    pub async fn set_encryption(&mut self, keys: &StreamKeys) -> Result<(), EncryptionError> {
        // Drain all unencrypted outgoing bytes before switching the wire cipher.
        // A failed flush is fatal; the client must not see mixed wire modes.
        self.network_writer
            .flush()
            .await
            .map_err(|err| EncryptionError::UnencryptedFlushFailed(err.to_string()))?;
        self.network_writer
            .set_encryption(&keys.outbound_key, &keys.outbound_iv)
            .map_err(|_| EncryptionError::AlreadyEncrypted)?;
        self.network_reader
            .set_encryption(&keys.inbound_key, &keys.inbound_iv)
            .map_err(|_| EncryptionError::AlreadyEncrypted)?;
        Ok(())
    }

    pub fn set_compression(&mut self, compression: &CompressionInfo) {
        if compression.level > 9 {
            error!("Invalid compression level! Clients will not be able to read this!");
        }

        self.network_reader
            .set_compression(compression.threshold as usize);

        self.network_writer
            .set_compression((compression.threshold as usize, compression.level));
    }

    pub async fn get_packet(&mut self) -> Option<RawPacket> {
        let remaining = self.pack_transfer.packet_budget(Instant::now());
        if remaining.is_zero() {
            self.close();
            return None;
        }
        let close_token = self.close_token.clone();
        // Clients below 26.4 go through the packet events, which can't rewrite this one.
        let keep_alive = self.connection_state.load() == ConnectionState::Config
            && self.version.load() == CURRENT_MC_VERSION;
        let mut keep_alive_at = tokio::time::Instant::now() + CONFIG_KEEP_ALIVE_INTERVAL;
        let mut keep_alive_id = 0;
        let packet_result = {
            let idle = tokio::time::sleep(remaining);
            // Pinned, because dropping a half-read packet would lose its bytes.
            let read = self.network_reader.get_raw_packet();
            tokio::pin!(idle, read);
            loop {
                tokio::select! {
                    () = close_token.cancelled() => {
                        debug!("Canceling pending connection packet processing");
                        return None;
                    },
                    res = &mut read => break res,
                    () = &mut idle => {
                        debug!(
                            "Pending connection {} exceeded its login packet deadline",
                            self.id
                        );
                        return None;
                    },
                    () = tokio::time::sleep_until(keep_alive_at), if keep_alive => {
                        keep_alive_at += CONFIG_KEEP_ALIVE_INTERVAL;
                        keep_alive_id += 1;
                        let mut packet = Vec::new();
                        if JavaClient::write_packet_for_version(
                            &CConfigKeepAlive::new(keep_alive_id),
                            CURRENT_MC_VERSION,
                            &mut packet,
                        )
                        .is_err()
                            || self.network_writer.write_packet(packet.into()).await.is_err()
                            || self.network_writer.flush().await.is_err()
                        {
                            debug!("Failed to send a keep-alive to pending client {}", self.id);
                            return None;
                        }
                    },
                }
            }
        };

        match packet_result {
            Ok(packet) => Some(packet),
            Err(err) => {
                if !matches!(err, PacketDecodeError::ConnectionClosed) {
                    debug!("Failed to decode packet from client {}: {}", self.id, err);
                    let text = format!("Error while reading incoming packet {err}");
                    self.kick(TextComponent::text(text)).await;
                }
                None
            }
        }
    }

    /// Server for the connection packet events, only for clients below 26.3 after handshake.
    fn translating_server(&self) -> Option<Arc<Server>> {
        if self.version.load() == CURRENT_MC_VERSION
            || self.connection_state.load() == ConnectionState::HandShake
        {
            return None;
        }
        self.server.upgrade()
    }

    /// Clients before 26.4 log in with RSA and a verify token instead of the key exchange.
    pub(super) fn uses_rsa_login(&self) -> bool {
        self.version.load() < JavaMinecraftVersion::V_26_4
    }

    /// The layout of the encryption request and response. The current packets have no field for
    /// the RSA verify token, so an RSA login uses 26.3's.
    pub(super) fn encryption_layout(&self) -> JavaMinecraftVersion {
        if self.uses_rsa_login() {
            JavaMinecraftVersion::V_26_3
        } else {
            CURRENT_MC_VERSION
        }
    }

    /// Encoded as `CURRENT_MC_VERSION`. `JavaConnectionPacketSentEvent` can rewrite it.
    pub async fn send_packet_now<P: ClientPacket>(&mut self, packet: &P) {
        self.send_packet_now_as(packet, CURRENT_MC_VERSION).await;
    }

    /// [`Self::send_packet_now`] with the packet encoded as `layout`.
    pub(super) async fn send_packet_now_as<P: ClientPacket>(
        &mut self,
        packet: &P,
        layout: JavaMinecraftVersion,
    ) {
        let mut packet_buf = Vec::new();
        if let Err(err) = JavaClient::write_packet_for_version(packet, layout, &mut packet_buf) {
            error!("Failed to write packet: {err:?}");
            return;
        }
        self.send_packet_bytes_now(Bytes::from(packet_buf)).await;
    }

    /// Sends a pre-encoded 26.3 packet buffer. `JavaConnectionPacketSentEvent` can rewrite it.
    pub async fn send_packet_bytes_now(&mut self, packet_data: Bytes) {
        let (payload, extras) = self.translate_outgoing(packet_data).await;
        if let Some(payload) = payload
            && let Err(err) = self.network_writer.write_packet(payload).await
        {
            warn!("Failed to send packet to client {}: {}", self.id, err);
            self.close();
            return;
        }
        for extra in extras {
            if let Err(err) = self.network_writer.write_packet(extra).await {
                warn!("Failed to send extra packet to client {}: {}", self.id, err);
                self.close();
                return;
            }
        }
        if let Err(err) = self.network_writer.flush().await {
            warn!("Failed to flush packet for client {}: {}", self.id, err);
            self.close();
        }
    }

    fn frame_raw_packet(packet_id: i32, payload: &[u8]) -> Option<Bytes> {
        let mut framed = Vec::with_capacity(5 + payload.len());
        framed.write_var_int(&VarInt(packet_id)).ok()?;
        framed.extend_from_slice(payload);
        Some(framed.into())
    }

    /// `JavaConnectionPacketSentEvent` with the 26.3 packet. `(None, extras)` when cancelled.
    async fn translate_outgoing(&self, packet_data: Bytes) -> (Option<Bytes>, Vec<Bytes>) {
        let Some(server) = self.translating_server() else {
            return (Some(packet_data), Vec::new());
        };
        if !server
            .plugin_manager
            .has_handlers::<JavaConnectionPacketSentEvent>()
        {
            return (Some(packet_data), Vec::new());
        }

        let mut reader = &packet_data[..];
        let Ok(packet_id) = reader.get_var_int() else {
            return (Some(packet_data), Vec::new());
        };
        let payload = packet_data.slice(packet_data.len() - reader.len()..);
        let mut event = JavaConnectionPacketSentEvent::new(
            self.id,
            self.version.load(),
            self.connection_state.load(),
            packet_id.0,
            payload,
        );
        event = server.plugin_manager.fire(&server, event).await;
        let extras = event
            .extra_packets
            .iter()
            .filter_map(|(id, payload)| Self::frame_raw_packet(*id, payload))
            .collect();
        if event.cancelled {
            return (None, extras);
        }

        (
            Self::frame_raw_packet(event.packet_id, &event.payload),
            extras,
        )
    }

    /// `JavaConnectionPacketReceivedEvent` with the client's packet; handlers rewrite it to 26.3.
    /// `None` when cancelled.
    async fn translate_incoming(&self, packet: &RawPacket) -> Option<RawPacket> {
        let unchanged = || RawPacket {
            id: packet.id,
            payload: packet.payload.clone(),
        };
        let Some(server) = self.translating_server() else {
            return Some(unchanged());
        };
        if !server
            .plugin_manager
            .has_handlers::<JavaConnectionPacketReceivedEvent>()
        {
            return Some(unchanged());
        }

        let mut event = JavaConnectionPacketReceivedEvent::new(
            self.id,
            self.version.load(),
            self.connection_state.load(),
            packet.id,
            packet.payload.clone(),
        );
        event = server.plugin_manager.fire(&server, event).await;
        (!event.cancelled).then(|| RawPacket {
            id: event.packet_id,
            payload: event.payload,
        })
    }

    pub async fn kick(&mut self, reason: TextComponent) {
        match self.connection_state.load() {
            ConnectionState::Login => {
                self.send_packet_now(&CLoginDisconnect::new(
                    serde_json::to_string(&reason.0).unwrap_or_else(|_| String::new()),
                ))
                .await;
            }
            ConnectionState::Config => {
                self.send_packet_now(&CConfigDisconnect::new(&reason.get_text()))
                    .await;
            }
            ConnectionState::Play => {
                self.send_packet_now(&CPlayDisconnect::new(&reason)).await;
            }
            _ => {}
        }
        debug!("Closing connection for {}", self.id);
        self.close();
    }

    async fn read_haproxy_header(&mut self) -> bool {
        let Some(reader) = self.network_reader.reader_mut() else {
            return false;
        };
        let close_token = self.close_token.clone();
        let result = tokio::select! {
            () = close_token.cancelled() => {
                debug!("Canceling pending connection HAProxy header read");
                return false;
            },
            () = tokio::time::sleep(HANDSHAKE_IDLE_TIMEOUT) => {
                debug!(
                    "Client {} sent no HAProxy header for {}s, dropping it",
                    self.id,
                    HANDSHAKE_IDLE_TIMEOUT.as_secs()
                );
                return false;
            },
            res = crate::net::proxy::haproxy::read_header(reader) => res,
        };

        match result {
            Ok(Some(address)) => {
                debug!("Updated address from HAProxy header for client {}", self.id);
                self.address = address;
                true
            }
            Ok(None) => true,
            Err(err) => {
                debug!(
                    "Failed to read HAProxy header from client {}: {}",
                    self.id, err
                );
                false
            }
        }
    }

    pub async fn handle_login_sequence(&mut self, server: &Arc<Server>) -> PacketHandlerResult {
        if server.advanced_config.networking.proxy.enabled
            && server.advanced_config.networking.proxy.haproxy.enabled
            && !self.read_haproxy_header().await
        {
            return PacketHandlerResult::Stop;
        }

        while let Some(packet) = self.get_packet().await {
            if !self.packet_limiter.check_packet() {
                warn!(
                    "Pending client {} exceeded packet rate limit (rate: {}/s)",
                    self.id,
                    self.packet_limiter.max_rate()
                );
                self.kick(TextComponent::text(
                    server
                        .advanced_config
                        .networking
                        .java
                        .packet_limiter
                        .kick_message
                        .clone(),
                ))
                .await;
                return PacketHandlerResult::Stop;
            }

            match self.handle_packet(server, &packet).await {
                Ok(result) => {
                    if let Some(result) = result {
                        return result;
                    }
                }
                Err(error) => {
                    let text = format!("Error while reading incoming packet {error}");
                    debug!(
                        "Failed to read incoming packet with id {}: {}",
                        packet.id, error
                    );
                    self.kick(TextComponent::text(text)).await;
                }
            }
        }
        PacketHandlerResult::Stop
    }

    pub async fn handle_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        let Some(packet) = self.translate_incoming(packet).await else {
            return Ok(None);
        };
        let packet = &packet;
        match self.connection_state.load() {
            ConnectionState::HandShake => self.handle_handshake_packet(server, packet).await,
            ConnectionState::Status => self.handle_status_packet(server, packet).await,
            ConnectionState::Login | ConnectionState::Transfer => {
                self.handle_login_packet(server, packet).await
            }
            ConnectionState::Config => self.handle_config_packet(server, packet).await,
            ConnectionState::Play => Ok(None),
        }
    }

    async fn handle_handshake_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        debug!("Handling handshake group");
        let mut payload = &packet.payload[..];
        match packet.id {
            0 => {
                self.handle_handshake(
                    server,
                    pumpkin_protocol::java::server::handshake::SHandShake::read(
                        &mut payload,
                        &CURRENT_MC_VERSION,
                    )?,
                )
                .await;
                Ok(None)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle packet id {} in Handshake State",
                packet.id
            ))),
        }
    }

    async fn handle_status_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        debug!("Handling status group");
        let mut payload = &packet.payload[..];
        let version = CURRENT_MC_VERSION;

        match packet.id {
            id if id == pumpkin_protocol::java::server::status::SStatusRequest::to_id(version) => {
                self.handle_status_request(server).await;
                Ok(None)
            }
            id if id
                == pumpkin_protocol::java::server::status::SStatusPingRequest::to_id(version) =>
            {
                self.handle_ping_request(
                    pumpkin_protocol::java::server::status::SStatusPingRequest::read(
                        &mut payload,
                        &version,
                    )?,
                )
                .await;
                Ok(None)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle java client packet id {} in Status State",
                packet.id
            ))),
        }
    }

    async fn handle_login_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        debug!("Handling login group");
        let mut payload = &packet.payload[..];
        let version = CURRENT_MC_VERSION;

        match packet.id {
            id if id == pumpkin_protocol::java::server::login::SLoginStart::to_id(version) => {
                Ok(self
                    .handle_login_start(
                        server,
                        pumpkin_protocol::java::server::login::SLoginStart::read(
                            &mut payload,
                            &version,
                        )?,
                    )
                    .await)
            }
            id if id
                == pumpkin_protocol::java::server::login::SEncryptionResponse::to_id(version) =>
            {
                Ok(self
                    .handle_encryption_response(
                        server,
                        pumpkin_protocol::java::server::login::SEncryptionResponse::read(
                            &mut payload,
                            &self.encryption_layout(),
                        )?,
                    )
                    .await)
            }
            id if id
                == pumpkin_protocol::java::server::login::SLoginPluginResponse::to_id(version) =>
            {
                Ok(self
                    .handle_plugin_response(
                        server,
                        pumpkin_protocol::java::server::login::SLoginPluginResponse::read(
                            &mut payload,
                            &version,
                        )?,
                    )
                    .await)
            }
            id if id
                == pumpkin_protocol::java::server::login::SLoginCookieResponse::to_id(version) =>
            {
                self.handle_login_cookie_response(
                    &pumpkin_protocol::java::server::login::SLoginCookieResponse::read(
                        &mut payload,
                        &version,
                    )?,
                );
                Ok(None)
            }
            id if id == pumpkin_protocol::java::server::login::SOptionsApplied::to_id(version) => {
                Ok(self.handle_options_applied(server).await)
            }
            id if id
                == pumpkin_protocol::java::server::login::SLoginAcknowledged::to_id(version) =>
            {
                Ok(self.handle_login_acknowledged(server).await)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle packet id {} in Login State",
                packet.id
            ))),
        }
    }

    pub(super) fn missing_extension_reason(&self, server: &Server) -> Option<&'static str> {
        if self.extension_answered && !self.waiting_for_extension {
            None
        } else {
            server
                .java_configuration_extension
                .get()
                .and_then(|extension| extension.required)
        }
    }

    #[expect(clippy::too_many_lines)]
    async fn handle_config_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        const STREAM_COMPRESSION: u32 = 2048;
        debug!("Handling config group");
        let mut payload = &packet.payload[..];
        let version = CURRENT_MC_VERSION;

        match packet.id {
            id if id == SClientInformationConfig::to_id(version) => {
                self.handle_client_information_config(SClientInformationConfig::read(
                    &mut payload,
                    &version,
                )?)
                .await;
                Ok(None)
            }
            id if id == SPluginMessage::to_id(version) => {
                let message = SPluginMessage::read(&mut payload, &version)?;
                let extension = server.java_configuration_extension.get();
                if let Some(transfer) = server.java_configuration_pack_transfer.get()
                    && message.channel == transfer.channel
                {
                    if !self.waiting_for_extension
                        && self.pack_transfer.has_consent(
                            self.pending_pack.is_some(),
                            self.extension_flags,
                            transfer.capability,
                        )
                    {
                        if !self
                            .pack_transfer
                            .request_allowed(message.data.len(), Instant::now())
                        {
                            self.kick(TextComponent::text(
                                "Game resource pack request exceeded the allowed limits",
                            ))
                            .await;
                            return Ok(Some(PacketHandlerResult::Stop));
                        }
                        if !self.serve_configuration_pack(transfer, message.data).await {
                            return Ok(Some(PacketHandlerResult::Stop));
                        }
                    }
                } else if self.waiting_for_extension
                    && let Some(extension) = extension
                    && message.channel == extension.channel
                {
                    if let Some(answer) = (extension.answer)(message.data) {
                        (self.logical_shapes, self.logical_shape_runs) =
                            super::logical_shapes::negotiated(extension.channel, &answer);
                        if extension.channel == "moddedmc:negotiate"
                            && let [0, 1, a, b, c, d, ..] = answer.as_slice()
                        {
                            self.extension_flags = u32::from_be_bytes([*a, *b, *c, *d]);
                        }
                        self.send_packet_now(&CPluginMessage::new(extension.channel, &answer))
                            .await;
                        self.extension_answered = true;
                    }
                } else {
                    self.handle_plugin_message(message).await;
                }
                Ok(None)
            }
            id if id == SAcknowledgeFinishConfig::to_id(version) => {
                if let Some(reason) = self.missing_extension_reason(server) {
                    self.kick(TextComponent::text(reason)).await;
                    return Ok(Some(PacketHandlerResult::Stop));
                }
                if !self.finish_config_sent {
                    return Err(ReadingError::Message(
                        "Unexpected finish configuration acknowledgement".into(),
                    ));
                }
                if self.pending_pack.is_some()
                    && server.advanced_config.resource_pack.java.force
                    && server
                        .java_configuration_pack_transfer
                        .get()
                        .is_some_and(|transfer| {
                            PackTransferState::negotiated(self.extension_flags, transfer.capability)
                        })
                {
                    self.kick(TextComponent::text(
                        "Required resource pack has not finished loading",
                    ))
                    .await;
                    return Ok(Some(PacketHandlerResult::Stop));
                }
                let Some(profile) = self.gameprofile.clone() else {
                    return Ok(Some(PacketHandlerResult::Stop));
                };
                let config = self.config.clone().unwrap_or_default();
                if self.extension_flags & STREAM_COMPRESSION != 0 {
                    self.network_writer.enable_stream_compression(6);
                }
                self.connection_state.store(ConnectionState::Play);
                if let Some(reason) = can_not_join(&profile, &self.address, server).await {
                    self.kick(reason).await;
                    Ok(Some(PacketHandlerResult::Stop))
                } else {
                    Ok(Some(PacketHandlerResult::ReadyToPlay(profile, config)))
                }
            }
            id if id == SKnownPacks::to_id(version) => {
                if !std::mem::take(&mut self.awaiting_known_packs) {
                    return Err(ReadingError::Message(
                        "Unexpected known packs response".into(),
                    ));
                }
                let version_str = CURRENT_MC_VERSION.to_string();
                let knows_vanilla_core = SKnownPacks::read(&mut payload, &version).is_ok_and(|p| {
                    p.known_packs.iter().any(|pack| {
                        pack.namespace == "minecraft"
                            && pack.id == "core"
                            && pack.version == version_str
                    })
                });
                self.handle_known_packs(server, knows_vanilla_core).await;
                Ok(None)
            }
            id if id == SKeepAlive::to_id(version) => {
                let _keep_alive = SKeepAlive::read(&mut payload, &version)?;
                Ok(None)
            }
            id if id == SConfigResourcePack::to_id(version) => {
                self.handle_resource_pack_response(
                    server,
                    SConfigResourcePack::read(&mut payload, &version)?,
                )
                .await;
                Ok(None)
            }
            id if id == SConfigCookieResponse::to_id(version) => {
                self.handle_config_cookie_response(&SConfigCookieResponse::read(
                    &mut payload,
                    &version,
                )?);
                Ok(None)
            }
            id if id == SConfigPong::to_id(version) => {
                let pong = SConfigPong::read(&mut payload, &version)?;
                if pong.id == CONFIGURATION_EXTENSION_PING && self.waiting_for_extension {
                    self.waiting_for_extension = false;
                    if let Some(reason) = self.missing_extension_reason(server) {
                        self.kick(TextComponent::text(reason)).await;
                        return Ok(Some(PacketHandlerResult::Stop));
                    }
                    self.offer_initial_resource_pack(server).await;
                }
                Ok(None)
            }
            id if id == SAcceptCodeOfConduct::to_id(version) => {
                let _accept = SAcceptCodeOfConduct::read(&mut payload, &version)?;
                Ok(None)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle packet id {} in Config State",
                packet.id
            ))),
        }
    }

    pub async fn handle_client_information_config(
        &mut self,
        client_information: SClientInformationConfig<'_>,
    ) {
        debug!("Handling client settings");
        if let (Ok(main_hand), Ok(chat_mode)) = (
            Hand::try_from(client_information.main_hand.0),
            ChatMode::try_from(client_information.chat_mode.0),
        ) {
            self.config = Some(PlayerConfig {
                locale: client_information.locale.to_string(),
                view_distance: NonZero::new(client_information.view_distance as u8)
                    .unwrap_or(NonZero::<u8>::MIN),
                chat_mode,
                chat_colors: client_information.chat_colors,
                skin_parts: client_information.skin_parts,
                main_hand,
                text_filtering: client_information.text_filtering,
                server_listing: client_information.server_listing,
            });
        } else {
            self.kick(TextComponent::text("Invalid hand or chat type"))
                .await;
        }
    }

    pub async fn handle_plugin_message(&mut self, plugin_message: SPluginMessage<'_>) {
        debug!("Handling plugin message");
        if plugin_message.channel.starts_with(BRAND_CHANNEL_PREFIX) {
            debug!("Got a client brand");
            let mut brand_slice = plugin_message.data;
            match brand_slice.get_str_bounded_borrowed(256) {
                Ok(brand) => self.brand = Some(brand.to_string()),
                Err(e) => self.kick(TextComponent::text(e.to_string())).await,
            }
        }
    }

    pub(super) fn reset_configuration_pack_transfer(&mut self) {
        self.pack_transfer = PackTransferState::default();
    }

    async fn serve_configuration_pack(
        &mut self,
        transfer: &JavaConfigurationPackTransfer,
        bytes: &[u8],
    ) -> bool {
        self.pack_transfer.requests += 1;
        let closed = self.close_token.clone();
        let response = (transfer.respond)(bytes.to_vec());
        let mut last_content = Instant::now();
        let stage = self.pack_transfer.stage_budget(last_content, last_content);
        let prepare = tokio::select! {
            () = closed.cancelled() => return false,
            result = tokio::time::timeout(stage, response) => result,
        };
        let (object, frames) = match prepare {
            Ok(Some(frames)) => frames,
            Ok(None) => {
                self.kick(TextComponent::text("Invalid game resource pack request"))
                    .await;
                return false;
            }
            Err(_) => {
                self.close();
                return false;
            }
        };
        // Frames and request IDs can be replayed for legitimate repairs. Only a
        // previously unseen content object earns disk time; the absolute cap never moves.
        let first_delivery = self.pack_transfer.first_delivery(&object);
        let mut served_content = false;
        for frame in frames {
            let length = frame.data.len();
            let stage = self
                .pack_transfer
                .stage_budget(Instant::now(), last_content);
            if stage.is_zero()
                || length == 0
                || length > MAX_PACK_REPLY_BYTES
                || frame.content_bytes > length
                || self.pack_transfer.bytes + length as u64 > MAX_PACK_TOTAL_BYTES
            {
                self.close();
                return false;
            }
            self.pack_transfer.bytes += length as u64;
            let packet = CPluginMessage::new(transfer.channel, &frame.data);
            let sent = tokio::select! {
                () = closed.cancelled() => return false,
                result = tokio::time::timeout(stage, self.send_packet_now(&packet)) => result,
            };
            if sent.is_err() || self.is_closed() {
                // A timeout may interrupt a packet; never append another to a partial write.
                self.close();
                return false;
            }
            if frame.content_bytes > 0 {
                last_content = Instant::now();
                if first_delivery {
                    self.pack_transfer
                        .sent_content(frame.content_bytes, last_content);
                    served_content = true;
                }
            }
        }
        if served_content {
            self.pack_transfer.delivered.insert(object);
        }
        true
    }

    pub async fn handle_resource_pack_response(
        &mut self,
        server: &Server,
        packet: SConfigResourcePack,
    ) {
        use pumpkin_protocol::java::server::config::ResourcePackResponseResult;

        if self.pending_pack != Some(packet.uuid) {
            return;
        }
        let status = packet.response_result();
        if matches!(status, ResourcePackResponseResult::Accepted) {
            if server
                .java_configuration_pack_transfer
                .get()
                .is_some_and(|transfer| {
                    PackTransferState::negotiated(self.extension_flags, transfer.capability)
                })
            {
                // A duplicate Accepted cannot prolong a slow configuration session.
                self.pack_transfer.accepted(Instant::now());
            }
            return;
        }
        if matches!(status, ResourcePackResponseResult::Downloaded) {
            if server
                .java_configuration_pack_transfer
                .get()
                .is_some_and(|transfer| {
                    PackTransferState::negotiated(self.extension_flags, transfer.capability)
                })
            {
                self.pack_transfer.downloaded(Instant::now());
            }
            return;
        }

        if matches!(status, ResourcePackResponseResult::DownloadSuccess)
            && server
                .java_configuration_pack_transfer
                .get()
                .is_some_and(|transfer| {
                    PackTransferState::negotiated(self.extension_flags, transfer.capability)
                })
        {
            debug!(
                connection = self.id,
                requests = self.pack_transfer.requests,
                payload_bytes = self.pack_transfer.bytes,
                "Configuration game pack loaded"
            );
        }
        self.pending_pack = None;
        self.reset_configuration_pack_transfer();
        if matches!(status, ResourcePackResponseResult::DownloadSuccess)
            || !server.advanced_config.resource_pack.java.force
        {
            self.start_known_packs(server).await;
        } else {
            let reason = server
                .java_configuration_pack_transfer
                .get()
                .filter(|transfer| {
                    !PackTransferState::negotiated(self.extension_flags, transfer.capability)
                        && matches!(
                            status,
                            ResourcePackResponseResult::DownloadFail
                                | ResourcePackResponseResult::InvalidUrl
                        )
                })
                .map_or("Required resource pack failed to load", |transfer| {
                    transfer.legacy_failure
                });
            self.kick(TextComponent::text(reason)).await;
        }
    }

    pub fn handle_config_cookie_response(&self, packet: &SConfigCookieResponse<'_>) {
        debug!(
            "Received cookie_response[config]: key: \"{}\", payload_length: \"{:?}\"",
            packet.key,
            packet.payload.as_ref().map(|p| p.len())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn configuring_clients_are_kept_alive_while_they_load_the_pack() {
        let (server_side, client_side) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(server_side);
        let mut pending = PendingConnection::from_transport(
            Box::new(read),
            Box::new(write),
            ([127, 0, 0, 1], 0).into(),
            1,
            PacketRateLimiter::new(false, 1.0, 1.0),
            Weak::new(),
        );
        pending.connection_state.store(ConnectionState::Config);
        let started = tokio::time::Instant::now();
        let server = tokio::spawn(async move { pending.get_packet().await });

        let mut client = TCPNetworkDecoder::new(BufReader::new(client_side));
        let packet = client.get_raw_packet().await.unwrap();
        assert_eq!(packet.id, CConfigKeepAlive::to_id(CURRENT_MC_VERSION));
        assert_eq!(started.elapsed(), CONFIG_KEEP_ALIVE_INTERVAL);
        // A client that never answers is still dropped.
        assert!(server.await.unwrap().is_none());
        assert_eq!(started.elapsed(), HANDSHAKE_IDLE_TIMEOUT);
    }
}

#[cfg(test)]
mod config_pack_tests {
    use super::{
        Instant, MAX_PACK_REQUESTS, MAX_PACK_TOTAL_BYTES, PACK_APPLY_LIFETIME,
        PACK_TRANSFER_LIFETIME, PackTransferState,
    };

    #[test]
    fn active_consented_pack_and_negotiated_capability_are_required() {
        let now = Instant::now();
        let mut state = PackTransferState::default();
        let capability = 0x20;
        assert!(!state.has_consent(true, capability, capability));
        assert!(!state.request_allowed(37, now));
        state.accepted(now);
        assert!(!state.has_consent(false, capability, capability));
        assert!(!state.has_consent(true, 0, capability));
        assert!(!state.has_consent(true, 0, 0));
        assert!(state.has_consent(true, capability, capability));
        assert!(!state.request_allowed(129, now));
        assert!(state.request_allowed(37, now));
        assert!(!state.request_allowed(37, now + PACK_TRANSFER_LIFETIME));
        state.requests = MAX_PACK_REQUESTS;
        assert!(!state.request_allowed(37, now));
        state.requests = 0;
        state.bytes = MAX_PACK_TOTAL_BYTES;
        assert!(!state.request_allowed(37, now));
    }

    #[test]
    fn slow_home_upload_only_renews_on_content_and_never_renews_the_absolute_limit() {
        use std::time::Duration;
        let start = Instant::now();
        let mut state = PackTransferState::default();
        state.accepted(start);
        let mut silent = PackTransferState::default();
        silent.accepted(start);
        assert_eq!(silent.stage_budget(start, start), Duration::from_secs(18));
        // A fully warm client can spend longer than an active network stall on disk.
        assert_eq!(
            silent.packet_budget(start + Duration::from_secs(45)),
            Duration::from_secs(45)
        );
        assert_eq!(
            silent.stage_budget(start + Duration::from_secs(19), start),
            Duration::from_secs(1)
        );
        assert!(
            silent
                .stage_budget(start + Duration::from_secs(20), start)
                .is_zero()
        );
        for second in 1..=1200 {
            let now = start + Duration::from_secs(second);
            state.sent_content(64 * 1024, now); // monotonic progress on a slow link
            state.accepted(now);
            silent.accepted(now);
            silent.sent_content(0, now); // no extension from framing, misses, or zero-length objects
            if second == 180 {
                assert!(state.request_allowed(37, now)); // > old 120s
                assert!(!silent.request_allowed(37, now));
            }
        }
        assert!(!state.request_allowed(37, start + PACK_TRANSFER_LIFETIME));
        assert_eq!(
            silent.read_deadline(),
            Some(start + super::PACK_CLIENT_VERIFY_GRACE)
        );
        silent.sent_content(8, start + Duration::from_secs(1199));
        assert_eq!(
            silent.read_deadline(),
            Some(start + super::PACK_CLIENT_VERIFY_GRACE)
        );
    }

    #[test]
    fn distinct_content_grants_bounded_disk_time_not_more_network_wait() {
        use std::time::Duration;

        let now = Instant::now();
        let mut state = PackTransferState::default();
        state.accepted(now);
        let payload = now + Duration::from_secs(1);
        let distinct = [7; 32];
        assert!(state.first_delivery(&distinct));
        state.sent_content(51, payload);
        state.delivered.insert(distinct);
        let after_work = payload + Duration::from_secs(110);
        assert!(state.request_allowed(37, after_work));
        assert!(!state.first_delivery(&distinct));
        state.accepted(after_work);
        state.sent_content(0, after_work);
        assert_eq!(
            state.read_deadline(),
            Some(payload + super::PACK_CLIENT_ASSEMBLY_GRACE)
        );
        assert!(state.stage_budget(after_work, payload).is_zero());
        assert!(
            state
                .packet_budget(payload + super::PACK_CLIENT_ASSEMBLY_GRACE)
                .is_zero()
        );
    }

    #[test]
    fn download_completion_releases_the_fetch_deadline_without_reopening_consent() {
        let now = Instant::now();
        let mut state = PackTransferState::default();
        let capability = 0x300;
        assert!(!PackTransferState::negotiated(0x100, capability));
        state.accepted(now);
        for i in 1..1200 {
            state.sent_content(64, now + std::time::Duration::from_secs(i));
        }
        assert!(state.request_allowed(
            37,
            now + PACK_TRANSFER_LIFETIME - std::time::Duration::from_secs(1)
        ));
        let original = state.deadline();
        state.accepted(now + std::time::Duration::from_secs(30));
        assert_eq!(
            original,
            state.deadline(),
            "duplicate acceptance cannot renew the deadline"
        );
        let downloaded = now + PACK_TRANSFER_LIFETIME - std::time::Duration::from_secs(1);
        state.downloaded(downloaded);
        let reload_deadline = state.read_deadline();
        assert_eq!(reload_deadline, Some(downloaded + PACK_APPLY_LIFETIME));
        state.downloaded(now + PACK_TRANSFER_LIFETIME);
        assert_eq!(state.read_deadline(), reload_deadline);
        state.accepted(now + PACK_TRANSFER_LIFETIME);
        assert_eq!(
            state.deadline(),
            None,
            "applying does not permit more object requests"
        );
        assert!(!state.has_consent(true, capability, capability));
        assert!(!state.request_allowed(37, now + PACK_TRANSFER_LIFETIME));
        let mut no_accept = PackTransferState::default();
        no_accept.downloaded(now);
        no_accept.accepted(now);
        assert!(!no_accept.has_consent(true, capability, capability));
    }
}
