use std::{
    collections::{BTreeMap, hash_map::Entry},
    fs,
    hash::Hasher,
    io::{self, BufReader, BufWriter, Read, Write},
    marker::PhantomData,
    path::Path,
    sync::{Arc, OnceLock},
};

mod fluids;
pub use fluids::*;

use pumpkin_util::math::{boundingbox::BoundingBox, experience::Experience};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use serde::{Deserialize, Deserializer, de};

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
    /// True when the block's custom entity should be materialized lazily on first access/write
    /// instead of eagerly on worldgen and placement.
    pub lazy_entity: bool,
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
#[derive(Clone, Copy, Debug)]
pub struct ConnectionOverrides {
    pane_mask: u8,
    pane_values: u8,
    wall_mask: u8,
    wall_values: u8,
}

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
        Some(Self {
            pane_mask,
            pane_values,
            wall_mask,
            wall_values,
        })
    }

    #[must_use]
    pub const fn pane(self, face: crate::BlockDirection) -> Option<bool> {
        Self::decision(self.pane_mask, self.pane_values, face)
    }

    #[must_use]
    pub const fn wall(self, face: crate::BlockDirection) -> Option<bool> {
        Self::decision(self.wall_mask, self.wall_values, face)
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

/// Independent overrides of the native template's state predicates.
#[derive(Clone, Debug, Default)]
pub struct StatePredicates {
    pub piston: Option<crate::block_state::PistonBehavior>,
    pub opacity: Option<u8>,
    pub solid: Option<bool>,
    pub conductor: Option<bool>,
    pub solid_render: Option<bool>,
    pub can_occlude: Option<bool>,
    pub retained_fluid: bool,
}

impl StatePredicates {
    pub fn apply(&self, state: &mut BlockState) -> io::Result<()> {
        if let Some(opacity) = self.opacity {
            if opacity > 15 {
                return Err(invalid("invalid custom block opacity"));
            }
            state.opacity = opacity;
        }
        if self.retained_fluid {
            state.mark_retained_fluid();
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
            // `u8::MAX` is a silent state, such as water.
            && (self.sound_type == u8::MAX
                || usize::from(self.sound_type) < crate::block_properties::SOUND_TYPES.len())
    }
}

/// Iterator over `(key, value)` pairs in a [`StateProperties`] view.
#[derive(Clone, Debug)]
pub struct StatePropertiesIter<'a> {
    pairs: std::slice::Iter<'a, (u32, u32)>,
    strings: &'a str,
    spans: &'a [(u32, u32)],
}

impl<'a> Iterator for StatePropertiesIter<'a> {
    type Item = (&'a str, &'a str);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let &(k, v) = self.pairs.next()?;
        let (ks, kl) = self.spans[k as usize];
        let (vs, vl) = self.spans[v as usize];
        Some((
            &self.strings[ks as usize..(ks + kl) as usize],
            &self.strings[vs as usize..(vs + vl) as usize],
        ))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.pairs.size_hint()
    }
}

impl ExactSizeIterator for StatePropertiesIter<'_> {}

/// Borrowed view over a registered custom block state's interned property map.
#[derive(Clone, Copy, Debug)]
pub struct StateProperties<'a> {
    pairs: &'a [(u32, u32)],
    strings: &'a str,
    spans: &'a [(u32, u32)],
}

impl<'a> StateProperties<'a> {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            pairs: &[],
            strings: "",
            spans: &[],
        }
    }

    #[must_use]
    pub const fn len(self) -> usize {
        self.pairs.len()
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.pairs.is_empty()
    }

    #[inline]
    fn str_at(self, idx: u32) -> &'a str {
        let (start, len) = self.spans[idx as usize];
        &self.strings[start as usize..(start + len) as usize]
    }

    #[must_use]
    pub fn get(self, key: &str) -> Option<&'a str> {
        let idx = self
            .pairs
            .binary_search_by(|&(k, _)| self.str_at(k).cmp(key))
            .ok()?;
        Some(self.str_at(self.pairs[idx].1))
    }

    #[must_use]
    pub fn contains_key(self, key: &str) -> bool {
        self.get(key).is_some()
    }

    #[must_use]
    pub fn iter(self) -> StatePropertiesIter<'a> {
        StatePropertiesIter {
            pairs: self.pairs.iter(),
            strings: self.strings,
            spans: self.spans,
        }
    }
}

impl PartialEq for StateProperties<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for StateProperties<'_> {}

impl serde::Serialize for StateProperties<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'a> IntoIterator for StateProperties<'a> {
    type Item = (&'a str, &'a str);
    type IntoIter = StatePropertiesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &StateProperties<'a> {
    type Item = (&'a str, &'a str);
    type IntoIter = StatePropertiesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Flat interned storage for all custom block state property maps.
#[derive(Default)]
struct PropertyStore {
    strings: String,
    spans: Vec<(u32, u32)>,
    pairs: Vec<(u32, u32)>,
    /// Index `0` is implicit empty; stored index `i` represents `properties_idx == i + 1`.
    sets: Vec<(u32, u32)>,
}

impl PropertyStore {
    #[inline]
    fn get(&self, idx: u32) -> StateProperties<'_> {
        if idx == 0 {
            return StateProperties::empty();
        }
        let (start, len) = self.sets[(idx - 1) as usize];
        StateProperties {
            pairs: &self.pairs[start as usize..(start + len) as usize],
            strings: &self.strings,
            spans: &self.spans,
        }
    }

    fn intern_str(&mut self, table: &mut FxHashMap<(u64, u32), Vec<u32>>, s: &str) -> u32 {
        let hash = fx_hash_bytes(s.as_bytes());
        let len = s.len() as u32;
        let bucket = table.entry((hash, len)).or_default();
        for &id in bucket.iter() {
            let (start, slen) = self.spans[id as usize];
            if &self.strings[start as usize..(start + slen) as usize] == s {
                return id;
            }
        }
        let id = self.spans.len() as u32;
        let start = self.strings.len() as u32;
        self.strings.push_str(s);
        self.spans.push((start, len));
        bucket.push(id);
        id
    }

    fn intern_map(
        &mut self,
        str_table: &mut FxHashMap<(u64, u32), Vec<u32>>,
        map: &BTreeMap<String, String>,
    ) -> u32 {
        if map.is_empty() {
            return 0;
        }
        let start = self.pairs.len() as u32;
        self.pairs.reserve(map.len());
        for (k, v) in map {
            let ki = self.intern_str(str_table, k);
            let vi = self.intern_str(str_table, v);
            self.pairs.push((ki, vi));
        }
        let idx = self.sets.len() as u32 + 1;
        self.sets.push((start, map.len() as u32));
        idx
    }

    fn shrink_to_fit(&mut self) {
        self.strings.shrink_to_fit();
        self.spans.shrink_to_fit();
        self.pairs.shrink_to_fit();
        self.sets.shrink_to_fit();
    }
}

#[derive(Clone, Copy)]
struct BlockMeta {
    block: &'static Block,
    entity: Option<&'static str>,
    sound_profile: Option<&'static crate::block_state::SoundType>,
    lazy_entity: bool,
    pane: bool,
}

const FLAG_FACE_SUPPORT_MASK: u32 = 0xFF;
const FLAG_HAS_FACE_SUPPORT: u32 = 1 << 8;
const FLAG_COMPARATOR_SHIFT: u32 = 9;
const FLAG_COMPARATOR_MASK: u32 = 0xF << FLAG_COMPARATOR_SHIFT;
const FLAG_HAS_COMPARATOR: u32 = 1 << 13;
const FLAG_WATER_FILL_VALUE: u32 = 1 << 14;
const FLAG_HAS_WATER_FILL: u32 = 1 << 15;
const FLAG_LOGICAL_MODEL: u32 = 1 << 16;
const FLAG_HAS_SCAFFOLDING: u32 = 1 << 17;
const FLAG_HAS_CONNECTIONS: u32 = 1 << 18;
const FLAG_CLIENT_EMPTY_HAND_MINING_IDENTITY: u32 = 1 << 19;
const NONE_U16: u16 = u16::MAX;

