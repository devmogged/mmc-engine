use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError, RwLock},
};

use pumpkin_data::map_decoration::MapDecorationType;
use pumpkin_nbt::{
    NbtCompound,
    nbt_compress::{read_gzip_compound_tag, write_gzip_compound_tag},
    tag::NbtTag,
};
use pumpkin_world::world_info::{
    MAXIMUM_SUPPORTED_WORLD_DATA_VERSION,
    data_files::{decode_map_data, minecraft_data_dir},
};

use super::{MAX_MAP_MARKERS, MapData, MapDecoration, MapOverlay};
use pumpkin_util::math::position::BlockPos;

const DECORATIONS: &str = "pumpkin:decorations";
const OVERLAYS: &str = "moddedmc:map_overlays";

pub(super) struct MapStorage {
    pub(super) world_path: PathBuf,
    directory: PathBuf,
    ids: RwLock<HashSet<i32>>,
    pub(super) save_gate: Mutex<()>,
}

impl MapStorage {
    pub(super) fn new(world: &Path) -> Self {
        let directory = minecraft_data_dir(world).join("maps");
        let ids = match fs::read_dir(&directory) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .filter_map(|entry| {
                    let name = entry.file_name();
                    let id = name.to_str()?.strip_suffix(".dat")?.parse::<i32>().ok()?;
                    (id >= 0).then_some(id)
                })
                .collect(),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!("Failed to index saved maps: {error}");
                }
                HashSet::new()
            }
        };
        Self {
            world_path: world.to_owned(),
            directory,
            ids: RwLock::new(ids),
            save_gate: Mutex::new(()),
        }
    }

    pub(super) fn highest_id(&self) -> i32 {
        self.ids
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .max()
            .copied()
            .unwrap_or(-1)
    }

    fn path(&self, id: i32) -> PathBuf {
        self.directory.join(format!("{id}.dat"))
    }

    pub(super) fn read(&self, id: i32) -> Option<MapData> {
        if !self
            .ids
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&id)
        {
            return None;
        }
        let load = || {
            let path = self.path(id);
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(io::Error::other("map is not a regular saved-data file"));
            }
            let root = read_gzip_compound_tag(File::open(path)?).map_err(io::Error::other)?;
            root.get_compound("data")
                .and_then(decode)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid saved map"))
        };
        match load() {
            Ok(map) => Some(map),
            Err(error) => {
                self.ids
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                tracing::warn!("Failed to load map {id}: {error}");
                None
            }
        }
    }

    pub(super) fn write(&self, id: i32, data: NbtCompound) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", MAXIMUM_SUPPORTED_WORLD_DATA_VERSION);
        root.put_compound("data", data);
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        write_gzip_compound_tag(root, file.as_file_mut()).map_err(io::Error::other)?;
        file.as_file().sync_all()?;
        file.persist(self.path(id)).map_err(|error| error.error)?;
        self.ids
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id);
        Ok(())
    }
}

fn decode(data: &NbtCompound) -> Option<MapData> {
    let saved = decode_map_data(data).ok()?;
    let mut map = MapData::new_named(saved.dimension, saved.center_x, saved.center_z, saved.scale);
    map.locked = saved.locked;
    map.tracking_position = saved.tracking_position;
    map.unlimited_tracking = saved.unlimited_tracking;
    map.colors = saved.colors;
    map.decorations = data
        .get_list(DECORATIONS)
        .unwrap_or_default()
        .iter()
        .take(MAX_MAP_MARKERS)
        .filter_map(decode_decoration)
        .collect();
    map.overlays = data
        .get_list(OVERLAYS)
        .unwrap_or_default()
        .iter()
        .take(MAX_MAP_MARKERS)
        .filter_map(decode_overlay)
        .collect();
    // Keep vanilla banner/frame data and mod fields we don't interpret.
    for (name, tag) in &data.child_tags {
        if !matches!(
            name.as_ref(),
            "dimension"
                | "xCenter"
                | "zCenter"
                | "scale"
                | "locked"
                | "trackingPosition"
                | "unlimitedTracking"
                | "colors"
                | DECORATIONS
                | OVERLAYS
        ) {
            map.extra.put(name, tag.clone());
        }
    }
    map.fully_updated = true;
    map.save_dirty = false;
    Some(map)
}

