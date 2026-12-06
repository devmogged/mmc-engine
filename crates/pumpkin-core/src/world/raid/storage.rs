use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use pumpkin_nbt::NbtCompound;
use pumpkin_nbt::nbt_compress::{read_gzip_compound_tag, write_gzip_compound_tag};
use pumpkin_nbt::tag::NbtTag;
use pumpkin_world::world_info::MAXIMUM_SUPPORTED_WORLD_DATA_VERSION;
use pumpkin_world::world_info::data_files::{ensure_minecraft_data_dir, minecraft_data_dir};

use super::{BlockPos, Difficulty, EntityBase, Raid, RaidStatus, Raids, Vector3};

const RAID_FILE: &str = "raids.dat";

impl Raids {
    pub(in crate::world) fn read(dimension_folder: &Path) -> Self {
        let path = minecraft_data_dir(dimension_folder).join(RAID_FILE);
        let result = match File::open(&path) {
            Ok(file) => read_gzip_compound_tag(file)
                .map_err(io::Error::other)
                .and_then(|root| {
                    root.get_compound("data")
                        .and_then(Self::from_nbt)
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "invalid raid data")
                        })
                }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(error) => Err(error),
        };
        result.unwrap_or_else(|error| {
            tracing::warn!("Failed to read {}: {error}", path.display());
            Self::default()
        })
    }

    fn from_nbt(data: &NbtCompound) -> Option<Self> {
        let next_id = data.get_int("next_id")?;
        let tick_counter = u64::from(data.get_int("tick")? as u32);
        let mut raid_map = std::collections::HashMap::new();
        for tag in data.get_list("raids").unwrap_or_default() {
            let NbtTag::Compound(tag) = tag else {
                return None;
            };
            let raid = Raid::from_nbt(tag)?;
            if raid.id > next_id || raid_map.insert(raid.id, raid).is_some() {
                return None;
            }
        }
        Some(Self {
            raid_map,
            next_id,
            tick_counter,
        })
    }

    pub(in crate::world) fn to_nbt(&self) -> Option<NbtCompound> {
        if self.raid_map.is_empty() && self.next_id == 0 {
            return None;
        }
        let mut data = NbtCompound::new();
        data.put_int("next_id", self.next_id);
        data.put_int("tick", self.tick_counter as i32);
        data.put_list(
            "raids",
            self.raid_map
                .values()
                .map(|raid| NbtTag::Compound(raid.to_nbt()))
                .collect(),
        );

        let mut root = NbtCompound::new();
        root.put_int("DataVersion", MAXIMUM_SUPPORTED_WORLD_DATA_VERSION);
        root.put_compound("data", data);
        Some(root)
    }

    /// Attach a loaded raider without adding its health to the saved total again.
    pub(in crate::world) fn restore_raider(&mut self, entity: &dyn EntityBase) {
        let Some(raider) = entity.get_mob().and_then(|mob| mob.as_raider()) else {
            return;
        };
        let assignment = &raider.get_raider_data().raid_id;
        let Some(id) = assignment.load() else {
            return;
        };
        if let Some(raid) = self.get_mut(id).filter(|raid| !raid.is_stopped()) {
            let uuid = entity.get_entity().entity_uuid;
            let wave = raider.get_wave();
            raid.group_raider_map.entry(wave).or_default().insert(uuid);
            if raider.is_patrol_leader() {
                raid.group_to_leader_map.insert(wave, uuid);
            }
        } else {
            let _ = assignment.compare_exchange(Some(id), None);
        }
    }
}

impl Raid {
    fn from_nbt(data: &NbtCompound) -> Option<Self> {
        let [x, y, z] = data.get_int_array("center")? else {
            return None;
        };
        let mut raid = Self::new(
            data.get_int("id")?,
            BlockPos(Vector3::new(*x, *y, *z)),
            Difficulty::Easy,
        );
        raid.status = match data.get_string("status")? {
            "ongoing" => RaidStatus::Ongoing,
            "victory" => RaidStatus::Victory,
            "loss" => RaidStatus::Loss,
            "stopped" => RaidStatus::Stopped,
            _ => return None,
        };
        raid.active = data.get_bool("active")?;
        raid.started = data.get_bool("started")?;
        raid.ticks_active = data.get_long("ticks_active")?.try_into().ok()?;
        raid.raid_omen_level = data.get_int("raid_omen_level")?;
        raid.groups_spawned = data.get_int("groups_spawned")?;
        raid.num_groups = data.get_int("group_count")?;
        if !(0..=Self::get_num_groups(Difficulty::Hard)).contains(&raid.num_groups)
            || !(0..=raid.num_groups + 1).contains(&raid.groups_spawned)
        {
            return None;
        }
        raid.raid_cooldown_ticks = data.get_int("cooldown_ticks")?;
        raid.post_raid_ticks = data.get_int("post_raid_ticks")?;
        raid.total_health = data.get_float("total_health")?;
        raid.heroes_of_the_village = data
            .get_list("heroes_of_the_village")?
            .iter()
            .map(NbtTag::extract_uuid)
            .collect::<Option<_>>()?;
        Some(raid)
    }

    fn to_nbt(&self) -> NbtCompound {
        let mut data = NbtCompound::new();
        data.put_int("id", self.id);
        data.put_bool("active", self.active);
        data.put_bool("started", self.started);
        data.put_long("ticks_active", self.ticks_active as i64);
        data.put_int("raid_omen_level", self.raid_omen_level);
        data.put_int("groups_spawned", self.groups_spawned);
        data.put_int("group_count", self.num_groups);
        data.put_int("cooldown_ticks", self.raid_cooldown_ticks);
        data.put_int("post_raid_ticks", self.post_raid_ticks);
        data.put_float("total_health", self.total_health);
        data.put_string("status", self.status.get_serialized_name().to_owned());
        data.put(
            "center",
            NbtTag::IntArray(vec![self.center.0.x, self.center.0.y, self.center.0.z]),
        );
        data.put_list(
            "heroes_of_the_village",
            self.heroes_of_the_village
                .iter()
                .copied()
                .map(NbtTag::uuid)
                .collect(),
        );
        data
    }
}

pub(in crate::world) fn write(dimension_folder: &Path, root: NbtCompound) -> io::Result<()> {
    let directory = ensure_minecraft_data_dir(dimension_folder).map_err(io::Error::other)?;
    let temporary = directory.join("raids.dat.tmp");
    let mut writer = BufWriter::new(File::create(&temporary)?);
    write_gzip_compound_tag(root, &mut writer).map_err(io::Error::other)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    fs::rename(temporary, directory.join(RAID_FILE))
}
