use crate::BlockStateId;
use crate::tag::{RegistryKey, Taggable};
use pumpkin_util::resource_location::{FromResourceLocation, ResourceLocation, ToResourceLocation};
use std::hash::{Hash, Hasher};

#[rustfmt::skip]
#[path = "generated/fluid.rs"]
mod generated;

/// Spread tuning of a fluid, from `FlowingFluid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FluidFlow {
    /// `getTickDelay`.
    pub tick_delay: u8,
    /// `getDropOff`.
    pub drop_off: u8,
    /// `getSlopeFindDistance`: holes are found up to this + 1 blocks away.
    pub slope_find_distance: u8,
}

#[derive(Clone)]
pub struct FluidState {
    pub height: f32,
    pub level: i16,
    pub is_empty: bool,
    pub blast_resistance: f32,
    pub block_state_id: BlockStateId,
    pub is_still: bool,
    pub is_source: bool,
    pub falling: bool,
}

#[derive(Clone)]
pub struct Fluid {
    pub id: u16,
    pub name: &'static str,
    pub states: &'static [FluidState],
    pub default_state_index: u16,
    /// Levels without `FAST_LAVA`.
    pub flow: FluidFlow,
    /// Levels with `FAST_LAVA`.
    pub fast_lava_flow: FluidFlow,
}

impl Hash for Fluid {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialEq for Fluid {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Fluid {}

impl Fluid {
    #[must_use]
    pub fn from_registry_key(name: &str) -> Option<&'static Self> {
        match name.split_once(':') {
            Some(("minecraft", path)) => Self::vanilla_from_registry_key(path),
            None => Self::vanilla_from_registry_key(name),
            Some(_) => crate::content::fluid_by_name(name),
        }
    }

    #[must_use]
    pub fn from_id(id: u16) -> Option<&'static Self> {
        if id < Self::VANILLA_COUNT {
            Self::vanilla_from_id(id)
        } else {
            crate::content::fluid_by_id(id)
        }
    }

    #[must_use]
    pub fn family_id(id: u16) -> u16 {
        if id < Self::VANILLA_COUNT {
            Self::vanilla_family_id(id)
        } else {
            crate::content::fluid_family(id).map_or(id, |family| family.flowing.id)
        }
    }

    #[must_use]
    pub fn to_flowing(&'static self) -> &'static Self {
        if self.id < Self::VANILLA_COUNT {
            self.vanilla_to_flowing()
        } else {
            crate::content::fluid_family(self.id).map_or(self, |family| family.flowing)
        }
    }

    #[must_use]
    pub fn from_state_id(id: BlockStateId) -> Option<&'static Self> {
        if id.is_vanilla() {
            Self::vanilla_from_state_id(id)
        } else {
            crate::content::fluid_at_state(id).map(|(fluid, _)| fluid)
        }
    }

    /// Fast check for whether `id` is a randomly ticking fluid (lava / flowing lava).
    /// Avoids the `Fluid::EMPTY` match for air and the `family_id` lookup on vanilla states.
    #[inline]
    #[must_use]
    pub fn is_random_ticking_fluid(id: BlockStateId) -> bool {
        if id.is_vanilla() {
            matches!(
                Self::vanilla_from_state_id(id),
                Some(fluid) if fluid.id == Self::LAVA.id || fluid.id == Self::FLOWING_LAVA.id
            )
        } else {
            crate::content::fluid_at_state(id)
                .is_some_and(|(fluid, _)| Self::same_fluid_type(fluid.id, Self::LAVA.id))
        }
    }

    #[must_use]
    pub fn same_fluid_type(a: u16, b: u16) -> bool {
        a == b || Self::family_id(a) == Self::family_id(b)
    }

    #[must_use]
    pub fn matches_type(&self, other: &Self) -> bool {
        Self::same_fluid_type(self.id, other.id)
    }

    /// Spread tuning in a level with `fast_lava`.
    #[must_use]
    pub const fn flow_in(&self, fast_lava: bool) -> FluidFlow {
        if fast_lava {
            self.fast_lava_flow
        } else {
            self.flow
        }
    }