fn decode_decoration(tag: &NbtTag) -> Option<MapDecoration> {
    let NbtTag::Compound(tag) = tag else {
        return None;
    };
    let icon_type =
        i32::try_from(MapDecorationType::from_name(tag.get_string("type")?)?.id).ok()?;
    let direction = tag.get_byte("rotation")?;
    if !(0..=15).contains(&direction) {
        return None;
    }
    Some(MapDecoration {
        icon_type,
        x: tag.get_byte("x")?,
        z: tag.get_byte("z")?,
        direction,
        display_name: tag.get_string("name").map(str::to_owned),
    })
}

fn decode_overlay(tag: &NbtTag) -> Option<MapOverlay> {
    let NbtTag::Compound(tag) = tag else {
        return None;
    };
    let &[sx, sy, sz] = tag.get_int_array("source")? else {
        return None;
    };
    let &[x, y, z] = tag.get_int_array("anchor")? else {
        return None;
    };
    let marker = MapOverlay {
        kind: tag.get_string("kind")?.to_owned(),
        source: BlockPos::new(sx, sy, sz),
        anchor: BlockPos::new(x, y, z),
        caption: tag.get_string("caption")?.to_owned(),
    };
    marker.valid().then_some(marker)
}

fn encode_overlay(marker: &MapOverlay) -> NbtTag {
    let mut tag = NbtCompound::new();
    tag.put_string("kind", marker.kind.clone());
    tag.put(
        "source",
        NbtTag::IntArray(vec![
            marker.source.0.x,
            marker.source.0.y,
            marker.source.0.z,
        ]),
    );
    tag.put(
        "anchor",
        NbtTag::IntArray(vec![
            marker.anchor.0.x,
            marker.anchor.0.y,
            marker.anchor.0.z,
        ]),
    );
    tag.put_string("caption", marker.caption.clone());
    NbtTag::Compound(tag)
}

