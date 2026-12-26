//! Tag memberships that datapacks add on top of the generated vanilla tags, including the ones in
//! each mod's `data/`. Tag checks in [`crate::tag::Taggable`] consult them.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, RwLock};

use arc_swap::ArcSwapOption;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use crate::tag::{RegistryKey, get_tag_ids};

const REGISTRY_KEY_COUNT: usize = RegistryKey::ALL.len();
const _: () = assert!(REGISTRY_KEY_COUNT <= 32, "RegistryKey bitmask fits in u32");

type BlockTags = HashMap<String, Vec<u16>>;

const TAG_BLOOM_WORDS: usize = 32;
const TAG_BLOOM_MASK: usize = TAG_BLOOM_WORDS * 64 - 1;
const STATIC_CACHE_SIZE: usize = 128;
const STATIC_CACHE_MASK: usize = STATIC_CACHE_SIZE - 1;

#[inline]
fn tag_bloom_bits(tag: &str) -> (usize, u64, usize, u64) {
    let mut hasher = FxHasher::default();
    tag.hash(&mut hasher);
    let h = hasher.finish();
    let b1 = (h as usize) & TAG_BLOOM_MASK;
    let b2 = (((h >> 32) ^ (h >> 16)) as usize) & TAG_BLOOM_MASK;
    (b1 >> 6, 1u64 << (b1 & 63), b2 >> 6, 1u64 << (b2 & 63))
}

enum TagIdSet {
    Small(Box<[u16]>),
    Bitset { base_word: u16, words: Box<[u64]> },
}

impl TagIdSet {
    fn from_sorted_dedup(ids: Vec<u16>) -> Self {
        let Some(&first) = ids.first() else {
            return Self::Small(Box::new([]));
        };
        let last = *ids.last().unwrap_or(&first);
        let base_word = first >> 6;
        let max_word = last >> 6;
        let num_words = usize::from(max_word - base_word) + 1;
        if ids.len() <= 8 && num_words > 4 {
            return Self::Small(ids.into_boxed_slice());
        }
        let mut words = vec![0u64; num_words].into_boxed_slice();
        for id in ids {
            words[usize::from((id >> 6) - base_word)] |= 1u64 << (id & 63);
        }
        Self::Bitset { base_word, words }
    }

    #[inline]
    fn contains(&self, id: u16) -> bool {
        match self {
            Self::Small(ids) => ids.contains(&id),
            Self::Bitset { base_word, words } => {
                let idx = usize::from((id >> 6).wrapping_sub(*base_word));
                idx < words.len() && (words[idx] & (1u64 << (id & 63))) != 0
            }
        }
    }

    fn to_vec(&self) -> Vec<u16> {
        match self {
            Self::Small(ids) => ids.to_vec(),
            Self::Bitset { base_word, words } => {
                let mut out = Vec::new();
                for (i, &word) in words.iter().enumerate() {
                    let mut w = word;
                    let base_id = (base_word + i as u16) << 6;
                    while w != 0 {
                        let bit = w.trailing_zeros() as u16;
                        out.push(base_id | bit);
                        w &= w - 1;
                    }
                }
                out
            }
        }
    }
}

struct KeyTagIndex {
    tags: FxHashMap<Box<str>, TagIdSet>,
    /// Bit `id` is set iff `id` appears in at least one tag for this `RegistryKey`.
    id_bits: Box<[u64]>,
    /// 2048-bit Bloom filter over tag names in `tags`.
    tag_bloom: [u64; TAG_BLOOM_WORDS],
}

impl KeyTagIndex {
    #[inline]
    fn contains(&self, id: u16, tag: &str) -> bool {
        let word = (id as usize) >> 6;
        if word >= self.id_bits.len() || (self.id_bits[word] & (1u64 << (id & 63))) == 0 {
            return false;
        }
        let (w1, m1, w2, m2) = tag_bloom_bits(tag);
        if (self.tag_bloom[w1] & m1) == 0 || (self.tag_bloom[w2] & m2) == 0 {
            return false;
        }
        self.tags.get(tag).is_some_and(|ids| ids.contains(id))
    }
}

