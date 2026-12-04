//! Immutable structure-scoped state substitutions, installed before world generation.
use std::sync::OnceLock;

use pumpkin_data::{BlockState, BlockStateId, structures::StructureKeys};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::{FxHashMap, FxHashSet};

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
        // Native destinations can be initialized from their registered entity ID.
        // Source entities and vanilla destination entities require NBT transfer
        // or type-specific construction, which this interface does not support.
        if source.to_state().has_block_entity()
            || (target.to_state().has_block_entity() && native_entity(target).is_none())
        {
            return Err(
                "structure replacements cannot transfer entities or create vanilla block entities",
            );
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

pub(crate) fn native_entity(state: BlockStateId) -> Option<&'static str> {
    pumpkin_data::content::state(state.as_u32()).and_then(|entry| entry.entity)
}

/// Initialize surviving native states once, preserving an existing valid NBT
/// record and removing stale or duplicate records at those positions.
pub(crate) fn initialize_entities(
    entities: FxHashMap<Vector3<i32>, &'static str>,
    pending: &mut Vec<NbtCompound>,
) {
    let mut existing = FxHashSet::default();
    pending.retain(|nbt| {
        let (Some(x), Some(y), Some(z)) = (nbt.get_int("x"), nbt.get_int("y"), nbt.get_int("z"))
        else {
            return true;
        };
        let pos = Vector3::new(x, y, z);
        entities
            .get(&pos)
            .is_none_or(|entity| nbt.get_string("id") == Some(*entity) && existing.insert(pos))
    });
    let mut missing: Vec<_> = entities
        .into_iter()
        .filter(|(pos, _)| !existing.contains(pos))
        .collect();
    missing.sort_unstable_by_key(|(pos, _)| (pos.x, pos.y, pos.z));
    for (pos, entity) in missing {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", entity.to_owned());
        nbt.put_int("x", pos.x);
        nbt.put_int("y", pos.y);
        nbt.put_int("z", pos.z);
        pending.push(nbt);
    }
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

    #[test]
    fn native_entity_defaults_preserve_valid_data_and_remove_stale_duplicates() {
        let a = Vector3::new(10, 60, 11);
        let b = Vector3::new(11, 60, 11);
        let c = Vector3::new(12, 60, 11);
        let make_nbt = |pos: Vector3<i32>, id: &str| {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", id.to_owned());
            nbt.put_int("x", pos.x);
            nbt.put_int("y", pos.y);
            nbt.put_int("z", pos.z);
            nbt
        };
        let mut preserved = make_nbt(a, "test:bars");
        preserved.put_int("value", 42);
        let mut pending = vec![
            make_nbt(a, "minecraft:chest"),
            preserved,
            make_nbt(a, "test:bars"),
            make_nbt(b, "minecraft:chest"),
            make_nbt(c, "minecraft:chest"),
        ];
        initialize_entities(
            FxHashMap::from_iter([(a, "test:bars"), (b, "test:bars")]),
            &mut pending,
        );
        assert_eq!(pending.len(), 3);
        assert_eq!(pending[0].get_int("value"), Some(42));
        assert_eq!(pending[1].get_string("id"), Some("minecraft:chest"));
        assert_eq!(pending[1].get_int("x"), Some(c.x));
        assert_eq!(pending[2].get_string("id"), Some("test:bars"));
        assert_eq!(pending[2].get_int("x"), Some(b.x));
    }
}
