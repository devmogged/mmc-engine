use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map::Entry},
    fs,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{Arc, OnceLock},
};

mod fluids;
pub use fluids::*;

use pumpkin_util::math::{boundingbox::BoundingBox, experience::Experience};
use serde::{Deserialize, Serialize};

use crate::{
    Block, BlockId, BlockState, BlockStateId, Property,
    block_properties::{BlockProperties, OakFenceLikeProperties, ScaffoldingLikeProperties},
    block_state::HAS_ANALOG_OUTPUT_SIGNAL,
    data_component::DataComponent,
    data_component_impl::DataComponentImpl,
    item::Item,
};

/// A definition to freeze before opening the world's chunk storage.
pub struct BlockDefinition {
    pub name: String,
    pub display_name: String,
    pub entity: Option<String>,
    pub item_carrier: &'static Item,
    /// None generates a block item; Some names an existing item (empty means air).
    pub item_alias: Option<String>,
    pub item_components: Vec<(DataComponent, Box<dyn DataComponentImpl>)>,
    pub material: Option<BlockMaterial>,
    pub fire: Option<BlockFire>,
    /// Mining experience on the normal eligible block-break path.
    pub experience: Option<Experience>,
    /// The first state is the default.
    pub states: Vec<StateDefinition>,
}

/// Material values independent of a content block's physical state templates.
pub struct BlockMaterial {
    pub template: &'static Block,
    pub hardness: Option<f32>,
    pub map_color: Option<u8>,
}

/// Fire behavior for a registered block, independent of the physical template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockFire {
    pub spread_chance: u16,
    pub burn_chance: u16,
    pub ignited_by_lava: bool,
    pub infinite_burn: bool,
}

/// An item with no block, frozen with the block definitions.
pub struct ItemDefinition {
    pub name: String,
    pub display_name: String,
    /// The vanilla item it copies components from (stack size, food, tool) and that stock clients
    /// see, drawn with the item's own model.
    pub carrier: &'static Item,
    pub components: Vec<(DataComponent, Box<dyn DataComponentImpl>)>,
    /// Components inherited from the vanilla carrier which are absent on the custom item.
    pub removed_components: Vec<DataComponent>,
    /// Stock-client defaults that have no effect on the server's item behaviour.
    pub client_components: Vec<(DataComponent, Box<dyn DataComponentImpl>)>,
    pub crafting_remainder: Option<String>,
}

pub struct StateDefinition {
    /// Shared so that states with the same property set reuse one map.
    pub properties: Arc<BTreeMap<String, String>>,
    pub physical: &'static BlockState,
    /// Native emission override, independent of the physical and wire templates.
    pub luminance: Option<u8>,
    /// Optional exact native face/center support flags; independent of template geometry.
    pub face_support: Option<u8>,
    pub connections: Option<ConnectionOverrides>,
    pub predicates: StatePredicates,
    /// Optional policy for water insertion into this exact dry state.
    pub water_fill: Option<bool>,
    pub random_ticks: bool,
    pub carrier: BlockStateId,
    pub carrier_replacement: Option<BlockStateId>,
    pub shape: Vec<BoundingBox>,
}

/// Horizontal connection decisions, with separate select/value masks for panes and walls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionOverrides(u16);

impl ConnectionOverrides {
    #[must_use]
    pub const fn new(
        pane_mask: u8,
        pane_values: u8,
        wall_mask: u8,
        wall_values: u8,
    ) -> Option<Self> {
        if (pane_mask | wall_mask) & !15 != 0
            || pane_values & !pane_mask != 0
            || wall_values & !wall_mask != 0
        {
            return None;
        }
        Some(Self(
            (pane_mask as u16)
                | ((pane_values as u16) << 4)
                | ((wall_mask as u16) << 8)
                | ((wall_values as u16) << 12),
        ))
    }

    #[must_use]
    pub const fn pane(self, face: crate::BlockDirection) -> Option<bool> {
        Self::decision((self.0 & 15) as u8, ((self.0 >> 4) & 15) as u8, face)
    }

    #[must_use]
    pub const fn wall(self, face: crate::BlockDirection) -> Option<bool> {
        Self::decision(
            ((self.0 >> 8) & 15) as u8,
            ((self.0 >> 12) & 15) as u8,
            face,
        )
    }

    const fn decision(mask: u8, values: u8, face: crate::BlockDirection) -> Option<bool> {
        let bit = match face {
            crate::BlockDirection::North => 1,
            crate::BlockDirection::South => 2,
            crate::BlockDirection::West => 4,
            crate::BlockDirection::East => 8,
            _ => return None,
        };
        if mask & bit == 0 {
            None
        } else {
            Some(values & bit != 0)
        }
    }
}

/// Compact 2-byte handle to an interned collision or outline shape slice.
/// `Option<ShapeRef>` is also 2 bytes via `NonZeroU16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapeRef(std::num::NonZeroU16);

const SHAPE_SLAB_SIZE: usize = 256;
const SHAPE_SLAB_COUNT: usize = 256;

struct ShapeSlab {
    entries: [OnceLock<&'static [BoundingBox]>; SHAPE_SLAB_SIZE],
}

static SHAPE_SLABS: [OnceLock<Box<ShapeSlab>>; SHAPE_SLAB_COUNT] =
    [const { OnceLock::new() }; SHAPE_SLAB_COUNT];

static SHAPE_INTERNER: std::sync::LazyLock<
    std::sync::Mutex<(HashMap<Vec<[u64; 6]>, ShapeRef>, u16)>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new((HashMap::new(), 0)));

impl ShapeRef {
    /// Handle representing an empty shape slice (`&[]`).
    pub const EMPTY: Self = Self(std::num::NonZeroU16::MIN);

    /// Interns `boxes` once and returns its compact handle.
    #[must_use]
    pub fn intern(boxes: &[BoundingBox]) -> Self {
        if boxes.is_empty() {
            return Self::EMPTY;
        }
        let key = shape_key(boxes);
        let mut guard = SHAPE_INTERNER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&existing) = guard.0.get(&key) {
            return existing;
        }
        let next = guard.1.checked_add(1).unwrap_or(u16::MAX);
        // Reserve raw index 1 for `EMPTY`; dynamic shapes start at raw index 2 (slot 1).
        let slot = usize::from(next);
        let Some(raw) = std::num::NonZeroU16::new(next.saturating_add(1)) else {
            return Self::EMPTY;
        };
        if slot >= SHAPE_SLAB_SIZE * SHAPE_SLAB_COUNT {
            return Self::EMPTY;
        }
        let leaked: &'static [BoundingBox] = Box::leak(boxes.to_vec().into_boxed_slice());
        let slab = SHAPE_SLABS[slot / SHAPE_SLAB_SIZE].get_or_init(|| {
            Box::new(ShapeSlab {
                entries: [const { OnceLock::new() }; SHAPE_SLAB_SIZE],
            })
        });
        let _ = slab.entries[slot % SHAPE_SLAB_SIZE].set(leaked);
        let handle = Self(raw);
        guard.1 = next;
        guard.0.insert(key, handle);
        handle
    }

    #[must_use]
    pub fn as_slice(self) -> &'static [BoundingBox] {
        let slot = usize::from(self.0.get() - 1);
        if slot == 0 {
            return &[];
        }
        SHAPE_SLABS
            .get(slot / SHAPE_SLAB_SIZE)
            .and_then(OnceLock::get)
            .and_then(|slab| slab.entries[slot % SHAPE_SLAB_SIZE].get().copied())
            .unwrap_or(&[])
    }
}

