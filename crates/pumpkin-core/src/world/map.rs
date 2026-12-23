use crate::command::commands::locate::structure_set_containing;
use crate::entity::player::Player;
use crate::world::World;
use pumpkin_data::{
    map_color::MapColor,
    structures::{StructureKeys, StructurePlacementType, StructureSet},
    tag::{self, RegistryKey, WorldgenBiome},
};
use pumpkin_world::{
    generation::generator::structure_finder::{
        StructureSearch, find_nearest_structure, find_nearest_structure_start,
    },
    world_info::data_files::{
        MAP_COLORS_LEN, MAX_MAP_SCALE, NO_MAP_ID, read_map_index, write_map_index,
    },
};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use tracing::warn;
const MAP_BRIGHTNESS_LOW: u8 = 0;
const MAP_BRIGHTNESS_NORMAL: u8 = 1;
const MAP_BRIGHTNESS_HIGH: u8 = 2;
const MAP_BRIGHTNESS_LOWEST: u8 = 3;

use dashmap::DashMap;
use pumpkin_data::{dimension::Dimension, map_decoration::MapDecorationType};
use pumpkin_protocol::{codec::var_int::VarInt, java::client::play::MapIcon};
use pumpkin_util::{
    math::{position::BlockPos, vector2::Vector2},
    text::TextComponent,
};
use rustc_hash::FxBuildHasher;
use std::{
    io,
    ops::Range,
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use pumpkin_nbt::NbtCompound;

mod storage;
use storage::MapStorage;

/// A live marker source may be unavailable or no longer valid. Moving the
/// anchor removes the old decoration; it does not mark the new location.
pub enum MapOverlaySource {
    Unavailable,
    Missing,
    Present { anchor: BlockPos, caption: String },
}

type MapOverlaySourceHook = fn(&super::World, &MapOverlay) -> MapOverlaySource;

static OVERLAY_SOURCE: OnceLock<MapOverlaySourceHook> = OnceLock::new();

pub fn install_overlay_source_hook(hook: MapOverlaySourceHook) -> bool {
    OVERLAY_SOURCE.set(hook).is_ok()
}

pub struct MapManager {
    pub maps: DashMap<i32, Arc<Mutex<MapData>>, FxBuildHasher>,
    storage: Option<MapStorage>,
    last_map_id: AtomicI32,
    index_dirty: AtomicBool,
}

impl Default for MapManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MapManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            maps: DashMap::with_hasher_and_shard_amount(FxBuildHasher, 4),
            storage: None,
            last_map_id: AtomicI32::new(NO_MAP_ID),
            index_dirty: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn for_world(path: &Path, legacy_next_map_id: i32) -> Self {
        let storage = MapStorage::new(path);
        let saved = read_map_index(path)
            .unwrap_or_else(|err| {
                warn!("Failed to load maps/last_id.dat, using existing maps: {err}");
                None
            })
            .unwrap_or(NO_MAP_ID);
        // An interrupted index save or legacy world must never reuse an existing ID.
        let last = saved
            .max(legacy_next_map_id.saturating_sub(1))
            .max(storage.highest_id());
        Self {
            storage: Some(storage),
            last_map_id: AtomicI32::new(last),
            index_dirty: AtomicBool::new(last != saved),
            ..Self::new()
        }
    }

    #[must_use]
    pub fn get_map(&self, id: i32) -> Option<Arc<Mutex<MapData>>> {
        if let Some(map) = self.maps.get(&id) {
            return Some(map.clone());
        }
        let saved = self.storage.as_ref()?.read(id)?;
        Some(
            self.maps
                .entry(id)
                .or_insert_with(|| Arc::new(Mutex::new(saved)))
                .clone(),
        )
    }

    /// Reserve the next unused map ID without wrapping a full index.
    #[must_use]
    pub fn next_map_id(&self) -> Option<i32> {
        let last = self
            .last_map_id
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |id| id.checked_add(1))
            .ok()?;
        self.index_dirty.store(true, Ordering::Release);
        Some(last + 1)
    }

    pub fn save_dirty(&self) -> io::Result<()> {
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        let _save_gate = storage
            .save_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Do not hold a map or table lock while compressing and writing a save.
        let maps: Vec<_> = self
            .maps
            .iter()
            .map(|map| (*map.key(), map.value().clone()))
            .collect();
        let mut error = if self.index_dirty.swap(false, Ordering::AcqRel)
            && let Err(err) = write_map_index(
                &storage.world_path,
                self.last_map_id.load(Ordering::Acquire),
            ) {
            self.index_dirty.store(true, Ordering::Release);
            Some(io::Error::other(err.to_string()))
        } else {
            None
        };
        for (id, map) in maps {
            let payload = {
                let mut data = map.lock().unwrap_or_else(PoisonError::into_inner);
                if !std::mem::take(&mut data.save_dirty) {
                    continue;
                }
                storage::encode(&data)
            };
            if let Err(write_error) = storage.write(id, payload) {
                map.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .save_dirty = true;
                error.get_or_insert(write_error);
            }
        }
        error.map_or(Ok(()), Err)
    }

    #[must_use]
    pub fn create_map(
        &self,
        id: i32,
        dimension: &Dimension,
        x: i32,
        z: i32,
        scale: i8,
    ) -> Arc<Mutex<MapData>> {
        self.create_named_map(id, dimension.minecraft_name.to_owned(), x, z, scale)
    }

    #[must_use]
    pub fn create_fresh_map(
        &self,
        id: i32,
        dimension: String,
        x: f64,
        z: f64,
        scale: i8,
    ) -> Arc<Mutex<MapData>> {
        let map = Arc::new(Mutex::new(MapData::create_fresh(dimension, x, z, scale)));
        self.maps.insert(id, map.clone());
        map
    }

    fn create_named_map(
        &self,
        id: i32,
        dimension: String,
        x: i32,
        z: i32,
        scale: i8,
    ) -> Arc<Mutex<MapData>> {
        let map = Arc::new(Mutex::new(MapData::new_named(dimension, x, z, scale)));
        self.maps.insert(id, map.clone());
        map
    }
}

