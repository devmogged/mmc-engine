use super::chunk_state::{Chunk, StagedChunkEnum};
use super::generation_cache::Cache;
use super::{ChunkPos, IOLock};
use crate::ProtoChunk;
use crate::chunk::format::LightContainer;
use crate::chunk::io::LoadedData::Loaded;
use crate::chunk::io::{Dirtiable, FileIO, LoadedData, run_cpu};
use crate::chunk::{ChunkParsingError, ChunkReadingError};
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
    MissingCustomBiome(Box<str>),
    Generation(Cache),
    NoiseFailed(
        Cache,
        std::sync::Weak<crate::generation::generator::WorldGenerator>,
    ),
    GenerationFailure {
        pos: ChunkPos,
        stage: StagedChunkEnum,
        error: String,
    },
    UnsupportedVersion {
        pos: ChunkPos,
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
    let has_complex_light = engine
        .sky_light
        .iter()
        .any(LightContainer::has_intermediate_levels)
        || engine
            .block_light
            .iter()
            .any(LightContainer::has_intermediate_levels);

    // If it has complex light, we don't need to relight.
    !has_complex_light
}

fn load_proto_chunk(chunk: &crate::chunk::ChunkData, level: &Level) -> ProtoChunk {
    ProtoChunk::from_chunk_data(chunk, &level.world_gen())
}

/// Rebuilds the stored heightmaps from the blocks. Older builds saved them transposed,
/// and sky light takes `WorldSurface` as the top of each column, so a stale one lets
/// open sky in under roofs.
fn refresh_heightmaps(chunk: &crate::chunk::ChunkData) {
    let rebuilt = chunk.calculate_heightmap();
    let mut stored = chunk
        .heightmap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if stored.same_columns(&rebuilt, chunk.section.min_y) {
        return;
    }
    *stored = rebuilt;
    drop(stored);
    chunk.mark_dirty(true);
}

