//! Tick-thread enqueue is non-blocking; socket write/flush is a dedicated task.
//! Vanilla `suspendFlushing` / `resumeFlushing` write a game tick without flushing,
//! then `Connection.flushChannel` once so `CBlockEvent` and entity motion share a tick.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
};
use std::time::Duration;

use bytes::Bytes;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::{
    MAX_PACKET_SIZE, PacketEncodeError,
    java::{
        client::play::CChunkBatchEnd,
        packet_encoder::{TCPNetworkEncoder, serialize_packet},
    },
};
use tokio::io::AsyncWrite;
use tokio::sync::{
    mpsc::{UnboundedReceiver, error::TryRecvError},
    oneshot,
};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::net::{MAX_PENDING_BYTES, decrement_pending_bytes};

/// Max wait for the disconnect flush (`kick_explicit`, writer drain on close).
pub const DISCONNECT_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Fallback for bytes written while suspended when the hold ends without a `Flush`
const TICK_FLUSH_INTERVAL: Duration = Duration::from_millis(50);
const MAX_FRAME_BATCH_DATA_SIZE: usize = MAX_PACKET_SIZE as usize;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlushRequest {
    None,
    /// `send_packet_now` / `try_enqueue`. Vanilla `send(..., flush)` is false while suspended.
    IfNotSuspended,
    /// `Connection.flushChannel`. Always, including while still suspended.
    Always,
}

impl FlushRequest {
    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Always, _) | (_, Self::Always) => Self::Always,
            (Self::IfNotSuspended, _) | (_, Self::IfNotSuspended) => Self::IfNotSuspended,
            (Self::None, Self::None) => Self::None,
        }
    }

    const fn should_flush(self, suspended: bool) -> bool {
        match self {
            Self::Always => true,
            Self::IfNotSuspended => !suspended,
            Self::None => false,
        }
    }
}

/// Each completion gets `true` once the packet is written, or `false` at once when a
/// [`Transform`] dropped it (a cancelled `PacketSentEvent`).
pub enum Completion {
    /// After `write_frame` into the `BufWriter`.
    Framed(oneshot::Sender<bool>),
    /// After the TCP flush. Disconnect: `close()` follows, so the flush must be done.
    /// Flushes also while suspended, else a kick awaited inside the tick waits on its own barrier.
    Flushed(oneshot::Sender<bool>),
}

/// What a [`Transform`] decided for its packet.
pub struct Transformed {
    /// The packet to send; `None` drops it.
    pub packet: Option<Bytes>,
    /// Packets to send right after it, already in the client's format. Sent even
    /// when the packet itself is dropped.
    pub extras: Vec<Bytes>,
}

type TransformFuture = Pin<Box<dyn Future<Output = Transformed> + Send>>;

/// Rewrites a queued packet just before it is framed.
///
/// Built where the packet is queued and run here, on the writer task, so a
/// plugin call (`PacketSentEvent`) never blocks the code that queued the
/// packet. That code is often the tick, holding world locks.
pub type Transform = Box<dyn FnOnce(Bytes) -> TransformFuture + Send>;

pub(in crate::net) struct ChunkBatch {
    started: AtomicBool,
    dropped_chunks: AtomicU16,
    // A logical section snapshot follows its terrain packet on the same FIFO.
    keep_snapshots: AtomicBool,
}

impl ChunkBatch {
    pub(super) const fn new(started: bool) -> Self {
        Self {
            started: AtomicBool::new(started),
            dropped_chunks: AtomicU16::new(0),
            keep_snapshots: AtomicBool::new(false),
        }
    }

    pub(super) fn has_started(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }
}

pub(super) enum ChunkBatchPacket {
    Start(Arc<ChunkBatch>),
    /// Compact terrain packets can represent more than one chunk.
    Chunk(Arc<ChunkBatch>, u16),
    Snapshot(Arc<ChunkBatch>),
    End(Arc<ChunkBatch>, u16),
}

