use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase, living::LivingEntity};
use crate::plugin::api::events::player::player_teleport::TeleportCause;
use crate::world::World;
use crossbeam::atomic::AtomicCell;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::MapIdImpl;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::Sound;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockDirection};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CMapItemData, CSetEntityMetadata, MapPatch, Metadata};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::{boundingbox::BoundingBox, vector3::Vector3};

const PRIVATE_OWNER: &str = "PumpkinPrivateContainerOwner";

struct FrameContents {
    item: ItemStack,
    owner: Option<String>,
}

/// An item frame or glow item frame.
///
/// Holds the displayed item and its rotation so that comparators can read the
/// frame's analog output and so frames from vanilla worlds keep their data
/// across save cycles.
pub struct ItemFrameEntity {
    pub(crate) last_damage: std::sync::OnceLock<super::LastDamage>,
    entity: Entity,
    contents: Mutex<FrameContents>,
    /// Rotation of the displayed item, always in `0..8`.
    rotation: AtomicU8,
    /// The direction the frame faces, i.e. the axis pointing away from the
    /// block it hangs on. Stored as the vanilla 3D direction index
    /// (0 = down, 1 = up, 2 = north, 3 = south, 4 = west, 5 = east).
    facing: AtomicU8,
    item_drop_chance: AtomicCell<f32>,
    invisible: AtomicBool,
    fixed: AtomicBool,
    end_ship_marker: AtomicBool,
}

impl ItemFrameEntity {
    /// Facing used when a frame is created without NBT, matching vanilla.
    const DEFAULT_FACING: BlockDirection = BlockDirection::South;

    pub fn new(entity: Entity) -> Self {
        let facing = Self::DEFAULT_FACING.to_index();
        // The spawn packet reads the direction from the entity data field, so
        // it has to agree with `facing` or the frame spawns facing elsewhere.
        entity.data.store(i32::from(facing), Ordering::Relaxed);
        Self {
            last_damage: std::sync::OnceLock::new(),
            entity,
            contents: Mutex::new(FrameContents {
                item: ItemStack::EMPTY.clone(),
                owner: None,
            }),
            rotation: AtomicU8::new(0),
            facing: AtomicU8::new(facing),
            item_drop_chance: AtomicCell::new(1.0),
            invisible: AtomicBool::new(false),
            fixed: AtomicBool::new(false),
            end_ship_marker: AtomicBool::new(false),
        }
    }

    pub const fn is_glow(&self) -> bool {
        self.entity.entity_type.id == EntityType::GLOW_ITEM_FRAME.id
    }

