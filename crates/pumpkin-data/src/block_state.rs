use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

use crate::block_properties::{COLLISION_SHAPES, NoteblockInstrument, SOUND_TYPES};
use crate::blocks::SuffocationPredicate;
use crate::sound::Sound;
use crate::tag::{self, Taggable};
use crate::{Block, BlockDirection, BlockId};

/// Represents a specific state of a block, including its properties and physical behaviors.
///
/// A single `Block` (like a Hopper) can have multiple `BlockState`s (e.g., pointing North,
/// South, or being powered). This struct is optimized for high-speed lookups during
/// physics and lighting calculations.
#[derive(Debug, Clone)]
pub struct BlockState {
    /// The global palette ID used for network serialization and chunk storage.
    pub id: BlockStateId,
    /// Bit-flags representing boolean or enum properties (e.g., `waterlogged`, `lit`, `facing`).
    pub state_flags: u16,
    /// Cached flags for each of the 6 sides to speed up ambient occlusion and face culling.
    pub side_flags: u8,
    /// The note block instrument produced when this block is placed underneath one.
    pub instrument: NoteblockInstrument,
    /// The light level emitted by this block, ranging from 0 to 15.
    pub luminance: u8,
    /// Defines how the block reacts to being pushed or pulled by a piston.
    pub piston_behavior: PistonBehavior,
    /// Overrides the base block hardness for this specific state if necessary.
    pub hardness: f32,
    /// Indices into a global voxel-shape registry for physical entity collisions.
    pub collision_shapes: &'static [u16],
    /// Indices into a global voxel-shape registry for the selection highlight box.
    pub outline_shapes: &'static [u16],
    /// How much light is subtracted as it passes through this block (0 for transparent, 15 for opaque).
    pub opacity: u8,
    /// Index into [`SOUND_TYPES`], see [`Self::get_sound_type`].
    pub sound_type: u8,
    /// The ID of the block entity associated with this state.
    /// Set to `u16::MAX` if the block does not hold NBT data.
    pub block_entity_type: u16,
}

/// Helper struct to ensure the validity of `BlockStateIds` parsed from external sources.
/// Every [`BlockStateId`] is guaranteed to correspond to a valid [`BlockState`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct BlockStateId(u32);

/// A validated runtime state whose identity fits in two bytes. This is a
/// storage representation, not a vanilla/client ID: low custom IDs are valid.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(transparent)]
pub struct CompactBlockStateId(u16);

impl CompactBlockStateId {
    pub const AIR: Self = Self(BlockStateId::AIR.as_u16());

    #[inline]
    #[must_use]
    pub const fn try_from_state(state: BlockStateId) -> Option<Self> {
        if state.as_u32() <= u16::MAX as u32 {
            Some(Self(state.as_u32() as u16))
        } else {
            None
        }
    }

    #[inline]
    #[must_use]
    pub const fn widen(self) -> BlockStateId {
        BlockStateId(self.0 as u32)
    }
}

/// Vanilla `SoundType`: the sounds a block makes when broken, stepped on, placed, hit or fallen on.
#[derive(Clone, Debug)]
pub struct SoundType {
    /// The vanilla `SoundType` constant name, e.g. `WOOD`.
    pub name: &'static str,
    pub volume: f32,
    pub pitch: f32,
    pub break_sound: Sound,
    pub step_sound: Sound,
    pub place_sound: Sound,
    pub hit_sound: Sound,
    pub fall_sound: Sound,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PistonBehavior {
    Normal,
    Destroy,
    Block,
    Ignore,
    PushOnly,
}

impl PartialEq<BlockStateId> for BlockState {
    fn eq(&self, other: &BlockStateId) -> bool {
        self.id == *other
    }
}

impl PartialEq<BlockState> for BlockStateId {
    fn eq(&self, other: &BlockState) -> bool {
        *self == other.id
    }
}

impl PartialEq for BlockState {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for BlockState {}

impl BlockState {
    /// Override individual native predicates without changing collision or other state flags.
    pub fn set_physics_predicates(
        &mut self,
        solid: Option<bool>,
        conductor: Option<bool>,
        solid_render: Option<bool>,
        can_occlude: Option<bool>,
    ) {
        for (flag, value) in [
            (IS_SOLID, solid),
            (IS_SOLID_BLOCK, conductor),
            (IS_SOLID_RENDER, solid_render),
            (CAN_OCCLUDE, can_occlude),
        ] {
            if let Some(enabled) = value {
                if enabled {
                    self.state_flags |= flag;
                } else {
                    self.state_flags &= !flag;
                }
            }
        }
    }

