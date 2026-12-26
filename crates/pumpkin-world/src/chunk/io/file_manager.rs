use std::{
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::chunk::format::TerrainInfo;
use futures::future::join_all;
#[cfg(test)]
use pumpkin_data::chunk::ChunkStatus;
use pumpkin_util::math::vector2::Vector2;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use tokio::sync::{OnceCell, Semaphore, mpsc};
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
const REGION_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

// Share the expensive flush admission across dimensions and both region savers. Tokio's
// blocking pool and Rayon alone do not bound how many decoded regions can wait for encoding.
static REGION_FLUSH_ADMISSION: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(std::thread::available_parallelism().map_or(1, |cpus| cpus.get().min(2)))
});

async fn run_admitted_region_flush<T, F>(
    admission: &'static Semaphore,
    task: F,
) -> std::io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    // Acquire before spawning or taking the region state lock. Keep the permit inside
    // the blocking task: cancellation of its async waiter must not admit more work early.
    let permit = admission.acquire().await.map_err(std::io::Error::other)?;
    run_blocking(move || {
        let _permit = permit;
        task()
    })
    .await
    .map_err(std::io::Error::other)
}

type ChunkDecoder<D> = fn(&bytes::Bytes, Vector2<i32>) -> Result<D, ChunkReadingError>;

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

    fn has_pending_writes(&self, include_unsynced: bool) -> bool {
        let pending = !self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        pending
            || self.state().is_some_and(|state| {
                let state = state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.file.has_staged() || (include_unsynced && state.has_pending_sync())
            })
    }

    fn flush(&self, sync: bool, only_due: bool) -> std::io::Result<bool> {
        let Some(state) = self.state() else {
            return Ok(false);
        };
        let mut state = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if only_due
            && state
                .staged_since
                .is_none_or(|since| since.elapsed() < R::FLUSH_DELAY)
        {
            return Ok(false);
        }
        // The periodic writer must sync deferred payloads and acknowledge identity
        // changes even in formats that stage immediately.
        let sync = sync || only_due && state.has_pending_sync();
        self.flush_state(&mut state, sync)?;
        Ok(true)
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
            let chunks_vec: Vec<_> = chunks.into_iter().collect();
            let batch_size = chunks_vec.len().div_ceil(8).max(1);
            let encode_one = |(index, chunk): (usize, Arc<D>)| {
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
                    let nbt = R::serialize_chunk(&*chunk)
                        .map_err(|err| ChunkWritingError::ChunkSerializingError(err.to_string()))?;
                    (nbt, None)
                };
                let hash = xxh64(&nbt, 0);
                if entry.hashes[index].load(Ordering::Relaxed) == hash {
                    return Ok(None);
                }
                R::encode_chunk_with_hash(nbt, hash, &config)
                    .map(|chunk| Some((index, hash, chunk, identities)))
            };
            let encoded: Vec<_> = chunks_vec
                .into_par_iter()
                .with_min_len(batch_size)
                .map(encode_one)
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
    }

    fn now(&self) -> u64 {
        self.created.elapsed().as_millis() as u64
    }

    fn entry(&self, region: Vector2<i32>, path: PathBuf) -> Arc<RegionEntry<R, D>> {
        let now = self.now();
        let mut regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = regions.entry(region).or_insert_with(|| {
            Arc::new(RegionEntry::new(
                now,
                path,
                region,
                self.entity_uuids.clone(),
            ))
        });
        entry.last_used.store(now, Ordering::Relaxed);
        entry.clone()
    }

    fn entries(&self) -> Vec<Arc<RegionEntry<R, D>>> {
        self.regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    fn eviction_candidates(&self, require_synced: bool) -> Vec<Arc<RegionEntry<R, D>>> {
        let now = self.now();
        let idle_ms = REGION_IDLE_TIMEOUT.as_millis() as u64;
        let regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut closable: Vec<_> = regions
            .values()
            .filter(|entry| {
                Arc::strong_count(entry) == 1 && !entry.has_pending_writes(require_synced)
            })
            .map(|entry| (entry, entry.last_used.load(Ordering::Relaxed)))
            .collect();
        closable.sort_unstable_by_key(|(_, last_used)| *last_used);
        let over_capacity = regions.len().saturating_sub(R::CACHE_CAPACITY);
        closable
            .into_iter()
            .enumerate()
            .take_while(|(i, (_, last_used))| {
                *i < over_capacity || now.saturating_sub(*last_used) >= idle_ms
            })
            .map(|(_, (entry, _))| entry.clone())
            .collect()
    }

    fn close_flushed(&self, flushed: Vec<Arc<RegionEntry<R, D>>>) {
        if flushed.is_empty() {
            return;
        }
        let mut regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in flushed {
            // A writer can finish after the sync and before we re-acquire the cache.
            if Arc::strong_count(&entry) == 2 && !entry.has_pending_writes(true) {
                regions.remove(&entry.region);
            }
        }
        if regions.capacity() > regions.len().saturating_mul(2).max(16) {
            regions.shrink_to_fit();
        }
    }

    fn evict(&self) {
        self.close_flushed(self.eviction_candidates(true));
    }

    /// Drops all clean, unreferenced cached region entries immediately (used during idle heap trim).
    fn evict_all_clean(&self) {
        let mut regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        regions.retain(|_, entry| Arc::strong_count(entry) > 1 || entry.has_pending_writes(true));
        if regions.capacity() > regions.len().saturating_mul(2).max(16) {
            regions.shrink_to_fit();
        }
    }

    async fn sync_regions(&self, positions: &[Vector2<i32>]) -> Result<(), ChunkWritingError> {
        let regions: rustc_hash::FxHashSet<_> = positions.iter().copied().map(region_of).collect();
        let entries: Vec<_> = self
            .entries()
            .into_iter()
            .filter(|entry| regions.contains(&entry.region))
            .collect();
        self.flush_entries(&entries, true)
            .await
            .map(|_| ())
            .map_err(|err| ChunkWritingError::IoError(std::io::Error::other(err)))
    }

    async fn flush_entries(
        &self,
        entries: &[Arc<RegionEntry<R, D>>],
        sync: bool,
    ) -> Result<bool, String> {
        let mut first_err = None;
        let mut flushed_any = false;
        // Bound staging as well as the shared blocking flush pool. A large
        // world should never have to encode all its regions at once.
        for batch in entries.chunks(2) {
            let results = join_all(batch.iter().map(|entry| self.flush_entry(entry, sync))).await;
            for result in results {
                match result {
                    Ok(flushed) => flushed_any |= flushed,
                    Err(err) => {
                        error!("Failed writing region file: {err}");
                        first_err.get_or_insert(err);
                    }
                }
            }
        }
        first_err.map_or(Ok(flushed_any), Err)
    }

    async fn flush_entry(
        &self,
        entry: &Arc<RegionEntry<R, D>>,
        sync: bool,
    ) -> Result<bool, String> {
        // Synchronous flushes must cross save_lock even when another writer
        // has drained the pending map but has not finished staging its data.
        if !sync && !entry.has_pending_writes(true) {
            return Ok(false);
        }
        let saved = entry
            .save_pending(self.config.clone(), self.encode_entities)
            .await
            .map_err(|err| err.to_string());
        if sync && !entry.has_pending_writes(true) {
            return saved.map(|()| false);
        }

        let entry = Arc::clone(entry);
        let flushed = run_admitted_region_flush(&REGION_FLUSH_ADMISSION, move || {
            let flushed = entry.flush(sync, !sync)?;
            if flushed {
                crate::chunk::format::zstd::clear_compressor_pool();
                crate::chunk_system::schedule::reclaim_os_heap();
            }
            Ok::<_, std::io::Error>(flushed)
        })
        .await
        .and_then(std::convert::identity)
        .map_err(|err| err.to_string());
        saved.and(flushed)
    }
}