pub struct MapData {
    pub scale: i8,
    pub locked: bool,
    pub tracking_position: bool,
    pub unlimited_tracking: bool,
    pub dimension: String,
    pub(crate) decoration_revision: u64,
    pub center_x: i32,
    pub center_z: i32,
    pub colors: Box<[u8; 128 * 128]>,
    pub decorations: Vec<MapDecoration>,
    overlays: Vec<MapOverlay>,
    raster_revision: u64,
    pub fully_updated: bool,
    save_dirty: bool,
    extra: NbtCompound,
}

impl MapData {
    fn new_named(dimension: String, x: i32, z: i32, scale: i8) -> Self {
        Self {
            scale: scale.clamp(0, MAX_MAP_SCALE),
            locked: false,
            tracking_position: true,
            unlimited_tracking: false,
            decoration_revision: 0,
            dimension,
            center_x: x,
            center_z: z,
            colors: Box::new([0; 128 * 128]),
            decorations: Vec::new(),
            overlays: Vec::new(),
            raster_revision: 0,
            fully_updated: false,
            save_dirty: true,
            extra: NbtCompound::new(),
        }
    }

    #[must_use]
    pub fn create_fresh(dimension: String, x: f64, z: f64, scale: i8) -> Self {
        let scale = scale.clamp(0, MAX_MAP_SCALE);
        let size = 128 * (1 << scale);
        let grid_x = ((x + 64.0) / f64::from(size)).floor() as i32;
        let grid_z = ((z + 64.0) / f64::from(size)).floor() as i32;
        let center_x = grid_x * size + size / 2 - 64;
        let center_z = grid_z * size + size / 2 - 64;
        Self::new_named(dimension, center_x, center_z, scale)
    }

    const fn mark_decorations_changed(&mut self) {
        self.decoration_revision = self.decoration_revision.wrapping_add(1);
        self.save_dirty = true;
    }