pub(super) fn encode(map: &MapData) -> NbtCompound {
    let mut data = map.extra.clone();
    data.put_string("dimension", map.dimension.clone());
    data.put_int("xCenter", map.center_x);
    data.put_int("zCenter", map.center_z);
    data.put_byte("scale", map.scale);
    data.put_bool("locked", map.locked);
    data.put_bool("trackingPosition", map.tracking_position);
    data.put_bool("unlimitedTracking", map.unlimited_tracking);
    let colors = map.colors.iter().copied().map(u8::cast_signed).collect();
    data.put("colors", NbtTag::ByteArray(colors));
    data.put_list(
        DECORATIONS,
        map.decorations
            .iter()
            .take(MAX_MAP_MARKERS)
            .filter_map(|marker| {
                let icon = MapDecorationType::from_id(u32::try_from(marker.icon_type).ok()?)?;
                let mut tag = NbtCompound::new();
                tag.put_string("type", icon.name.to_owned());
                tag.put_byte("x", marker.x);
                tag.put_byte("z", marker.z);
                tag.put_byte("rotation", marker.direction);
                if let Some(name) = &marker.display_name {
                    tag.put_string("name", name.clone());
                }
                Some(NbtTag::Compound(tag))
            })
            .collect(),
    );
    if !map.overlays.is_empty() {
        data.put_list(OVERLAYS, map.overlays.iter().map(encode_overlay).collect());
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::map::MapManager;
    use pumpkin_data::dimension::Dimension;

    #[test]
    fn grid_center_and_tracking_survive_both_map_readers() -> Result<(), Box<dyn std::error::Error>>
    {
        use pumpkin_world::world_info::data_files::{read_map_data, read_map_index};
        let world = tempfile::tempdir()?;
        let manager = MapManager::for_world(world.path(), 0);
        let id = manager.next_map_id().ok_or("no map id")?;
        assert_eq!(id, 0);
        let map = manager.create_fresh_map(id, "minecraft:overworld".into(), 0.5, 3.5, 0);
        {
            let mut data = map.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!((data.center_x, data.center_z), (0, 0));
            assert_eq!(
                data.project_marker(BlockPos::new(3, 151, 0), 0.0),
                Some((6, 0))
            );
            data.tracking_position = false;
            data.unlimited_tracking = true;
            data.set_color(17, 42, 187);
        }
        manager.save_dirty()?;
        assert_eq!(read_map_index(world.path())?, Some(id));
        let vanilla = read_map_data(world.path(), id)?.ok_or("missing vanilla map")?;
        assert!(!vanilla.tracking_position && vanilla.unlimited_tracking);
        let reopened = MapManager::for_world(world.path(), 0);
        let restored = reopened.get_map(id).ok_or("missing map")?;
        let data = restored.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(data.colors, vanilla.colors);
        assert!(!data.tracking_position && data.unlimited_tracking);
        assert_eq!(reopened.next_map_id(), Some(1));
        Ok(())
    }

    #[test]
    fn exhausted_map_index_never_wraps_or_reuses_an_id() -> Result<(), Box<dyn std::error::Error>> {
        use pumpkin_world::world_info::data_files::write_map_index;
        let world = tempfile::tempdir()?;
        write_map_index(world.path(), i32::MAX)?;
        let manager = MapManager::for_world(world.path(), 0);
        assert_eq!(manager.next_map_id(), None);
        Ok(())
    }

    #[test]
    fn a_sent_and_locked_map_reopens_with_its_pixels_and_metadata() -> io::Result<()> {
        let world = tempfile::tempdir()?;
        let manager = MapManager::for_world(world.path(), 0);
        let original = manager.create_map(7, &Dimension::OVERWORLD, -128, 64, 2);
        let mut data = original.lock().unwrap_or_else(PoisonError::into_inner);
        data.locked = true;
        data.set_color(17, 42, 187);
        data.extra.put_string("example:owner_tag", "keep me".into());
        let overlay = MapOverlay {
            kind: "example:waypoint".into(),
            source: BlockPos::new(-127, 100, 65),
            anchor: BlockPos::new(-114, 100, 46),
            caption: "Quarry Station".into(),
        };
        assert!(data.toggle_overlay(overlay.clone()));
        data.decorations.push(MapDecoration {
            icon_type: 2,
            x: -29,
            z: 18,
            direction: 8,
            display_name: Some("Quarry".into()),
        });
        drop(data);
        manager.save_dirty()?;
        assert!(
            minecraft_data_dir(world.path())
                .join("maps/7.dat")
                .is_file()
        );
        drop(manager);
        let recovered = MapManager::for_world(world.path(), 0);
        assert_eq!(recovered.next_map_id(), Some(8));
        let recovered = recovered.get_map(7).expect("map persisted");
        let data = recovered.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!((data.center_x, data.center_z, data.scale), (-128, 64, 2));
        assert_eq!(data.dimension, "minecraft:overworld");
        assert!(data.locked);
        assert_eq!(data.raster_revision(), 0);
        assert_eq!(data.colors[42 * 128 + 17], 187);
        assert_eq!(data.extra.get_string("example:owner_tag"), Some("keep me"));
        assert_eq!(data.decorations[0].display_name.as_deref(), Some("Quarry"));
        assert_eq!(data.overlays, vec![overlay.clone()]);
        let icon = data.overlay_icons().next().expect("marker is visible");
        assert_eq!((icon.x, icon.z, icon.direction), (7, -8, 0));
        assert_eq!(
            icon.display_name
                .as_ref()
                .and_then(|caption| caption.0.style.insertion.as_deref()),
            Some("moddedmc:map_overlay/example:waypoint"),
        );
        drop(data);
        let mut data = recovered.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(data.toggle_overlay(overlay));
        assert!(data.overlay_icons().next().is_none());
        drop(data);
        Ok(())
    }
}