impl<R, D> ChunkFileManager<R, D>
where
    R: RegionFile,
    D: SingleChunkDataSerializer,
{
    async fn fetch_chunks_with<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Arc<D>, ChunkReadingError>>,
        decode: ChunkDecoder<D>,
        exact: bool,
    ) where
        D: PathFromLevelFolder,
    {
        let mut regions_chunks: FxHashMap<Vector2<i32>, Vec<Vector2<i32>>> = FxHashMap::default();
        for at in chunk_coords {
            regions_chunks.entry(region_of(*at)).or_default().push(*at);
        }

        let region_tasks = regions_chunks.into_iter().map(|(region, chunks)| {
            let stream = stream.clone();
            async move {
                let path = D::file_path(folder, &R::file_name(region));
                let entry = self.entry(region, path.clone());
                let save = entry.save_lock.lock().await;
                let mut disk_chunks = chunks;
                for loaded in entry.read_pending(&mut disk_chunks, decode).await {
                    if stream.send(loaded).await.is_err() {
                        return;
                    }
                }
                if disk_chunks.is_empty() {
                    return;
                }
                if let Err(err) = entry.open().await {
                    error!("Failed to open region file {}: {err}", path.display());
                    for pos in disk_chunks {
                        let err = ChunkReadingError::IoError(std::io::Error::other(
                            "region file could not be opened",
                        ));
                        if stream.send(LoadedData::Error((pos, err))).await.is_err() {
                            return;
                        }
                    }
                    return;
                }

                let read_entry = entry.clone();
                let Ok(raw_chunks) = run_blocking(move || {
                    let Some(state) = read_entry.state() else {
                        return Vec::new();
                    };
                    let state = state
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    disk_chunks
                        .into_iter()
                        .map(|pos| {
                            let index = region_chunk_index(pos);
                            let raw = if exact {
                                state.file.read_chunk_exact(index)
                            } else {
                                state.file.read_chunk(index)
                            };
                            (pos, raw)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                else {
                    error!("Region read task failed for {}", path.display());
                    return;
                };
                drop(save);

                let (tx, mut rx) = mpsc::channel(raw_chunks.len().max(1));
                rayon::spawn(move || {
                    raw_chunks.into_par_iter().for_each(|(pos, nbt)| {
                        let loaded = match nbt {
                            Ok(None) => LoadedData::Missing(pos),
                            Ok(Some(raw)) => match R::decode_chunk(raw) {
                                Err(err) => LoadedData::Error((pos, err)),
                                Ok(nbt) => {
                                    // Keep a hash a concurrent save already recorded.
                                    let _ = entry.hashes[region_chunk_index(pos)].compare_exchange(
                                        0,
                                        xxh64(&nbt, 0),
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                    );
                                    match decode(&nbt, pos) {
                                        Ok(chunk) => LoadedData::Loaded(Arc::new(chunk)),
                                        Err(err) => LoadedData::Error((pos, err)),
                                    }
                                }
                            },
                            Err(err) => LoadedData::Error((pos, err)),
                        };
                        let _ = tx.blocking_send(loaded);
                    });
                });

                while let Some(item) = rx.recv().await {
                    if stream.send(item).await.is_err() {
                        return;
                    }
                }
            }
        });

        join_all(region_tasks).await;
    }
}

impl<R, D> FileIO for ChunkFileManager<R, D>
where
    R: RegionFile,
    D: SingleChunkDataSerializer + PathFromLevelFolder,
{
    type Data = Arc<D>;

    async fn fetch_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Self::Data, ChunkReadingError>>,
    ) {
        self.fetch_chunks_with(folder, chunk_coords, stream, D::from_bytes, false)
            .await;
    }

    async fn save_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunks_data: Vec<(Vector2<i32>, Self::Data)>,
    ) -> Result<(), ChunkWritingError> {
        let mut entries = FxHashMap::default();
        for (pos, chunk) in chunks_data {
            if chunk.is_dirty() {
                let region = region_of(pos);
                let entry = entries.entry(region).or_insert_with(|| {
                    self.entry(region, D::file_path(folder, &R::file_name(region)))
                });
                entry
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(region_chunk_index(pos), chunk);
            }
        }

        let results = join_all(
            entries
                .values()
                .map(|entry| entry.save_pending(self.config.clone(), self.encode_entities)),
        )
        .await;
        results.into_iter().find(Result::is_err).unwrap_or(Ok(()))
    }

    async fn save_chunk_durable<'a>(
        &'a self,
        folder: &'a LevelFolder,
        pos: Vector2<i32>,
        chunk: Self::Data,
    ) -> Result<(), ChunkWritingError> {
        let region = region_of(pos);
        // Keep the entry alive across staging and sync, including when an
        // ordinary save drains our pending entry first.
        let entry = self.entry(region, D::file_path(folder, &R::file_name(region)));
        chunk.mark_dirty(true);
        entry
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(region_chunk_index(pos), chunk);
        entry
            .save_pending(self.config.clone(), self.encode_entities)
            .await?;
        run_admitted_region_flush(&REGION_FLUSH_ADMISSION, move || {
            entry.flush(true, false).map(|_| ())
        })
        .await
        .map_err(ChunkWritingError::IoError)?
        .map_err(ChunkWritingError::IoError)
    }

    async fn flush_due(&self) {
        let flushed_any = match self.flush_entries(&self.entries(), false).await {
            Ok(flushed) => flushed,
            Err(err) => {
                error!("Failed flushing due regions: {err}");
                false
            }
        };
        let candidates = self.eviction_candidates(false);
        if let Err(err) = self.flush_entries(&candidates, true).await {
            error!("Failed syncing idle regions: {err}");
        }
        self.close_flushed(candidates);
        if flushed_any {
            crate::chunk::format::zstd::clear_compressor_pool();
            crate::reclaim_os_heap_throttled();
        }
    }

    async fn flush_all(&self) -> Result<(), String> {
        let entries = self.entries();
        let result = self.flush_entries(&entries, true).await;
        self.close_flushed(entries);
        if matches!(result, Ok(true)) {
            crate::chunk::format::zstd::clear_compressor_pool();
            crate::reclaim_os_heap_throttled();
        }
        result.map(|_| ())
    }

    fn evict_idle(&self) {
        self.evict_all_clean();
    }

    async fn is_chunk_generated(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        let region = region_of(coord);
        let index = region_chunk_index(coord);
        let path = D::file_path(folder, &R::file_name(region));

        let cached = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&region)
            .cloned();

        let entry = if let Some(entry) = cached {
            if entry
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&index)
            {
                return true;
            }
            if entry.state().is_none() && !path.exists() {
                return false;
            }
            entry
        } else {
            if !path.exists() {
                return false;
            }
            self.entry(region, path)
        };

        let _save = entry.save_lock.lock().await;
        if entry
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&index)
        {
            return true;
        }
        if entry.open().await.is_err() {
            return false;
        }
        entry.state().is_some_and(|state| {
            state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .file
                .has_chunk(index)
        })
    }

    async fn delete_chunk(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        let region = region_of(coord);
        let index = region_chunk_index(coord);
        let path = D::file_path(folder, &R::file_name(region));

        let cached = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&region)
            .cloned();

        let entry = if let Some(entry) = cached {
            entry
        } else {
            if !path.exists() {
                return false;
            }
            self.entry(region, path.clone())
        };

        let _save = entry.save_lock.lock().await;
        let removed_pending = entry
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&index)
            .is_some();
        entry.hashes[index].store(0, Ordering::Relaxed);

        if entry.state().is_none() && !path.exists() {
            return removed_pending;
        }
        if let Err(err) = entry.open().await {
            error!("Failed to open region file {}: {err}", path.display());
            return removed_pending;
        }

        let delete_entry = entry.clone();
        let deleted_from_file = run_blocking(move || {
            let Some(state) = delete_entry.state() else {
                return false;
            };
            let mut state = state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.file.delete_chunk(index) {
                Ok(deleted) => {
                    if deleted {
                        delete_entry.stage_entity_uuids(&mut state, coord, EntityUuids::default());
                        if state.has_pending_flush() {
                            state.staged_since.get_or_insert_with(Instant::now);
                        }
                    }
                    deleted
                }
                Err(err) => {
                    if let Some(index) = &delete_entry.entity_uuids {
                        index.invalidate();
                    }
                    error!("Failed deleting chunk at index {index}: {err}");
                    false
                }
            }
        })
        .await
        .unwrap_or(false);

        removed_pending || deleted_from_file
    }
}