impl ChunkBatchPacket {
    pub(super) fn has_started(&self) -> bool {
        match self {
            Self::Start(batch)
            | Self::Chunk(batch, _)
            | Self::Snapshot(batch)
            | Self::End(batch, _) => batch.has_started(),
        }
    }

    fn prepare(&self, data: &mut Bytes) -> bool {
        match self {
            Self::Start(_) => true,
            Self::Chunk(batch, _) => {
                let started = batch.has_started();
                batch.keep_snapshots.store(started, Ordering::Relaxed);
                started
            }
            Self::Snapshot(batch) => batch.keep_snapshots.load(Ordering::Relaxed),
            Self::End(batch, queued) => {
                if !batch.has_started() {
                    return false;
                }
                let dropped = batch.dropped_chunks.load(Ordering::Relaxed);
                if dropped > 0 {
                    let end = CChunkBatchEnd::new(queued.saturating_sub(dropped));
                    let Ok(updated) = serialize_packet(&end, &CURRENT_MC_VERSION) else {
                        return false;
                    };
                    *data = updated;
                }
                true
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PacketGroup {
    Single,
    #[expect(
        dead_code,
        reason = "the fork frames plugin bundles before enqueueing them"
    )]
    Bundle {
        observed: bool,
    },
}

pub(super) enum OutgoingPacket {
    Data {
        data: Bytes,
        /// Bytes counted in `pending_bytes` when the packet was queued. Released
        /// once it is written or dropped, whatever size a `Transform` gives it.
        reserved: usize,
        group: PacketGroup,
        transform: Option<Transform>,
        completion: Option<Completion>,
        chunk_batch: Option<ChunkBatchPacket>,
    },
    /// End-of-tick barrier (`Connection.flushChannel`).
    Flush,
}

struct FramePacket {
    data: Bytes,
    reserved: usize,
    group: PacketGroup,
    transform: Option<Transform>,
    completion: Option<Completion>,
    chunk_batch: Option<ChunkBatchPacket>,
}

impl FramePacket {
    fn discard(self, ctx: &WriterCtx) {
        if let Some(ChunkBatchPacket::Chunk(batch, count)) = self.chunk_batch {
            batch.keep_snapshots.store(false, Ordering::Relaxed);
            batch.dropped_chunks.fetch_add(count, Ordering::Relaxed);
        }
        decrement_pending_bytes(&ctx.pending_bytes, self.reserved);
        complete_dropped(self.completion);
    }
}

impl OutgoingPacket {
    pub fn normal(data: Bytes) -> Self {
        Self::Data {
            reserved: data.len(),
            group: PacketGroup::Single,
            data,
            transform: None,
            completion: None,
            chunk_batch: None,
        }
    }

    pub fn high_priority(data: Bytes, completion: oneshot::Sender<bool>) -> Self {
        Self::Data {
            reserved: data.len(),
            group: PacketGroup::Single,
            data,
            transform: None,
            completion: Some(Completion::Framed(completion)),
            chunk_batch: None,
        }
    }

    pub fn flushed(data: Bytes, completion: oneshot::Sender<bool>) -> Self {
        Self::Data {
            reserved: data.len(),
            group: PacketGroup::Single,
            data,
            transform: None,
            completion: Some(Completion::Flushed(completion)),
            chunk_batch: None,
        }
    }

    /// Runs `transform` on the writer before the packet is framed.
    #[must_use]
    pub fn with_transform(mut self, transform: Option<Transform>) -> Self {
        if let Self::Data {
            transform: slot, ..
        } = &mut self
        {
            *slot = transform;
        }
        self
    }

    pub(super) fn with_chunk_batch(mut self, batch: ChunkBatchPacket) -> Self {
        if let Self::Data { chunk_batch, .. } = &mut self {
            *chunk_batch = Some(batch);
        }
        self
    }

    fn ingest(self, flush_request: &mut FlushRequest, packets: &mut VecDeque<FramePacket>) {
        match self {
            Self::Flush => *flush_request = flush_request.merge(FlushRequest::Always),
            Self::Data {
                data,
                reserved,
                group,
                transform,
                completion,
                chunk_batch,
            } => {
                *flush_request = flush_request.merge(FlushRequest::IfNotSuspended);
                packets.push_back(FramePacket {
                    data,
                    reserved,
                    group,
                    transform,
                    completion,
                    chunk_batch,
                });
            }
        }
    }
}

/// The writer's answer for a packet queued with a completion. `reentrant`: the
/// writer was already running a `Transform` when the packet was queued, so this is
/// that transform's handler sending to its own player. The writer only gets to the
/// packet after the handler returns, so it counts as written once queued.
pub async fn wait_for_write(
    reentrant: bool,
    completion: oneshot::Receiver<bool>,
) -> Result<bool, oneshot::error::RecvError> {
    if reentrant {
        return Ok(true);
    }
    completion.await
}

/// Written: `Framed` releases now, `Flushed` waits for the TCP flush.
fn complete(completion: Option<Completion>, on_flush: &mut Vec<oneshot::Sender<bool>>) {
    match completion {
        Some(Completion::Framed(completion)) => {
            let _ = completion.send(true);
        }
        Some(Completion::Flushed(completion)) => on_flush.push(completion),
        None => {}
    }
}

/// Dropped: nothing to write or flush, so both release now.
fn complete_dropped(completion: Option<Completion>) {
    if let Some(Completion::Framed(completion) | Completion::Flushed(completion)) = completion {
        let _ = completion.send(false);
    }
}

/// Keeps the flag set while the writer runs a packet handler, including during close.
struct ActiveTransform<'a>(&'a AtomicBool);

impl<'a> ActiveTransform<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for ActiveTransform<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn transform_packet<W: AsyncWrite + Unpin>(
    mut packet: FramePacket,
    transform: Transform,
    ready: &mut VecDeque<FramePacket>,
    writer: &mut TCPNetworkEncoder<W>,
    state: &mut FlushState,
    ctx: &WriterCtx,
) -> Option<()> {
    // A handler sending to this client cannot wait on its own writer.
    // Assembling an unobserved bundle cannot reenter the writer.
    let active = (!matches!(packet.group, PacketGroup::Bundle { observed: false }))
        .then(|| ActiveTransform::new(&ctx.in_transform));
    let transformed = transform(std::mem::take(&mut packet.data));
    tokio::pin!(transformed);
    let Transformed {
        packet: data,
        extras,
    } = tokio::select! {
        biased;
        () = ctx.close_token.cancelled() => {
            // The close deadline still bounds the handler, but the completed prefix can flush now.
            state.flush_pending(writer, ctx).await.ok()?;
            transformed.await
        }
        result = &mut transformed => result,
    };
    drop(active);
    if matches!(packet.group, PacketGroup::Bundle { .. }) {
        debug_assert!(packet.completion.is_none() && packet.chunk_batch.is_none());
        // Reserve the entire transformed group before emitting its opening delimiter.
        let len = data.iter().chain(&extras).map(Bytes::len).sum::<usize>();
        let growth = len.saturating_sub(packet.reserved);
        if growth > 0 && reserve(growth, ctx).is_none() {
            packet.discard(ctx);
            return Some(());
        }
        decrement_pending_bytes(&ctx.pending_bytes, packet.reserved.saturating_sub(len));
        ready.extend(data.into_iter().chain(extras).map(|data| FramePacket {
            reserved: data.len(),
            data,
            group: PacketGroup::Single,
            transform: None,
            completion: None,
            chunk_batch: None,
        }));
        return Some(());
    }
    if let Some(data) = data {
        // A bigger replacement counts its growth, under the same limit.
        let growth = data.len().saturating_sub(packet.reserved);
        if growth > 0 && reserve(growth, ctx).is_none() {
            packet.discard(ctx);
            return Some(());
        }
        packet.reserved += growth;
        packet.data = data;
        if let Some(ChunkBatchPacket::Start(batch)) = &packet.chunk_batch {
            batch.started.store(true, Ordering::Relaxed);
        }
        ready.push_back(packet);
    } else {
        packet.discard(ctx);
    }
    for extra in extras {
        let Some(reserved) = reserve(extra.len(), ctx) else {
            break;
        };
        ready.push_back(FramePacket {
            data: extra,
            reserved,
            group: PacketGroup::Single,
            transform: None,
            completion: None,
            chunk_batch: None,
        });
    }
    Some(())
}

