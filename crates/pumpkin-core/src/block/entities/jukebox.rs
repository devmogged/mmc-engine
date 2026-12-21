use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use pumpkin_data::data_component_impl::JukeboxPlayableImpl;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_nbt::{
    Nbt,
    compound::NbtCompound,
    deserializer::{NbtReadHelperJava, NbtStreamReader},
};
use pumpkin_protocol::codec::item_stack_seralizer::item_client_nbt;
use pumpkin_util::math::position::BlockPos;
use rand::RngExt;

use crate::block::entities::BlockEntity;
use crate::world::World;
use pumpkin_data::block_properties::JukeboxLikeProperties;
use pumpkin_data::{Block, BlockStateId};
use pumpkin_inventory::{Clearable, Inventory};

/// Matches vanilla's `JukeboxBlockEntity`
pub struct JukeboxBlockEntity {
    position: BlockPos,
    world: OnceLock<Weak<World>>,
    /// The record item stored in the jukebox (`RecordItem` in NBT)
    record_stack: Arc<Mutex<ItemStack>>,
    /// Serializes record snapshots, storage, playback, and `has_record` updates.
    record_transition: Mutex<()>,
    /// Ticks since the current song started playing
    ticks_since_song_started: AtomicU64,
    /// Length of the current song in ticks (0 if not playing)
    song_length_ticks: AtomicU64,
    dirty: AtomicBool,
    comparator_dirty: AtomicBool,
}

const RECORD_ITEM_NBT_KEY: &str = "RecordItem";
const TICKS_SINCE_SONG_STARTED_NBT_KEY: &str = "ticks_since_song_started";