impl std::ops::Deref for ShapeRef {
    type Target = [BoundingBox];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[BoundingBox]> for ShapeRef {
    #[inline]
    fn as_ref(&self) -> &[BoundingBox] {
        self.as_slice()
    }
}

/// Compact 2-byte handle to an interned block-state property name or value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PropertyAtom(u16);

const PROPERTY_ATOM_SLAB_SIZE: usize = 256;
const PROPERTY_ATOM_SLAB_COUNT: usize = 256;

struct PropertyAtomSlab {
    entries: [OnceLock<&'static str>; PROPERTY_ATOM_SLAB_SIZE],
}

static PROPERTY_ATOM_SLABS: [OnceLock<Box<PropertyAtomSlab>>; PROPERTY_ATOM_SLAB_COUNT] =
    [const { OnceLock::new() }; PROPERTY_ATOM_SLAB_COUNT];

static PROPERTY_ATOM_INTERNER: std::sync::LazyLock<
    std::sync::Mutex<(HashMap<&'static str, PropertyAtom>, u16)>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new((HashMap::new(), 0)));

impl PropertyAtom {
    #[must_use]
    pub fn intern(text: &str) -> Self {
        let mut guard = PROPERTY_ATOM_INTERNER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&existing) = guard.0.get(text) {
            return existing;
        }
        let slot = usize::from(guard.1);
        if slot >= PROPERTY_ATOM_SLAB_SIZE * PROPERTY_ATOM_SLAB_COUNT {
            return Self(0);
        }
        let leaked: &'static str = Box::leak(text.to_owned().into_boxed_str());
        let slab = PROPERTY_ATOM_SLABS[slot / PROPERTY_ATOM_SLAB_SIZE].get_or_init(|| {
            Box::new(PropertyAtomSlab {
                entries: [const { OnceLock::new() }; PROPERTY_ATOM_SLAB_SIZE],
            })
        });
        let _ = slab.entries[slot % PROPERTY_ATOM_SLAB_SIZE].set(leaked);
        let atom = Self(guard.1);
        guard.1 = guard.1.saturating_add(1);
        guard.0.insert(leaked, atom);
        atom
    }

    #[must_use]
    #[inline]
    pub fn as_str(self) -> &'static str {
        let slot = usize::from(self.0);
        PROPERTY_ATOM_SLABS
            .get(slot / PROPERTY_ATOM_SLAB_SIZE)
            .and_then(OnceLock::get)
            .and_then(|slab| slab.entries[slot % PROPERTY_ATOM_SLAB_SIZE].get().copied())
            .unwrap_or("")
    }
}

impl std::ops::Deref for PropertyAtom {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for PropertyAtom {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for PropertyAtom {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for PropertyAtom {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for PropertyAtom {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<PropertyAtom> for str {
    #[inline]
    fn eq(&self, other: &PropertyAtom) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<PropertyAtom> for &str {
    #[inline]
    fn eq(&self, other: &PropertyAtom) -> bool {
        *self == other.as_str()
    }
}

impl std::fmt::Display for PropertyAtom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for PropertyAtom {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Compact 4-byte handle to a flat, sorted slice of `(PropertyAtom, PropertyAtom)` pairs
/// stored in lock-free slabs (`(offset: u24 << 8) | len: u8`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PropertyMap(u32);

const PROPERTY_PAIR_SLAB_SIZE: usize = 4096;
const PROPERTY_PAIR_SLAB_COUNT: usize = 4096;

static PROPERTY_PAIR_SLABS: [OnceLock<
    Box<[std::sync::atomic::AtomicU32; PROPERTY_PAIR_SLAB_SIZE]>,
>; PROPERTY_PAIR_SLAB_COUNT] = [const { OnceLock::new() }; PROPERTY_PAIR_SLAB_COUNT];

static PROPERTY_PAIR_NEXT: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

impl PropertyMap {
    /// Empty property map with zero entries.
    pub const EMPTY: Self = Self(0);

    #[must_use]
    pub fn from_pairs(pairs: &[(PropertyAtom, PropertyAtom)]) -> Self {
        let len = pairs.len();
        if len == 0 || len > usize::from(u8::MAX) {
            return Self::EMPTY;
        }
        let mut next = PROPERTY_PAIR_NEXT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut start = *next;
        if (start % PROPERTY_PAIR_SLAB_SIZE) + len > PROPERTY_PAIR_SLAB_SIZE {
            start = (start / PROPERTY_PAIR_SLAB_SIZE + 1) * PROPERTY_PAIR_SLAB_SIZE;
        }
        let slab_index = start / PROPERTY_PAIR_SLAB_SIZE;
        let in_slab = start % PROPERTY_PAIR_SLAB_SIZE;
        if slab_index >= PROPERTY_PAIR_SLAB_COUNT || start >= (1usize << 24) {
            return Self::EMPTY;
        }
        let slab = PROPERTY_PAIR_SLABS[slab_index].get_or_init(|| {
            Box::new(std::array::from_fn(|_| {
                std::sync::atomic::AtomicU32::new(0)
            }))
        });
        for (i, &(k, v)) in pairs.iter().enumerate() {
            let packed = u32::from(k.0) | (u32::from(v.0) << 16);
            slab[in_slab + i].store(packed, std::sync::atomic::Ordering::Release);
        }
        *next = start + len;
        Self(((start as u32) << 8) | (len as u32))
    }

    #[must_use]
    pub fn from_btree(map: &BTreeMap<String, String>) -> Self {
        if map.is_empty() {
            return Self::EMPTY;
        }
        let pairs: Vec<(PropertyAtom, PropertyAtom)> = map
            .iter()
            .map(|(k, v)| (PropertyAtom::intern(k), PropertyAtom::intern(v)))
            .collect();
        Self::from_pairs(&pairs)
    }

    #[must_use]
    #[inline]
    pub const fn len(self) -> usize {
        (self.0 & 0xFF) as usize
    }

    #[must_use]
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    #[must_use]
    #[inline]
    fn pair_at(
        slab: &[std::sync::atomic::AtomicU32; PROPERTY_PAIR_SLAB_SIZE],
        index: usize,
    ) -> (PropertyAtom, PropertyAtom) {
        let packed = slab[index].load(std::sync::atomic::Ordering::Acquire);
        (
            PropertyAtom((packed & 0xFFFF) as u16),
            PropertyAtom((packed >> 16) as u16),
        )
    }

    #[must_use]
    pub fn get(self, key: impl AsRef<str>) -> Option<PropertyAtom> {
        let len = self.len();
        if len == 0 {
            return None;
        }
        let key = key.as_ref();
        let start = (self.0 >> 8) as usize;
        let slab = PROPERTY_PAIR_SLABS
            .get(start / PROPERTY_PAIR_SLAB_SIZE)
            .and_then(OnceLock::get)?;
        let base = start % PROPERTY_PAIR_SLAB_SIZE;
        for i in 0..len {
            let (k, v) = Self::pair_at(slab, base + i);
            if k.as_str() == key {
                return Some(v);
            }
        }
        None
    }

    #[must_use]
    pub fn contains_key(self, key: impl AsRef<str>) -> bool {
        self.get(key).is_some()
    }