    pub(crate) const fn copy_material(&mut self, template: &Self) {
        self.instrument = template.instrument;
        self.hardness = template.hardness;
        self.sound_type = template.sound_type;
        self.state_flags =
            (self.state_flags & !TOOL_REQUIRED) | (template.state_flags & TOOL_REQUIRED);
    }

    /// Vanilla `BlockState.hasBlockEntity`.
    #[must_use]
    pub const fn has_block_entity(&self) -> bool {
        self.block_entity_type != u16::MAX
    }

    #[must_use]
    pub const fn is_air(&self) -> bool {
        self.state_flags & IS_AIR != 0
    }

    #[must_use]
    pub const fn burnable(&self) -> bool {
        self.state_flags & BURNABLE != 0
    }

    pub fn set_burnable(&mut self, burnable: bool) {
        if burnable {
            self.state_flags |= BURNABLE;
        } else {
            self.state_flags &= !BURNABLE;
        }
    }

    #[must_use]
    pub const fn tool_required(&self) -> bool {
        self.state_flags & TOOL_REQUIRED != 0
    }

    #[must_use]
    pub const fn sided_transparency(&self) -> bool {
        self.state_flags & SIDED_TRANSPARENCY != 0
    }

    #[must_use]
    pub const fn replaceable(&self) -> bool {
        self.state_flags & REPLACEABLE != 0
    }

    #[must_use]
    pub const fn is_liquid(&self) -> bool {
        self.state_flags & IS_LIQUID != 0
    }

    /// Returns the legacy value for whether a block is solid.
    #[must_use]
    pub const fn is_solid(&self) -> bool {
        self.state_flags & IS_SOLID != 0
    }

    #[must_use]
    pub const fn is_full_cube(&self) -> bool {
        self.state_flags & IS_FULL_CUBE != 0
    }

    /// Returns whether the block is solid.
    /// Solid blocks conduct redstone and block redstone wire.
    /// Non-solid blocks don't allow redstone wire on top to propagate their signal downwards in java.
    #[must_use]
    pub const fn is_solid_block(&self) -> bool {
        self.state_flags & IS_SOLID_BLOCK != 0
    }

    #[must_use]
    pub const fn has_random_ticks(&self) -> bool {
        self.state_flags & HAS_RANDOM_TICKS != 0
    }

    /// Returns whether this block state is a full opaque cube (`isSolidRender()` in Java).
    #[must_use]
    pub const fn is_solid_render(&self) -> bool {
        self.state_flags & IS_SOLID_RENDER != 0
    }

    /// Returns whether this block state can occlude other blocks (`canOcclude` in Java).
    #[must_use]
    pub const fn can_occlude(&self) -> bool {
        self.state_flags & CAN_OCCLUDE != 0
    }

    /// Returns whether this block produces an analog output signal for comparators (`hasAnalogOutputSignal()` in Java).
    #[must_use]
    pub const fn has_analog_output_signal(&self) -> bool {
        self.state_flags & HAS_ANALOG_OUTPUT_SIGNAL != 0
    }

    ///`isFaceSturdy()` in Java!
    #[must_use]
    pub const fn is_side_solid(&self, side: BlockDirection) -> bool {
        match side {
            BlockDirection::Down => self.side_flags & DOWN_SIDE_SOLID != 0,
            BlockDirection::Up => self.side_flags & UP_SIDE_SOLID != 0,
            BlockDirection::North => self.side_flags & NORTH_SIDE_SOLID != 0,
            BlockDirection::South => self.side_flags & SOUTH_SIDE_SOLID != 0,
            BlockDirection::West => self.side_flags & WEST_SIDE_SOLID != 0,
            BlockDirection::East => self.side_flags & EAST_SIDE_SOLID != 0,
        }
    }

