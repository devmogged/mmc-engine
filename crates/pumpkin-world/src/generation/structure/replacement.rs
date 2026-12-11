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