    #[must_use]
    #[inline]
    pub fn iter(self) -> PropertyMapIter {
        let len = self.len();
        if len == 0 {
            return PropertyMapIter {
                slab: None,
                index: 0,
                end: 0,
            };
        }
        let start = (self.0 >> 8) as usize;
        let slab = PROPERTY_PAIR_SLABS
            .get(start / PROPERTY_PAIR_SLAB_SIZE)
            .and_then(OnceLock::get)
            .map(Box::as_ref);
        let base = start % PROPERTY_PAIR_SLAB_SIZE;
        PropertyMapIter {
            slab,
            index: base,
            end: base + len,
        }
    }
}

/// Iterator over `(key, value)` pairs in a [`PropertyMap`].
pub struct PropertyMapIter {
    slab: Option<&'static [std::sync::atomic::AtomicU32; PROPERTY_PAIR_SLAB_SIZE]>,
    index: usize,
    end: usize,
}

impl Iterator for PropertyMapIter {
    type Item = (PropertyAtom, PropertyAtom);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let slab = self.slab?;
        if self.index >= self.end {
            return None;
        }
        let pair = PropertyMap::pair_at(slab, self.index);
        self.index += 1;
        Some(pair)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.end.saturating_sub(self.index);
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for PropertyMapIter {}

/// Independent overrides of the native template's state predicates.
#[derive(Clone, Debug, Default)]
pub struct StatePredicates {
    pub piston: Option<crate::block_state::PistonBehavior>,
    pub opacity: Option<u8>,
    pub solid: Option<bool>,
    pub conductor: Option<bool>,
    pub solid_render: Option<bool>,
    pub can_occlude: Option<bool>,
}

impl StatePredicates {
    pub fn apply(&self, state: &mut BlockState) -> io::Result<()> {
        if let Some(opacity) = self.opacity {
            if opacity > 15 {
                return Err(invalid("invalid custom block opacity"));
            }
            state.opacity = opacity;
        }
        if let Some(piston) = &self.piston {
            state.piston_behavior = piston.clone();
        }
        state.set_physics_predicates(
            self.solid,
            self.conductor,
            self.solid_render,
            self.can_occlude,
        );
        Ok(())
    }
}

/// Recognize a pane state from its physical template, independently of its wire carrier.
#[must_use]
pub fn pane_state_template(
    physical: BlockStateId,
    properties: &BTreeMap<String, String>,
    shape_empty: bool,
) -> bool {
    let template = physical.to_block();
    (template == &Block::GLASS_PANE
        || template == &Block::COPPER_BARS
        || template == &Block::IRON_BARS)
        && shape_empty
        && properties.len() == 5
        && OakFenceLikeProperties::from_state_id(physical)
            .to_props()
            .iter()
            .all(|prop| {
                properties
                    .get(prop.key_str())
                    .is_some_and(|value| value == prop.value_str())
            })
}

/// Explicit physics independent of the vanilla state used as a template.
#[derive(Clone, Copy, Debug)]
pub struct BlockPhysics {
    pub hardness: f32,
    pub blast_resistance: f32,
    pub tool_required: bool,
    pub sound_type: u8,
}

impl BlockPhysics {
    #[must_use]
    pub fn valid(self) -> bool {
        self.hardness.is_finite()
            && (self.hardness == -1.0 || self.hardness >= 0.0)
            && self.blast_resistance.is_finite()
            && self.blast_resistance >= 0.0
            && usize::from(self.sound_type) < crate::block_properties::SOUND_TYPES.len()
    }
}

pub struct StateEntry {
    pub state: &'static BlockState,
    /// Exact physical template, independent of the registered wire carrier.
    pub physical_state: BlockStateId,
    pub face_support: Option<u8>,
    pub comparator_output: Option<u8>,
    pub water_fill: Option<bool>,
    pub connections: Option<ConnectionOverrides>,
    pub block: &'static Block,
    pub carrier: BlockStateId,
    pub block_display_carrier: Option<BlockStateId>,
    /// True when the companion swaps in a baked block model by logical state ID instead of
    /// spawning a display entity on a shared overflow carrier.
    pub logical_model: bool,
    pub pane: bool,
    /// Map color override encoded as `color + 1` (`0` = none).
    pub map_color_plus_one: u8,
    pub properties: PropertyMap,
    pub entity: Option<&'static str>,
    pub shape: ShapeRef,
    /// When present, both native shapes are explicit, including empty collision.
    pub outline_shape: Option<ShapeRef>,
}

pub struct ItemEntry {
    pub item: &'static Item,
    pub carrier: &'static Item,
    pub wire_defaults: &'static [(DataComponent, &'static dyn DataComponentImpl)],
    pub wire_removals: &'static [DataComponent],
    pub block: Option<&'static Block>,
    pub display_name: &'static str,
}

/// Frozen extensions to the vanilla lookup tables for this server's world.
#[derive(Default)]
pub struct Registry {
    blocks: HashMap<u16, &'static Block>,
    names: HashMap<&'static str, &'static Block>,
    /// Direct lookup for contiguous custom state IDs (`id - BlockStateId::COUNT -> index + 1`).
    state_slots: Vec<u32>,
    /// Sparse fallback for any custom state ID outside `state_slots`.
    state_indices: HashMap<u32, usize>,
    states: Vec<StateEntry>,
    sound_profiles: HashMap<BlockId, &'static crate::block_state::SoundType>,
    scaffolding: HashMap<BlockStateId, ScaffoldingLikeProperties>,
    collision_padding: [[f64; 3]; 2],
    items: HashMap<u16, ItemEntry>,
    item_names: HashMap<&'static str, &'static Item>,
    entity_names: HashMap<&'static str, &'static str>,
    copper: HashMap<BlockId, ([BlockId; 8], usize)>,
    pots_by_item: HashMap<u16, BlockId>,
    plants_by_pot: HashMap<BlockId, &'static Item>,
    stripped_blocks: HashMap<BlockId, BlockId>,
    client_climbable: Vec<u16>,
    replacements: HashMap<BlockStateId, BlockStateId>,
    fire: HashMap<BlockId, BlockFire>,
    mining_materials: HashMap<u16, u16>,
    crafting_remainders: HashMap<u16, &'static Item>,
    equippable_block_items: bool,
    fluids: fluids::FluidRegistry,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IdMap {
    #[serde(serialize_with = "sorted")]
    blocks: HashMap<String, u16>,
    #[serde(serialize_with = "sorted")]
    states: HashMap<String, u32>,
    #[serde(serialize_with = "sorted")]
    items: HashMap<String, u16>,
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        serialize_with = "sorted"
    )]
    fluids: HashMap<String, u16>,
}

/// Persistent registry ids read from disk, separate from [`Registry::open_with_saved_ids`] so
/// the read can overlap other startup work.
pub struct SavedIds(IdMap);

const REGISTRY_COMPACT_MAGIC: [u8; 6] = *b"MREG\x00\x03";

impl SavedIds {
    /// Reads the saved ids, or starts empty when the file does not exist yet.
    pub fn read(path: &Path) -> io::Result<Self> {
        match fs::read(path) {
            Ok(bytes) => {
                if let Some(payload) = bytes.strip_prefix(&REGISTRY_COMPACT_MAGIC) {
                    use std::io::Read;
                    let mut dec = flate2::read::ZlibDecoder::new(payload);
                    let mut raw = Vec::new();
                    dec.read_to_end(&mut raw)?;
                    let loaded = decode_id_map_binary(&raw)
                        .ok_or_else(|| invalid("corrupt compact registry id map"))?;
                    return Ok(Self(loaded));
                }
                let loaded: IdMap = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                Ok(Self(loaded))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self(IdMap::default())),
            Err(err) => Err(err),
        }
    }
}

/// Saved ids are written in name order so the file only changes when ids are added.
fn sorted<S: serde::Serializer, T: Serialize>(
    ids: &HashMap<String, T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(ids.iter().collect::<BTreeMap<_, _>>())
}

impl IdMap {
    fn len(&self) -> usize {
        self.blocks.len() + self.states.len() + self.items.len() + self.fluids.len()
    }
}

fn decode_id_map_binary(raw: &[u8]) -> Option<IdMap> {
    let mut pos = 0usize;
    let read_u32 = |pos: &mut usize| -> Option<u32> {
        let bytes: [u8; 4] = raw.get(*pos..*pos + 4)?.try_into().ok()?;
        *pos += 4;
        Some(u32::from_le_bytes(bytes))
    };
    let read_u16 = |pos: &mut usize| -> Option<u16> {
        let bytes: [u8; 2] = raw.get(*pos..*pos + 2)?.try_into().ok()?;
        *pos += 2;
        Some(u16::from_le_bytes(bytes))
    };
    let read_u16_map = |pos: &mut usize| -> Option<HashMap<String, u16>> {
        let count = read_u32(pos)? as usize;
        if count > raw.len().saturating_sub(*pos) / 6 {
            return None;
        }
        let mut map = HashMap::with_capacity(count);
        let mut prev = String::new();
        for _ in 0..count {
            let prefix = usize::from(read_u16(pos)?);
            let suffix = usize::from(read_u16(pos)?);
            if prefix > prev.len() {
                return None;
            }
            let tail = std::str::from_utf8(raw.get(*pos..*pos + suffix)?).ok()?;
            *pos += suffix;
            let mut key = String::with_capacity(prefix + suffix);
            key.push_str(&prev[..prefix]);
            key.push_str(tail);
            let val = read_u16(pos)?;
            prev.clone_from(&key);
            map.insert(key, val);
        }
        Some(map)
    };
    let read_u32_map = |pos: &mut usize| -> Option<HashMap<String, u32>> {
        let count = read_u32(pos)? as usize;
        if count > raw.len().saturating_sub(*pos) / 8 {
            return None;
        }
        let mut map = HashMap::with_capacity(count);
        let mut prev = String::new();
        for _ in 0..count {
            let prefix = usize::from(read_u16(pos)?);
            let suffix = usize::from(read_u16(pos)?);
            if prefix > prev.len() {
                return None;
            }
            let tail = std::str::from_utf8(raw.get(*pos..*pos + suffix)?).ok()?;
            *pos += suffix;
            let mut key = String::with_capacity(prefix + suffix);
            key.push_str(&prev[..prefix]);
            key.push_str(tail);
            let val = read_u32(pos)?;
            prev.clone_from(&key);
            map.insert(key, val);
        }
        Some(map)
    };
    let blocks = read_u16_map(&mut pos)?;
    let states = read_u32_map(&mut pos)?;
    let items = read_u16_map(&mut pos)?;
    let fluids = read_u16_map(&mut pos)?;
    (pos == raw.len()).then_some(IdMap {
        blocks,
        states,
        items,
        fluids,
    })
}

fn shared_prefix_len(a: &str, b: &str) -> usize {
    let mut n = 0usize;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            break;
        }
        n += ca.len_utf8();
    }
    n.min(usize::from(u16::MAX))
}

fn write_id_map_compact(w: &mut impl Write, ids: &IdMap) -> io::Result<()> {
    w.write_all(&REGISTRY_COMPACT_MAGIC)?;
    let mut enc = flate2::write::ZlibEncoder::new(w, flate2::Compression::default());
    let write_u16_map = |w: &mut flate2::write::ZlibEncoder<&mut _>,
                         map: &HashMap<String, u16>|
     -> io::Result<()> {
        let mut entries: Vec<(&str, u16)> = map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        w.write_all(&(entries.len() as u32).to_le_bytes())?;
        let mut prev = "";
        for (k, v) in entries {
            let prefix = shared_prefix_len(prev, k);
            let tail = &k.as_bytes()[prefix..];
            w.write_all(&(prefix as u16).to_le_bytes())?;
            w.write_all(&(tail.len() as u16).to_le_bytes())?;
            w.write_all(tail)?;
            w.write_all(&v.to_le_bytes())?;
            prev = k;
        }
        Ok(())
    };
    let write_u32_map = |w: &mut flate2::write::ZlibEncoder<&mut _>,
                         map: &HashMap<String, u32>|
     -> io::Result<()> {
        let mut entries: Vec<(&str, u32)> = map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        w.write_all(&(entries.len() as u32).to_le_bytes())?;
        let mut prev = "";
        for (k, v) in entries {
            let prefix = shared_prefix_len(prev, k);
            let tail = &k.as_bytes()[prefix..];
            w.write_all(&(prefix as u16).to_le_bytes())?;
            w.write_all(&(tail.len() as u16).to_le_bytes())?;
            w.write_all(tail)?;
            w.write_all(&v.to_le_bytes())?;
            prev = k;
        }
        Ok(())
    };
    write_u16_map(&mut enc, &ids.blocks)?;
    write_u32_map(&mut enc, &ids.states)?;
    write_u16_map(&mut enc, &ids.items)?;
    write_u16_map(&mut enc, &ids.fluids)?;
    enc.finish()?;
    Ok(())
}

fn shape_key(boxes: &[BoundingBox]) -> Vec<[u64; 6]> {
    boxes
        .iter()
        .map(|b| {
            [
                b.min.x.to_bits(),
                b.min.y.to_bits(),
                b.min.z.to_bits(),
                b.max.x.to_bits(),
                b.max.y.to_bits(),
                b.max.z.to_bits(),
            ]
        })
        .collect()
}

static CONTENT: OnceLock<Registry> = OnceLock::new();

/// Extra block search distances below and above a movement box for custom shapes.
#[must_use]
pub fn collision_padding() -> [[f64; 3]; 2] {
    CONTENT
        .get()
        .map_or([[0.0; 3]; 2], |registry| registry.collision_padding)
}

fn shape_padding<'a>(shapes: impl Iterator<Item = &'a BoundingBox>) -> [[f64; 3]; 2] {
    let mut padding: [[f64; 3]; 2] = [[0.0; 3]; 2];
    for shape in shapes {
        let max = [shape.max.x, shape.max.y, shape.max.z];
        let min = [shape.min.x, shape.min.y, shape.min.z];
        for axis in 0..3 {
            padding[0][axis] = padding[0][axis].max(max[axis] - 1.0);
            padding[1][axis] = padding[1][axis].max(-min[axis]);
        }
    }
    padding
}

#[test]
fn collision_search_includes_anchors_outside_the_entity_box() {
    use pumpkin_util::math::vector3::Vector3;

    let raised_boiler = BoundingBox::new(Vector3::new(-0.5, 0.0, 0.0), Vector3::new(1.5, 2.0, 1.0));
    let slab = BoundingBox::new(Vector3::new(0.0, 0.0, 0.0), Vector3::new(1.0, 0.5, 1.0));
    let mut registry = Registry::default();
    registry.include_collision_envelope(&raised_boiler);
    registry.extend_collision_padding(shape_padding(std::iter::once(&slab)));
    assert_eq!(
        registry.collision_padding,
        [[0.5, 1.0, 0.0], [0.5, 0.0, 0.0]]
    );
    assert_eq!(shape_padding(std::iter::once(&slab)), [[0.0; 3]; 2]);
    assert_eq!(
        shape_padding([&raised_boiler, &slab].into_iter()),
        [[0.5, 1.0, 0.0], [0.5, 0.0, 0.0]]
    );
}

/// Internal block-entity marker. Custom entities are named on disk and kept off the wire.
pub const CUSTOM_ENTITY_TYPE: u16 = u16::MAX - 1;

#[must_use]
pub fn entity_name(name: &str) -> Option<&'static str> {
    CONTENT.get()?.entity_names.get(name).copied()
}

#[must_use]
pub(crate) fn replace_carrier(id: BlockStateId) -> BlockStateId {
    CONTENT
        .get()
        .and_then(|registry| registry.replacements.get(&id))
        .copied()
        .unwrap_or(id)
}

type ItemComponents = &'static [(DataComponent, &'static dyn DataComponentImpl)];

