use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{self, Relaxed},
};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use arc_swap::ArcSwap;
use bytes::{BufMut, Bytes};
use crossbeam::atomic::AtomicCell;
use dashmap::DashMap;
use pumpkin_data::chunk_view_lut::MAX_VIEW_DISTANCE;
use pumpkin_data::entity::EntityType;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::bedrock::client::CSetActorMotion;
use pumpkin_protocol::bedrock::client::level_event::CVibrationSignal;
use pumpkin_protocol::bedrock::client::move_actor_delta::{
    CMoveActorDelta, MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
    MOVE_ACTOR_DELTA_FLAG_HAS_X, MOVE_ACTOR_DELTA_FLAG_HAS_Y, MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
    MOVE_ACTOR_DELTA_FLAG_HAS_Z, MOVE_ACTOR_DELTA_FLAG_ON_GROUND,
};
use pumpkin_protocol::bedrock::client::remove_actor::CRemoveActor;
use pumpkin_protocol::bedrock::client::set_actor_data::{
    CSetActorData, PropertySyncData, SyncedActorDataList,
};
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::codec::{var_uint::VarUInt, var_ulong::VarULong};
use pumpkin_protocol::java::client::play::{
    CCustomPayload, CEntityPositionSync, CEntityVelocity, CHeadRot, CMoveMinecartAlongTrack,
    CProjectilePower, CRemoveEntities, CSetEntityMetadata, CSetEquipment, CSetPassengers,
    CUpdateEntityPos, CUpdateEntityPosRot, CUpdateEntityRot, Metadata, MinecartStep,
};
use pumpkin_protocol::serial::PacketRead;
use pumpkin_protocol::{BClientPacket, ClientPacket, Packet};
use pumpkin_util::GameMode;
use pumpkin_util::math::boundingbox::EntityDimensions;
use pumpkin_util::math::pack_degrees;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::decoration::item_frame::ItemFrameEntity;
use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase};
use crate::net::ClientPlatform;
use crate::net::java::JavaClient;
use crate::world::World;
use crate::world::chunker::get_view_distance;

const ENTITY_DIMENSIONS_CHANNEL: &str = "moddedmc:entity_dimensions";
/// Companion capability flag enabling client-side spin overlays and constant-velocity
/// `CUpdateEntityPos` prediction.
pub const COMPACT_ENTITY_ANIMATION_FLAG: u32 = 4096;

type PairingHook = fn(&JavaClient, &dyn EntityBase);
static PAIRING_HOOK: OnceLock<PairingHook> = OnceLock::new();

/// Send extension data after the spawn and metadata packets for each new viewer.
/// The hook may enqueue packets for negotiated features, but must not mutate tracking.
pub fn install_java_pairing_hook(hook: PairingHook) -> bool {
    PAIRING_HOOK.set(hook).is_ok()
}

fn encode_entity_dimensions(id: i32, uuid: Uuid, size: EntityDimensions) -> [u8; 33] {
    let mut body = [0; 33];
    let mut writer = body.as_mut_slice();
    writer.put_u8(1); // Version
    writer.put_i32(id);
    writer.put_slice(uuid.as_bytes());
    writer.put_f32(size.width);
    writer.put_f32(size.height);
    writer.put_f32(size.eye_height);
    body
}
/// Vanilla `ServerEntity.sendChanges`: framed maps are synced every 10 tracker ticks.
const ITEM_FRAME_MAP_UPDATE_INTERVAL: u32 = 10;

/// Vanilla `VecDeltaCodec.encode`: Java `Math.round` on the 1/4096
fn encode_pos(value: f64) -> i64 {
    (value * 4096.0 + 0.5).floor() as i64
}

/// Vanilla `ServerEntity.sendChanges` packet choice.
#[derive(Clone, Copy)]
enum MoveSync {
    Pos(Vector3<i16>),
    Rot,
    PosRot(Vector3<i16>),
    Absolute,
}

impl MoveSync {
    const fn sends_position(self) -> bool {
        !matches!(self, Self::Rot)
    }

    const fn sends_rotation(self) -> bool {
        !matches!(self, Self::Pos(_))
    }
}

#[derive(Clone, Copy)]
struct PlayerViewSnapshot<'a> {
    player: &'a Arc<Player>,
    entity_id: i32,
    pos: Vector3<f64>,
    watched: Cylindrical,
    view_distance: i32,
}

const SMALL_SEEN_BY_LIMIT: usize = 16;

#[derive(Default)]
enum SeenBy {
    #[default]
    Empty,
    One(Uuid, Arc<Player>),
    Small(Vec<(Uuid, Arc<Player>)>),
    Large(Box<FxHashMap<Uuid, Arc<Player>>>),
}

enum SeenByValues<'a> {
    Empty,
    One(Option<&'a Arc<Player>>),
    Small(std::slice::Iter<'a, (Uuid, Arc<Player>)>),
    Large(std::collections::hash_map::Values<'a, Uuid, Arc<Player>>),
}

impl Clone for SeenByValues<'_> {
    fn clone(&self) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::One(player) => Self::One(*player),
            Self::Small(iter) => Self::Small(iter.clone()),
            Self::Large(iter) => Self::Large(iter.clone()),
        }
    }
}

impl<'a> Iterator for SeenByValues<'a> {
    type Item = &'a Arc<Player>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(player) => player.take(),
            Self::Small(iter) => iter.next().map(|(_, player)| player),
            Self::Large(iter) => iter.next(),
        }
    }
}

impl SeenBy {
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_, _) => false,
            Self::Small(entries) => entries.is_empty(),
            Self::Large(map) => map.is_empty(),
        }
    }

    fn get(&self, uuid: &Uuid) -> Option<&Arc<Player>> {
        match self {
            Self::Empty => None,
            Self::One(id, player) => (id == uuid).then_some(player),
            Self::Small(entries) => entries
                .iter()
                .find(|(id, _)| id == uuid)
                .map(|(_, player)| player),
            Self::Large(map) => map.get(uuid),
        }
    }

    fn contains_key(&self, uuid: &Uuid) -> bool {
        self.get(uuid).is_some()
    }

    fn insert(&mut self, uuid: Uuid, player: Arc<Player>) -> Option<Arc<Player>> {
        match self {
            Self::Empty => {
                *self = Self::One(uuid, player);
                None
            }
            Self::One(existing_id, existing_player) => {
                if *existing_id == uuid {
                    return Some(std::mem::replace(existing_player, player));
                }
                if let Self::One(old_id, old_player) = std::mem::take(self) {
                    *self = Self::Small(vec![(old_id, old_player), (uuid, player)]);
                }
                None
            }
            Self::Small(entries) => {
                if let Some((_, existing)) = entries.iter_mut().find(|(id, _)| *id == uuid) {
                    return Some(std::mem::replace(existing, player));
                }
                if entries.len() < SMALL_SEEN_BY_LIMIT {
                    entries.push((uuid, player));
                    return None;
                }
                let mut map = FxHashMap::with_capacity_and_hasher(
                    entries.len() + 1,
                    rustc_hash::FxBuildHasher,
                );
                for (id, existing) in entries.drain(..) {
                    map.insert(id, existing);
                }
                map.insert(uuid, player);
                *self = Self::Large(Box::new(map));
                None
            }
            Self::Large(map) => map.insert(uuid, player),
        }
    }

    fn remove(&mut self, uuid: &Uuid) -> Option<Arc<Player>> {
        match self {
            Self::Empty => None,
            Self::One(existing_id, _) => {
                if existing_id != uuid {
                    return None;
                }
                match std::mem::take(self) {
                    Self::One(_, removed) => Some(removed),
                    _ => None,
                }
            }
            Self::Small(entries) => {
                let pos = entries.iter().position(|(id, _)| id == uuid)?;
                let (_, removed) = entries.swap_remove(pos);
                match entries.len() {
                    0 => *self = Self::Empty,
                    1 => {
                        if let Some((last_id, last_player)) = entries.pop() {
                            *self = Self::One(last_id, last_player);
                        }
                    }
                    _ => {}
                }
                Some(removed)
            }
            Self::Large(map) => {
                let removed = map.remove(uuid);
                if map.is_empty() {
                    *self = Self::Empty;
                }
                removed
            }
        }
    }

    fn values(&self) -> SeenByValues<'_> {
        match self {
            Self::Empty => SeenByValues::Empty,
            Self::One(_, player) => SeenByValues::One(Some(player)),
            Self::Small(entries) => SeenByValues::Small(entries.iter()),
            Self::Large(map) => SeenByValues::Large(map.values()),
        }
    }
}

/// Replaceable metadata belongs to one pairing. A new pairing gets a complete
/// snapshot from `AddActor`, even if the previous client rejected an update.
#[derive(Default)]
pub(crate) struct PendingActorData {
    updates: Mutex<FxHashMap<Uuid, PendingUpdate>>,
}

struct PendingUpdate {
    viewer: std::sync::Weak<BedrockPairing>,
    packet: Arc<CSetActorData>,
    retries: u8,
    skip_ticks: u8,
}

impl PendingActorData {
    fn updates(&self) -> std::sync::MutexGuard<'_, FxHashMap<Uuid, PendingUpdate>> {
        self.updates.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn retry(&self, world: &World, id: i32) {
        if self.updates().is_empty() {
            return;
        }
        if let Some(tracked) = world.entity_tracker.get_tracked_entity(id) {
            self.send(&tracked, None);
        } else {
            self.updates().clear();
        }
    }

    pub(crate) fn send(&self, tracked: &TrackedEntity, data: Option<&SyncedActorDataList>) {
        let packet_for = |actor_data| {
            Arc::new(CSetActorData {
                target_runtime_id: VarULong(tracked.entity_id as u64),
                actor_data,
                synced_properties: PropertySyncData::default(),
                tick: VarULong(0),
            })
        };
        let fresh = data.cloned().map(packet_for);
        let viewers = tracked.bedrock_viewers();
        let mut pending = self.updates();
        pending.retain(|_, entry| entry.viewer.strong_count() > 0);
        let mut sends = Vec::new();
        for viewer in viewers {
            let id = viewer.player.gameprofile.id;
            let spawn_queued = viewer.bedrock_spawn_queued.load(Ordering::Acquire);
            let pairing = Arc::downgrade(&viewer);
            let previous = pending
                .get_mut(&id)
                .filter(|old| old.viewer.ptr_eq(&pairing));
            let packet = if let Some(fresh) = &fresh {
                let packet = previous.map_or_else(
                    || fresh.clone(),
                    |old| {
                        let mut merged = old.packet.actor_data.clone();
                        merged.0.extend(fresh.actor_data.0.clone());
                        packet_for(merged)
                    },
                );
                pending.insert(
                    id,
                    PendingUpdate {
                        viewer: pairing,
                        packet: packet.clone(),
                        retries: 0,
                        skip_ticks: 0,
                    },
                );
                packet
            } else if let Some(old) = previous {
                if !spawn_queued {
                    continue;
                }
                // Retry promptly after transient rejection. A persistent veto
                // should cost at most one attempt per second after two retries.
                if old.skip_ticks > 0 {
                    old.skip_ticks -= 1;
                    continue;
                }
                old.retries = old.retries.saturating_add(1);
                if old.retries >= 2 {
                    old.skip_ticks = 19;
                }
                old.packet.clone()
            } else {
                continue;
            };
            // An AddActor observer can synchronously publish newer metadata.
            // Keep it pending until this pairing has actually queued the actor.
            if spawn_queued {
                sends.push((viewer, packet));
            }
        }
        drop(pending);
        for (viewer, packet) in sends {
            let id = viewer.player.gameprofile.id;
            let current = |updates: &FxHashMap<Uuid, PendingUpdate>| {
                updates
                    .get(&id)
                    .is_some_and(|update| Arc::ptr_eq(&update.packet, &packet))
            };
            if !current(&self.updates()) {
                continue;
            }
            // Observers run before the guard is acquired. A nested update
            // supersedes the older packet through enqueue and acknowledgment.
            let sent = tracked.send_bedrock_viewer(&viewer, packet.as_ref(), || {
                let updates = self.updates();
                current(&updates).then_some(updates)
            });
            if sent {
                let mut updates = self.updates();
                if current(&updates) {
                    updates.remove(&id);
                }
            }
        }
    }
}

struct BedrockPairing {
    bedrock_spawn_queued: AtomicBool,
    player: Arc<Player>,
}

