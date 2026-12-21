use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static CANONICAL_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

use bytes::BufMut;
use pumpkin_data::tracked_data::TrackedData;
use pumpkin_protocol::java::client::play::{Metadata, MetadataSerializer};
use pumpkin_util::version::JavaMinecraftVersion;

/// Fits inline inside the 24-byte `CanonicalBytes` enum (1 byte tag + 1 byte len + 22 bytes buf),
/// covering primitives, vectors, quaternions, and simple item stacks with zero heap allocation.
const INLINE_CANONICAL_CAP: usize = 22;

enum CanonicalBytes {
    Inline {
        len: u8,
        buf: [u8; INLINE_CANONICAL_CAP],
    },
    Heap(Box<[u8]>),
}

const _: () = assert!(std::mem::size_of::<CanonicalBytes>() == 24);

impl CanonicalBytes {
    #[inline]
    fn from_slice(slice: &[u8]) -> Self {
        if slice.len() <= INLINE_CANONICAL_CAP
            && let Ok(len) = u8::try_from(slice.len())
        {
            let mut buf = [0u8; INLINE_CANONICAL_CAP];
            buf[..slice.len()].copy_from_slice(slice);
            Self::Inline { len, buf }
        } else {
            Self::Heap(slice.into())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }
}

struct DataItem {
    canonical_bytes: CanonicalBytes,
    tracked: TrackedData,
    dirty: bool,
    is_default: bool,
}

fn push_boxed_item(slot: &mut Option<Box<[DataItem]>>, new_item: DataItem) {
    match slot.take() {
        None => *slot = Some(Box::new([new_item])),
        Some(existing) => {
            let mut vec = Vec::with_capacity(existing.len() + 1);
            vec.extend(existing.into_vec());
            vec.push(new_item);
            *slot = Some(vec.into_boxed_slice());
        }
    }
}

#[inline]
fn write_canonical_into<T: MetadataSerializer>(tracked: TrackedData, value: &T, buf: &mut Vec<u8>) {
    buf.clear();
    let meta = Metadata::new_raw(tracked.id, tracked.r#type, value);
    let _ = meta.write(buf, &pumpkin_data::packet::CURRENT_MC_VERSION);
}

pub struct SynchedEntityData {
    items: Mutex<Option<Box<[DataItem]>>>,
    is_dirty: AtomicBool,
}

impl Default for SynchedEntityData {
    fn default() -> Self {
        Self::new()
    }
}

impl SynchedEntityData {
    /// An empty tracker; values are added by [`Self::define`] and [`Self::set`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            items: Mutex::new(None),
            is_dirty: AtomicBool::new(false),
        }
    }