    /// Checks if a face of this block provides center support (`isFaceSturdy(..., Direction, SupportType.CENTER)` in Java).
    /// Used for placing torches, levers, redstone components, lanterns, and wall fixtures.
    #[must_use]
    pub const fn is_center_solid(&self, side: BlockDirection) -> bool {
        if self.is_side_solid(side) {
            return true;
        }

        match side {
            BlockDirection::Down => self.side_flags & DOWN_CENTER_SOLID != 0,
            BlockDirection::Up => self.side_flags & UP_CENTER_SOLID != 0,
            _ => false,
        }
    }

    /// `isSuffocating()` in Java. Shulker boxes don't check whether their lid is open.
    #[must_use]
    pub fn is_suffocating(&self) -> bool {
        let block = self.id.to_block();
        match block.suffocation_predicate() {
            // Flag first: the tag check scans about 1000 IDs.
            SuffocationPredicate::Default => {
                self.is_full_cube() && block.has_tag(&tag::Block::MINECRAFT_CAUSES_SUFFOCATION)
            }
            SuffocationPredicate::Never => false,
            SuffocationPredicate::Always => true,
        }
    }

    #[must_use]
    pub const fn is_waterlogged(&self) -> bool {
        self.state_flags & IS_WATERLOGGED != 0
    }

    /// Produce a new state identical to `self` except the waterlogged property
    /// is set to `value`. If the block type does not support waterlogging or
    /// the state already had waterlogged set to `value`, `None` is returned.
    #[must_use]
    pub fn set_waterlogged(&self, value: bool) -> Option<&'static BlockState> {
        self.id
            .to_block()
            .set_waterlogged(self.id, value)
            .map(BlockStateId::to_state)
    }

    #[must_use]
    pub fn get_sound_type(&self) -> &'static SoundType {
        #[cfg(feature = "item")]
        if let Some(profile) = self.custom_sound_profile() {
            return profile;
        }
        &SOUND_TYPES[self.sound_type as usize]
    }

    #[cfg(feature = "item")]
    #[must_use]
    pub fn custom_sound_profile(&self) -> Option<&'static SoundType> {
        if self.id.is_vanilla() {
            return None;
        }
        crate::content::state(self.id.as_u32()).and_then(|entry| entry.sound_profile)
    }

    pub fn get_block_collision_shapes(&self) -> impl Iterator<Item = BoundingBox> + '_ {
        self.shapes(self.collision_shapes, false)
    }

    /// Returns block-local collision shapes with vanilla's coordinate-derived offset applied.
    pub fn get_block_collision_shapes_at(
        &self,
        pos: &BlockPos,
    ) -> impl Iterator<Item = BoundingBox> + '_ {
        let offset = Block::from_state_id(self.id).shape_offset_delta(pos);
        self.get_block_collision_shapes()
            .map(move |shape| shape.shift(offset))
    }

    fn shapes(&self, vanilla: &[u16], outline: bool) -> impl Iterator<Item = BoundingBox> {
        #[cfg(feature = "item")]
        let custom = (!self.id.is_vanilla())
            .then(|| crate::content::state(self.id.as_u32()))
            .flatten()
            .and_then(|entry| {
                if let Some(selection) = &entry.outline_shape {
                    Some(if outline {
                        selection.as_slice()
                    } else {
                        entry.shape.as_slice()
                    })
                } else {
                    (!entry.shape.is_empty()).then_some(entry.shape.as_slice())
                }
            });
        #[cfg(not(feature = "item"))]
        let custom: Option<&[BoundingBox]> = {
            let _ = outline;
            None
        };
        let vanilla = if custom.is_some() { &[] } else { vanilla };
        vanilla
            .iter()
            .map(|&id| COLLISION_SHAPES[id as usize])
            .chain(custom.unwrap_or_default().iter().copied())
    }

    pub fn get_block_outline_shapes(&self) -> impl Iterator<Item = BoundingBox> + '_ {
        let base_shapes = self.shapes(self.outline_shapes, true);

        let water_shape = self
            .is_waterlogged()
            .then(|| BoundingBox::new(Vector3::new(0.0, 0.0, 0.0), Vector3::new(1.0, 0.875, 1.0)));

        base_shapes.chain(water_shape)
    }

    /// Returns block-local outline shapes with vanilla's coordinate-derived offset applied.
    pub fn get_block_outline_shapes_at(
        &self,
        pos: &BlockPos,
    ) -> impl Iterator<Item = BoundingBox> + '_ {
        let base_shapes = self.get_block_selection_shapes_at(pos);

        let water_shape = self
            .is_waterlogged()
            .then(|| BoundingBox::new(Vector3::new(0.0, 0.0, 0.0), Vector3::new(1.0, 0.875, 1.0)));

        base_shapes.chain(water_shape)
    }

    /// The block's outline alone (vanilla ClipContext.Block.OUTLINE), without fluid shapes.
    pub fn get_block_selection_shapes_at(
        &self,
        pos: &BlockPos,
    ) -> impl Iterator<Item = BoundingBox> + '_ {
        let offset = Block::from_state_id(self.id).shape_offset_delta(pos);
        self.get_block_selection_shapes()
            .map(move |shape| shape.shift(offset))
    }

    /// Block-local outline without fluid or position-dependent visual offsets.
    pub fn get_block_selection_shapes(&self) -> impl Iterator<Item = BoundingBox> + '_ {
        self.shapes(self.outline_shapes, true)
    }

    #[must_use]
    pub fn rotate(&self, rotation: crate::block_rotation::Rotation) -> &'static Self {
        Block::from_state_id(self.id).rotate(self.id, rotation)
    }

    #[must_use]
    pub fn mirror(&self, mirror: crate::block_rotation::Mirror) -> &'static Self {
        Block::from_state_id(self.id).mirror(self.id, mirror)
    }
}