fn leak_components(components: &[(DataComponent, Box<dyn DataComponentImpl>)]) -> ItemComponents {
    if components.is_empty() {
        return &[];
    }
    Box::leak(
        components
            .iter()
            .map(|(kind, value)| (*kind, &*Box::leak(value.clone_dyn())))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

fn merge_components(
    carrier: &Item,
    defaults: ItemComponents,
    removals: &[DataComponent],
) -> (u16, ItemComponents) {
    if defaults.is_empty() && removals.is_empty() {
        return (carrier.default_component_mask, carrier.components);
    }
    let mut mask = carrier.default_component_mask;
    for kind in removals
        .iter()
        .copied()
        .chain(defaults.iter().map(|(k, _)| *k))
    {
        if let Some(bit) = crate::item::default_component_bit(kind) {
            mask &= !(1u16 << bit);
        }
    }
    let merged = Box::leak(
        carrier
            .components
            .iter()
            .copied()
            .filter(|(kind, _)| {
                !removals.contains(kind)
                    && !defaults.iter().any(|(overridden, _)| overridden == kind)
            })
            .chain(defaults.iter().copied())
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    (mask, merged)
}

impl Registry {
    /// Read the world's id map and reserve new ids before any chunks can be loaded.
    pub fn open(
        path: &Path,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
    ) -> io::Result<Self> {
        Self::open_with_comparator_outputs(path, definitions, item_definitions, |_, _| None)
    }

    /// Supplies fixed analog outputs by block name and index in its ordered state definitions.
    pub fn open_with_comparator_outputs(
        path: &Path,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
        comparator_output: impl Fn(&str, usize) -> Option<u8>,
    ) -> io::Result<Self> {
        Self::open_with_properties(
            path,
            definitions,
            item_definitions,
            comparator_output,
            |_| None,
        )
    }

    /// Freeze custom block physics and state comparator outputs together.
    pub fn open_with_properties(
        path: &Path,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
        comparator_output: impl Fn(&str, usize) -> Option<u8>,
        physics: impl Fn(&str) -> Option<BlockPhysics>,
    ) -> io::Result<Self> {
        Self::open_with_fluids(
            path,
            definitions,
            item_definitions,
            &[],
            comparator_output,
            physics,
        )
    }

    /// Freeze native fluids together with their blocks and bucket items.
    pub fn open_with_fluids(
        path: &Path,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
        fluid_definitions: &[FluidDefinition],
        comparator_output: impl Fn(&str, usize) -> Option<u8>,
        physics: impl Fn(&str) -> Option<BlockPhysics>,
    ) -> io::Result<Self> {
        Self::open_with_saved_ids(
            path,
            SavedIds::read(path)?,
            definitions,
            item_definitions,
            fluid_definitions,
            comparator_output,
            physics,
        )
    }

    /// Like [`Registry::open_with_fluids`], with the ids at `path` already read.
    pub fn open_with_saved_ids(
        path: &Path,
        SavedIds(mut ids): SavedIds,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
        fluid_definitions: &[FluidDefinition],
        comparator_output: impl Fn(&str, usize) -> Option<u8>,
        physics: impl Fn(&str) -> Option<BlockPhysics>,
    ) -> io::Result<Self> {
        let saved_ids = ids.len();
        let state_count = definitions.iter().map(|block| block.states.len()).sum();
        let mut registry = Self {
            state_slots: Vec::with_capacity(state_count),
            states: Vec::with_capacity(state_count),
            ..Self::default()
        };
        let mut property_sets = HashMap::<Vec<(PropertyAtom, PropertyAtom)>, PropertyMap>::new();
        // States share property maps, so each distinct map is serialized and deduplicated once.
        let mut known_properties =
            HashMap::<*const BTreeMap<String, String>, (String, PropertyMap)>::new();
        let mut state_key = String::new();
        let mut block_ids = IdAllocator::new(&mut ids.blocks, BlockId::COUNT)?;
        let mut state_ids = IdAllocator::new(&mut ids.states, u32::from(BlockStateId::COUNT))?;
        let mut item_ids = IdAllocator::new(&mut ids.items, Item::VANILLA_COUNT)?;
        // Reserve only live items, in the original allocation order, so aliases can
        // refer to items registered later without reviving removed item identities.
        let mut live_items = HashMap::new();
        for name in definitions
            .iter()
            .filter(|def| def.item_alias.is_none())
            .map(|def| def.name.as_str())
            .chain(item_definitions.iter().map(|def| def.name.as_str()))
        {
            if live_items.insert(name, item_ids.reserve(name)?).is_some() {
                return Err(invalid("duplicate custom item definition"));
            }
        }

        for def in definitions {
            let override_physics = physics(&def.name);
            if override_physics.is_some_and(|p| !p.valid()) {
                return Err(invalid("invalid custom block physics"));
            }
            if !custom_name(&def.name)
                || registry.names.contains_key(def.name.as_str())
                || def.states.is_empty()
                || def.item_carrier.id >= Item::VANILLA_COUNT
                || def.item_carrier == &Item::AIR
            {
                return Err(invalid("invalid custom block definition"));
            }
            let native = match def.entity.as_deref() {
                Some("minecraft:sign") => Some(("minecraft:sign", &Block::SPRUCE_SIGN)),
                Some("minecraft:hanging_sign") => {
                    Some(("minecraft:hanging_sign", &Block::SPRUCE_HANGING_SIGN))
                }
                Some("minecraft:chest") => Some(("minecraft:chest", &Block::CHEST)),
                Some("minecraft:furnace") => Some(("minecraft:furnace", &Block::FURNACE)),
                Some("minecraft:trapped_chest") => {
                    Some(("minecraft:trapped_chest", &Block::TRAPPED_CHEST))
                }
                _ => None,
            };
            let entity = if let Some((name, _)) = native {
                Some(name)
            } else if let Some(name) = &def.entity {
                if !custom_name(name) {
                    return Err(invalid("invalid custom block entity name"));
                }
                Some(
                    if let Some(&stored) = registry.entity_names.get(name.as_str()) {
                        stored
                    } else {
                        let stored: &'static str = Box::leak(name.clone().into_boxed_str());
                        registry.entity_names.insert(stored, stored);
                        stored
                    },
                )
            } else {
                None
            };
            let block_id = block_ids.reserve(&def.name)?;
            let item_id = match def.item_alias.as_deref() {
                None => live_items[def.name.as_str()],
                Some("") => Item::AIR.id,
                Some(alias) => live_items
                    .get(alias)
                    .copied()
                    .or_else(|| {
                        Item::from_registry_key(alias)
                            .filter(|item| item.id < Item::VANILLA_COUNT)
                            .map(|item| item.id)
                    })
                    .ok_or_else(|| invalid("unknown custom block item alias"))?,
            };
            let mut states = Vec::with_capacity(def.states.len());
            let mut state_numbers = HashSet::with_capacity(def.states.len());
            let outputs: Vec<_> = (0..def.states.len())
                .map(|index| comparator_output(&def.name, index))
                .collect();
            for (state, output) in def.states.iter().zip(&outputs) {
                if output.is_some_and(|strength| strength > 15) {
                    return Err(invalid("invalid comparator output"));
                }
                if !state.carrier.is_vanilla() {
                    return Err(invalid("custom block carrier must be vanilla"));
                }
                if let Some(replacement) = state.carrier_replacement {
                    Self::reserve_carrier(&mut registry.replacements, state.carrier, replacement)?;
                }
                let (suffix, _) = match known_properties.entry(Arc::as_ptr(&state.properties)) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let suffix =
                            serde_json::to_string(&*state.properties).map_err(io::Error::other)?;
                        let shared = if state.properties.is_empty() {
                            PropertyMap::EMPTY
                        } else {
                            let pairs: Vec<(PropertyAtom, PropertyAtom)> = state
                                .properties
                                .iter()
                                .map(|(k, v)| (PropertyAtom::intern(k), PropertyAtom::intern(v)))
                                .collect();
                            *property_sets
                                .entry(pairs)
                                .or_insert_with_key(|pairs| PropertyMap::from_pairs(pairs))
                        };
                        entry.insert((suffix, shared))
                    }
                };
                state_key.clear();
                state_key.push_str(&def.name);
                state_key.push_str(suffix);
                let raw = state_ids.reserve(&state_key)?;
                if !state_numbers.insert(raw) {
                    return Err(invalid("duplicate custom block state"));
                }
                let mut physical = state.physical.clone();
                if let Some(material) = &def.material {
                    physical.copy_material(material.template.default_state);
                    if let Some(hardness) = material.hardness {
                        physical.hardness = hardness;
                    }
                }
                if let Some(p) = override_physics {
                    physical.hardness = p.hardness;
                    physical.sound_type = p.sound_type;
                    physical.set_tool_required(p.tool_required);
                }
                if let Some(luminance) = state.luminance {
                    if luminance > 15 {
                        return Err(invalid("invalid custom block luminance"));
                    }
                    physical.luminance = luminance;
                }
                state.predicates.apply(&mut physical)?;
                if let Some(mask) = state.face_support {
                    physical.side_flags = mask;
                }
                if let Some(fire) = def.fire {
                    physical.set_burnable(fire.ignited_by_lava);
                }
                physical.id = BlockStateId::registered(raw);
                physical.set_random_ticks(state.random_ticks);
                if output.is_some() {
                    physical.state_flags |= HAS_ANALOG_OUTPUT_SIGNAL;
                }
                physical.block_entity_type = if let Some((_, template)) = native {
                    if physical.block_entity_type != template.default_state.block_entity_type {
                        return Err(invalid("native entity does not match the physical state"));
                    }
                    template.default_state.block_entity_type
                } else if entity.is_some() {
                    CUSTOM_ENTITY_TYPE
                } else {
                    u16::MAX
                };
                states.push(physical);
            }

            let name = Box::leak(def.name.clone().into_boxed_str());
            let states = Box::leak(states.into_boxed_slice());
            let Some(default_state) = states.first() else {
                return Err(invalid("missing default block state"));
            };
            let block_template = def.material.as_ref().map_or_else(
                || def.states[0].physical.id.to_block(),
                |material| material.template,
            );
            let block = Box::leak(Box::new(Block {
                id: BlockId::registered(block_id),
                name,
                item_id,
                default_state,
                states,
                // Registered states have persistent IDs, not vanilla's mixed-radix layout.
                property_slots: &[],
                hardness: override_physics.map_or_else(
                    || {
                        def.material
                            .as_ref()
                            .map_or(block_template.hardness, |_| default_state.hardness)
                    },
                    |p| p.hardness,
                ),
                blast_resistance: override_physics
                    .map_or(block_template.blast_resistance, |p| p.blast_resistance),
                flammable: None,
                experience: def.experience.clone(),
                // Vanilla's default block loot table id, so a mod's `data/` can supply drops.
                loot_table: def.name.split_once(':').map(|(namespace, path)| {
                    &*Box::leak(format!("{namespace}:blocks/{path}").into_boxed_str())
                }),
                map_color: def
                    .material
                    .as_ref()
                    .and_then(|material| material.map_color)
                    .unwrap_or(block_template.map_color),
                ..block_template.clone()
            }));
            registry.blocks.insert(block_id, block);
            if let Some(material) = &def.material {
                registry
                    .mining_materials
                    .insert(block_id, material.template.id.as_u16());
            }
            if let Some(fire) = def.fire {
                registry.fire.insert(block.id, fire);
            }
            registry.names.insert(name, block);
            if def.item_alias.is_none() {
                let defaults = leak_components(&def.item_components);
                let (default_component_mask, components) =
                    merge_components(def.item_carrier, defaults, &[]);
                let item = Box::leak(Box::new(Item {
                    id: item_id,
                    default_component_mask,
                    registry_key: name,
                    crafting_remainder: None,
                    components,
                }));
                registry.equippable_block_items |= item
                    .components
                    .iter()
                    .any(|(kind, _)| *kind == DataComponent::Equippable);
                registry.item_names.insert(name, item);
                registry.items.insert(
                    item_id,
                    ItemEntry {
                        item,
                        carrier: def.item_carrier,
                        wire_defaults: defaults,
                        wire_removals: &[],
                        block: Some(block),
                        display_name: Box::leak(def.display_name.clone().into_boxed_str()),
                    },
                );
            }
            let pane = def.states.len() == Block::GLASS_PANE.states.len()
                && def.states.iter().all(|state| {
                    pane_state_template(
                        state.physical.id,
                        &state.properties,
                        state.shape.is_empty(),
                    )
                });
            for ((state, definition), comparator_output) in
                states.iter().zip(&def.states).zip(outputs)
            {
                let idx = registry.states.len();
                let raw = state.id.as_u32();
                let base = u32::from(BlockStateId::COUNT);
                if raw >= base && (raw - base) as usize <= state_count + 65536 {
                    let off = (raw - base) as usize;
                    if registry.state_slots.len() <= off {
                        registry.state_slots.resize(off + 1, 0);
                    }
                    registry.state_slots[off] = (idx + 1) as u32;
                } else {
                    registry.state_indices.insert(raw, idx);
                }
                let shape = ShapeRef::intern(&definition.shape);
                if definition.physical.id.to_block() == &Block::SCAFFOLDING {
                    registry.scaffolding.insert(
                        state.id,
                        ScaffoldingLikeProperties::from_state_id(definition.physical.id),
                    );
                }
                registry.states.push(StateEntry {
                    state,
                    physical_state: definition.physical.id,
                    face_support: definition.face_support,
                    comparator_output,
                    water_fill: definition.water_fill,
                    connections: definition.connections,
                    block,
                    carrier: definition.carrier,
                    block_display_carrier: None,
                    logical_model: false,
                    pane,
                    map_color_plus_one: 0,
                    properties: known_properties[&Arc::as_ptr(&definition.properties)].1,
                    entity,
                    shape,
                    outline_shape: None,
                });
            }
        }

        for def in item_definitions {
            if !custom_name(&def.name)
                || registry.item_names.contains_key(def.name.as_str())
                || def.carrier.id >= Item::VANILLA_COUNT
                || def.carrier == &Item::AIR
            {
                return Err(invalid("invalid custom item definition"));
            }
            let item_id = live_items[def.name.as_str()];
            let defaults = leak_components(&def.components);
            if def.removed_components.iter().any(|kind| {
                *kind == DataComponent::ItemModel
                    || def.components.iter().any(|(added, _)| added == kind)
                    || def.client_components.iter().any(|(added, _)| added == kind)
            }) {
                return Err(invalid("invalid custom item component removal"));
            }
            let (default_component_mask, components) =
                merge_components(def.carrier, defaults, &def.removed_components);
            let wire_defaults = if def.client_components.is_empty() {
                defaults
            } else {
                &*Box::leak(
                    defaults
                        .iter()
                        .copied()
                        .filter(|(kind, _)| {
                            !def.client_components
                                .iter()
                                .any(|(client, _)| client == kind)
                        })
                        .chain(
                            def.client_components
                                .iter()
                                .map(|(kind, value)| (*kind, &*Box::leak(value.clone_dyn()))),
                        )
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                )
            };
            let name: &'static str = Box::leak(def.name.clone().into_boxed_str());
            let item = Box::leak(Box::new(Item {
                id: item_id,
                default_component_mask,
                registry_key: name,
                crafting_remainder: None,
                components,
            }));
            registry.item_names.insert(name, item);
            registry.items.insert(
                item_id,
                ItemEntry {
                    item,
                    carrier: def.carrier,
                    wire_defaults,
                    wire_removals: Box::leak(def.removed_components.clone().into_boxed_slice()),
                    block: None,
                    display_name: Box::leak(def.display_name.clone().into_boxed_str()),
                },
            );
        }

        for def in item_definitions {
            if let Some(remainder) = &def.crafting_remainder {
                let item = registry.item_names[def.name.as_str()];
                let remainder = registry
                    .item_names
                    .get(remainder.as_str())
                    .copied()
                    .or_else(|| Item::from_registry_key(remainder))
                    .filter(|item| **item != Item::AIR)
                    .ok_or_else(|| invalid("unknown crafting remainder item"))?;
                registry.crafting_remainders.insert(item.id, remainder);
            }
        }

        if registry
            .replacements
            .values()
            .any(|state| registry.replacements.contains_key(state))
        {
            return Err(invalid("carrier replacement is itself reserved"));
        }
        let mut fluid_ids = IdAllocator::new(&mut ids.fluids, crate::fluid::Fluid::VANILLA_COUNT)?;
        for definition in fluid_definitions {
            registry.add_fluid(definition, &mut fluid_ids)?;
        }

        // ID allocation only adds entries. Existing assignments stay reserved across restarts.
        if ids.len() != saved_ids {
            let parent = path
                .parent()
                .ok_or_else(|| invalid("registry path has no parent"))?;
            fs::create_dir_all(parent)?;
            let draft = path.with_extension("tmp");
            let mut file = BufWriter::new(fs::File::create(&draft)?);
            write_id_map_compact(&mut file, &ids)?;
            file.flush()?;
            file.get_ref().sync_all()?;
            drop(file);
            fs::rename(draft, path)?;
        }
        Ok(registry)
    }

    /// Include the envelope of a contextual collision shape in the movement search.
    /// Context-free queries still use the state's registered static geometry.
    pub fn include_collision_envelope(&mut self, envelope: &BoundingBox) {
        self.extend_collision_padding(shape_padding(std::iter::once(envelope)));
    }

    fn extend_collision_padding(&mut self, padding: [[f64; 3]; 2]) {
        for (current, extra) in self
            .collision_padding
            .iter_mut()
            .flatten()
            .zip(padding.into_iter().flatten())
        {
            *current = current.max(extra);
        }
    }

    /// Publish the completed registry once, before opening the worlds.
    pub fn install(mut self) -> io::Result<()> {
        self.extend_collision_padding(shape_padding(
            self.states.iter().flat_map(|entry| entry.shape.iter()),
        ));
        // Release excess table capacity once frozen.
        self.state_slots.shrink_to_fit();
        self.state_indices.shrink_to_fit();
        self.states.shrink_to_fit();
        self.sound_profiles.shrink_to_fit();
        self.scaffolding.shrink_to_fit();
        self.blocks.shrink_to_fit();
        self.names.shrink_to_fit();
        self.items.shrink_to_fit();
        self.item_names.shrink_to_fit();
        self.entity_names.shrink_to_fit();
        self.copper.shrink_to_fit();
        self.pots_by_item.shrink_to_fit();
        self.plants_by_pot.shrink_to_fit();
        self.stripped_blocks.shrink_to_fit();
        self.client_climbable.shrink_to_fit();
        self.replacements.shrink_to_fit();
        self.fire.shrink_to_fit();
        self.mining_materials.shrink_to_fit();
        self.crafting_remainders.shrink_to_fit();
        CONTENT
            .set(self)
            .map_err(|_| invalid("custom content already installed"))
    }

    #[must_use]
    pub fn block(&self, name: &str) -> Option<&'static Block> {
        self.names.get(name).copied()
    }

    fn state_index(&self, id: u32) -> Option<usize> {
        let base = u32::from(BlockStateId::COUNT);
        if id >= base
            && let Some(&slot) = self.state_slots.get((id - base) as usize)
            && slot != 0
        {
            return Some((slot - 1) as usize);
        }
        self.state_indices.get(&id).copied()
    }

    #[must_use]
    pub fn state(&self, id: u32) -> Option<&StateEntry> {
        self.states.get(self.state_index(id)?)
    }

    fn state_mut(&mut self, id: BlockStateId) -> Option<&mut StateEntry> {
        let idx = self.state_index(id.as_u32())?;
        self.states.get_mut(idx)
    }

    /// Set one native sound profile for every state of a registered custom block.
    /// The vanilla sound template remains the fallback for blocks without an override.
    pub fn set_sound_profile(
        &mut self,
        name: &str,
        profile: crate::block_state::SoundType,
    ) -> io::Result<()> {
        if !profile.volume.is_finite()
            || profile.volume < 0.0
            || !profile.pitch.is_finite()
            || profile.pitch < 0.0
        {
            return Err(invalid("invalid native block sound profile"));
        }
        let block = self
            .block(name)
            .ok_or_else(|| invalid("unknown custom sound block"))?;
        if self.sound_profiles.contains_key(&block.id) {
            return Err(invalid("invalid or duplicate native block sound profile"));
        }
        let profile = &*Box::leak(Box::new(profile));
        self.sound_profiles.insert(block.id, profile);
        Ok(())
    }

    #[must_use]
    pub fn sound_profile(&self, block: BlockId) -> Option<&'static crate::block_state::SoundType> {
        self.sound_profiles.get(&block).copied()
    }

    pub fn set_outline_shape(
        &mut self,
        id: BlockStateId,
        outline: Vec<BoundingBox>,
    ) -> io::Result<()> {
        let interned = ShapeRef::intern(&outline);
        let entry = self
            .state_mut(id)
            .filter(|entry| entry.outline_shape.is_none())
            .ok_or_else(|| invalid("invalid or duplicate native shape state"))?;
        entry.outline_shape = Some(interned);
        Ok(())
    }

    /// Marks a custom state so chunk and block updates transmit its logical ID for client
    /// model lookup even when its geometry matches its wire carrier.
    pub fn set_logical_model(&mut self, id: BlockStateId) -> io::Result<()> {
        let entry = self
            .state_mut(id)
            .ok_or_else(|| invalid("missing logical model state"))?;
        entry.logical_model = true;
        Ok(())
    }

    #[must_use]
    pub fn fire(&self, id: BlockId) -> Option<BlockFire> {
        self.fire.get(&id).copied()
    }

    /// Override the filled-map color of a registered custom state.
    pub fn set_state_map_color(&mut self, state: BlockStateId, color: u8) -> io::Result<()> {
        // Map pixels store the shade in their low two bits.
        if color > u8::MAX >> 2 {
            return Err(invalid("invalid custom state map color"));
        }
        let entry = self
            .state_mut(state)
            .ok_or_else(|| invalid("invalid custom state map color"))?;
        if entry.map_color_plus_one != 0 {
            return Err(invalid("duplicate custom state map color"));
        }
        entry.map_color_plus_one = color + 1;
        Ok(())
    }

    /// Register a custom block's native axe stripping target.
    pub fn add_axe_stripping(&mut self, name: &str, stripped: &str) -> io::Result<()> {
        let source = self
            .block(name)
            .ok_or_else(|| invalid("unknown axe stripping source"))?;
        let target = self
            .block(stripped)
            .ok_or_else(|| invalid("unknown axe stripping target"))?;
        if source.id == target.id || self.stripped_blocks.contains_key(&source.id) {
            return Err(invalid("invalid or duplicate axe stripping binding"));
        }
        self.stripped_blocks.insert(source.id, target.id);
        Ok(())
    }

    /// Associate a registered flower pot with the plant held by the player.
    #[cfg(feature = "flower_pot")]
    pub fn add_flower_pot(&mut self, name: &str, plant: &str) -> io::Result<()> {
        let pot = self
            .block(name)
            .filter(|block| block.states.len() == 1)
            .ok_or_else(|| invalid("flower pot must be a registered single-state block"))?;
        let item = Item::from_registry_key(plant)
            .or_else(|| self.item_names.get(plant).copied())
            .filter(|item| item.id != Item::AIR.id)
            .ok_or_else(|| invalid("unknown flower pot plant item"))?;
        if crate::flower_pot_transformations::get_potted_item(item.id) != BlockId::AIR
            || self.pots_by_item.contains_key(&item.id)
            || self.plants_by_pot.contains_key(&pot.id)
        {
            return Err(invalid("duplicate flower pot binding"));
        }
        self.pots_by_item.insert(item.id, pot.id);
        self.plants_by_pot.insert(pot.id, item);
        Ok(())
    }

    /// Register four oxidation stages followed by the matching four waxed stages.
    pub fn add_copper_family(&mut self, names: [&str; 8]) -> io::Result<()> {
        let mut family = [BlockId::AIR; 8];
        for (index, name) in names.into_iter().enumerate() {
            let block = self
                .block(name)
                .ok_or_else(|| invalid("unknown copper family block"))?;
            if family[..index].contains(&block.id) || self.copper.contains_key(&block.id) {
                return Err(invalid("duplicate copper family block"));
            }
            family[index] = block.id;
        }
        for (index, id) in family.into_iter().enumerate() {
            self.copper.insert(id, (family, index));
        }
        Ok(())
    }

    /// Reserve a block's wire states for climbable content and project its stock states to a
    /// block with matching properties.
    pub fn reserve_climbable_carrier(
        &mut self,
        carrier: &Block,
        replacement: &Block,
    ) -> io::Result<()> {
        for state in carrier.states {
            let stock = replacement.with_properties_of(carrier, state.id);
            Self::reserve_carrier(&mut self.replacements, state.id, stock)?;
        }
        if !self.client_climbable.contains(&carrier.id.as_u16()) {
            self.client_climbable.push(carrier.id.as_u16());
        }
        Ok(())
    }

    /// Give a registered block state a separate baked carrier for block displays.
    pub fn set_block_display_carrier(
        &mut self,
        id: BlockStateId,
        carrier: BlockStateId,
        replacement: BlockStateId,
    ) -> io::Result<()> {
        let idx = self
            .state_index(id.as_u32())
            .filter(|&index| {
                self.states
                    .get(index)
                    .is_some_and(|entry| entry.block_display_carrier.is_none())
            })
            .ok_or_else(|| invalid("invalid or duplicate block display state"))?;
        Self::reserve_carrier(&mut self.replacements, carrier, replacement)?;
        self.states[idx].block_display_carrier = Some(carrier);
        Ok(())
    }

    fn reserve_carrier(
        replacements: &mut HashMap<BlockStateId, BlockStateId>,
        carrier: BlockStateId,
        replacement: BlockStateId,
    ) -> io::Result<()> {
        if !carrier.is_vanilla()
            || !replacement.is_vanilla()
            || replacement == carrier
            || replacements
                .get(&carrier)
                .is_some_and(|&previous| previous != replacement)
        {
            return Err(invalid("invalid or duplicate custom block carrier"));
        }
        replacements.insert(carrier, replacement);
        Ok(())
    }
}

