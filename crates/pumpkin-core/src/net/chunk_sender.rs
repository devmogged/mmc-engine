use bytes::Bytes;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::{Arc, Weak};
use tracing::warn;

use crate::net::java::chunk_data::CChunkData;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::MultiVersionJavaPacket;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CChunkBatchEnd, CChunkBatchStart, CUnloadChunk};
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::biome::cached_chunk_resolver::BiomeZoom;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;
use pumpkin_world::level::{Level, SyncChunk};

use crate::net::ClientPlatform;

const MIN_CHUNKS_PER_TICK: f32 = 0.01;
const MAX_CHUNKS_PER_TICK: f32 = 64.0;
const INITIAL_CHUNKS_PER_TICK: f32 = 9.0;
const MAX_CONCURRENT_BATCHES: u16 = 10;
/// Encode attempts per chunk before a Bedrock dispatch is given up on.
const MAX_ENCODE_ATTEMPTS: u8 = 3;
/// Ticks a chunk cancelled by `ChunkSend` waits before it is offered again.
const CANCELLED_RETRY_TICKS: u64 = 20;

#[derive(Clone)]
pub struct PreparedChunk {
    pub position: Vector2<i32>,
    pub chunk: SyncChunk,
}

/// A committed Bedrock chunk plus the token identifying this dispatch of it.
pub struct DispatchedChunk {
    pub position: Vector2<i32>,
    pub chunk: SyncChunk,
    pub delivery_token: u64,
}

/// Why a committed Bedrock chunk did not reach the client.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeliveryFailure {
    /// Cancelled `ChunkSend` -> parked, offered again after `CANCELLED_RETRY_TICKS`.
    Cancelled,
    /// Not queued for a passing reason (player not set, closed connection) -> retried.
    Deferred,
    /// Failed to encode -> retried up to `MAX_ENCODE_ATTEMPTS` times.
    Unencodable,
}

/// Result of a client's `send_chunks`, the same for Java and Bedrock.
#[derive(Default)]
pub struct ChunkSendOutcome {
    pub sent: Vec<Vector2<i32>>,
    pub failed: Vec<(Vector2<i32>, DeliveryFailure)>,
}

impl ChunkSendOutcome {
    /// A chunk with no reported outcome was never attempted -> deferred.
    #[must_use]
    pub fn failure(&self, pos: Vector2<i32>) -> DeliveryFailure {
        self.failed
            .iter()
            .find(|(failed, _)| *failed == pos)
            .map_or(DeliveryFailure::Deferred, |&(_, failure)| failure)
    }

    /// Marks every chunk a `ChunkSend` handler filtered out of `chunks` as cancelled.
    pub fn record_cancelled(&mut self, chunks: &[SyncChunk], valid: &[SyncChunk]) {
        self.failed.extend(
            chunks
                .iter()
                .filter(|chunk| !valid.iter().any(|kept| Arc::ptr_eq(kept, chunk)))
                .map(|chunk| (Vector2::new(chunk.x, chunk.z), DeliveryFailure::Cancelled)),
        );
    }
}

pub struct PreparedBatch {
    pub chunks: Vec<PreparedChunk>,
    pub epoch_snapshot: u32,
    /// Client protocol, only for batch flow -> chunks are always encoded as `CURRENT_MC_VERSION`.
    pub target_version: JavaMinecraftVersion,
    pub biome_zoom: BiomeZoom,
}

#[derive(Clone)]
pub struct EncodedChunk {
    pub position: Vector2<i32>,
    pub payload: Bytes,
    logical_shapes: Arc<[crate::net::java::logical_shapes::SectionSnapshot]>,
    pub chunk_ref: Weak<ChunkData>,
    pub revision: u64,
}