#[derive(Clone, Copy)]
struct CompactStateEntry {
    block_idx: u16,
    state_offset: u16,
    physical_state: u16,
    carrier: u16,
    block_display_carrier: u16,
    shape_idx: u16,
    outline_shape_idx: u16,
    properties_idx: u32,
    flags: u32,
}

const _: () = assert!(std::mem::size_of::<CompactStateEntry>() == 24);

#[derive(Clone, Copy)]
pub struct StateEntry<'a> {
    pub state: &'static BlockState,
    /// Exact physical template, independent of the registered wire carrier.
    pub physical_state: BlockStateId,
    pub face_support: Option<u8>,
    pub sound_profile: Option<&'static crate::block_state::SoundType>,
    pub comparator_output: Option<u8>,
    pub water_fill: Option<bool>,
    pub connections: Option<ConnectionOverrides>,
    pub block: &'static Block,
    pub carrier: BlockStateId,
    pub block_display_carrier: Option<BlockStateId>,
    /// True when the companion swaps in a baked block model by logical state ID instead of
    /// spawning a display entity on a shared overflow carrier.
    pub logical_model: bool,
    pub scaffolding: Option<ScaffoldingLikeProperties>,
    pub pane: bool,
    pub properties: StateProperties<'a>,
    pub entity: Option<&'static str>,
    pub lazy_entity: bool,
    pub shape: &'a [BoundingBox],
    /// When present, both native shapes are explicit, including empty collision.
    pub outline_shape: Option<&'a [BoundingBox]>,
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
    blocks: FxHashMap<u16, &'static Block>,
    names: FxHashMap<&'static str, &'static Block>,
    block_metas: Vec<BlockMeta>,
    block_meta_indices: FxHashMap<u16, u16>,
    /// Direct lookup for contiguous custom state IDs (`id - BlockStateId::COUNT -> index + 1`).
    state_slots: Vec<u32>,
    /// Sparse fallback for any custom state ID outside `state_slots`.
    state_indices: FxHashMap<u32, usize>,
    states: Vec<CompactStateEntry>,
    /// Non-empty deduplicated collision/outline shapes (`shape_idx == 0` is `&[]`,
    /// `shape_idx == i + 1` indexes `shapes[i]`).
    shapes: Vec<Box<[BoundingBox]>>,
    shape_pool: FxHashMap<u64, Vec<(u16, bool)>>,
    property_store: PropertyStore,
    scaffolding: FxHashMap<u32, ScaffoldingLikeProperties>,
    connections: FxHashMap<u32, ConnectionOverrides>,
    collision_padding: [[f64; 3]; 2],
    items: FxHashMap<u16, ItemEntry>,
    item_names: FxHashMap<&'static str, &'static Item>,
    entity_names: FxHashMap<&'static str, &'static str>,
    copper: FxHashMap<BlockId, ([BlockId; 8], usize)>,
    pots_by_item: FxHashMap<u16, BlockId>,
    plants_by_pot: FxHashMap<BlockId, &'static Item>,
    state_map_colors: FxHashMap<BlockStateId, u8>,
    stripped_blocks: FxHashMap<BlockId, BlockId>,
    client_climbable: Vec<u16>,
    replacements: FxHashMap<BlockStateId, BlockStateId>,
    fire: FxHashMap<BlockId, BlockFire>,
    mining_materials: FxHashMap<u16, u16>,
    crafting_remainders: FxHashMap<u16, &'static Item>,
    equippable_block_items: bool,
    fluids: fluids::FluidRegistry,
}

#[inline]
fn fx_hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(bytes);
    hasher.finish()
}

/// Flat-arena string-to-ID map backed by three contiguous buffers so large registries avoid
/// hundreds of thousands of per-key heap allocations and release memory cleanly on drop.
struct CompactIdMap<T> {
    arena: Vec<u8>,
    entries: Vec<(u32, u32, T)>,
    /// Power-of-two open-addressed index storing `entry_index + 1` (`0` = empty).
    slots: Vec<u32>,
}

impl<T> Default for CompactIdMap<T> {
    fn default() -> Self {
        Self {
            arena: Vec::new(),
            entries: Vec::new(),
            slots: Vec::new(),
        }
    }
}

impl<T: Copy> CompactIdMap<T> {
    fn with_capacity(entries: usize, avg_key_len: usize) -> Self {
        if entries == 0 {
            return Self::default();
        }
        let slot_cap = entries.saturating_mul(2).next_power_of_two().max(16);
        Self {
            arena: Vec::with_capacity(entries.saturating_mul(avg_key_len)),
            entries: Vec::with_capacity(entries),
            slots: vec![0; slot_cap],
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn reserve(&mut self, additional: usize, avg_key_len: usize) {
        let target = self.entries.len().saturating_add(additional);
        self.entries.reserve(additional);
        self.arena.reserve(additional.saturating_mul(avg_key_len));
        let needed_slots = target.saturating_mul(2).next_power_of_two().max(16);
        if needed_slots > self.slots.len() {
            self.rehash(needed_slots);
        }
    }

    fn rehash(&mut self, new_slots: usize) {
        let mut slots = vec![0u32; new_slots];
        let mask = new_slots - 1;
        for (i, &(start, len, _)) in self.entries.iter().enumerate() {
            let key = &self.arena[start as usize..(start + len) as usize];
            let mut idx = (fx_hash_bytes(key) as usize) & mask;
            while slots[idx] != 0 {
                idx = (idx + 1) & mask;
            }
            slots[idx] = (i + 1) as u32;
        }
        self.slots = slots;
    }

    #[inline]
    fn grow_if_needed(&mut self) {
        if self.slots.is_empty() || (self.entries.len() + 1) * 3 > self.slots.len() * 2 {
            let new_cap = (self.slots.len() * 2).max(16);
            self.rehash(new_cap);
        }
    }

    #[inline]
    fn get(&self, key: &str) -> Option<T> {
        if self.slots.is_empty() {
            return None;
        }
        let key_bytes = key.as_bytes();
        let mask = self.slots.len() - 1;
        let mut idx = (fx_hash_bytes(key_bytes) as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == 0 {
                return None;
            }
            let (start, len, val) = self.entries[(slot - 1) as usize];
            if &self.arena[start as usize..(start + len) as usize] == key_bytes {
                return Some(val);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn insert(&mut self, key: &str, val: T) -> Option<T> {
        self.grow_if_needed();
        let key_bytes = key.as_bytes();
        let mask = self.slots.len() - 1;
        let mut idx = (fx_hash_bytes(key_bytes) as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == 0 {
                let start = u32::try_from(self.arena.len()).ok()?;
                let len = u32::try_from(key_bytes.len()).ok()?;
                self.arena.extend_from_slice(key_bytes);
                let entry_idx = self.entries.len();
                self.entries.push((start, len, val));
                self.slots[idx] = (entry_idx + 1) as u32;
                return None;
            }
            let entry_idx = (slot - 1) as usize;
            let (start, len, prev_val) = self.entries[entry_idx];
            if &self.arena[start as usize..(start + len) as usize] == key_bytes {
                self.entries[entry_idx].2 = val;
                return Some(prev_val);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries.iter().filter_map(|&(start, len, _)| {
            std::str::from_utf8(&self.arena[start as usize..(start + len) as usize]).ok()
        })
    }

    fn values(&self) -> impl Iterator<Item = T> + '_ {
        self.entries.iter().map(|&(_, _, val)| val)
    }

    fn sorted_entries(&self) -> Vec<(&[u8], T)> {
        let mut out: Vec<(&[u8], T)> = self
            .entries
            .iter()
            .map(|&(start, len, val)| (&self.arena[start as usize..(start + len) as usize], val))
            .collect();
        out.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        out
    }
}

impl<'de, T: Copy + Deserialize<'de>> Deserialize<'de> for CompactIdMap<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor<T>(PhantomData<T>);
        impl<'de, T: Copy + Deserialize<'de>> de::Visitor<'de> for MapVisitor<T> {
            type Value = CompactIdMap<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of registry keys to numeric IDs")
            }
            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut map = CompactIdMap::with_capacity(access.size_hint().unwrap_or(0), 40);
                while let Some((key, val)) = access.next_entry::<String, T>()? {
                    map.insert(&key, val);
                }
                Ok(map)
            }
        }
        deserializer.deserialize_map(MapVisitor(PhantomData))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdMap {
    blocks: CompactIdMap<u16>,
    states: CompactIdMap<u32>,
    items: CompactIdMap<u16>,
    #[serde(default)]
    fluids: CompactIdMap<u16>,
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
                    let dec = flate2::read::ZlibDecoder::new(payload);
                    let mut reader = BufReader::with_capacity(64 * 1024, dec);
                    let loaded = decode_id_map_reader(&mut reader)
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

impl SavedIds {
    /// Every saved block, item and fluid name, so a caller can check each still has a provider.
    pub fn names(&self) -> impl Iterator<Item = &str> + '_ {
        let ids = &self.0;
        ids.blocks
            .keys()
            .chain(ids.items.keys())
            .chain(ids.fluids.keys())
    }
}

impl IdMap {
    fn len(&self) -> usize {
        self.blocks.len() + self.states.len() + self.items.len() + self.fluids.len()
    }
}

const MAX_COMPACT_MAP_ENTRIES: usize = 4_000_000;
const MAX_COMPACT_MAP_INITIAL_CAP: usize = 512_000;

fn read_u16_le(reader: &mut impl Read) -> Option<u16> {
    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf).ok()?;
    Some(u16::from_le_bytes(buf))
}

fn read_u32_le(reader: &mut impl Read) -> Option<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf).ok()?;
    Some(u32::from_le_bytes(buf))
}