    pub const fn get_add_item_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameAddItem
        } else {
            Sound::EntityItemFrameAddItem
        }
    }

    pub const fn get_remove_item_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameRemoveItem
        } else {
            Sound::EntityItemFrameRemoveItem
        }
    }

    pub const fn get_rotate_item_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameRotateItem
        } else {
            Sound::EntityItemFrameRotateItem
        }
    }

    pub const fn get_break_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameBreak
        } else {
            Sound::EntityItemFrameBreak
        }
    }

    pub const fn get_place_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFramePlace
        } else {
            Sound::EntityItemFramePlace
        }
    }

    pub fn get_facing(&self) -> BlockDirection {
        BlockDirection::from_index(self.facing.load(Ordering::Relaxed))
            .unwrap_or(Self::DEFAULT_FACING)
    }

    pub fn set_facing(&self, facing: BlockDirection) {
        let index = facing.to_index();
        self.facing.store(index, Ordering::Relaxed);
        self.entity.data.store(i32::from(index), Ordering::Relaxed);
        // ItemFrame.setDirection derives the body angle from the supporting
        // face. The displayed item's eighth turns are independent.
        let (yaw, pitch) = match facing {
            BlockDirection::Down => (0.0, 90.0),
            BlockDirection::Up => (0.0, -90.0),
            BlockDirection::South => (0.0, 0.0),
            BlockDirection::West => (90.0, 0.0),
            BlockDirection::North => (180.0, 0.0),
            BlockDirection::East => (270.0, 0.0),
        };
        self.entity.set_rotation(yaw, pitch);
    }

    pub fn get_item(&self) -> ItemStack {
        self.contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .clone()
    }

    pub fn is_end_ship_marker(&self) -> bool {
        self.end_ship_marker.load(Ordering::Relaxed)
    }

    pub(crate) fn check_private_support(&self, owner: &str) {
        if self.is_fixed() || crate::entity::private_container::frame_self_support(self, owner) {
            return;
        }
        let world = self.entity.world.load();
        let facing = self.get_facing();
        let offset = facing.to_offset();
        let anchor = self.entity.block_pos.load();
        let support = anchor.offset(facing.opposite().to_offset());
        let Some(state) = world.get_block_state_id_if_loaded(&support) else {
            return;
        };
        let state = state.to_state();
        let diode = facing.is_horizontal()
            && (state.id.to_block_id() == Block::REPEATER.id
                || state.id.to_block_id() == Block::COMPARATOR.id);
        let center = self.entity.pos.load();
        let thickness = |axis| if axis == 0 { 0.375 } else { 0.03125 };
        let half = Vector3::new(
            thickness(offset.x),
            thickness(offset.y),
            thickness(offset.z),
        );
        let bounds = BoundingBox {
            min: center - half,
            max: center + half,
        };
        if (state.is_solid() || diode) && world.is_space_empty(bounds) {
            return;
        }
        world.discard_entity_with(self, || {
            if world.level_info.load().game_rules.entity_drops {
                self.drop_item(None, true);
            }
        });
    }

    /// Snapshot an eligible reference item before this frame is published.
    pub fn deferred_private_source(&self) -> Option<ItemStack> {
        let contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if contents.owner.is_some()
            || contents.item.is_empty()
            || self.is_fixed()
            || self.is_invisible()
        {
            return None;
        }
        Some(contents.item.clone())
    }

    /// Reserve the exact reference item without replacing the native frame.
    /// Called before tracking begins; the shared tracker must never publish
    /// the private reference to all viewers.
    pub fn reserve_private_source(&self, expected: &ItemStack, owner: &str) -> bool {
        let mut contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if owner.is_empty()
            || contents.owner.is_some()
            || contents.item.is_empty()
            || contents.item.to_nbt() != expected.to_nbt()
            || self.is_fixed()
            || self.is_invisible()
        {
            return false;
        }
        contents.owner = Some(owner.to_owned());
        self.entity
            .synched_data
            .omit_before_tracking(pumpkin_data::tracked_data::item_frame::ITEM);
        true
    }

    pub fn private_source(&self) -> Option<(String, ItemStack)> {
        let contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((contents.owner.as_ref()?.clone(), contents.item.clone()))
    }

    /// Verify that the checkpointed entity still owns this exact reference.
    /// Callers hold the world checkpoint and entity mutation gates.
    pub fn private_source_matches_record(&self, record: &NbtCompound) -> bool {
        self.private_source().is_some_and(|(owner, item)| {
            record.get_string(PRIVATE_OWNER) == Some(owner.as_str())
                && item.to_nbt().as_ref() == record.get_compound("Item")
        })
    }

    /// Re-project the immutable reference after a provider changes its claims.
    /// Never store this owner-specific value in the shared metadata tracker.
    pub fn refresh_private_views(&self) {
        let Some((owner, item)) = self.private_source() else {
            return;
        };
        let world = self.entity.world.load();
        let Some(tracked) = world
            .entity_tracker
            .get_tracked_entity(self.entity.entity_id)
        else {
            return;
        };
        for player in world.players.load().iter() {
            if !tracked.is_seen_by(&player.get_entity().entity_uuid) {
                continue;
            }
            let stack = if crate::entity::private_container::frame_visible(self, &owner, player) {
                item.clone()
            } else {
                ItemStack::EMPTY.clone()
            };
            let mut data = Vec::new();
            let metadata = Metadata::new(
                pumpkin_data::tracked_data::item_frame::ITEM,
                ItemStackSerializer::from(stack),
            );
            if metadata
                .write(&mut data, &pumpkin_data::packet::CURRENT_MC_VERSION)
                .is_ok()
            {
                data.push(255);
                player.try_send_client_packet(&CSetEntityMetadata::new(
                    self.entity.entity_id.into(),
                    data.into(),
                ));
            }
        }
    }

    pub fn set_item(&self, mut item_stack: ItemStack, update_neighbours: bool) {
        if !item_stack.is_empty() {
            item_stack.item_count = 1;
        }

        let play_sound = !item_stack.is_empty();
        let item_serializer = ItemStackSerializer::from(item_stack.clone());
        let mut contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if contents.owner.is_some() {
            return;
        }
        contents.item = item_stack;

        self.entity.set_synced_data(
            pumpkin_data::tracked_data::item_frame::ITEM,
            item_serializer,
        );
        drop(contents);

        if play_sound {
            self.entity.play_sound(self.get_add_item_sound());
        }

        if update_neighbours {
            let world = self.entity.world.load();
            let pos = self.entity.block_pos.load();
            world.update_neighbors(&pos, None);
        }
    }

    pub fn get_rotation(&self) -> u8 {
        self.rotation.load(Ordering::Relaxed) % 8
    }

    pub fn set_rotation(&self, rotation: u8, update_neighbours: bool) {
        let rot = rotation % 8;
        self.rotation.store(rot, Ordering::Relaxed);

        self.entity
            .set_synced_data(pumpkin_data::tracked_data::item_frame::ROTATION, rot as i32);

        if update_neighbours {
            let world = self.entity.world.load();
            let pos = self.entity.block_pos.load();
            world.update_neighbors(&pos, None);
        }
    }

    pub fn get_drop_chance(&self) -> f32 {
        self.item_drop_chance.load()
    }

    pub fn set_drop_chance(&self, chance: f32) {
        self.item_drop_chance.store(chance);
    }

    pub fn is_fixed(&self) -> bool {
        self.fixed.load(Ordering::Relaxed)
    }

    pub fn set_fixed(&self, fixed: bool) {
        self.fixed.store(fixed, Ordering::Relaxed);
    }

    pub fn is_invisible(&self) -> bool {
        self.invisible.load(Ordering::Relaxed)
    }

    pub fn set_invisible(&self, invisible: bool) {
        self.invisible.store(invisible, Ordering::Relaxed);
    }

    pub fn get_frame_item_stack(&self) -> ItemStack {
        if self.is_glow() {
            ItemStack::new(1, &Item::GLOW_ITEM_FRAME)
        } else {
            ItemStack::new(1, &Item::ITEM_FRAME)
        }
    }

    pub fn get_frame_item_stack_with_data(&self) -> ItemStack {
        let mut stack = self.get_frame_item_stack();
        if let Some(custom_name) = self.entity.custom_name.load().as_ref().clone() {
            stack.set_custom_name(custom_name.to_pretty_console());
        }
        stack
    }

    pub fn get_pick_result(&self) -> ItemStack {
        if self.private_source().is_some() {
            return self.get_frame_item_stack_with_data();
        }
        let framed_stack = self.get_item();
        if framed_stack.is_empty() {
            self.get_frame_item_stack_with_data()
        } else {
            framed_stack
        }
    }

    /// The comparator signal this frame produces.
    ///
    /// Vanilla: `getItem().isEmpty() ? 0 : getRotation() % 8 + 1`.
    pub fn get_analog_output(&self) -> u8 {
        if self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .is_empty()
        {
            0
        } else {
            self.rotation.load(Ordering::Relaxed) % 8 + 1
        }
    }

    /// Sends the framed map's colors to every player in the world that has not
    /// received them yet.
    pub fn send_map_data(&self, world: &World) {
        let stack = self.get_item();
        if !stack.item.has_tag(&tag::Item::MINECRAFT_CLONABLE_MAPS) {
            return;
        }
        let Some(map_id) = stack.get_data_component::<MapIdImpl>().map(|m| m.id) else {
            return;
        };
        let Some(server) = world.server.upgrade() else {
            return;
        };
        let Some(map) = server.map_manager.get_map(map_id) else {
            return;
        };

        for player in world.players.load().iter() {
            let payload = {
                let mut map_data = map.lock().unwrap_or_else(PoisonError::into_inner);
                map_data.take_colors_for(player.entity_id()).map(|colors| {
                    (
                        map_data.scale,
                        map_data.tracking_position,
                        map_data.locked,
                        map_data.decoration_icons().collect::<Vec<_>>(),
                        colors,
                    )
                })
            };
            let Some((scale, tracking_position, locked, icons, colors)) = payload else {
                continue;
            };
            player.try_send_client_packet(&CMapItemData {
                map_id: VarInt(map_id),
                scale,
                tracking_position,
                locked,
                icons: Some(&icons),
                data: Some(MapPatch {
                    columns: 128,
                    rows: 128,
                    x: 0,
                    z: 0,
                    data: &*colors,
                }),
            });
        }
    }

    pub fn drop_item(&self, caused_by: Option<&dyn EntityBase>, with_frame: bool) {
        if self.is_fixed() {
            return;
        }

        let mut contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let private = contents.owner.is_some();
        let item_stack = if private {
            ItemStack::EMPTY.clone()
        } else {
            std::mem::replace(&mut contents.item, ItemStack::EMPTY.clone())
        };
        let item_serializer = ItemStackSerializer::from(ItemStack::EMPTY.clone());
        if !private {
            self.entity.set_synced_data(
                pumpkin_data::tracked_data::item_frame::ITEM,
                item_serializer,
            );
        }
        drop(contents);

        let is_creative_player = caused_by.is_some_and(|s| {
            s.cast_any()
                .downcast_ref::<Player>()
                .is_some_and(Player::is_creative)
        });

        if is_creative_player
            || !self
                .entity
                .world
                .load()
                .level_info
                .load()
                .game_rules
                .entity_drops
        {
            return;
        }

        let y_item_offset = if self.get_facing() == BlockDirection::Down {
            -0.25
        } else {
            0.0
        };
        let offset = Vector3::new(0.0, y_item_offset, 0.0);
        if with_frame {
            self.entity
                .spawn_at_location_with_offset(self.get_frame_item_stack_with_data(), offset);
        }

        if !item_stack.is_empty() {
            let drop_chance = self.item_drop_chance.load();
            if rand::random::<f32>() < drop_chance {
                self.entity
                    .spawn_at_location_with_offset(item_stack, offset);
            }
        }
    }
}