impl EncodedChunk {
    #[must_use]
    pub fn is_fresh_for(&self, candidate: &PreparedChunk) -> bool {
        let Some(held) = self.chunk_ref.upgrade() else {
            return false;
        };

        self.position == candidate.position
            && Arc::ptr_eq(&held, &candidate.chunk)
            && self.revision
                == candidate
                    .chunk
                    .revision
                    .load(std::sync::atomic::Ordering::Acquire)
    }
}

/// A committed Bedrock dispatch whose packet is still being encoded.
#[derive(Debug)]
struct AwaitingDelivery {
    token: u64,
    /// The client already held a copy before this dispatch.
    held_before: bool,
    /// Superseded dispatches of the position that may still queue the chunk.
    earlier: Vec<u64>,
}

#[derive(Debug)]
pub struct ChunkSender {
    pub pending_chunks: FxHashSet<Vector2<i32>>,
    world_change_epoch: Option<u32>,
    sent_chunks: FxHashSet<Vector2<i32>>,
    /// Committed Bedrock chunks whose packets are still being encoded.
    awaiting_delivery: FxHashMap<Vector2<i32>, AwaitingDelivery>,
    /// Failed Bedrock encode attempts per chunk.
    encode_failures: FxHashMap<Vector2<i32>, u8>,
    /// Chunks cancelled by `ChunkSend`, by the tick they become pending again.
    /// Kept out of `pending_chunks` so they take no batch slots meanwhile.
    parked_chunks: FxHashMap<Vector2<i32>, u64>,
    /// `parked_chunks` entries in release order; stale ones are skipped.
    park_queue: VecDeque<(u64, Vector2<i32>)>,
    /// Counts `prepare_batch` calls.
    batch_tick: u64,
    /// Monotonic across resets, so a superseded dispatch can never match again.
    next_delivery_token: u64,
    pub in_flight_batches: u16,
    pub desired_rate: f32,
    pub send_quota: f32,
    pub max_in_flight: u16,
}

/// Solid multi-chunk batch encoded into one `moddedmc:compact_chunk` v3 packet.
pub struct EncodedCompactBatch {
    pub positions: Vec<Vector2<i32>>,
    pub payload: Bytes,
    logical_shapes: Vec<crate::net::java::logical_shapes::SectionSnapshot>,
}

