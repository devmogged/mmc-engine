//! Server-side entity factories registered by an embedder.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, OnceLock, RwLock},
};

use pumpkin_data::tag::{Tag, Taggable};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;

use crate::{
    entity::{Entity, EntityBase},
    world::World,
};

pub type Factory =
    fn(&str, &Arc<World>, Vector3<f64>, Option<&NbtCompound>) -> Option<Arc<dyn EntityBase>>;

type TypeLookup = fn(&Entity) -> Option<&'static str>;
static TYPE_LOOKUP: OnceLock<TypeLookup> = OnceLock::new();

/// Resolve a registered name on ordinary carriers, including those loaded from disk.
pub fn install_type_lookup(lookup: TypeLookup) -> bool {
    TYPE_LOOKUP.set(lookup).is_ok()
}

pub(super) fn type_name(entity: &Entity) -> Option<&'static str> {
    TYPE_LOOKUP.get()?(entity)
}

/// A registered carrier uses the logical entity's datapack tag, not its wire type's tag.
/// Ordinary entities retain the existing generated/overlay fast path and never touch the manager.
pub(crate) fn environmental_tag(entity: &Entity, tag: &'static Tag) -> bool {
    select_membership(
        type_name(entity),
        || entity.entity_type.has_tag(tag),
        |kind| {
            entity.get_server().is_some_and(|server| {
                server
                    .datapack_manager
                    .entity_type_tag_contains(tag.2, kind)
            })
        },
    )
}

fn select_membership(
    kind: Option<&str>,
    ordinary: impl FnOnce() -> bool,
    named: impl FnOnce(&str) -> bool,
) -> bool {
    kind.map_or_else(ordinary, named)
}

type AttributeRestore = fn(&crate::entity::living::LivingEntity, &str);
static ATTRIBUTE_RESTORE: OnceLock<AttributeRestore> = OnceLock::new();

/// Let an embedder seed a registered logical mob's additional attribute slots
/// before its saved bases and permanent modifiers are restored.
pub fn install_attribute_restore(restore: AttributeRestore) -> bool {
    ATTRIBUTE_RESTORE.set(restore).is_ok()
}

pub(super) fn prepare_attributes(living: &crate::entity::living::LivingEntity) {
    if let Some(restore) = ATTRIBUTE_RESTORE.get()
        && let Some(kind) = type_name(&living.entity)
    {
        restore(living, kind);
    }
}

type LoadedGeometryRestore = fn(&Entity, &str);
static LOADED_GEOMETRY_RESTORE: OnceLock<LoadedGeometryRestore> = OnceLock::new();

/// Restore an opted-in registered geometry after native NBT hydration, before publication.
/// This hook is only called on newly constructed entities, not live entity data edits.
pub fn install_loaded_geometry_restore(restore: LoadedGeometryRestore) -> bool {
    LOADED_GEOMETRY_RESTORE.set(restore).is_ok()
}

pub(super) fn restore_loaded_geometry(entity: &Entity) {
    if let Some(restore) = LOADED_GEOMETRY_RESTORE.get()
        && let Some(kind) = type_name(entity)
    {
        restore(entity, kind);
    }
}

static FACTORIES: LazyLock<RwLock<HashMap<String, Factory>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

pub fn register(name: &str, factory: Factory) -> bool {
    let mut factories = FACTORIES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if factories.contains_key(name)
        || !crate::command::argument_types::resource::register_named_entity_type(name)
    {
        return false;
    }
    factories.insert(name.to_owned(), factory);
    true
}

#[must_use]
pub fn create(
    name: &str,
    world: &Arc<World>,
    position: Vector3<f64>,
    nbt: Option<&NbtCompound>,
) -> Option<Arc<dyn EntityBase>> {
    let factory = FACTORIES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
        .copied()?;
    factory(name, world, position, nbt)
}

#[cfg(test)]
mod tests {
    use super::select_membership;

    #[test]
    fn named_actors_use_the_registered_kind_even_if_the_carrier_disagrees() {
        let immune = |name: &str| name == "fixture:frost_dragon";
        assert!(select_membership(
            Some("fixture:frost_dragon"),
            || false,
            immune
        ));
        assert!(!select_membership(
            Some("fixture:unprotected"),
            || true,
            immune
        ));
    }

    #[test]
    fn ordinary_entities_use_their_existing_result_without_a_datapack_lookup() {
        let calls = std::cell::Cell::new(0);
        let not_called = |_: &str| {
            calls.set(calls.get() + 1);
            false
        };
        assert!(select_membership(None, || true, not_called));
        assert!(!select_membership(None, || false, not_called));
        assert_eq!(calls.get(), 0);
    }
}
