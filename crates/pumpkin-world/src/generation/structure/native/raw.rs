//! Persistent completion of explicitly required, chunk-local RAW terrain.
use pumpkin_data::{chunk::Biome, structures::StructureKeys};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use rustc_hash::FxHashMap;
use std::ops::RangeInclusive;

pub const TAG: &str = "moddedmc:early_raw_terrain";
const MAX_PRODUCERS: usize = 256;
const MAX_SECTIONS: usize = 256;
const MAX_LEGACY_PAINTS: usize = 256;
const HEIGHTMAP_CELLS: usize = 256;
type Sections = Box<[Option<&'static Biome>]>;

/// The callback paints whole sections of this one chunk, not individual blocks.
/// Retain the last writer at each section, separately for each ordered RAW step.
/// Repeated paintings neither enlarge the checkpoint nor change replay order.
#[derive(Default)]
pub struct RawTerrain {
    pub complete: Vec<StructureKeys>,
    paints: FxHashMap<StructureKeys, Sections>,
    pub active: Option<StructureKeys>,
}

impl RawTerrain {
    pub const fn section_count(height: u16) -> Option<usize> {
        let count = height as usize / 16;
        if height.is_multiple_of(16) && count > 0 && count <= MAX_SECTIONS {
            Some(count)
        } else {
            None
        }
    }

    pub const fn can_admit(&self) -> bool {
        self.complete.len() < MAX_PRODUCERS
    }

    pub fn paint(
        &mut self,
        key: StructureKeys,
        range: RangeInclusive<usize>,
        biome: &'static Biome,
        count: usize,
    ) {
        let sections = self
            .paints
            .entry(key)
            .or_insert_with(|| vec![None; count].into_boxed_slice());
        sections[range].fill(Some(biome));
    }

    pub fn take_sections(&mut self, key: StructureKeys) -> Option<Sections> {
        self.paints.remove(&key)
    }

    pub fn encode(
        &self,
        bottom: i32,
        height: u16,
        surface: &[i16; HEIGHTMAP_CELLS],
        ocean_floor: &[i16; HEIGHTMAP_CELLS],
    ) -> Option<NbtCompound> {
        let count = Self::section_count(height)?;
        if self.complete.is_empty()
            || self.complete.len() > MAX_PRODUCERS
            || self.active.is_some()
            || self
                .paints
                .iter()
                .any(|(key, sections)| !self.complete.contains(key) || sections.len() != count)
        {
            return None;
        }
        let mut nbt = NbtCompound::new();
        nbt.put_int("min_y", bottom);
        nbt.put_int("height", i32::from(height));
        nbt.put_list(
            "completed",
            self.complete
                .iter()
                .map(|key| NbtTag::String(key.to_name().into()))
                .collect(),
        );
        // An absent section retains its original biome. Encode palette names, never runtime ids.
        let mut groups = NbtCompound::new();
        for key in &self.complete {
            if let Some(sections) = self.paints.get(key) {
                groups.put_list(
                    key.to_name(),
                    sections
                        .iter()
                        .map(|biome| NbtTag::String(biome.map_or("", |b| b.registry_id).into()))
                        .collect(),
                );
            }
        }
        nbt.put_compound("biome_sections", groups);
        let ints = |values: &[i16; HEIGHTMAP_CELLS]| {
            NbtTag::IntArray(values.iter().copied().map(i32::from).collect())
        };
        nbt.put("surface_wg", ints(surface));
        nbt.put("ocean_floor_wg", ints(ocean_floor));
        Some(nbt)
    }

    pub fn decode(
        nbt: &NbtCompound,
        bottom: i32,
        height: u16,
    ) -> Option<(Self, [i16; HEIGHTMAP_CELLS], [i16; HEIGHTMAP_CELLS])> {
        let count = Self::section_count(height)?;
        let keys = nbt.get_list("completed")?;
        if keys.is_empty() || keys.len() > MAX_PRODUCERS {
            return None;
        }
        let mut raw = Self::default();
        for entry in keys {
            let NbtTag::String(id) = entry else {
                return None;
            };
            let key = StructureKeys::from_name(id)?;
            if raw.complete.contains(&key) {
                return None;
            }
            raw.complete.push(key);
        }
        if let Some(groups) = nbt.get_compound("biome_sections") {
            if nbt.get_int("min_y") != Some(bottom)
                || nbt.get_int("height") != Some(i32::from(height))
                || groups.child_tags.len() > raw.complete.len()
                || nbt.get("biomes").is_some()
            {
                return None;
            }
            for (key, value) in &groups.child_tags {
                let key = StructureKeys::from_name(key)?;
                let NbtTag::List(values) = value else {
                    return None;
                };
                if !raw.complete.contains(&key) || values.len() != count {
                    return None;
                }
                let sections = values
                    .iter()
                    .map(|value| {
                        let NbtTag::String(name) = value else {
                            return None;
                        };
                        if name.is_empty() {
                            Some(None)
                        } else {
                            Some(Some(parse_biome(name)?))
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
                if raw
                    .paints
                    .insert(key, sections.into_boxed_slice())
                    .is_some()
                {
                    return None;
                }
            }
        } else {
            // Original checkpoints stored ordered write calls. Normalize them in the
            // original order; a present malformed new field is not a legacy document.
            if nbt.get("biome_sections").is_some() {
                return None;
            }
            let paints = nbt.get_list("biomes")?;
            if paints.len() > MAX_LEGACY_PAINTS {
                return None;
            }
            for paint in paints {
                let NbtTag::Compound(data) = paint else {
                    return None;
                };
                let key = StructureKeys::from_name(data.get_string("id")?)?;
                if !raw.complete.contains(&key) {
                    return None;
                }
                let (first, last) = (data.get_int("min")?, data.get_int("max")?);
                let lo = usize::try_from(first.checked_sub(bottom)?).ok()? / 16;
                let hi = usize::try_from(last.checked_sub(bottom)?).ok()? / 16;
                if first > last || hi >= count {
                    return None;
                }
                raw.paint(key, lo..=hi, parse_biome(data.get_string("biome")?)?, count);
            }
        }
        let heightmap = |name| -> Option<[i16; HEIGHTMAP_CELLS]> {
            let values = nbt.get_int_array(name)?;
            if values.len() != HEIGHTMAP_CELLS {
                return None;
            }
            values
                .iter()
                .copied()
                .map(i16::try_from)
                .collect::<Result<Vec<_>, _>>()
                .ok()?
                .try_into()
                .ok()
        };
        Some((raw, heightmap("surface_wg")?, heightmap("ocean_floor_wg")?))
    }
}

fn parse_biome(name: &str) -> Option<&'static Biome> {
    Biome::from_name(name.strip_prefix("minecraft:").unwrap_or(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cold(tag: NbtCompound) -> NbtCompound {
        let bytes = pumpkin_nbt::Nbt::new(String::new(), tag).write_unnamed();
        let mut cursor = std::io::Cursor::new(bytes.as_ref());
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        pumpkin_nbt::Nbt::read_unnamed(&mut reader)
            .expect("valid checkpoint")
            .root_tag
    }

    #[test]
    fn legacy_chunks_have_no_early_raw_completion_and_cold_keeps_original_heights() {
        let old = NbtCompound::new();
        assert!(RawTerrain::decode(&old, -64, 384).is_none());
        assert!(
            RawTerrain::default()
                .encode(-64, 384, &[70; 256], &[63; 256])
                .is_none()
        );
        // Real original-format record, with non-section-aligned intervals.
        let key = StructureKeys::Mineshaft;
        let mut legacy = NbtCompound::new();
        legacy.put_list("completed", vec![NbtTag::String(key.to_name().into())]);
        let paint = |first, last, biome: &'static Biome| {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", key.to_name().to_owned());
            nbt.put_string("biome", biome.registry_id.to_owned());
            nbt.put_int("min", first);
            nbt.put_int("max", last);
            NbtTag::Compound(nbt)
        };
        legacy.put_list(
            "biomes",
            vec![
                paint(-60, 24, &Biome::PLAINS),
                paint(-49, -48, &Biome::DESERT),
            ],
        );
        legacy.put("surface_wg", NbtTag::IntArray(vec![70; 256]));
        legacy.put("ocean_floor_wg", NbtTag::IntArray(vec![63; 256]));
        let (mut restored, surface, ocean) =
            RawTerrain::decode(&cold(legacy), -64, 384).expect("legacy RAW");
        assert_eq!(restored.complete, [key]);
        let sections = restored.take_sections(key).expect("legacy paints");
        assert_eq!(sections[0].map(|biome| biome.id), Some(Biome::DESERT.id));
        assert_eq!(sections[1].map(|biome| biome.id), Some(Biome::DESERT.id));
        assert_eq!(sections[2].map(|biome| biome.id), Some(Biome::PLAINS.id));
        assert_eq!(sections[5].map(|biome| biome.id), Some(Biome::PLAINS.id));
        assert!(sections[6].is_none());
        assert_eq!(surface, [70; 256]);
        assert_eq!(ocean, [63; 256]);
    }

    #[test]
    fn malformed_section_groups_and_foreign_producers_do_not_resume() {
        let source = StructureKeys::Mineshaft;
        let mut raw = RawTerrain {
            complete: vec![source],
            ..RawTerrain::default()
        };
        raw.paint(source, 0..=2, &Biome::PLAINS, 24);
        let tag = raw
            .encode(-64, 384, &[70; 256], &[63; 256])
            .expect("valid bounds");
        assert!(RawTerrain::decode(&tag, -64, 320).is_none());
        assert!(RawTerrain::decode(&tag, -48, 384).is_none());
        assert!(raw.encode(-64, 320, &[70; 256], &[63; 256]).is_none());
        let mut invalid = tag;
        let mut groups = NbtCompound::new();
        groups.put_list(
            StructureKeys::Stronghold.to_name(),
            vec![NbtTag::String("".into()); 24],
        );
        invalid.put_compound("biome_sections", groups);
        assert!(RawTerrain::decode(&invalid, -64, 384).is_none());
    }

    #[test]
    fn hundreds_of_overlapping_raw_paints_survive_a_cold_restart_in_step_order() {
        let keys = [StructureKeys::Mineshaft, StructureKeys::Stronghold];
        let mut raw = RawTerrain {
            complete: keys.to_vec(),
            ..RawTerrain::default()
        };
        let mut calls = [Vec::new(), Vec::new()];
        // Deliberately discover the later RAW writer before the earlier one. Real FEATURES
        // applies each finished producer at its exact index in STRUCTURES_PER_STEP[0].
        for write in 0..301 {
            for (producer, key) in keys.into_iter().enumerate().rev() {
                let from = (write * 7 + producer * 5) % 20 + producer * 3;
                let to = (from + write % 4).min(23);
                let biome = if write % 3 == 0 {
                    &Biome::PLAINS
                } else {
                    &Biome::DESERT
                };
                raw.paint(key, from..=to, biome, 24);
                calls[producer].push((from..=to, biome.id));
            }
        }
        let mut expected = [Biome::OCEAN.id; 24];
        for phase in calls {
            for (range, id) in phase {
                expected[range].fill(id);
            }
        }
        let saved = raw
            .encode(-64, 384, &[70; 256], &[63; 256])
            .expect("finished writers");
        let groups = saved
            .get_compound("biome_sections")
            .expect("bounded sections");
        assert_eq!(groups.child_tags.len(), keys.len());
        assert!(keys.iter().all(|k| {
            groups
                .get_list(k.to_name())
                .is_some_and(|rows| rows.len() == 24)
        }));
        let (mut fresh, _, _) = RawTerrain::decode(&cold(saved), -64, 384).expect("binary reload");
        let mut result = [Biome::OCEAN.id; 24];
        for key in keys {
            for (dest, biome) in result
                .iter_mut()
                .zip(fresh.take_sections(key).expect("completed RAW"))
            {
                if let Some(biome) = biome {
                    *dest = biome.id;
                }
            }
        }
        assert_eq!(result, expected);
        assert!(fresh.take_sections(keys[0]).is_none());
    }
}
