use super::chunk_state::{Chunk, StagedChunkEnum};
use super::generation_cache::Cache;
use super::{ChunkPos, IOLock};
use crate::ProtoChunk;
use crate::chunk::format::LightContainer;
use crate::chunk::io::LoadedData::Loaded;
use crate::chunk::io::{FileIO, LoadedData, run_blocking};
use crate::level::Level;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::chunk::ChunkStatus;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, error, warn};

pub enum RecvChunk {
    IO(Chunk),
    Generation(Cache),
    GenerationFailure {
        pos: ChunkPos,
        stage: StagedChunkEnum,
        error: String,
    },
}

/// Checks if a chunk needs relighting based on the current lighting configuration
/// Returns true if the chunk has uniform lighting (from full/dark mode) but the server
/// is now running in default mode (which needs proper lighting calculation)
fn needs_relighting(chunk: &crate::chunk::ChunkData, config: LightingEngineConfig) -> bool {
    if config != LightingEngineConfig::Default {
        return false;
    }

    // If the chunk says it's already lit, believe it.
    if chunk.light_populated.load(Relaxed) {
        return false;
    }

    let engine = chunk
        .light_engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Scan for any complex lighting data
    let has_complex_light = engine.sky_light.iter().any(|lc| match lc {
        LightContainer::Full(data) => data.iter().any(|&b| b != 0x00 && b != 0xFF),
        LightContainer::Empty(val) | LightContainer::Uniform(val) => *val != 0 && *val != 15,
    }) || engine.block_light.iter().any(|lc| match lc {
        LightContainer::Full(data) => data.iter().any(|&b| b != 0x00 && b != 0xFF),
        LightContainer::Empty(val) | LightContainer::Uniform(val) => *val != 0 && *val != 15,
    });

    // If it has complex light, we don't need to relight.
    !has_complex_light
}

fn load_proto_chunk(chunk: &crate::chunk::ChunkData, level: &Level) -> ProtoChunk {
    ProtoChunk::from_chunk_data(chunk, &level.world_gen())
}

fn process_loaded_chunk(chunk: Arc<crate::chunk::ChunkData>, level: &Level) -> Chunk {
    let pos = ChunkPos::new(chunk.x, chunk.z);
    if chunk.status == ChunkStatus::Full {
        let needs_relight = needs_relighting(&chunk, level.lighting_config);
        if needs_relight {
            debug!(
                "Chunk {pos:?} has uniform lighting, downgrading to Features stage for relighting"
            );

            let mut proto = load_proto_chunk(&chunk, level);

            // Clear all lighting data
            let section_count = (proto.height() as usize) / 16;
            proto.light.sky_light = (0..section_count)
                .map(|_| LightContainer::new_empty(15))
                .collect();
            proto.light.block_light = (0..section_count)
                .map(|_| LightContainer::new_empty(0))
                .collect();
            proto.stage = StagedChunkEnum::Features;
            Chunk::Proto(Box::new(proto))
        } else {
            Chunk::Level(chunk)
        }
    } else {
        let proto = load_proto_chunk(&chunk, level);
        Chunk::Proto(Box::new(proto))
    }
}

