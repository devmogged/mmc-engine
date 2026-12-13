//! Stateless spiral-ring chunk streamer for extreme render distances (up to 2048 chunks).
//!
//! Chunks within [`RESIDENT_VIEW_DISTANCE_CAP`] (32 chunks) stay on the normal resident
//! `ChunkLoading` + `Level.loaded_chunks` + `ChunkSender` pipeline so simulation, entities,
//! and vanilla behaviour at normal view distances are 100% unchanged.
//!
//! Chunks in `(inner_radius, outer_radius]` (up to 2048 chunks = ~13.2M chunks) are streamed
//! ephemerally in 4x4 Pump-group-aligned rings without creating `ChunkHolder`s, `ChunkLoading`
//! tickets, `watched_chunks`, or O(R^2) hash sets.

use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::{
    MultiVersionJavaPacket,
    codec::var_int::VarInt,
    java::client::play::{CChunkBatchEnd, CChunkBatchStart, CChunkData, CUnloadChunk},
    ser::NetworkWriteExt,
};
use pumpkin_util::{math::vector2::Vector2, version::JavaMinecraftVersion};
use pumpkin_world::level::SyncChunk;
use rayon::prelude::*;

use crate::{
    entity::player::Player,
    net::{ClientPlatform, java::JavaClient},
    world::World,
};

pub const RESIDENT_VIEW_DISTANCE_CAP: u16 = 32;
pub const MAX_HORIZON_VIEW_DISTANCE: u16 = 2048;
pub const MAX_HORIZON_IN_FLIGHT: usize = 2;
const MAX_SENT_DISCS: usize = 8;

#[must_use]
#[inline]
pub const fn is_within_cylindrical_u16(
    center: Vector2<i32>,
    view_distance: u16,
    x: i32,
    z: i32,
) -> bool {
    let vd = view_distance as i64;
    if vd <= 1 {
        return false;
    }
    let dx = (x - center.x).abs() as i64 - 2;
    let dz = (z - center.y).abs() as i64 - 2;
    let rel_x = if dx > 0 { dx } else { 0 };
    let rel_z = if dz > 0 { dz } else { 0 };
    rel_x * rel_x + rel_z * rel_z < vd * vd
}

#[must_use]
#[inline]
const fn ring_offset(ring: i32, cursor: u32) -> (i32, i32) {
    if ring == 0 {
        return (0, 0);
    }
    let s = ring * 2;
    let idx = cursor as i32;
    if idx < s {
        (-ring + idx, -ring)
    } else if idx < 2 * s {
        (ring, -ring + (idx - s))
    } else if idx < 3 * s {
        (ring - (idx - 2 * s), ring)
    } else {
        (-ring, ring - (idx - 3 * s))
    }
}

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
pub struct HorizonStreamer {
    center: Vector2<i32>,
    inner_radius: u16,
    outer_radius: u16,
    current_group_ring: u16,
    max_group_ring: u16,
    ring_cursor: u32,
    done: bool,
    sent_discs: VecDeque<(Vector2<i32>, u16)>,
    in_flight: Arc<AtomicUsize>,
}