struct IdAllocator<'a, T> {
    ids: &'a mut HashMap<String, T>,
    next: u64,
}

impl<'a, T> IdAllocator<'a, T>
where
    T: Copy + Ord + std::hash::Hash + Into<u64> + TryFrom<u64>,
{
    fn new(ids: &'a mut HashMap<String, T>, first: T) -> io::Result<Self> {
        let mut used = std::collections::HashSet::with_capacity(ids.len());
        let mut next = first.into();
        for &id in ids.values() {
            if id < first || id.into() == u64::from(u32::MAX) || !used.insert(id) {
                return Err(invalid("invalid or duplicate saved registry id"));
            }
            next = next.max(id.into() + 1);
        }
        Ok(Self { ids, next })
    }

    fn reserve(&mut self, name: &str) -> io::Result<T> {
        if let Some(&id) = self.ids.get(name) {
            return Ok(id);
        }
        // The native ABI reserves u32::MAX for unloaded cells.
        if self.next >= u64::from(u32::MAX) {
            return Err(invalid("custom registry is full"));
        }
        let id = T::try_from(self.next).map_err(|_| invalid("custom registry is full"))?;
        self.ids.insert(name.to_owned(), id);
        self.next += 1;
        Ok(id)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn custom_name(name: &str) -> bool {
    name.split_once(':').is_some_and(|(namespace, path)| {
        !namespace.is_empty()
            && namespace != "minecraft"
            && !path.is_empty()
            && namespace.bytes().all(identifier_byte)
            && path.bytes().all(|c| identifier_byte(c) || c == b'/')
    })
}

const fn identifier_byte(c: u8) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.')
}

#[must_use]
pub fn block(name: &str) -> Option<&'static Block> {
    CONTENT.get()?.block(name)
}