type RegionInfo = [Option<Option<TerrainInfo>>; CHUNK_COUNT];

#[derive(Clone, Copy)]
pub(crate) enum RegionRead {
    /// Preserve the original all-unknown response on file errors.
    Status,
    /// Queued terrain still describes the next save if the file is unreadable.
    Metadata,
}

impl<R: RegionFile> ChunkFileManager<R, ChunkData> {
    async fn saved_chunk_timestamp(
        &self,
        folder: &LevelFolder,
        coord: Vector2<i32>,
    ) -> Option<u64> {
        let region = region_of(coord);
        let index = region_chunk_index(coord);
        let path = folder.region_folder.join(R::file_name(region));
        let entry = self.entry(region, path);
        let _save = entry.save_lock.lock().await;
        if entry
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&index)
        {
            return None;
        }
        entry.open().await.ok()?;
        let reader = entry.clone();
        run_blocking(move || {
            let state = reader.state()?;
            state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .file
                .saved_timestamp(index)
        })
        .await
        .ok()
        .flatten()
    }

    async fn region_chunk_info(
        &self,
        folder: &LevelFolder,
        region: Vector2<i32>,
        read: RegionRead,
    ) -> RegionInfo {
        let path = ChunkData::file_path(folder, &R::file_name(region));
        let entry = self.entry(region, path);
        let _save = entry.save_lock.lock().await;
        let opened = entry.open().await.is_ok();
        let mut statuses = [None; CHUNK_COUNT];
        if !opened && matches!(read, RegionRead::Status) {
            return statuses;
        }
        {
            let pending = entry
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (&index, chunk) in pending.iter() {
                statuses[index] = Some(Some(TerrainInfo::in_memory(chunk.status)));
            }
        }
        if !opened {
            return statuses;
        }
        let reader = entry.clone();
        run_blocking(move || {
            let Some(state) = reader.state() else {
                return statuses;
            };
            let state = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let indices = statuses
                .iter()
                .enumerate()
                .filter_map(|(index, status)| status.is_none().then_some(index))
                .collect::<Vec<_>>();
            state
                .file
                .visit_decoded_chunks_exact(&indices, |index, payload| {
                    let pos = Vector2::new(
                        region.x * 32 + (index % 32) as i32,
                        region.y * 32 + (index / 32) as i32,
                    );
                    statuses[index] = payload.map_or(Some(None), |bytes| {
                        ChunkData::stored_info(&bytes, pos).map(Some)
                    });
                });
            statuses
        })
        .await
        .unwrap_or(match read {
            RegionRead::Metadata => statuses,
            RegionRead::Status => [None; CHUNK_COUNT],
        })
    }
}