/// Counts bytes in `pending_bytes` under `MAX_PENDING_BYTES`. `None` (and the
/// connection closed) on overflow.
pub(super) fn reserve_bytes(
    pending_bytes: &AtomicUsize,
    close_token: &CancellationToken,
    id: u64,
    len: usize,
) -> Option<usize> {
    let new_bytes = pending_bytes
        .fetch_add(len, Ordering::AcqRel)
        .saturating_add(len);
    if new_bytes <= MAX_PENDING_BYTES {
        return Some(len);
    }
    decrement_pending_bytes(pending_bytes, len);
    if !close_token.is_cancelled() {
        warn!(
            "Client {} outbound packet buffer overflow ({} bytes > {} bytes). Closing connection.",
            id, new_bytes, MAX_PENDING_BYTES
        );
        close_token.cancel();
    }
    None
}

fn reserve(len: usize, ctx: &WriterCtx) -> Option<usize> {
    reserve_bytes(&ctx.pending_bytes, &ctx.close_token, ctx.id, len)
}

/// A single oversized packet is framed alone.
fn take_frame_batch(packets: &mut VecDeque<FramePacket>) -> Vec<FramePacket> {
    let mut batch = Vec::new();
    let mut data_len = 0usize;

    while let Some(packet) = packets.pop_front() {
        let next_len = data_len.saturating_add(packet.data.len());
        if !batch.is_empty() && next_len > MAX_FRAME_BATCH_DATA_SIZE {
            packets.push_front(packet);
            break;
        }

        data_len = next_len;
        batch.push(packet);
    }

    batch
}