fn decode_compact_map_reader<T: Copy, R: Read>(
    reader: &mut R,
    avg_key_len: usize,
    tail_buf: &mut Vec<u8>,
    read_val: impl Fn(&mut R) -> Option<T>,
) -> Option<CompactIdMap<T>> {
    let count = read_u32_le(reader)? as usize;
    if count > MAX_COMPACT_MAP_ENTRIES {
        return None;
    }
    // Cap initial preallocation so a corrupt count header cannot OOM before EOF fails `read_exact`.
    let initial_cap = count.min(MAX_COMPACT_MAP_INITIAL_CAP);
    let mut map = CompactIdMap::with_capacity(initial_cap, avg_key_len);
    let mut prev_start = 0usize;
    let mut prev_len = 0usize;
    for _ in 0..count {
        let prefix = usize::from(read_u16_le(reader)?);
        let suffix = usize::from(read_u16_le(reader)?);
        if prefix > prev_len
            || (prefix < prev_len && (map.arena[prev_start + prefix] & 0xC0) == 0x80)
        {
            return None;
        }
        tail_buf.resize(suffix, 0);
        reader.read_exact(tail_buf).ok()?;
        let tail = std::str::from_utf8(tail_buf).ok()?;
        let val = read_val(reader)?;
        let start = map.arena.len();
        let total_len = prefix + suffix;
        if start
            .checked_add(total_len)
            .is_none_or(|end| end > u32::MAX as usize)
        {
            return None;
        }
        map.grow_if_needed();
        map.arena
            .extend_from_within(prev_start..prev_start + prefix);
        map.arena.extend_from_slice(tail.as_bytes());
        let mask = map.slots.len() - 1;
        let key_bytes = &map.arena[start..start + total_len];
        let mut idx = (fx_hash_bytes(key_bytes) as usize) & mask;
        loop {
            let slot = map.slots[idx];
            if slot == 0 {
                let entry_idx = map.entries.len();
                map.entries.push((start as u32, total_len as u32, val));
                map.slots[idx] = (entry_idx + 1) as u32;
                prev_start = start;
                prev_len = total_len;
                break;
            }
            let entry_idx = (slot - 1) as usize;
            let (e_start, e_len, _) = map.entries[entry_idx];
            if &map.arena[e_start as usize..(e_start + e_len) as usize] == key_bytes {
                map.entries[entry_idx].2 = val;
                map.arena.truncate(start);
                prev_start = e_start as usize;
                prev_len = e_len as usize;
                break;
            }
            idx = (idx + 1) & mask;
        }
    }
    Some(map)
}

fn decode_id_map_reader<R: Read>(reader: &mut R) -> Option<IdMap> {
    let mut tail_buf = Vec::with_capacity(256);
    let blocks = decode_compact_map_reader(reader, 32, &mut tail_buf, read_u16_le)?;
    let states = decode_compact_map_reader(reader, 56, &mut tail_buf, read_u32_le)?;
    let items = decode_compact_map_reader(reader, 32, &mut tail_buf, read_u16_le)?;
    let fluids = decode_compact_map_reader(reader, 32, &mut tail_buf, read_u16_le)?;
    let mut trailing = [0u8; 1];
    (reader.read(&mut trailing).ok()? == 0).then_some(IdMap {
        blocks,
        states,
        items,
        fluids,
    })
}

#[cfg(test)]
fn decode_id_map_binary(raw: &[u8]) -> Option<IdMap> {
    let mut cursor = io::Cursor::new(raw);
    decode_id_map_reader(&mut cursor)
}

#[inline]
fn shared_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let limit = a.len().min(b.len()).min(usize::from(u16::MAX));
    let mut n = a[..limit]
        .iter()
        .zip(&b[..limit])
        .take_while(|(x, y)| x == y)
        .count();
    while n > 0 && n < a.len() && (a[n] & 0xC0) == 0x80 {
        n -= 1;
    }
    n
}

fn write_compact_map<T: Copy>(
    out: &mut impl Write,
    map: &CompactIdMap<T>,
    write_val: impl Fn(&mut Vec<u8>, T),
) -> io::Result<()> {
    let entries = map.sorted_entries();
    let mut chunk = Vec::with_capacity(64 * 1024);
    chunk.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    let mut prev: &[u8] = &[];
    for (k, v) in entries {
        let prefix = shared_prefix_len(prev, k);
        let tail = &k[prefix..];
        chunk.extend_from_slice(&(prefix as u16).to_le_bytes());
        chunk.extend_from_slice(&(tail.len() as u16).to_le_bytes());
        chunk.extend_from_slice(tail);
        write_val(&mut chunk, v);
        prev = k;
        if chunk.len() >= 60 * 1024 {
            out.write_all(&chunk)?;
            chunk.clear();
        }
    }
    if !chunk.is_empty() {
        out.write_all(&chunk)?;
    }
    Ok(())
}

fn write_id_map_compact(w: &mut impl Write, ids: &IdMap) -> io::Result<()> {
    w.write_all(&REGISTRY_COMPACT_MAGIC)?;
    let mut enc = flate2::write::ZlibEncoder::new(w, flate2::Compression::fast());
    write_compact_map(&mut enc, &ids.blocks, |out, v| {
        out.extend_from_slice(&v.to_le_bytes());
    })?;
    write_compact_map(&mut enc, &ids.states, |out, v| {
        out.extend_from_slice(&v.to_le_bytes());
    })?;
    write_compact_map(&mut enc, &ids.items, |out, v| {
        out.extend_from_slice(&v.to_le_bytes());
    })?;
    write_compact_map(&mut enc, &ids.fluids, |out, v| {
        out.extend_from_slice(&v.to_le_bytes());
    })?;
    enc.finish()?;
    Ok(())
}

#[inline]
fn hash_boxes(boxes: &[BoundingBox]) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write_usize(boxes.len());
    for b in boxes {
        hasher.write_u64(b.min.x.to_bits());
        hasher.write_u64(b.min.y.to_bits());
        hasher.write_u64(b.min.z.to_bits());
        hasher.write_u64(b.max.x.to_bits());
        hasher.write_u64(b.max.y.to_bits());
        hasher.write_u64(b.max.z.to_bits());
    }
    hasher.finish()
}

