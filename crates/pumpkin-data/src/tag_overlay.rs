//! Tag memberships that datapacks add on top of the generated vanilla tags, including the ones in
//! each mod's `data/`. Tag checks in [`crate::tag::Taggable`] consult them.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::tag::{RegistryKey, get_tag_ids};

type Memberships = HashMap<(RegistryKey, u16), Box<[u32]>>;
type BlockTags = HashMap<String, Vec<u16>>;

struct IndexedMemberships {
    blocks: Box<[Option<Box<[u32]>>]>,
    items: Box<[Option<Box<[u32]>>]>,
    other: Memberships,
}

impl IndexedMemberships {
    fn from_map(
        raw: HashMap<(RegistryKey, u16), Vec<String>>,
        tag_to_id: &mut HashMap<Box<str>, u32>,
    ) -> (Self, u32) {
        let mut mask = 0u32;
        let mut max_block = 0usize;
        let mut max_item = 0usize;
        let mut block_entries = Vec::new();
        let mut item_entries = Vec::new();
        let mut other = HashMap::new();
        for ((key, id), tags) in raw {
            let mut ids: Vec<u32> = tags
                .into_iter()
                .map(|tag| intern_tag(tag_to_id, tag))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() {
                continue;
            }
            mask |= key_bit(key);
            let boxed = ids.into_boxed_slice();
            match key {
                RegistryKey::Block => {
                    max_block = max_block.max(usize::from(id) + 1);
                    block_entries.push((usize::from(id), boxed));
                }
                RegistryKey::Item => {
                    max_item = max_item.max(usize::from(id) + 1);
                    item_entries.push((usize::from(id), boxed));
                }
                _ => {
                    other.insert((key, id), boxed);
                }
            }
        }
        let mut blocks: Vec<Option<Box<[u32]>>> = vec![None; max_block];
        for (id, tags) in block_entries {
            blocks[id] = Some(tags);
        }
        let mut items: Vec<Option<Box<[u32]>>> = vec![None; max_item];
        for (id, tags) in item_entries {
            items[id] = Some(tags);
        }
        other.shrink_to_fit();
        (
            Self {
                blocks: blocks.into_boxed_slice(),
                items: items.into_boxed_slice(),
                other,
            },
            mask,
        )
    }

    #[inline]
    fn get(&self, key: RegistryKey, id: u16) -> Option<&[u32]> {
        match key {
            RegistryKey::Block => self.blocks.get(usize::from(id))?.as_deref(),
            RegistryKey::Item => self.items.get(usize::from(id))?.as_deref(),
            _ => self.other.get(&(key, id)).map(Box::as_ref),
        }
    }

    fn collect_members(&self, key: RegistryKey, tag_id: u32) -> Vec<u16> {
        match key {
            RegistryKey::Block => self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(id, tags)| {
                    tags.as_deref()?
                        .binary_search(&tag_id)
                        .ok()
                        .and_then(|_| u16::try_from(id).ok())
                })
                .collect(),
            RegistryKey::Item => self
                .items
                .iter()
                .enumerate()
                .filter_map(|(id, tags)| {
                    tags.as_deref()?
                        .binary_search(&tag_id)
                        .ok()
                        .and_then(|_| u16::try_from(id).ok())
                })
                .collect(),
            _ => {
                let mut ids: Vec<u16> = self
                    .other
                    .iter()
                    .filter(|((entry_key, _), tags)| {
                        *entry_key == key && tags.binary_search(&tag_id).is_ok()
                    })
                    .map(|((_, id), _)| *id)
                    .collect();
                ids.sort_unstable();
                ids
            }
        }
    }
}

#[inline]
const fn key_bit(key: RegistryKey) -> u32 {
    1u32 << (key as u32)
}

struct Overlay {
    tag_to_id: HashMap<Box<str>, u32>,
    memberships: IndexedMemberships,
    block_tags: BlockTags,
    removed: IndexedMemberships,
}

static GENERATION: AtomicU64 = AtomicU64::new(0);
static ADDED_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static REMOVED_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static EXTRA: RwLock<Option<Overlay>> = RwLock::new(None);

/// Monotonic generation bumped whenever tag overlays are published or reloaded.
#[must_use]
#[inline]
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}
static ITEM_TAGS: RwLock<Option<HashMap<String, Vec<u16>>>> = RwLock::new(None);
static ENCHANTMENT_SUPPORT: RwLock<Option<HashMap<String, HashMap<String, bool>>>> =
    RwLock::new(None);

struct EnchantmentTagRule {
    namespace: String,
    tag_prefix: String,
    supported_as_primary: bool,
}

static ENCHANTMENT_TAG_RULES: RwLock<Option<HashMap<String, EnchantmentTagRule>>> =
    RwLock::new(None);

