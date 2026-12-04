//! Immutable structure-scoped state substitutions, installed before world generation.
use std::sync::OnceLock;

use pumpkin_data::{BlockState, BlockStateId, structures::StructureKeys};
use rustc_hash::FxHashMap;

pub type StateReplacements = FxHashMap<BlockStateId, BlockStateId>;
type Rules = FxHashMap<String, StateReplacements>;

static RULES: OnceLock<Rules> = OnceLock::new();

fn structure_name(name: &str) -> &str {
    name.strip_prefix("minecraft:").unwrap_or(name)
}

/// Freeze exact state mappings. No callback, allocation, or registry lock is
/// needed when a piece places a block. Duplicate sources are rejected.
pub fn install(entries: Vec<(String, BlockStateId, BlockStateId)>) -> Result<(), &'static str> {
    RULES
        .set(compile(entries)?)
        .map_err(|_| "structure replacements already installed")
}

fn compile(entries: Vec<(String, BlockStateId, BlockStateId)>) -> Result<Rules, &'static str> {
    let mut rules = Rules::default();
    for (structure, source, target) in entries {
        // Replacing a block entity would require transferring or constructing its
        // NBT, which this state-only interface deliberately does not attempt.
        if source.to_state().block_entity_type != u16::MAX
            || target.to_state().block_entity_type != u16::MAX
            || pumpkin_data::content::state(source.as_u32())
                .is_some_and(|entry| entry.entity.is_some())
            || pumpkin_data::content::state(target.as_u32())
                .is_some_and(|entry| entry.entity.is_some())
        {
            return Err("structure replacements cannot contain block entities");
        }
        if rules
            .entry(structure_name(&structure).to_owned())
            .or_default()
            .insert(source, target)
            .is_some()
        {
            return Err("duplicate structure replacement source");
        }
    }
    Ok(rules)
}

pub(crate) fn for_structure(key: StructureKeys) -> Option<&'static StateReplacements> {
    RULES.get()?.get(structure_name(key.to_name()))
}

/// Exactly one lookup, so a target that is also a source never cascades.
#[inline]
pub(crate) fn resolve<'a>(
    rules: Option<&StateReplacements>,
    state: &'a BlockState,
) -> &'a BlockState {
    rules
        .and_then(|rules| rules.get(&state.id))
        .map_or(state, |id| id.to_state())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::Block;

    #[test]
    fn structure_scope_exact_states_and_no_cascade() {
        let fence = &Block::NETHER_BRICK_FENCE;
        let bars = &Block::IRON_BARS;
        let source = fence.states[0].id;
        let target = bars.with_properties_of(fence, source);
        let rules = compile(vec![
            ("minecraft:fortress".into(), source, target),
            ("fortress".into(), target, Block::STONE.default_state.id),
        ])
        .unwrap();
        let fortress = rules.get("fortress");
        assert_eq!(resolve(fortress, source.to_state()).id, target);
        assert_eq!(
            resolve(fortress, target.to_state()).id,
            Block::STONE.default_state.id
        );
        assert_eq!(resolve(fortress, &fence.states[1]).id, fence.states[1].id);
        assert_eq!(
            resolve(rules.get("bastion_remnant"), source.to_state()).id,
            source
        );
        assert_eq!(resolve(None, source.to_state()).id, source);
        for property in fence.property_values(source) {
            assert!(
                bars.get_property(target, property.key())
                    .is_some_and(|actual| actual.matches_property(property))
            );
        }
    }

    #[test]
    fn duplicate_and_block_entity_rules_are_rejected() {
        let source = Block::STONE.default_state.id;
        let target = Block::GOLD_BLOCK.default_state.id;
        assert!(
            compile(vec![
                ("minecraft:fortress".into(), source, target),
                ("fortress".into(), source, target),
            ])
            .is_err()
        );
        assert!(
            compile(vec![(
                "fortress".into(),
                source,
                Block::CHEST.default_state.id,
            )])
            .is_err()
        );
    }
}