impl ChunkSender {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending_chunks: FxHashSet::default(),
            world_change_epoch: None,
            sent_chunks: FxHashSet::default(),
            awaiting_delivery: FxHashMap::default(),
            encode_failures: FxHashMap::default(),
            parked_chunks: FxHashMap::default(),
            park_queue: VecDeque::new(),
            batch_tick: 0,
            next_delivery_token: 0,
            in_flight_batches: 0,
            desired_rate: INITIAL_CHUNKS_PER_TICK,
            send_quota: 0.0,
            max_in_flight: 1,
        }
    }

    pub fn reset(&mut self) {
        self.pending_chunks.clear();
        self.sent_chunks.clear();
        self.awaiting_delivery.clear();
        self.encode_failures.clear();
        self.parked_chunks.clear();
        self.park_queue.clear();
        self.in_flight_batches = 0;
        self.send_quota = 0.0;
    }

    #[must_use]
    pub(crate) const fn is_waiting_for_world_change(&self) -> bool {
        self.world_change_epoch.is_some()
    }

    pub(crate) const fn suspend_for_world_change(&mut self, epoch: u32) {
        self.world_change_epoch = Some(epoch);
    }

    pub(crate) fn resume_after_world_change(&mut self, epoch: u32) {
        if self.world_change_epoch == Some(epoch) {
            self.world_change_epoch = None;
        }
    }

    #[must_use]
    pub fn is_chunk_sent(&self, pos: &Vector2<i32>) -> bool {
        self.sent_chunks.contains(pos)
    }

    /// Vanilla `ChunkMap.isChunkTracked` -> the client holds this chunk (view checked by caller).
    #[must_use]
    pub fn is_chunk_ready(&self, pos: &Vector2<i32>) -> bool {
        self.sent_chunks.contains(pos) && !self.awaiting_delivery.contains_key(pos)
    }

    /// Bedrock chunks become ready once `send_chunks` has queued them. Returns the
    /// positions that became ready: a position re-enqueued since its dispatch holds a
    /// newer token and stays not ready until that dispatch completes.
    pub fn mark_delivered(&mut self, deliveries: &[(Vector2<i32>, u64)]) -> Vec<Vector2<i32>> {
        let mut delivered = Vec::with_capacity(deliveries.len());
        for &(pos, token) in deliveries {
            let Some(awaiting) = self.awaiting_delivery.get_mut(&pos) else {
                continue;
            };
            if awaiting.token == token {
                self.awaiting_delivery.remove(&pos);
                self.encode_failures.remove(&pos);
                delivered.push(pos);
            } else if let Some(i) = awaiting.earlier.iter().position(|&t| t == token) {
                // A superseded dispatch queued the chunk, so the client holds a copy now
                awaiting.earlier.swap_remove(i);
                awaiting.held_before = true;
            }
        }
        delivered
    }

    /// Cancelled `ChunkSend` before dispatch -> the client never gets it, so it is parked.
    pub fn cancel_pending(
        &mut self,
        batch: &PreparedBatch,
        current_epoch: u32,
        cancelled: &[Vector2<i32>],
    ) {
        if current_epoch != batch.epoch_snapshot {
            return;
        }
        for &pos in cancelled {
            if self.pending_chunks.remove(&pos) {
                self.park(pos);
            }
        }
    }

    /// Holds a cancelled chunk back from batches until its retry tick.
    fn park(&mut self, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        let release_tick = self.batch_tick + CANCELLED_RETRY_TICKS;
        self.parked_chunks.insert(pos, release_tick);
        self.park_queue.push_back((release_tick, pos));
    }

    /// Moves parked chunks whose retry tick has come back to pending.
    fn release_parked(&mut self) {
        while let Some(&(release_tick, pos)) = self.park_queue.front() {
            if release_tick > self.batch_tick {
                break;
            }
            self.park_queue.pop_front();
            if self.parked_chunks.get(&pos) == Some(&release_tick) {
                self.parked_chunks.remove(&pos);
                self.pending_chunks.insert(pos);
            }
        }
    }

    /// Bedrock dispatch that never reached the client -> no longer held, unless an earlier
    /// copy was, and pending again if retryable. A re-enqueue since then holds a newer token
    /// and is kept. Returns the positions that are ready again because the held copy is
    /// no longer awaiting a dispatch.
    pub fn fail_delivery(
        &mut self,
        failed: &[(Vector2<i32>, u64, DeliveryFailure)],
    ) -> Vec<Vector2<i32>> {
        let mut ready = Vec::new();
        for &(pos, token, failure) in failed {
            let Some(awaiting) = self.awaiting_delivery.get_mut(&pos) else {
                continue;
            };
            if awaiting.token != token {
                // A superseded dispatch failed; the newer one decides the outcome
                if let Some(i) = awaiting.earlier.iter().position(|&t| t == token) {
                    awaiting.earlier.swap_remove(i);
                }
                continue;
            }
            if let Some(earlier) = awaiting.earlier.pop() {
                // An earlier dispatch could still queue the chunk, so it stays sent
                awaiting.token = earlier;
            } else {
                let held_before = awaiting.held_before;
                self.awaiting_delivery.remove(&pos);
                if held_before {
                    ready.push(pos);
                } else {
                    self.sent_chunks.remove(&pos);
                }
            }

            let retry = match failure {
                DeliveryFailure::Cancelled => {
                    self.park(pos);
                    continue;
                }
                DeliveryFailure::Deferred => true,
                DeliveryFailure::Unencodable => self.record_encode_failure(pos),
            };
            if retry {
                self.pending_chunks.insert(pos);
            }
        }
        ready
    }

    /// Counts a failed encode. `false` once the chunk is given up on.
    fn record_encode_failure(&mut self, pos: Vector2<i32>) -> bool {
        let attempts = self.encode_failures.entry(pos).or_default();
        *attempts += 1;
        if *attempts < MAX_ENCODE_ATTEMPTS {
            return true;
        }
        self.encode_failures.remove(&pos);
        warn!("Giving up on chunk {pos:?} after {MAX_ENCODE_ATTEMPTS} encode attempts");
        false
    }

    #[must_use]
    pub fn sent_chunks_count(&self) -> usize {
        self.sent_chunks.len()
    }

    /// Chunks the client holds, without Bedrock dispatches still being queued.
    #[must_use]
    pub fn ready_chunks_count(&self) -> usize {
        self.sent_chunks
            .len()
            .saturating_sub(self.awaiting_delivery.len())
    }

    /// Records a chunk sent outside the batch path as held.
    pub fn mark_sent_out_of_band(&mut self, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        self.parked_chunks.remove(&pos);
        self.awaiting_delivery.remove(&pos);
        self.encode_failures.remove(&pos);
        self.sent_chunks.insert(pos);
    }

    pub const fn on_batch_acknowledged(&mut self, client_requested_rate: f32) -> bool {
        if self.in_flight_batches == 0 {
            return false;
        }

        self.in_flight_batches = self.in_flight_batches.saturating_sub(1);
        self.desired_rate = if client_requested_rate.is_nan() {
            MIN_CHUNKS_PER_TICK
        } else {
            client_requested_rate.clamp(MIN_CHUNKS_PER_TICK, MAX_CHUNKS_PER_TICK)
        };

        if self.in_flight_batches == 0 {
            self.send_quota = 1.0;
        }

        self.max_in_flight = MAX_CONCURRENT_BATCHES;
        true
    }

    /// Vanilla `ChunkMap.markChunkPendingToSend` -> a held copy stays tracked while re-queued.
    pub fn enqueue_chunk(&mut self, pos: Vector2<i32>) {
        // A Bedrock dispatch still encoding keeps its marker until it resolves
        self.parked_chunks.remove(&pos);
        self.pending_chunks.insert(pos);
    }

    pub fn unload_chunk(&mut self, client: &ClientPlatform, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        self.awaiting_delivery.remove(&pos);
        self.encode_failures.remove(&pos);
        self.parked_chunks.remove(&pos);
        if self.sent_chunks.remove(&pos)
            && let ClientPlatform::Java(java_client) = client
            && !java_client.is_closed()
        {
            java_client.try_send_packet(&CUnloadChunk::new(pos.x, pos.y));
        }
    }

    fn collect_sorted_candidates(
        &self,
        level: &Level,
        center: Vector2<i32>,
        view_distance: NonZero<u8>,
    ) -> Vec<PreparedChunk> {
        let quota_limit = self.send_quota.floor() as usize;
        let mut ready = Vec::with_capacity(quota_limit);
        let ready_chunk = |position| {
            let chunk = level.loaded_chunks.get(&position)?;
            (!chunk.has_pending_post_processing()).then(|| PreparedChunk {
                position,
                chunk: chunk.value().clone(),
            })
        };

        // If pending_chunks is small, sorting it directly avoids scanning offsets.
        if self.pending_chunks.len() <= 16 {
            let mut sorted: Vec<Vector2<i32>> = self.pending_chunks.iter().copied().collect();
            sorted.sort_unstable_by_key(|pos| {
                let dx = (pos.x - center.x).unsigned_abs() as u64;
                let dz = (pos.y - center.y).unsigned_abs() as u64;
                dx * dx + dz * dz
            });

            for pos in sorted {
                if ready.len() >= quota_limit {
                    break;
                }

                if let Some(chunk) = ready_chunk(pos) {
                    ready.push(chunk);
                }
            }
        } else {
            // Re-use precompiled cylindrical chunk view LUT which is already sorted center-outward.
            let offsets = Cylindrical::get_offsets(view_distance.get());
            for &(dx, dy) in offsets {
                if ready.len() >= quota_limit {
                    break;
                }

                let pos = Vector2::new(center.x + i32::from(dx), center.y + i32::from(dy));
                if self.pending_chunks.contains(&pos)
                    && let Some(chunk) = ready_chunk(pos)
                {
                    ready.push(chunk);
                }
            }

            // Fallback for any pending chunks outside the precomputed table
            if ready.is_empty() {
                for &pos in &self.pending_chunks {
                    if ready.len() >= quota_limit {
                        break;
                    }
                    if let Some(chunk) = ready_chunk(pos) {
                        ready.push(chunk);
                    }
                }
            }
        }

        ready
    }

    pub fn prepare_batch(
        &mut self,
        level: &Level,
        player_chunk: Vector2<i32>,
        view_distance: NonZero<u8>,
        epoch: u32,
        version: JavaMinecraftVersion,
    ) -> Option<PreparedBatch> {
        if self.world_change_epoch.is_some() {
            return None;
        }
        self.batch_tick += 1;
        self.release_parked();

        if version >= JavaMinecraftVersion::V_1_20_2 && self.in_flight_batches >= self.max_in_flight
        {
            return None;
        }

        let max_batch = self.desired_rate.max(1.0);
        self.send_quota = (self.send_quota + self.desired_rate).min(max_batch);

        if self.send_quota < 1.0 || self.pending_chunks.is_empty() {
            return None;
        }

        let candidates = self.collect_sorted_candidates(level, player_chunk, view_distance);
        if candidates.is_empty() {
            return None;
        }

        Some(PreparedBatch {
            chunks: candidates,
            epoch_snapshot: epoch,
            target_version: version,
            biome_zoom: level.biome_zoom(),
        })
    }

    pub fn encode_batch(
        batch: &PreparedBatch,
        cache: &mut FxHashMap<Vector2<i32>, EncodedChunk>,
    ) -> Vec<EncodedChunk> {
        let cached_map = &*cache;

        let encode_one = |candidate: &PreparedChunk| -> Option<EncodedChunk> {
            let pos = candidate.position;
            if let Some(cached) = cached_map.get(&pos)
                && cached.is_fresh_for(candidate)
            {
                return Some(cached.clone());
            }

            let chunk = &candidate.chunk;
            let revision = chunk.revision.load(std::sync::atomic::Ordering::Acquire);
            let mut chunk_buf = Vec::with_capacity(32 * 1024);
            if chunk_buf
                .write_var_int(&VarInt(CChunkData::to_id(CURRENT_MC_VERSION)))
                .is_err()
            {
                return None;
            }
            let mut logical_shapes = Vec::new();
            if crate::net::java::chunk_data::v1_18::write_chunk_data_with_shapes(
                chunk,
                &batch.biome_zoom,
                &mut chunk_buf,
                CURRENT_MC_VERSION,
                Some(&mut logical_shapes),
            )
            .is_err()
            {
                return None;
            }

            Some(EncodedChunk {
                position: pos,
                payload: {
                    if chunk_buf.capacity().saturating_sub(chunk_buf.len()) > 4096 {
                        chunk_buf.shrink_to_fit();
                    }
                    Bytes::from(chunk_buf)
                },
                logical_shapes: logical_shapes.into(),
                chunk_ref: Arc::downgrade(chunk),
                revision,
            })
        };
        let encoded_results: Vec<Option<EncodedChunk>> = if batch.chunks.len() <= 4 {
            batch.chunks.iter().map(encode_one).collect()
        } else {
            batch.chunks.par_iter().map(encode_one).collect()
        };

        let mut output = Vec::with_capacity(encoded_results.len());
        for encoded in encoded_results.into_iter().flatten() {
            cache.insert(encoded.position, encoded.clone());
            output.push(encoded);
        }

        output
    }

    #[must_use]
    pub fn encode_batch_shared(
        batch: &PreparedBatch,
        cache: &dashmap::DashMap<Vector2<i32>, EncodedChunk, FxBuildHasher>,
    ) -> Vec<EncodedChunk> {
        let encode_one = |candidate: &PreparedChunk| -> Option<EncodedChunk> {
            let pos = candidate.position;
            if let Some(cached) = cache.get(&pos)
                && cached.is_fresh_for(candidate)
            {
                return Some(cached.value().clone());
            }

            let chunk = &candidate.chunk;
            let revision = chunk.revision.load(std::sync::atomic::Ordering::Acquire);
            let mut chunk_buf = Vec::with_capacity(32 * 1024);
            if chunk_buf
                .write_var_int(&VarInt(CChunkData::to_id(CURRENT_MC_VERSION)))
                .is_err()
            {
                return None;
            }
            let mut logical_shapes = Vec::new();
            if crate::net::java::chunk_data::v1_18::write_chunk_data_with_shapes(
                chunk,
                &batch.biome_zoom,
                &mut chunk_buf,
                CURRENT_MC_VERSION,
                Some(&mut logical_shapes),
            )
            .is_err()
            {
                return None;
            }

            chunk_buf.shrink_to_fit();
            let encoded = EncodedChunk {
                position: pos,
                payload: Bytes::from(chunk_buf),
                logical_shapes: logical_shapes.into(),
                chunk_ref: Arc::downgrade(chunk),
                revision,
            };
            cache.insert(pos, encoded.clone());
            Some(encoded)
        };
        if batch.chunks.len() <= 4 {
            batch.chunks.iter().filter_map(encode_one).collect()
        } else {
            batch.chunks.par_iter().filter_map(encode_one).collect()
        }
    }

    #[must_use]
    pub fn encode_batch_compact(batch: &PreparedBatch, v5: bool) -> Option<EncodedCompactBatch> {
        if batch.chunks.is_empty() {
            return None;
        }
        let chunk_refs: Vec<&ChunkData> = batch.chunks.iter().map(|c| c.chunk.as_ref()).collect();
        let positions: Vec<Vector2<i32>> = batch.chunks.iter().map(|c| c.position).collect();
        let mut logical_shapes = Vec::new();
        let payload = if v5 {
            crate::net::java::compact_chunk_v5::serialize_compact_chunk_batch_packet_v5(
                &chunk_refs,
                &batch.biome_zoom,
                CURRENT_MC_VERSION,
                Some(&mut logical_shapes),
            )
        } else {
            crate::net::java::compact_chunk::serialize_compact_chunk_batch_packet(
                &chunk_refs,
                &batch.biome_zoom,
                CURRENT_MC_VERSION,
                Some(&mut logical_shapes),
            )
        }
        .ok()?;
        Some(EncodedCompactBatch {
            positions,
            payload: Bytes::from(payload),
            logical_shapes,
        })
    }

    pub fn commit_compact_batch(
        &mut self,
        batch: &PreparedBatch,
        encoded: Option<&EncodedCompactBatch>,
        client: &ClientPlatform,
        current_epoch: u32,
    ) -> Vec<Vector2<i32>> {
        if current_epoch != batch.epoch_snapshot || batch.chunks.is_empty() {
            return Vec::new();
        }
        let Some(encoded) = encoded else {
            return Vec::new();
        };

        // Keep only chunks still pending; if any were unloaded mid-flight, re-encode the subset.
        let all_still_pending = encoded
            .positions
            .iter()
            .all(|pos| self.pending_chunks.contains(pos));
        let reencoded;
        let active = if all_still_pending {
            encoded
        } else {
            let kept: Vec<&ChunkData> = batch
                .chunks
                .iter()
                .filter(|c| self.pending_chunks.contains(&c.position))
                .map(|c| c.chunk.as_ref())
                .collect();
            let positions: Vec<Vector2<i32>> = batch
                .chunks
                .iter()
                .filter(|c| self.pending_chunks.contains(&c.position))
                .map(|c| c.position)
                .collect();
            if kept.is_empty() {
                return Vec::new();
            }
            let v5 = matches!(
                client,
                ClientPlatform::Java(jc)
                    if jc.extension_flags & crate::net::java::compact_chunk_v5::CAPABILITY_V5 != 0
            );
            let mut shapes = Vec::new();
            let res = if v5 {
                crate::net::java::compact_chunk_v5::serialize_compact_chunk_batch_packet_v5(
                    &kept,
                    &batch.biome_zoom,
                    CURRENT_MC_VERSION,
                    Some(&mut shapes),
                )
            } else {
                crate::net::java::compact_chunk::serialize_compact_chunk_batch_packet(
                    &kept,
                    &batch.biome_zoom,
                    CURRENT_MC_VERSION,
                    Some(&mut shapes),
                )
            };
            let Ok(payload) = res else {
                return Vec::new();
            };
            reencoded = EncodedCompactBatch {
                positions,
                payload: Bytes::from(payload),
                logical_shapes: shapes,
            };
            &reencoded
        };

        let ClientPlatform::Java(java_client) = client else {
            return Vec::new();
        };
        let version = batch.target_version;
        let uses_batch_framing = version >= JavaMinecraftVersion::V_1_20_2;
        if uses_batch_framing && !java_client.try_send_packet(&CChunkBatchStart) {
            return Vec::new();
        }

        let queued = java_client.try_enqueue_packet_data(active.payload.clone());
        let mut dispatched = Vec::with_capacity(active.positions.len());
        if queued {
            if java_client.logical_shapes {
                for data in &active.logical_shapes {
                    crate::net::java::logical_shapes::send_snapshot(java_client, data);
                }
            }
            for &pos in &active.positions {
                self.pending_chunks.remove(&pos);
                self.encode_failures.remove(&pos);
                self.sent_chunks.insert(pos);
                dispatched.push(pos);
            }
        } else {
            for &pos in &active.positions {
                self.pending_chunks.remove(&pos);
                self.park(pos);
            }
        }

        let sent_count = dispatched.len();
        if uses_batch_framing
            && java_client.try_send_packet(&CChunkBatchEnd::new(sent_count as u16))
        {
            self.in_flight_batches = self.in_flight_batches.saturating_add(1);
        }
        self.send_quota -= sent_count as f32;
        if self.pending_chunks.is_empty() {
            crate::net::java::compact_chunk_v5::clear_v5_scratch_pool();
        }
        dispatched
    }

    /// Chunks `encode_batch` dropped stay pending, retried a bounded number of times.
    fn settle_unencoded(&mut self, batch: &PreparedBatch, encoded_chunks: &[EncodedChunk]) {
        for candidate in &batch.chunks {
            let pos = candidate.position;
            if self.pending_chunks.contains(&pos)
                && !encoded_chunks.iter().any(|encoded| encoded.position == pos)
                && !self.record_encode_failure(pos)
            {
                self.pending_chunks.remove(&pos);
            }
        }
    }

    // TODO: a chunk's lifecycle is built twice: `commit_batch` (Java, marks sent once queued)
    // and `commit_bedrock_batch` (Bedrock, marks sent first and settles through
    // `mark_delivered` / `fail_delivery`). Both should share one token-based path.
    pub fn commit_batch(
        &mut self,
        batch: &PreparedBatch,
        encoded_chunks: &[EncodedChunk],
        client: &ClientPlatform,
        current_epoch: u32,
    ) -> Vec<Vector2<i32>> {
        if current_epoch != batch.epoch_snapshot {
            return Vec::new();
        }

        self.settle_unencoded(batch, encoded_chunks);
        if encoded_chunks.is_empty() {
            return Vec::new();
        }

        let mut dispatched_positions = Vec::with_capacity(encoded_chunks.len());
        let version = batch.target_version;

        let batch_client = match client {
            ClientPlatform::Java(java_client) if version >= JavaMinecraftVersion::V_1_20_2 => {
                // Without the start packet the client would get an end packet out of nowhere
                if !java_client.try_send_packet(&CChunkBatchStart) {
                    return Vec::new();
                }
                Some(java_client)
            }
            _ => None,
        };

        for chunk in encoded_chunks {
            if !self.pending_chunks.remove(&chunk.position) {
                continue;
            }

            // A dropped packet (e.g. cancelled `PacketSentEvent`) never reached the client.
            let queued = match client {
                ClientPlatform::Java(java_client) => {
                    let queued = java_client.try_enqueue_packet_data(chunk.payload.clone());
                    if queued && java_client.logical_shapes {
                        for data in chunk.logical_shapes.iter() {
                            crate::net::java::logical_shapes::send_snapshot(java_client, data);
                        }
                    }
                    queued
                }
                ClientPlatform::Bedrock(_) => {
                    client.try_enqueue_packet(chunk.payload.clone());
                    true
                }
                ClientPlatform::SimulatedPlayer(_) => true,
            };
            if queued {
                self.encode_failures.remove(&chunk.position);
                self.sent_chunks.insert(chunk.position);
                dispatched_positions.push(chunk.position);
            } else {
                // Dropped on purpose (e.g. a `PacketSentEvent` cancel) -> offered again later
                self.park(chunk.position);
            }
        }

        let sent_count = dispatched_positions.len();
        // A started batch is always closed. The client acks every `CChunkBatchEnd` it receives,
        // so only a queued one counts as in flight
        if let Some(java_client) = batch_client
            && java_client.try_send_packet(&CChunkBatchEnd::new(sent_count as u16))
        {
            self.in_flight_batches = self.in_flight_batches.saturating_add(1);
        }
        self.send_quota -= sent_count as f32;

        dispatched_positions
    }

    /// Marks a prepared Bedrock batch as dispatched and returns its chunks for encoding.
    ///
    /// Bedrock chunks use a different encoder from Java chunks, but they must still move from
    /// `pending_chunks` to `sent_chunks`. Otherwise the same batch is selected every tick and the
    /// Bedrock login flow never reaches its minimum-chunk spawn threshold.
    /// They stay not ready until [`Self::mark_delivered`].
    pub fn commit_bedrock_batch(
        &mut self,
        batch: &PreparedBatch,
        current_epoch: u32,
    ) -> Vec<DispatchedChunk> {
        if current_epoch != batch.epoch_snapshot || batch.chunks.is_empty() {
            return Vec::new();
        }

        let mut dispatched_chunks = Vec::with_capacity(batch.chunks.len());
        for candidate in &batch.chunks {
            if !self.pending_chunks.remove(&candidate.position) {
                continue;
            }

            let delivery_token = self.next_delivery_token;
            self.next_delivery_token += 1;
            let (held_before, earlier) = match self.awaiting_delivery.remove(&candidate.position) {
                Some(mut previous) => {
                    previous.earlier.push(previous.token);
                    (previous.held_before, previous.earlier)
                }
                None => (self.sent_chunks.contains(&candidate.position), Vec::new()),
            };
            self.sent_chunks.insert(candidate.position);
            self.awaiting_delivery.insert(
                candidate.position,
                AwaitingDelivery {
                    token: delivery_token,
                    held_before,
                    earlier,
                },
            );
            dispatched_chunks.push(DispatchedChunk {
                position: candidate.position,
                chunk: candidate.chunk.clone(),
                delivery_token,
            });
        }

        self.send_quota -= dispatched_chunks.len() as f32;
        dispatched_chunks
    }
}

impl Default for ChunkSender {
    fn default() -> Self {
        Self::new()
    }
}