pub enum LevelFileIO<D> {
    Linear(ChunkFileManager<LinearV2File, D>),
    Anvil(ChunkFileManager<AnvilRegion, D>),
    Pump(ChunkFileManager<PumpFile, D>),
}

impl LevelFileIO<ChunkData> {
    pub(crate) async fn saved_chunk_timestamp(
        &self,
        folder: &LevelFolder,
        coord: Vector2<i32>,
    ) -> Option<u64> {
        match self {
            Self::Linear(io) => io.saved_chunk_timestamp(folder, coord).await,
            Self::Anvil(io) => io.saved_chunk_timestamp(folder, coord).await,
            Self::Pump(io) => io.saved_chunk_timestamp(folder, coord).await,
        }
    }

    pub(crate) async fn region_chunk_info(
        &self,
        folder: &LevelFolder,
        region: Vector2<i32>,
        read: RegionRead,
    ) -> RegionInfo {
        match self {
            Self::Linear(io) => io.region_chunk_info(folder, region, read).await,
            Self::Anvil(io) => io.region_chunk_info(folder, region, read).await,
            Self::Pump(io) => io.region_chunk_info(folder, region, read).await,
        }
    }
}

impl<D: SingleChunkDataSerializer> LevelFileIO<D> {
    pub(crate) async fn sync_regions(
        &self,
        positions: &[Vector2<i32>],
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.sync_regions(positions).await,
            Self::Anvil(io) => io.sync_regions(positions).await,
            Self::Pump(io) => io.sync_regions(positions).await,
        }
    }

    pub(crate) async fn generated_positions(
        &self,
        folder: &LevelFolder,
    ) -> Result<Vec<Vector2<i32>>, ChunkReadingError>
    where
        D: PathFromLevelFolder,
    {
        match self {
            Self::Linear(io) => io.generated_positions(folder).await,
            Self::Anvil(io) => io.generated_positions(folder).await,
            Self::Pump(io) => io.generated_positions(folder).await,
        }
    }

    pub(crate) async fn fetch_chunks_with(
        &self,
        folder: &LevelFolder,
        coords: &[Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Arc<D>, ChunkReadingError>>,
        decode: ChunkDecoder<D>,
    ) where
        D: PathFromLevelFolder,
    {
        match self {
            Self::Linear(io) => {
                io.fetch_chunks_with(folder, coords, stream, decode, true)
                    .await;
            }
            Self::Anvil(io) => {
                io.fetch_chunks_with(folder, coords, stream, decode, true)
                    .await;
            }
            Self::Pump(io) => {
                io.fetch_chunks_with(folder, coords, stream, decode, true)
                    .await;
            }
        }
    }
}