pub async fn io_read_work(
    recv: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Vec<ChunkPos>>>>,
    send: crossbeam::channel::Sender<(ChunkPos, RecvChunk)>,
    level: Arc<Level>,
    lock: IOLock,
) {
    debug!("io read thread start");

    // Cleaner loop and async recv
    let mut quarantined_regions = rustc_hash::FxHashSet::<(i32, i32)>::default();
    loop {
        let batch = {
            let mut lock_rx = recv.lock().await;
            lock_rx.recv().await
        };
        let Some(batch) = batch else {
            break;
        };
        for pos in &batch {
            // Lock handling
            loop {
                let notified = lock.1.notified();
                if !lock
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(pos)
                {
                    break;
                }
                notified.await;
            }
        }

        let (t_send, mut t_recv) = tokio::sync::mpsc::channel(1000);

        let batch_len = batch.len();
        let level_clone = level.clone();

        let fetch_task = tokio::spawn(async move {
            level_clone
                .chunk_saver
                .fetch_chunks(&level_clone.level_folder, &batch, t_send)
                .await;
        });

        for _ in 0..batch_len {
            let Some(data) = t_recv.recv().await else {
                break;
            };

            match data {
                Loaded(chunk) => {
                    let pos = ChunkPos::new(chunk.x, chunk.z);
                    let level = level.clone();
                    let result = run_blocking(move || process_loaded_chunk(chunk, &level)).await;
                    let received = match result {
                        Ok(processed) => RecvChunk::IO(processed),
                        Err(err) => RecvChunk::GenerationFailure {
                            pos,
                            stage: StagedChunkEnum::Empty,
                            error: err.to_string(),
                        },
                    };
                    if send.send((pos, received)).is_err() {
                        break;
                    }
                }
                LoadedData::Missing(pos) => {
                    if send
                        .send((
                            pos,
                            RecvChunk::IO(Chunk::Proto(Box::new(ProtoChunk::new(
                                pos.x,
                                pos.y,
                                &level.world_gen(),
                            )))),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
                LoadedData::Error((pos, err)) => {
                    handle_chunk_read_error(pos, &err, &level, &mut quarantined_regions).await;
                    if send
                        .send((
                            pos,
                            RecvChunk::IO(Chunk::Proto(Box::new(ProtoChunk::new(
                                pos.x,
                                pos.y,
                                &level.world_gen(),
                            )))),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = fetch_task.await;
    }
    debug!("io read thread stop");
}

/// How often the writer checks for region files with chunks waiting to be written.
const REGION_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) enum WriteRequest {
    Chunks(Vec<(ChunkPos, Chunk)>),
    Flush(tokio::sync::oneshot::Sender<Result<(), String>>),
}

pub(crate) async fn io_write_work(
    mut recv: tokio::sync::mpsc::Receiver<WriteRequest>,
    level: Arc<Level>,
    lock: IOLock,
) {
    let mut last_flush = Instant::now();
    loop {
        // Don't check cancel_token here (keep saving chunks)
        let received = tokio::time::timeout(REGION_FLUSH_INTERVAL, recv.recv()).await;
        if last_flush.elapsed() >= REGION_FLUSH_INTERVAL {
            level.flush_due_regions().await;
            last_flush = Instant::now();
        }
        let data = match received {
            Ok(Some(WriteRequest::Chunks(data))) => data,
            Ok(Some(WriteRequest::Flush(reply))) => {
                let _ = reply.send(level.flush_saved_regions().await);
                continue;
            }
            Ok(None) => break,
            Err(_) => continue,
        };
        // debug!("io write thread receive chunks size {}", data.len());
        let positions = data.iter().map(|(pos, _)| *pos).collect::<Vec<_>>();
        let level_for_upgrade = level.clone();
        let upgrade_result = run_blocking(move || {
            let mut vec = Vec::with_capacity(data.len());
            for (pos, chunk) in data {
                match chunk {
                    Chunk::Level(chunk) => {
                        level_for_upgrade.record_chunk_lod(&chunk);
                        vec.push((pos, chunk));
                    }
                    Chunk::Proto(chunk) => {
                        let mut temp = Chunk::Proto(chunk);
                        temp.upgrade_to_level_chunk(
                            &level_for_upgrade.dimension,
                            &level_for_upgrade.lighting_config,
                        );
                        let Chunk::Level(chunk) = temp else { panic!() };
                        level_for_upgrade.record_chunk_lod(&chunk);
                        vec.push((pos, chunk));
                    }
                }
            }
            vec
        })
        .await;
        let upgrade_failed = match upgrade_result {
            Ok(vec) => {
                if let Err(e) = level
                    .chunk_saver
                    .save_chunks(&level.level_folder, vec)
                    .await
                {
                    error!("Failed to save chunks: {:?}", e);
                }
                false
            }
            Err(_) => true,
        };

        {
            let mut data = lock
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for i in positions {
                match data.entry(i) {
                    Entry::Occupied(mut entry) => {
                        let rc = entry.get_mut();
                        if *rc <= 1 {
                            entry.remove();
                        } else {
                            *rc -= 1;
                        }
                    }
                    Entry::Vacant(_) => {
                        warn!(
                            "io_write: attempted to release missing lock entry for {:?}",
                            i
                        );
                    }
                }
            }
        }
        lock.1.notify_waiters();

        if upgrade_failed {
            error!("Failed to upgrade chunks for saving");
            break;
        }
    }
}

pub fn run_generation(
    pos: ChunkPos,
    mut cache: Cache,
    stage: StagedChunkEnum,
    level: &Level,
) -> RecvChunk {
    let portal = level.world_portal.load_full();
    let Some(portal_ref) = portal.as_deref() else {
        error!("Chunk generation FAILED at {pos:?} ({stage:?}): World portal is not initialized");
        return RecvChunk::GenerationFailure {
            pos,
            stage,
            error: "World portal is not initialized".to_string(),
        };
    };
    // Run generation with panic catching
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Lighting can propagate into existing Level chunks in this cache.
        // Coordinate with runtime lighting without serializing proto-only jobs.
        let _lighting_guard = (stage == StagedChunkEnum::Lighting
            && level.lighting_config == LightingEngineConfig::Default
            && cache
                .chunks
                .iter()
                .any(|chunk| matches!(chunk, Chunk::Level(_))))
        .then(|| level.light_engine.lock_generation());
        cache.advance(
            stage,
            &level.world_gen(),
            portal_ref,
            &level.lighting_config,
        );
        cache // Return cache on success
    }));

    match result {
        Ok(cache) => RecvChunk::Generation(cache),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| {
                    payload
                        .downcast_ref::<String>()
                        .map(std::string::String::as_str)
                })
                .unwrap_or("Unknown panic payload");

            error!("Chunk generation FAILED at {pos:?} ({stage:?}): {msg}");

            RecvChunk::GenerationFailure {
                pos,
                stage,
                error: msg.to_string(),
            }
        }
    }
}

async fn handle_chunk_read_error(
    pos: ChunkPos,
    err: &impl std::fmt::Display,
    level: &Level,
    quarantined_regions: &mut rustc_hash::FxHashSet<(i32, i32)>,
) {
    let region = (pos.x >> 5, pos.y >> 5);
    if quarantined_regions.insert(region) {
        let region_folder = level.level_folder.region_folder.clone();
        let copied =
            run_blocking(move || quarantine_corrupt_region(&region_folder, region.0, region.1))
                .await
                .unwrap_or_default();
        if copied.is_empty() {
            error!(
                "Failed to load chunk ({}, {}) from disk ({err}); regenerating chunk",
                pos.x, pos.y
            );
        } else {
            error!(
                "Failed to load chunk ({}, {}) from disk ({err}); quarantined corrupt region file(s) {:?} and regenerating chunk",
                pos.x, pos.y, copied
            );
        }
    } else {
        error!(
            "Failed to load chunk ({}, {}) from disk ({err}); region ({}, {}) already quarantined, regenerating chunk",
            pos.x, pos.y, region.0, region.1
        );
    }
}

/// Copy any existing region files for `(region_x, region_z)` aside before a corrupt chunk is
/// regenerated, so the original on-disk bytes are preserved for recovery without blocking chunk
/// loading in an infinite retry loop.
fn quarantine_corrupt_region(region_folder: &Path, region_x: i32, region_z: i32) -> Vec<PathBuf> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut copied = Vec::new();
    for ext in ["pump", "mca", "linear"] {
        let src = region_folder.join(format!("r.{region_x}.{region_z}.{ext}"));
        if !src.is_file() {
            continue;
        }
        let mut dst = region_folder.join(format!("r.{region_x}.{region_z}.{ext}.corrupt.{ts}"));
        let mut suffix = 1u32;
        while dst.exists() {
            dst = region_folder.join(format!(
                "r.{region_x}.{region_z}.{ext}.corrupt.{ts}.{suffix}"
            ));
            suffix += 1;
        }
        match std::fs::copy(&src, &dst) {
            Ok(_) => copied.push(dst),
            Err(copy_err) => {
                warn!(
                    "Failed to copy corrupt region file {} to {}: {copy_err}",
                    src.display(),
                    dst.display()
                );
            }
        }
    }
    copied
}

#[cfg(test)]
mod corrupt_quarantine_tests {
    use super::quarantine_corrupt_region;

    #[test]
    fn quarantine_copies_corrupt_region_bytes_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let region_path = dir.path().join("r.-1.2.pump");
        let payload = b"corrupt-region-bytes";
        std::fs::write(&region_path, payload).unwrap();

        let copied1 = quarantine_corrupt_region(dir.path(), -1, 2);
        assert_eq!(copied1.len(), 1);
        assert_eq!(std::fs::read(&copied1[0]).unwrap(), payload);

        let copied2 = quarantine_corrupt_region(dir.path(), -1, 2);
        assert_eq!(copied2.len(), 1);
        assert_ne!(copied1[0], copied2[0]);
        assert_eq!(std::fs::read(&copied2[0]).unwrap(), payload);
    }
}