#[inline]
fn boxes_bits_eq(a: &[BoundingBox], b: &[BoundingBox]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.min.x.to_bits() == y.min.x.to_bits()
                && x.min.y.to_bits() == y.min.y.to_bits()
                && x.min.z.to_bits() == y.min.z.to_bits()
                && x.max.x.to_bits() == y.max.x.to_bits()
                && x.max.y.to_bits() == y.max.y.to_bits()
                && x.max.z.to_bits() == y.max.z.to_bits()
        })
}

fn format_properties_json(props: &BTreeMap<String, String>) -> io::Result<String> {
    if props.is_empty() {
        return Ok("{}".to_owned());
    }
    let simple = props.iter().all(|(k, v)| {
        k.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\')
            && v.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\')
    });
    if !simple {
        return serde_json::to_string(props).map_err(io::Error::other);
    }
    let cap = 2 + props
        .iter()
        .map(|(k, v)| k.len() + v.len() + 6)
        .sum::<usize>();
    let mut out = String::with_capacity(cap);
    out.push('{');
    for (idx, (k, v)) in props.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(k);
        out.push_str("\":\"");
        out.push_str(v);
        out.push('"');
    }
    out.push('}');
    Ok(out)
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
        saved_ids: SavedIds,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
        fluid_definitions: &[FluidDefinition],
        comparator_output: impl Fn(&str, usize) -> Option<u8>,
        physics: impl Fn(&str) -> Option<BlockPhysics>,
    ) -> io::Result<Self> {
        Self::from_saved_ids(
            Some(path),
            saved_ids,
            definitions,
            item_definitions,
            fluid_definitions,
            comparator_output,
            physics,
        )
    }

    /// Build a registry from saved ids. With no output path, reject new ids so an
    /// offline converter cannot write chunks that depend on unpersisted assignments.
    pub fn from_saved_ids(
        path: Option<&Path>,
        SavedIds(mut ids): SavedIds,
        definitions: &[BlockDefinition],
        item_definitions: &[ItemDefinition],
        fluid_definitions: &[FluidDefinition],
        comparator_output: impl Fn(&str, usize) -> Option<u8>,
        physics: impl Fn(&str) -> Option<BlockPhysics>,
    ) -> io::Result<Self> {
        let saved_ids = ids.len();
        let state_count: usize = definitions.iter().map(|block| block.states.len()).sum();
        let live_item_cap = definitions.len() + item_definitions.len();
        if ids.blocks.is_empty() && !definitions.is_empty() {
            ids.blocks.reserve(definitions.len(), 32);
        }
        if ids.states.is_empty() && state_count > 0 {
            ids.states.reserve(state_count, 56);
        }
        if ids.items.is_empty() && live_item_cap > 0 {
            ids.items.reserve(live_item_cap, 32);
        }
        let mut registry = Self {
            blocks: FxHashMap::with_capacity_and_hasher(definitions.len(), Default::default()),
            names: FxHashMap::with_capacity_and_hasher(definitions.len(), Default::default()),
            block_metas: Vec::with_capacity(definitions.len()),
            block_meta_indices: FxHashMap::with_capacity_and_hasher(
                definitions.len(),
                Default::default(),
            ),
            items: FxHashMap::with_capacity_and_hasher(live_item_cap, Default::default()),
            item_names: FxHashMap::with_capacity_and_hasher(live_item_cap, Default::default()),
            state_slots: Vec::with_capacity(state_count),
            states: Vec::with_capacity(state_count),
            ..Self::default()
        };
        let mut property_sets = FxHashMap::<&BTreeMap<String, String>, (Arc<str>, u32)>::default();
        let mut known_properties =
            FxHashMap::<*const BTreeMap<String, String>, (Arc<str>, u32)>::default();
        let mut prop_str_table = FxHashMap::<(u64, u32), Vec<u32>>::default();
        let mut state_key = String::with_capacity(128);
        let mut state_numbers = FxHashSet::<u32>::default();
        let mut outputs = Vec::<Option<u8>>::new();
        let mut state_props = Vec::<u32>::new();
        let scaff_first = Block::SCAFFOLDING.states[0].id;
        let scaff_last = Block::SCAFFOLDING.states[Block::SCAFFOLDING.states.len() - 1].id;
        let mut block_ids = IdAllocator::new(&mut ids.blocks, BlockId::COUNT)?;
        let mut state_ids = IdAllocator::new(&mut ids.states, u32::from(BlockStateId::COUNT))?;
        let mut item_ids = IdAllocator::new(&mut ids.items, Item::VANILLA_COUNT)?;
        let mut live_items = FxHashMap::with_capacity_and_hasher(live_item_cap, Default::default());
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

        let mut text_arena =
            String::with_capacity(definitions.len() * 72 + item_definitions.len() * 48);
        let push_text = |arena: &mut String, s: &str| -> (usize, usize) {
            let start = arena.len();
            arena.push_str(s);
            (start, arena.len())
        };
        let mut all_states = Vec::<BlockState>::with_capacity(state_count);

        enum PendingEntity {
            None,
            Static(&'static str),
            Arena(usize, usize),
        }

        struct PendingBlock<'a> {
            def: &'a BlockDefinition,
            block_id: u16,
            item_id: u16,
            name_span: (usize, usize),
            loot_span: Option<(usize, usize)>,
            state_range: (usize, usize),
            override_physics: Option<BlockPhysics>,
            block_entity_type: u16,
            entity: PendingEntity,
            lazy_entity: bool,
            pane: bool,
            item_display_span: Option<(usize, usize)>,
        }

        struct PendingStandaloneItem<'a> {
            def: &'a ItemDefinition,
            item_id: u16,
            name_span: (usize, usize),
            display_span: (usize, usize),
        }

        let mut seen_blocks =
            FxHashSet::<&str>::with_capacity_and_hasher(definitions.len(), Default::default());
        let mut entity_spans = FxHashMap::<&str, (usize, usize)>::default();
        let mut pending_blocks = Vec::<PendingBlock<'_>>::with_capacity(definitions.len());

        for def in definitions {
            let override_physics = physics(&def.name);
            if override_physics.is_some_and(|p| !p.valid()) {
                return Err(invalid("invalid custom block physics"));
            }
            if !custom_name(&def.name)
                || !seen_blocks.insert(def.name.as_str())
                || def.states.is_empty()
                || def.item_carrier.id >= Item::VANILLA_COUNT
                || def.item_carrier == &Item::AIR
            {
                return Err(invalid("invalid custom block definition"));
            }
            let block_idx = u16::try_from(pending_blocks.len())
                .map_err(|_| invalid("too many custom blocks"))?;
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
                PendingEntity::Static(name)
            } else if let Some(name) = &def.entity {
                if !custom_name(name) {
                    return Err(invalid("invalid custom block entity name"));
                }
                let span = *entity_spans
                    .entry(name.as_str())
                    .or_insert_with(|| push_text(&mut text_arena, name));
                PendingEntity::Arena(span.0, span.1)
            } else {
                PendingEntity::None
            };
            let has_entity = !matches!(entity, PendingEntity::None);
            // 26.4 keeps the block entity type on the block, not on each state.
            let block_entity_type = if let Some((_, template)) = native {
                if def.states.iter().any(|state| {
                    state.physical.id.to_block().block_entity_type != template.block_entity_type
                }) {
                    return Err(invalid("native entity does not match the physical state"));
                }
                template.block_entity_type
            } else if has_entity {
                CUSTOM_ENTITY_TYPE
            } else {
                u16::MAX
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
            let state_start = all_states.len();
            let multi_state = def.states.len() > 1;
            if multi_state {
                state_numbers.clear();
            }
            outputs.clear();
            outputs.extend((0..def.states.len()).map(|index| comparator_output(&def.name, index)));
            state_props.clear();
            state_props.reserve(def.states.len());
            state_key.clear();
            state_key.push_str(&def.name);
            let name_len = state_key.len();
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
                let (suffix, prop_idx) = match known_properties
                    .entry(Arc::as_ptr(&state.properties))
                {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let val = if let Some(&(ref suffix, prop_idx)) =
                            property_sets.get(state.properties.as_ref())
                        {
                            (Arc::clone(suffix), prop_idx)
                        } else {
                            let suffix: Arc<str> =
                                Arc::from(format_properties_json(&state.properties)?);
                            let prop_idx = registry
                                .property_store
                                .intern_map(&mut prop_str_table, &state.properties);
                            property_sets
                                .insert(state.properties.as_ref(), (Arc::clone(&suffix), prop_idx));
                            (suffix, prop_idx)
                        };
                        entry.insert(val)
                    }
                };
                state_props.push(*prop_idx);
                state_key.truncate(name_len);
                state_key.push_str(suffix);
                let raw = state_ids.reserve(&state_key)?;
                if multi_state && !state_numbers.insert(raw) {
                    return Err(invalid("duplicate custom block state"));
                }
                let mut physical = state.physical.clone();
                if let Some(material) = &def.material {
                    physical.copy_material(material.template.default_state);
                }
                if let Some(p) = override_physics {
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
                all_states.push(physical);
            }
            let state_end = all_states.len();
            if state_start == state_end {
                return Err(invalid("missing default block state"));
            }
            let name_span = push_text(&mut text_arena, &def.name);
            let loot_span = def.name.split_once(':').map(|(namespace, path_part)| {
                let start = text_arena.len();
                text_arena.push_str(namespace);
                text_arena.push_str(":blocks/");
                text_arena.push_str(path_part);
                (start, text_arena.len())
            });
            let item_display_span = def
                .item_alias
                .is_none()
                .then(|| push_text(&mut text_arena, &def.display_name));
            let pane = def.states.len() == Block::GLASS_PANE.states.len()
                && def.states.iter().all(|state| {
                    pane_state_template(
                        state.physical.id,
                        &state.properties,
                        state.shape.is_empty(),
                    )
                });
            for (offset, (((state, definition), &comp_out), properties_idx)) in all_states
                [state_start..state_end]
                .iter()
                .zip(&def.states)
                .zip(&outputs)
                .zip(state_props.drain(..))
                .enumerate()
            {
                let state_offset = u16::try_from(offset)
                    .map_err(|_| invalid("too many states on custom block"))?;
                let physical_state = u16::try_from(definition.physical.id.as_u32())
                    .map_err(|_| invalid("custom block physical state must be vanilla"))?;
                let carrier = u16::try_from(definition.carrier.as_u32())
                    .map_err(|_| invalid("custom block carrier must be vanilla"))?;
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
                let shape_idx = registry.intern_shape_inner(&definition.shape, true)?;
                let mut flags = 0u32;
                if let Some(mask) = definition.face_support {
                    flags |= u32::from(mask) | FLAG_HAS_FACE_SUPPORT;
                }
                if let Some(strength) = comp_out {
                    flags |= (u32::from(strength) << FLAG_COMPARATOR_SHIFT) | FLAG_HAS_COMPARATOR;
                }
                if let Some(fill) = definition.water_fill {
                    flags |= FLAG_HAS_WATER_FILL | if fill { FLAG_WATER_FILL_VALUE } else { 0 };
                }
                if definition.physical.id >= scaff_first && definition.physical.id <= scaff_last {
                    flags |= FLAG_HAS_SCAFFOLDING;
                    registry.scaffolding.insert(
                        idx as u32,
                        ScaffoldingLikeProperties::from_state_id(definition.physical.id),
                    );
                }
                if let Some(conn) = definition.connections {
                    flags |= FLAG_HAS_CONNECTIONS;
                    registry.connections.insert(idx as u32, conn);
                }
                registry.states.push(CompactStateEntry {
                    block_idx,
                    state_offset,
                    physical_state,
                    carrier,
                    block_display_carrier: NONE_U16,
                    shape_idx,
                    outline_shape_idx: NONE_U16,
                    properties_idx,
                    flags,
                });
            }
            pending_blocks.push(PendingBlock {
                def,
                block_entity_type,
                block_id,
                item_id,
                name_span,
                loot_span,
                state_range: (state_start, state_end),
                override_physics,
                entity,
                lazy_entity: def.lazy_entity && has_entity && native.is_none(),
                pane,
                item_display_span,
            });
        }

        let mut seen_items =
            FxHashSet::<&str>::with_capacity_and_hasher(live_item_cap, Default::default());
        for pb in &pending_blocks {
            if pb.def.item_alias.is_none() {
                seen_items.insert(pb.def.name.as_str());
            }
        }
        let mut pending_items =
            Vec::<PendingStandaloneItem<'_>>::with_capacity(item_definitions.len());
        for def in item_definitions {
            if !custom_name(&def.name)
                || !seen_items.insert(def.name.as_str())
                || def.carrier.id >= Item::VANILLA_COUNT
                || def.carrier == &Item::AIR
            {
                return Err(invalid("invalid custom item definition"));
            }
            if def.removed_components.iter().any(|kind| {
                *kind == DataComponent::ItemModel
                    || def.components.iter().any(|(added, _)| added == kind)
                    || def.client_components.iter().any(|(added, _)| added == kind)
            }) {
                return Err(invalid("invalid custom item component removal"));
            }
            let item_id = live_items[def.name.as_str()];
            let name_span = push_text(&mut text_arena, &def.name);
            let display_span = push_text(&mut text_arena, &def.display_name);
            pending_items.push(PendingStandaloneItem {
                def,
                item_id,
                name_span,
                display_span,
            });
        }

        drop(property_sets);
        drop(known_properties);
        drop(prop_str_table);
        drop(state_key);
        drop(state_numbers);
        drop(outputs);
        drop(state_props);
        drop(seen_blocks);
        drop(seen_items);
        drop(live_items);
        let fluids_known = fluid_definitions.iter().all(|def| {
            ids.fluids.get(&def.source).is_some() && ids.fluids.get(&def.flowing).is_some()
        });
        let dropped_states = if ids.len() == saved_ids && fluids_known {
            let count = ids.states.len();
            ids.states = CompactIdMap::default();
            count
        } else {
            0
        };

        let leaked_text: &'static str = Box::leak(text_arena.into_boxed_str());
        let leaked_states: &'static [BlockState] = Box::leak(all_states.into_boxed_slice());
        for &(s, e) in entity_spans.values() {
            let stored = &leaked_text[s..e];
            registry.entity_names.insert(stored, stored);
        }
        drop(entity_spans);

        let mut all_blocks = Vec::<Block>::with_capacity(pending_blocks.len());
        for pb in &pending_blocks {
            let name = &leaked_text[pb.name_span.0..pb.name_span.1];
            let states = &leaked_states[pb.state_range.0..pb.state_range.1];
            let default_state = &states[0];
            let block_template = pb.def.material.as_ref().map_or_else(
                || pb.def.states[0].physical.id.to_block(),
                |material| material.template,
            );
            all_blocks.push(Block {
                id: BlockId::registered(pb.block_id),
                name,
                item_id: pb.item_id,
                default_state,
                states,
                property_slots: &[],
                hardness: pb.override_physics.map_or_else(
                    || {
                        pb.def
                            .material
                            .as_ref()
                            .and_then(|material| material.hardness)
                            .unwrap_or(block_template.hardness)
                    },
                    |p| p.hardness,
                ),
                block_entity_type: pb.block_entity_type,
                piston_behavior: pb
                    .def
                    .states
                    .first()
                    .and_then(|state| state.predicates.piston.clone())
                    .unwrap_or_else(|| block_template.piston_behavior.clone()),
                blast_resistance: pb
                    .override_physics
                    .map_or(block_template.blast_resistance, |p| p.blast_resistance),
                flammable: None,
                experience: pb.def.experience.clone(),
                loot_table: pb.loot_span.map(|(s, e)| &leaked_text[s..e]),
                map_color: pb
                    .def
                    .material
                    .as_ref()
                    .and_then(|material| material.map_color)
                    .unwrap_or(block_template.map_color),
                ..block_template.clone()
            });
        }
        let leaked_blocks: &'static [Block] = Box::leak(all_blocks.into_boxed_slice());

        let block_item_count = pending_blocks
            .iter()
            .filter(|pb| pb.item_display_span.is_some())
            .count();
        let mut all_items = Vec::<Item>::with_capacity(block_item_count + pending_items.len());
        let mut block_item_entries = Vec::with_capacity(block_item_count);
        for (idx, (pb, block)) in pending_blocks.iter().zip(leaked_blocks).enumerate() {
            let entity = match pb.entity {
                PendingEntity::None => None,
                PendingEntity::Static(s) => Some(s),
                PendingEntity::Arena(s, e) => Some(&leaked_text[s..e]),
            };
            registry.block_metas.push(BlockMeta {
                block,
                entity,
                sound_profile: None,
                lazy_entity: pb.lazy_entity,
                pane: pb.pane,
            });
            registry.block_meta_indices.insert(pb.block_id, idx as u16);
            registry.blocks.insert(pb.block_id, block);
            if let Some(material) = &pb.def.material {
                registry
                    .mining_materials
                    .insert(pb.block_id, material.template.id.as_u16());
            }
            if let Some(fire) = pb.def.fire {
                registry.fire.insert(block.id, fire);
            }
            registry.names.insert(block.name, block);
            if let Some((ds, de)) = pb.item_display_span {
                let defaults = leak_components(&pb.def.item_components);
                let (default_component_mask, components) =
                    merge_components(pb.def.item_carrier, defaults, &[]);
                let item_idx = all_items.len();
                all_items.push(Item {
                    id: pb.item_id,
                    default_component_mask,
                    registry_key: block.name,
                    crafting_remainder: None,
                    components,
                });
                block_item_entries.push((
                    item_idx,
                    pb.item_id,
                    pb.def.item_carrier,
                    defaults,
                    block,
                    &leaked_text[ds..de],
                ));
            }
        }

        let mut standalone_item_entries = Vec::with_capacity(pending_items.len());
        for pi in &pending_items {
            let defaults = leak_components(&pi.def.components);
            let (default_component_mask, components) =
                merge_components(pi.def.carrier, defaults, &pi.def.removed_components);
            let wire_defaults = if pi.def.client_components.is_empty() {
                defaults
            } else {
                &*Box::leak(
                    defaults
                        .iter()
                        .copied()
                        .filter(|(kind, _)| {
                            !pi.def
                                .client_components
                                .iter()
                                .any(|(client, _)| client == kind)
                        })
                        .chain(
                            pi.def
                                .client_components
                                .iter()
                                .map(|(kind, value)| (*kind, &*Box::leak(value.clone_dyn()))),
                        )
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                )
            };
            let name = &leaked_text[pi.name_span.0..pi.name_span.1];
            let item_idx = all_items.len();
            all_items.push(Item {
                id: pi.item_id,
                default_component_mask,
                registry_key: name,
                crafting_remainder: None,
                components,
            });
            let wire_removals: &'static [DataComponent] = if pi.def.removed_components.is_empty() {
                &[]
            } else {
                Box::leak(pi.def.removed_components.clone().into_boxed_slice())
            };
            standalone_item_entries.push((
                item_idx,
                pi.item_id,
                pi.def.carrier,
                wire_defaults,
                wire_removals,
                &leaked_text[pi.display_span.0..pi.display_span.1],
            ));
        }

        let leaked_items: &'static [Item] = Box::leak(all_items.into_boxed_slice());
        for (item_idx, item_id, carrier, wire_defaults, block, display_name) in block_item_entries {
            let item = &leaked_items[item_idx];
            registry.equippable_block_items |= item
                .components
                .iter()
                .any(|(kind, _)| *kind == DataComponent::Equippable);
            registry.item_names.insert(item.registry_key, item);
            registry.items.insert(
                item_id,
                ItemEntry {
                    item,
                    carrier,
                    wire_defaults,
                    wire_removals: &[],
                    block: Some(block),
                    display_name,
                },
            );
        }
        for (item_idx, item_id, carrier, wire_defaults, wire_removals, display_name) in
            standalone_item_entries
        {
            let item = &leaked_items[item_idx];
            registry.item_names.insert(item.registry_key, item);
            registry.items.insert(
                item_id,
                ItemEntry {
                    item,
                    carrier,
                    wire_defaults,
                    wire_removals,
                    block: None,
                    display_name,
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

        if ids.len() + dropped_states != saved_ids {
            let path = path.ok_or_else(|| {
                invalid("open the world with its pack before converting new registry ids")
            })?;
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

    fn intern_shape(&mut self, boxes: &[BoundingBox]) -> io::Result<u16> {
        self.intern_shape_inner(boxes, false)
    }

    fn intern_shape_inner(
        &mut self,
        boxes: &[BoundingBox],
        include_collision: bool,
    ) -> io::Result<u16> {
        if boxes.is_empty() {
            return Ok(0);
        }
        let hash = hash_boxes(boxes);
        if let Some(bucket) = self.shape_pool.get_mut(&hash)
            && let Some((existing_idx, counted)) = bucket
                .iter_mut()
                .find(|(idx, _)| boxes_bits_eq(&self.shapes[usize::from(*idx - 1)], boxes))
        {
            let idx = *existing_idx;
            if include_collision && !*counted {
                *counted = true;
                self.extend_collision_padding(shape_padding(boxes.iter()));
            }
            return Ok(idx);
        }
        let idx = u16::try_from(self.shapes.len() + 1)
            .ok()
            .filter(|&i| i != NONE_U16)
            .ok_or_else(|| invalid("too many unique custom block shapes"))?;
        self.shapes.push(boxes.into());
        self.shape_pool
            .entry(hash)
            .or_default()
            .push((idx, include_collision));
        if include_collision {
            self.extend_collision_padding(shape_padding(boxes.iter()));
        }
        Ok(idx)
    }

    #[inline]
    fn shape_slice(&self, idx: u16) -> &[BoundingBox] {
        if idx == 0 {
            &[]
        } else {
            &self.shapes[usize::from(idx - 1)]
        }
    }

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
        self.shape_pool.clear();
        self.shape_pool.shrink_to_fit();
        self.block_metas.shrink_to_fit();
        self.block_meta_indices.clear();
        self.block_meta_indices.shrink_to_fit();
        self.state_slots.shrink_to_fit();
        self.state_indices.shrink_to_fit();
        self.states.shrink_to_fit();
        self.shapes.shrink_to_fit();
        self.property_store.shrink_to_fit();
        self.scaffolding.shrink_to_fit();
        self.connections.shrink_to_fit();
        self.blocks.shrink_to_fit();
        self.names.shrink_to_fit();
        self.items.shrink_to_fit();
        self.item_names.shrink_to_fit();
        self.entity_names.shrink_to_fit();
        self.copper.shrink_to_fit();
        self.pots_by_item.shrink_to_fit();
        self.plants_by_pot.shrink_to_fit();
        self.state_map_colors.shrink_to_fit();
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
        if id >= base {
            let off = (id - base) as usize;
            if let Some(&slot) = self.state_slots.get(off) {
                return slot.checked_sub(1).map(|v| v as usize);
            }
        }
        self.state_indices.get(&id).copied()
    }

    #[must_use]
    pub fn state(&self, id: u32) -> Option<StateEntry<'_>> {
        let idx = self.state_index(id)?;
        let compact = *self.states.get(idx)?;
        let meta = self.block_metas[usize::from(compact.block_idx)];
        let flags = compact.flags;
        Some(StateEntry {
            state: &meta.block.states[usize::from(compact.state_offset)],
            physical_state: BlockStateId::registered(u32::from(compact.physical_state)),
            face_support: (flags & FLAG_HAS_FACE_SUPPORT != 0)
                .then_some((flags & FLAG_FACE_SUPPORT_MASK) as u8),
            sound_profile: meta.sound_profile,
            comparator_output: (flags & FLAG_HAS_COMPARATOR != 0)
                .then_some(((flags & FLAG_COMPARATOR_MASK) >> FLAG_COMPARATOR_SHIFT) as u8),
            water_fill: (flags & FLAG_HAS_WATER_FILL != 0)
                .then_some(flags & FLAG_WATER_FILL_VALUE != 0),
            connections: (flags & FLAG_HAS_CONNECTIONS != 0)
                .then(|| self.connections.get(&(idx as u32)).copied())
                .flatten(),
            block: meta.block,
            carrier: BlockStateId::registered(u32::from(compact.carrier)),
            block_display_carrier: (compact.block_display_carrier != NONE_U16)
                .then(|| BlockStateId::registered(u32::from(compact.block_display_carrier))),
            logical_model: flags & FLAG_LOGICAL_MODEL != 0,
            scaffolding: (flags & FLAG_HAS_SCAFFOLDING != 0)
                .then(|| self.scaffolding.get(&(idx as u32)).copied())
                .flatten(),
            pane: meta.pane,
            properties: self.property_store.get(compact.properties_idx),
            entity: meta.entity,
            lazy_entity: meta.lazy_entity,
            shape: self.shape_slice(compact.shape_idx),
            outline_shape: (compact.outline_shape_idx != NONE_U16)
                .then(|| self.shape_slice(compact.outline_shape_idx)),
        })
    }

    fn state_mut(&mut self, id: BlockStateId) -> Option<&mut CompactStateEntry> {
        let idx = self.state_index(id.as_u32())?;
        self.states.get_mut(idx)
    }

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
        let Some(&meta_idx) = self.block_meta_indices.get(&block.id.as_u16()) else {
            return Err(invalid("missing custom sound state"));
        };
        let meta = &mut self.block_metas[usize::from(meta_idx)];
        if meta.sound_profile.is_some() {
            return Err(invalid("invalid or duplicate native block sound profile"));
        }
        meta.sound_profile = Some(&*Box::leak(Box::new(profile)));
        Ok(())
    }

    pub fn set_outline_shape(
        &mut self,
        id: BlockStateId,
        outline: Vec<BoundingBox>,
    ) -> io::Result<()> {
        let interned = self.intern_shape(&outline)?;
        let entry = self
            .state_mut(id)
            .filter(|entry| entry.outline_shape_idx == NONE_U16)
            .ok_or_else(|| invalid("invalid or duplicate native shape state"))?;
        entry.outline_shape_idx = interned;
        Ok(())
    }

    pub fn set_logical_model(&mut self, id: BlockStateId) -> io::Result<()> {
        let entry = self
            .state_mut(id)
            .ok_or_else(|| invalid("missing logical model state"))?;
        entry.flags |= FLAG_LOGICAL_MODEL;
        Ok(())
    }

    /// Check a wire reservation before the registry is installed. The global
    /// vanilla projection is not available during native registration.
    #[must_use]
    pub fn is_reserved_client_carrier(&self, carrier: BlockStateId) -> bool {
        self.replacements.contains_key(&carrier)
    }

    /// The exact registered vanilla donor supplying this native block's
    /// mining defaults, also available before the registry is installed.
    #[must_use]
    pub fn mining_material_id(&self, id: BlockId) -> Option<u16> {
        self.mining_materials.get(&id.as_u16()).copied()
    }

    /// Mark a small, reviewed set of reserved native states whose authenticated
    /// logical identity is also needed for ordinary empty-hand client mining.
    /// This is frozen with the registry and does not change carrier geometry.
    pub fn set_client_empty_hand_mining_identities(
        &mut self,
        ids: &[BlockStateId],
    ) -> io::Result<()> {
        if ids.len() > 512
            || ids
                .windows(2)
                .any(|pair| pair[0].as_u32() >= pair[1].as_u32())
            || self
                .states
                .iter()
                .any(|state| state.flags & FLAG_CLIENT_EMPTY_HAND_MINING_IDENTITY != 0)
        {
            return Err(invalid("invalid or duplicate client mining identity set"));
        }
        for &id in ids {
            let entry = self
                .state(id.as_u32())
                .ok_or_else(|| invalid("unknown client mining identity state"))?;
            if id.is_vanilla()
                || !self.is_reserved_client_carrier(entry.carrier)
                || entry.state.tool_required()
                || !entry.block.hardness.is_finite()
                || entry.block.hardness <= 0.0
            {
                return Err(invalid("invalid client empty-hand mining identity state"));
            }
        }
        for &id in ids {
            let entry = self
                .state_mut(id)
                .ok_or_else(|| invalid("missing validated client mining identity state"))?;
            entry.flags |= FLAG_CLIENT_EMPTY_HAND_MINING_IDENTITY;
        }
        Ok(())
    }

    #[must_use]
    fn has_client_empty_hand_mining_identity(&self, id: BlockStateId) -> bool {
        self.state_index(id.as_u32())
            .and_then(|index| self.states.get(index))
            .is_some_and(|entry| entry.flags & FLAG_CLIENT_EMPTY_HAND_MINING_IDENTITY != 0)
    }

    #[must_use]
    pub fn fire(&self, id: BlockId) -> Option<BlockFire> {
        self.fire.get(&id).copied()
    }

    /// Override the filled-map color of a registered custom state.
    pub fn set_state_map_color(&mut self, state: BlockStateId, color: u8) -> io::Result<()> {
        // Map pixels store the shade in their low two bits.
        if color > u8::MAX >> 2 || self.state_index(state.as_u32()).is_none() {
            return Err(invalid("invalid custom state map color"));
        }
        if self.state_map_colors.contains_key(&state) {
            return Err(invalid("duplicate custom state map color"));
        }
        self.state_map_colors.insert(state, color);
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
            .filter(|block| !block.states.is_empty())
            .ok_or_else(|| invalid("flower pot must be a registered block with states"))?;
        if pot.states.len() > 1
            && !pot.states.iter().all(|state| {
                self.state(state.id.as_u32()).is_some_and(|entry| {
                    entry.physical_state.to_block() == &Block::POTTED_POPPY
                        && entry.entity.is_none()
                })
            })
        {
            return Err(invalid(
                "multi-state flower pot must share the native pot template",
            ));
        }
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
                    .is_some_and(|entry| entry.block_display_carrier == NONE_U16)
            })
            .ok_or_else(|| invalid("invalid or duplicate block display state"))?;
        Self::reserve_carrier(&mut self.replacements, carrier, replacement)?;
        self.states[idx].block_display_carrier = u16::try_from(carrier.as_u32())
            .map_err(|_| invalid("invalid custom block display carrier"))?;
        Ok(())
    }

    fn reserve_carrier(
        replacements: &mut FxHashMap<BlockStateId, BlockStateId>,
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
    ids: &'a mut CompactIdMap<T>,
    next: u64,
}