impl<D> FileIO for LevelFileIO<D>
where
    D: SingleChunkDataSerializer + PathFromLevelFolder,
{
    type Data = Arc<D>;

    async fn fetch_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Self::Data, ChunkReadingError>>,
    ) {
        match self {
            Self::Linear(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
            Self::Anvil(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
            Self::Pump(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
        }
    }

    async fn save_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunks_data: Vec<(Vector2<i32>, Self::Data)>,
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.save_chunks(folder, chunks_data).await,
            Self::Anvil(io) => io.save_chunks(folder, chunks_data).await,
            Self::Pump(io) => io.save_chunks(folder, chunks_data).await,
        }
    }

    async fn save_chunk_durable<'a>(
        &'a self,
        folder: &'a LevelFolder,
        pos: Vector2<i32>,
        data: Self::Data,
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.save_chunk_durable(folder, pos, data).await,
            Self::Anvil(io) => io.save_chunk_durable(folder, pos, data).await,
            Self::Pump(io) => io.save_chunk_durable(folder, pos, data).await,
        }
    }

    async fn flush_due(&self) {
        match self {
            Self::Linear(io) => io.flush_due().await,
            Self::Anvil(io) => io.flush_due().await,
            Self::Pump(io) => io.flush_due().await,
        }
    }

    async fn flush_all(&self) -> Result<(), String> {
        match self {
            Self::Linear(io) => io.flush_all().await,
            Self::Anvil(io) => io.flush_all().await,
            Self::Pump(io) => io.flush_all().await,
        }
    }

    fn evict_idle(&self) {
        match self {
            Self::Linear(io) => io.evict_idle(),
            Self::Anvil(io) => io.evict_idle(),
            Self::Pump(io) => io.evict_idle(),
        }
    }

    async fn is_chunk_generated(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        match self {
            Self::Linear(io) => io.is_chunk_generated(folder, coord).await,
            Self::Anvil(io) => io.is_chunk_generated(folder, coord).await,
            Self::Pump(io) => io.is_chunk_generated(folder, coord).await,
        }
    }

    async fn delete_chunk(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        match self {
            Self::Linear(io) => io.delete_chunk(folder, coord).await,
            Self::Anvil(io) => io.delete_chunk(folder, coord).await,
            Self::Pump(io) => io.delete_chunk(folder, coord).await,
        }
    }
}