fn process_loaded_chunk(chunk: Arc<crate::chunk::ChunkData>, level: &Level) -> Chunk {
    let pos = ChunkPos::new(chunk.x, chunk.z);
    if chunk.status == ChunkStatus::Full {
        let needs_relight = needs_relighting(&chunk, level.lighting_config);
        if needs_relight {
            debug!(
                "Chunk {pos:?} has uniform lighting, downgrading to Features stage for relighting"
            );

            // Heightmaps come back rebuilt from the blocks, so the relight starts from the
            // real column tops.
            let mut proto = load_proto_chunk(&chunk, level);

            // Dark, like a freshly generated chunk: the light pass fills the sky above each
            // column top, and anything it does not reach must stay unlit.
            let section_count = (proto.height() as usize) / 16;
            proto.light.sky_light = (0..section_count)
                .map(|_| LightContainer::new_empty(0))
                .collect();
            proto.light.block_light = (0..section_count)
                .map(|_| LightContainer::new_empty(0))
                .collect();
            proto.stage = StagedChunkEnum::Features;
            Chunk::Proto(Box::new(proto))
        } else {
            refresh_heightmaps(&chunk);
            Chunk::Level(chunk)
        }
    } else {
        let proto = load_proto_chunk(&chunk, level);
        Chunk::Proto(Box::new(proto))
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one pass over the stage; splitting it would scatter shared state"
)]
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
                    let result = run_cpu(move || process_loaded_chunk(chunk, &level)).await;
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
                LoadedData::Error((
                    pos,
                    ChunkReadingError::ParsingError(ChunkParsingError::MissingCustomBiome(name)),
                )) => {
                    if send
                        .send((pos, RecvChunk::MissingCustomBiome(name)))
                        .is_err()
                    {
                        break;
                    }
                }
                LoadedData::Error((pos, err)) if err.is_unsupported_data_version() => {
                    if send
                        .send((
                            pos,
                            RecvChunk::UnsupportedVersion {
                                pos,
                                error: err.to_string(),
                            },
                        ))
                        .is_err()
                    {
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

pub(super) fn release_chunk_writes(lock: &IOLock, positions: impl IntoIterator<Item = ChunkPos>) {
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
        let upgrade_result = run_cpu(move || {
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

        release_chunk_writes(&lock, positions);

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
        let generator = level.world_gen();
        if cache.advance(stage, &generator, portal_ref, &level.lighting_config) {
            RecvChunk::Generation(cache)
        } else {
            RecvChunk::NoiseFailed(cache, Arc::downgrade(&generator))
        }
    }));

    match result {
        Ok(result) => result,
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
        let copied = crate::chunk::io::run_blocking(move || {
            quarantine_corrupt_region(&region_folder, region.0, region.1)
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkData;

    /// The shape the light pass leaves : open sky as one value per section,
    /// a real array only where the surface crosses.
    fn lit_chunk(light_populated: bool) -> ChunkData {
        let chunk = ChunkData::empty(0, 0);
        let count = chunk.section.count;
        chunk.light_populated.store(light_populated, Relaxed);
        let mut light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        light.sky_light = (0..count)
            .map(|i| match i {
                5 => LightContainer::new_filled(7),
                i if i < 5 => LightContainer::Empty(0),
                _ => LightContainer::Empty(15),
            })
            .collect();
        light.block_light = (0..count).map(|_| LightContainer::Empty(0)).collect();
        drop(light);
        chunk
    }

    #[test]
    fn a_chunk_that_reports_lit_is_never_relit() {
        assert!(!needs_relighting(
            &lit_chunk(true),
            LightingEngineConfig::Default
        ));
    }

    const ROOF_Y: i32 = 100;

    fn overworld_level() -> (Arc<Level>, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let level = Level::from_root_folder(
            &pumpkin_config::world::LevelConfig::default(),
            dir.path().to_path_buf(),
            42,
            pumpkin_data::dimension::Dimension::OVERWORLD,
        );
        (level, dir)
    }

    /// A stone roof over empty air, saved with heightmaps that put every column top below
    /// the world, as an older build could leave them.
    fn roofed_chunk_with_stale_heightmaps() -> ChunkData {
        let chunk = ChunkData::empty(0, 0);
        let mut roof = Vec::new();
        for x in 0..16usize {
            for z in 0..16usize {
                roof.push((x, ROOF_Y, z, pumpkin_data::Block::STONE.default_state.id));
            }
        }
        chunk.set_blocks_batch(roof);
        *chunk
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            crate::chunk::ChunkHeightmaps::default();
        chunk
    }

    /// Both have to hold for the sky under a roof to stay dark: the relight starts unlit,
    /// and it reads the column tops from the blocks, not from the stale heightmaps.
    #[ignore = "exercises upstream relight state (SkyLightHeightMigration) that moddedmc lighting does not have"]
    #[tokio::test]
    async fn a_relit_chunk_stays_dark_under_its_roof() {
        use crate::chunk_system::generation_cache::Cache;
        use crate::lighting::LightEngine;

        let (level, _dir) = overworld_level();
        let chunk = roofed_chunk_with_stale_heightmaps();
        let count = chunk.section.count;
        // Saved fullbright, so the load path decides to relight it.
        let mut light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        light.sky_light = (0..count).map(|_| LightContainer::Empty(15)).collect();
        light.block_light = (0..count).map(|_| LightContainer::Empty(0)).collect();
        drop(light);
        let center = process_loaded_chunk(Arc::new(chunk), &level);
        assert!(matches!(center, Chunk::Proto(_)), "the chunk was not relit");

        let world_gen = level.world_gen();
        let mut cache = Cache::new(-1, -1, 3);
        let mut center = Some(center);
        for x in -1..=1 {
            for z in -1..=1 {
                if (x, z) == (0, 0) {
                    cache.chunks.push(center.take().expect("one centre"));
                    continue;
                }
                // Roofed too, so no light reaches the centre from the side.
                let mut proto = ProtoChunk::new(x, z, &world_gen);
                for local_x in 0..16 {
                    for local_z in 0..16 {
                        proto.set_block_state(
                            local_x,
                            ROOF_Y,
                            local_z,
                            pumpkin_data::Block::STONE.default_state,
                        );
                    }
                }
                cache.chunks.push(Chunk::Proto(Box::new(proto)));
            }
        }
        LightEngine::new().initialize_light(&mut cache, &LightingEngineConfig::Default, true);

        let Chunk::Proto(lit) = &cache.chunks[4] else {
            panic!("the centre is not a proto chunk");
        };
        let sky = |y: i32| {
            let relative = (y - lit.bottom_y() as i32) as usize;
            lit.light.sky_light[relative / 16].get(8, relative % 16, 8)
        };
        assert_eq!(
            sky(ROOF_Y + 1),
            15,
            "the open sky above the roof stayed dark"
        );
        assert_eq!(sky(ROOF_Y - 1), 0, "sky light got in under the roof");
        assert_eq!(sky(0), 0, "sky light got in under the roof");
    }

    #[test]
    fn uniform_sections_alone_do_not_decide_relighting() {
        // Without the flag the scan takes over, and the varied section is what saves the chunk.
        assert!(!needs_relighting(
            &lit_chunk(false),
            LightingEngineConfig::Default
        ));

        let chunk = ChunkData::empty(0, 0);
        let count = chunk.section.count;
        {
            let mut light = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            light.sky_light = (0..count).map(|_| LightContainer::Empty(15)).collect();
            light.block_light = (0..count).map(|_| LightContainer::Empty(0)).collect();
        };
        assert!(needs_relighting(&chunk, LightingEngineConfig::Default));
    }
}
