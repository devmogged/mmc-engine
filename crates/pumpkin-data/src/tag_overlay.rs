//! Tag memberships that datapacks add on top of the generated vanilla tags, including the ones in
//! each mod's `data/`. Tag checks in [`crate::tag::Taggable`] consult them.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::tag::{RegistryKey, get_tag_ids};

type Memberships = HashMap<(RegistryKey, u16), Box<[u32]>>;
type BlockTags = HashMap<String, Vec<u16>>;

struct Overlay {
    tag_to_id: HashMap<Box<str>, u32>,
    memberships: Memberships,
    block_tags: BlockTags,
    removed: Memberships,
}

static HAS_ADDED: AtomicBool = AtomicBool::new(false);
static HAS_REMOVED: AtomicBool = AtomicBool::new(false);
static ADDED_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static REMOVED_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static OVERLAY_GEN: AtomicU64 = AtomicU64::new(0);
const BITSET_WORDS: usize = 64; // covers IDs 0..4096
const BITSET_LIMIT: u16 = (BITSET_WORDS * 64) as u16;
static BLOCK_ADDED_BITS: [AtomicU64; BITSET_WORDS] = [const { AtomicU64::new(0) }; BITSET_WORDS];
static ITEM_ADDED_BITS: [AtomicU64; BITSET_WORDS] = [const { AtomicU64::new(0) }; BITSET_WORDS];
static BLOCK_ADDED_OVERFLOW: AtomicBool = AtomicBool::new(false);
static ITEM_ADDED_OVERFLOW: AtomicBool = AtomicBool::new(false);

/// Monotonic generation bumped on every overlay update, for derived caches.
#[must_use]
#[inline]
pub fn generation() -> u64 {
    OVERLAY_GEN.load(Ordering::Acquire)
}

#[inline]
const fn key_bit(key: RegistryKey) -> u32 {
    let idx = key as u32;
    if idx < 32 { 1u32 << idx } else { 0 }
}
static EXTRA: RwLock<Option<Overlay>> = RwLock::new(None);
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
    let memberships: Memberships = memberships
        .into_iter()
        .map(|(entry, tags)| {
            let mut ids: Vec<u32> = tags
                .into_iter()
                .map(|tag| intern_tag(&mut tag_to_id, tag))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            (entry, ids.into_boxed_slice())
        })
        .collect();
    let removed: Memberships = removed
        .into_iter()
        .map(|(entry, tags)| {
            let mut ids: Vec<u32> = tags
                .into_iter()
                .map(|tag| intern_tag(&mut tag_to_id, tag))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            (entry, ids.into_boxed_slice())
        })
        .collect();
    tag_to_id.shrink_to_fit();
    let has_added = !memberships.is_empty();
    let has_removed = !removed.is_empty();
    let mut added_key_mask = 0u32;
    let mut removed_key_mask = 0u32;
    let mut block_bits = [0u64; BITSET_WORDS];
    let mut item_bits = [0u64; BITSET_WORDS];
    let mut block_overflow = false;
    let mut item_overflow = false;
    for &(key, id) in memberships.keys() {
        added_key_mask |= key_bit(key);
        match key {
            RegistryKey::Block => {
                if id < BITSET_LIMIT {
                    block_bits[(id >> 6) as usize] |= 1u64 << (id & 63);
                } else {
                    block_overflow = true;
                }
            }
            RegistryKey::Item => {
                if id < BITSET_LIMIT {
                    item_bits[(id >> 6) as usize] |= 1u64 << (id & 63);
                } else {
                    item_overflow = true;
                }
            }
            _ => {}
        }
    }
    for &(key, _) in removed.keys() {
        removed_key_mask |= key_bit(key);
    }
    // Conservatively route concurrent readers through EXTRA.read() while swapping.
    BLOCK_ADDED_OVERFLOW.store(true, Ordering::Release);
    ITEM_ADDED_OVERFLOW.store(true, Ordering::Release);
    ADDED_KEY_MASK.store(u32::MAX, Ordering::Release);
    REMOVED_KEY_MASK.store(u32::MAX, Ordering::Release);
    *EXTRA
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Overlay {
        tag_to_id,
        memberships,
        block_tags,
        removed,
    });
    for (slot, bits) in BLOCK_ADDED_BITS.iter().zip(block_bits) {
        slot.store(bits, Ordering::Relaxed);
    }
    for (slot, bits) in ITEM_ADDED_BITS.iter().zip(item_bits) {
        slot.store(bits, Ordering::Relaxed);
    }
    BLOCK_ADDED_OVERFLOW.store(block_overflow, Ordering::Release);
    ITEM_ADDED_OVERFLOW.store(item_overflow, Ordering::Release);
    ADDED_KEY_MASK.store(added_key_mask, Ordering::Release);
    REMOVED_KEY_MASK.store(removed_key_mask, Ordering::Release);
    HAS_ADDED.store(has_added, Ordering::Release);
    HAS_REMOVED.store(has_removed, Ordering::Release);
    OVERLAY_GEN.fetch_add(1, Ordering::Release);
}