fn frame_packet_batch<W: AsyncWrite + Unpin>(
    mut writer: TCPNetworkEncoder<W>,
    batch: &[FramePacket],
) -> (TCPNetworkEncoder<W>, Vec<u8>, Option<PacketEncodeError>) {
    let mut frame = writer.take_frame_scratch();
    let frame_err = writer
        .frame_packet_slice(batch.iter().map(|packet| &packet.data), &mut frame)
        .err();
    (writer, frame, frame_err)
}

/// Compressing batches are framed on a blocking task.
async fn frame_batch_maybe_offload<W: AsyncWrite + Unpin + Send + 'static>(
    writer: TCPNetworkEncoder<W>,
    packet_batch: Vec<FramePacket>,
) -> Result<
    (
        TCPNetworkEncoder<W>,
        Vec<FramePacket>,
        Vec<u8>,
        Option<PacketEncodeError>,
    ),
    tokio::task::JoinError,
> {
    let needs_offload = if writer.is_stream_compressing() {
        packet_batch
            .iter()
            .map(|packet| packet.data.len())
            .sum::<usize>()
            >= 512
    } else {
        packet_batch
            .iter()
            .any(|packet| writer.is_compressing_packet(&packet.data))
    };

    if needs_offload {
        tokio::task::spawn_blocking(move || {
            let (writer, frame, frame_err) = frame_packet_batch(writer, &packet_batch);
            (writer, packet_batch, frame, frame_err)
        })
        .await
    } else {
        let (writer, frame, frame_err) = frame_packet_batch(writer, &packet_batch);
        Ok((writer, packet_batch, frame, frame_err))
    }
}

/// Shared, never mutated by the writer loop.
struct WriterCtx {
    close_token: CancellationToken,
    suspend_flushing: Arc<AtomicBool>,
    pending_bytes: Arc<AtomicUsize>,
    /// Set while a `Transform` runs. Shared with the client's `send_and_wait`.
    in_transform: Arc<AtomicBool>,
    id: u64,
}