#[must_use]
pub fn state(id: u32) -> Option<&'static StateEntry> {
    CONTENT.get()?.state(id)
}

#[must_use]
pub fn fire(id: BlockId) -> Option<BlockFire> {
    if id.as_u16() < BlockId::COUNT {
        return None;
    }
    CONTENT.get()?.fire(id)
}

/// Whether a registered block item can predict an equipment swap on fallback use.
#[must_use]
pub fn has_equippable_block_items() -> bool {
    CONTENT
        .get()
        .is_some_and(|registry| registry.equippable_block_items)
}

#[must_use]
pub fn item(id: u16) -> Option<&'static ItemEntry> {
    CONTENT.get()?.items.get(&id)
}

/// Return the filled-map color override for a custom state.
#[must_use]
pub fn state_map_color(state: BlockStateId) -> Option<u8> {
    if state.is_vanilla() {
        return None;
    }
    let stored = CONTENT.get()?.state(state.as_u32())?.map_color_plus_one;
    stored.checked_sub(1)
}

#[must_use]
pub fn sound_profile(state: BlockStateId) -> Option<&'static crate::block_state::SoundType> {
    if state.is_vanilla() {
        return None;
    }
    let registry = CONTENT.get()?;
    let block = registry.state(state.as_u32())?.block.id;
    registry.sound_profiles.get(&block).copied()
}

