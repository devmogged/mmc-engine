use serde::{Deserialize, Deserializer, Serialize};

use crate::{chunk::ChunkConfig, lighting::LightingEngineConfig};

/// Configuration for world and level-specific settings.
///
/// Currently, it includes chunk-related options; more settings may be added later.
#[derive(Deserialize, Serialize, Clone, toml_spanner::Toml)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct LevelConfig {
    /// Configuration for chunk behaviour and management.
    #[toml(default = Self::default().chunk)]
    pub chunk: ChunkConfig,
    /// Configuration for lighting engine propagation mode.
    #[serde(default)]
    #[toml(default = Self::default().lighting)]
    pub lighting: LightingEngineConfig,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    #[serde(default = "default_autosave_ticks")]
    #[toml(default = Self::default().autosave_ticks)]
    pub autosave_ticks: u64,
    /// Margins for ticking entities in parallel islands.
    #[serde(default)]
    #[toml(default = Self::default().entity_islands)]
    pub entity_islands: EntityIslandsConfig,
    /// Configuration for server-driven distant terrain LOD streaming (up to 2,048 chunks).
    #[serde(default)]
    #[toml(default = Self::default().distant_lod, with = crate::toml_adapters::serde_value)]
    pub distant_lod: DistantLodConfig,
    /// Skip writing newly generated chunks that have never been modified by players or gameplay.
    /// Off by default so explored and pregenerated worlds remain fully materialized on disk.
    /// Any modified chunk is always saved as a complete materialized chunk.
    #[serde(default)]
    #[toml(default = Self::default().elide_untouched_chunks)]
    pub elide_untouched_chunks: bool,
    /// Threads that read and write region files; 0 picks the core count, at least 16.
    /// Raise it for storage with high latency, such as network volumes.
    #[serde(default)]
    #[toml(default = Self::default().chunk_io_threads)]
    pub chunk_io_threads: usize,
    // TODO: More options
}

/// Hardware/bandwidth tier presets for distant terrain LOD streaming.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DistantLodPreset {
    /// Disable distant terrain LOD streaming; only normal `view_distance` chunks are sent.
    Off,
    /// Low-CPU / low-bandwidth tier (Raspberry Pi 5 / 2 Mbps uplink): up to 1,024 chunks,
    /// 16-block near LOD cells, 1 background worker, 128 KiB/s per player.
    Eco,
    /// Default tier: up to 2,048 chunks, 8-block near LOD cells, 2 background workers,
    /// 512 KiB/s per player.
    #[default]
    Balanced,
    /// High-end laptop / desktop / LAN tier: full 2,048 chunks, 4-block near LOD cells,
    /// 4 background workers, 2 MiB/s per player.
    Ultra,
}

/// Server-side settings for hierarchical clipmap LOD streaming out to 2,048 chunks.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct DistantLodConfig {
    /// Performance and bandwidth preset (`off`, `eco`, `balanced`, `ultra`).
    pub preset: DistantLodPreset,
    /// Explicit maximum distant render distance in chunks (`0..=2048`). Uses preset default if `None`.
    pub max_distance_chunks: Option<u16>,
    /// Explicit per-player LOD wire rate cap in bytes/second. Uses preset default if `None`.
    pub max_bytes_per_sec: Option<u32>,
    /// Explicit background SIMD LOD worker count (`1..=8`). Uses preset default if `None`.
    pub worker_threads: Option<u8>,
    /// Explicit finest LOD cell width in blocks (`4`, `8`, or `16`). Uses preset default if `None`.
    pub min_cell_blocks: Option<u8>,
    /// Explicit maximum cached chunk summaries for built/saved chunk LOD overlays.
    pub max_cached_chunks: Option<usize>,
}

impl DistantLodConfig {
    /// Maximum supported distant terrain radius in chunks (32,768 blocks).
    pub const MAX_DISTANCE_CHUNKS: u16 = 2048;

