//! Server-side entity factories registered by an embedder.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, OnceLock, RwLock},
};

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
