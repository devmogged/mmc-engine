use crate::entity::player::Player;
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
        }
    }

    #[must_use]
    pub fn for_world(path: &Path) -> Self {
        Self {
            storage: Some(MapStorage::new(path)),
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

    /// An existing map file can be ahead of level metadata after an interrupted save.
    #[must_use]
    pub(crate) fn next_id_floor(&self) -> i32 {
        self.storage.as_ref().map_or(0, MapStorage::next_id_floor)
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
        let mut error = None;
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
    pub dimension: String,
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
            scale,
            locked: false,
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
        if let Some(index) = previous
            && self.overlays[index] == marker
        {
            self.overlays.remove(index);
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
            if let Some(index) = previous {
                self.overlays[index] = marker;
            } else {
                self.overlays.push(marker);
            }
        }
        self.save_dirty = true;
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
            // Java 26.3 has a built-in-only decoration registry. Unmodified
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
        let scale = 1_i64 << self.scale;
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
        self.save_dirty |= changed;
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
            let new_scale = (orig.scale + 1).min(4);
            let _ = server.map_manager.create_named_map(
                new_id,
                orig.dimension.clone(),
                orig.center_x,
                orig.center_z,
                new_scale,
            );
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
                *new_map.colors = *orig.colors;
                new_map.decorations.clone_from(&orig.decorations);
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
    fn only_the_sampled_target_updates_and_a_moved_target_is_removed() {
        let mut map = MapData::new_named("minecraft:overworld".into(), 0, 0, 1);
        assert!(map.toggle_overlay(station()));
        map.save_dirty = false;
        map.refresh_overlay_sources(65..66, 65..66, |_| {
            panic!("target is outside the sampled pixel")
        });
        assert!(!map.save_dirty);
        map.refresh_overlay_sources(65..66, 64..65, |_| MapOverlaySource::Unavailable);
        assert_eq!(map.overlays, [station()]);
        assert!(!map.save_dirty);
        map.refresh_overlay_sources(65..66, 64..65, |marker| MapOverlaySource::Present {
            anchor: marker.anchor,
            caption: "Foundry Relay".into(),
        });
        assert_eq!(map.overlays[0].caption, "Foundry Relay");
        assert!(map.save_dirty);
        map.save_dirty = false;
        map.refresh_overlay_sources(65..66, 64..65, |_| MapOverlaySource::Present {
            anchor: BlockPos::new(5, 151, 1),
            caption: "New Location".into(),
        });
        assert!(map.overlays.is_empty());
        assert!(map.save_dirty);
    }
}