/// Uses the active item tag formed by appending the enchantment path to the prefix.
pub fn add_enchantment_tag_rule(
    item: String,
    namespace: String,
    tag_prefix: String,
    supported_as_primary: bool,
) {
    ENCHANTMENT_TAG_RULES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(
            item,
            EnchantmentTagRule {
                namespace,
                tag_prefix,
                supported_as_primary,
            },
        );
}

impl EnchantmentTagRule {
    fn admits(
        &self,
        enchantment: &str,
        primary: bool,
        supported: impl FnOnce() -> bool,
        contains: impl FnOnce(&str) -> bool,
    ) -> bool {
        (primary && self.supported_as_primary && supported())
            || enchantment
                .split_once(':')
                .is_some_and(|(namespace, path)| {
                    namespace == self.namespace && contains(&format!("{}{path}", self.tag_prefix))
                })
    }
}

/// Applies explicit admission and an item-scoped rule using the latest loaded tags.
pub fn effective_enchantment_admission(
    enchantment: &str,
    item: &crate::item::Item,
    primary: bool,
    base: bool,
    supported: impl FnOnce() -> bool,
) -> bool {
    if base {
        return true;
    }
    let id = item.identifier();
    enchantment_admits(enchantment, &id, primary, false)
        || ENCHANTMENT_TAG_RULES
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|rules| rules.get(id.as_ref()))
            .is_some_and(|rule| {
                rule.admits(enchantment, primary, supported, |tag| {
                    item_tag_contains(tag, item.id)
                })
            })
}

/// Adds admission for an item, without altering any other enchantment or item tag.
pub fn add_enchantment_support(enchantment: String, item: String, primary: bool) {
    let mut support = ENCHANTMENT_SUPPORT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    support
        .get_or_insert_with(HashMap::new)
        .entry(enchantment)
        .or_default()
        .entry(item)
        .and_modify(|existing| *existing |= primary)
        .or_insert(primary);
}

/// Combines the resolved holder set with additive native item admission.
#[must_use]
pub fn enchantment_admits(enchantment: &str, item: &str, primary: bool, base: bool) -> bool {
    base || ENCHANTMENT_SUPPORT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|support| support.get(enchantment))
        .and_then(|items| items.get(item))
        .is_some_and(|is_primary| !primary || *is_primary)
}

/// Publishes complete item tag memberships, including empty and replaced tags.
pub fn set_item_tags(tags: Option<HashMap<String, Vec<u16>>>) {
    *ITEM_TAGS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = tags;
    GENERATION.fetch_add(1, Ordering::Release);
}

fn generated_item_tag_ids(tag: &str) -> Option<&'static [u16]> {
    get_tag_ids(RegistryKey::Item, tag).or_else(|| {
        tag.strip_prefix("minecraft:")
            .and_then(|name| get_tag_ids(RegistryKey::Item, name))
    })
}

/// Resolves an item tag from the latest datapack snapshot, or vanilla before loading.
#[must_use]
pub fn item_tag_ids(tag: &str) -> Option<Vec<u16>> {
    let tags = ITEM_TAGS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match tags.as_ref() {
        Some(tags) => tags.get(tag).cloned(),
        None => generated_item_tag_ids(tag).map(<[u16]>::to_vec),
    }
}

/// Tests effective item membership without copying the tag's IDs.
#[must_use]
pub fn item_tag_contains(tag: &str, id: u16) -> bool {
    let tags = ITEM_TAGS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match tags.as_ref() {
        Some(tags) => tags
            .get(tag)
            .is_some_and(|ids| ids.binary_search(&id).is_ok()),
        None => generated_item_tag_ids(tag).is_some_and(|ids| ids.binary_search(&id).is_ok()),
    }
}

/// Replaces the added memberships: for each registry entry, the full names (`namespace:path`) of
/// the tags it joins beyond the generated ones.
pub fn set(memberships: HashMap<(RegistryKey, u16), Vec<String>>, block_tags: BlockTags) {
    set_with_removals(memberships, block_tags, HashMap::new());
}

fn intern_tag(tag_to_id: &mut HashMap<Box<str>, u32>, tag: String) -> u32 {
    if let Some(&id) = tag_to_id.get(tag.as_str()) {
        return id;
    }
    let id = tag_to_id.len() as u32;
    tag_to_id.insert(tag.into_boxed_str(), id);
    id
}

/// Publishes additions and removals against the generated memberships together.
pub fn set_with_removals(
    memberships: HashMap<(RegistryKey, u16), Vec<String>>,
    block_tags: BlockTags,
    removed: HashMap<(RegistryKey, u16), Vec<String>>,
) {
    let mut tag_to_id: HashMap<Box<str>, u32> = HashMap::new();
    let (memberships, added_mask) = IndexedMemberships::from_map(memberships, &mut tag_to_id);
    let (removed, removed_mask) = IndexedMemberships::from_map(removed, &mut tag_to_id);
    tag_to_id.shrink_to_fit();
    *EXTRA
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Overlay {
        tag_to_id,
        memberships,
        block_tags,
        removed,
    });
    ADDED_KEY_MASK.store(added_mask, Ordering::Release);
    REMOVED_KEY_MASK.store(removed_mask, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::Release);
}