#[cfg(test)]
mod region_status_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_flush_waiter_keeps_admission_until_blocking_exit() {
        static ADMISSION: Semaphore = Semaphore::const_new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(run_admitted_region_flush(&ADMISSION, move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        started_rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(ADMISSION.available_permits(), 0);
        release_tx.send(()).unwrap();
        run_admitted_region_flush(&ADMISSION, || ()).await.unwrap();
        assert_eq!(ADMISSION.available_permits(), 1);
    }

    #[tokio::test]
    async fn parallel_flush_reopens_more_dirty_regions_than_the_cache_limit() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = ChunkFileManager::<PumpFile, ChunkData>::new(());
        let entities = ChunkFileManager::<PumpFile, ChunkData>::new(());
        let slot_payload = |folder: &str, x: usize, slot: usize| {
            bytes::Bytes::from(format!("{folder}/{x}/{slot}"))
        };
        let slots = [0, 8, 16, 24, 256];
        for (manager, folder) in [(&chunks, "region"), (&entities, "entities")] {
            for x in 0..=PumpFile::CACHE_CAPACITY {
                let region = Vector2::new(i32::try_from(x).unwrap(), 0);
                let path = dir.path().join(folder).join(PumpFile::file_name(region));
                let entry = manager.entry(region, path);
                entry.open().await.unwrap();
                let mut state = entry.state().unwrap().write().unwrap();
                for slot in slots {
                    state.file.stage_chunk(
                        slot,
                        PumpFile::encode_chunk(slot_payload(folder, x, slot), &()).unwrap(),
                    );
                }
                state.staged_since = Some(Instant::now());
            }
            manager.evict();
            assert_eq!(manager.entries().len(), PumpFile::CACHE_CAPACITY + 1);
        }
        let (chunk_result, entity_result) = tokio::join!(chunks.flush_all(), entities.flush_all());
        chunk_result.unwrap();
        entity_result.unwrap();
        drop(chunks);
        drop(entities);
        for folder in ["region", "entities"] {
            for x in 0..=PumpFile::CACHE_CAPACITY {
                let region = Vector2::new(i32::try_from(x).unwrap(), 0);
                let path = dir.path().join(folder).join(PumpFile::file_name(region));
                let file = PumpFile::open(&path, region).unwrap();
                for slot in slots {
                    let encoded = file.read_chunk(slot).unwrap().unwrap();
                    assert_eq!(
                        PumpFile::decode_chunk(encoded).unwrap(),
                        slot_payload(folder, x, slot)
                    );
                }
                assert!(!file.has_chunk(1));
            }
        }
    }

    #[tokio::test]
    async fn retained_write_survives_failed_open_and_later_flush() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let folder = LevelFolder {
            root_folder: root.to_path_buf(),
            dim_folder: root.to_path_buf(),
            region_folder: root.join("region"),
            entities_folder: root.join("entities"),
            poi_folder: root.join("poi"),
        };
        let region = Vector2::new(-1, 1);
        let pos = Vector2::new(-2, 35);
        let index = region_chunk_index(pos);
        let path = folder.region_folder.join(PumpFile::file_name(region));
        // A directory in place of the region file makes open fail even as root.
        std::fs::create_dir_all(&path).unwrap();
        let manager = ChunkFileManager::<PumpFile, ChunkData>::new(());
        let chunk = ChunkData::empty_sync(pos.x, pos.y);
        chunk.dirty.store(true, Ordering::Relaxed);
        assert!(
            manager
                .save_chunks(&folder, vec![(pos, chunk)])
                .await
                .is_err()
        );

        let metadata = manager
            .region_chunk_info(&folder, region, RegionRead::Metadata)
            .await;
        assert_eq!(
            metadata[index],
            Some(Some(TerrainInfo::in_memory(ChunkStatus::Full)))
        );
        assert_eq!(metadata.iter().flatten().count(), 1);
        let legacy = manager
            .region_chunk_info(&folder, region, RegionRead::Status)
            .await;
        assert!(legacy.iter().all(Option::is_none));