type TagMembersByKey = Box<[KeyTagIndex]>;

struct Overlay {
    added_by_key: TagMembersByKey,
    removed_by_key: TagMembersByKey,
    block_tags: FxHashMap<Box<str>, Box<[u16]>>,
}

#[derive(Copy, Clone)]
struct StaticTagCacheEntry {
    tag_ptr: usize,
    set_ptr: *const TagIdSet,
    tag_len: u32,
    kind_and_key: u16,
}

impl StaticTagCacheEntry {
    const EMPTY: Self = Self {
        tag_ptr: 0,
        set_ptr: std::ptr::null(),
        tag_len: 0,
        kind_and_key: 0,
    };
}

struct TlsOverlayCache {
    epoch: Cell<u64>,
    overlay_ptr: Cell<*const Overlay>,
    overlay_arc: RefCell<Option<Arc<Overlay>>>,
    static_cache: UnsafeCell<[StaticTagCacheEntry; STATIC_CACHE_SIZE]>,
}

impl TlsOverlayCache {
    const fn new() -> Self {
        Self {
            epoch: Cell::new(u64::MAX),
            overlay_ptr: Cell::new(std::ptr::null()),
            overlay_arc: RefCell::new(None),
            static_cache: UnsafeCell::new([StaticTagCacheEntry::EMPTY; STATIC_CACHE_SIZE]),
        }
    }

    #[cold]
    #[inline(never)]
    fn refresh(&self, epoch: u64) {
        // Clear cached pointers into the previous Overlay before dropping its Arc.
        // SAFETY: `TlsOverlayCache` is thread-local and `refresh` is non-reentrant.
        unsafe { *self.static_cache.get() = [StaticTagCacheEntry::EMPTY; STATIC_CACHE_SIZE] };
        let next = EXTRA.load_full();
        self.overlay_ptr
            .set(next.as_deref().map_or(std::ptr::null(), std::ptr::from_ref));
        *self.overlay_arc.borrow_mut() = next;
        self.epoch.set(epoch);
    }
}

static EPOCH: AtomicU64 = AtomicU64::new(0);
static ADDED_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static REMOVED_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static EXTRA: LazyLock<ArcSwapOption<Overlay>> = LazyLock::new(ArcSwapOption::empty);

thread_local! {
    static TLS_OVERLAY: TlsOverlayCache = const { TlsOverlayCache::new() };
}

#[inline]
fn with_overlay<R>(f: impl FnOnce(Option<&Overlay>) -> R) -> R {
    let epoch = EPOCH.load(Ordering::Acquire);
    TLS_OVERLAY.with(|tls| {
        if tls.epoch.get() != epoch {
            tls.refresh(epoch);
        }
        let ptr = tls.overlay_ptr.get();
        // SAFETY: `ptr` is either null or points to the immutable `Overlay` kept alive
        // by `tls.overlay_arc` for the duration of `f` (internal callers never re-enter).
        let overlay = if ptr.is_null() {
            None
        } else {
            Some(unsafe { &*ptr })
        };
        f(overlay)
    })
}

