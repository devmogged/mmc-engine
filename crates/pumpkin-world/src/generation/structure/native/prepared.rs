//! Immutable read inputs and durable floor decisions for opt-in native structures.
use std::sync::Arc;

use pumpkin_data::{BlockStateId, structures::StructureKeys};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::{block_box::BlockBox, vector3::Vector3};
use rustc_hash::FxHashMap;

use crate::{ProtoChunk, chunk_system::ChunkPos};

pub(crate) const DECISIONS_TAG: &str = "moddedmc:prepared_structure_floors";
const MAX_CHUNK_PIECES: usize = 128;
const MAX_COLUMNS: u32 = 512;
pub(crate) const MAX_TOTAL_SAMPLES: u32 = 131_072;
const MAX_SIDE_CHUNKS: u32 = 3;
const NO_FLOOR: i32 = i32::MIN;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PieceId {
    pub key: StructureKeys,
    pub start: ChunkPos,
    pub ordinal: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Footprint {
    pub id: PieceId,
    pub bounds: BlockBox,
    pub bottom: i32,
    pub top: i32,
    pub revision: u16,
    pub raw_terrain: Option<StructureKeys>,
    pub payload: Arc<[u8]>,
}

impl Footprint {
    pub fn sample_count(&self) -> Option<u32> {
        if self.bottom > self.top
            || self.bounds.min.x > self.bounds.max.x
            || self.bounds.min.z > self.bounds.max.z
        {
            return None;
        }
        let width = self
            .bounds
            .max
            .x
            .abs_diff(self.bounds.min.x)
            .checked_add(1)?;
        let depth = self
            .bounds
            .max
            .z
            .abs_diff(self.bounds.min.z)
            .checked_add(1)?;
        let columns = width.checked_mul(depth)?;
        let (x_range, z_range) = self.chunk_ranges();
        if columns > MAX_COLUMNS
            || x_range.count() > MAX_SIDE_CHUNKS as usize
            || z_range.count() > MAX_SIDE_CHUNKS as usize
        {
            return None;
        }
        let height = self.top.abs_diff(self.bottom).checked_add(1)?;
        let samples = columns.checked_mul(height)?;
        (samples <= MAX_TOTAL_SAMPLES).then_some(samples)
    }

    const fn chunk_ranges(&self) -> (std::ops::RangeInclusive<i32>, std::ops::RangeInclusive<i32>) {
        (
            (self.bounds.min.x >> 4)..=(self.bounds.max.x >> 4),
            (self.bounds.min.z >> 4)..=(self.bounds.max.z >> 4),
        )
    }

    pub fn chunks(&self) -> impl Iterator<Item = ChunkPos> {
        let (x_range, z_range) = self.chunk_ranges();
        x_range.flat_map(move |x| z_range.clone().map(move |z| ChunkPos::new(x, z)))
    }

    pub fn includes_chunk(&self, pos: ChunkPos) -> bool {
        let (x_range, z_range) = self.chunk_ranges();
        x_range.contains(&pos.x) && z_range.contains(&pos.y)
    }

    fn clip_dimensions(&self, pos: ChunkPos) -> (u32, u32) {
        let x = pos.x << 4;
        let z = pos.y << 4;
        (
            self.bounds
                .max
                .x
                .min(x + 15)
                .abs_diff(self.bounds.min.x.max(x))
                + 1,
            self.bounds
                .max
                .z
                .min(z + 15)
                .abs_diff(self.bounds.min.z.max(z))
                + 1,
        )
    }

    const fn shape(&self) -> [i32; 8] {
        [
            self.bounds.min.x,
            self.bounds.min.y,
            self.bounds.min.z,
            self.bounds.max.x,
            self.bounds.max.y,
            self.bounds.max.z,
            self.bottom,
            self.top,
        ]
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Floor {
    Omit,
    At(i32),
}

impl Floor {
    const fn from_y(y: Option<i32>) -> Self {
        match y {
            Some(y) => Self::At(y),
            None => Self::Omit,
        }
    }

    pub(crate) const fn y(self) -> Option<i32> {
        match self {
            Self::At(y) => Some(y),
            Self::Omit => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    footprint: Arc<Footprint>,
    floor: Floor,
}

impl Decision {
    pub const fn new(footprint: Arc<Footprint>, floor: Option<i32>) -> Self {
        Self {
            footprint,
            floor: Floor::from_y(floor),
        }
    }

    pub fn matching(&self, footprint: &Footprint) -> Option<Floor> {
        (*self.footprint == *footprint).then_some(self.floor)
    }
}

// Decisions contain no palette IDs; they remain meaningful after a dynamic registry rebuild.
pub(crate) fn write_decisions(tag: &mut NbtCompound, decisions: &[Decision]) {
    if !decisions.is_empty() {
        let encoded = decisions
            .iter()
            .map(|decision| {
                let f = &decision.footprint;
                let mut nbt = NbtCompound::new();
                nbt.put_string("id", f.id.key.to_name().to_owned());
                nbt.put_int("start_x", f.id.start.x);
                nbt.put_int("start_z", f.id.start.y);
                nbt.put_int("ordinal", i32::from(f.id.ordinal));
                nbt.put_int("rev", i32::from(f.revision));
                if let Some(producer) = f.raw_terrain {
                    nbt.put_string("raw", producer.to_name().to_owned());
                }
                nbt.put("shape", NbtTag::IntArray(f.shape().to_vec()));
                nbt.put(
                    "payload",
                    NbtTag::ByteArray(f.payload.iter().map(|b| b.cast_signed()).collect()),
                );
                nbt.put_int("floor", decision.floor.y().unwrap_or(NO_FLOOR));
                NbtTag::Compound(nbt)
            })
            .collect();
        tag.put_list(DECISIONS_TAG, encoded);
    }
}

pub(crate) fn read_decisions(tag: &NbtCompound) -> Vec<Decision> {
    let Some(entries) = tag.get_list(DECISIONS_TAG) else {
        return Vec::new();
    };
    if entries.len() > MAX_CHUNK_PIECES {
        return Vec::new();
    }
    entries
        .iter()
        .filter_map(|entry| {
            let NbtTag::Compound(nbt) = entry else {
                return None;
            };
            let key = StructureKeys::from_name(nbt.get_string("id")?)?;
            let start = ChunkPos::new(nbt.get_int("start_x")?, nbt.get_int("start_z")?);
            let ordinal = nbt.get_int("ordinal")?.try_into().ok()?;
            let revision = nbt.get_int("rev")?.try_into().ok()?;
            let &[x0, y0, z0, x1, y1, z1, bottom, top] = nbt.get_int_array("shape")? else {
                return None;
            };
            if y0 > y1 {
                return None;
            }
            let payload = nbt.get_byte_array("payload")?;
            if payload.len() > super::MAX_PIECE_BYTES {
                return None;
            }
            let footprint = Footprint {
                id: PieceId {
                    key,
                    start,
                    ordinal,
                },
                bounds: BlockBox::new(x0, y0, z0, x1, y1, z1),
                bottom,
                top,
                revision,
                raw_terrain: match nbt.get_string("raw") {
                    Some(id) => Some(StructureKeys::from_name(id)?),
                    None => None,
                },
                payload: payload.iter().map(|b| b.cast_unsigned()).collect(),
            };
            footprint.sample_count()?;
            let floor = nbt.get_int("floor")?;
            Some(Decision::new(
                Arc::new(footprint),
                (floor != NO_FLOOR).then_some(floor),
            ))
        })
        .collect()
}

struct Column {
    ocean_floor: i32,
    // Each run stores its first absolute Y, in ascending order.
    runs: Vec<(i32, BlockStateId)>,
}

/// The immutable, bounded portion of one Carvers chunk used by one piece.
#[doc(hidden)]
pub struct Fragment {
    pos: ChunkPos,
    min_x: i32,
    min_z: i32,
    max_x: i32,
    max_z: i32,
    columns: Vec<Column>,
}

impl Fragment {
    fn capture(footprint: &Footprint, chunk: &ProtoChunk) -> Self {
        let x = chunk.x << 4;
        let z = chunk.z << 4;
        let min_x = footprint.bounds.min.x.max(x);
        let max_x = footprint.bounds.max.x.min(x + 15);
        let min_z = footprint.bounds.min.z.max(z);
        let max_z = footprint.bounds.max.z.min(z + 15);
        let mut columns = Vec::with_capacity(((max_x - min_x + 1) * (max_z - min_z + 1)) as usize);
        for x in min_x..=max_x {
            for z in min_z..=max_z {
                let mut runs = Vec::new();
                for y in footprint.bottom..=footprint.top {
                    let state = chunk.get_block_state(&Vector3::new(x, y, z));
                    if runs.last().is_none_or(|&(_, prev)| prev != state) {
                        runs.push((y, state));
                    }
                }
                columns.push(Column {
                    ocean_floor: chunk.ocean_floor_wg_height_exclusive(x, z),
                    runs,
                });
            }
        }
        Self {
            pos: ChunkPos::new(chunk.x, chunk.z),
            min_x,
            min_z,
            max_x,
            max_z,
            columns,
        }
    }

    fn column(&self, x: i32, z: i32) -> Option<&Column> {
        if !(self.min_x..=self.max_x).contains(&x) || !(self.min_z..=self.max_z).contains(&z) {
            return None;
        }
        let index = (x - self.min_x) * (self.max_z - self.min_z + 1) + z - self.min_z;
        self.columns.get(index as usize)
    }
}

pub(crate) struct PreparedChunk {
    pub entries: FxHashMap<PieceId, (Arc<Footprint>, Arc<Fragment>)>,
}

impl PreparedChunk {
    pub fn capture(
        chunk: &ProtoChunk,
        footprints: impl IntoIterator<Item = Arc<Footprint>>,
    ) -> Self {
        let pos = ChunkPos::new(chunk.x, chunk.z);
        let mut footprints: Vec<_> = footprints
            .into_iter()
            .filter(|f| {
                f.includes_chunk(pos)
                    && f.raw_terrain.is_none_or(|key| {
                        chunk
                            .early_raw_terrain
                            .as_ref()
                            .is_some_and(|raw| raw.complete.contains(&key))
                    })
            })
            .collect();
        // In overload, an incomplete piece fails closed at every affected target.
        footprints.sort_unstable_by(|a, b| {
            (a.id.key.to_name(), a.id.start.x, a.id.start.y, a.id.ordinal).cmp(&(
                b.id.key.to_name(),
                b.id.start.x,
                b.id.start.y,
                b.id.ordinal,
            ))
        });
        footprints.dedup_by_key(|f| f.id);
        let mut budget = MAX_TOTAL_SAMPLES;
        let entries = footprints
            .into_iter()
            .take(MAX_CHUNK_PIECES)
            .filter_map(|f| {
                let (width, depth) = f.clip_dimensions(pos);
                let count = width * depth * (f.top.abs_diff(f.bottom) + 1);
                budget = budget.checked_sub(count)?;
                Some((
                    f.id,
                    (Arc::clone(&f), Arc::new(Fragment::capture(&f, chunk))),
                ))
            })
            .collect();
        Self { entries }
    }

    pub fn fragment(&self, footprint: &Footprint) -> Option<Arc<Fragment>> {
        let (bounds, fragment) = self.entries.get(&footprint.id)?;
        (**bounds == *footprint).then(|| Arc::clone(fragment))
    }
}

#[doc(hidden)]
pub enum PreparedInput {
    Copied(Vec<Arc<Fragment>>),
    Resolved(Floor),
}

impl PreparedInput {
    pub(crate) fn gather(
        footprint: &Footprint,
        mut get: impl FnMut(ChunkPos) -> (Option<Floor>, Option<Arc<Fragment>>),
    ) -> Option<Self> {
        let mut resolved = None;
        let mut fragments = Vec::new();
        let mut complete = true;
        for pos in footprint.chunks() {
            let (decision, fragment) = get(pos);
            if let Some(decision) = decision {
                if resolved.is_some_and(|old| old != decision) {
                    // Inconsistent persisted decisions must not start a different piece.
                    return None;
                }
                resolved = Some(decision);
            }
            if let Some(fragment) = fragment {
                fragments.push(fragment);
            } else {
                complete = false;
            }
        }
        resolved
            .map(Self::Resolved)
            .or_else(|| complete.then_some(Self::Copied(fragments)))
    }
}

/// A read-only view of one piece's original, fully prepared terrain.
pub struct Terrain<'a> {
    pub(crate) footprint: &'a Footprint,
    pub(crate) fragments: &'a [Arc<Fragment>],
}

impl Terrain<'_> {
    fn column(&self, x: i32, z: i32) -> Option<&Column> {
        let pos = ChunkPos::new(x >> 4, z >> 4);
        self.fragments
            .iter()
            .find(|fragment| fragment.pos == pos)?
            .column(x, z)
    }

    /// Samples a state in the declared inclusive read band. Out-of-bounds is not air.
    #[must_use]
    pub fn state(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        if !(self.footprint.bottom..=self.footprint.top).contains(&pos.y) {
            return None;
        }
        let runs = &self.column(pos.x, pos.z)?.runs;
        let index = runs.partition_point(|&(y, _)| y <= pos.y).checked_sub(1)?;
        runs.get(index).map(|&(_, state)| state)
    }

    /// The original exclusive ocean-floor height at this footprint column.
    #[must_use]
    pub fn ocean_floor(&self, x: i32, z: i32) -> Option<i32> {
        self.column(x, z).map(|column| column.ocean_floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
    use pumpkin_data::{Block, dimension::Dimension};
    use pumpkin_util::world_seed::Seed;

    fn footprint() -> Arc<Footprint> {
        Arc::new(Footprint {
            id: PieceId {
                key: StructureKeys::Mineshaft,
                start: ChunkPos::new(2, -1),
                ordinal: 0,
            },
            // Far target x=0, middle x=1, origin x=2. The original fixed mutation
            // area cannot expose opposite corners from the first target.
            bounds: BlockBox::new(14, 19, -7, 39, 28, -2),
            bottom: -36,
            top: 24,
            revision: 1,
            raw_terrain: None,
            payload: Arc::from([17, 23]),
        })
    }

    #[test]
    fn far_first_and_origin_first_use_same_pre_features_state() {
        let footprint = footprint();
        let generator = WorldGenerator::Noise(std::sync::Arc::new(VanillaGenerator::new(
            Seed(42),
            Dimension::OVERWORLD,
        )));
        let cue = Vector3::new(38, -14, -4);
        let mut chunks = FxHashMap::default();
        for pos in footprint.chunks() {
            let mut chunk = ProtoChunk::new(pos.x, pos.y, &generator);
            if pos.x == 2 {
                chunk.set_block_state(cue.x, cue.y, cue.z, Block::STONE.default_state);
            }
            let frozen = PreparedChunk::capture(&chunk, [Arc::clone(&footprint)]);
            // Subsequent decoration changes only the live target, not the prepared copy.
            if pos.x == 2 {
                chunk.set_block_state(cue.x, cue.y, cue.z, Block::AIR.default_state);
            }
            chunks.insert(pos, frozen);
        }
        for targets in [[0, 1, 2], [2, 1, 0]] {
            let mut floors = FxHashMap::default();
            let mut prepares = 0;
            for x in targets {
                let input = PreparedInput::gather(&footprint, |pos| {
                    (
                        floors.get(&pos).copied(),
                        chunks.get(&pos).and_then(|c| c.fragment(&footprint)),
                    )
                })
                .expect("all clipped fragments present");
                let floor = match input {
                    PreparedInput::Copied(fragments) => {
                        prepares += 1;
                        let terrain = Terrain {
                            footprint: &footprint,
                            fragments: &fragments,
                        };
                        assert_eq!(terrain.state(cue), Some(Block::STONE.default_state.id));
                        assert_eq!(
                            terrain.state(Vector3::new(15, -12, -3)),
                            Some(BlockStateId::AIR)
                        );
                        assert_eq!(terrain.state(Vector3::new(40, -12, -3)), None);
                        assert_eq!(terrain.state(Vector3::new(38, -37, -3)), None);
                        assert!(terrain.ocean_floor(cue.x, cue.z).is_some());
                        assert!(terrain.ocean_floor(40, cue.z).is_none());
                        Some(cue.y)
                    }
                    PreparedInput::Resolved(floor) => floor.y(),
                };
                assert_eq!(floor, Some(-14));
                floors.insert(ChunkPos::new(x, -1), Floor::from_y(floor));
            }
            assert_eq!(prepares, 1);
        }
        assert!(
            PreparedInput::gather(&footprint, |pos| {
                (
                    None,
                    chunks
                        .get(&pos)
                        .filter(|_| pos.x != 2)
                        .and_then(|c| c.fragment(&footprint)),
                )
            })
            .is_none()
        );
    }

    #[test]
    fn saved_floor_is_bound_to_layout_without_sampling_completed_chunks() {
        let footprint = footprint();
        let mut tag = NbtCompound::new();
        write_decisions(
            &mut tag,
            &[Decision::new(Arc::clone(&footprint), Some(-14))],
        );
        let saved = read_decisions(&tag);
        let input = PreparedInput::gather(&footprint, |pos| {
            let floor = (pos.x == 0)
                .then(|| saved[0].matching(&footprint))
                .flatten();
            (floor, None)
        });
        assert!(matches!(
            input,
            Some(PreparedInput::Resolved(Floor::At(-14)))
        ));
        let mut changed = (*footprint).clone();
        changed.revision += 1;
        assert_eq!(saved[0].matching(&changed), None);
        assert!(
            PreparedInput::gather(&footprint, |pos| {
                (Some(Floor::At(if pos.x == 0 { -14 } else { -15 })), None)
            })
            .is_none()
        );
        let mut too_large = (*footprint).clone();
        too_large.bounds.max.x = 72;
        assert!(too_large.sample_count().is_none());
    }
}