impl BlockStateId {
    // depends on generated impl:
    // pub(crate) const STATE_COUNT: u16;

    /// The total count of all registered block states.
    pub const COUNT: u16 = Self::STATE_COUNT;

    // An id outside the vanilla range must be present in the frozen content registry.

    #[inline]
    #[must_use]
    pub const fn new(inner: u16) -> Option<Self> {
        if inner < Self::STATE_COUNT {
            Some(Self(inner as u32))
        } else {
            None
        }
    }

    #[inline]
    #[must_use]
    pub fn from_runtime_id(inner: u32) -> Option<Self> {
        if inner < u32::from(Self::STATE_COUNT) {
            return Some(Self(inner));
        }
        #[cfg(feature = "item")]
        if crate::content::state(inner).is_some() {
            return Some(Self(inner));
        }
        None
    }

    /// # Safety
    /// `inner < STATE_COUNT`.
    #[inline]
    #[must_use]
    pub(crate) const unsafe fn new_unchecked(inner: u16) -> Self {
        Self(inner as u32)
    }

    #[inline]
    #[must_use]
    pub const fn new_or_air(inner: u16) -> Self {
        if inner < Self::STATE_COUNT {
            Self(inner as u32)
        } else {
            Self::AIR
        }
    }

    #[must_use]
    pub fn runtime_or_air(inner: u32) -> Self {
        Self::from_runtime_id(inner).unwrap_or(Self::AIR)
    }

    pub(crate) const fn registered(inner: u32) -> Self {
        Self(inner)
    }

    /// State id sent to a client using vanilla registries.
    #[inline]
    #[must_use]
    pub fn vanilla_view(self) -> Self {
        #[cfg(feature = "item")]
        {
            if !self.is_vanilla() {
                return crate::content::state(self.0).map_or(Self::AIR, |entry| entry.carrier);
            }
            crate::content::replace_carrier(self)
        }
        #[cfg(not(feature = "item"))]
        self
    }

    /// Presentation of a stock block display, independent of its placed block's collision.
    #[must_use]
    pub fn block_display_view(self) -> Self {
        #[cfg(feature = "item")]
        if !self.is_vanilla() {
            return crate::content::state(self.0).map_or(Self::AIR, |entry| {
                entry.block_display_carrier.unwrap_or(entry.carrier)
            });
        }
        self.vanilla_view()
    }

    #[inline(always)]
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    #[inline(always)]
    #[must_use]
    pub const fn is_vanilla(self) -> bool {
        self.0 < Self::COUNT as u32
    }