impl<'a, T> IdAllocator<'a, T>
where
    T: Copy + Ord + std::hash::Hash + Into<u64> + TryFrom<u64>,
{
    fn new(ids: &'a mut CompactIdMap<T>, first: T) -> io::Result<Self> {
        let first_u64 = first.into();
        let mut next = first_u64;
        for id in ids.values() {
            let v = id.into();
            if v < first_u64 || v == u64::from(u32::MAX) {
                return Err(invalid("invalid or duplicate saved registry id"));
            }
            next = next.max(v + 1);
        }
        let span = next - first_u64;
        if span <= 2_000_000 {
            let mut seen = vec![0u64; (span as usize).div_ceil(64)];
            for id in ids.values() {
                let off = (id.into() - first_u64) as usize;
                let word = &mut seen[off >> 6];
                let bit = 1u64 << (off & 63);
                if (*word & bit) != 0 {
                    return Err(invalid("invalid or duplicate saved registry id"));
                }
                *word |= bit;
            }
        } else {
            let mut used = FxHashSet::with_capacity_and_hasher(ids.len(), Default::default());
            for id in ids.values() {
                if !used.insert(id) {
                    return Err(invalid("invalid or duplicate saved registry id"));
                }
            }
        }
        Ok(Self { ids, next })
    }

    fn reserve(&mut self, name: &str) -> io::Result<T> {
        if let Some(id) = self.ids.get(name) {
            return Ok(id);
        }
        // The native ABI reserves u32::MAX for unloaded cells.
        if self.next >= u64::from(u32::MAX) {
            return Err(invalid("custom registry is full"));
        }
        let id = T::try_from(self.next).map_err(|_| invalid("custom registry is full"))?;
        self.ids.insert(name, id);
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

/// Number of contiguous custom block state slots starting at `BlockStateId::COUNT`.
#[must_use]
pub fn custom_state_slot_count() -> usize {
    CONTENT.get().map_or(0, |r| r.state_slots.len())
}

#[must_use]
pub fn state(id: u32) -> Option<StateEntry<'static>> {
    CONTENT.get()?.state(id)
}

/// Whether the frozen registry selected this exact native state for empty-hand
/// mining identity on the existing companion logical-state channel.
#[must_use]
pub fn client_empty_hand_mining_identity(id: BlockStateId) -> bool {
    !id.is_vanilla()
        && CONTENT
            .get()
            .is_some_and(|registry| registry.has_client_empty_hand_mining_identity(id))
}

/// Returns true when `id` is a custom block state whose `ContentBlockEntity` is materialized
/// lazily on first entity write or snapshot rather than eagerly on worldgen/placement.
#[must_use]
pub fn is_lazy_entity(id: BlockStateId) -> bool {
    !id.is_vanilla()
        && state(id.as_u32()).is_some_and(|entry| entry.lazy_entity && entry.entity.is_some())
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
    CONTENT.get()?.state_map_colors.get(&state).copied()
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
            .filter_map(|(k, v)| Property::from_str_pair(k, v))
            .collect()
    }
    fn from_props(props: &[Property], block: &Block) -> Self {
        Self::from_state_id(from_properties(block, props).to_state_id(block), block)
    }
}