    pub fn add_target_decoration(&mut self, target: BlockPos, icon_type: i32) {
        let scale = 1 << self.scale;
        let dx = (target.0.x - self.center_x) as f32 / scale as f32;
        let dz = (target.0.z - self.center_z) as f32 / scale as f32;
        let icon_x = (dx * 2.0 + 0.5).floor().clamp(-128.0, 127.0) as i8;
        let icon_z = (dz * 2.0 + 0.5).floor().clamp(-128.0, 127.0) as i8;
        self.decorations.push(MapDecoration {
            icon_type,
            x: icon_x,
            z: icon_z,
            direction: 8,
            display_name: None,
        });
        self.mark_decorations_changed();
    }

    /// Ports vanilla `MapItem.renderBiomePreviewMap`.
    pub fn render_biome_preview(&mut self, world: &World) {
        if world.dimension.minecraft_name != self.dimension {
            return;
        }
        let scale = 1 << self.scale;
        let start_x = self.center_x / scale - 64;
        let start_z = self.center_z / scale - 64;
        let sea_level = world.sea_level;
        let world_gen = world.level.world_gen();

        let mut biome_ids = vec![0u8; MAP_COLORS_LEN];
        world_gen.sample_biome_ids_grid(start_x, start_z, scale, sea_level, 128, &mut biome_ids);
        let watery: Vec<bool> = biome_ids
            .iter()
            .map(|&id| {
                WorldgenBiome::MINECRAFT_WATER_ON_MAP_OUTLINES
                    .1
                    .contains(&u16::from(id))
            })
            .collect();

        for x in 1..127 {
            for z in 1..127 {
                let mut water_neighbors = 0u8;
                for dx in -1i32..=1 {
                    for dz in -1i32..=1 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nx = (x as i32 + dx) as usize;
                        let nz = (z as i32 + dz) as usize;
                        if watery[nz * 128 + nx] {
                            water_neighbors += 1;
                        }
                    }
                }

                let mut brightness = MAP_BRIGHTNESS_LOWEST;
                let mut color = MapColor::NONE_0;
                if watery[z * 128 + x] {
                    color = MapColor::COLOR_ORANGE;
                    if water_neighbors > 7 && z % 2 == 0 {
                        let stripe = ((x as i32 + ((z as f32).sin() * 7.0) as i32) / 8) % 5;
                        brightness = match stripe {
                            0 | 4 => MAP_BRIGHTNESS_LOW,
                            1 | 3 => MAP_BRIGHTNESS_NORMAL,
                            2 => MAP_BRIGHTNESS_HIGH,
                            _ => brightness,
                        };
                    } else if water_neighbors > 7 {
                        color = MapColor::NONE_0;
                    } else if water_neighbors > 5 {
                        brightness = MAP_BRIGHTNESS_NORMAL;
                    } else if water_neighbors > 1 {
                        brightness = MAP_BRIGHTNESS_LOW;
                    }
                } else if water_neighbors > 0 {
                    color = MapColor::COLOR_BROWN;
                    brightness = if water_neighbors > 3 {
                        MAP_BRIGHTNESS_NORMAL
                    } else {
                        MAP_BRIGHTNESS_LOWEST
                    };
                }

                if color != MapColor::NONE_0 {
                    self.set_color(x, z, color.id * 4 + brightness);
                }
            }
        }