        std::fs::remove_dir(&path).unwrap();
        manager.flush_all().await.unwrap();
        let reopened = ChunkFileManager::<PumpFile, ChunkData>::new(());
        let disk = reopened
            .region_chunk_info(&folder, region, RegionRead::Metadata)
            .await;
        assert_eq!(
            disk[index].unwrap().unwrap().source,
            crate::chunk::format::TerrainSource::Pump
        );
        assert_eq!(disk[index].unwrap().unwrap().status, ChunkStatus::Full);
    }

    #[tokio::test]
    async fn queued_pump_write_overrides_saved_status_before_flush() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let folder = LevelFolder {
            root_folder: root.to_path_buf(),
            dim_folder: root.to_path_buf(),
            region_folder: root.join("region"),
            entities_folder: root.join("entities"),
            poi_folder: root.join("poi"),
        };
        let origin = Vector2::new(0, 0);
        let writer = ChunkFileManager::<PumpFile, ChunkData>::new(());
        let saved = ChunkData::empty_sync(0, 0);
        saved.dirty.store(true, Ordering::Relaxed);
        writer
            .save_chunk_durable(&folder, origin, saved)
            .await
            .unwrap();

        let manager = ChunkFileManager::<PumpFile, ChunkData>::new(());
        assert_eq!(
            manager
                .region_chunk_info(&folder, origin, RegionRead::Metadata)
                .await[0],
            Some(Some(TerrainInfo {
                status: ChunkStatus::Full,
                source: crate::chunk::format::TerrainSource::Pump,
                current_version: true,
            }))
        );
        let entry = manager.entry(
            origin,
            folder.region_folder.join(PumpFile::file_name(origin)),
        );
        let held = entry.save_lock.lock().await;
        let mut pending = ChunkData::empty(0, 0);
        pending.status = ChunkStatus::Spawn;
        pending.dirty.store(true, Ordering::Relaxed);
        let snapshot = manager.region_chunk_info(&folder, origin, RegionRead::Metadata);
        tokio::pin!(snapshot);
        assert!(futures::poll!(&mut snapshot).is_pending());
        let save = manager.save_chunks(&folder, vec![(origin, Arc::new(pending))]);
        tokio::pin!(save);
        assert!(futures::poll!(&mut save).is_pending());
        drop(held);

        // Tokio's FIFO lock lets the already-queued snapshot acquire first.
        let pending_snapshot = snapshot.await;
        assert_eq!(
            pending_snapshot[0],
            Some(Some(TerrainInfo::in_memory(ChunkStatus::Spawn)))
        );
        assert!(pending_snapshot[1..].iter().all(|s| *s == Some(None)));
        save.await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkEntityData, ChunkSerializingError, io::Dirtiable};
    use bytes::Bytes;
    use pumpkin_config::chunk::AnvilChunkConfig;
    use std::{path::Path, sync::atomic::AtomicBool};

    fn folder(root: &Path) -> LevelFolder {
        LevelFolder {
            root_folder: root.into(),
            dim_folder: root.into(),
            region_folder: root.join("region"),
            entities_folder: root.join("entities"),
            poi_folder: root.join("poi"),
        }
    }

    fn entity_chunk(x: i32) -> ChunkEntityData {
        ChunkEntityData {
            x,
            z: 0,
            data: Mutex::new(Vec::new()),
            live: AtomicBool::new(false),
            dirty: AtomicBool::new(true),
        }
    }

    struct FallibleChunk {
        chunk: ChunkEntityData,
        fail: AtomicBool,
    }

    impl Dirtiable for FallibleChunk {
        fn is_dirty(&self) -> bool {
            self.chunk.is_dirty()
        }

        fn mark_dirty(&self, flag: bool) {
            self.chunk.mark_dirty(flag);
        }
    }

    impl PathFromLevelFolder for FallibleChunk {
        fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
            ChunkEntityData::file_path(folder, file_name)
        }
    }

    impl SingleChunkDataSerializer for FallibleChunk {
        fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
            if self.fail.load(Ordering::Relaxed) {
                return Err(ChunkSerializingError::ErrorSerializingChunk(
                    pumpkin_nbt::Error::SerdeError("serialization failed".into()),
                ));
            }
            self.chunk.to_bytes()
        }

        fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
            Ok(Self {
                chunk: ChunkEntityData::from_bytes(bytes, pos)?,
                fail: AtomicBool::new(false),
            })
        }

        fn position(&self) -> (i32, i32) {
            self.chunk.position()
        }
    }

    #[tokio::test]
    async fn synchronous_flush_waits_for_a_drained_batch_to_be_staged() {
        let dir = tempfile::TempDir::new().unwrap();
        let pos = Vector2::new(0, 0);
        let path = dir.path().join(PumpFile::file_name(pos));
        let manager = ChunkFileManager::<PumpFile, ChunkEntityData>::new(());
        let entry = manager.entry(pos, path.clone());
        entry.open().await.unwrap();

        // Model save_pending after it has taken the batch but before staging it.
        let save = entry.save_lock.lock().await;
        let mut flush = Box::pin(manager.flush_all());
        assert!(futures::poll!(&mut flush).is_pending());
        let bytes = entity_chunk(0).to_bytes().unwrap();
        let encoded = PumpFile::encode_chunk(bytes.clone(), &()).unwrap();
        entry
            .state()
            .unwrap()
            .write()
            .unwrap()
            .file
            .stage_chunk(0, encoded);
        drop(save);
        drop(entry);

        flush.await.unwrap();
        assert!(manager.entries().is_empty());
        let reopened = PumpFile::open(&path, pos).unwrap();
        let raw = reopened.read_chunk_exact(0).unwrap().unwrap();
        assert_eq!(PumpFile::decode_chunk(raw).unwrap(), bytes);
    }

    #[tokio::test]
    async fn writes_after_sync_keep_region_open_until_next_sync() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());
        let save = |x| {
            manager.save_chunks(
                &folder,
                vec![(Vector2::new(x, 0), Arc::new(entity_chunk(x)))],
            )
        };

        save(0).await.unwrap();
        let flushed = manager.entries();
        manager.flush_entries(&flushed, true).await.unwrap();
        save(1).await.unwrap();
        manager.close_flushed(flushed);
        assert_eq!(manager.entries().len(), 1);

        let flushed = manager.entries();
        manager.flush_entries(&flushed, true).await.unwrap();
        assert!(manager.delete_chunk(&folder, Vector2::new(1, 0)).await);
        manager.close_flushed(flushed);
        assert_eq!(manager.entries().len(), 1);

        manager.flush_all().await.unwrap();
        assert!(manager.entries().is_empty());
    }

    #[tokio::test]
    async fn failed_idle_sync_keeps_region_open_for_retry() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let mut manager = ChunkFileManager::<LinearV2File, ChunkEntityData>::new(());
        let pos = Vector2::new(0, 0);
        manager
            .save_chunks(&folder, vec![(pos, Arc::new(entity_chunk(0)))])
            .await
            .unwrap();
        // Write the staged chunk, as a periodic flush would once it is due.
        manager.entries()[0].flush(false, false).unwrap();
        manager.created -= REGION_IDLE_TIMEOUT;

        let path = folder.entities_folder.join(LinearV2File::file_name(pos));
        let moved = dir.path().join("moved");
        std::fs::rename(&path, &moved).unwrap();
        manager.flush_due().await;
        assert_eq!(manager.entries().len(), 1);

        std::fs::rename(moved, path).unwrap();
        manager.flush_due().await;
        assert!(manager.entries().is_empty());
    }

    #[tokio::test]
    async fn failed_region_open_retries_unloaded_chunks() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let entities = &folder.entities_folder;
        std::fs::write(entities, b"not a directory").unwrap();
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());
        let chunk = Arc::new(entity_chunk(0));
        let mut entity = pumpkin_nbt::compound::NbtCompound::new();
        entity.put_string("id", "minecraft:item".into());
        entity.put_int("Age", 123);
        chunk.data.lock().unwrap().push(entity.clone());
        assert!(
            manager
                .save_chunks(&folder, vec![(Vector2::new(0, 0), chunk.clone())])
                .await
                .is_err()
        );
        assert!(chunk.is_dirty());
        drop(chunk);
        std::fs::remove_file(entities).unwrap();
        std::fs::create_dir(entities).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        manager
            .fetch_chunks(&folder, &[Vector2::new(0, 0)], tx)
            .await;
        let Some(LoadedData::Loaded(chunk)) = rx.recv().await else {
            panic!("pending chunk was not returned");
        };
        assert_eq!(
            std::mem::take(&mut *chunk.data.lock().unwrap()),
            vec![entity.clone()]
        );
        drop(chunk);
        manager.flush_all().await.unwrap();

        let reopened = AnvilRegion::open(&entities.join("r.0.0.mca"), Vector2::new(0, 0)).unwrap();
        let nbt = AnvilRegion::decode_chunk(reopened.read_chunk(0).unwrap().unwrap()).unwrap();
        let chunk = ChunkEntityData::from_bytes(&nbt, Vector2::new(0, 0)).unwrap();
        assert_eq!(*chunk.data.lock().unwrap(), vec![entity]);
    }

    #[tokio::test]
    async fn serialization_failure_preserves_the_rest_of_the_batch() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, FallibleChunk>::new(AnvilChunkConfig::default());
        let chunks = [false, true].map(|fail| {
            Arc::new(FallibleChunk {
                chunk: entity_chunk(i32::from(fail)),
                fail: AtomicBool::new(fail),
            })
        });
        assert!(
            manager
                .save_chunks(
                    &folder,
                    chunks
                        .iter()
                        .enumerate()
                        .map(|(index, chunk)| (Vector2::new(index as i32, 0), chunk.clone()))
                        .collect(),
                )
                .await
                .is_err()
        );
        let path = folder.entities_folder.join("r.0.0.mca");
        let region = AnvilRegion::open(&path, Vector2::new(0, 0)).unwrap();
        assert!(region.read_chunk(0).unwrap().is_some());
        assert!(chunks[1].is_dirty());
        chunks[1].fail.store(false, Ordering::Relaxed);
        drop(chunks);
        manager.flush_all().await.unwrap();
        let region = AnvilRegion::open(&path, Vector2::new(0, 0)).unwrap();
        assert!(region.read_chunk(1).unwrap().is_some());
    }

    #[tokio::test]
    async fn chunk_generated_and_deleted_across_lifecycle() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());
        let pos = Vector2::new(3, 5);
        let other_pos = Vector2::new(4, 5);

        assert!(!manager.is_chunk_generated(&folder, pos).await);
        assert!(!folder.entities_folder.join("r.0.0.mca").exists());
        assert!(!manager.delete_chunk(&folder, pos).await);

        let chunk = Arc::new(ChunkEntityData {
            x: pos.x,
            z: pos.y,
            data: Mutex::new(Vec::new()),
            live: AtomicBool::new(false),
            dirty: AtomicBool::new(true),
        });
        manager
            .save_chunks(&folder, vec![(pos, chunk)])
            .await
            .unwrap();

        assert!(manager.is_chunk_generated(&folder, pos).await);
        assert!(!manager.is_chunk_generated(&folder, other_pos).await);

        assert!(manager.delete_chunk(&folder, pos).await);
        assert!(!manager.is_chunk_generated(&folder, pos).await);
        assert!(!manager.delete_chunk(&folder, pos).await);

        let reopened = AnvilRegion::open(
            &folder.entities_folder.join("r.0.0.mca"),
            Vector2::new(0, 0),
        )
        .unwrap();
        assert!(!reopened.has_chunk(region_chunk_index(pos)));
    }
}
