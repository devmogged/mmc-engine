use super::{CONTENT, IdAllocator, Registry, custom_name, invalid};
use crate::{
    BlockStateId,
    fluid::{FALLING_ROW, Falling, FlowingFluidProperties, Fluid, FluidFlow, FluidState},
    item::Item,
};
use std::{collections::HashMap, io, sync::Arc};

/// A LiquidBlock with level=0 (source), 1..=7 (amount 7..=1) and 8..=15 (falling).
pub struct FluidDefinition {
    pub source: String,
    pub flowing: String,
    pub block: String,
    pub bucket: String,
    pub flow: FluidFlow,
    pub source_conversion: bool,
    pub physics: FluidPhysics,
    pub experience_vaporize_on_placement: bool,
}

/// Largest registered slope-search distance. The pathfinder bounds its scratch space.
pub const MAX_REGISTERED_SLOPE_DISTANCE: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FluidPhysics {
    pub light_level: u8,
    pub fall_distance_modifier: f32,
    pub can_push_entity: bool,
    pub can_swim: bool,
    pub can_drown: bool,
}

impl Default for FluidPhysics {
    fn default() -> Self {
        Self {
            light_level: 0,
            fall_distance_modifier: 1.0,
            can_push_entity: true,
            can_swim: true,
            can_drown: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct FluidFamily {
    pub source: &'static Fluid,
    pub flowing: &'static Fluid,
    pub bucket: &'static Item,
    pub source_conversion: bool,
    pub physics: FluidPhysics,
    pub experience_vaporize_on_placement: bool,
}

/// A real source fluid contained in a registered block, not a liquid block.
#[derive(Clone, Copy)]
pub struct RetainedSource {
    pub dry: BlockStateId,
    pub fluid: &'static Fluid,
    pub bucket: &'static Item,
}

#[derive(Default)]
pub(super) struct FluidRegistry {
    names: HashMap<&'static str, &'static Fluid>,
    ids: HashMap<u16, &'static Fluid>,
    states: HashMap<BlockStateId, (&'static Fluid, &'static FluidState)>,
    families: HashMap<u16, FluidFamily>,
    buckets: HashMap<u16, &'static Fluid>,
    fills: HashMap<BlockStateId, Vec<(u16, BlockStateId)>>,
    retained: HashMap<BlockStateId, RetainedSource>,
}

impl Registry {
    /// Associate a real source with an entityless block's existing dry/wet pair.
    pub fn add_retained_source(
        &mut self,
        dry: BlockStateId,
        wet: BlockStateId,
        source: &str,
    ) -> io::Result<()> {
        let (Some(dry_state), Some(wet_state)) =
            (self.state(dry.as_u32()), self.state(wet.as_u32()))
        else {
            return Err(invalid(
                "retained fluid requires two registered block states",
            ));
        };
        if dry == wet
            || dry_state.block.id != wet_state.block.id
            || dry_state.entity.is_some()
            || wet_state.entity.is_some()
            || dry_state.state.is_liquid()
            || !wet_state.state.is_liquid()
            || self.fluids.states.contains_key(&wet)
            || self.fluids.retained.contains_key(&wet)
        {
            return Err(invalid("invalid or duplicate retained fluid states"));
        }
        let (fluid, family_id, bucket) = if source == "minecraft:water" {
            (
                &Fluid::WATER,
                Fluid::WATER.to_flowing().id,
                &Item::WATER_BUCKET,
            )
        } else {
            let family = self
                .fluids
                .names
                .get(source)
                .and_then(|fluid| self.fluids.families.get(&fluid.id))
                .filter(|family| family.source.name == source)
                .ok_or_else(|| invalid("retained fluid must name a registered source"))?;
            (family.source, family.flowing.id, family.bucket)
        };
        let inlet = self.fluids.fills.entry(dry).or_default();
        if inlet.iter().any(|&(family, _)| family == family_id) {
            return Err(invalid("duplicate dry state for fluid family"));
        }
        inlet.push((family_id, wet));
        self.fluids
            .retained
            .insert(wet, RetainedSource { dry, fluid, bucket });
        Ok(())
    }

    pub(super) fn add_fluid(
        &mut self,
        def: &FluidDefinition,
        ids: &mut IdAllocator<'_, u16>,
    ) -> io::Result<()> {
        let (Some(block), Some(&bucket)) = (
            self.block(&def.block),
            self.item_names.get(def.bucket.as_str()),
        ) else {
            return Err(invalid(
                "registered fluid needs a registered block and bucket",
            ));
        };
        if def.source == def.flowing
            || ![&def.source, &def.flowing]
                .into_iter()
                .all(|name| custom_name(name) && !self.fluids.names.contains_key(name.as_str()))
            || self.fluids.buckets.contains_key(&bucket.id)
            || block.states.len() != 16
            || def.flow.tick_delay == 0
            || !(1..=8).contains(&def.flow.drop_off)
            || def.flow.slope_find_distance > MAX_REGISTERED_SLOPE_DISTANCE
            || def.physics.light_level > 15
            || !def.physics.fall_distance_modifier.is_finite()
            || def.physics.fall_distance_modifier < 0.0
        {
            return Err(invalid("invalid or duplicate registered fluid definition"));
        }

        let mut levels = [BlockStateId::AIR; 16];
        for state in block.states {
            let level = self
                .state(state.id.as_u32())
                .filter(|entry| entry.properties.len() == 1 && entry.entity.is_none())
                .and_then(|entry| entry.properties.get("level"))
                .and_then(|value| value.parse::<usize>().ok())
                .and_then(|level| levels.get_mut(level))
                .ok_or_else(|| invalid("registered fluid block must have levels 0 through 15"))?;
            if *level != BlockStateId::AIR
                || !state.is_liquid()
                || state.is_waterlogged()
                || self.fluids.states.contains_key(&state.id)
            {
                return Err(invalid("invalid or duplicate registered fluid state"));
            }
            *level = state.id;
        }
        if levels[0] != block.default_state.id {
            return Err(invalid("registered fluid block must default to level 0"));
        }

        let state = |level, id, is_source, falling| FluidState {
            height: f32::from(level) / 9.0,
            level,
            is_empty: false,
            blast_resistance: block.blast_resistance,
            block_state_id: id,
            is_still: is_source,
            is_source,
            falling,
        };
        let mut make = |name: &str, states, default_state_index| -> io::Result<&'static Fluid> {
            Ok(Box::leak(Box::new(Fluid {
                id: ids.reserve(name)?,
                name: Box::leak(name.to_owned().into_boxed_str()),
                states,
                default_state_index,
                flow: def.flow,
                fast_lava_flow: def.flow,
                liquid_block_source: None,
            })))
        };
        let source = make(
            &def.source,
            Box::leak(Box::new([state(8, levels[0], true, false)])),
            0,
        )?;
        // The non-falling amount-8 row generates a source block during conversion.
        let flowing = make(
            &def.flowing,
            Box::leak(Box::new(std::array::from_fn::<_, 16, _>(|row| {
                let props = FlowingFluidProperties::from_row(row);
                let level = props.level.to_index() as i16 + 1;
                let falling = props.falling == Falling::True;
                let block_level = if falling {
                    16 - level as usize
                } else {
                    8 - level as usize
                };
                state(level, levels[block_level], block_level == 0, falling)
            }))),
            0,
        )?;
        let family = FluidFamily {
            source,
            flowing,
            bucket,
            source_conversion: def.source_conversion,
            physics: def.physics,
            experience_vaporize_on_placement: def.experience_vaporize_on_placement,
        };
        for fluid in [source, flowing] {
            self.fluids.names.insert(fluid.name, fluid);
            self.fluids.ids.insert(fluid.id, fluid);
            self.fluids.families.insert(fluid.id, family);
        }
        self.fluids
            .states
            .insert(levels[0], (source, source.default_state()));
        for state in flowing
            .states
            .iter()
            .filter(|state| !state.falling && !state.is_source)
        {
            self.fluids
                .states
                .insert(state.block_state_id, (flowing, state));
        }
        for id in &levels[8..] {
            self.fluids
                .states
                .insert(*id, (flowing, &flowing.states[FALLING_ROW]));
        }
        self.fluids.buckets.insert(bucket.id, source);
        Ok(())
    }
}

#[must_use]
pub fn fluid_by_name(name: &str) -> Option<&'static Fluid> {
    CONTENT.get()?.fluids.names.get(name).copied()
}

#[must_use]
pub fn fluid_by_id(id: u16) -> Option<&'static Fluid> {
    CONTENT.get()?.fluids.ids.get(&id).copied()
}