/// Reason flush left the writer loop.
enum FlushExit {
    /// `close()` during a stalled flush -> Buffer for `drain_on_close`.
    Closing,
    /// Socket error.
    Failed,
}

/// Flush, else leave the writer loop
/// drain on close / stop on socket error.
macro_rules! flush_or_exit {
    ($state:expr, $writer:expr, $ctx:expr) => {
        match $state.flush_until_close(&mut $writer, $ctx).await {
            Ok(()) => {}
            Err(FlushExit::Closing) => break,
            Err(FlushExit::Failed) => {
                $ctx.close_token.cancel();
                return;
            }
        }
    };
}

/// Write state between two TCP flushes.
struct FlushState {
    /// Written to the `BufWriter`, not flushed yet.
    unflushed: bool,
    /// Tokio clock so paused-time tests drive the 50ms fallback.
    last_tcp_flush: Instant,
    /// `Completion::Flushed` of written frames. Sent after the next successful flush.
    on_flush: Vec<oneshot::Sender<bool>>,
}

impl FlushState {
    fn new() -> Self {
        Self {
            unflushed: false,
            last_tcp_flush: Instant::now(),
            on_flush: Vec::new(),
        }
    }

    async fn flush_pending<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut TCPNetworkEncoder<W>,
        ctx: &WriterCtx,
    ) -> Result<(), PacketEncodeError> {
        if self.unflushed {
            if let Err(err) = writer.flush().await {
                if !ctx.close_token.is_cancelled() {
                    warn!("Failed to flush packets for client {}: {err}", ctx.id);
                }
                return Err(err);
            }
            self.unflushed = false;
            self.last_tcp_flush = Instant::now();
            for completion in self.on_flush.drain(..) {
                let _ = completion.send(true);
            }
        }
        Ok(())
    }

    async fn flush_until_close<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut TCPNetworkEncoder<W>,
        ctx: &WriterCtx,
    ) -> Result<(), FlushExit> {
        if !self.unflushed {
            return Ok(());
        }
        // Flush first: a `try_kick` racing this flush still gets out on a healthy socket.
        tokio::select! {
            biased;
            res = self.flush_pending(writer, ctx) => res.map_err(|_| FlushExit::Failed),
            // A stalled flush resumes in `drain_on_close` under the disconnect deadline.
            () = ctx.close_token.cancelled() => Err(FlushExit::Closing),
        }
    }

    fn should_flush_now(
        &self,
        flush_request: FlushRequest,
        disconnected: bool,
        ctx: &WriterCtx,
    ) -> bool {
        let suspended = ctx.suspend_flushing.load(Ordering::Acquire);
        let fallback_due =
            self.unflushed && !suspended && self.last_tcp_flush.elapsed() >= TICK_FLUSH_INTERVAL;
        !self.on_flush.is_empty()
            || flush_request.should_flush(suspended)
            || disconnected
            || fallback_due
    }
}

/// What woke the writer loop.
enum WriterStep {
    Packet(OutgoingPacket),
    /// 50ms elapsed with unflushed bytes.
    Flush,
    Stop,
}

async fn next_step(
    packet_receiver: &mut UnboundedReceiver<OutgoingPacket>,
    flush_interval: &mut tokio::time::Interval,
    state: &FlushState,
    ctx: &WriterCtx,
) -> WriterStep {
    // Order: close, packets, 50ms fallback.
    tokio::select! {
        biased;
        () = ctx.close_token.cancelled() => WriterStep::Stop,
        res = packet_receiver.recv() => res.map_or(WriterStep::Stop, WriterStep::Packet),
        _ = flush_interval.tick(), if state.unflushed
            && !ctx.suspend_flushing.load(Ordering::Acquire) => WriterStep::Flush,
    }
}