#[must_use]
pub fn scaffolding(state: BlockStateId) -> Option<&'static ScaffoldingLikeProperties> {
    if state.is_vanilla() {
        return None;
    }
    CONTENT.get()?.scaffolding.get(&state)
}

/// Return the vanilla physical template for a registered state.
#[must_use]
pub fn physical_state(id: BlockStateId) -> BlockStateId {
    if id.is_vanilla() {
        return id;
    }
    state(id.as_u32()).map_or(id, |entry| entry.physical_state)
}

/// Return the registered native axe stripping target for a custom block.
#[must_use]
pub fn stripped_block(block: BlockId) -> Option<BlockId> {
    CONTENT.get()?.stripped_blocks.get(&block).copied()
}

/// Return the custom pot registered for the item.
#[must_use]
pub fn flower_pot_for(item: u16) -> Option<BlockId> {
    CONTENT.get()?.pots_by_item.get(&item).copied()
}

/// Return the item contained in a registered custom flower pot.
#[must_use]
pub fn flower_pot_plant(block: BlockId) -> Option<&'static Item> {
    CONTENT.get()?.plants_by_pot.get(&block).copied()
}

#[must_use]
pub fn crafting_remainder(id: u16) -> Option<&'static Item> {
    CONTENT.get()?.crafting_remainders.get(&id).copied()
}