/// Whether a datapack removed a generated membership.
#[must_use]
pub fn is_removed(key: RegistryKey, id: u16, tag: &str) -> bool {
    if !HAS_REMOVED.load(Ordering::Acquire) {
        return false;
    }
    let bit = key_bit(key);
    if bit != 0 && (REMOVED_KEY_MASK.load(Ordering::Acquire) & bit) == 0 {
        return false;
    }
    EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| {
            let tags = overlay.removed.get(&(key, id))?;
            let tag_id = *overlay.tag_to_id.get(tag)?;
            Some(tags.binary_search(&tag_id).is_ok())
        })
        .unwrap_or(false)
}

/// Whether a datapack added entry `id` of `key` to `tag` (`namespace:path`).
#[must_use]
pub fn contains(key: RegistryKey, id: u16, tag: &str) -> bool {
    if !HAS_ADDED.load(Ordering::Acquire) {
        return false;
    }
    let bit = key_bit(key);
    if bit != 0 && (ADDED_KEY_MASK.load(Ordering::Acquire) & bit) == 0 {
        return false;
    }
    match key {
        RegistryKey::Block
            if id < BITSET_LIMIT
                && !BLOCK_ADDED_OVERFLOW.load(Ordering::Acquire)
                && (BLOCK_ADDED_BITS[(id >> 6) as usize].load(Ordering::Relaxed)
                    & (1u64 << (id & 63)))
                    == 0 =>
        {
            return false;
        }
        RegistryKey::Item
            if id < BITSET_LIMIT
                && !ITEM_ADDED_OVERFLOW.load(Ordering::Acquire)
                && (ITEM_ADDED_BITS[(id >> 6) as usize].load(Ordering::Relaxed)
                    & (1u64 << (id & 63)))
                    == 0 =>
        {
            return false;
        }
        _ => {}
    }
    EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| {
            let tags = overlay.memberships.get(&(key, id))?;
            let tag_id = *overlay.tag_to_id.get(tag)?;
            Some(tags.binary_search(&tag_id).is_ok())
        })
        .unwrap_or(false)
}

/// The entries of `key` that datapacks added to `tag` (`namespace:path`), in ID order.
#[must_use]
pub fn members(key: RegistryKey, tag: &str) -> Vec<u16> {
    if !HAS_ADDED.load(Ordering::Acquire) {
        return Vec::new();
    }
    let mut ids: Vec<u16> = EXTRA
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overlay| {
            let tag_id = *overlay.tag_to_id.get(tag)?;
            Some(
                overlay
                    .memberships
                    .iter()
                    .filter(|((entry_key, _), tags)| {
                        *entry_key == key && tags.binary_search(&tag_id).is_ok()
                    })
                    .map(|((_, id), _)| *id)
                    .collect(),
            )
        })
        .unwrap_or_default();
    ids.sort_unstable();
    ids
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
