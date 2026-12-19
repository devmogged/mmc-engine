//! Persistent completion of explicitly required, chunk-local RAW terrain.
use pumpkin_data::{chunk::Biome, structures::StructureKeys};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};

pub const TAG: &str = "moddedmc:early_raw_terrain";
const MAX_PAINTS: usize = 256;
const HEIGHTMAP_CELLS: usize = 256;

#[derive(Clone, Copy)]
pub struct Paint {
    pub key: StructureKeys,
    pub first: i32,
    pub last: i32,
    pub biome: &'static Biome,
}

#[derive(Default)]
pub struct RawTerrain {
    pub complete: Vec<StructureKeys>,
    pub paints: Vec<Paint>,
    pub active: Option<StructureKeys>,
}

impl RawTerrain {
    pub fn encode(
        &self,
        surface: &[i16; HEIGHTMAP_CELLS],
        ocean_floor: &[i16; HEIGHTMAP_CELLS],
    ) -> Option<NbtCompound> {
        if self.complete.is_empty() || self.active.is_some() {
            return None;
        }
        let mut nbt = NbtCompound::new();
        nbt.put_list(
            "completed",
            self.complete
                .iter()
                .map(|key| NbtTag::String(key.to_name().into()))
                .collect(),
        );
        nbt.put_list(
            "biomes",
            self.paints
                .iter()
                .map(|paint| {
                    let mut data = NbtCompound::new();
                    data.put_string("id", paint.key.to_name().to_owned());
                    data.put_string("biome", paint.biome.registry_id.to_owned());
                    data.put_int("min", paint.first);
                    data.put_int("max", paint.last);
                    NbtTag::Compound(data)
                })
                .collect(),
        );
        let ints = |values: &[i16; HEIGHTMAP_CELLS]| {
            NbtTag::IntArray(values.iter().copied().map(i32::from).collect())
        };
        nbt.put("surface_wg", ints(surface));
        nbt.put("ocean_floor_wg", ints(ocean_floor));
        Some(nbt)
    }

    pub fn decode(
        nbt: &NbtCompound,
    ) -> Option<(Self, [i16; HEIGHTMAP_CELLS], [i16; HEIGHTMAP_CELLS])> {
        let keys = nbt.get_list("completed")?;
        let biomes = nbt.get_list("biomes")?;
        if keys.is_empty() || keys.len() > MAX_PAINTS || biomes.len() > MAX_PAINTS {
            return None;
        }
        let complete = keys
            .iter()
            .map(|key| match key {
                NbtTag::String(id) => StructureKeys::from_name(id),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let paints = biomes
            .iter()
            .map(|paint| {
                let NbtTag::Compound(data) = paint else {
                    return None;
                };
                let key = StructureKeys::from_name(data.get_string("id")?)?;
                let id = data.get_string("biome")?;
                let first = data.get_int("min")?;
                let last = data.get_int("max")?;
                if !complete.contains(&key) || first > last {
                    return None;
                }
                Some(Paint {
                    key,
                    first,
                    last,
                    biome: Biome::from_name(id.strip_prefix("minecraft:").unwrap_or(id))?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let heightmap = |name| -> Option<[i16; HEIGHTMAP_CELLS]> {
            nbt.get_int_array(name)?
                .iter()
                .copied()
                .map(i16::try_from)
                .collect::<Result<Vec<_>, _>>()
                .ok()?
                .try_into()
                .ok()
        };
        Some((
            Self {
                complete,
                paints,
                active: None,
            },
            heightmap("surface_wg")?,
            heightmap("ocean_floor_wg")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_chunks_have_no_early_raw_completion_and_cold_keeps_original_heights() {
        let old = NbtCompound::new();
        assert!(RawTerrain::decode(&old).is_none());
        assert!(
            RawTerrain::default()
                .encode(&[70; 256], &[63; 256])
                .is_none()
        );
        let raw = RawTerrain {
            complete: vec![StructureKeys::Mineshaft],
            paints: vec![Paint {
                key: StructureKeys::Mineshaft,
                first: -60,
                last: 24,
                biome: &Biome::PLAINS,
            }],
            active: None,
        };
        let restored = raw
            .encode(&[70; 256], &[63; 256])
            .as_ref()
            .and_then(RawTerrain::decode);
        let (state, surface, ocean) = restored.expect("valid early RAW checkpoint");
        assert_eq!(state.complete, raw.complete);
        assert_eq!(state.paints[0].first, -60);
        assert_eq!(state.paints[0].last, 24);
        assert_eq!(
            state.paints[0].biome.registry_id,
            raw.paints[0].biome.registry_id
        );
        assert_eq!(surface, [70; 256]);
        assert_eq!(ocean, [63; 256]);
    }
}