impl HorizonStreamer {
    #[must_use]
    pub fn new(center: Vector2<i32>, inner_radius: u16, outer_radius: u16) -> Self {
        let clamped_outer = outer_radius.min(MAX_HORIZON_VIEW_DISTANCE);
        let start_group_ring = (inner_radius / 4).saturating_sub(1);
        let max_group_ring = (clamped_outer / 4) + 2;
        Self {
            center,
            inner_radius,
            outer_radius: clamped_outer,
            current_group_ring: start_group_ring,
            max_group_ring,
            ring_cursor: 0,
            done: clamped_outer <= inner_radius,
            sent_discs: VecDeque::with_capacity(MAX_SENT_DISCS),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[must_use]
    pub const fn outer_radius(&self) -> u16 {
        self.outer_radius
    }

    #[must_use]
    pub const fn is_done(&self) -> bool {
        self.done
    }

    #[must_use]
    fn completed_chunk_radius(&self) -> u16 {
        if self.done {
            self.outer_radius
        } else {
            self.current_group_ring
                .saturating_sub(1)
                .saturating_mul(4)
                .min(self.outer_radius)
        }
    }

    pub fn update(
        &mut self,
        new_center: Vector2<i32>,
        new_inner: u16,
        new_outer: u16,
    ) -> Vec<Vector2<i32>> {
        let clamped_outer = new_outer.min(MAX_HORIZON_VIEW_DISTANCE);
        if new_center == self.center
            && new_inner == self.inner_radius
            && clamped_outer == self.outer_radius
        {
            return Vec::new();
        }

        let old_center = self.center;
        let old_inner = self.inner_radius;
        let old_streamed = self.completed_chunk_radius();

        let mut to_unload = Vec::new();
        if old_streamed > old_inner {
            let dx = new_center.x - old_center.x;
            let dz = new_center.y - old_center.y;
            let r = i32::from(old_streamed) + 2;

            if dx.abs() <= 16 && dz.abs() <= 16 && clamped_outer >= old_streamed {
                if dx != 0 {
                    let x_range = if dx > 0 {
                        (old_center.x - r)..=(old_center.x - r + dx + 3)
                    } else {
                        (old_center.x + r + dx - 3)..=(old_center.x + r)
                    };
                    for cx in x_range {
                        for cz in (old_center.y - r)..=(old_center.y + r) {
                            if is_within_cylindrical_u16(old_center, old_streamed, cx, cz)
                                && !is_within_cylindrical_u16(old_center, old_inner, cx, cz)
                                && !is_within_cylindrical_u16(new_center, clamped_outer, cx, cz)
                            {
                                to_unload.push(Vector2::new(cx, cz));
                            }
                        }
                    }
                }
                if dz != 0 {
                    let z_range = if dz > 0 {
                        (old_center.y - r)..=(old_center.y - r + dz + 3)
                    } else {
                        (old_center.y + r + dz - 3)..=(old_center.y + r)
                    };
                    for cz in z_range {
                        for cx in (old_center.x - r)..=(old_center.x + r) {
                            if is_within_cylindrical_u16(old_center, old_streamed, cx, cz)
                                && !is_within_cylindrical_u16(old_center, old_inner, cx, cz)
                                && !is_within_cylindrical_u16(new_center, clamped_outer, cx, cz)
                            {
                                to_unload.push(Vector2::new(cx, cz));
                            }
                        }
                    }
                }
            }

            if self.sent_discs.len() >= MAX_SENT_DISCS {
                self.sent_discs.pop_front();
            }
            self.sent_discs.push_back((old_center, old_streamed));
        }

        let max_overlap = i64::from(clamped_outer) * 2 + 8;
        self.sent_discs.retain(|&(disc_center, _)| {
            (i64::from(disc_center.x) - i64::from(new_center.x)).abs() <= max_overlap
                && (i64::from(disc_center.y) - i64::from(new_center.y)).abs() <= max_overlap
        });

        self.center = new_center;
        self.inner_radius = new_inner;
        self.outer_radius = clamped_outer;
        self.current_group_ring = (new_inner / 4).saturating_sub(1);
        self.max_group_ring = (clamped_outer / 4) + 2;
        self.ring_cursor = 0;
        self.done = clamped_outer <= new_inner;

        to_unload
    }

    #[inline]
    fn was_previously_sent(&self, cx: i32, cz: i32) -> bool {
        self.sent_discs
            .iter()
            .any(|&(disc_center, disc_r)| is_within_cylindrical_u16(disc_center, disc_r, cx, cz))
    }

    pub fn take_next_batch(&mut self) -> Option<Vec<Vector2<i32>>> {
        if self.done {
            return None;
        }

        let center_gx = self.center.x >> 2;
        let center_gz = self.center.y >> 2;
        let mut batch = Vec::with_capacity(16);

        let mut scanned_groups = 0u32;
        while self.current_group_ring <= self.max_group_ring && scanned_groups < 256 {
            let ring = i32::from(self.current_group_ring);
            let ring_len = if ring == 0 { 1 } else { (ring as u32) * 8 };
            let (dgx, dgz) = ring_offset(ring, self.ring_cursor);

            self.ring_cursor += 1;
            if self.ring_cursor >= ring_len {
                self.ring_cursor = 0;
                self.current_group_ring += 1;
            }
            scanned_groups += 1;

            let base_x = (center_gx + dgx) << 2;
            let base_z = (center_gz + dgz) << 2;

            for lx in 0..4 {
                for lz in 0..4 {
                    let cx = base_x + lx;
                    let cz = base_z + lz;
                    if !is_within_cylindrical_u16(self.center, self.inner_radius, cx, cz)
                        && is_within_cylindrical_u16(self.center, self.outer_radius, cx, cz)
                        && !self.was_previously_sent(cx, cz)
                    {
                        batch.push(Vector2::new(cx, cz));
                    }
                }
            }

            if !batch.is_empty() {
                return Some(batch);
            }
        }

        if self.current_group_ring > self.max_group_ring {
            self.done = true;
        }
        None
    }

    pub fn try_take_batch_for_dispatch(&mut self) -> Option<(Vec<Vector2<i32>>, Arc<AtomicUsize>)> {
        if self.done || self.in_flight.load(Ordering::Acquire) >= MAX_HORIZON_IN_FLIGHT {
            return None;
        }
        let coords = self.take_next_batch()?;
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        Some((coords, self.in_flight.clone()))
    }
}

pub fn dispatch_horizon_batch(
    player: Arc<Player>,
    world: Arc<World>,
    coords: Vec<Vector2<i32>>,
    epoch: u32,
    version: JavaMinecraftVersion,
    in_flight: Arc<AtomicUsize>,
) {
    let Some(server) = world.server.upgrade() else {
        in_flight.fetch_sub(1, Ordering::AcqRel);
        return;
    };

    server.spawn_task(async move {
        let _guard = InFlightGuard(in_flight);

        if player.chunk_send_epoch.load(Ordering::Relaxed) != epoch {
            return;
        }

        let ClientPlatform::Java(java_client) = player.client.as_ref() else {
            return;
        };

        let loaded = world.level.fetch_or_generate_horizon_chunks(coords).await;
        if loaded.is_empty() || player.chunk_send_epoch.load(Ordering::Relaxed) != epoch {
            return;
        }

        let use_compact =
            java_client.extension_flags & crate::net::java::compact_chunk::CAPABILITY != 0;

        if use_compact {
            let encoded = tokio::task::spawn_blocking(move || {
                let chunk_refs: Vec<_> = loaded.iter().map(|(_, c)| c.as_ref()).collect();
                let mut logical_shapes = Vec::new();
                let payload =
                    crate::net::java::compact_chunk::serialize_compact_chunk_batch_packet(
                        &chunk_refs,
                        CURRENT_MC_VERSION,
                        Some(&mut logical_shapes),
                    )
                    .ok()?;
                Some((loaded.len(), Bytes::from(payload), logical_shapes))
            })
            .await
            .ok()
            .flatten();

            let Some((count, payload, logical_shapes)) = encoded else {
                return;
            };
            if player.chunk_send_epoch.load(Ordering::Relaxed) != epoch {
                return;
            }
            send_compact_horizon_payload(
                &player,
                java_client,
                version,
                count,
                payload,
                &logical_shapes,
            );
        } else {
            let encoded =
                tokio::task::spawn_blocking(move || encode_vanilla_horizon_chunks(&loaded))
                    .await
                    .unwrap_or_default();

            if encoded.is_empty() || player.chunk_send_epoch.load(Ordering::Relaxed) != epoch {
                return;
            }
            send_vanilla_horizon_payloads(&player, java_client, version, encoded);
        }
    });
}

fn encode_vanilla_horizon_chunks(
    loaded: &[(Vector2<i32>, SyncChunk)],
) -> Vec<(
    Bytes,
    Vec<crate::net::java::logical_shapes::SectionSnapshot>,
)> {
    loaded
        .par_iter()
        .filter_map(|(_, chunk)| {
            let mut buf = Vec::with_capacity(16 * 1024);
            buf.write_var_int(&VarInt(CChunkData::to_id(CURRENT_MC_VERSION)))
                .ok()?;
            let mut logical_shapes = Vec::new();
            crate::net::java::chunk_data::v1_18::write_chunk_data_with_shapes(
                chunk,
                &mut buf,
                CURRENT_MC_VERSION,
                Some(&mut logical_shapes),
            )
            .ok()?;
            Some((Bytes::from(buf), logical_shapes))
        })
        .collect()
}

fn send_compact_horizon_payload(
    player: &Player,
    java_client: &JavaClient,
    version: JavaMinecraftVersion,
    count: usize,
    payload: Bytes,
    logical_shapes: &[crate::net::java::logical_shapes::SectionSnapshot],
) {
    let batch_framed = version >= JavaMinecraftVersion::V_1_20_2;
    if batch_framed && !java_client.try_send_packet(&CChunkBatchStart) {
        return;
    }

    let sent = if java_client.try_enqueue_packet_data(payload) {
        if java_client.logical_shapes {
            for data in logical_shapes {
                crate::net::java::logical_shapes::send_snapshot(java_client, data);
            }
        }
        count
    } else {
        0
    };

    if batch_framed
        && java_client.try_send_packet(&CChunkBatchEnd::new(sent as u16))
        && let Ok(mut sender) = player.chunk_sender.lock()
    {
        sender.in_flight_batches = sender.in_flight_batches.saturating_add(1);
    }
}

fn send_vanilla_horizon_payloads(
    player: &Player,
    java_client: &JavaClient,
    version: JavaMinecraftVersion,
    encoded: Vec<(
        Bytes,
        Vec<crate::net::java::logical_shapes::SectionSnapshot>,
    )>,
) {
    let batch_framed = version >= JavaMinecraftVersion::V_1_20_2;
    if batch_framed && !java_client.try_send_packet(&CChunkBatchStart) {
        return;
    }

    let mut sent = 0u16;
    for (payload, logical_shapes) in encoded {
        if java_client.try_enqueue_packet_data(payload) {
            if java_client.logical_shapes {
                for data in &logical_shapes {
                    crate::net::java::logical_shapes::send_snapshot(java_client, data);
                }
            }
            sent = sent.saturating_add(1);
        }
    }

    if batch_framed
        && java_client.try_send_packet(&CChunkBatchEnd::new(sent))
        && let Ok(mut sender) = player.chunk_sender.lock()
    {
        sender.in_flight_batches = sender.in_flight_batches.saturating_add(1);
    }
}

pub fn send_horizon_unloads(client: &ClientPlatform, chunks: &[Vector2<i32>]) {
    if let ClientPlatform::Java(java_client) = client {
        for pos in chunks {
            java_client.try_send_packet(&CUnloadChunk::new(pos.x, pos.y));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustc_hash::FxHashSet;

    #[test]
    fn horizon_streamer_1024_and_2048_o1_memory_and_bounds() {
        assert!(std::mem::size_of::<HorizonStreamer>() <= 256);

        for &outer in &[64u16, 1024u16, 2048u16] {
            let center = Vector2::new(100, -200);
            let mut streamer = HorizonStreamer::new(center, RESIDENT_VIEW_DISTANCE_CAP, outer);
            let mut seen = FxHashSet::default();
            let mut batches = 0;
            while batches < 500 && !streamer.is_done() {
                if let Some(batch) = streamer.take_next_batch() {
                    assert!(batch.len() <= 16);
                    let g0 = (batch[0].x >> 2, batch[0].y >> 2);
                    for pos in batch {
                        assert_eq!((pos.x >> 2, pos.y >> 2), g0);
                        assert!(!is_within_cylindrical_u16(
                            center,
                            RESIDENT_VIEW_DISTANCE_CAP,
                            pos.x,
                            pos.y
                        ));
                        assert!(is_within_cylindrical_u16(center, outer, pos.x, pos.y));
                        assert!(seen.insert(pos));
                    }
                    batches += 1;
                }
            }
            assert!(batches > 0);
        }
    }

    #[test]
    fn horizon_streamer_movement_skips_already_sent_and_unloads_trailing() {
        let mut streamer = HorizonStreamer::new(Vector2::new(0, 0), 32, 1024);
        let mut streamed = 0;
        while streamed < 3000 {
            if let Some(batch) = streamer.take_next_batch() {
                streamed += batch.len();
            }
        }
        assert!(streamer.completed_chunk_radius() > 32);

        let _unloaded = streamer.update(Vector2::new(1, 0), 32, 1024);
        assert_eq!(streamer.sent_discs.len(), 1);
        let (old_center, old_r) = streamer.sent_discs[0];
        if let Some(batch) = streamer.take_next_batch() {
            for pos in batch {
                assert!(!is_within_cylindrical_u16(old_center, old_r, pos.x, pos.y));
            }
        }
    }
}
