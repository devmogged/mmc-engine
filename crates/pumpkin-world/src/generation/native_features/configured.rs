//! Native feature types reached through datapack placement modifiers.
use std::{collections::BTreeMap, sync::OnceLock};

use pumpkin_data::{
    BlockDirection, BlockStateId,
    fluid::{Fluid, FluidState},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    math::vector3::Vector3,
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::GenerationCache;

const MAX_CONFIGURATION_BYTES: usize = 64 * 1024;

pub trait Handler: Send + Sync {
    fn place(&self, placement: &mut Placement<'_>, config: &str) -> bool;
}

pub struct FeatureType {
    pub radius: u16,
    pub handler: Box<dyn Handler>,
}

static TYPES: OnceLock<BTreeMap<String, FeatureType>> = OnceLock::new();

pub fn install(types: BTreeMap<String, FeatureType>) -> Result<(), &'static str> {
    if types.values().any(|entry| entry.radius > super::MAX_RADIUS) {
        return Err("invalid native configured feature radius");
    }
    TYPES
        .set(types)
        .map_err(|_| "native configured feature types already installed")
}

pub struct ConfiguredFeature {
    kind: &'static FeatureType,
    config: String,
}

impl ConfiguredFeature {
    pub fn lookup(kind: &str, config: &serde_json::Value) -> Result<Option<Self>, String> {
        let Some(entry) = TYPES.get().and_then(|types| types.get(kind)) else {
            return Ok(None);
        };
        let config = config.to_string();
        if config.len() > MAX_CONFIGURATION_BYTES {
            return Err(format!(
                "{kind} config exceeds {MAX_CONFIGURATION_BYTES} bytes"
            ));
        }
        Ok(Some(Self {
            kind: entry,
            config,
        }))
    }

    pub fn generate(
        &self,
        cache: &mut dyn GenerationCache,
        random: &mut RandomGenerator,
        origin: Vector3<i32>,
    ) -> bool {
        self.kind.handler.place(
            &mut Placement {
                cache,
                random,
                origin,
                radius: u32::from(self.kind.radius),
            },
            &self.config,
        )
    }
}

pub struct Placement<'a> {
    cache: &'a mut dyn GenerationCache,
    random: &'a mut RandomGenerator,
    origin: Vector3<i32>,
    radius: u32,
}

impl Placement<'_> {
    #[must_use]
    pub const fn origin(&self) -> Vector3<i32> {
        self.origin
    }

    #[must_use]
    pub fn bottom_y(&self) -> i32 {
        i32::from(self.cache.bottom_y())
    }

    const fn within_radius(&self, x: i32, z: i32) -> bool {
        x.abs_diff(self.origin.x) <= self.radius && z.abs_diff(self.origin.z) <= self.radius
    }

    #[must_use]
    pub fn read(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        if !self.within_radius(pos.x, pos.z) {
            return None;
        }
        self.cache.native_feature_state(&pos)
    }

    #[must_use]
    pub fn face_sturdy(&self, pos: Vector3<i32>, face: BlockDirection) -> bool {
        self.read(pos)
            .is_some_and(|state| state.to_state().is_side_solid(face))
    }

    #[must_use]
    pub fn replaceable(&self, pos: Vector3<i32>) -> bool {
        self.read(pos).is_some_and(|state| {
            let state = state.to_state();
            state.is_air() || state.replaceable()
        })
    }

    #[must_use]
    pub fn has_water(&self, pos: Vector3<i32>) -> bool {
        self.fluid_at(pos)
            .is_some_and(|(fluid, _)| fluid == &Fluid::WATER)
    }

    /// Read the exact fluid state of a bounded, available generation block.
    #[must_use]
    pub fn fluid_at(&self, pos: Vector3<i32>) -> Option<(&'static Fluid, FluidState)> {
        self.read(pos).map(Fluid::fluid_state_of)
    }

    #[must_use]
    pub fn ocean_floor_height(&self, x: i32, z: i32) -> Option<i32> {
        if !self.within_radius(x, z) {
            return None;
        }
        self.cache.native_feature_ocean_floor_height(x, z)
    }

    pub fn replace(&mut self, pos: Vector3<i32>, expected: u32, new: u32) -> bool {
        let (Some(current), Some(next)) = (
            self.read(pos).filter(|state| state.as_u32() == expected),
            BlockStateId::from_runtime_id(new),
        ) else {
            return false;
        };
        self.cache.native_feature_replace(&pos, current, next)
    }

    pub fn replace_with_block_entity(
        &mut self,
        pos: Vector3<i32>,
        expected: u32,
        new: u32,
        payload: NbtCompound,
    ) -> bool {
        let (Some(current), Some(next)) = (
            self.read(pos).filter(|state| state.as_u32() == expected),
            BlockStateId::from_runtime_id(new),
        ) else {
            return false;
        };
        self.cache
            .native_feature_replace_with_block_entity(pos, current, next, payload)
    }

    pub fn next_int(&mut self, exclusive: i32) -> Option<i32> {
        (exclusive > 0).then(|| self.random.next_bounded_i32(exclusive))
    }

    pub fn next_i64(&mut self) -> i64 {
        self.random.next_i64()
    }

    pub fn next_float(&mut self) -> f32 {
        self.random.next_f32()
    }
}