/// Whether a datapack removed a generated membership.
#[must_use]
pub fn is_removed(key: RegistryKey, id: u16, tag: &str) -> bool {
    if REMOVED_KEY_MASK.load(Ordering::Acquire) & key_bit(key) == 0 {
        return false;
    }
    EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| {
            let tags = overlay.removed.get(key, id)?;
            let tag_id = *overlay.tag_to_id.get(tag)?;
            Some(tags.binary_search(&tag_id).is_ok())
        })
        .unwrap_or(false)
}

/// Whether a datapack added entry `id` of `key` to `tag` (`namespace:path`).
#[must_use]
pub fn contains(key: RegistryKey, id: u16, tag: &str) -> bool {
    if ADDED_KEY_MASK.load(Ordering::Acquire) & key_bit(key) == 0 {
        return false;
    }
    EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| {
            let tags = overlay.memberships.get(key, id)?;
            let tag_id = *overlay.tag_to_id.get(tag)?;
            Some(tags.binary_search(&tag_id).is_ok())
        })
        .unwrap_or(false)
}

/// The entries of `key` that datapacks added to `tag` (`namespace:path`), in ID order.
#[must_use]
pub fn members(key: RegistryKey, tag: &str) -> Vec<u16> {
    if ADDED_KEY_MASK.load(Ordering::Acquire) & key_bit(key) == 0 {
        return Vec::new();
    }
    EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| {
            let tag_id = *overlay.tag_to_id.get(tag)?;
            Some(overlay.memberships.collect_members(key, tag_id))
        })
        .unwrap_or_default()
}

/// Resolved runtime block tag, including known empty tags. Absent tags may be
/// looked up in generated data when no datapack snapshot has been published.
#[must_use]
pub fn block_tag_ids(tag: &str) -> Option<Vec<u16>> {
    EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| overlay.block_tags.get(tag).cloned())
}

#[cfg(test)]
#[test]
fn enchantment_tag_admission_tracks_current_membership_and_promotes_supported_items() {
    let rule = EnchantmentTagRule {
        namespace: "minecraft".into(),
        tag_prefix: "example:enchantable/".into(),
        supported_as_primary: true,
    };
    assert!(rule.admits(
        "minecraft:sharpness",
        false,
        || false,
        |tag| { tag == "example:enchantable/sharpness" }
    ));
    assert!(!rule.admits("minecraft:sharpness", false, || false, |_| false));
    assert!(!rule.admits("example:sharpness", false, || false, |_| true));
    assert!(rule.admits("example:custom", true, || true, |_| false));
    assert!(!rule.admits("example:custom", true, || false, |_| false));
}

#[cfg(test)]
#[test]
fn indexed_memberships_preserve_additions_removals_and_generation() {
    let before = generation();
    let mut added = HashMap::new();
    added.insert(
        (RegistryKey::Block, 42),
        vec!["example:alpha".to_owned(), "example:beta".to_owned()],
    );
    added.insert((RegistryKey::Item, 7), vec!["example:alpha".to_owned()]);
    let mut removed = HashMap::new();
    removed.insert((RegistryKey::Block, 42), vec!["example:removed".to_owned()]);

    set_with_removals(added, HashMap::new(), removed);
    let after_first = generation();
    assert!(after_first > before);
    assert!(contains(RegistryKey::Block, 42, "example:alpha"));
    assert!(contains(RegistryKey::Block, 42, "example:beta"));
    assert!(!contains(RegistryKey::Block, 42, "example:missing"));
    assert!(contains(RegistryKey::Item, 7, "example:alpha"));
    assert!(!contains(RegistryKey::Fluid, 1, "example:alpha"));
    assert!(is_removed(RegistryKey::Block, 42, "example:removed"));
    assert!(!is_removed(RegistryKey::Item, 7, "example:removed"));
    assert_eq!(members(RegistryKey::Block, "example:alpha"), vec![42]);
    assert_eq!(members(RegistryKey::Item, "example:alpha"), vec![7]);
    assert!(members(RegistryKey::Fluid, "example:alpha").is_empty());

    // Clearing via a new empty snapshot drops memberships and bumps generation again.
    set_with_removals(HashMap::new(), HashMap::new(), HashMap::new());
    assert!(generation() > after_first);
    assert!(!contains(RegistryKey::Block, 42, "example:alpha"));
    assert!(!is_removed(RegistryKey::Block, 42, "example:removed"));
}