#[inline]
fn lookup_static(key: RegistryKey, id: u16, tag: &'static str, removed: bool) -> bool {
    let epoch = EPOCH.load(Ordering::Acquire);
    TLS_OVERLAY.with(|tls| {
        if tls.epoch.get() != epoch {
            tls.refresh(epoch);
        }
        let overlay_ptr = tls.overlay_ptr.get();
        if overlay_ptr.is_null() {
            return false;
        }
        let tag_ptr = tag.as_ptr() as usize;
        let tag_len = tag.len() as u32;
        let kind_and_key = (u16::from(removed) << 8) | (key as u16);
        let slot = ((tag_ptr.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 57) as usize
            ^ usize::from(kind_and_key))
            & STATIC_CACHE_MASK;
        // SAFETY: `tls` is thread-local and `lookup_static` is non-reentrant; `overlay_ptr`
        // and any cached `set_ptr` point into the immutable `Overlay` held by `tls.overlay_arc`.
        let cache = unsafe { &mut *tls.static_cache.get() };
        let entry = &mut cache[slot];
        if entry.tag_ptr == tag_ptr
            && entry.tag_len == tag_len
            && entry.kind_and_key == kind_and_key
        {
            let set_ptr = entry.set_ptr;
            return !set_ptr.is_null() && unsafe { (*set_ptr).contains(id) };
        }
        let overlay = unsafe { &*overlay_ptr };
        let index = if removed {
            &overlay.removed_by_key[key as usize]
        } else {
            &overlay.added_by_key[key as usize]
        };
        let set_ptr = index
            .tags
            .get(tag)
            .map_or(std::ptr::null(), std::ptr::from_ref);
        entry.tag_ptr = tag_ptr;
        entry.tag_len = tag_len;
        entry.kind_and_key = kind_and_key;
        entry.set_ptr = set_ptr;
        !set_ptr.is_null() && unsafe { (*set_ptr).contains(id) }
    })
}
static ITEM_TAGS: LazyLock<ArcSwapOption<FxHashMap<Box<str>, Box<[u16]>>>> =
    LazyLock::new(ArcSwapOption::empty);
static ENCHANTMENT_SUPPORT: RwLock<Option<HashMap<String, HashMap<String, bool>>>> =
    RwLock::new(None);

struct EnchantmentTagRule {
    namespace: String,
    tag_prefix: String,
    supported_as_primary: bool,
}

static ENCHANTMENT_TAG_RULES: RwLock<Option<HashMap<String, EnchantmentTagRule>>> =
    RwLock::new(None);

// Fixed intrinsic gameplay levels are never stored on an ItemStack. The only
// admitted effect currently implemented by this owner is Aqua Affinity I.
static INTRINSIC_AQUA_AFFINITY: LazyLock<ArcSwapOption<FxHashSet<Box<str>>>> =
    LazyLock::new(ArcSwapOption::empty);

/// Called by the native content host after a successful owner registration.
/// The canonical custom item name is already known before numeric item IDs
/// are assigned. Publication is atomic; reloadable item tags stay separate.
pub fn add_intrinsic_aqua_affinity(item: String) {
    let item = item.into_boxed_str();
    let _ = INTRINSIC_AQUA_AFFINITY.rcu(|previous| {
        let mut next = previous.as_deref().cloned().unwrap_or_default();
        next.insert(item.clone());
        Some(Arc::new(next))
    });
}

/// A fixed level overrides effective gameplay for this exact native item,
/// but is not a component, stored enchantment, or extractable paid input.
#[must_use]
pub fn intrinsic_enchantment_level(
    item: &crate::item::Item,
    enchantment: &crate::Enchantment,
) -> Option<i32> {
    if item.id < crate::item::Item::VANILLA_COUNT
        || enchantment.id != crate::Enchantment::AQUA_AFFINITY.id
    {
        return None;
    }
    INTRINSIC_AQUA_AFFINITY
        .load()
        .as_ref()
        .is_some_and(|items| items.contains(item.registry_key))
        .then_some(1)
}

/// Monotonic generation bumped whenever tag overlays or item tags are replaced
/// (such as mod registration or `/reload`), allowing derived lookup tables to stay exact.
#[inline]
#[must_use]
pub fn epoch() -> u64 {
    EPOCH.load(Ordering::Acquire)
}

