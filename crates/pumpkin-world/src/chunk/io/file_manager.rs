use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures::future::join_all;
use pumpkin_data::chunk::ChunkStatus;
use pumpkin_util::math::vector2::Vector2;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use tokio::sync::{OnceCell, mpsc};
use tracing::error;
use xxhash_rust::xxh64::xxh64;

use crate::{
    chunk::{
        ChunkData, ChunkReadingError, ChunkWritingError,
        format::{
            anvil::{AnvilRegion, CHUNK_COUNT, SingleChunkDataSerializer},
            linear::LinearV2File,
            pump::PumpFile,
        },
    },
    entity_uuid_ledger::{EntityUuidLedger, EntityUuids},
    level::LevelFolder,
};

use super::{FileIO, LoadedData, RegionFile, region_chunk_index, region_of, run_blocking};

/// A region nobody touched for this long is closed, once its staged chunks are written.
const REGION_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
type ChunkDecoder<D> = fn(&bytes::Bytes, Vector2<i32>) -> Result<D, ChunkReadingError>;
#[cfg(test)]
pub(crate) type DirtySavePause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

pub(crate) trait PathFromLevelFolder {
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf;
}

struct RegionState<R> {
    file: R,
    staged_since: Option<Instant>,
    unsynced_uuids: FxHashMap<Vector2<i32>, EntityUuids>,
}

struct RegionEntry<R, D> {
    path: PathBuf,
    entity_uuids: Option<Arc<EntityUuidLedger>>,
    region: Vector2<i32>,
    pending: Mutex<FxHashMap<usize, Arc<D>>>,
    save_lock: tokio::sync::Mutex<()>,
    state: OnceCell<RwLock<RegionState<R>>>,
    /// xxh64 of the NBT last read or staged for each chunk, 0 when unknown. Saving a chunk whose
    /// NBT hashes the same is skipped, which catches chunks marked dirty without a real change.
    hashes: Box<[AtomicU64]>,
    /// Milliseconds since the manager was created.
    last_used: AtomicU64,
}

impl<R: RegionFile, D> RegionEntry<R, D> {
    fn new(
        now: u64,
        path: PathBuf,
        region: Vector2<i32>,
        entity_uuids: Option<Arc<EntityUuidLedger>>,
    ) -> Self {
        Self {
            path,
            entity_uuids,
            region,
            pending: Mutex::new(FxHashMap::default()),
            save_lock: tokio::sync::Mutex::new(()),
            state: OnceCell::new(),
            hashes: (0..CHUNK_COUNT).map(|_| AtomicU64::new(0)).collect(),
            last_used: AtomicU64::new(now),
        }
    }

    async fn open(&self) -> Result<(), ChunkReadingError> {
        self.state
            .get_or_try_init(|| async {
                let path = self.path.clone();
                let region = self.region;
                let file = run_blocking(move || R::open(&path, region))
                    .await
                    .map_err(|_| {
                        ChunkReadingError::IoError(std::io::Error::other("region open task failed"))
                    })??;
                Ok(RwLock::new(RegionState {
                    file,
                    staged_since: None,
                    unsynced_uuids: FxHashMap::default(),
                }))
            })
            .await
            .map(|_| ())
    }

    /// Only valid after `open` succeeded.
    fn state(&self) -> Option<&RwLock<RegionState<R>>> {
        self.state.get()
    }

    fn has_staged(&self) -> bool {
        let pending = !self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        pending
            || self.state().is_some_and(|state| {
                state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .has_pending_flush()
            })
    }

    fn flush(&self, sync: bool, only_due: bool) -> std::io::Result<()> {
        let Some(state) = self.state() else {
            return Ok(());
        };
        let mut state = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if only_due
            && state
                .staged_since
                .is_none_or(|since| since.elapsed() < R::FLUSH_DELAY)
        {
            return Ok(());
        }
        // The periodic writer must sync deferred payloads and acknowledge identity
        // changes even in formats that stage immediately.
        let sync = sync || only_due && state.has_pending_sync();
        self.flush_state(&mut state, sync)
    }

    fn flush_state(&self, state: &mut RegionState<R>, sync: bool) -> std::io::Result<()> {
        state.file.flush(sync)?;
        if sync && let Some(index) = &self.entity_uuids {
            for (pos, ids) in state.unsynced_uuids.drain() {
                index.acknowledge(pos, ids);
            }
        }
        if !state.has_pending_sync() {
            state.staged_since = None;
        }
        Ok(())
    }