struct BedrockSyncState {
    // Keep pairing generations off the Java tracker and its inline viewer list.
    pairings: RwLock<FxHashMap<Uuid, Arc<BedrockPairing>>>,
    pos: AtomicCell<Vector3<f64>>,
    /// Packed pitch, yaw, head yaw (`[u8; 3]` in low 24 bits).
    rot: AtomicU32,
}

const TRACKED_FLAG_POS_DIRTY: u8 = 1 << 0;
const TRACKED_FLAG_WAS_ON_GROUND: u8 = 1 << 1;
const TRACKED_FLAG_WAS_RIDING: u8 = 1 << 2;
const TRACKED_FLAG_LAST_POS_ON_GROUND: u8 = 1 << 3;
const TRACKED_FLAG_POS_HAS_DELTA_DRIFT: u8 = 1 << 4;
const TRACKED_FLAG_SLEEPING: u8 = 1 << 5;

pub struct TrackedEntity {
    pub entity: Arc<dyn EntityBase>,
    pub entity_id: i32,
    pub tracking_range: u32,
    pub update_interval: u32,
    pub track_deltas: bool,
    seen_by: RwLock<SeenBy>,
    viewer_count: AtomicU32,
    /// Bedrock players in `seen_by`.
    bedrock_watchers: AtomicU32,
    pub(crate) last_section_pos: AtomicI64,
    /// Packed boolean flags (`TRACKED_FLAG_*`) for lock-free single-load checks and compact layout.
    flags: AtomicU8,
    tick_count: AtomicU32,
    teleport_delay: AtomicU32,
    /// Packed `[i16; 3]` delta (low 48 bits) for lock-free reads/writes.
    last_pos_delta: AtomicU64,
    pos_delta_streak: AtomicU8,
    last_move_tick: AtomicU32,
    predicted_pos_ticks: AtomicU8,
    /// Slot index in `EntityTracker::active_list`, or `usize::MAX` when not in `active_list`.
    active_slot: AtomicUsize,
    bedrock_sync: std::sync::OnceLock<Box<BedrockSyncState>>,
}

#[inline]
const fn pack_pos_delta(delta: [i16; 3]) -> u64 {
    let [x0, x1] = delta[0].to_le_bytes();
    let [y0, y1] = delta[1].to_le_bytes();
    let [z0, z1] = delta[2].to_le_bytes();
    u64::from_le_bytes([x0, x1, y0, y1, z0, z1, 0, 0])
}

#[inline]
const fn unpack_pos_delta(packed: u64) -> [i16; 3] {
    let [x0, x1, y0, y1, z0, z1, _, _] = packed.to_le_bytes();
    [
        i16::from_le_bytes([x0, x1]),
        i16::from_le_bytes([y0, y1]),
        i16::from_le_bytes([z0, z1]),
    ]
}

#[inline]
const fn pack_bedrock_rot(rot: [u8; 3]) -> u32 {
    u32::from_le_bytes([rot[0], rot[1], rot[2], 0])
}

#[inline]
const fn unpack_bedrock_rot(packed: u32) -> [u8; 3] {
    let [pitch, yaw, head_yaw, _] = packed.to_le_bytes();
    [pitch, yaw, head_yaw]
}

impl TrackedEntity {
    fn player_list_entries(mut payload: &[u8]) -> Option<impl Iterator<Item = (u8, Uuid, &[u8])>> {
        use pumpkin_protocol::codec::var_uint::VarUInt;
        if VarUInt::read(&mut payload).ok()?.0 as i32
            != <pumpkin_protocol::bedrock::client::player_list::CPlayerList as pumpkin_protocol::packet::Packet>::PACKET_ID
        {
            return None;
        }
        let count = VarUInt::read(&mut payload).ok()?.0;
        Some((0..count).map_while(move |_| {
            let start = payload;
            let (action, uuid) =
                pumpkin_protocol::bedrock::client::player_list::CPlayerList::read_entry_key(
                    &mut payload,
                )?;
            Some((action, uuid, &start[..start.len() - payload.len()]))
        }))
    }