#[cfg(test)]
mod physics_tests {
    use super::BlockPhysics;
    use crate::Block;

    #[test]
    fn a_fluid_can_use_the_silent_physics_of_water() {
        let water = BlockPhysics {
            hardness: Block::WATER.hardness,
            blast_resistance: Block::WATER.blast_resistance,
            tool_required: false,
            sound_type: Block::WATER.default_state.sound_type,
        };
        assert!(water.valid());
        assert!(
            !BlockPhysics {
                sound_type: u8::MAX - 1,
                ..water
            }
            .valid()
        );
    }
}

#[cfg(test)]
mod compact_registry_tests {
    use super::*;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn compact_id_map_round_trips_binary_and_utf8() {
        let mut map = IdMap::default();
        map.blocks.insert("mod:alpha", 2000);
        map.blocks.insert("mod:café_block", 2001);
        map.blocks.insert("mod:café_stairs", 2002);
        map.states.insert("mod:alpha{}", 30_000);
        map.states.insert("mod:alpha{\"facing\":\"north\"}", 30_001);
        map.states
            .insert("mod:café_block{\"variant\":\"é\"}", 30_002);
        map.items.insert("mod:item", 4000);
        map.fluids.insert("mod:oil", 50);

        let mut encoded = Vec::new();
        write_id_map_compact(&mut encoded, &map).unwrap();
        let payload = encoded.strip_prefix(&REGISTRY_COMPACT_MAGIC).unwrap();
        let mut dec = flate2::read::ZlibDecoder::new(payload);
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut raw).unwrap();
        let decoded = decode_id_map_binary(&raw).unwrap();