    fn stage_entity_uuids(&self, state: &mut RegionState<R>, pos: Vector2<i32>, ids: EntityUuids) {
        if let Some(index) = &self.entity_uuids
            && (index.stage(pos, &ids) || state.unsynced_uuids.contains_key(&pos))
        {
            state.unsynced_uuids.insert(pos, ids);
            state.staged_since.get_or_insert_with(Instant::now);
        }
    }
}

impl<R: RegionFile> RegionState<R> {
    fn has_pending_sync(&self) -> bool {
        self.file.has_pending_sync() || !self.unsynced_uuids.is_empty()
    }

    fn has_pending_flush(&self) -> bool {
        self.file.has_staged() || self.has_pending_sync()
    }
}

type EntityEncoder<D> = fn(&D) -> (bytes::Bytes, EntityUuids);

impl<R: RegionFile, D: SingleChunkDataSerializer> RegionEntry<R, D> {
    async fn read_pending(
        &self,
        chunks: &mut Vec<Vector2<i32>>,
        decode: ChunkDecoder<D>,
    ) -> Vec<LoadedData<Arc<D>, ChunkReadingError>> {
        let pending_chunks = {
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut pending_chunks = Vec::new();
            chunks.retain(|pos| {
                pending.get(&region_chunk_index(*pos)).is_none_or(|chunk| {
                    pending_chunks.push((*pos, chunk.clone()));
                    false
                })
            });
            pending_chunks
        };
        if pending_chunks.is_empty() {
            return Vec::new();
        }
        let positions: Vec<_> = pending_chunks.iter().map(|(pos, _)| *pos).collect();
        run_blocking(move || {
            pending_chunks
                .into_par_iter()
                .map(|(pos, chunk)| {
                    // Loading consumes entity and block-entity NBT; keep the retry source intact.
                    let loaded = R::serialize_chunk(&*chunk)
                        .map_err(|err| {
                            ChunkReadingError::IoError(std::io::Error::other(err.to_string()))
                        })
                        .and_then(|nbt| decode(&nbt, pos));
                    match loaded {
                        Ok(chunk) => LoadedData::Loaded(Arc::new(chunk)),
                        Err(err) => LoadedData::Error((pos, err)),
                    }
                })
                .collect()
        })
        .await
        .unwrap_or_else(|err| {
            positions
                .into_iter()
                .map(|pos| {
                    LoadedData::Error((
                        pos,
                        ChunkReadingError::IoError(std::io::Error::other(err.to_string())),
                    ))
                })
                .collect()
        })
    }

    async fn save_pending(
        self: &Arc<Self>,
        config: R::Config,
        encode_entities: Option<EntityEncoder<D>>,
    ) -> Result<(), ChunkWritingError> {
        let _save = self.save_lock.lock().await;
        if self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            return Ok(());
        }
        self.open().await.map_err(|err| match err {
            ChunkReadingError::IoError(err) => ChunkWritingError::IoError(err),
            err => ChunkWritingError::IoError(std::io::Error::other(err.to_string())),
        })?;
        let chunks = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let retry = chunks.clone();
        let entry = self.clone();
        let result = run_blocking(move || {
            let encoded: Vec<_> = chunks
                .into_par_iter()
                .map(|(index, chunk)| {
                    // A mutation during serialization must mark the chunk dirty again.
                    chunk.mark_dirty(false);
                    let (nbt, identities) = if let Some(encode) = encode_entities {
                        let (nbt, ids) = encode(&chunk);
                        let (x, z) = chunk.position();
                        let pos = Vector2::new(x, z);
                        if region_of(pos) != entry.region || region_chunk_index(pos) != index {
                            return Err(ChunkWritingError::IoError(std::io::Error::other(
                                "saved entity chunk position does not match its region slot",
                            )));
                        }
                        (nbt, Some((pos, ids)))
                    } else {
                        let nbt = R::serialize_chunk(&*chunk).map_err(|err| {
                            ChunkWritingError::ChunkSerializingError(err.to_string())
                        })?;
                        (nbt, None)
                    };
                    let hash = xxh64(&nbt, 0);
                    if entry.hashes[index].load(Ordering::Relaxed) == hash {
                        return Ok(None);
                    }
                    R::encode_chunk(nbt, &config)
                        .map(|chunk| Some((index, hash, chunk, identities)))
                })
                .collect();
            let Some(state) = entry.state() else {
                return Ok(());
            };
            let mut state = state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut error = None;
            let mut staged = false;
            for chunk in encoded {
                match chunk {
                    Ok(Some((index, hash, chunk, identities))) => {
                        if let Some((pos, ids)) = identities {
                            entry.stage_entity_uuids(&mut state, pos, ids);
                        }
                        state.file.stage_chunk(index, chunk);
                        entry.hashes[index].store(hash, Ordering::Relaxed);
                        staged = true;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error.get_or_insert(err);
                    }
                }
            }
            if staged {
                state.staged_since.get_or_insert_with(Instant::now);
                if R::FLUSH_DELAY.is_zero() {
                    entry
                        .flush_state(&mut state, false)
                        .map_err(ChunkWritingError::IoError)?;
                }
            }
            error.map_or(Ok(()), Err)
        })
        .await
        .unwrap_or_else(|_| {
            Err(ChunkWritingError::IoError(std::io::Error::other(
                "chunk save task failed",
            )))
        });
        if result.is_err() {
            self.requeue_failed_batch(retry);
        }
        result
    }

    fn requeue_failed_batch(&self, chunks: FxHashMap<usize, Arc<D>>) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (index, chunk) in chunks {
            chunk.mark_dirty(true);
            // A later save may already have queued a newer chunk at this position.
            pending.entry(index).or_insert(chunk);
        }
    }
}