    /// Drops `uuid`'s `action` entry from a queued Bedrock player-list packet.
    pub(super) fn without_list_entry(
        data: bytes::Bytes,
        uuid: Uuid,
        action: u8,
    ) -> Option<bytes::Bytes> {
        use pumpkin_protocol::codec::var_uint::VarUInt;
        use pumpkin_protocol::serial::PacketWrite as _;
        let listed = Self::player_list_entries(&data)
            .is_some_and(|mut entries| entries.any(|(kind, id, _)| kind == action && id == uuid));
        if !listed {
            return Some(data);
        }
        let mut kept = Vec::new();
        let mut count = 0;
        for (kind, id, entry) in Self::player_list_entries(&data)? {
            if kind != action || id != uuid {
                kept.extend_from_slice(entry);
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let mut packet = Vec::new();
        VarUInt(<pumpkin_protocol::bedrock::client::player_list::CPlayerList as pumpkin_protocol::packet::Packet>::PACKET_ID as u32)
            .write(&mut packet)
            .ok()?;
        VarUInt(count).write(&mut packet).ok()?;
        packet.extend(kept);
        Some(packet.into())
    }

    #[must_use]
    pub fn new(
        entity: Arc<dyn EntityBase>,
        range: u32,
        update_interval: u32,
        track_deltas: bool,
    ) -> Self {
        let base = entity.get_entity();
        let entity_id = base.entity_id;
        let pos = base.pos.load();
        let on_ground = base.on_ground.load(Relaxed);
        let rot = [
            pack_degrees(base.pitch.load()),
            pack_degrees(base.yaw.load()),
            pack_degrees(base.head_yaw.load()),
        ];
        // Vanilla `ServerEntity` ctor: sync state starts at the current values.
        base.last_sent_pos.store(pos);
        base.last_sent_velocity.store(base.velocity.load());
        base.last_sent_pitch.store(rot[0], Relaxed);
        base.last_sent_yaw.store(rot[1], Relaxed);
        base.last_sent_head_yaw.store(rot[2], Relaxed);
        let last_section_pos = base.packed_section_pos.load(Relaxed);
        Self {
            entity,
            entity_id,
            tracking_range: range,
            update_interval,
            track_deltas,
            seen_by: RwLock::default(),
            viewer_count: AtomicU32::new(0),
            bedrock_watchers: AtomicU32::new(0),
            last_section_pos: AtomicI64::new(last_section_pos),
            flags: AtomicU8::new(if on_ground {
                TRACKED_FLAG_WAS_ON_GROUND | TRACKED_FLAG_LAST_POS_ON_GROUND
            } else {
                0
            }),
            tick_count: AtomicU32::new(0),
            teleport_delay: AtomicU32::new(0),
            last_pos_delta: AtomicU64::new(0),
            pos_delta_streak: AtomicU8::new(0),
            last_move_tick: AtomicU32::new(u32::MAX),
            predicted_pos_ticks: AtomicU8::new(0),
            active_slot: AtomicUsize::new(usize::MAX),
            bedrock_sync: std::sync::OnceLock::new(),
        }
    }

    #[must_use]
    pub fn has_bedrock_watchers(&self) -> bool {
        self.bedrock_watchers.load(Relaxed) > 0
    }

    fn bedrock_sync_or_init(&self, entity: &Entity) -> &BedrockSyncState {
        self.bedrock_sync.get_or_init(|| {
            Box::new(BedrockSyncState {
                pairings: RwLock::default(),
                pos: AtomicCell::new(self.entity.bedrock_pos()),
                rot: AtomicU32::new(pack_bedrock_rot([
                    pack_degrees(entity.pitch.load()),
                    pack_degrees(entity.yaw.load()),
                    pack_degrees(entity.head_yaw.load()),
                ])),
            })
        })
    }

    #[must_use]
    pub fn has_viewers(&self) -> bool {
        self.viewer_count.load(Relaxed) > 0
    }

    #[must_use]
    pub fn is_seen_by(&self, uuid: &Uuid) -> bool {
        if self.viewer_count.load(Relaxed) == 0 {
            return false;
        }
        self.seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(uuid)
    }

    /// Visits every player currently tracking this entity under a single read lock,
    /// returning immediately via a relaxed atomic load when there are no viewers.
    pub fn for_each_viewer(&self, mut f: impl FnMut(Uuid, &Arc<Player>)) {
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*seen_by {
            SeenBy::Empty => {}
            SeenBy::One(id, player) => f(*id, player),
            SeenBy::Small(entries) => {
                for (id, player) in entries {
                    f(*id, player);
                }
            }
            SeenBy::Large(map) => {
                for (id, player) in map.iter() {
                    f(*id, player);
                }
            }
        }
    }

    /// Send an immediate absolute position and rebase subsequent movement deltas.
    pub(crate) fn sync_teleport_position(&self, world: &World) {
        let entity = self.entity.get_entity();
        let yaw = pack_degrees(entity.yaw.load());
        let pitch = pack_degrees(entity.pitch.load());
        self.send_move(entity, MoveSync::Absolute, yaw, pitch, 0, world);
        entity.last_sent_pos.store(entity.pos.load());
        entity.last_sent_yaw.store(yaw, Relaxed);
        entity.last_sent_pitch.store(pitch, Relaxed);
        self.set_flag(
            TRACKED_FLAG_WAS_ON_GROUND,
            entity.on_ground.load(Relaxed),
            Relaxed,
        );
        self.teleport_delay.store(0, Relaxed);
    }

    #[inline]
    fn flag(&self, bit: u8, order: Ordering) -> bool {
        (self.flags.load(order) & bit) != 0
    }

    #[inline]
    fn set_flag(&self, bit: u8, value: bool, order: Ordering) {
        if value {
            self.flags.fetch_or(bit, order);
        } else {
            self.flags.fetch_and(!bit, order);
        }
    }

    #[inline]
    fn test_and_set_flag(&self, bit: u8, order: Ordering) -> bool {
        (self.flags.fetch_or(bit, order) & bit) != 0
    }

    #[inline]
    fn test_and_clear_flag(&self, bit: u8, order: Ordering) -> bool {
        (self.flags.fetch_and(!bit, order) & bit) != 0
    }

    /// Vanilla `ServerEntity.sendChanges`. Non-player entities only.
    /// Packs and broadcasts dirty `synched_data` directly to this tracked entity's
    /// viewers (and self if player) using a thread-local scratch buffer, avoiding
    /// `world.load()`, `entity_tracker` `DashMap` lookups, and per-packet heap allocations.
    pub fn send_dirty_entity_data(&self, entity: &Entity, world: &World) {
        if !entity.synched_data.is_dirty() {
            return;
        }
        let self_player = self.entity.get_player();
        if self_player.is_none() && self.viewer_count.load(Relaxed) == 0 {
            entity.synched_data.clear_dirty();
            return;
        }
        std::thread_local! {
            static TRACKER_META_SCRATCH: std::cell::RefCell<Vec<u8>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        TRACKER_META_SCRATCH.with(|cell| {
            let mut buf = cell.borrow_mut();
            if entity.synched_data.pack_dirty_and_clear_into(&mut buf) {
                let packet = pumpkin_protocol::java::client::play::CSetEntityMetadataRef::new(
                    VarInt(self.entity_id),
                    &buf,
                );
                self.send_to_tracking_players(&packet, world);
                if let Some(player) = self_player {
                    player.try_send_client_packet(&packet);
                }
            }
        });
    }

    #[expect(clippy::too_many_lines)]
    pub fn send_changes(&self, world: &World) {
        let entity = self.entity.get_entity();
        if entity.internal_flag(
            crate::entity::INTERNAL_FLAG_NATIVE_DIMENSIONS_DIRTY,
            Ordering::Acquire,
        ) && entity.clear_internal_flag(
            crate::entity::INTERNAL_FLAG_NATIVE_DIMENSIONS_DIRTY,
            Ordering::AcqRel,
        ) {
            let body = self.entity_dimensions_payload();
            self.send_to_tracking_players(
                &CCustomPayload::new(ENTITY_DIMENSIONS_CHANNEL, &body),
                world,
            );
        }
        self.send_bedrock_move(entity, world);
        let tick = self.tick_count.fetch_add(1, Relaxed);
        if tick.is_multiple_of(ITEM_FRAME_MAP_UPDATE_INTERVAL)
            && let Some(frame) = self.entity.cast_any().downcast_ref::<ItemFrameEntity>()
        {
            frame.send_map_data(world);
        }
        let needs_sync = entity.velocity_dirty.load(Relaxed)
            && entity.velocity_dirty.swap(false, Ordering::SeqCst);
        // Head yaw stays live every tick, only position/rotation sync uses vanilla update_interval.
        if tick.is_multiple_of(self.update_interval.max(1))
            || needs_sync
            || entity.synched_data.is_dirty()
            || (self.pos_delta_streak.load(Relaxed) >= 2
                && self.all_viewers_have_flag(COMPACT_ENTITY_ANIMATION_FLAG))
        {
            let yaw = pack_degrees(entity.yaw.load());
            let pitch = pack_degrees(entity.pitch.load());
            let rot_changed = yaw != entity.last_sent_yaw.load(Relaxed)
                || pitch != entity.last_sent_pitch.load(Relaxed);

            if entity.internal_flag(crate::entity::INTERNAL_FLAG_HAS_VEHICLE, Relaxed) {
                self.stop_predicted_pos(entity, world);
                self.set_flag(TRACKED_FLAG_POS_HAS_DELTA_DRIFT, false, Relaxed);
                if rot_changed {
                    self.send_move(entity, MoveSync::Rot, yaw, pitch, tick, world);
                    entity.last_sent_yaw.store(yaw, Relaxed);
                    entity.last_sent_pitch.store(pitch, Relaxed);
                }
                entity.last_sent_pos.store(entity.pos.load());
                self.send_dirty_entity_data(entity, world);
                self.set_flag(TRACKED_FLAG_WAS_RIDING, true, Relaxed);
            } else if let Some(steps) = self.entity.minecart_lerp_steps() {
                self.stop_predicted_pos(entity, world);
                self.set_flag(TRACKED_FLAG_POS_HAS_DELTA_DRIFT, false, Relaxed);
                self.send_minecart_steps(entity, steps, tick, rot_changed, world);
                entity.last_sent_yaw.store(yaw, Relaxed);
                entity.last_sent_pitch.store(pitch, Relaxed);
            } else {
                let pos = entity.pos.load();
                let sync = self.pick_move(entity, pos, tick, rot_changed);
                if needs_sync || self.track_deltas || entity.is_fall_flying() {
                    self.send_motion(
                        entity,
                        world,
                        needs_sync || entity.is_fall_flying(),
                        entity.is_fall_flying(),
                    );
                }
                let mut sent_pos = pos;
                if let Some(sync) = sync {
                    if let Some(predicted) = self.send_move(entity, sync, yaw, pitch, tick, world) {
                        sent_pos = predicted;
                    }
                } else {
                    self.stop_predicted_pos(entity, world);
                }
                self.send_dirty_entity_data(entity, world);
                if let Some(sync) = sync {
                    if sync.sends_position() {
                        entity.last_sent_pos.store(sent_pos);
                    }
                    if sync.sends_rotation() {
                        entity.last_sent_yaw.store(yaw, Relaxed);
                        entity.last_sent_pitch.store(pitch, Relaxed);
                    }
                }
                self.set_flag(TRACKED_FLAG_WAS_RIDING, false, Relaxed);
            }
        }

        // Vanilla `ServerEntity.sendChanges`: after the needsSync block, `syncVelocity`
        // (`hurtMarked`) sends motion to tracking players (and self, for players).
        if entity.sync_velocity.load(Relaxed) && entity.sync_velocity.swap(false, Ordering::SeqCst)
        {
            self.send_motion(entity, world, true, true);
        }

        // Java `CHeadRot` is per-tick (matches Vanilla `ServerEntity.sendChanges`).
        // Bedrock watchers of this entity get head yaw from `send_bedrock_move` (`MoveActorDelta`).
        let raw_head_yaw = entity.head_yaw.load();
        let head_yaw = if raw_head_yaw == 0.0 {
            0
        } else {
            pack_degrees(raw_head_yaw)
        };
        if head_yaw != entity.last_sent_head_yaw.load(Relaxed) {
            self.send_to_tracking_players(&CHeadRot::new(VarInt(self.entity_id), head_yaw), world);
            entity.last_sent_head_yaw.store(head_yaw, Relaxed);
        }

        if entity.is_sleeping() && self.can_enter_tracker_sleep(entity) {
            if !self.test_and_set_flag(TRACKED_FLAG_SLEEPING, Ordering::AcqRel) {
                world.entity_tracker.remove_active_if_sleeping(self);
            }
        } else if self.flag(TRACKED_FLAG_SLEEPING, Ordering::Acquire) {
            self.set_flag(TRACKED_FLAG_SLEEPING, false, Ordering::Release);
            world.entity_tracker.wake_entity(self.entity_id);
        }
    }

    #[inline]
    fn can_enter_tracker_sleep(&self, entity: &Entity) -> bool {
        if self.bedrock_watchers.load(Relaxed) != 0
            || entity.has_any_internal_flag(
                crate::entity::INTERNAL_FLAG_NATIVE_DIMENSIONS_DIRTY
                    | crate::entity::INTERNAL_FLAG_HAS_VEHICLE,
                Relaxed,
            )
            || entity.velocity_dirty.load(Relaxed)
            || entity.sync_velocity.load(Relaxed)
            || entity.synched_data.is_dirty()
            || {
                let flags = self.flags.load(Relaxed);
                (flags
                    & (TRACKED_FLAG_POS_DIRTY
                        | TRACKED_FLAG_POS_HAS_DELTA_DRIFT
                        | TRACKED_FLAG_WAS_RIDING))
                    != 0
                    || ((flags & TRACKED_FLAG_WAS_ON_GROUND) != 0) != entity.on_ground.load(Relaxed)
            }
            || self.pos_delta_streak.load(Relaxed) != 0
            || self.predicted_pos_ticks.load(Relaxed) != 0
            || self.last_section_pos.load(Relaxed) != entity.packed_section_pos.load(Relaxed)
            || entity.velocity.load() != Vector3::default()
        {
            return false;
        }
        let pos = entity.pos.load();
        let base = entity.last_sent_pos.load();
        if (pos - base).length_squared() >= f64::from(7.629_394_5e-6f32) {
            return false;
        }
        pack_degrees(entity.yaw.load()) == entity.last_sent_yaw.load(Relaxed)
            && pack_degrees(entity.pitch.load()) == entity.last_sent_pitch.load(Relaxed)
            && pack_degrees(entity.head_yaw.load()) == entity.last_sent_head_yaw.load(Relaxed)
    }

    #[inline]
    fn is_tracker_sleeping(&self) -> bool {
        let flags = self.flags.load(Ordering::Acquire);
        if (flags & TRACKED_FLAG_SLEEPING) == 0 {
            return false;
        }
        let entity = self.entity.get_entity();
        if !entity.is_sleeping()
            || (flags & TRACKED_FLAG_POS_DIRTY) != 0
            || entity.synched_data.is_dirty()
            || entity.velocity_dirty.load(Relaxed)
            || entity.sync_velocity.load(Relaxed)
            || entity.internal_flag(
                crate::entity::INTERNAL_FLAG_NATIVE_DIMENSIONS_DIRTY,
                Relaxed,
            )
        {
            self.set_flag(TRACKED_FLAG_SLEEPING, false, Ordering::Release);
            return false;
        }
        true
    }

    fn entity_dimensions_payload(&self) -> [u8; 33] {
        let entity = self.entity.get_entity();
        encode_entity_dimensions(
            self.entity_id,
            entity.entity_uuid,
            entity.entity_dimension.load(),
        )
    }

    fn pick_move(
        &self,
        entity: &Entity,
        pos: Vector3<f64>,
        tick: u32,
        rot_changed: bool,
    ) -> Option<MoveSync> {
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let base = entity.last_sent_pos.load();
        let pos_moved = (pos - base).length_squared() >= f64::from(7.629_394_5e-6f32);
        let send_pos = pos_moved || tick.is_multiple_of(60);
        let delta = match (
            i16::try_from(encode_pos(pos.x) - encode_pos(base.x)),
            i16::try_from(encode_pos(pos.y) - encode_pos(base.y)),
            i16::try_from(encode_pos(pos.z) - encode_pos(base.z)),
        ) {
            (Ok(x), Ok(y), Ok(z)) => Some(Vector3::new(x, y, z)),
            _ => None,
        };
        let on_ground = entity.on_ground.load(Relaxed);
        let is_arrow = [
            &EntityType::ARROW,
            &EntityType::SPECTRAL_ARROW,
            &EntityType::TRIDENT,
        ]
        .contains(&entity.entity_type);

        let flags = self.flags.load(Relaxed);
        let has_delta_drift = (flags & TRACKED_FLAG_POS_HAS_DELTA_DRIFT) != 0;
        let was_riding = (flags & TRACKED_FLAG_WAS_RIDING) != 0;
        let was_on_ground = (flags & TRACKED_FLAG_WAS_ON_GROUND) != 0;
        let flush_sleep_drift = entity.is_sleeping() && has_delta_drift;

        match delta {
            Some(delta)
                if !flush_sleep_drift
                    && !entity.requires_precise_position.load(Relaxed)
                    && teleport_delay <= 400
                    && !was_riding
                    && was_on_ground == on_ground =>
            {
                if (send_pos && rot_changed) || is_arrow {
                    Some(MoveSync::PosRot(delta))
                } else if send_pos {
                    if !pos_moved
                        && delta == Vector3::new(0, 0, 0)
                        && self.pos_delta_streak.load(Relaxed) == 0
                    {
                        None
                    } else {
                        Some(MoveSync::Pos(delta))
                    }
                } else if rot_changed {
                    Some(MoveSync::Rot)
                } else {
                    None
                }
            }
            _ => {
                let stationary_keepalive = !flush_sleep_drift
                    && !entity.requires_precise_position.load(Relaxed)
                    && teleport_delay > 400
                    && !was_riding
                    && was_on_ground == on_ground
                    && !pos_moved
                    && !rot_changed
                    && !has_delta_drift
                    && self.pos_delta_streak.load(Relaxed) == 0
                    && entity.velocity.load() == Vector3::default();
                self.set_flag(TRACKED_FLAG_WAS_ON_GROUND, on_ground, Relaxed);
                self.teleport_delay.store(0, Relaxed);
                if stationary_keepalive {
                    None
                } else {
                    Some(MoveSync::Absolute)
                }
            }
        }
    }

    /// Vanilla `handleMinecartPosRot`: experimental carts move along their track steps.
    fn send_minecart_steps(
        &self,
        entity: &Entity,
        steps: &Mutex<Vec<MinecartStep>>,
        tick: u32,
        rot_changed: bool,
        world: &World,
    ) {
        self.send_dirty_entity_data(entity, world);
        let pos = entity.pos.load();
        let steps = std::mem::take(&mut *steps.lock().unwrap_or_else(PoisonError::into_inner));
        let id = VarInt(self.entity_id);
        if steps.is_empty() {
            let velocity = entity.velocity.load();
            // Vanilla never updates `lastSentMovement` here.
            let velocity_changed =
                velocity.squared_distance_to_vec(&entity.last_sent_velocity.load()) > 1.0e-7;
            let pos_changed = (pos - entity.last_sent_pos.load()).length_squared()
                >= f64::from(7.629_394_5e-6f32);
            if pos_changed || tick.is_multiple_of(60) || rot_changed || velocity_changed {
                let step = MinecartStep {
                    position: pos,
                    movement: velocity,
                    yaw: entity.yaw.load(),
                    pitch: entity.pitch.load(),
                    weight: 1.0,
                };
                self.send_to_tracking_players(&CMoveMinecartAlongTrack::new(id, &[step]), world);
            }
        } else {
            self.send_to_tracking_players(&CMoveMinecartAlongTrack::new(id, &steps), world);
        }
        entity.last_sent_pos.store(pos);
    }

    fn send_motion(&self, entity: &Entity, world: &World, force_all: bool, hurt_or_forced: bool) {
        let velocity = entity.velocity.load();
        if entity.velocity_changed_since_sent() {
            entity.last_sent_velocity.store(velocity);
            if self.viewer_count.load(Relaxed) == 0 {
                return;
            }
            // Grounded mobs and resting item/XP drops oscillate resting gravity/drag on ground
            // while their client position is driven by MoveEntityPos; skip redundant motion
            // packets for compact-animation viewers unless velocity was explicitly forced.
            let on_ground = entity.on_ground.load(Relaxed);
            let grounded_resting_mob = !force_all
                && entity.entity_type.mob
                && on_ground
                && velocity.x.abs() < 0.08
                && velocity.z.abs() < 0.08
                && velocity.y <= 0.0
                && velocity.y >= -0.1;
            let grounded_resting_drop = !hurt_or_forced
                && (entity.entity_type == &EntityType::ITEM
                    || entity.entity_type == &EntityType::EXPERIENCE_ORB)
                && on_ground
                && velocity.x.abs() < 0.01
                && velocity.z.abs() < 0.01
                && velocity.y <= 0.0
                && velocity.y >= -0.2;
            let grounded_resting = grounded_resting_mob || grounded_resting_drop;
            if grounded_resting && self.all_viewers_have_flag(COMPACT_ENTITY_ANIMATION_FLAG) {
                return;
            }
            let je_packet = CEntityVelocity::new(VarInt(self.entity_id), velocity);
            let be_packet = CSetActorMotion {
                target_runtime_id: VarULong(self.entity_id as u64),
                motion: velocity.to_f32_lossy(),
                tick: VarULong(0),
            };
            if grounded_resting {
                self.send_to_tracking_players_filtered_editioned(
                    &je_packet,
                    &be_packet,
                    world,
                    |player| match player.client.as_ref() {
                        ClientPlatform::Java(client) => {
                            client.extension_flags & COMPACT_ENTITY_ANIMATION_FLAG == 0
                        }
                        ClientPlatform::Bedrock(_) | ClientPlatform::SimulatedPlayer(_) => true,
                    },
                );
            } else {
                self.send_to_tracking_players_editioned(&je_packet, &be_packet, world);
            }
            // Vanilla `ServerEntity.sendChanges`: the client needs the acceleration to predict it.
            if !hurt_or_forced && let Some(power) = self.entity.projectile_acceleration_power() {
                self.send_to_tracking_players(
                    &CProjectilePower::new(VarInt(self.entity_id), power, 0.0, 0.0),
                    world,
                );
            }
        }
    }

    fn stop_predicted_pos(&self, entity: &Entity, world: &World) {
        if self.pos_delta_streak.load(Relaxed) == 0 {
            return;
        }
        let prev_streak = self.pos_delta_streak.swap(0, Relaxed);
        self.last_pos_delta.store(0, Relaxed);
        self.predicted_pos_ticks.store(0, Relaxed);
        if prev_streak >= 2 {
            let on_ground = entity.on_ground.load(Relaxed);
            let packet =
                CUpdateEntityPos::new(VarInt(self.entity_id), Vector3::new(0, 0, 0), on_ground);
            self.send_to_tracking_players_with_flag(COMPACT_ENTITY_ANIMATION_FLAG, &packet, world);
        }
    }

    /// Java only -> Bedrock uses [`Self::send_bedrock_move`].
    /// Returns `Some(predicted_pos)` when all viewers elided a `MoveSync::Pos` packet
    /// using constant-velocity prediction so `last_sent_pos` tracks the client's position.
    #[expect(clippy::too_many_lines)]
    fn send_move(
        &self,
        entity: &Entity,
        sync: MoveSync,
        yaw: u8,
        pitch: u8,
        tick: u32,
        world: &World,
    ) -> Option<Vector3<f64>> {
        const MAX_PREDICTED_TICKS: u8 = 120;
        const MAX_RESIDUAL_UNITS: i32 = 16;
        let on_ground = entity.on_ground.load(Relaxed);
        let id = VarInt(self.entity_id);
        match sync {
            MoveSync::Pos(delta) => {
                let cur = [delta.x, delta.y, delta.z];
                let prev = unpack_pos_delta(self.last_pos_delta.load(Relaxed));
                let prev_ground = self.flag(TRACKED_FLAG_LAST_POS_ON_GROUND, Relaxed);
                let prev_streak = self.pos_delta_streak.load(Relaxed);
                let prev_tick = self.last_move_tick.load(Relaxed);
                let ticks = self.predicted_pos_ticks.load(Relaxed);
                let consecutive = tick == prev_tick.wrapping_add(1);
                if prev_streak >= 2
                    && prev != [0; 3]
                    && on_ground == prev_ground
                    && ticks < MAX_PREDICTED_TICKS
                    && consecutive
                {
                    let exact = cur == prev;
                    let within_residual = !exact
                        && self.all_viewers_have_flag(COMPACT_ENTITY_ANIMATION_FLAG)
                        && (i32::from(cur[0]) - i32::from(prev[0])).abs() <= MAX_RESIDUAL_UNITS
                        && (i32::from(cur[1]) - i32::from(prev[1])).abs() <= MAX_RESIDUAL_UNITS
                        && (i32::from(cur[2]) - i32::from(prev[2])).abs() <= MAX_RESIDUAL_UNITS;
                    if exact || within_residual {
                        self.predicted_pos_ticks.store(ticks + 1, Relaxed);
                        self.last_move_tick.store(tick, Relaxed);
                        self.set_flag(TRACKED_FLAG_POS_HAS_DELTA_DRIFT, true, Relaxed);
                        if exact {
                            let packet = CUpdateEntityPos::new(id, delta, on_ground);
                            self.send_to_tracking_players_without_flag(
                                COMPACT_ENTITY_ANIMATION_FLAG,
                                &packet,
                                world,
                            );
                        }
                        if within_residual {
                            let base = entity.last_sent_pos.load();
                            return Some(Vector3::new(
                                (encode_pos(base.x) + i64::from(prev[0])) as f64 / 4096.0,
                                (encode_pos(base.y) + i64::from(prev[1])) as f64 / 4096.0,
                                (encode_pos(base.z) + i64::from(prev[2])) as f64 / 4096.0,
                            ));
                        }
                        return None;
                    }
                }
                let new_streak = if cur == [0; 3] {
                    0
                } else if consecutive && prev_streak >= 1 && cur == prev && on_ground == prev_ground
                {
                    2
                } else {
                    1
                };
                if cur != [0; 3] {
                    self.set_flag(TRACKED_FLAG_POS_HAS_DELTA_DRIFT, true, Relaxed);
                }
                self.last_pos_delta.store(pack_pos_delta(cur), Relaxed);
                self.set_flag(TRACKED_FLAG_LAST_POS_ON_GROUND, on_ground, Relaxed);
                self.pos_delta_streak.store(new_streak, Relaxed);
                self.last_move_tick.store(tick, Relaxed);
                self.predicted_pos_ticks.store(0, Relaxed);
                let packet = CUpdateEntityPos::new(id, delta, on_ground);
                self.send_to_tracking_players(&packet, world);
            }
            MoveSync::Rot => {
                self.stop_predicted_pos(entity, world);
                self.send_to_tracking_players(
                    &CUpdateEntityRot::new(id, yaw, pitch, on_ground),
                    world,
                );
            }
            MoveSync::PosRot(delta) => {
                self.last_pos_delta.store(0, Relaxed);
                self.pos_delta_streak.store(0, Relaxed);
                self.predicted_pos_ticks.store(0, Relaxed);
                if delta != Vector3::new(0, 0, 0) {
                    self.set_flag(TRACKED_FLAG_POS_HAS_DELTA_DRIFT, true, Relaxed);
                }
                self.send_to_tracking_players(
                    &CUpdateEntityPosRot::new(id, delta, yaw, pitch, on_ground),
                    world,
                );
            }
            MoveSync::Absolute => {
                self.last_pos_delta.store(0, Relaxed);
                self.pos_delta_streak.store(0, Relaxed);
                self.predicted_pos_ticks.store(0, Relaxed);
                self.set_flag(TRACKED_FLAG_POS_HAS_DELTA_DRIFT, false, Relaxed);
                self.send_to_tracking_players(
                    &CEntityPositionSync::new(
                        id,
                        entity.pos.load(),
                        entity.velocity.load(),
                        entity.yaw.load(),
                        entity.pitch.load(),
                        entity.head_yaw.load(),
                        on_ground,
                    ),
                    world,
                );
                entity
                    .last_sent_head_yaw
                    .store(pack_degrees(entity.head_yaw.load()), Relaxed);
            }
        }
        None
    }

    /// Bedrock -> every tick, only changed fields.
    fn send_bedrock_move(&self, entity: &Entity, world: &World) {
        if !self.has_bedrock_watchers() {
            return;
        }
        let pos = self.entity.bedrock_pos();
        let rot = [
            pack_degrees(entity.pitch.load()),
            pack_degrees(entity.yaw.load()),
            pack_degrees(entity.head_yaw.load()),
        ];
        let bedrock = self.bedrock_sync_or_init(entity);
        let last_pos = bedrock.pos.load();
        let last_rot = unpack_bedrock_rot(bedrock.rot.load(Relaxed));

        let mut flags = 0;
        if !self.entity.is_passenger() {
            for (now, last, flag) in [
                (pos.x, last_pos.x, MOVE_ACTOR_DELTA_FLAG_HAS_X),
                (pos.y, last_pos.y, MOVE_ACTOR_DELTA_FLAG_HAS_Y),
                (pos.z, last_pos.z, MOVE_ACTOR_DELTA_FLAG_HAS_Z),
            ] {
                if (now as f32).to_bits() != (last as f32).to_bits() {
                    flags |= flag;
                }
            }
        }
        for (i, flag) in [
            MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
            MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
            MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW,
        ]
        .into_iter()
        .enumerate()
        {
            if rot[i] != last_rot[i] {
                flags |= flag;
            }
        }
        if flags == 0 {
            return;
        }

        if flags
            & (MOVE_ACTOR_DELTA_FLAG_HAS_X
                | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                | MOVE_ACTOR_DELTA_FLAG_HAS_Z)
            != 0
        {
            bedrock.pos.store(pos);
        }
        bedrock.rot.store(pack_bedrock_rot(rot), Relaxed);
        if entity.on_ground.load(Relaxed) {
            flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
        }
        self.send_to_tracking_players_bedrock(
            &CMoveActorDelta::new(
                VarULong(self.entity_id as u64),
                flags,
                pos.x as f32,
                pos.y as f32,
                pos.z as f32,
                rot[0],
                rot[1],
                rot[2],
            ),
            world,
        );
    }

    fn collect_indirect_passengers(
        entity: &Arc<dyn EntityBase>,
        result: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if let Some(passengers_lock) = entity.get_entity().passengers_if_present()
            && let Ok(passengers) = passengers_lock.try_lock()
        {
            for passenger in passengers.iter() {
                result.push(passenger.clone());
                Self::collect_indirect_passengers(passenger, result);
            }
        }
    }

    #[must_use]
    pub fn get_effective_range(&self) -> u32 {
        let mut effective_range = self.tracking_range;
        if !self.entity.get_entity().has_passengers() {
            return effective_range;
        }
        let mut passengers = Vec::new();
        Self::collect_indirect_passengers(&self.entity, &mut passengers);
        for passenger in passengers {
            let passenger_range = passenger.get_entity().entity_type.client_tracking_range;
            if passenger_range > effective_range {
                effective_range = passenger_range;
            }
        }
        effective_range
    }

    fn broadcast_to_player(&self, player: &Player) -> bool {
        self.entity.get_player().is_none_or(|target_player| {
            player.gamemode.load() == GameMode::Spectator
                || target_player.gamemode.load() != GameMode::Spectator
        })
    }

    pub fn update_player(&self, player: &Arc<Player>, _world: &World) {
        if player.get_entity().entity_id == self.entity_id {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        if !player
            .watched_section
            .load()
            .is_within_distance(entity_chunk.x, entity_chunk.y)
        {
            self.remove_player(player);
            return;
        }
        let player_pos = player.get_entity().pos.load();
        let player_vd = get_view_distance(player).get() as i32;
        let entity_pos = self.entity.get_entity().pos.load();
        self.update_player_in_view(
            player,
            player_pos,
            player_vd,
            entity_chunk,
            entity_pos,
            self.get_effective_range(),
            true,
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn update_player_in_view(
        &self,
        player: &Arc<Player>,
        player_pos: Vector3<f64>,
        player_vd: i32,
        entity_chunk: Vector2<i32>,
        entity_pos: Vector3<f64>,
        effective_range: u32,
        chunk_changed: bool,
    ) {
        let dx = player_pos.x - entity_pos.x;
        let dz = player_pos.z - entity_pos.z;
        let dist_sq = dx.mul_add(dx, dz * dz);

        let visible_range_blocks = f64::from((effective_range as i32).min(player_vd) * 16);
        let range_sq = visible_range_blocks * visible_range_blocks;

        if dist_sq <= range_sq && self.broadcast_to_player(player) {
            if !chunk_changed
                && self
                    .seen_by
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(&player.gameprofile.id)
            {
                return;
            }
            // Vanilla `isChunkTracked`: never spawn before the chunk packet.
            if player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_chunk_ready(&entity_chunk)
            {
                if chunk_changed
                    && self
                        .seen_by
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains_key(&player.gameprofile.id)
                {
                    return;
                }
                self.add_pairing(player);
                return;
            }
        }
        self.remove_player(player);
    }

    pub fn update_players(&self, players: &[Arc<Player>], _world: &World) {
        if players.is_empty() {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        for player in players {
            let player_entity = player.get_entity();
            if player_entity.entity_id == self.entity_id {
                continue;
            }
            if !player
                .watched_section
                .load()
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(player);
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            let player_pos = player_entity.pos.load();
            let player_vd = get_view_distance(player).get() as i32;
            self.update_player_in_view(
                player,
                player_pos,
                player_vd,
                entity_chunk,
                entity_pos,
                effective_range,
                true,
            );
        }
    }

    fn update_players_from_snapshots(
        &self,
        snapshots: &[PlayerViewSnapshot<'_>],
        chunk_changed: bool,
    ) {
        if snapshots.is_empty() {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        for snap in snapshots {
            if snap.entity_id == self.entity_id {
                continue;
            }
            if !snap
                .watched
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(snap.player);
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            self.update_player_in_view(
                snap.player,
                snap.pos,
                snap.view_distance,
                entity_chunk,
                entity_pos,
                effective_range,
                chunk_changed,
            );
        }
    }

    /// Starts tracking for `player` and sends the entity's pairing packets once.
    pub fn add_pairing(&self, player: &Arc<Player>) {
        let pairing = {
            let mut seen_by = self.seen_by.write().unwrap_or_else(PoisonError::into_inner);
            let id = player.gameprofile.id;
            let entity = self.entity.get_entity();
            if seen_by.contains_key(&id) || entity.is_removed() {
                return;
            }
            seen_by.insert(id, player.clone());
            self.viewer_count.fetch_add(1, Relaxed);
            player.client.bedrock().and_then(|_| {
                let bedrock = self.bedrock_sync_or_init(entity);
                if self.bedrock_watchers.fetch_add(1, Relaxed) == 0 {
                    bedrock.pos.store(self.entity.bedrock_pos());
                    bedrock.rot.store(
                        pack_bedrock_rot([
                            pack_degrees(entity.pitch.load()),
                            pack_degrees(entity.yaw.load()),
                            pack_degrees(entity.head_yaw.load()),
                        ]),
                        Relaxed,
                    );
                }
                if entity.entity_type != &EntityType::WARDEN {
                    return None;
                }
                let pairing = Arc::new(BedrockPairing {
                    player: player.clone(),
                    bedrock_spawn_queued: AtomicBool::new(false),
                });
                bedrock
                    .pairings
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id, pairing.clone());
                Some(pairing)
            })
        };
        // Reset linear motion prediction so existing viewers stop predicting
        // and the newly paired viewer receives a clean initial delta on the next tick.
        if self.last_pos_delta.swap(0, Relaxed) != 0 {
            self.predicted_pos_ticks.store(0, Relaxed);
            let on_ground = self.entity.get_entity().on_ground.load(Relaxed);
            let stop =
                CUpdateEntityPos::new(VarInt(self.entity_id), Vector3::new(0, 0, 0), on_ground);
            let seen_by = self
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            World::broadcast_java_players(
                &stop,
                seen_by.values().filter(|other| {
                    other.gameprofile.id != player.gameprofile.id
                        && matches!(
                            other.client.as_ref(),
                            ClientPlatform::Java(c)
                                if c.extension_flags & COMPACT_ENTITY_ANIMATION_FLAG != 0
                        )
                }),
            );
        }
        self.send_pairing(player, pairing.as_ref());
    }

    #[allow(clippy::too_many_lines)]
    fn send_pairing(&self, player: &Arc<Player>, pairing: Option<&Arc<BedrockPairing>>) {
        // Reset constant-velocity prediction so the newly paired viewer receives the next delta.
        self.last_pos_delta.store(0, Relaxed);
        self.predicted_pos_ticks.store(0, Relaxed);
        if let Some(viewer) = pairing
            && let Some(client) = player.client.bedrock()
        {
            self.entity.send_bedrock_spawn_packets(client, &mut |data| {
                let current = || self.lock_current_viewer(viewer);
                if current().is_none() {
                    return;
                }
                let spawn = self.is_bedrock_actor_spawn(&data);
                let queued = client.try_enqueue_with_replacement(
                    data,
                    current,
                    |extra| spawn && self.is_bedrock_actor_spawn(extra),
                    |extra| (!self.is_bedrock_pairing_actor(&extra)).then_some(extra),
                );
                if spawn && queued {
                    viewer.bedrock_spawn_queued.store(true, Ordering::Release);
                }
            });
            if self.lock_current_viewer(viewer).is_none() {
                return;
            }
        } else {
            player.client.try_enqueue_spawn_packet(&self.entity);
        }
        player.try_restore_vehicle(&self.entity);

        if let Some(target_player) = self.entity.get_player() {
            let skin_parts = target_player.config.load().skin_parts;
            let target_entity = target_player.get_entity();
            let target_id = target_entity.entity_id;

            if let ClientPlatform::Java(client) = player.client.as_ref() {
                let version = CURRENT_MC_VERSION;
                let mut buf = Vec::new();
                for meta in [
                    Metadata::new(
                        pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                        skin_parts,
                    ),
                    Metadata::new(
                        pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                        skin_parts,
                    ),
                ] {
                    let _ = meta.write(&mut buf, &version);
                }
                buf.put_u8(255);
                let meta_packet = CSetEntityMetadata::new(target_id.into(), buf.into());
                if let Ok(packet_data) =
                    JavaClient::serialize_packet_for_version(&meta_packet, version)
                {
                    client.try_enqueue_packet(packet_data);
                }

                let head_yaw = target_entity.head_yaw.load();
                // TODO: use `pumpkin_util::math::pack_degrees`.
                let head_rot_packet = CHeadRot::new(
                    target_id.into(),
                    (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
                );
                if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                    client.try_enqueue_packet(data);
                }
            }
        } else if self.entity.get_living_entity().is_some()
            && let ClientPlatform::Java(client) = player.client.as_ref()
        {
            let head_yaw = self.entity.get_entity().head_yaw.load();
            // TODO: use `pumpkin_util::math::pack_degrees`.
            let head_rot_packet = CHeadRot::new(
                self.entity_id.into(),
                (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
            );
            if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                client.try_enqueue_packet(data);
            }
        }

        let vel = self.entity.get_entity().velocity.load();
        if vel.length_squared() > 1e-4 {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let motion = CEntityVelocity::new(self.entity_id.into(), vel);
                    if let Ok(data) = client.serialize_packet(&motion) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let motion =
                        pumpkin_protocol::bedrock::client::set_actor_motion::CSetActorMotion {
                            target_runtime_id: (self.entity_id as u64).into(),
                            motion: vel.to_f32_lossy(),
                            tick: 0u64.into(),
                        };
                    if let Ok(data) = client.serialize_packet(&motion) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        if let ClientPlatform::Java(client) = player.client.as_ref() {
            let version = CURRENT_MC_VERSION;
            if let Some(non_default) = self
                .entity
                .get_entity()
                .synched_data
                .get_non_default_values_for_version(&version)
            {
                let packet = CSetEntityMetadata::new(self.entity_id.into(), non_default);
                if let Ok(packet_data) = JavaClient::serialize_packet_for_version(&packet, version)
                {
                    client.try_enqueue_packet(packet_data);
                }
            }
            if self.entity.get_entity().native_dimensions().is_some() {
                let body = self.entity_dimensions_payload();
                if let Ok(packet) =
                    client.serialize_packet(&CCustomPayload::new(ENTITY_DIMENSIONS_CHANNEL, &body))
                {
                    client.try_enqueue_packet(packet);
                }
            }
            if client.extension_flags != 0
                && let Some(hook) = PAIRING_HOOK.get()
            {
                hook(client, self.entity.as_ref());
            }
        }

        if let Some(living) = self.entity.get_living_entity() {
            if let ClientPlatform::Java(client) = player.client.as_ref() {
                let attributes = crate::entity::attributes::java_attribute_snapshot(living);
                if !attributes.is_empty() {
                    let packet = pumpkin_protocol::java::client::play::CUpdateAttributes::new(
                        self.entity_id.into(),
                        attributes,
                    );
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
            }
            if let Ok(equipment_guard) = living.entity_equipment.try_lock() {
                let mut equipment_list = Vec::new();
                for (slot, item_stack) in &equipment_guard.equipment {
                    if !item_stack.is_empty() {
                        equipment_list.push((slot.discriminant(), item_stack.clone()));
                    }
                }
                if !equipment_list.is_empty() {
                    match player.client.as_ref() {
                        ClientPlatform::Java(client) => {
                            let equipment: Vec<(i8, ItemStackSerializer)> = equipment_list
                                .iter()
                                .map(|(slot, stack)| {
                                    (*slot, ItemStackSerializer::from(stack.clone()))
                                })
                                .collect();
                            let packet = CSetEquipment::new(self.entity_id.into(), equipment);
                            if let Ok(data) = client.serialize_packet(&packet) {
                                client.try_enqueue_packet(data);
                            }
                        }
                        ClientPlatform::Bedrock(client) => {
                            use pumpkin_data::data_component_impl::EquipmentSlot;
                            use pumpkin_protocol::bedrock::{
                                client::{
                                    mob_armor_equipment::CMobArmorEquipment,
                                    mob_equipment::CMobEquipment,
                                },
                                network_item::NetworkItemStackDescriptor,
                            };

                            if let Some(main_hand) =
                                equipment_guard.equipment.get(&EquipmentSlot::MAIN_HAND)
                                && !main_hand.is_empty()
                            {
                                let pkt = CMobEquipment {
                                    target_runtime_id: (self.entity_id as u64).into(),
                                    item: main_hand.into(),
                                    slot: 0,
                                    selected_slot: 0,
                                    container_id: 0,
                                };
                                if let Ok(data) = client.serialize_packet(&pkt) {
                                    client.try_enqueue_packet(data);
                                }
                            }
                            if let Some(off_hand) =
                                equipment_guard.equipment.get(&EquipmentSlot::OFF_HAND)
                                && !off_hand.is_empty()
                            {
                                let pkt = CMobEquipment {
                                    target_runtime_id: (self.entity_id as u64).into(),
                                    item: off_hand.into(),
                                    slot: 0,
                                    selected_slot: 0,
                                    container_id: 119,
                                };
                                if let Ok(data) = client.serialize_packet(&pkt) {
                                    client.try_enqueue_packet(data);
                                }
                            }
                            let get_desc = |slot: &EquipmentSlot| {
                                equipment_guard.equipment.get(slot).map_or_else(
                                    NetworkItemStackDescriptor::default,
                                    NetworkItemStackDescriptor::from,
                                )
                            };
                            let has_armor = [
                                &EquipmentSlot::HEAD,
                                &EquipmentSlot::CHEST,
                                &EquipmentSlot::LEGS,
                                &EquipmentSlot::FEET,
                                &EquipmentSlot::BODY,
                            ]
                            .into_iter()
                            .any(|s| {
                                equipment_guard
                                    .equipment
                                    .get(s)
                                    .is_some_and(|stack| !stack.is_empty())
                            });
                            if has_armor {
                                let armor = CMobArmorEquipment {
                                    target_runtime_id: (self.entity_id as u64).into(),
                                    head: get_desc(&EquipmentSlot::HEAD),
                                    chest: get_desc(&EquipmentSlot::CHEST),
                                    legs: get_desc(&EquipmentSlot::LEGS),
                                    feet: get_desc(&EquipmentSlot::FEET),
                                    body: get_desc(&EquipmentSlot::BODY),
                                };
                                if let Ok(data) = client.serialize_packet(&armor) {
                                    client.try_enqueue_packet(data);
                                }
                            }
                        }
                        ClientPlatform::SimulatedPlayer(_) => {}
                    }
                }
            }

            if let Ok(effects_guard) = living.active_effects.try_lock() {
                for effect in effects_guard.values() {
                    if crate::entity::effect::is_custom_effect(effect.effect_type) {
                        continue;
                    }
                    let (je_packet, be_packet) = crate::entity::effect::effect_update_packets(
                        self.entity_id,
                        effect,
                        false,
                        pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
                    );
                    player
                        .client
                        .try_enqueue_packet_editioned(&je_packet, &be_packet);
                }
            }
        }

        if let Some(passengers_lock) = self.entity.get_entity().passengers_if_present()
            && let Ok(passengers) = passengers_lock.try_lock()
            && !passengers.is_empty()
        {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let passenger_ids: Vec<VarInt> = passengers
                        .iter()
                        .map(|p| VarInt(p.get_entity().entity_id))
                        .collect();
                    let packet = CSetPassengers::new(VarInt(self.entity_id), &passenger_ids);
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    for (idx, p) in passengers.iter().enumerate() {
                        let link = pumpkin_protocol::bedrock::client::CSetActorLink {
                            link: pumpkin_protocol::bedrock::client::common::ActorLink {
                                ridden_unique_id: i64::from(self.entity_id).into(),
                                rider_unique_id: i64::from(p.get_entity().entity_id).into(),
                                link_type: if idx == 0 { 1 } else { 2 },
                                immediate: true,
                                rider_initiated: false,
                                vehicle_angular_velocity: 0.0,
                            },
                        };
                        if let Ok(data) = client.serialize_packet(&link) {
                            client.try_enqueue_packet(data);
                        }
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        if let Some(vehicle_lock) = self.entity.get_entity().vehicle_lock_if_present()
            && let Ok(vehicle_guard) = vehicle_lock.try_lock()
            && let Some(vehicle) = vehicle_guard.as_ref().and_then(std::sync::Weak::upgrade)
            && let Some(vp_lock) = vehicle.get_entity().passengers_if_present()
            && let Ok(vehicle_passengers) = vp_lock.try_lock()
        {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let passenger_ids: Vec<VarInt> = vehicle_passengers
                        .iter()
                        .map(|p| VarInt(p.get_entity().entity_id))
                        .collect();
                    let packet =
                        CSetPassengers::new(VarInt(vehicle.get_entity().entity_id), &passenger_ids);
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let vehicle_id = vehicle.get_entity().entity_id;
                    for (idx, p) in vehicle_passengers.iter().enumerate() {
                        if p.get_entity().entity_id == self.entity_id {
                            let link = pumpkin_protocol::bedrock::client::CSetActorLink {
                                link: pumpkin_protocol::bedrock::client::common::ActorLink {
                                    ridden_unique_id: i64::from(vehicle_id).into(),
                                    rider_unique_id: i64::from(self.entity_id).into(),
                                    link_type: if idx == 0 { 1 } else { 2 },
                                    immediate: true,
                                    rider_initiated: false,
                                    vehicle_angular_velocity: 0.0,
                                },
                            };
                            if let Ok(data) = client.serialize_packet(&link) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
    }

    pub fn remove_pairing(&self, player: &Player) {
        let entity_ids = [self.entity_id.into()];
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let packet = CRemoveEntities::new(&entity_ids);
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                let packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::SimulatedPlayer(_) => {}
        }
    }

    pub fn broadcast_removed(&self, world: &World) {
        let (seen_by, had_bedrock) = {
            let mut guard = self.seen_by.write().unwrap_or_else(PoisonError::into_inner);
            self.viewer_count.store(0, Relaxed);
            let had_bedrock = self.bedrock_watchers.swap(0, Relaxed) > 0;
            if let Some(sync) = self.bedrock_sync.get() {
                sync.pairings
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            (std::mem::take(&mut *guard), had_bedrock)
        };
        if seen_by.is_empty() {
            return;
        }
        if world
            .entity_tracker
            .removal_batch_depth
            .load(Ordering::Acquire)
            > 0
        {
            let mut batch = world
                .entity_tracker
                .pending_java_removals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let id = VarInt(self.entity_id);
            for player in seen_by.values() {
                if matches!(player.client.as_ref(), ClientPlatform::Java(_)) {
                    batch
                        .entry(player.gameprofile.id)
                        .or_insert_with(|| (Arc::clone(player), Vec::new()))
                        .1
                        .push(id);
                }
            }
        } else {
            let entity_ids = [self.entity_id.into()];
            let je_packet = CRemoveEntities::new(&entity_ids);
            World::broadcast_java_players(&je_packet, seen_by.values());
        }
        if had_bedrock {
            let be_packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
            World::broadcast_bedrock_grouped(
                &be_packet,
                seen_by.values().filter_map(|p| match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
                }),
            );
        }
    }

    /// Vanilla `TrackedEntity.removePlayer`: despawn on the client, only if it was paired.
    pub fn remove_player(&self, player: &Player) {
        if self.remove_viewer(player) {
            self.remove_pairing(player);
        }
    }

    /// Forgets the player as a viewer without a removal packet; the client already dropped it.
    pub fn forget_player(&self, player: &Player) {
        self.remove_viewer(player);
    }

    fn remove_viewer(&self, player: &Player) -> bool {
        if !self.is_seen_by(&player.gameprofile.id) {
            return false;
        }
        let mut viewers = self.seen_by.write().unwrap_or_else(PoisonError::into_inner);
        let id = player.gameprofile.id;
        if !viewers
            .get(&id)
            .is_some_and(|p| std::ptr::eq(p.as_ref(), player))
        {
            return false;
        }
        viewers.remove(&id);
        self.viewer_count.fetch_sub(1, Relaxed);
        if player.client.bedrock().is_some() {
            self.bedrock_watchers.fetch_sub(1, Relaxed);
            if let Some(sync) = self.bedrock_sync.get() {
                sync.pairings
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
            }
        }
        true
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, packet: &P, _world: &World) {
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(packet, seen_by.values());
    }

    pub fn send_to_tracking_players_with_flag<P: ClientPacket + Sync>(
        &self,
        flag: u32,
        packet: &P,
        _world: &World,
    ) {
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(
            packet,
            seen_by.values().filter(|player| {
                matches!(
                    player.client.as_ref(),
                    ClientPlatform::Java(client) if client.extension_flags & flag != 0
                )
            }),
        );
    }

    pub fn send_to_tracking_players_without_flag<P: ClientPacket + Sync>(
        &self,
        flag: u32,
        packet: &P,
        _world: &World,
    ) {
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(
            packet,
            seen_by.values().filter(|player| {
                matches!(
                    player.client.as_ref(),
                    ClientPlatform::Java(client) if client.extension_flags & flag == 0
                )
            }),
        );
    }

    /// Returns whether every current viewer is a Java client with `flag` negotiated
    /// (true when there are no viewers).
    #[must_use]
    pub fn all_viewers_have_flag(&self, flag: u32) -> bool {
        if self.viewer_count.load(Relaxed) == 0 {
            return true;
        }
        if self.has_bedrock_watchers() {
            return false;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen_by.values().all(|player| {
            matches!(
                player.client.as_ref(),
                ClientPlatform::Java(client) if client.extension_flags & flag != 0
            )
        })
    }

    /// Returns UUIDs of current Java viewers with `flag` negotiated.
    #[must_use]
    pub fn viewers_with_flag(&self, flag: u32) -> Vec<Arc<Player>> {
        if self.viewer_count.load(Relaxed) == 0 {
            return Vec::new();
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen_by
            .values()
            .filter(|player| {
                matches!(
                    player.client.as_ref(),
                    ClientPlatform::Java(client) if client.extension_flags & flag != 0
                )
            })
            .cloned()
            .collect()
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        _world: &World,
    ) {
        if self.entity.get_entity().entity_type == &EntityType::WARDEN {
            self.send_bedrock_if(packet, |_| true);
            return;
        }
        if !self.has_bedrock_watchers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recipients = seen_by.values().filter_map(|p| {
            if let ClientPlatform::Bedrock(client) = p.client.as_ref() {
                return Some(client);
            }
            None
        });
        World::broadcast_bedrock_grouped(packet, recipients);
    }

    fn bedrock_viewers(&self) -> Vec<Arc<BedrockPairing>> {
        let Some(sync) = self.bedrock_sync.get() else {
            return Vec::new();
        };
        sync.pairings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    fn lock_current_viewer(&self, viewer: &Arc<BedrockPairing>) -> Option<impl Sized + '_> {
        let pairings = self
            .bedrock_sync
            .get()?
            .pairings
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        (!self.entity.get_entity().is_removed()
            && pairings
                .get(&viewer.player.gameprofile.id)
                .is_some_and(|current| Arc::ptr_eq(current, viewer)))
        .then_some(pairings)
    }

    fn is_bedrock_actor_spawn(&self, mut payload: &[u8]) -> bool {
        use pumpkin_protocol::bedrock::client::CAddActor;

        VarUInt::read(&mut payload).is_ok_and(|id| id.0 as i32 == CAddActor::PACKET_ID)
            && VarLong::read(&mut payload).is_ok_and(|id| id.0 == i64::from(self.entity_id))
            && VarULong::read(&mut payload).is_ok_and(|id| id.0 == self.entity_id as u64)
    }

    fn is_bedrock_pairing_actor(&self, mut payload: &[u8]) -> bool {
        use pumpkin_protocol::bedrock::client::{
            CAddActor, CAddItemActor, CAddPlayer, CMobEffect,
            mob_armor_equipment::CMobArmorEquipment, mob_equipment::CMobEquipment,
        };
        let Ok(id) = VarUInt::read(&mut payload) else {
            return false;
        };
        let id = id.0 as i32;
        if id == pumpkin_protocol::bedrock::client::CSetActorLink::PACKET_ID {
            let actor = i64::from(self.entity_id);
            return (0..2).any(|_| VarLong::read(&mut payload).is_ok_and(|id| id.0 == actor));
        }
        if id == CRemoveActor::PACKET_ID {
            return VarLong::read(&mut payload).is_ok_and(|id| id.0 == i64::from(self.entity_id));
        }
        if id == CAddPlayer::PACKET_ID {
            return self.entity.get_player().is_some_and(|player| {
                Uuid::read(&mut payload).is_ok_and(|uuid| uuid == player.gameprofile.id)
            });
        }
        if id == CAddActor::PACKET_ID || id == CAddItemActor::PACKET_ID {
            return VarLong::read(&mut payload).is_ok_and(|id| id.0 == i64::from(self.entity_id));
        }
        if id == CVibrationSignal::PACKET_ID {
            return CVibrationSignal::actor_target(payload) == Some(i64::from(self.entity_id));
        }
        if id == pumpkin_protocol::bedrock::server::actor_event::SActorEvent::PACKET_ID {
            return self.entity.get_entity().entity_type == &EntityType::WARDEN
                && VarULong::read(&mut payload).is_ok_and(|id| id.0 == self.entity_id as u64);
        }
        [
            CMoveActorDelta::PACKET_ID,
            CSetActorMotion::PACKET_ID,
            CSetActorData::PACKET_ID,
            CMobEffect::PACKET_ID,
            CMobEquipment::PACKET_ID,
            CMobArmorEquipment::PACKET_ID,
        ]
        .contains(&id)
            && VarULong::read(&mut payload).is_ok_and(|id| id.0 == self.entity_id as u64)
    }

    fn send_bedrock_viewer<P: BClientPacket + Sync, G>(
        &self,
        viewer: &Arc<BedrockPairing>,
        packet: &P,
        lock_update: impl FnOnce() -> Option<G>,
    ) -> bool {
        let Some(client) = viewer.player.client.bedrock() else {
            return false;
        };
        if self.lock_current_viewer(viewer).is_none() {
            return false;
        }
        client.serialize_packet(packet).is_ok_and(|bytes| {
            let lock_current = || Some((lock_update()?, self.lock_current_viewer(viewer)?));
            // A translator can deliberately omit an unsupported update. Unlike
            // actor pairing, this needs no replacement to finish the send.
            if !client.is_current_protocol() {
                return client.try_enqueue_packet_data_filtering(
                    bytes,
                    |_| lock_current(),
                    |_| None,
                );
            }
            let original = bytes.clone();
            let replaces = |extra: &Bytes| {
                if *extra == original {
                    return true;
                }
                let mut payload = extra.as_ref();
                matches!(
                    P::PACKET_ID,
                    CSetActorData::PACKET_ID | CVibrationSignal::PACKET_ID
                ) && VarUInt::read(&mut payload).is_ok_and(|id| id.0 as i32 == P::PACKET_ID)
                    && self.is_bedrock_pairing_actor(extra)
            };
            client.try_enqueue_with_replacement(bytes, lock_current, replaces, |extra| {
                (extra != original && !self.is_bedrock_pairing_actor(&extra)).then_some(extra)
            })
        })
    }

    fn send_bedrock_if<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        include: impl Fn(&BedrockPairing) -> bool,
    ) -> bool {
        let mut any = false;
        for viewer in self.bedrock_viewers() {
            if viewer.bedrock_spawn_queued.load(Ordering::Acquire) && include(&viewer) {
                any |= self.send_bedrock_viewer(&viewer, packet, || Some(()));
            }
        }
        any
    }

    pub(crate) fn send_warden_vibration(
        &self,
        signal: &CVibrationSignal,
        nearby: impl Fn(&Player) -> bool,
    ) -> bool {
        self.send_bedrock_if(signal, |viewer| nearby(&viewer.player))
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        if self.entity.get_entity().entity_type == &EntityType::WARDEN {
            self.send_to_tracking_players(je_packet, world);
            self.send_bedrock_if(be_packet, |_| true);
            return;
        }
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(je_packet, seen_by.values());
        if self.has_bedrock_watchers() {
            World::broadcast_bedrock_grouped(
                be_packet,
                seen_by.values().filter_map(|p| match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
                }),
            );
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        self.send_to_tracking_players(packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_send_client_packet(packet);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        self.send_to_tracking_players_editioned(je_packet, be_packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        packet: &P,
        _world: &World,
        filter: F,
    ) {
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(packet, seen_by.values().filter(|p| filter(p)));
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        _world: &World,
        filter: F,
    ) {
        if self.viewer_count.load(Relaxed) == 0 {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        if !self.has_bedrock_watchers() {
            World::broadcast_java_players(je_packet, seen_by.values().filter(|p| filter(p)));
            return;
        }
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in seen_by.values().filter(|p| filter(p)) {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
        World::broadcast_java_clients(je_packet, java_recipients.into_iter());
        World::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }
}

pub struct RemovalBatchGuard<'a> {
    tracker: &'a EntityTracker,
}

impl Drop for RemovalBatchGuard<'_> {
    fn drop(&mut self) {
        if self
            .tracker
            .removal_batch_depth
            .fetch_sub(1, Ordering::AcqRel)
            == 1
        {
            self.tracker.flush_removal_batch();
        }
    }
}

type PendingJavaRemovals = FxHashMap<Uuid, (Arc<Player>, Vec<VarInt>)>;

#[derive(Default)]
struct EntityChunkIndex {
    by_chunk: FxHashMap<Vector2<i32>, Vec<i32>>,
    entity_slot: FxHashMap<i32, (Vector2<i32>, usize)>,
}

impl EntityChunkIndex {
    fn insert(&mut self, entity_id: i32, chunk: Vector2<i32>) {
        if let Some(&(old_chunk, _)) = self.entity_slot.get(&entity_id) {
            if old_chunk == chunk {
                return;
            }
            self.remove(entity_id);
        }
        let bucket = self.by_chunk.entry(chunk).or_default();
        let idx = bucket.len();
        bucket.push(entity_id);
        self.entity_slot.insert(entity_id, (chunk, idx));
    }

    fn move_if_tracked(&mut self, entity_id: i32, new_chunk: Vector2<i32>) {
        let Some(&(old_chunk, _)) = self.entity_slot.get(&entity_id) else {
            return;
        };
        if old_chunk == new_chunk {
            return;
        }
        self.remove(entity_id);
        let bucket = self.by_chunk.entry(new_chunk).or_default();
        let idx = bucket.len();
        bucket.push(entity_id);
        self.entity_slot.insert(entity_id, (new_chunk, idx));
    }

    fn remove(&mut self, entity_id: i32) {
        let Some((chunk, idx)) = self.entity_slot.remove(&entity_id) else {
            return;
        };
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.by_chunk.entry(chunk) {
            let bucket = entry.get_mut();
            bucket.swap_remove(idx);
            if let Some(&swapped_id) = bucket.get(idx)
                && let Some(slot) = self.entity_slot.get_mut(&swapped_id)
            {
                slot.1 = idx;
            }
            if bucket.is_empty() {
                entry.remove();
            }
        }
    }

    fn collect_chunks(&self, chunks: &[Vector2<i32>], exclude_entity_id: i32) -> Vec<i32> {
        if chunks.len() == 1 {
            return self
                .by_chunk
                .get(&chunks[0])
                .map(|bucket| {
                    bucket
                        .iter()
                        .copied()
                        .filter(|&id| id != exclude_entity_id)
                        .collect()
                })
                .unwrap_or_default();
        }
        let mut seen = FxHashSet::default();
        let mut ids = Vec::new();
        for &chunk in chunks {
            if seen.insert(chunk)
                && let Some(bucket) = self.by_chunk.get(&chunk)
            {
                ids.extend(bucket.iter().copied().filter(|&id| id != exclude_entity_id));
            }
        }
        ids
    }

    fn collect_watched(&self, watched: Cylindrical, exclude_entity_id: i32) -> Vec<i32> {
        let mut ids = Vec::new();
        self.extend_watched(watched, None, exclude_entity_id, &mut ids);
        ids
    }

    /// Appends every tracked entity id inside `watched` (excluding any chunk already covered by
    /// `skip` so `current ∪ prev` can be collected without duplicates or a hash set).
    fn extend_watched(
        &self,
        watched: Cylindrical,
        skip: Option<Cylindrical>,
        exclude_entity_id: i32,
        ids: &mut Vec<i32>,
    ) {
        if self.by_chunk.is_empty() || watched.view_distance.get() == 1 {
            return;
        }
        if watched.view_distance.get() <= MAX_VIEW_DISTANCE {
            let offsets = Cylindrical::get_offsets(watched.view_distance.get());
            if offsets.len() <= self.by_chunk.len() {
                for &(dx, dz) in offsets {
                    if let (Some(cx), Some(cz)) = (
                        watched.center.x.checked_add(i32::from(dx)),
                        watched.center.y.checked_add(i32::from(dz)),
                    ) {
                        if skip.is_some_and(|covered| covered.is_within_distance(cx, cz)) {
                            continue;
                        }
                        if let Some(bucket) = self.by_chunk.get(&Vector2::new(cx, cz)) {
                            ids.extend(
                                bucket.iter().copied().filter(|&id| id != exclude_entity_id),
                            );
                        }
                    }
                }
                return;
            }
        }
        for (&chunk, bucket) in &self.by_chunk {
            if watched.is_within_distance(chunk.x, chunk.y)
                && !skip.is_some_and(|covered| covered.is_within_distance(chunk.x, chunk.y))
            {
                ids.extend(bucket.iter().copied().filter(|&id| id != exclude_entity_id));
            }
        }
    }

    fn collect_watched_union(
        &self,
        current: Cylindrical,
        prev: Cylindrical,
        exclude_entity_id: i32,
        ids: &mut Vec<i32>,
    ) {
        self.extend_watched(current, None, exclude_entity_id, ids);
        if prev != current {
            self.extend_watched(prev, Some(current), exclude_entity_id, ids);
        }
    }
}

pub struct EntityTracker {
    pub entity_map: DashMap<i32, Arc<TrackedEntity>, FxBuildHasher>,
    chunk_index: RwLock<EntityChunkIndex>,
    entities_snapshot: ArcSwap<Box<[Arc<TrackedEntity>]>>,
    snapshot_dirty: AtomicBool,
    snapshot_rebuild_lock: Mutex<()>,
    /// Incrementally maintained list of non-tracker-sleeping entities (O(1) insert and `swap_remove`).
    active_list: Mutex<Vec<Arc<TrackedEntity>>>,
    /// Reusable scratch buffer for `update_all`.
    active_scratch: Mutex<Vec<Arc<TrackedEntity>>>,
    removal_batch_depth: AtomicU32,
    pending_java_removals: Mutex<PendingJavaRemovals>,
    /// Last observed `watched_section` per player entity id so moving players only re-check
    /// sleeping entities inside `current ∪ prev` instead of scanning the full world snapshot.
    player_last_watched: Mutex<FxHashMap<i32, Cylindrical>>,
}

impl Default for EntityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl EntityTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entity_map: DashMap::with_hasher(FxBuildHasher),
            chunk_index: RwLock::new(EntityChunkIndex::default()),
            entities_snapshot: ArcSwap::from_pointee(Vec::new().into_boxed_slice()),
            snapshot_dirty: AtomicBool::new(false),
            snapshot_rebuild_lock: Mutex::new(()),
            active_list: Mutex::new(Vec::new()),
            active_scratch: Mutex::new(Vec::new()),
            player_last_watched: Mutex::new(FxHashMap::default()),
            removal_batch_depth: AtomicU32::new(0),
            pending_java_removals: Mutex::new(FxHashMap::default()),
        }
    }

    pub fn enter_removal_batch(&self) -> RemovalBatchGuard<'_> {
        self.removal_batch_depth.fetch_add(1, Ordering::AcqRel);
        RemovalBatchGuard { tracker: self }
    }

    pub fn flush_removal_batch(&self) {
        let pending = {
            let mut guard = self
                .pending_java_removals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };
        for (_, (player, ids)) in pending {
            if !ids.is_empty()
                && let Some(java) = player.client.java()
            {
                let packet = CRemoveEntities::new(&ids);
                if let Ok(data) = java.serialize_packet(&packet) {
                    java.try_enqueue_packet(data);
                }
            }
        }
    }

    /// Keeps the chunk index in sync when an entity crosses a chunk boundary.
    pub fn on_entity_chunk_changed(&self, entity_id: i32) {
        let Some(tracked) = self.get_tracked_entity(entity_id) else {
            return;
        };
        let observed_chunk = tracked.entity.get_entity().chunk_pos.load();
        {
            let index = self
                .chunk_index
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if index
                .entity_slot
                .get(&entity_id)
                .is_none_or(|&(indexed_chunk, _)| indexed_chunk == observed_chunk)
            {
                return;
            }
        }
        let mut index = self
            .chunk_index
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let current_chunk = tracked.entity.get_entity().chunk_pos.load();
        index.move_if_tracked(entity_id, current_chunk);
    }

    fn insert_tracked(&self, entity_id: i32, tracked: &Arc<TrackedEntity>) {
        let replaced = match self.entity_map.entry(entity_id) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                let mut index = self
                    .chunk_index
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                let chunk = tracked.entity.get_entity().chunk_pos.load();
                index.insert(entity_id, chunk);
                Some(entry.insert(tracked.clone()))
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let mut index = self
                    .chunk_index
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                let chunk = tracked.entity.get_entity().chunk_pos.load();
                index.insert(entity_id, chunk);
                entry.insert(tracked.clone());
                None
            }
        };
        drop(replaced);
    }

    fn remove_tracked(&self, entity_id: i32) -> Option<Arc<TrackedEntity>> {
        match self.entity_map.entry(entity_id) {
            dashmap::mapref::entry::Entry::Occupied(entry) => {
                self.chunk_index
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(entity_id);
                Some(entry.remove())
            }
            dashmap::mapref::entry::Entry::Vacant(_) => None,
        }
    }

    fn add_active(&self, tracked: &Arc<TrackedEntity>) {
        let mut list = self
            .active_list
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if tracked.active_slot.load(Relaxed) == usize::MAX
            && !tracked.flag(TRACKED_FLAG_SLEEPING, Ordering::Acquire)
            && self.entity_map.contains_key(&tracked.entity_id)
        {
            let slot = list.len();
            tracked.active_slot.store(slot, Relaxed);
            list.push(tracked.clone());
        }
    }

    fn remove_active(&self, tracked: &TrackedEntity) {
        let mut list = self
            .active_list
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let slot = tracked.active_slot.swap(usize::MAX, Relaxed);
        if slot != usize::MAX && slot < list.len() && list[slot].entity_id == tracked.entity_id {
            list.swap_remove(slot);
            if slot < list.len() {
                list[slot].active_slot.store(slot, Relaxed);
            }
        }
    }

    fn remove_active_if_sleeping(&self, tracked: &TrackedEntity) {
        let mut list = self
            .active_list
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !tracked.flag(TRACKED_FLAG_SLEEPING, Ordering::Acquire)
            || !tracked.entity.get_entity().is_sleeping()
        {
            return;
        }
        let slot = tracked.active_slot.swap(usize::MAX, Relaxed);
        if slot != usize::MAX && slot < list.len() && list[slot].entity_id == tracked.entity_id {
            list.swap_remove(slot);
            if slot < list.len() {
                list[slot].active_slot.store(slot, Relaxed);
            }
        }
    }

    #[inline]
    pub fn wake_entity(&self, entity_id: i32) {
        if let Some(tracked) = self.entity_map.get(&entity_id) {
            tracked.set_flag(TRACKED_FLAG_SLEEPING, false, Ordering::Release);
            self.add_active(tracked.value());
        }
    }

    fn snapshot(&self) -> arc_swap::Guard<Arc<Box<[Arc<TrackedEntity>]>>> {
        if self.snapshot_dirty.load(Ordering::Acquire) {
            let _guard = self
                .snapshot_rebuild_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.snapshot_dirty.swap(false, Ordering::AcqRel) {
                let list: Box<[Arc<TrackedEntity>]> = self
                    .entity_map
                    .iter()
                    .map(|entry| entry.value().clone())
                    .collect();
                self.entities_snapshot.store(Arc::new(list));
            }
        }
        self.entities_snapshot.load()
    }

    #[must_use]
    pub fn get_tracked_entity(&self, entity_id: i32) -> Option<Arc<TrackedEntity>> {
        self.entity_map.get(&entity_id).map(|r| r.value().clone())
    }

    #[must_use]
    pub fn has_entity_with_id(&self, entity_id: i32) -> bool {
        self.entity_map.contains_key(&entity_id)
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity_id: i32) -> bool {
        self.entity_map
            .get(&entity_id)
            .is_some_and(|t| t.has_viewers())
    }

    pub fn for_each_entity_tracked_by<F: FnMut(&Arc<dyn EntityBase>)>(
        &self,
        player: &Player,
        mut f: F,
    ) {
        for entry in &self.entity_map {
            if entry.value().is_seen_by(&player.gameprofile.id) {
                f(&entry.value().entity);
            }
        }
    }

    pub fn add_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        let entity_type = entity.get_entity().entity_type;
        let range = entity_type.client_tracking_range;
        if range == 0 {
            return;
        }
        let update_interval = entity_type.update_interval;
        let track_deltas = entity_type.track_deltas;
        let entity_id = entity.get_entity().entity_id;

        let tracked = Arc::new(TrackedEntity::new(
            entity.clone(),
            range,
            update_interval,
            track_deltas,
        ));
        self.insert_tracked(entity_id, &tracked);
        self.add_active(&tracked);
        self.snapshot_dirty.store(true, Ordering::Release);

        let players = world.players.load();
        tracked.update_players(players.as_ref(), world);
    }

    /// Must only be called after the player's own `CLogin` packet has been sent and while
    /// the player has no existing pairings in this world.
    pub fn pair_new_player_with_tracked_entities(&self, player_arc: &Arc<Player>, world: &World) {
        let entity_id = player_arc.get_entity().entity_id;
        let watched = player_arc.watched_section.load();
        self.player_last_watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entity_id, watched);
        let ids = self
            .chunk_index
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .collect_watched(watched, entity_id);
        for id in ids {
            if let Some(tracked) = self.get_tracked_entity(id) {
                tracked.update_player(player_arc, world);
            }
        }
    }

    /// Vanilla `PlayerList.respawn` -> viewers drop the dead entity, then spawn it fresh.
    pub fn respawn_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        if let Some(tracked) = self.remove_tracked(entity.get_entity().entity_id) {
            self.remove_active(&tracked);
            self.snapshot_dirty.store(true, Ordering::Release);
            tracked.broadcast_removed(world);
        }
        self.add_entity(entity, world);
    }

    /// Vanilla `PlayerList.respawn` recreates the player -> forget and re-pair it as a viewer.
    pub fn repair_respawned_player(&self, player: &Arc<Player>, world: &World) {
        let entity_id = player.get_entity().entity_id;
        self.player_last_watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entity_id, player.watched_section.load());
        for entry in &self.entity_map {
            if *entry.key() != entity_id {
                entry.value().forget_player(player);
                entry.value().update_player(player, world);
            }
        }
    }

    /// Pairs entities in chunks whose packet was just queued for `player`.
    pub fn update_player_chunks(
        &self,
        player: &Arc<Player>,
        world: &World,
        chunks: &[Vector2<i32>],
    ) {
        if chunks.is_empty() {
            return;
        }
        let entity_id = player.get_entity().entity_id;
        let ids = self
            .chunk_index
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .collect_chunks(chunks, entity_id);
        for id in ids {
            if let Some(tracked) = self.get_tracked_entity(id) {
                tracked.update_player(player, world);
            }
        }
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase, world: &World) {
        let entity_id = entity.get_entity().entity_id;
        if let Some(player) = entity.get_player() {
            self.player_last_watched
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&entity_id);
            for entry in &self.entity_map {
                entry.value().remove_player(player);
            }
        }

        if let Some(tracked) = self.remove_tracked(entity_id) {
            self.remove_active(&tracked);
            self.snapshot_dirty.store(true, Ordering::Release);
            tracked.broadcast_removed(world);
        }
    }

    pub fn update_player_position(&self, player: &Arc<Player>, _world: &World) {
        let player_id = player.get_entity().entity_id;
        if let Some(tracked) = self.entity_map.get(&player_id) {
            tracked.set_flag(TRACKED_FLAG_POS_DIRTY, true, Relaxed);
        }
    }

    pub fn update_entity_position(&self, entity: &dyn EntityBase, world: &World) {
        let entity_id = entity.get_entity().entity_id;
        if let Some(tracked) = self.get_tracked_entity(entity_id) {
            tracked.set_flag(TRACKED_FLAG_SLEEPING, false, Ordering::Release);
            self.add_active(&tracked);
            let new_pos = entity.get_entity().packed_section_pos.load(Relaxed);
            tracked.last_section_pos.store(new_pos, Relaxed);
            self.on_entity_chunk_changed(entity_id);
            let players = world.players.load();
            tracked.update_players(players.as_ref(), world);
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn update_all(&self, world: &World) {
        if self.entity_map.is_empty() {
            return;
        }
        let players = world.players.load();
        let all_snapshots: Vec<PlayerViewSnapshot<'_>> = players
            .iter()
            .map(|player| {
                let entity = player.get_entity();
                PlayerViewSnapshot {
                    player,
                    entity_id: entity.entity_id,
                    pos: entity.pos.load(),
                    watched: player.watched_section.load(),
                    view_distance: get_view_distance(player).get() as i32,
                }
            })
            .collect();

        // Check the small player set first so we know which players moved or changed watched
        // chunks, and keep sleeping entities off the full-world snapshot scan.
        let mut moved_snapshots: Vec<PlayerViewSnapshot<'_>> = Vec::new();
        let mut moved_prev_watched: Vec<Option<Cylindrical>> = Vec::new();
        {
            let mut last_watched = self
                .player_last_watched
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for snap in &all_snapshots {
                let prev_watched = last_watched.insert(snap.entity_id, snap.watched);
                let watched_changed = prev_watched != Some(snap.watched);
                if let Some(tracked) = self.entity_map.get(&snap.entity_id) {
                    let new_pos = tracked.entity.get_entity().packed_section_pos.load(Relaxed);
                    let old_pos = tracked.last_section_pos.load(Relaxed);
                    let section_changed = old_pos != new_pos;
                    let sub_section_moved =
                        tracked.test_and_clear_flag(TRACKED_FLAG_POS_DIRTY, Relaxed);
                    if section_changed || sub_section_moved || watched_changed {
                        let chunk_changed = (old_pos ^ new_pos) >> 20 != 0;
                        tracked.update_players_from_snapshots(&all_snapshots, chunk_changed);
                        if section_changed {
                            tracked.last_section_pos.store(new_pos, Relaxed);
                        }
                        moved_snapshots.push(*snap);
                        moved_prev_watched.push(prev_watched);
                    }
                }
            }
        }
        if !moved_snapshots.is_empty() && moved_snapshots.len() < all_snapshots.len() {
            let moved_set = (moved_snapshots.len() > 16).then(|| {
                moved_snapshots
                    .iter()
                    .map(|snap| snap.entity_id)
                    .collect::<FxHashSet<i32>>()
            });
            for snap in &all_snapshots {
                let already_updated = moved_set.as_ref().map_or_else(
                    || {
                        moved_snapshots
                            .iter()
                            .any(|m| m.entity_id == snap.entity_id)
                    },
                    |set| set.contains(&snap.entity_id),
                );
                if !already_updated && let Some(tracked) = self.entity_map.get(&snap.entity_id) {
                    tracked.update_players_from_snapshots(&moved_snapshots, false);
                }
            }
        }

        let update_tracked = |tracked: &Arc<TrackedEntity>| {
            if tracked.entity.get_player().is_none() {
                if tracked.is_tracker_sleeping() {
                    if !moved_snapshots.is_empty() {
                        tracked.update_players_from_snapshots(&moved_snapshots, false);
                    }
                    return;
                }
                if !all_snapshots.is_empty() {
                    let new_pos = tracked.entity.get_entity().packed_section_pos.load(Relaxed);
                    let old_pos = tracked.last_section_pos.load(Relaxed);
                    let section_changed = old_pos != new_pos;
                    let sub_section_moved = tracked.flag(TRACKED_FLAG_POS_DIRTY, Relaxed)
                        && tracked.test_and_clear_flag(TRACKED_FLAG_POS_DIRTY, Relaxed);
                    if section_changed || sub_section_moved {
                        let chunk_changed = (old_pos ^ new_pos) >> 20 != 0;
                        tracked.update_players_from_snapshots(&all_snapshots, chunk_changed);
                        if section_changed {
                            tracked.last_section_pos.store(new_pos, Relaxed);
                        }
                    } else if !moved_snapshots.is_empty() {
                        tracked.update_players_from_snapshots(&moved_snapshots, false);
                    }
                }
                tracked.send_changes(world);
            } else if tracked.entity.get_entity().synched_data.is_dirty() {
                tracked.send_dirty_entity_data(tracked.entity.get_entity(), world);
            }
        };

        // 1) Always process active (non-sleeping) entities via `active_list`.
        let mut scratch = self
            .active_scratch
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        scratch.clear();
        let list = self
            .active_list
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        scratch.extend(list.iter().cloned());
        drop(list);
        if scratch.len() < 512 {
            for tracked in scratch.iter() {
                update_tracked(tracked);
            }
        } else {
            scratch
                .par_iter()
                .with_min_len(256)
                .for_each(update_tracked);
        }
        scratch.clear();
        drop(scratch);

        // 2) For sleeping entities when players moved, query only `current ∪ prev` chunks via
        // `chunk_index` instead of scanning the full world snapshot.
        if !moved_snapshots.is_empty() {
            if moved_prev_watched.iter().all(Option::is_some) {
                let mut per_player_ids: Vec<Vec<i32>> = vec![Vec::new(); moved_snapshots.len()];
                {
                    let index = self
                        .chunk_index
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    for ((snap, prev), ids) in moved_snapshots
                        .iter()
                        .zip(moved_prev_watched.iter())
                        .zip(per_player_ids.iter_mut())
                    {
                        if let Some(prev_watched) = *prev {
                            index.collect_watched_union(
                                snap.watched,
                                prev_watched,
                                snap.entity_id,
                                ids,
                            );
                        }
                    }
                }
                for (snap, ids) in moved_snapshots.iter().zip(per_player_ids.iter()) {
                    let single = std::slice::from_ref(snap);
                    for &id in ids {
                        if let Some(tracked) = self.get_tracked_entity(id)
                            && tracked.flag(TRACKED_FLAG_SLEEPING, Ordering::Acquire)
                        {
                            tracked.update_players_from_snapshots(single, false);
                            if tracked.bedrock_watchers.load(Relaxed) != 0 {
                                self.wake_entity(id);
                            }
                        }
                    }
                }
            } else {
                // First tick for a player that bypassed `pair_new_player_with_tracked_entities`:
                // fall back to full snapshot once to guarantee no stale viewer pairing remains.
                let tracked_entities = self.snapshot();
                let update_sleeping = |tracked: &Arc<TrackedEntity>| {
                    if tracked.entity.get_player().is_none()
                        && tracked.flag(TRACKED_FLAG_SLEEPING, Ordering::Acquire)
                    {
                        tracked.update_players_from_snapshots(&moved_snapshots, false);
                        if tracked.bedrock_watchers.load(Relaxed) != 0 {
                            self.wake_entity(tracked.entity_id);
                        }
                    }
                };
                if tracked_entities.len() < 512 {
                    for tracked in tracked_entities.iter() {
                        update_sleeping(tracked);
                    }
                } else {
                    tracked_entities
                        .par_iter()
                        .with_min_len(256)
                        .for_each(update_sleeping);
                }
            }
        }
    }
}