        self.fully_updated = true;
    }

    pub fn decoration_icons(&self) -> impl Iterator<Item = MapIcon> + '_ {
        self.decorations
            .iter()
            .map(|decoration| MapIcon {
                icon_type: VarInt(decoration.icon_type),
                x: decoration.x,
                z: decoration.z,
                direction: decoration.direction,
                display_name: decoration
                    .display_name
                    .as_ref()
                    .map(|name| TextComponent::text(name.clone())),
            })
            .chain(self.overlay_icons())
    }

    pub fn set_color(&mut self, x: usize, z: usize, color: u8) {
        if x < 128 && z < 128 {
            let idx = z * 128 + x;
            if self.colors[idx] != color {
                self.colors[idx] = color;
                self.raster_revision = self.raster_revision.wrapping_add(1);
                self.save_dirty = true;
            }
        }
    }

    /// A viewer advances its own receipt only when its raster packet is queued.
    pub(crate) const fn raster_revision(&self) -> u64 {
        self.raster_revision
    }

    /// The exact source is toggled independently of its icon position.
    /// A station next to its track, for example, draws at the track.
    #[must_use]
    pub fn toggle_overlay(&mut self, marker: MapOverlay) -> bool {
        if !marker.valid() || self.project_marker(marker.source, 0.5).is_none() {
            return false;
        }
        let previous = self
            .overlays
            .iter()
            .position(|saved| saved.source == marker.source && saved.kind == marker.kind);
        if let Some(index) = previous {
            if self.overlays[index] == marker {
                self.overlays.remove(index);
            } else {
                self.overlays[index] = marker;
            }
        } else {
            let tracked_native = self
                .decorations
                .iter()
                .filter(|icon| {
                    u32::try_from(icon.icon_type)
                        .ok()
                        .and_then(MapDecorationType::from_id)
                        .is_some_and(|kind| kind.track_count)
                })
                .count();
            if self.overlays.len() + tracked_native >= MAX_MAP_MARKERS {
                return false;
            }
            self.overlays.push(marker);
        }
        self.mark_decorations_changed();
        true
    }

    fn project_marker(&self, pos: BlockPos, center: f64) -> Option<(i8, i8)> {
        let units_per_pixel = f64::from(1 << self.scale);
        let x = (f64::from(pos.0.x) - f64::from(self.center_x) + center) / units_per_pixel;
        let z = (f64::from(pos.0.z) - f64::from(self.center_z) + center) / units_per_pixel;
        ((-63.0..=63.0).contains(&x) && (-63.0..=63.0).contains(&z))
            .then_some(((x * 2.0 + 0.5) as i8, (z * 2.0 + 0.5) as i8))
    }

    pub(crate) fn overlay_icons(&self) -> impl Iterator<Item = MapIcon> + '_ {
        self.overlays.iter().filter_map(|overlay| {
            let (x, z) = self.project_marker(overlay.anchor, 0.0)?;
            // Java 26.4.1 has a built-in-only decoration registry. Unmodified
            // clients get a real native waypoint and can read the ordinary
            // caption. A renderer can recognize the typed sprite in its style.
            Some(MapIcon {
                icon_type: VarInt(MapDecorationType::RED_X.id as i32),
                x,
                z,
                direction: 0,
                display_name: Some(
                    TextComponent::text(overlay.caption.clone())
                        .insertion(format!("moddedmc:map_overlay/{}", overlay.kind)),
                ),
            })
        })
    }

    fn refresh_overlay_sources(
        &mut self,
        x_range: Range<usize>,
        z_range: Range<usize>,
        mut source: impl FnMut(&MapOverlay) -> MapOverlaySource,
    ) {
        let scale = 1i64 << self.scale;
        let (center_x, center_z) = (self.center_x, self.center_z);
        let sampled = |value: i32, center: i32, range: &Range<usize>| {
            usize::try_from((i64::from(value) - i64::from(center)).div_euclid(scale) + 64)
                .is_ok_and(|pixel| range.contains(&pixel))
        };
        let mut changed = false;
        self.overlays.retain_mut(|overlay| {
            if !sampled(overlay.anchor.0.x, center_x, &x_range)
                || !sampled(overlay.anchor.0.z, center_z, &z_range)
            {
                return true;
            }
            match source(overlay) {
                MapOverlaySource::Unavailable => true,
                MapOverlaySource::Present { anchor, caption } if anchor == overlay.anchor => {
                    if overlay.caption != caption && caption.len() <= 256 {
                        overlay.caption = caption;
                        changed = true;
                    }
                    true
                }
                MapOverlaySource::Missing | MapOverlaySource::Present { .. } => {
                    changed = true;
                    false
                }
            }
        });
        if changed {
            self.mark_decorations_changed();
        }
    }

    pub fn update(&mut self, player: &Player) {
        let world = player.world();
        if self.dimension != world.dimension.minecraft_name {
            return;
        }
        let scale = 1 << self.scale;
        let center_x = self.center_x;
        let center_z = self.center_z;

        let player_pos = player.position();
        let player_x = player_pos.x as i32;
        let player_z = player_pos.z as i32;

        let start_img_x = ((player_x - center_x) / scale + 64).clamp(0, 127) as usize;
        let start_img_z = ((player_z - center_z) / scale + 64).clamp(0, 127) as usize;

        let radius = 16;
        let (range_x, range_z) = if self.fully_updated {
            (
                (start_img_x.saturating_sub(radius))..(start_img_x + radius).min(128),
                (start_img_z.saturating_sub(radius))..(start_img_z + radius).min(128),
            )
        } else {
            self.fully_updated = true;
            (0..128, 0..128)
        };

        for img_x in range_x.clone() {
            let mut prev_y = -1;
            for img_z in range_z.clone() {
                let world_x = (img_x as i32 - 64) * scale + center_x;
                let world_z = (img_z as i32 - 64) * scale + center_z;

                if !world
                    .level
                    .is_chunk_loaded(&Vector2::new(world_x >> 4, world_z >> 4))
                {
                    prev_y = -1;
                    continue;
                }

                let top_y = world.get_top_block(Vector2::new(world_x, world_z));
                let state = world.get_block_state_id(&BlockPos::new(world_x, top_y, world_z));
                let color_base = pumpkin_data::content::state_map_color(state)
                    .unwrap_or_else(|| state.to_block().map_color);

                let mut brightness = 2; // Normal
                if prev_y != -1 {
                    if top_y > prev_y {
                        brightness = 3; // High
                    } else if top_y < prev_y {
                        brightness = 1; // Low
                    }
                }
                prev_y = top_y;

                let color = color_base * 4 + brightness;
                self.set_color(img_x, img_z, color);
            }
        }
        if let Some(resolver) = OVERLAY_SOURCE.get() {
            self.refresh_overlay_sources(range_x, range_z, |overlay| resolver(&world, overlay));
        }
    }
}