#[inline]
const fn key_bit(key: RegistryKey) -> u32 {
    1u32 << (key as u32)
}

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
    // Intrinsic Aqua Affinity is an exact owned-item prohibition, even if
    // a base datapack tag or an additive native rule would admit it.
    if enchantment == crate::Enchantment::AQUA_AFFINITY.name
        && intrinsic_enchantment_level(item, &crate::Enchantment::AQUA_AFFINITY).is_some()
    {
        return false;
    }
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
    let next = tags.map(|map| {
        let mut out: FxHashMap<Box<str>, Box<[u16]>> =
            FxHashMap::with_capacity_and_hasher(map.len(), Default::default());
        for (tag, mut ids) in map {
            ids.sort_unstable();
            ids.dedup();
            out.insert(tag.into_boxed_str(), ids.into_boxed_slice());
        }
        Arc::new(out)
    });
    ITEM_TAGS.store(next);
    EPOCH.fetch_add(1, Ordering::Release);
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
    let tags = ITEM_TAGS.load();
    match tags.as_deref() {
        Some(tags) => tags.get(tag).map(|ids| ids.to_vec()),
        None => generated_item_tag_ids(tag).map(<[u16]>::to_vec),
    }
}

/// Tests effective item membership without copying the tag's IDs.
#[must_use]
pub fn item_tag_contains(tag: &str, id: u16) -> bool {
    let tags = ITEM_TAGS.load();
    match tags.as_deref() {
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

fn invert_memberships(
    memberships: HashMap<(RegistryKey, u16), Vec<String>>,
) -> (TagMembersByKey, u32) {
    let mut temp: Vec<FxHashMap<String, Vec<u16>>> = (0..REGISTRY_KEY_COUNT)
        .map(|_| FxHashMap::default())
        .collect();
    for ((key, id), tags) in memberships {
        let bucket = &mut temp[key as usize];
        for tag in tags {
            bucket.entry(tag).or_default().push(id);
        }
    }
    let mut mask = 0u32;
    let mut out = Vec::with_capacity(REGISTRY_KEY_COUNT);
    for (idx, bucket) in temp.into_iter().enumerate() {
        if !bucket.is_empty() {
            mask |= 1u32 << (idx as u32);
        }
        let mut map: FxHashMap<Box<str>, TagIdSet> =
            FxHashMap::with_capacity_and_hasher(bucket.len(), Default::default());
        let mut max_id: Option<u16> = None;
        let mut tag_bloom = [0u64; TAG_BLOOM_WORDS];
        let mut all_ids: Vec<u16> = Vec::new();
        for (tag, mut ids) in bucket {
            ids.sort_unstable();
            ids.dedup();
            if let Some(&last) = ids.last() {
                max_id = Some(max_id.map_or(last, |m| m.max(last)));
            }
            all_ids.extend_from_slice(&ids);
            let (w1, m1, w2, m2) = tag_bloom_bits(&tag);
            tag_bloom[w1] |= m1;
            tag_bloom[w2] |= m2;
            map.insert(tag.into_boxed_str(), TagIdSet::from_sorted_dedup(ids));
        }
        let mut id_bits = match max_id {
            Some(m) => vec![0u64; (usize::from(m) >> 6) + 1].into_boxed_slice(),
            None => Box::new([]),
        };
        for id in all_ids {
            id_bits[(id as usize) >> 6] |= 1u64 << (id & 63);
        }
        out.push(KeyTagIndex {
            tags: map,
            id_bits,
            tag_bloom,
        });
    }
    (out.into_boxed_slice(), mask)
}

/// Publishes additions and removals against the generated memberships together.
pub fn set_with_removals(
    memberships: HashMap<(RegistryKey, u16), Vec<String>>,
    block_tags: BlockTags,
    removed: HashMap<(RegistryKey, u16), Vec<String>>,
) {
    let (added_by_key, added_mask) = invert_memberships(memberships);
    let (removed_by_key, removed_mask) = invert_memberships(removed);
    let mut resolved_block_tags: FxHashMap<Box<str>, Box<[u16]>> =
        FxHashMap::with_capacity_and_hasher(block_tags.len(), Default::default());
    for (tag, ids) in block_tags {
        resolved_block_tags.insert(tag.into_boxed_str(), ids.into_boxed_slice());
    }
    EXTRA.store(Some(Arc::new(Overlay {
        added_by_key,
        removed_by_key,
        block_tags: resolved_block_tags,
    })));
    ADDED_KEY_MASK.store(added_mask, Ordering::Release);
    REMOVED_KEY_MASK.store(removed_mask, Ordering::Release);
    EPOCH.fetch_add(1, Ordering::Release);
}

/// Whether a datapack removed a generated membership.
#[inline]
#[must_use]
pub fn is_removed(key: RegistryKey, id: u16, tag: &str) -> bool {
    if (REMOVED_KEY_MASK.load(Ordering::Acquire) & key_bit(key)) == 0 {
        return false;
    }
    with_overlay(|overlay| {
        overlay.is_some_and(|o| o.removed_by_key[key as usize].contains(id, tag))
    })
}

/// Fast path of [`is_removed`] for compile-time static tag names (`&'static Tag`).
#[inline]
#[must_use]
pub fn is_removed_static(key: RegistryKey, id: u16, tag: &'static str) -> bool {
    if (REMOVED_KEY_MASK.load(Ordering::Acquire) & key_bit(key)) == 0 {
        return false;
    }
    lookup_static(key, id, tag, true)
}

/// Whether a datapack added entry `id` of `key` to `tag` (`namespace:path`).
#[inline]
#[must_use]
pub fn contains(key: RegistryKey, id: u16, tag: &str) -> bool {
    if (ADDED_KEY_MASK.load(Ordering::Acquire) & key_bit(key)) == 0 {
        return false;
    }
    with_overlay(|overlay| overlay.is_some_and(|o| o.added_by_key[key as usize].contains(id, tag)))
}

/// Fast path of [`contains`] for compile-time static tag names (`&'static Tag`).
#[inline]
#[must_use]
pub fn contains_static(key: RegistryKey, id: u16, tag: &'static str) -> bool {
    if (ADDED_KEY_MASK.load(Ordering::Acquire) & key_bit(key)) == 0 {
        return false;
    }
    lookup_static(key, id, tag, false)
}

/// Whether an ordinary roll can acquire this enchantment on a plain Book.
/// This does not restrict eligible equipment, existing stored enchantments,
/// explicit enchantment commands or anvil transfers.
#[inline]
#[must_use]
pub fn allows_book_acquisition(enchantment: u16) -> bool {
    !contains_static(
        RegistryKey::Enchantment,
        enchantment,
        "moddedmc:enchanting/no_plain_book_acquisition",
    )
}

/// The entries of `key` that datapacks added to `tag` (`namespace:path`), in ID order.
#[must_use]
pub fn members(key: RegistryKey, tag: &str) -> Vec<u16> {
    if (ADDED_KEY_MASK.load(Ordering::Acquire) & key_bit(key)) == 0 {
        return Vec::new();
    }
    with_overlay(|overlay| {
        overlay
            .and_then(|o| o.added_by_key[key as usize].tags.get(tag))
            .map(|ids| ids.to_vec())
            .unwrap_or_default()
    })
}

/// Resolved runtime block tag, including known empty tags. Absent tags may be
/// looked up in generated data when no datapack snapshot has been published.
#[must_use]
pub fn block_tag_ids(tag: &str) -> Option<Vec<u16>> {
    let guard = EXTRA.load();
    guard
        .as_deref()
        .and_then(|overlay| overlay.block_tags.get(tag))
        .map(|ids| ids.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static OVERLAY_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn intrinsic_aqua_is_effective_but_not_a_saved_enchantment_or_additive_admission() {
        use crate::{Enchantment, item::Item, item_stack::ItemStack};

        static HELMET: Item = Item {
            id: Item::VANILLA_COUNT,
            registry_key: "example:intrinsic_aqua_test_helmet",
            ..Item::PAPER
        };
        let mut stack = ItemStack::new(1, &HELMET);
        let before = stack.write_item_stack_template();
        assert_eq!(stack.effective_enchantment_level(&Enchantment::AQUA_AFFINITY), 0);
        add_intrinsic_aqua_affinity(HELMET.registry_key.to_owned());
        add_enchantment_support(
            Enchantment::AQUA_AFFINITY.name.to_owned(),
            HELMET.registry_key.to_owned(),
            true,
        );
        assert_eq!(stack.get_enchantment_level(&Enchantment::AQUA_AFFINITY), 0);
        assert_eq!(stack.effective_enchantment_level(&Enchantment::AQUA_AFFINITY), 1);
        assert!(!stack.has_enchantments());
        assert!(!stack.has_foil());
        assert_eq!(stack.write_item_stack_template(), before);
        for primary in [false, true] {
            assert!(!effective_enchantment_admission(
                Enchantment::AQUA_AFFINITY.name,
                &HELMET,
                primary,
                true,
                || true,
            ));
            assert!(effective_enchantment_admission(
                Enchantment::RESPIRATION.name,
                &HELMET,
                primary,
                true,
                || true,
            ));
        }
        assert!(intrinsic_enchantment_level(&Item::IRON_HELMET, &Enchantment::AQUA_AFFINITY).is_none());

        // Preserve an already paid historical patch; gameplay fixes its level
        // and visits that enchantment only once, while saved extraction still sees it.
        stack.add_enchantment(&Enchantment::AQUA_AFFINITY, 2);
        stack.add_enchantment(&Enchantment::RESPIRATION, 1);
        let paid = stack.write_item_stack_template();
        assert_eq!(stack.get_enchantment_level(&Enchantment::AQUA_AFFINITY), 2);
        assert_eq!(stack.effective_enchantment_level(&Enchantment::AQUA_AFFINITY), 1);
        assert!(stack.has_foil());
        let mut effective = Vec::new();
        stack.visit_effective_enchantments(|enchantment, level| effective.push((enchantment.id, level)));
        assert_eq!(
            effective,
            vec![(Enchantment::RESPIRATION.id, 1), (Enchantment::AQUA_AFFINITY.id, 1)],
        );
        assert_eq!(stack.write_item_stack_template(), paid);
    }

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

    #[test]
    fn overlay_additions_removals_members_and_epoch_advance() {
        let _guard = OVERLAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = epoch();
        let mut added = HashMap::new();
        added.insert(
            (RegistryKey::Block, 42),
            vec!["example:spawnable".into(), "minecraft:fences".into()],
        );
        added.insert((RegistryKey::Block, 7), vec!["example:spawnable".into()]);
        let mut removed = HashMap::new();
        removed.insert((RegistryKey::Block, 9), vec!["minecraft:leaves".into()]);
        let mut block_tags = HashMap::new();
        block_tags.insert("example:spawnable".into(), vec![7, 42]);

        set_with_removals(added, block_tags, removed);

        assert!(epoch() > before);
        assert!(contains(RegistryKey::Block, 42, "minecraft:fences"));
        assert!(!contains(RegistryKey::Block, 42, "minecraft:doors"));
        assert!(!contains(RegistryKey::Fluid, 42, "minecraft:fences"));
        assert!(is_removed(RegistryKey::Block, 9, "minecraft:leaves"));
        assert!(!is_removed(RegistryKey::Block, 42, "minecraft:leaves"));
        assert_eq!(
            members(RegistryKey::Block, "example:spawnable"),
            vec![7, 42]
        );
        assert_eq!(block_tag_ids("example:spawnable"), Some(vec![7, 42]));

        set_with_removals(HashMap::new(), HashMap::new(), HashMap::new());
        assert!(!contains(RegistryKey::Block, 42, "minecraft:fences"));
    }

    #[test]
    fn overlay_index_and_epoch_refresh_are_exact() {
        let _guard = OVERLAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut added = HashMap::new();
        added.insert(
            (RegistryKey::Block, 7),
            vec!["mod:custom_a".to_owned(), "minecraft:logs".to_owned()],
        );
        added.insert((RegistryKey::Block, 513), vec!["mod:custom_b".to_owned()]);
        let mut removed = HashMap::new();
        removed.insert(
            (RegistryKey::Block, 42),
            vec!["minecraft:leaves".to_owned()],
        );

        set_with_removals(added, HashMap::new(), removed);

        assert!(contains(RegistryKey::Block, 7, "mod:custom_a"));
        assert!(contains(RegistryKey::Block, 7, "minecraft:logs"));
        assert!(contains(RegistryKey::Block, 513, "mod:custom_b"));
        assert!(!contains(RegistryKey::Block, 7, "mod:custom_b"));
        assert!(!contains(RegistryKey::Block, 8, "mod:custom_a"));
        assert!(!contains(RegistryKey::Block, 9999, "mod:custom_a"));
        assert!(!contains(RegistryKey::EntityType, 7, "mod:custom_a"));
        assert!(is_removed(RegistryKey::Block, 42, "minecraft:leaves"));
        assert!(!is_removed(RegistryKey::Block, 43, "minecraft:leaves"));
        assert_eq!(members(RegistryKey::Block, "mod:custom_a"), vec![7]);

        // Reload with new membership and confirm thread-local cache invalidates.
        let mut added2 = HashMap::new();
        added2.insert((RegistryKey::Block, 99), vec!["mod:reloaded".to_owned()]);
        set_with_removals(added2, HashMap::new(), HashMap::new());

        assert!(!contains(RegistryKey::Block, 7, "mod:custom_a"));
        assert!(!is_removed(RegistryKey::Block, 42, "minecraft:leaves"));
        assert!(contains(RegistryKey::Block, 99, "mod:reloaded"));

        // Reset clean
        set_with_removals(HashMap::new(), HashMap::new(), HashMap::new());
        assert!(!contains(RegistryKey::Block, 99, "mod:reloaded"));
    }
    #[test]
    fn static_cache_tracks_bitset_and_invalidates_on_epoch() {
        let _guard = OVERLAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut added = HashMap::new();
        // Dense + sparse IDs to exercise both Bitset and Small variants.
        for id in [1u16, 2, 63, 64, 65, 128, 255, 512, 1024, 4096] {
            added.insert((RegistryKey::Block, id), vec!["minecraft:logs".to_owned()]);
        }
        added.insert(
            (RegistryKey::Block, 9000),
            vec!["mod:sparse_only".to_owned()],
        );
        let mut removed = HashMap::new();
        removed.insert(
            (RegistryKey::Block, 12),
            vec!["minecraft:leaves".to_owned()],
        );
        set_with_removals(added, HashMap::new(), removed);

        // Repeated calls hit the TLS static cache.
        for _ in 0..3 {
            assert!(contains_static(RegistryKey::Block, 1, "minecraft:logs"));
            assert!(contains_static(RegistryKey::Block, 4096, "minecraft:logs"));
            assert!(!contains_static(RegistryKey::Block, 3, "minecraft:logs"));
            assert!(!contains_static(RegistryKey::Block, 9000, "minecraft:logs"));
            assert!(contains_static(RegistryKey::Block, 9000, "mod:sparse_only"));
            assert!(!contains_static(RegistryKey::Block, 1, "mod:absent_tag"));
            assert!(is_removed_static(
                RegistryKey::Block,
                12,
                "minecraft:leaves"
            ));
            assert!(!is_removed_static(
                RegistryKey::Block,
                13,
                "minecraft:leaves"
            ));
        }
        assert_eq!(
            members(RegistryKey::Block, "minecraft:logs"),
            vec![1, 2, 63, 64, 65, 128, 255, 512, 1024, 4096]
        );

        // Epoch update must invalidate cached pointers and reflect new overlay.
        let mut added2 = HashMap::new();
        added2.insert((RegistryKey::Block, 3), vec!["minecraft:logs".to_owned()]);
        set_with_removals(added2, HashMap::new(), HashMap::new());
        assert!(!contains_static(RegistryKey::Block, 1, "minecraft:logs"));
        assert!(contains_static(RegistryKey::Block, 3, "minecraft:logs"));
        assert!(!is_removed_static(
            RegistryKey::Block,
            12,
            "minecraft:leaves"
        ));

        set_with_removals(HashMap::new(), HashMap::new(), HashMap::new());
    }
}