impl BlockEntity for JukeboxBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let record_stack = nbt
            .get_compound(RECORD_ITEM_NBT_KEY)
            .and_then(ItemStack::read_item_stack)
            .unwrap_or_else(|| ItemStack::EMPTY.clone());

        let (ticks_since_song_started, song_length_ticks) = if let Some(raw_ticks) =
            nbt.get_long(TICKS_SINCE_SONG_STARTED_NBT_KEY)
            && raw_ticks >= 0
            && let Some(length) = record_stack
                .get_data_component::<JukeboxPlayableImpl>()
                .and_then(JukeboxPlayableImpl::length_in_ticks)
        {
            let ticks = raw_ticks as u64;
            let end_ticks = length.saturating_add(Self::SONG_END_PADDING_TICKS);
            if ticks < end_ticks {
                (ticks, end_ticks)
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };

        Self {
            position,
            world: OnceLock::new(),
            record_stack: Arc::new(Mutex::new(record_stack)),
            record_transition: Mutex::new(()),
            ticks_since_song_started: AtomicU64::new(ticks_since_song_started),
            song_length_ticks: AtomicU64::new(song_length_ticks),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let record = self
            .record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record_nbt) = record.to_nbt() {
            nbt.put(RECORD_ITEM_NBT_KEY, record_nbt);
        }

        if self.song_length_ticks.load(Ordering::Relaxed) > 0 {
            let ticks = self.ticks_since_song_started.load(Ordering::Relaxed);
            nbt.put_long(TICKS_SINCE_SONG_STARTED_NBT_KEY, ticks as i64);
        }
    }

    fn needs_tick(&self) -> bool {
        self.world.get().is_none()
            || self.song_length_ticks.load(Ordering::Relaxed) > 0
            || self.is_comparator_dirty()
    }

    fn tick(&self, world: &Arc<World>) {
        self.world.get_or_init(|| Arc::downgrade(world));
        let song_length = self.song_length_ticks.load(Ordering::Relaxed);
        if song_length > 0 {
            let ticks = self.ticks_since_song_started.load(Ordering::Relaxed);
            if ticks >= song_length {
                self.stop_playing();
            } else {
                if ticks.is_multiple_of(20) {
                    world.emit_game_event(
                        pumpkin_data::game_event::GameEvent::JukeboxPlay.name(),
                        self.position.to_centered_f64(),
                    );
                    let random_color = rand::rng().random_range(0..4) as f32 / 24.0;
                    world.spawn_particle(
                        pumpkin_util::math::vector3::Vector3::new(
                            f64::from(self.position.0.x) + 0.5,
                            f64::from(self.position.0.y) + 1.2,
                            f64::from(self.position.0.z) + 0.5,
                        ),
                        pumpkin_util::math::vector3::Vector3::new(random_color, 0.0, 0.0),
                        1.0,
                        0,
                        pumpkin_data::particle::Particle::Note,
                    );
                }
                self.ticks_since_song_started
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn is_comparator_dirty(&self) -> bool {
        self.comparator_dirty.load(Ordering::Relaxed)
    }

    fn clear_comparator_dirty(&self) {
        self.comparator_dirty.store(false, Ordering::Relaxed);
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Ok(record) = self.record_stack.try_lock()
            && let Some(record_nbt) = item_client_nbt(&record)
        {
            nbt.put("RecordItem", NbtTag::Compound(record_nbt));
        }
        nbt.put_long(
            "ticks_since_song_started",
            self.ticks_since_song_started.load(Ordering::Relaxed) as i64,
        );
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let record_guard = self.record_stack.lock().ok();
        let record = record_guard.as_deref();
        Some(build_jukebox_actor(
            self.position,
            record,
            self.ticks_since_song_started.load(Ordering::Relaxed),
        ))
    }

    fn set_world(&self, world: Weak<World>) {
        let _ = self.world.set(world);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }

    fn on_block_replaced(self: Arc<Self>, world: &Arc<World>, position: &BlockPos) {
        self.world.get_or_init(|| Arc::downgrade(world));
        let record = self.clear_record();
        if !record.is_empty() {
            let spawn_pos = pumpkin_util::math::vector3::Vector3::new(
                f64::from(position.0.x) + 0.5 + rand::rng().random_range(-0.35..0.35),
                f64::from(position.0.y) + 1.01,
                f64::from(position.0.z) + 0.5 + rand::rng().random_range(-0.35..0.35),
            );
            let entity = crate::entity::Entity::new(
                world.clone(),
                spawn_pos,
                &pumpkin_data::entity::EntityType::ITEM,
            );
            let item_entity = Arc::new(crate::entity::item::ItemEntity::new(entity, record));
            world.spawn_entity(item_entity);
        }
        world.emit_game_event(
            pumpkin_data::game_event::GameEvent::JukeboxStopPlay.name(),
            position.to_centered_f64(),
        );
        world.sync_world_event(
            pumpkin_data::world::WorldEvent::SoundStopJukeboxSong,
            *position,
            0,
        );
    }
}

impl JukeboxBlockEntity {
    pub const ID: &'static str = "minecraft:jukebox";
    pub const SONG_END_PADDING_TICKS: u64 = 20;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            world: OnceLock::new(),
            record_stack: Arc::new(Mutex::new(ItemStack::EMPTY.clone())),
            record_transition: Mutex::new(()),
            ticks_since_song_started: AtomicU64::new(0),
            song_length_ticks: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    /// Get the current record stack
    pub fn get_record(&self) -> ItemStack {
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Same one-slot admission as the ordinary native inventory.
    #[must_use]
    pub fn accepts_record(stack: &ItemStack) -> bool {
        stack.item_count == 1 && stack.get_data_component::<JukeboxPlayableImpl>().is_some()
    }

    /// Saved state for a newly transferred record, including native song timing.
    pub(crate) fn checkpoint_image(
        world: &World,
        position: BlockPos,
        record: &ItemStack,
    ) -> (BlockStateId, NbtCompound, Option<i32>) {
        let playing = record
            .get_data_component::<JukeboxPlayableImpl>()
            .and_then(|song| Some((Self::song_event_id(world, song)?, song.length_in_ticks()?)));
        let next = Self::new(position);
        if let Some((_, length)) = playing {
            next.start_playing(length.saturating_add(Self::SONG_END_PADDING_TICKS));
        }
        next.set_record(record.clone());
        let mut image = NbtCompound::new();
        next.write_internal(&mut image);
        let state = JukeboxLikeProperties {
            has_record: !record.is_empty(),
        }
        .to_state_id(&Block::JUKEBOX);
        (state, image, playing.map(|(id, _)| id))
    }

    /// Validate the exact saved native representation used by record-only replay.
    #[must_use]
    pub fn valid_record_image(state: BlockStateId, pos: BlockPos, tag: &NbtCompound) -> bool {
        if !state.is_vanilla() || state.to_block() != &Block::JUKEBOX {
            return false;
        }
        let replay = Self::from_nbt(tag, pos);
        let record = replay.get_record();
        if JukeboxLikeProperties::from_state_id(state).has_record == record.is_empty()
            || (!record.is_empty() && !Self::accepts_record(&record))
        {
            return false;
        }
        let mut exact = NbtCompound::new();
        replay.write_internal(&mut exact);
        &exact == tag
    }

    /// Set the record stack - matches vanilla's `setStack()`
    /// Note: The caller is responsible for updating block state and playing music
    // TODO vanilla `JukeboxPlayable.tryInsertIntoJukebox` uses `setTheItem` (item, HAS_RECORD, play).
    // This only writes the stack; the block applies HAS_RECORD and playback afterwards.
    pub fn set_record(&self, stack: ItemStack) {
        let _transition = self.lock_record_transition();
        *self
            .record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = stack;
        self.mark_dirty();
    }

    /// Clear the stack and return what was there - used for dropping
    pub fn clear_record(&self) -> ItemStack {
        let _transition = self.lock_record_transition();
        self.stop_playing();
        let mut record = self
            .record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let taken = record.clone();
        *record = ItemStack::EMPTY.clone();
        self.mark_dirty();
        taken
    }

    fn lock_record_transition(&self) -> std::sync::MutexGuard<'_, ()> {
        self.record_transition
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Start playing a song with the given length in ticks
    pub fn start_playing(&self, length_in_ticks: u64) {
        self.ticks_since_song_started.store(0, Ordering::Relaxed);
        self.song_length_ticks
            .store(length_in_ticks, Ordering::Relaxed);
        self.mark_dirty();
    }

    /// The client plays records through the synced song registry, keyed by jukebox position.
    pub fn song_event_id(world: &World, playable: &JukeboxPlayableImpl) -> Option<i32> {
        let id = match playable {
            JukeboxPlayableImpl::Named(_) | JukeboxPlayableImpl::DynamicNamed(_) => {
                playable.registry_id()?
            }
            JukeboxPlayableImpl::Inline { .. } => {
                const REGISTRY: &str = "minecraft:jukebox_song";
                let server = world.server.upgrade()?;
                let packs = &server.datapack_manager;
                let entry = packs
                    .get_custom_registry_entries(REGISTRY)
                    .into_iter()
                    .find(|entry| {
                        let Some(data) = entry.data.as_deref() else {
                            return false;
                        };
                        let Ok(nbt) = Nbt::read_unnamed(&mut NbtReadHelperJava::new(
                            NbtStreamReader(&mut std::io::Cursor::new(data)),
                        )) else {
                            return false;
                        };
                        JukeboxPlayableImpl::read_data(&NbtTag::Compound(nbt.root_tag)).as_ref()
                            == Some(playable)
                    })?;
                packs.get_dynamic_registry_raw_id(REGISTRY, &entry.entry_id)?
            }
        };
        i32::try_from(id).ok()
    }

    /// Block state, song and world events for the record now in the slot.
    fn sync_record_state(&self, record: &ItemStack) {
        let inserted = !record.is_empty();
        if let Some(world) = self.world.get().and_then(Weak::upgrade) {
            let playable_song =
                record
                    .get_data_component::<JukeboxPlayableImpl>()
                    .and_then(|song| {
                        Some((Self::song_event_id(&world, song)?, song.length_in_ticks()?))
                    });
            let (block, _) = world.get_block_and_state(&self.position);
            if block == &pumpkin_data::Block::JUKEBOX {
                let state_id = pumpkin_data::block_properties::JukeboxLikeProperties {
                    has_record: inserted,
                }
                .to_state_id(block);
                world.set_block_state(
                    &self.position,
                    state_id,
                    pumpkin_world::world::BlockFlags::NOTIFY_ALL,
                );
                world.emit_game_event(
                    pumpkin_data::game_event::GameEvent::BlockChange.name(),
                    self.position.to_centered_f64(),
                );
                if inserted && let Some((id, length)) = playable_song {
                    self.start_playing(length.saturating_add(Self::SONG_END_PADDING_TICKS));
                    Self::record_sound(&world, self.position, Some(id));
                } else {
                    self.stop_playing();
                    Self::record_sound(&world, self.position, None);
                }
            }
        } else if let Some(length) = record
            .get_data_component::<JukeboxPlayableImpl>()
            .and_then(JukeboxPlayableImpl::length_in_ticks)
        {
            self.start_playing(length.saturating_add(Self::SONG_END_PADDING_TICKS));
        } else {
            self.stop_playing();
        }
    }

    /// Publish the same player-visible record events after the cell is committed.
    pub(crate) fn announce_record(world: &Arc<World>, position: BlockPos, song: Option<i32>) {
        world.emit_game_event(
            pumpkin_data::game_event::GameEvent::BlockChange.name(),
            position.to_centered_f64(),
        );
        Self::record_sound(world, position, song);
    }

    fn record_sound(world: &Arc<World>, position: BlockPos, song: Option<i32>) {
        let (event, data) = song.map_or(
            (pumpkin_data::world::WorldEvent::SoundStopJukeboxSong, 0),
            |id| (pumpkin_data::world::WorldEvent::SoundPlayJukeboxSong, id),
        );
        world.sync_world_event(event, position, data);
        if song.is_some() {
            world.update_neighbors(&position, None);
        }
    }

    /// Stop playing the current song
    pub fn stop_playing(&self) {
        self.ticks_since_song_started.store(0, Ordering::Relaxed);
        let playing = self.song_length_ticks.swap(0, Ordering::Relaxed) != 0;
        if playing && let Some(world) = self.world.get().and_then(Weak::upgrade) {
            world.emit_game_event(
                pumpkin_data::game_event::GameEvent::JukeboxStopPlay.name(),
                self.position.to_centered_f64(),
            );
            world.sync_world_event(
                pumpkin_data::world::WorldEvent::SoundStopJukeboxSong,
                self.position,
                0,
            );
            world.update_neighbors(&self.position, None);
        }
        self.mark_dirty();
    }

    /// Check if a song is currently playing
    pub fn is_playing(&self) -> bool {
        let song_length = self.song_length_ticks.load(Ordering::Relaxed);
        if song_length == 0 {
            return false;
        }
        let ticks = self.ticks_since_song_started.load(Ordering::Relaxed);
        ticks < song_length
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }
}

/// Implements single-slot inventory for jukebox (matches vanilla's `SingleStackInventory`)
// TODO vanilla `splitTheItem` is `setTheItem(EMPTY)`: `HAS_RECORD` then song stop. `remove_stack` stops first.
// TODO vanilla `setTheItem` always notifies and play/stop. `update_stack` only syncs when emptiness flips.
impl Inventory for JukeboxBlockEntity {
    fn size(&self) -> usize {
        1
    }

    fn is_empty(&self) -> bool {
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    fn get_stack(&self, _slot: usize) -> ItemStack {
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn remove_stack(&self, _slot: usize) -> ItemStack {
        let _transition = self.lock_record_transition();
        self.stop_playing();
        let taken = {
            let mut record = self
                .record_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let taken = record.clone();
            *record = ItemStack::EMPTY.clone();
            taken
        };
        if !taken.is_empty()
            && let Some(world) = self.world.get().and_then(Weak::upgrade)
        {
            let (block, _) = world.get_block_and_state(&self.position);
            if block == &pumpkin_data::Block::JUKEBOX {
                let state_id =
                    pumpkin_data::block_properties::JukeboxLikeProperties { has_record: false }
                        .to_state_id(block);
                world.set_block_state(
                    &self.position,
                    state_id,
                    pumpkin_world::world::BlockFlags::NOTIFY_ALL,
                );
                world.sync_world_event(
                    pumpkin_data::world::WorldEvent::SoundStopJukeboxSong,
                    self.position,
                    0,
                );
                world.emit_game_event(
                    pumpkin_data::game_event::GameEvent::BlockChange.name(),
                    self.position.to_centered_f64(),
                );
            }
        }
        self.mark_dirty();
        taken
    }

    fn remove_stack_specific(&self, _slot: usize, _amount: u8) -> ItemStack {
        // Jukebox only holds one item, so remove the whole stack
        self.remove_stack(0)
    }

    fn set_stack(&self, _slot: usize, stack: ItemStack) {
        let _transition = self.lock_record_transition();
        let record = stack.clone();
        *self
            .record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = stack;
        self.sync_record_state(&record);
        self.mark_dirty();
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        if slot >= self.size() {
            return false;
        }
        let _transition = self.lock_record_transition();
        let (updated, inserted_or_removed, record) = {
            let mut record = self
                .record_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let had_record = !record.is_empty();
            let updated = update(&mut record);
            let changed = updated && had_record == record.is_empty();
            (updated, changed, record.clone())
        };
        if inserted_or_removed {
            // Taking the record out stops the song, like `remove_stack`.
            if record.is_empty() {
                self.stop_playing();
            }
            self.sync_record_state(&record);
        }
        updated
    }

    fn get_max_count_per_stack(&self) -> u8 {
        1
    }

    fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
        slot == 0
            && self.is_empty()
            // Vanilla 26.3 JukeboxBlockEntity.canPlaceItem checks only for
            // JUKEBOX_PLAYABLE and an empty slot. Resolving a song's registry
            // ID is a playback concern, not a prerequisite for insertion.
            && stack.get_data_component::<JukeboxPlayableImpl>().is_some()
    }

    /// Vanilla `canTakeItem`: only into a container with an empty slot, so a pulled record always fits.
    fn can_transfer_to(
        &self,
        hopper_inventory: &dyn Inventory,
        _slot: usize,
        _stack: &ItemStack,
    ) -> bool {
        (0..hopper_inventory.size()).any(|slot| hopper_inventory.get_stack(slot).is_empty())
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for JukeboxBlockEntity {
    fn clear(&self) {
        let _transition = self.lock_record_transition();
        self.stop_playing();
        *self
            .record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ItemStack::EMPTY.clone();
        self.mark_dirty();
    }
}

/// Builds the Bedrock block-actor NBT for jukeboxes.
#[must_use]
pub fn build_jukebox_actor(
    position: BlockPos,
    record: Option<&ItemStack>,
    ticks_since_song_started: u64,
) -> NbtCompound {
    let mut builder = super::bedrock::BedrockBlockActorBuilder::new("Jukebox", position)
        .put_long("TicksSinceSongStarted", ticks_since_song_started as i64);

    if let Some(record_stack) = record
        && !record_stack.is_empty()
    {
        let mut rec_nbt = NbtCompound::new();
        rec_nbt.put_string(
            "Name",
            super::bedrock::bedrock_item_name(record_stack.item.registry_key),
        );
        rec_nbt.put_byte("Count", 1);
        builder = builder.put_compound("RecordItem", rec_nbt);
    }

    builder.finish()
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use pumpkin_data::item::Item;

    #[test]
    fn saved_record_requires_a_matching_native_slot_and_exact_identity() {
        let pos = BlockPos::new(17, 64, 31);
        let jukebox = JukeboxBlockEntity::new(pos);
        let disc = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
        assert!(JukeboxBlockEntity::accepts_record(&disc));
        assert!(!JukeboxBlockEntity::accepts_record(
            &disc.copy_with_count(2)
        ));
        assert!(!JukeboxBlockEntity::accepts_record(&ItemStack::new(
            1,
            &Item::STONE
        )));
        jukebox.set_record(disc);
        let mut image = NbtCompound::new();
        jukebox.write_internal(&mut image);
        let loaded = JukeboxLikeProperties { has_record: true }.to_state_id(&Block::JUKEBOX);
        let empty = JukeboxLikeProperties { has_record: false }.to_state_id(&Block::JUKEBOX);
        assert!(JukeboxBlockEntity::valid_record_image(loaded, pos, &image));
        assert!(!JukeboxBlockEntity::valid_record_image(empty, pos, &image));
        assert!(!JukeboxBlockEntity::valid_record_image(
            loaded,
            pos.up(),
            &image
        ));
        image.put_int("UnexpectedPayload", 21);
        assert!(!JukeboxBlockEntity::valid_record_image(loaded, pos, &image));
    }
}