const MAX_MAP_MARKERS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapOverlay {
    pub kind: String,
    pub source: BlockPos,
    pub anchor: BlockPos,
    pub caption: String,
}

impl MapOverlay {
    fn valid(&self) -> bool {
        let Some((namespace, path)) = self.kind.split_once(':') else {
            return false;
        };
        self.kind.len() <= 128
            && self.caption.len() <= 256
            && !namespace.is_empty()
            && !path.is_empty()
            && namespace.bytes().all(|ch| {
                ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'_' | b'-')
            })
            && path.split('/').all(|part| {
                !part.is_empty()
                    && part.bytes().all(|ch| {
                        ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'_' | b'-')
                    })
            })
            && crate::world::World::is_valid(self.source)
            && crate::world::World::is_valid(self.anchor)
    }
}

#[derive(Clone)]
pub struct MapDecoration {
    pub icon_type: i32,
    pub x: i8,
    pub z: i8,
    pub direction: i8,
    pub display_name: Option<String>,
}

/// Finds the nearest structure matching a `#tag` or single structure ID for an exploration map.
#[must_use]
pub fn find_nearest_structure_for_destination(
    world: &World,
    origin: BlockPos,
    destination: &str,
    search_radius: i32,
) -> Option<BlockPos> {
    let structure_keys: Vec<StructureKeys> = if let Some(raw_tag) = destination.strip_prefix('#') {
        let tag_key = if raw_tag.contains(':') {
            raw_tag.to_string()
        } else {
            format!("minecraft:{raw_tag}")
        };
        tag::get_tag_values(RegistryKey::WorldgenStructure, &tag_key)?
            .iter()
            .filter_map(StructureKeys::from_name)
            .collect()
    } else {
        let key_name = destination
            .strip_prefix("minecraft:")
            .unwrap_or(destination);
        vec![StructureKeys::from_name(key_name)?]
    };

    if structure_keys.is_empty() {
        return None;
    }

    let world_gen = world.level.world_gen();
    let mut scans: Vec<(usize, Vec<StructureKeys>)> = Vec::new();
    for key in structure_keys {
        let Some(set_index) = structure_set_containing(key) else {
            continue;
        };
        if !world_gen.can_locate_structure(set_index, key) {
            continue;
        }
        if let Some((_, keys)) = scans.iter_mut().find(|(idx, _)| *idx == set_index) {
            keys.push(key);
        } else {
            scans.push((set_index, vec![key]));
        }
    }

    let mut best: Option<(BlockPos, i64)> = None;
    for (set_index, keys) in scans {
        let set = &StructureSet::all()[set_index];
        let found = match &set.placement.placement_type {
            StructurePlacementType::ConcentricRings(_) => {
                let search = world_gen.global_structure_cache().map(|cache| {
                    find_nearest_structure(
                        origin,
                        &[&set.placement],
                        search_radius,
                        world.level.seed.0 as i64,
                        cache,
                    )
                });
                match search {
                    Some(StructureSearch::Found(pos)) => Some(pos),
                    _ => None,
                }
            }
            StructurePlacementType::RandomSpread(_) => {
                find_nearest_structure_start(origin, set, &keys, search_radius, &world_gen)
                    .map(|(pos, _)| pos)
            }
        };

        if let Some(pos) = found {
            let dx = i64::from(pos.0.x - origin.0.x);
            let dz = i64::from(pos.0.z - origin.0.z);
            let dist_sq = dx * dx + dz * dz;
            if best.is_none_or(|(_, best_dist)| dist_sq < best_dist) {
                best = Some((pos, dist_sq));
            }
        }
    }

    best.map(|(pos, _)| pos)
}