    /// Narrow only at a legacy 16-bit boundary; never truncate a runtime ID.
    #[inline]
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        assert!(
            self.0 <= u16::MAX as u32,
            "runtime state exceeds legacy ID width"
        );
        self.0 as u16
    }

    /// Project states outside the legacy WIT ID space to their vanilla carrier.
    #[must_use]
    pub fn legacy_id(self) -> u16 {
        u16::try_from(self.0).unwrap_or_else(|_| self.vanilla_view().as_u16())
    }

    #[inline]
    #[must_use]
    pub fn to_state(self) -> &'static BlockState {
        BlockState::from_id(self)
    }

    #[inline]
    #[must_use]
    pub fn to_block_id(self) -> BlockId {
        BlockId::from_state_id(self)
    }

    #[inline]
    #[must_use]
    pub fn to_block(self) -> &'static Block {
        Block::from_state_id(self)
    }

    #[inline]
    #[must_use]
    pub fn is_solid_render(self) -> bool {
        self.to_state().is_solid_render()
    }

    #[inline]
    #[must_use]
    pub fn can_occlude(self) -> bool {
        self.to_state().can_occlude()
    }

    #[inline]
    #[must_use]
    pub fn has_analog_output_signal(self) -> bool {
        self.to_state().has_analog_output_signal()
    }

    #[inline]
    #[must_use]
    pub fn is_waterlogged(self) -> bool {
        self.to_state().is_waterlogged()
    }

    #[inline]
    #[must_use]
    pub fn is_side_solid(self, side: BlockDirection) -> bool {
        self.to_state().is_side_solid(side)
    }

    #[inline]
    #[must_use]
    pub fn is_center_solid(self, side: BlockDirection) -> bool {
        self.to_state().is_center_solid(side)
    }

    #[inline]
    #[must_use]
    pub fn rotate(self, rotation: crate::block_rotation::Rotation) -> &'static BlockState {
        Block::from_state_id(self).rotate(self, rotation)
    }

    #[inline]
    #[must_use]
    pub fn mirror(self, mirror: crate::block_rotation::Mirror) -> &'static BlockState {
        Block::from_state_id(self).mirror(self, mirror)
    }
}

impl Default for BlockStateId {
    #[inline]
    fn default() -> Self {
        Self::AIR
    }
}

impl std::fmt::Display for BlockStateId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "BlockStateId({} = \"{}\")",
            self.0,
            Block::from_state_id(*self).name
        )
    }
}

//This is the Layout of state_props in the right order
// state_flags
const IS_AIR: u16 = 1 << 0;
const BURNABLE: u16 = 1 << 1;
const TOOL_REQUIRED: u16 = 1 << 2;
const SIDED_TRANSPARENCY: u16 = 1 << 3;
const REPLACEABLE: u16 = 1 << 4;
const IS_LIQUID: u16 = 1 << 5;
const IS_SOLID: u16 = 1 << 6;
const IS_FULL_CUBE: u16 = 1 << 7;
const IS_SOLID_BLOCK: u16 = 1 << 8;
const HAS_RANDOM_TICKS: u16 = 1 << 9;

impl BlockState {
    #[cfg(feature = "item")]
    pub(crate) fn set_tool_required(&mut self, enabled: bool) {
        if enabled {
            self.state_flags |= TOOL_REQUIRED;
        } else {
            self.state_flags &= !TOOL_REQUIRED;
        }
    }

    #[cfg(feature = "item")]
    pub(crate) fn set_random_ticks(&mut self, enabled: bool) {
        if enabled {
            self.state_flags |= HAS_RANDOM_TICKS;
        } else {
            self.state_flags &= !HAS_RANDOM_TICKS;
        }
    }
}

/// Includes runtime content states while preserving the generated vanilla lookup.
#[inline]
pub fn has_random_ticks(id: BlockStateId) -> bool {
    #[cfg(feature = "item")]
    if !id.is_vanilla() {
        return crate::content::state(id.as_u32())
            .is_some_and(|entry| entry.state.has_random_ticks());
    }
    crate::block_properties::has_random_ticks(id)
}
const IS_SOLID_RENDER: u16 = 1 << 10;
const CAN_OCCLUDE: u16 = 1 << 11;
pub(crate) const HAS_ANALOG_OUTPUT_SIGNAL: u16 = 1 << 12;
// codegen flag
const IS_WATERLOGGED: u16 = 1 << 13;