        assert_eq!(decoded.blocks.get("mod:alpha"), Some(2000));
        assert_eq!(decoded.blocks.get("mod:café_block"), Some(2001));
        assert_eq!(decoded.blocks.get("mod:café_stairs"), Some(2002));
        assert_eq!(decoded.states.get("mod:alpha{}"), Some(30_000));
        assert_eq!(
            decoded.states.get("mod:alpha{\"facing\":\"north\"}"),
            Some(30_001)
        );
        assert_eq!(
            decoded.states.get("mod:café_block{\"variant\":\"é\"}"),
            Some(30_002)
        );
        assert_eq!(decoded.items.get("mod:item"), Some(4000));
        assert_eq!(decoded.fluids.get("mod:oil"), Some(50));
        assert_eq!(decoded.len(), map.len());

        // Reject trailing bytes and truncated streams.
        let mut with_trailing = raw.clone();
        with_trailing.push(0);
        assert!(decode_id_map_binary(&with_trailing).is_none());
        assert!(decode_id_map_binary(&raw[..raw.len() - 1]).is_none());
    }

    #[test]
    fn compact_id_map_deserializes_legacy_json() {
        let json = r#"{"blocks":{"m:a":2000},"states":{"m:a{}":30000},"items":{"m:a":4000}}"#;
        let loaded: IdMap = serde_json::from_str(json).unwrap();
        assert_eq!(loaded.blocks.get("m:a"), Some(2000));
        assert_eq!(loaded.states.get("m:a{}"), Some(30_000));
        assert_eq!(loaded.items.get("m:a"), Some(4000));
        assert!(loaded.fluids.is_empty());
    }

    #[test]
    fn format_properties_json_matches_serde_json() {
        let empty = BTreeMap::new();
        assert_eq!(
            format_properties_json(&empty).unwrap(),
            serde_json::to_string(&empty).unwrap()
        );
        let mut simple = BTreeMap::new();
        simple.insert("facing".to_owned(), "north".to_owned());
        simple.insert("waterlogged".to_owned(), "false".to_owned());
        assert_eq!(
            format_properties_json(&simple).unwrap(),
            serde_json::to_string(&simple).unwrap()
        );
        let mut escaped = BTreeMap::new();
        escaped.insert("quote\"key".to_owned(), "back\\slash\nval".to_owned());
        assert_eq!(
            format_properties_json(&escaped).unwrap(),
            serde_json::to_string(&escaped).unwrap()
        );
    }

    #[test]
    fn intern_shape_deduplicates_empty_and_non_empty() {
        let mut reg = Registry::default();
        let e1 = reg.intern_shape(&[]).unwrap();
        let e2 = reg.intern_shape(&[]).unwrap();
        assert_eq!(e1, 0);
        assert_eq!(e1, e2);
        let b = [BoundingBox::new(
            Vector3::new(0.0, 0.0, 0.0),
            Vector3::new(1.0, 0.5, 1.0),
        )];
        let s1 = reg.intern_shape(&b).unwrap();
        let s2 = reg.intern_shape(&b).unwrap();
        assert_eq!(s1, 1);
        assert_eq!(s1, s2);
        assert_eq!(reg.shape_slice(s1).len(), 1);
    }

    #[test]
    fn property_store_round_trips_and_serializes_sorted() {
        let mut store = PropertyStore::default();
        let mut table = FxHashMap::default();
        let empty = BTreeMap::new();
        assert_eq!(store.intern_map(&mut table, &empty), 0);
        assert!(store.get(0).is_empty());
        assert_eq!(serde_json::to_string(&store.get(0)).unwrap(), "{}");

        let mut map = BTreeMap::new();
        map.insert("waterlogged".to_owned(), "false".to_owned());
        map.insert("facing".to_owned(), "north".to_owned());
        let idx = store.intern_map(&mut table, &map);
        let view = store.get(idx);
        assert_eq!(view.len(), 2);
        assert_eq!(view.get("facing"), Some("north"));
        assert_eq!(view.get("waterlogged"), Some("false"));
        assert_eq!(view.get("missing"), None);
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            r#"{"facing":"north","waterlogged":"false"}"#
        );
    }
}

#[cfg(test)]
#[path = "content_tests.rs"]
mod tests;
