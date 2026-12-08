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

#[derive(Default)]
pub(super) struct FluidRegistry {
    names: HashMap<&'static str, &'static Fluid>,
    ids: HashMap<u16, &'static Fluid>,
    states: HashMap<BlockStateId, (&'static Fluid, &'static FluidState)>,
    families: HashMap<u16, FluidFamily>,
    buckets: HashMap<u16, &'static Fluid>,
}

impl Registry {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Block,
        block_properties::{BlockProperties, WaterLikeProperties},
        content::{BlockDefinition, ItemDefinition, StateDefinition},
        fluid::Level,
    };

    #[test]
    fn native_fluid_levels_and_ids_reopen() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("registry.dat");
        let blocks = [BlockDefinition {
            name: "test:liquid".into(),
            display_name: "Liquid".into(),
            entity: None,
            item_carrier: &Item::PAPER,
            item_alias: Some(String::new()),
            item_components: Vec::new(),
            material: None,
            fire: None,
            experience: None,
            states: (0..16)
                .map(|level| StateDefinition {
                    properties: Arc::new([("level".into(), level.to_string())].into()),
                    physical: WaterLikeProperties { level }
                        .to_state_id(&Block::WATER)
                        .to_state(),
                    luminance: None,
                    face_support: None,
                    connections: None,
                    predicates: crate::content::StatePredicates::default(),
                    water_fill: None,
                    random_ticks: false,
                    carrier: Block::NOTE_BLOCK.default_state.id,
                    carrier_replacement: None,
                    shape: Vec::new(),
                })
                .collect(),
        }];
        let items = [ItemDefinition {
            name: "test:bucket".into(),
            display_name: "Bucket".into(),
            carrier: &Item::WATER_BUCKET,
            components: Vec::new(),
            removed_components: Vec::new(),
            client_components: Vec::new(),
            crafting_remainder: None,
        }];
        let fluids = [FluidDefinition {
            source: "test:liquid".into(),
            flowing: "test:flowing_liquid".into(),
            block: "test:liquid".into(),
            bucket: "test:bucket".into(),
            flow: FluidFlow {
                tick_delay: 15,
                drop_off: 2,
                slope_find_distance: 6,
            },
            source_conversion: true,
            physics: FluidPhysics {
                light_level: 15,
                fall_distance_modifier: 0.0,
                can_push_entity: false,
                can_swim: false,
                can_drown: false,
            },
            experience_vaporize_on_placement: true,
        }];
        let open = |fluids: &[FluidDefinition]| {
            Registry::open_with_fluids(&path, &blocks, &items, fluids, |_, _| None, |_| None)
        };
        let first = open(&fluids)?;
        let source = first.fluids.names["test:liquid"];
        let flowing = first.fluids.names["test:flowing_liquid"];
        assert_ne!(source.id, flowing.id);
        assert!(source.id >= Fluid::VANILLA_COUNT && flowing.id >= Fluid::VANILLA_COUNT);
        let family = first.fluids.families[&flowing.id];
        assert_eq!(family.source.id, source.id);
        assert!(family.source_conversion);
        assert_eq!(family.bucket.registry_key, "test:bucket");
        assert_eq!(family.physics.light_level, 15);
        assert_eq!(family.physics.fall_distance_modifier, 0.0);
        assert!(!family.physics.can_push_entity);
        assert!(!family.physics.can_swim);
        assert!(!family.physics.can_drown);
        assert!(family.experience_vaporize_on_placement);

        let block = first
            .block("test:liquid")
            .ok_or_else(|| invalid("fixture block missing"))?;
        assert_eq!(source.default_state().block_state_id, block.states[0].id);
        let props = FlowingFluidProperties {
            level: Level::L6,
            falling: Falling::False,
        };
        assert_eq!(props.to_state_id(flowing), block.states[2].id);
        for (level, block_state) in block.states.iter().enumerate() {
            let (fluid, state) = first.fluids.states[&block_state.id];
            assert_eq!(fluid.id, if level == 0 { source.id } else { flowing.id });
            assert_eq!(state.is_source, level == 0);
            assert_eq!(state.falling, level >= 8);
            assert_eq!(state.level, if level >= 8 { 8 } else { 8 - level as i16 });
        }

        // Removing the mod makes its IDs unavailable while keeping their reservation.
        assert!(open(&[])?.fluids.ids.is_empty());
        let reopened = open(&fluids)?;
        assert_eq!(reopened.fluids.ids[&source.id].name, source.name);
        assert_eq!(reopened.fluids.ids[&flowing.id].name, flowing.name);
        assert_eq!(
            reopened.fluids.ids[&source.id]
                .default_state()
                .block_state_id,
            source.default_state().block_state_id
        );
        Ok(())
    }
}