// side_flags
const DOWN_SIDE_SOLID: u8 = 1 << 0;
const UP_SIDE_SOLID: u8 = 1 << 1;
const NORTH_SIDE_SOLID: u8 = 1 << 2;
const SOUTH_SIDE_SOLID: u8 = 1 << 3;
const WEST_SIDE_SOLID: u8 = 1 << 4;
const EAST_SIDE_SOLID: u8 = 1 << 5;
const DOWN_CENTER_SOLID: u8 = 1 << 6;
const UP_CENTER_SOLID: u8 = 1 << 7;

#[cfg(test)]
mod tests {
    use super::{BlockState, BlockStateId, PistonBehavior};
    use crate::{Block, BlockId};
    use pumpkin_util::math::position::BlockPos;

    fn assert_close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1.0e-6, "{actual} != {expected}");
    }

    #[test]
    fn extracted_immovable_blocks_prevent_piston_movement() {
        assert_eq!(
            Block::LODESTONE.default_state.piston_behavior,
            PistonBehavior::Block
        );
        assert_eq!(
            Block::OBSIDIAN.default_state.piston_behavior,
            PistonBehavior::Block
        );
        assert_eq!(
            Block::STONE.default_state.piston_behavior,
            PistonBehavior::Normal
        );
    }

    #[test]
    fn waterlogged_flag_matches_properties() {
        for raw in 0..BlockStateId::STATE_COUNT {
            let id = BlockStateId::new(raw).unwrap();
            let by_props = Block::from_state_id(id)
                .properties(id)
                .is_some_and(|props| {
                    props
                        .to_props()
                        .contains(&crate::Property::Waterlogged(true))
                });
            assert_eq!(id.is_waterlogged(), by_props, "{id:?}");
        }
    }

    #[test]
    fn block_lookups_share_one_copy() {
        let stone = Block::from_id(BlockId::STONE);
        assert!(std::ptr::eq(
            stone,
            Block::from_name("minecraft:stone").unwrap()
        ));
        assert!(std::ptr::eq(
            stone,
            Block::from_item_id(stone.item_id).unwrap()
        ));
        let state = BlockState::from_id(stone.default_state.id);
        assert!(std::ptr::eq(state, stone.default_state));
        assert!(std::ptr::eq(state, &stone.states[0]));

        // default is `snowy=false`, the second state
        let grass = &Block::GRASS_BLOCK;
        assert!(std::ptr::eq(grass.default_state, &grass.states[1]));
    }

    #[test]
    fn property_slots_match_generated_properties() {
        for raw in 0..BlockStateId::STATE_COUNT {
            let id = BlockStateId::new(raw).unwrap();
            let block = Block::from_state_id(id);
            let decode = |id| {
                block
                    .properties(id)
                    .map(|props| props.to_props())
                    .unwrap_or_default()
            };
            let expected = decode(id);
            assert_eq!(
                block.property_values(id).collect::<Vec<_>>(),
                expected,
                "{id}"
            );
            assert_eq!(
                block.state_from_properties(&expected).map(|s| s.id),
                Some(id),
                "{id}"
            );
            for (slot, value) in block.property_slots.iter().zip(&expected) {
                assert_eq!(block.get_property(id, slot.key), Some(*value), "{id}");
                for &other in slot.values {
                    let changed = block.with_property(id, other).unwrap();
                    let mut props = expected.clone();
                    *props.iter_mut().find(|p| p.key() == slot.key).unwrap() = other;
                    assert_eq!(decode(changed), props, "{id} -> {other:?}");
                }
            }
        }
    }

    #[test]
    fn bamboo_collision_shape_uses_its_world_position() {
        let state = Block::BAMBOO.default_state;
        let origin_shape = state
            .get_block_collision_shapes_at(&BlockPos::new(0, 64, 0))
            .next()
            .unwrap();
        let shifted_shape = state
            .get_block_collision_shapes_at(&BlockPos::new(-18, 64, -7))
            .next()
            .unwrap();

        assert_close(origin_shape.min.x, 0.15625);
        assert_close(origin_shape.max.x, 0.34375);
        assert_close(shifted_shape.min.x, 0.65625);
        assert_close(shifted_shape.max.x, 0.84375);
        assert_close(shifted_shape.min.z, 0.65625);
        assert_close(shifted_shape.max.z, 0.84375);
    }
}
