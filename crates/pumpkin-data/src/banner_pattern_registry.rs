//! Runtime banner pattern names and tags in the order sent to Java clients.
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

use crate::{
    banner_pattern::BannerPattern,
    tag::{RegistryKey, get_tag_values},
};

struct Registry {
    names: Vec<String>,
    ids: HashMap<String, u32>,
    tags: BTreeMap<String, Vec<u16>>,
}

static REGISTRY: RwLock<Option<Registry>> = RwLock::new(None);

fn canonical(name: &str) -> Cow<'_, str> {
    if name.contains(':') {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("minecraft:{name}"))
    }
}

/// Publishes the registry and resolved tags used by the configuration packets.
pub fn replace(names: Vec<String>, tags: BTreeMap<String, Vec<u16>>) {
    let names: Vec<_> = names
        .into_iter()
        .map(|name| {
            if name.contains(':') {
                name
            } else {
                format!("minecraft:{name}")
            }
        })
        .collect();
    let ids = names
        .iter()
        .enumerate()
        .filter_map(|(id, name)| Some((name.clone(), u32::try_from(id).ok()?)))
        .collect();
    *REGISTRY
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Registry { names, ids, tags });
}

/// Numeric registry ID (without the reference-holder offset).
#[must_use]
pub fn raw_id(name: &str) -> Option<u32> {
    let guard = REGISTRY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.as_ref() {
        Some(registry) => registry.ids.get(canonical(name).as_ref()).copied(),
        None => BannerPattern::from_name(name).map(|pattern| pattern.id()),
    }
}

/// Canonical name of a registry entry; unknown IDs are never converted to base.
#[must_use]
pub fn name(raw_id: u32) -> Option<String> {
    let guard = REGISTRY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.as_ref() {
        Some(registry) => registry.names.get(raw_id as usize).cloned(),
        None => BannerPattern::all()
            .get(raw_id as usize)
            .map(|pattern| canonical(pattern.to_name()).into_owned()),
    }
}

/// Resolves a tag in the same order as the client's loom buttons.
#[must_use]
pub fn tag_patterns(tag: &str) -> Vec<String> {
    let tag = canonical(tag.strip_prefix('#').unwrap_or(tag));
    let guard = REGISTRY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.as_ref() {
        Some(registry) => registry
            .tags
            .get(tag.as_ref())
            .into_iter()
            .flatten()
            .filter_map(|&id| registry.names.get(usize::from(id)).cloned())
            .collect(),
        None => get_tag_values(RegistryKey::BannerPattern, tag.as_ref())
            .unwrap_or_default()
            .iter()
            .map(|name| canonical(name).into_owned())
            .collect(),
    }
}