fn drain_until_barrier(
    first: OutgoingPacket,
    packet_receiver: &mut UnboundedReceiver<OutgoingPacket>,
) -> (FlushRequest, VecDeque<FramePacket>, bool) {
    let mut flush_request = FlushRequest::None;
    let mut packets = VecDeque::new();
    let mut disconnected = false;
    match first {
        OutgoingPacket::Flush => flush_request = FlushRequest::Always,
        packet @ OutgoingPacket::Data { .. } => {
            packet.ingest(&mut flush_request, &mut packets);
            loop {
                match packet_receiver.try_recv() {
                    Ok(OutgoingPacket::Flush) => {
                        flush_request = flush_request.merge(FlushRequest::Always);
                        break;
                    }
                    Ok(packet) => packet.ingest(&mut flush_request, &mut packets),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
    }
    (flush_request, packets, disconnected)
}

async fn write_queued_frames<W: AsyncWrite + Unpin + Send + 'static>(
    mut writer: TCPNetworkEncoder<W>,
    packets: VecDeque<FramePacket>,
    state: &mut FlushState,
    ctx: &WriterCtx,
) -> Option<TCPNetworkEncoder<W>> {
    let mut ready = VecDeque::with_capacity(packets.len());
    for mut packet in packets {
        // The writer resolves batch packets in order, even across flush barriers.
        if let Some(batch) = &packet.chunk_batch
            && !batch.prepare(&mut packet.data)
        {
            packet.discard(ctx);
            continue;
        }
        if let Some(transform) = packet.transform.take() {
            writer = write_ready_frames(writer, &mut ready, state, ctx).await?;
            if !state.on_flush.is_empty() {
                state.flush_pending(&mut writer, ctx).await.ok()?;
            }
            transform_packet(packet, transform, &mut ready, &mut writer, state, ctx).await?;
        } else {
            ready.push_back(packet);
        }
    }
    write_ready_frames(writer, &mut ready, state, ctx).await
}

async fn write_ready_frames<W: AsyncWrite + Unpin + Send + 'static>(
    mut writer: TCPNetworkEncoder<W>,
    ready: &mut VecDeque<FramePacket>,
    state: &mut FlushState,
    ctx: &WriterCtx,
) -> Option<TCPNetworkEncoder<W>> {
    let (close_token, id) = (&ctx.close_token, ctx.id);
    while !ready.is_empty() {
        let frame_batch = take_frame_batch(ready);
        let (returned_writer, returned_batch, mut frame, frame_err) =
            match frame_batch_maybe_offload(writer, frame_batch).await {
                Ok(result) => result,
                Err(err) => {
                    if !close_token.is_cancelled() {
                        warn!("Packet framing task failed for client {id}: {err}");
                    }
                    return None;
                }
            };
        writer = returned_writer;

        if let Some(err) = frame_err {
            if !close_token.is_cancelled() {
                warn!("Failed to frame packet for client {id}: {err}");
            }
            return None;
        }

        if let Err(err) = writer.write_frame(&mut frame).await {
            if !close_token.is_cancelled() {
                warn!("Failed to send packet batch to client {id}: {err}");
            }
            return None;
        }
        writer.return_frame_scratch(frame);

        let written_bytes: usize = returned_batch.iter().map(|packet| packet.reserved).sum();
        decrement_pending_bytes(&ctx.pending_bytes, written_bytes);

        // The frame is in the `BufWriter`
        state.unflushed = true;
        for packet in returned_batch {
            complete(packet.completion, &mut state.on_flush);
        }
    }

    Some(writer)
}

enum WriteOutcome<W: AsyncWrite + Unpin> {
    Open(TCPNetworkEncoder<W>),
    /// `close()` mid-write. Batch finished, drain gets the rest of the budget.
    Closing(TCPNetworkEncoder<W>, Instant),
    Failed,
}

/// `write_queued_frames`, raced against `close()`. On close the same future keeps
/// running under `DISCONNECT_FLUSH_TIMEOUT`: dropping `write_all` cuts a frame in half.
async fn write_or_close<W: AsyncWrite + Unpin + Send + 'static>(
    writer: TCPNetworkEncoder<W>,
    packets: VecDeque<FramePacket>,
    state: &mut FlushState,
    ctx: &WriterCtx,
) -> WriteOutcome<W> {
    let write = write_queued_frames(writer, packets, state, ctx);
    tokio::pin!(write);
    tokio::select! {
        biased;
        res = &mut write => res.map_or(WriteOutcome::Failed, WriteOutcome::Open),
        () = ctx.close_token.cancelled() => {
            let deadline = Instant::now() + DISCONNECT_FLUSH_TIMEOUT;
            match tokio::time::timeout_at(deadline, write).await {
                Ok(Some(writer)) => WriteOutcome::Closing(writer, deadline),
                // Stalled past the budget, or socket error.
                _ => WriteOutcome::Failed,
            }
        }
    }
}

