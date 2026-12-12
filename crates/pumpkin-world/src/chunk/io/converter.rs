use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::chunk_system::{Chunk, StagedChunkEnum, generate_single_chunk};
use crate::generation::{generator::WorldGenerator, get_world_gen};
use crate::world::{BlockAccessor, WorldPortalExt};
use crate::world_info::{
    WorldInfoReader, anvil::AnvilLevelInfo, data_files::read_world_gen_settings,
};
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::{
    Block, BlockState, BlockStateId, Mirror, Rotation, chunk::Biome, dimension::Dimension,
};
use pumpkin_util::{math::position::BlockPos, world_seed::Seed};

use bytes::Bytes;
use pumpkin_config::chunk::{AnvilChunkConfig, ChunkConfig};
use pumpkin_util::math::vector2::Vector2;
use rayon::prelude::*;
use thiserror::Error;
use tracing::warn;

use crate::chunk::{
    ChunkData, ChunkReadingError, ChunkWritingError,
    format::{
        anvil::{AnvilRegion, CHUNK_COUNT, REGION_SIZE},
        linear::LinearV2File,
        pump::{PUMP_CHUNK_MAGIC, PumpFile},
        pump_delta,
    },
    io::RegionFile,
};

#[derive(Error, Debug)]
pub enum ChunkConversionError {
    #[error("Failed reading source chunk: {0}")]
    Read(#[from] ChunkReadingError),
    #[error("Failed writing target chunk: {0}")]
    Write(#[from] ChunkWritingError),
    #[error("I/O error during conversion: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionFormat {
    Anvil,
    Linear,
    Pump,
}

impl RegionFormat {
    #[must_use]
    pub const fn from_config(config: &ChunkConfig) -> Self {
        match config {
            ChunkConfig::Anvil(_) => Self::Anvil,
            ChunkConfig::Linear => Self::Linear,
            ChunkConfig::Pump => Self::Pump,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Anvil => "anvil",
            Self::Linear => "linear",
            Self::Pump => "pump",
        }
    }

    #[must_use]
    pub fn file_name(self, region: Vector2<i32>) -> String {
        match self {
            Self::Anvil => AnvilRegion::file_name(region),
            Self::Linear => LinearV2File::file_name(region),
            Self::Pump => PumpFile::file_name(region),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConversionStats {
    pub regions_converted: usize,
    pub chunks_converted: usize,
}

impl ConversionStats {
    const fn add(&mut self, other: Self) {
        self.regions_converted += other.regions_converted;
        self.chunks_converted += other.chunks_converted;
    }
}

/// Parses a region filename (`r.<x>.<z>.<ext>`) into its region coordinates and format.
#[must_use]
pub fn parse_region_file_name(file_name: &str) -> Option<(Vector2<i32>, RegionFormat)> {
    let rest = file_name.strip_prefix("r.")?;
    let (x_str, rest) = rest.split_once('.')?;
    let (z_str, ext) = rest.split_once('.')?;
    let x = x_str.parse::<i32>().ok()?;
    let z = z_str.parse::<i32>().ok()?;
    let format = match ext {
        "mca" => RegionFormat::Anvil,
        "linear" => RegionFormat::Linear,
        "pump" => RegionFormat::Pump,
        _ => return None,
    };
    Some((Vector2::new(x, z), format))
}

struct ConverterBlockRegistry;

impl WorldPortalExt for ConverterBlockRegistry {
    fn can_place_at(
        &self,
        _block: &Block,
        _state: &BlockState,
        _block_accessor: &dyn BlockAccessor,
        _block_pos: &BlockPos,
    ) -> bool {
        true
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        block.mirror(state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        block.rotate(state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        _cache: &mut dyn crate::generation::proto_chunk::GenerationCache,
        _biome: &'static Biome,
        _chunk_x: i32,
        _chunk_z: i32,
    ) {
    }
}

struct DeltaMaterializer {
    seed: i64,
    dimension: Dimension,
    world_gen: OnceLock<Box<WorldGenerator>>,
}

impl DeltaMaterializer {
    const fn new(seed: i64, dimension: Dimension) -> Self {
        Self {
            seed,
            dimension,
            world_gen: OnceLock::new(),
        }
    }

    fn materialize(
        &self,
        delta_bytes: Bytes,
        chunk_pos: Vector2<i32>,
    ) -> Result<ChunkData, ChunkReadingError> {
        let world_gen = self.world_gen.get_or_init(|| {
            get_world_gen(
                Seed(self.seed as u64),
                self.dimension.clone(),
                false,
                Vec::new(),
                String::new(),
            )
        });
        let mut staged = generate_single_chunk(
            world_gen,
            &ConverterBlockRegistry,
            chunk_pos.x,
            chunk_pos.y,
            StagedChunkEnum::Lighting,
        );
        if let Chunk::Proto(ref mut proto) = staged {
            proto.stage = StagedChunkEnum::Spawn;
            proto.skip_spawn_mobs = true;
            proto.pending_delta = Some(delta_bytes);
        }
        staged.upgrade_to_level_chunk(&self.dimension, &LightingEngineConfig::Default);
        match staged {
            Chunk::Level(chunk) => Ok(std::sync::Arc::try_unwrap(chunk).unwrap_or_else(|arc| {
                unreachable!(
                    "unexpected shared ChunkData handle with {} refs",
                    std::sync::Arc::strong_count(&arc)
                )
            })),
            Chunk::Proto(_) => Err(ChunkReadingError::ParsingError(
                crate::chunk::ChunkParsingError::ErrorDeserializingChunk(
                    "Failed to upgrade materialized PDLT chunk".into(),
                ),
            )),
        }
    }
}

fn infer_dimension(dim_folder: &Path) -> Dimension {
    match dim_folder.file_name().and_then(|n| n.to_str()) {
        Some("DIM-1" | "the_nether") => Dimension::THE_NETHER,
        Some("DIM1" | "the_end") => Dimension::THE_END,
        _ => Dimension::OVERWORLD,
    }
}

fn read_world_seed(root_folder: &Path) -> Option<i64> {
    if let Some(wgs) = read_world_gen_settings(root_folder) {
        return Some(wgs.seed);
    }
    AnvilLevelInfo
        .read_world_info(root_folder)
        .ok()
        .map(|info| info.world_gen_settings.seed)
}

fn transcode_payload(
    payload: Bytes,
    chunk_pos: Vector2<i32>,
    dst_format: RegionFormat,
    materializer: Option<&DeltaMaterializer>,
) -> Result<Bytes, ChunkReadingError> {
    match dst_format {
        RegionFormat::Pump => {
            if !payload.starts_with(&PUMP_CHUNK_MAGIC)
                && !pump_delta::is_delta_payload(&payload)
                && let Ok(chunk) = ChunkData::internal_from_bytes(&payload, chunk_pos)
            {
                return Ok(chunk.internal_to_pump_bytes());
            }
        }
        RegionFormat::Anvil | RegionFormat::Linear => {
            if payload.starts_with(&PUMP_CHUNK_MAGIC) {
                let chunk = ChunkData::internal_from_pump_bytes(&payload, chunk_pos)
                    .map_err(ChunkReadingError::ParsingError)?;
                return Ok(chunk.internal_to_bytes());
            }
            if pump_delta::is_delta_payload(&payload) {
                let mat = materializer.ok_or_else(|| {
                    ChunkReadingError::ParsingError(
                        crate::chunk::ChunkParsingError::ErrorDeserializingChunk(
                            "Cannot export PDLT seed-delta chunk without world seed".into(),
                        ),
                    )
                })?;
                let chunk = mat.materialize(payload, chunk_pos)?;
                return Ok(chunk.internal_to_bytes());
            }
        }
    }
    Ok(payload)
}

#[allow(clippy::too_many_arguments)]
fn transcode_chunks<Src: RegionFile, Dst: RegionFile>(
    src: &Src,
    dst: &mut Dst,
    region: Vector2<i32>,
    dst_format: RegionFormat,
    dst_config: &Dst::Config,
    src_overwrites_dst: bool,
    strict_reads: bool,
    materializer: Option<&DeltaMaterializer>,
) -> Result<usize, ChunkConversionError> {
    let mut raw_chunks = Vec::new();
    for index in 0..CHUNK_COUNT {
        let raw = if strict_reads {
            // Check both regions before staging anything. Even a slot skipped by
            // the mtime rule may belong to an unreadable bucket.
            let raw = src.read_chunk_exact(index)?;
            let existing = dst.read_chunk_exact(index)?;
            if !src_overwrites_dst && existing.is_some() {
                continue;
            }
            raw
        } else {
            if !src_overwrites_dst && dst.read_chunk(index)?.is_some() {
                continue;
            }
            src.read_chunk(index)?
        };
        if let Some(raw) = raw {
            raw_chunks.push((index, raw));
        }
    }

    let encoded: Result<Vec<(usize, Dst::Encoded)>, ChunkConversionError> = raw_chunks
        .into_par_iter()
        .map(|(index, raw)| {
            let chunk_pos = Vector2::new(
                region.x * REGION_SIZE as i32 + (index % REGION_SIZE) as i32,
                region.y * REGION_SIZE as i32 + (index / REGION_SIZE) as i32,
            );
            let decoded = Src::decode_chunk(raw)?;
            let payload = transcode_payload(decoded, chunk_pos, dst_format, materializer)?;
            let encoded = Dst::encode_chunk(payload, dst_config)?;
            Ok((index, encoded))
        })
        .collect();
    let encoded = encoded?;
    let count = encoded.len();
    for (index, chunk) in encoded {
        dst.stage_chunk(index, chunk);
    }
    if dst.has_staged() {
        dst.flush(true).map_err(ChunkWritingError::IoError)?;
    }
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn convert_into_dst<Dst: RegionFile>(
    src_path: &Path,
    src_format: RegionFormat,
    dst_path: &Path,
    dst_format: RegionFormat,
    region: Vector2<i32>,
    dst_config: &Dst::Config,
    remove_source: bool,
    materializer: Option<&DeltaMaterializer>,
) -> Result<usize, ChunkConversionError> {
    if src_path == dst_path {
        return Ok(0);
    }

    let src_mtime = std::fs::metadata(src_path).and_then(|m| m.modified()).ok();
    let dst_mtime = std::fs::metadata(dst_path).and_then(|m| m.modified()).ok();
    let src_overwrites_dst = match (src_mtime, dst_mtime) {
        (Some(s), Some(d)) => s >= d,
        _ => true,
    };
    let strict_reads = src_path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "entities");

    let mut dst = Dst::open(dst_path, region)?;
    let mut external_files = Vec::new();
    let count = match src_format {
        RegionFormat::Anvil => {
            let src = AnvilRegion::open(src_path, region)?;
            if remove_source {
                external_files = src.external_chunk_paths();
            }
            transcode_chunks(
                &src,
                &mut dst,
                region,
                dst_format,
                dst_config,
                src_overwrites_dst,
                strict_reads,
                materializer,
            )?
        }
        RegionFormat::Linear => {
            let src = LinearV2File::open(src_path, region)?;
            transcode_chunks(
                &src,
                &mut dst,
                region,
                dst_format,
                dst_config,
                src_overwrites_dst,
                strict_reads,
                materializer,
            )?
        }
        RegionFormat::Pump => {
            let src = PumpFile::open(src_path, region)?;
            transcode_chunks(
                &src,
                &mut dst,
                region,
                dst_format,
                dst_config,
                src_overwrites_dst,
                strict_reads,
                materializer,
            )?
        }
    };
    drop(dst);

    if remove_source {
        std::fs::remove_file(src_path)?;
        for external in external_files {
            if let Err(err) = std::fs::remove_file(&external)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                warn!(
                    "Failed to remove external chunk {}: {err}",
                    external.display()
                );
            }
        }
    }

    Ok(count)
}

/// Converts a single region file at `src_path` into the format configured by `target`.
pub fn convert_region(
    src_path: &Path,
    src_format: RegionFormat,
    region: Vector2<i32>,
    target: &ChunkConfig,
    remove_source: bool,
) -> Result<usize, ChunkConversionError> {
    convert_region_with_materializer(src_path, src_format, region, target, remove_source, None)
}

fn convert_region_with_materializer(
    src_path: &Path,
    src_format: RegionFormat,
    region: Vector2<i32>,
    target: &ChunkConfig,
    remove_source: bool,
    materializer: Option<&DeltaMaterializer>,
) -> Result<usize, ChunkConversionError> {
    let dst_format = RegionFormat::from_config(target);
    if src_format == dst_format {
        return Ok(0);
    }
    let dst_path = src_path.with_file_name(dst_format.file_name(region));
    match target {
        ChunkConfig::Anvil(config) => convert_into_dst::<AnvilRegion>(
            src_path,
            src_format,
            &dst_path,
            dst_format,
            region,
            config,
            remove_source,
            materializer,
        ),
        ChunkConfig::Linear => convert_into_dst::<LinearV2File>(
            src_path,
            src_format,
            &dst_path,
            dst_format,
            region,
            &(),
            remove_source,
            materializer,
        ),
        ChunkConfig::Pump => convert_into_dst::<PumpFile>(
            src_path,
            src_format,
            &dst_path,
            dst_format,
            region,
            &(),
            remove_source,
            materializer,
        ),
    }
}

/// Converts all region files in `folder` (such as a dimension's `region/` or `entities/` folder)
/// that are in another format into `target`.
pub fn convert_folder(
    folder: &Path,
    target: &ChunkConfig,
    remove_source: bool,
) -> Result<ConversionStats, ChunkConversionError> {
    convert_folder_with_materializer(folder, target, remove_source, None)
}

fn convert_folder_with_materializer(
    folder: &Path,
    target: &ChunkConfig,
    remove_source: bool,
    materializer: Option<&DeltaMaterializer>,
) -> Result<ConversionStats, ChunkConversionError> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConversionStats::default());
        }
        Err(err) => return Err(ChunkConversionError::Io(err)),
    };

    let target_format = RegionFormat::from_config(target);
    let mut to_convert: Vec<(PathBuf, Vector2<i32>, RegionFormat)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if let Some((region, format)) = parse_region_file_name(name_str)
            && format != target_format
        {
            to_convert.push((entry.path(), region, format));
        }
    }

    if to_convert.is_empty() {
        return Ok(ConversionStats::default());
    }

    let results: Result<Vec<usize>, ChunkConversionError> = to_convert
        .into_par_iter()
        .map(|(path, region, src_format)| {
            convert_region_with_materializer(
                &path,
                src_format,
                region,
                target,
                remove_source,
                materializer,
            )
        })
        .collect();
    let counts = results?;

    Ok(ConversionStats {
        regions_converted: counts.len(),
        chunks_converted: counts.into_iter().sum(),
    })
}

/// Discovers all dimension folders under `root_folder` (both 26.2 `dimensions/<ns>/<name>` and
/// legacy root/`DIM-1`/`DIM1`) and converts their `region/` and `entities/` directories to
/// `target`.
pub fn convert_world(
    root_folder: &Path,
    target: &ChunkConfig,
    remove_source: bool,
) -> Result<ConversionStats, ChunkConversionError> {
    let mut dim_folders = vec![
        root_folder.to_path_buf(),
        root_folder.join("DIM-1"),
        root_folder.join("DIM1"),
    ];

    let dimensions_dir = root_folder.join("dimensions");
    if let Ok(namespaces) = std::fs::read_dir(&dimensions_dir) {
        for ns_entry in namespaces.flatten() {
            if let Ok(dims) = std::fs::read_dir(ns_entry.path()) {
                for dim_entry in dims.flatten() {
                    dim_folders.push(dim_entry.path());
                }
            }
        }
    }

    let world_seed = read_world_seed(root_folder);
    let mut total = ConversionStats::default();
    for dim_folder in dim_folders {
        let dimension = infer_dimension(&dim_folder);
        let materializer = world_seed.map(|seed| DeltaMaterializer::new(seed, dimension));
        for subfolder in ["region", "entities"] {
            let folder = dim_folder.join(subfolder);
            if folder.is_dir() {
                let mat = if subfolder == "region" {
                    materializer.as_ref()
                } else {
                    None
                };
                total.add(convert_folder_with_materializer(
                    &folder,
                    target,
                    remove_source,
                    mat,
                )?);
            }
        }
    }
    Ok(total)
}

/// Parses a format name (`"pump"`, `"anvil"`, `"mca"`, `"linear"`) into a [`ChunkConfig`].
#[must_use]
pub fn parse_chunk_config(format: &str, anvil_default: AnvilChunkConfig) -> Option<ChunkConfig> {
    match format.trim().to_ascii_lowercase().as_str() {
        "pump" | ".pump" => Some(ChunkConfig::Pump),
        "anvil" | "mca" | ".mca" => Some(ChunkConfig::Anvil(anvil_default)),
        "linear" | ".linear" => Some(ChunkConfig::Linear),
        _ => None,
    }
}