/// Loads and saves chunks of one storage (block chunks or entity chunks) through a cache of open
/// region files.
///
/// Saving only touches the chunks that changed: the region stays open between saves, chunks
/// whose NBT did not change are skipped, and the region format decides how much of the file a
/// flush rewrites. All file access and compression runs on blocking or Rayon threads.
pub struct ChunkFileManager<R: RegionFile, D> {
    regions: Mutex<RegionCache<R, D>>,
    config: R::Config,
    created: Instant,
    entity_uuids: Option<Arc<EntityUuidLedger>>,
    encode_entities: Option<EntityEncoder<D>>,
    #[cfg(test)]
    pause_dirty_save: Mutex<Option<DirtySavePause>>,
}

type RegionCache<R, D> = FxHashMap<Vector2<i32>, Arc<RegionEntry<R, D>>>;

fn region_file_position(name: &str) -> Option<Vector2<i32>> {
    let mut parts = name.strip_prefix("r.")?.split('.');
    let x = parts.next()?.parse().ok()?;
    let z = parts.next()?.parse().ok()?;
    Some(Vector2::new(x, z))
}

impl<R: RegionFile, D: SingleChunkDataSerializer> ChunkFileManager<R, D> {
    pub fn new(config: R::Config) -> Self {
        Self {
            regions: Mutex::new(FxHashMap::default()),
            config,
            created: Instant::now(),
            entity_uuids: None,
            encode_entities: None,
            #[cfg(test)]
            pause_dirty_save: Mutex::new(None),
        }
    }

    pub(crate) fn with_entity_index(
        mut self,
        index: Arc<EntityUuidLedger>,
        encode: EntityEncoder<D>,
    ) -> Self {
        self.entity_uuids = Some(index);
        self.encode_entities = Some(encode);
        self
    }

    /// Enumerate saved or staged chunks without reading chunk payloads.
    async fn generated_positions(
        &self,
        folder: &LevelFolder,
    ) -> Result<Vec<Vector2<i32>>, ChunkReadingError>
    where
        D: PathFromLevelFolder,
    {
        let mut regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect::<Vec<_>>();
        match tokio::fs::read_dir(&folder.region_folder).await {
            Ok(mut files) => {
                while let Some(entry) = files
                    .next_entry()
                    .await
                    .map_err(ChunkReadingError::IoError)?
                {
                    let name = entry.file_name();
                    if let Some(region) = name.to_str().and_then(region_file_position)
                        && name == R::file_name(region).as_str()
                    {
                        regions.push(region);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(ChunkReadingError::IoError(error)),
        }
        regions.sort_unstable_by_key(|region| (region.x, region.y));
        regions.dedup();
        let mut generated = Vec::new();
        for region in regions {
            let Some((x, z)) = region.x.checked_mul(32).zip(region.y.checked_mul(32)) else {
                continue;
            };
            let entry = self.entry(region, D::file_path(folder, &R::file_name(region)));
            entry.open().await?;
            let save = entry.save_lock.lock().await;
            let pending = entry
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = entry.state() {
                let state = state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (index, offsets) in (0..32)
                    .flat_map(|dz| (0..32).map(move |dx| (dx, dz)))
                    .enumerate()
                {
                    if pending.contains_key(&index) || state.file.has_chunk(index) {
                        generated.push(Vector2::new(x + offsets.0, z + offsets.1));
                    }
                }
            }
            drop(pending);
            drop(save);
            drop(entry);
            self.evict();
        }
        Ok(generated)