    /// Returns whether distant terrain LOD streaming is enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self.preset, DistantLodPreset::Off) && self.effective_max_distance() > 0
    }

    /// Returns the effective maximum distant render radius in chunks (`0..=2048`).
    #[must_use]
    pub const fn effective_max_distance(&self) -> u16 {
        let base = match self.preset {
            DistantLodPreset::Off => 0,
            DistantLodPreset::Eco => 1024,
            DistantLodPreset::Balanced | DistantLodPreset::Ultra => Self::MAX_DISTANCE_CHUNKS,
        };
        let requested = match self.max_distance_chunks {
            Some(v) => v,
            None => base,
        };
        if requested > Self::MAX_DISTANCE_CHUNKS {
            Self::MAX_DISTANCE_CHUNKS
        } else {
            requested
        }
    }

    /// Returns the finest LOD cell width in blocks (`4`, `8`, or `16`).
    #[must_use]
    pub const fn effective_min_cell_blocks(&self) -> u8 {
        let base = match self.preset {
            DistantLodPreset::Off | DistantLodPreset::Eco => 16,
            DistantLodPreset::Balanced => 8,
            DistantLodPreset::Ultra => 4,
        };
        let raw = match self.min_cell_blocks {
            Some(v) => v,
            None => base,
        };
        if raw <= 4 {
            4
        } else if raw <= 8 {
            8
        } else {
            16
        }
    }

    /// Returns the effective per-player wire rate cap in bytes/second.
    #[must_use]
    pub const fn effective_max_bytes_per_sec(&self) -> u32 {
        let base = match self.preset {
            DistantLodPreset::Off => 0,
            DistantLodPreset::Eco => 128 * 1024,
            DistantLodPreset::Balanced => 512 * 1024,
            DistantLodPreset::Ultra => 2 * 1024 * 1024,
        };
        match self.max_bytes_per_sec {
            Some(v) => v,
            None => base,
        }
    }

    /// Returns the effective number of background LOD sampling workers (`0..=8`).
    #[must_use]
    pub const fn effective_worker_threads(&self) -> usize {
        let base = match self.preset {
            DistantLodPreset::Off => 0,
            DistantLodPreset::Eco => 1,
            DistantLodPreset::Balanced => 2,
            DistantLodPreset::Ultra => 4,
        };
        let raw = match self.worker_threads {
            Some(v) => v,
            None => base,
        };
        if raw == 0 {
            0
        } else if raw > 8 {
            8
        } else {
            raw as usize
        }
    }

    /// Returns the maximum number of saved/loaded chunk summaries cached for LOD overlays.
    #[must_use]
    pub const fn effective_max_cached_chunks(&self) -> usize {
        let base = match self.preset {
            DistantLodPreset::Off => 0,
            DistantLodPreset::Eco => 65_536,
            DistantLodPreset::Balanced => 131_072,
            DistantLodPreset::Ultra => 524_288,
        };
        match self.max_cached_chunks {
            Some(v) => v,
            None => base,
        }
    }
}

/// Safety margins for ticking entities in parallel islands. Lower values tick more entities in
/// parallel but can let interactions run out of tick order.
#[derive(Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct EntityIslandsConfig {
    /// Blocks an entity whose tick is not audited can reach beyond its follow range.
    #[serde(deserialize_with = "EntityIslandsConfig::deserialize_unaudited_reach")]
    #[toml(default = Self::default().unaudited_reach, with = unaudited_reach)]
    pub unaudited_reach: f64,
    /// Blocks a hit from such an entity can throw an audited one in a tick. Raise it for TNT
    /// cannons.
    #[serde(deserialize_with = "EntityIslandsConfig::deserialize_knockback_reach")]
    #[toml(default = Self::default().knockback_reach, with = knockback_reach)]
    pub knockback_reach: f64,
}

impl EntityIslandsConfig {
    fn deserialize_unaudited_reach<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<f64, D::Error> {
        deserialize_margin(deserializer, Self::default().unaudited_reach)
    }

    fn deserialize_knockback_reach<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<f64, D::Error> {
        deserialize_margin(deserializer, Self::default().knockback_reach)
    }
}

fn deserialize_margin<'de, D: Deserializer<'de>>(
    deserializer: D,
    fallback: f64,
) -> Result<f64, D::Error> {
    let value = f64::deserialize(deserializer)?;
    Ok(if value.is_finite() {
        value.max(0.0)
    } else {
        fallback
    })
}

mod unaudited_reach {
    pub fn from_toml<'de>(
        ctx: &mut toml_spanner::Context<'de>,
        item: &toml_spanner::Item<'de>,
    ) -> Result<f64, toml_spanner::Failed> {
        super::toml_margin(
            ctx,
            item,
            super::EntityIslandsConfig::default().unaudited_reach,
        )
    }
}

mod knockback_reach {
    pub fn from_toml<'de>(
        ctx: &mut toml_spanner::Context<'de>,
        item: &toml_spanner::Item<'de>,
    ) -> Result<f64, toml_spanner::Failed> {
        super::toml_margin(
            ctx,
            item,
            super::EntityIslandsConfig::default().knockback_reach,
        )
    }
}

fn toml_margin<'de>(
    ctx: &mut toml_spanner::Context<'de>,
    item: &toml_spanner::Item<'de>,
    fallback: f64,
) -> Result<f64, toml_spanner::Failed> {
    let value = <f64 as toml_spanner::FromToml>::from_toml(ctx, item)?;
    Ok(if value.is_finite() {
        value.max(0.0)
    } else {
        fallback
    })
}

impl Default for EntityIslandsConfig {
    fn default() -> Self {
        Self {
            unaudited_reach: 16.0,
            knockback_reach: 4.0,
        }
    }
}

const fn default_autosave_ticks() -> u64 {
    6000 // Default to 5 minutes at 20 TPS
}

impl Default for LevelConfig {
    fn default() -> Self {
        Self {
            chunk: ChunkConfig::default(),
            lighting: LightingEngineConfig::default(),
            autosave_ticks: default_autosave_ticks(),
            entity_islands: EntityIslandsConfig::default(),
            distant_lod: DistantLodConfig::default(),
            elide_untouched_chunks: false,
            chunk_io_threads: 0,
        }
    }
}