/// Creates a new exploration map pointing at `target` with biome outline preview and target icon.
#[must_use]
pub fn create_exploration_map(
    world: &World,
    target: BlockPos,
    zoom: i8,
    decoration_id: i32,
) -> Option<i32> {
    let server = world.server.upgrade()?;
    let map_id = server.next_map_id()?;
    let map = server.map_manager.create_fresh_map(
        map_id,
        world.dimension.minecraft_name.to_owned(),
        f64::from(target.0.x),
        f64::from(target.0.z),
        zoom,
    );
    let mut data = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    data.unlimited_tracking = true;
    data.render_biome_preview(world);
    data.add_target_decoration(target, decoration_id);
    drop(data);
    Some(map_id)
}

/// Resolves `minecraft:map_post_processing` (`MapItem.onCraftedPostProcess`) on a crafted map stack.
pub fn resolve_map_post_processing(
    stack: &mut pumpkin_data::item_stack::ItemStack,
    server: &crate::server::Server,
) -> bool {
    use pumpkin_data::data_component::DataComponent;
    use pumpkin_data::data_component_impl::{MapIdImpl, MapPostProcessing, MapPostProcessingImpl};

    let Some(post) = stack
        .get_data_component::<MapPostProcessingImpl>()
        .and_then(|p| p.processing)
    else {
        return false;
    };
    let Some(orig_id) = stack.get_data_component::<MapIdImpl>().map(|m| m.id) else {
        return false;
    };
    let Some(orig_arc) = server.map_manager.get_map(orig_id) else {
        return false;
    };
    let Ok(orig) = orig_arc.try_lock() else {
        return false;
    };
    let Some(new_id) = server.next_map_id() else {
        return false;
    };
    match post {
        MapPostProcessing::Scale => {
            let new_scale = (orig.scale + 1).min(MAX_MAP_SCALE);
            let new_arc = server.map_manager.create_fresh_map(
                new_id,
                orig.dimension.clone(),
                f64::from(orig.center_x),
                f64::from(orig.center_z),
                new_scale,
            );
            if let Ok(mut new_map) = new_arc.try_lock() {
                new_map.tracking_position = orig.tracking_position;
                new_map.unlimited_tracking = orig.unlimited_tracking;
            }
        }
        MapPostProcessing::Lock => {
            let new_arc = server.map_manager.create_named_map(
                new_id,
                orig.dimension.clone(),
                orig.center_x,
                orig.center_z,
                orig.scale,
            );
            if let Ok(mut new_map) = new_arc.try_lock() {
                new_map.locked = true;
                new_map.tracking_position = orig.tracking_position;
                new_map.unlimited_tracking = orig.unlimited_tracking;
                *new_map.colors = *orig.colors;
                new_map.decorations.clone_from(&orig.decorations);
                new_map.overlays.clone_from(&orig.overlays);
                new_map.extra.clone_from(&orig.extra);
                new_map.save_dirty = true;
                new_map.fully_updated = true;
            }
        }
    }
    stack
        .patch
        .retain(|(id, _)| *id != DataComponent::MapPostProcessing);
    stack.set_data_component(MapIdImpl { id: new_id });
    true
}