#[must_use]
pub fn fluid_at_state(id: BlockStateId) -> Option<(&'static Fluid, &'static FluidState)> {
    if id.is_vanilla() {
        return None;
    }
    CONTENT.get()?.fluids.states.get(&id).copied()
}

#[must_use]
pub fn retained_source(id: BlockStateId) -> Option<RetainedSource> {
    if id.is_vanilla() {
        return None;
    }
    CONTENT.get()?.fluids.retained.get(&id).copied()
}

/// The named-family natural-flow policy for a declared dry inlet.
pub enum RetainedInlet {
    Ordinary,
    Refused,
    Fill(BlockStateId),
}

fn inlet_filled(row: &[(u16, BlockStateId)], fluid: &Fluid) -> Option<BlockStateId> {
    let family = Fluid::family_id(fluid.id);
    row.iter()
        .find_map(|&(id, wet)| (id == family).then_some(wet))
}

#[must_use]
pub fn retained_inlet(id: BlockStateId, fluid: &Fluid) -> RetainedInlet {
    if id.is_vanilla() {
        return RetainedInlet::Ordinary;
    }
    let Some(row) = CONTENT
        .get()
        .and_then(|content| content.fluids.fills.get(&id))
    else {
        return RetainedInlet::Ordinary;
    };
    // Only the registered custom families are opted into natural flow here.
    // Vanilla water poured from a physical bucket still uses retained_fill.
    if fluid.id < Fluid::VANILLA_COUNT {
        return RetainedInlet::Refused;
    }
    inlet_filled(row, fluid).map_or(RetainedInlet::Refused, RetainedInlet::Fill)
}

#[must_use]
pub fn retained_fill(id: BlockStateId, fluid: &Fluid) -> Option<BlockStateId> {
    if id.is_vanilla() {
        return None;
    }
    inlet_filled(CONTENT.get()?.fluids.fills.get(&id)?, fluid)
}

#[must_use]
pub fn fluid_family(id: u16) -> Option<FluidFamily> {
    if id < Fluid::VANILLA_COUNT {
        return None;
    }
    CONTENT.get()?.fluids.families.get(&id).copied()
}

#[must_use]
pub fn fluid_in_bucket(item: &Item) -> Option<&'static Fluid> {
    if item.id < Item::VANILLA_COUNT {
        return None;
    }
    CONTENT.get()?.fluids.buckets.get(&item.id).copied()
}