    /// Vanilla `BlockState.getFluidState().getType()`.
    #[must_use]
    #[inline]
    pub fn of_block_state(id: BlockStateId) -> &'static Self {
        // extractor IS_LIQUID: fluid state not empty
        if !id.to_state().is_liquid() {
            return &Self::EMPTY;
        }
        match Self::from_state_id(id) {
            Some(fluid) => fluid,
            // waterlogged, kelp, seagrass, bubble column
            None => &Self::WATER,
        }
    }

    /// Vanilla `BlockState.getFluidState()`.
    #[must_use]
    #[inline]
    pub fn fluid_state_of(id: BlockStateId) -> (&'static Self, FluidState) {
        if !id.is_vanilla()
            && let Some((fluid, state)) = crate::content::fluid_at_state(id)
        {
            return (fluid, state.clone());
        }
        let fluid = Self::of_block_state(id);
        let state = match FlowingFluidProperties::from_state_id(id, fluid) {
            // LiquidBlock.getFluidState: falling blocks hold amount 8
            Some(FlowingFluidProperties {
                falling: Falling::True,
                ..
            }) => &fluid.states[FALLING_ROW],
            Some(props) => &fluid.states[props.row()],
            None => fluid.default_state(),
        };
        (fluid, state.clone())
    }

    #[must_use]
    pub const fn default_state(&self) -> &FluidState {
        &self.states[self.default_state_index as usize]
    }

    /// `state_id` is a source state of this fluid.
    #[must_use]
    pub fn is_source(&self, state_id: BlockStateId) -> bool {
        self.states
            .iter()
            .any(|state| state.block_state_id == state_id && state.is_source)
    }
}

impl ToResourceLocation for &'static Fluid {
    fn to_resource_location(&self) -> ResourceLocation {
        if self.id < Fluid::VANILLA_COUNT {
            format!("minecraft:{}", self.name)
        } else {
            self.name.to_owned()
        }
    }
}

impl FromResourceLocation for &'static Fluid {
    fn from_resource_location(resource_location: &ResourceLocation) -> Option<Self> {
        Fluid::from_registry_key(resource_location)
    }
}

impl Taggable for Fluid {
    #[inline]
    fn tag_key() -> RegistryKey {
        RegistryKey::Fluid
    }

    #[inline]
    fn registry_key(&self) -> &str {
        self.name
    }

    #[inline]
    fn registry_id(&self) -> u16 {
        self.id
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Falling {
    True,
    False,
}

/// Fluid amount 1..=8.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Level {
    L1,
    L2,
    L3,
    L4,
    L5,
    L6,
    L7,
    L8,
}

impl Level {
    const ALL: [Self; 8] = [
        Self::L1,
        Self::L2,
        Self::L3,
        Self::L4,
        Self::L5,
        Self::L6,
        Self::L7,
        Self::L8,
    ];

    /// Amount - 1.
    #[must_use]
    pub const fn to_index(self) -> u16 {
        self as u16
    }

    /// `None` outside 1..=8.
    #[must_use]
    pub const fn from_amount(amount: i32) -> Option<Self> {
        if 1 <= amount && amount <= 8 {
            Some(Self::ALL[amount as usize - 1])
        } else {
            None
        }
    }
}

/// Amount and falling of a flowing fluid state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlowingFluidProperties {
    pub falling: Falling,
    pub level: Level,
}

/// Rows of a flowing fluid: 8 levels, falling and not.
const ROWS: usize = 16;
/// Falling, amount 8.
pub(crate) const FALLING_ROW: usize = Level::L8 as usize;

impl FlowingFluidProperties {
    // Eight falling rows followed by eight non-falling rows.
    const fn row(self) -> usize {
        self.level as usize + 8 * self.falling as usize
    }

    /// `None` if `id` is no flowing state of `fluid`.
    #[must_use]
    #[inline]
    pub fn from_state_id(id: BlockStateId, fluid: &Fluid) -> Option<Self> {
        if !id.is_vanilla() {
            let (other, state) = crate::content::fluid_at_state(id)?;
            return fluid.matches_type(other).then_some(Self {
                level: Level::from_amount(i32::from(state.level))?,
                falling: if state.falling {
                    Falling::True
                } else {
                    Falling::False
                },
            });
        }
        if fluid.id >= Fluid::VANILLA_COUNT {
            return None;
        }
        // flowing rows: ids descend from row 0
        let row = fluid.states[0]
            .block_state_id
            .as_u16()
            .wrapping_sub(id.as_u16()) as usize;
        if fluid.states.len() != ROWS || row >= ROWS {
            return None;
        }
        Some(Self::from_row(row))
    }

    pub(crate) const fn from_row(row: usize) -> Self {
        Self {
            level: Level::ALL[row % 8],
            falling: if row < 8 {
                Falling::True
            } else {
                Falling::False
            },
        }
    }

    /// Flowing fluids only: their 16 rows cover every property.
    #[must_use]
    pub const fn to_state_id(self, fluid: &Fluid) -> BlockStateId {
        fluid.states[self.row()].block_state_id
    }
}