pub(super) async fn run_outgoing_packet_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut packet_receiver: UnboundedReceiver<OutgoingPacket>,
    mut writer: TCPNetworkEncoder<W>,
    close_token: CancellationToken,
    suspend_flushing: Arc<AtomicBool>,
    pending_bytes: Arc<AtomicUsize>,
    id: u64,
    in_transform: Arc<AtomicBool>,
) {
    let ctx = WriterCtx {
        close_token,
        suspend_flushing,
        pending_bytes,
        in_transform,
        id,
    };
    let mut state = FlushState::new();

    let mut flush_interval = tokio::time::interval(TICK_FLUSH_INTERVAL);
    flush_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // `interval` fires immediately; skip so an empty connection is not flushed.
    flush_interval.tick().await;

    loop {
        if ctx.close_token.is_cancelled() {
            break;
        }

        let first = match next_step(&mut packet_receiver, &mut flush_interval, &state, &ctx).await {
            WriterStep::Packet(packet) => packet,
            WriterStep::Flush => {
                flush_or_exit!(state, writer, &ctx);
                continue;
            }
            WriterStep::Stop => break,
        };

        let (flush_request, packets_to_frame, disconnected) =
            drain_until_barrier(first, &mut packet_receiver);

        if !packets_to_frame.is_empty() {
            match write_or_close(writer, packets_to_frame, &mut state, &ctx).await {
                WriteOutcome::Open(returned) => writer = returned,
                WriteOutcome::Closing(returned, deadline) => {
                    drain_on_close(packet_receiver, returned, state, &ctx, deadline).await;
                    return;
                }
                WriteOutcome::Failed => {
                    ctx.close_token.cancel();
                    return;
                }
            }
        }

        if state.should_flush_now(flush_request, disconnected, &ctx) {
            flush_or_exit!(state, writer, &ctx);
        }

        // Flushed above already, so skip the final flush.
        if disconnected {
            return;
        }
    }

    let deadline = Instant::now() + DISCONNECT_FLUSH_TIMEOUT;
    drain_on_close(packet_receiver, writer, state, &ctx, deadline).await;
}

/// close only after the disconnect is sent. `try_kick` enqueues it and
/// closes at once, so frame and flush what was admitted before `close()`.
/// A write or flush stalled at close time resumes here. Socket errors return before this.
async fn drain_on_close<W: AsyncWrite + Unpin + Send + 'static>(
    mut packet_receiver: UnboundedReceiver<OutgoingPacket>,
    mut writer: TCPNetworkEncoder<W>,
    mut state: FlushState,
    ctx: &WriterCtx,
    deadline: Instant,
) {
    packet_receiver.close();
    let mut packets = VecDeque::new();
    // Closing: flushes once below, suspended or not.
    let mut flush_request = FlushRequest::None;
    while let Ok(packet) = packet_receiver.try_recv() {
        packet.ingest(&mut flush_request, &mut packets);
    }

    // Stalled peer give up like `kick_explicit`.
    let _ = tokio::time::timeout_at(deadline, async move {
        if !packets.is_empty() {
            writer = write_queued_frames(writer, packets, &mut state, ctx).await?;
        }
        state.flush_pending(&mut writer, ctx).await.ok()
    })
    .await;
}