    /// Registers a tracked value with the default the client already assumes, so it
    /// is only sent once something actually sets it.
    pub fn define<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: TrackedData,
        value: T,
    ) {
        let canonical_bytes = CANONICAL_SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            write_canonical_into(tracked, &value, &mut scratch);
            CanonicalBytes::from_slice(&scratch)
        });
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let new_item = DataItem {
            canonical_bytes,
            tracked,
            dirty: false,
            is_default: true,
        };
        if let Some(existing) = items
            .as_deref_mut()
            .and_then(|slice| slice.iter_mut().find(|item| item.tracked == tracked))
        {
            *existing = new_item;
        } else {
            push_boxed_item(&mut items, new_item);
        }
    }

    /// Stores a tracked value and marks it dirty, returning whether it differs from
    /// the value that was already stored.
    pub fn set<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: TrackedData,
        value: T,
    ) -> bool {
        self.set_inner(tracked, &value, false)
    }

    /// Queues a metadata update even when its serialized value is unchanged.
    /// An unchanged default remains omitted from the initial tracking snapshot.
    pub fn set_force<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: TrackedData,
        value: T,
    ) {
        self.set_inner(tracked, &value, true);
    }

    fn set_inner<T: MetadataSerializer>(
        &self,
        tracked: TrackedData,
        value: &T,
        force: bool,
    ) -> bool {
        CANONICAL_SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            write_canonical_into(tracked, value, &mut scratch);

            let mut items = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(item) = items
                .as_deref_mut()
                .and_then(|slice| slice.iter_mut().find(|item| item.tracked == tracked))
            {
                if item.canonical_bytes.as_slice() == scratch.as_slice() {
                    if force {
                        item.dirty = true;
                        self.is_dirty.store(true, Ordering::Release);
                    }
                    return false;
                }
                item.canonical_bytes = CanonicalBytes::from_slice(&scratch);
                item.dirty = true;
                item.is_default = false;
            } else {
                push_boxed_item(
                    &mut items,
                    DataItem {
                        canonical_bytes: CanonicalBytes::from_slice(&scratch),
                        tracked,
                        dirty: true,
                        is_default: false,
                    },
                );
            }
            self.is_dirty.store(true, Ordering::Release);
            true
        })
    }

    /// Whether any value changed since the last [`Self::clear_dirty`].
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.is_dirty.load(Ordering::Acquire)
    }

    /// Serializes the values that changed since the last [`Self::clear_dirty`], or
    /// `None` when nothing changed.
    pub fn pack_dirty_for_version(&self, _version: &JavaMinecraftVersion) -> Option<Box<[u8]>> {
        if !self.is_dirty.load(Ordering::Acquire) {
            return None;
        }

        let items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let items = items.as_deref()?;
        let mut buf = Vec::new();
        let mut has_any = false;

        for item in items {
            if item.dirty {
                let bytes = item.canonical_bytes.as_slice();
                if !bytes.is_empty() {
                    buf.extend_from_slice(bytes);
                    has_any = true;
                }
            }
        }

        if !has_any {
            return None;
        }

        buf.put_u8(255);
        Some(buf.into_boxed_slice())
    }

    /// Serializes dirty values into `out` and marks every value as sent under a single lock.
    /// Returns `true` if at least one dirty entry was written (including the 0xFF terminator).
    pub fn pack_dirty_and_clear_into(&self, out: &mut Vec<u8>) -> bool {
        if !self.is_dirty.load(Ordering::Acquire) {
            return false;
        }
        out.clear();
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut has_any = false;
        if let Some(items) = items.as_deref_mut() {
            for item in items {
                if item.dirty {
                    item.dirty = false;
                    let bytes = item.canonical_bytes.as_slice();
                    if !bytes.is_empty() {
                        out.extend_from_slice(bytes);
                        has_any = true;
                    }
                }
            }
        }
        self.is_dirty.store(false, Ordering::Release);
        if has_any {
            out.put_u8(255);
        }
        has_any
    }

    /// Marks every value as sent.
    pub fn clear_dirty(&self) {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(items) = items.as_deref_mut() {
            for item in items {
                item.dirty = false;
            }
        }
        self.is_dirty.store(false, Ordering::Release);
    }

    /// Before publishing an entity, omit a value whose client default is
    /// sufficient. A viewer-specific projection must not be overwritten by
    /// the shared initial or dirty metadata packet.
    pub(crate) fn omit_before_tracking(&self, tracked: TrackedData) {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = items.take() {
            let mut vec = existing.into_vec();
            vec.retain(|item| item.tracked != tracked);
            if vec.is_empty() {
                self.is_dirty.store(false, Ordering::Release);
            } else {
                let any_dirty = vec.iter().any(|item| item.dirty);
                *items = Some(vec.into_boxed_slice());
                self.is_dirty.store(any_dirty, Ordering::Release);
            }
        }
    }

    /// Serializes every value that differs from the default the client assumes, or
    /// `None` when they are all still at their default.
    pub fn get_non_default_values_for_version(
        &self,
        _version: &JavaMinecraftVersion,
    ) -> Option<Box<[u8]>> {
        let items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let items = items.as_deref()?;
        let mut buf = Vec::new();
        let mut has_any = false;

        for item in items {
            if !item.is_default {
                let bytes = item.canonical_bytes.as_slice();
                if !bytes.is_empty() {
                    buf.extend_from_slice(bytes);
                    has_any = true;
                }
            }
        }

        if !has_any {
            return None;
        }

        buf.put_u8(255);
        Some(buf.into_boxed_slice())
    }
}