#[cfg(test)]
mod overlay_source_tests {
    use super::*;

    fn station() -> MapOverlay {
        MapOverlay {
            kind: "create:station".into(),
            source: BlockPos::new(5, 151, 3),
            anchor: BlockPos::new(3, 151, 1),
            caption: "Foundry Halt".into(),
        }
    }

    #[test]
    fn toggling_uses_the_current_marker_not_just_its_source() {
        let mut map = MapData::new_named("minecraft:overworld".into(), 0, 0, 0);
        let old = station();
        assert!(map.toggle_overlay(old.clone()));
        let renamed = MapOverlay {
            caption: "Foundry Relay".into(),
            ..old
        };
        assert!(map.toggle_overlay(renamed.clone()));
        assert_eq!(map.overlays, std::slice::from_ref(&renamed));
        assert!(map.toggle_overlay(renamed));
        assert!(map.overlays.is_empty());
    }

    #[test]
    fn a_full_map_can_still_refresh_an_existing_marker() {
        let mut map = MapData::new_named("minecraft:overworld".into(), 0, 0, 0);
        for y in 0..MAX_MAP_MARKERS as i32 {
            assert!(map.toggle_overlay(MapOverlay {
                source: BlockPos::new(5, y, 3),
                ..station()
            }));
        }
        assert!(!map.toggle_overlay(MapOverlay {
            source: BlockPos::new(5, -1, 3),
            ..station()
        }));
        assert!(map.toggle_overlay(MapOverlay {
            caption: "Renamed".into(),
            ..station()
        }));
        assert_eq!(map.overlays.len(), MAX_MAP_MARKERS);
        assert_eq!(map.overlays[151].caption, "Renamed");
    }

    #[test]
    fn only_the_sampled_target_updates_and_a_moved_target_is_removed() {
        let mut map = MapData::new_named("minecraft:overworld".into(), 0, 0, 1);
        assert!(map.toggle_overlay(station()));
        let original = map.decoration_revision;
        map.save_dirty = false;
        map.refresh_overlay_sources(65..66, 65..66, |_| {
            panic!("target is outside the sampled pixel")
        });
        assert!(!map.save_dirty);
        map.refresh_overlay_sources(65..66, 64..65, |_| MapOverlaySource::Unavailable);
        assert_eq!(map.overlays, [station()]);
        assert!(!map.save_dirty);
        assert_eq!(map.decoration_revision, original);
        map.refresh_overlay_sources(65..66, 64..65, |marker| MapOverlaySource::Present {
            anchor: marker.anchor,
            caption: "Foundry Relay".into(),
        });
        assert_eq!(map.overlays[0].caption, "Foundry Relay");
        assert_eq!(map.decoration_revision, original + 1);
        assert!(map.save_dirty);
        map.save_dirty = false;
        map.refresh_overlay_sources(65..66, 64..65, |_| MapOverlaySource::Present {
            anchor: BlockPos::new(5, 151, 1),
            caption: "New Location".into(),
        });
        assert!(map.overlays.is_empty());
        assert!(map.save_dirty);
        assert_eq!(map.decoration_revision, original + 2);
    }
}