/// Look up a custom copper block as a member of an installed family.
#[must_use]
pub fn copper_family(id: BlockId) -> Option<(&'static [BlockId; 8], usize)> {
    if id.as_u16() < BlockId::COUNT {
        return None;
    }
    let (family, stage) = CONTENT.get()?.copper.get(&id)?;
    Some((family, *stage))
}

/// Additional vanilla block IDs used as climbable wire carriers.
#[must_use]
pub fn client_climbable_carriers() -> &'static [u16] {
    CONTENT
        .get()
        .map_or(&[], |registry| &registry.client_climbable)
}

/// Native block IDs and the vanilla material IDs that supply their mining defaults.
pub fn mining_materials() -> impl Iterator<Item = (u16, u16)> {
    CONTENT.get().into_iter().flat_map(|registry| {
        registry
            .mining_materials
            .iter()
            .map(|(&id, &material)| (id, material))
    })
}

pub(crate) fn block_by_id(id: u16) -> Option<&'static Block> {
    CONTENT.get()?.blocks.get(&id).copied()
}

pub(crate) fn block_by_item(id: u16) -> Option<&'static Block> {
    item(id)?.block
}

pub(crate) fn item_by_name(name: &str) -> Option<&'static Item> {
    CONTENT.get()?.item_names.get(name).copied()
}

impl Item {
    /// The vanilla item a stock client sees in place of this one: itself, or a custom item's
    /// carrier.
    #[must_use]
    pub fn vanilla_view(&'static self) -> &'static Self {
        if self.id < Self::VANILLA_COUNT {
            return self;
        }
        item(self.id).map_or(&Self::AIR, |entry| entry.carrier)
    }
}

/// Resolve the exact raw property map used by chunk NBT and custom content.
pub fn state_from_properties<'a>(
    block: &Block,
    properties: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<BlockStateId> {
    let properties: BTreeMap<_, _> = properties.into_iter().collect();
    block.states.iter().find_map(|candidate| {
        let entry = state(candidate.id.as_u32())?;
        entry
            .properties
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .eq(properties.iter().map(|(&k, &v)| (k, v)))
            .then_some(candidate.id)
    })
}

pub(crate) fn properties(block: &Block, id: BlockStateId) -> Option<Box<dyn BlockProperties>> {
    let index = block
        .states
        .iter()
        .position(|candidate| candidate.id == id)?;
    Some(Box::new(ContentProperties(index as u16, id)))
}

pub(crate) fn from_properties(block: &Block, props: &[Property]) -> Box<dyn BlockProperties> {
    let selected = block
        .states
        .iter()
        .position(|candidate| {
            state(candidate.id.as_u32()).is_some_and(|entry| {
                props.iter().all(|prop| {
                    entry
                        .properties
                        .get(prop.key_str())
                        .is_some_and(|v| v == prop.value_str())
                })
            })
        })
        .unwrap_or_default();
    Box::new(ContentProperties(
        selected as u16,
        block.states[selected].id,
    ))
}

struct ContentProperties(u16, BlockStateId);

impl BlockProperties for ContentProperties {
    fn to_index(&self) -> u16 {
        self.0
    }
    fn from_index(index: u16) -> Self {
        Self(index, BlockStateId::AIR)
    }
    fn handles_block_id(id: BlockId) -> bool {
        id.as_u16() >= BlockId::COUNT
    }
    fn to_state_id(&self, block: &Block) -> BlockStateId {
        block
            .states
            .get(usize::from(self.0))
            .unwrap_or(&block.states[0])
            .id
    }
    fn from_state_id(id: BlockStateId, block: &Block) -> Self {
        let index = block
            .states
            .iter()
            .position(|state| state.id == id)
            .unwrap_or_default();
        Self(index as u16, id)
    }
    fn default(block: &Block) -> Self {
        Self(0, block.default_state.id)
    }
    fn to_props(&self) -> Vec<Property> {
        state(self.1.as_u32())
            .into_iter()
            .flat_map(|entry| entry.properties.iter())
            .filter_map(|(k, v)| Property::from_str_pair(k.as_str(), v.as_str()))
            .collect()
    }
    fn from_props(props: &[Property], block: &Block) -> Self {
        Self::from_state_id(from_properties(block, props).to_state_id(block), block)
    }
}

#[cfg(test)]
#[path = "content_tests.rs"]
mod tests;