impl EntityBase for ItemFrameEntity {
    fn ignore_explosion(
        &self,
        explosion: &crate::world::Explosion<'_>,
        world: &crate::world::World,
    ) -> bool {
        super::attachment_ignores_explosion(explosion, world)
    }

    fn can_hit(&self) -> bool {
        true
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        let contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item_compound) = contents.item.to_nbt() {
            nbt.put_compound("Item", item_compound);
        }
        if let Some(owner) = &contents.owner {
            nbt.put_string(PRIVATE_OWNER, owner.clone());
        }
        nbt.put_float("ItemDropChance", self.item_drop_chance.load());
        nbt.put_byte("ItemRotation", self.rotation.load(Ordering::Relaxed) as i8);
        nbt.put_byte("Facing", self.facing.load(Ordering::Relaxed) as i8);
        nbt.put_bool("Invisible", self.invisible.load(Ordering::Relaxed));
        nbt.put_bool("Fixed", self.fixed.load(Ordering::Relaxed));
        if self.is_end_ship_marker() {
            nbt.put_bool("PumpkinEndShipMarker", true);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.end_ship_marker.store(
            nbt.get_bool("PumpkinEndShipMarker").unwrap_or(false),
            Ordering::Relaxed,
        );
        {
            let mut contents = self
                .contents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if contents.owner.is_none() {
                if let Some(item_compound) = nbt.get_compound("Item")
                    && let Some(stack) = ItemStack::read_item_stack(item_compound)
                {
                    contents.item = stack;
                }
                contents.owner = nbt.get_string(PRIVATE_OWNER).map(str::to_owned);
            }
        }
        self.rotation.store(
            (nbt.get_byte("ItemRotation").unwrap_or(0) as u8) % 8,
            Ordering::Relaxed,
        );
        let facing = nbt.get_byte("Facing").unwrap_or(0) as u8 % 6;
        self.set_facing(BlockDirection::from_index(facing).unwrap_or(BlockDirection::Down));
        self.item_drop_chance
            .store(nbt.get_float("ItemDropChance").unwrap_or(1.0));
        self.invisible.store(
            nbt.get_bool("Invisible").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.fixed
            .store(nbt.get_bool("Fixed").unwrap_or(false), Ordering::Relaxed);
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    /// Vanilla `HangingEntity.trackingPosition` (MC-311788): the block the frame
    /// hangs in. The client places the frame from it.
    fn tracking_position(&self) -> Vector3<f64> {
        super::hanging_block(self.entity.pos.load(), self.get_facing(), 1, 1)
            .0
            .to_f64()
    }

    /// Vanilla `BlockAttachedEntity.setPos`: it hangs in the block containing the
    /// target and takes its place there.
    fn teleport_with_cause(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
        cause: TeleportCause,
    ) -> Option<Vector3<f64>> {
        let position = self.entity.fire_teleport_event(position)?;
        let position =
            super::hanging_position(BlockPos::floored_v(position), self.get_facing(), 1, 1);
        self.entity
            .teleport_and_return(position, yaw, pitch, &world, cause)?;
        Some(position)
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn init_data_tracker(&self) {
        let contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rotation = self.get_rotation() as i32;

        if contents.owner.is_none() {
            self.entity.set_synced_data(
                pumpkin_data::tracked_data::item_frame::ITEM,
                ItemStackSerializer::from(contents.item.clone()),
            );
        } else {
            self.entity
                .synched_data
                .omit_before_tracking(pumpkin_data::tracked_data::item_frame::ITEM);
        }
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::item_frame::ROTATION, rotation);
    }

    fn send_java_spawn_packets(
        &self,
        client: &crate::net::java::JavaClient,
        send: &mut dyn FnMut(bytes::Bytes),
    ) {
        let spawn_packet = self.entity.create_spawn_packet();
        if let Ok(data) = client.serialize_packet(&spawn_packet) {
            send(data);
        }

        let ver = pumpkin_data::packet::CURRENT_MC_VERSION;
        let item_serializer = ItemStackSerializer::from(match self.private_source() {
            Some((owner, item)) => {
                if client
                    .player
                    .load()
                    .as_ref()
                    .as_ref()
                    .is_some_and(|player| {
                        crate::entity::private_container::frame_visible(self, &owner, player)
                    })
                {
                    item
                } else {
                    ItemStack::EMPTY.clone()
                }
            }
            None => self.get_item(),
        });
        let rotation = self.get_rotation() as i32;

        let mut data = Vec::new();
        let meta_item = Metadata::new(
            pumpkin_data::tracked_data::item_frame::ITEM,
            item_serializer,
        );
        let meta_rot = Metadata::new(pumpkin_data::tracked_data::item_frame::ROTATION, rotation);

        if meta_item.write(&mut data, &ver).is_ok() && meta_rot.write(&mut data, &ver).is_ok() {
            data.push(255);
            let meta_packet = CSetEntityMetadata::new(self.entity.entity_id.into(), data.into());
            if let Ok(meta_data) = client.serialize_packet(&meta_packet) {
                send(meta_data);
            }
        }
    }

    fn interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        if let Some((owner, _)) = self.private_source() {
            if crate::entity::private_container::interact(
                self,
                &owner,
                player,
                !item_stack.is_empty(),
            ) && item_stack.is_empty()
            {
                self.set_rotation(self.get_rotation() + 1, true);
                self.entity.play_sound(self.get_rotate_item_sound());
            }
            return true;
        }
        if self.is_fixed() {
            return false;
        }

        let frame_has_item = !self.get_item().is_empty();
        let has_held_item = !item_stack.is_empty();

        if frame_has_item {
            let new_rot = self.get_rotation() + 1;
            self.set_rotation(new_rot, true);
            self.entity.play_sound(self.get_rotate_item_sound());
            true
        } else if has_held_item && !self.entity.removed.load(Ordering::Relaxed) {
            let mut new_stack = item_stack.clone();
            new_stack.item_count = 1;
            self.set_item(new_stack, true);

            if !player.is_creative() {
                item_stack.decrement(1);
            }
            true
        } else {
            false
        }
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if let Some((owner, _)) = self.private_source() {
            if !crate::entity::private_container::damage(
                self,
                &owner,
                amount,
                damage_type,
                source,
                cause,
            ) {
                self.refresh_private_views();
                return false;
            }
            self.drop_item(cause.or(source), true);
            self.entity.play_sound(self.get_break_sound());
            self.entity.remove();
            return true;
        }
        let fixed = self.is_fixed();
        if self.entity.is_invulnerable_to(&damage_type, cause)
            || (fixed
                && !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY)
                && !cause
                    .and_then(EntityBase::get_player)
                    .is_some_and(Player::is_creative))
        {
            return false;
        }
        let remove_item = !fixed
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION)
            && !self.get_item().is_empty();
        if remove_item {
            self.drop_item(cause, false);
        } else {
            if super::mob_damage_blocked(&self.entity, cause)
                || !super::kill_with_damage(self, &self.last_damage, cause)
            {
                return false;
            }
            self.entity.play_sound(self.get_break_sound());
            self.drop_item(cause, true);
        }
        self.entity.world.load().emit_game_event_with_context(
            pumpkin_data::game_event::GameEvent::BlockChange.name(),
            self.entity.pos.load(),
            &crate::world::game_event::GameEventContext::new(cause, None),
        );
        if remove_item {
            self.entity.play_sound(self.get_remove_item_sound());
        }
        true
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
