use crate::VarInt;
use crate::codec::data_component::{DataComponentCodec, deserialize, serialize};
use crate::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    BlockEntityDataImpl, CustomDataImpl, CustomNameImpl, DataComponentImpl, ItemModelImpl,
    ItemNameImpl,
};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::text::TextComponent;
use pumpkin_util::version::JavaMinecraftVersion;
use std::borrow::Cow;
use std::io::Cursor;

#[derive(Clone)]
pub struct ItemStackSerializer<'a>(pub Cow<'a, ItemStack>);

const NATIVE_BLOCK_ENTITY_PAYLOAD: &str = "moddedmc:native_block_entity_data";

fn native_block_entity_type(item: &pumpkin_data::content::ItemEntry) -> Option<&'static str> {
    let placed = pumpkin_data::content::state(item.block?.default_state.id.as_u32())?.entity?;
    // Several placed variants can share one portable data type. Only the
    // registered item default may declare it, never the incoming stack patch.
    item.item
        .get_component(DataComponent::BlockEntityData)
        .and_then(|default| default.as_any().downcast_ref::<BlockEntityDataImpl>())
        .and_then(|data| data.nbt.get_string("id"))
        .and_then(pumpkin_data::content::entity_name)
        .or(Some(placed))
}

pub(super) fn vanilla_stack(stack: &ItemStack) -> Cow<'_, ItemStack> {
    if stack.item.id < Item::VANILLA_COUNT {
        let changes = stack.vanilla_component_overrides();
        if !changes.is_empty() {
            let mut view = stack.clone();
            for (id, default) in changes {
                if !view.patch.iter().any(|(patched, _)| patched == id) {
                    view.patch
                        .push((*id, default.as_deref().map(DataComponentImpl::clone_dyn)));
                }
            }
            return Cow::Owned(view);
        }
        return Cow::Borrowed(stack);
    }
    let Some(entry) = pumpkin_data::content::item(stack.item.id) else {
        return Cow::Borrowed(ItemStack::EMPTY);
    };
    let mut view = stack.transmute_copy(entry.carrier, stack.item_count);
    // Stock clients only know vanilla block entity type IDs. Keep the entire
    // native payload in an opaque, reversible typed compound on the wire.
    if let Some(data) = stack.get_data_component::<BlockEntityDataImpl>()
        && let Some(entity) = native_block_entity_type(entry)
        && data.nbt.get_string("id") == Some(entity)
    {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", "minecraft:barrel".into());
        nbt.put_compound(NATIVE_BLOCK_ENTITY_PAYLOAD, data.nbt.clone());
        view.set_data_component(BlockEntityDataImpl { nbt });
    }
    for &(id, default) in entry.wire_defaults {
        if !view.patch.iter().any(|(patched, _)| *patched == id) {
            view.patch.push((id, Some(default.clone_dyn())));
        }
    }
    for &id in entry.wire_removals {
        if !view.patch.iter().any(|(patched, _)| *patched == id) {
            view.patch.push((id, None));
        }
    }
    view.set_data_component(ItemModelImpl {
        id: Cow::Borrowed(entry.item.registry_key),
    });
    if let Some(name) = wire_label_for_entry(stack, entry) {
        view.set_data_component(CustomNameImpl {
            name: TextComponent::text(name.to_owned()),
        });
    }
    Cow::Owned(view)
}

/// Literal custom name synthesized for a registered item's vanilla carrier on the wire.
/// It is presentation, not a player-authored name on the logical stack.
#[must_use]
pub fn implicit_wire_name(stack: &ItemStack) -> Option<&'static str> {
    if stack.is_empty() || stack.item.id < Item::VANILLA_COUNT {
        return None;
    }
    wire_label_for_entry(stack, pumpkin_data::content::item(stack.item.id)?)
}

fn wire_label_for_entry(
    stack: &ItemStack,
    entry: &pumpkin_data::content::ItemEntry,
) -> Option<&'static str> {
    // Match the writer's overlay order without projecting/copying any other component.
    // An explicit removal is distinct from an absent patch and wins over defaults.
    let patched = |id| {
        stack
            .patch
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, v)| v.is_some())
            .or_else(|| {
                entry
                    .wire_defaults
                    .iter()
                    .any(|(key, _)| *key == id)
                    .then_some(true)
            })
            .or_else(|| entry.wire_removals.contains(&id).then_some(false))
    };
    if patched(DataComponent::ItemName) == Some(true) {
        return None;
    }
    let custom_name = patched(DataComponent::CustomName).unwrap_or_else(|| {
        // Use the real vanilla carrier defaults, including startup overrides.
        let base = ItemStack {
            item: entry.carrier,
            item_count: stack.item_count,
            patch: Vec::new(),
            uid: stack.uid,
        };
        base.has_custom_name()
    });
    (!custom_name).then_some(entry.display_name)
}

/// Encode an embedded Java packet stack with the same carrier as inventory packets.
#[must_use]
pub fn item_client_nbt(stack: &ItemStack) -> Option<NbtCompound> {
    vanilla_stack(stack).to_nbt()
}

/// Build chat hover data using the same client-visible stack as packet encoding.
#[must_use]
pub fn item_hover_event(stack: &ItemStack, count: i32) -> pumpkin_util::text::hover::HoverEvent {
    use pumpkin_util::text::hover::{HoverEvent, ItemComponents};

    let view = vanilla_stack(stack);
    let mut components = pumpkin_nbt::NbtCompound::new();
    for (id, data) in &view.patch {
        if !id.is_persistent() {
            continue;
        }
        if let Some(data) = data {
            components.put(id.to_name(), data.write_data());
        } else {
            components.put(
                &format!("!{}", id.to_name()),
                NbtTag::Compound(pumpkin_nbt::NbtCompound::new()),
            );
        }
    }
    HoverEvent::ShowItem {
        id: view.item.identifier(),
        count: Some(count),
        components: (!components.is_empty()).then(|| ItemComponents::from_nbt(&components)),
    }
}

pub(super) fn restore_content_item(mut stack: ItemStack) -> ItemStack {
    if let Some(model) = stack.get_data_component::<ItemModelImpl>()
        && let Some(item) = Item::from_registry_key(&model.id)
        && let Some(entry) = pumpkin_data::content::item(item.id)
        && entry.carrier.id == stack.item.id
    {
        stack.item = item;
        if let Some(entity) = native_block_entity_type(entry)
            && let Some(data) = stack.get_data_component::<BlockEntityDataImpl>()
            && data.nbt.get_string("id") == Some("minecraft:barrel")
            && data.nbt.child_tags.len() == 2
            && let Some(payload) = data.nbt.get_compound(NATIVE_BLOCK_ENTITY_PAYLOAD)
            && payload.get_string("id") == Some(entity)
        {
            stack.set_data_component(BlockEntityDataImpl {
                nbt: payload.clone(),
            });
        }
        stack.patch.retain(|(id, value)| {
            if *id == DataComponent::ItemModel {
                return false;
            }
            if value.is_none() && entry.wire_removals.contains(id) {
                return false;
            }
            if let Some(name) = value
                .as_ref()
                .and_then(|value| value.as_any().downcast_ref::<CustomNameImpl>())
            {
                return name.name != TextComponent::text(entry.display_name.to_owned());
            }
            !entry.wire_defaults.iter().any(|(kind, default)| {
                kind == id && value.as_deref().is_some_and(|value| default.equal(value))
            })
        });
    } else if stack.item.id < Item::VANILLA_COUNT {
        let defaults = stack.vanilla_component_overrides();
        if !defaults.is_empty() {
            stack.patch.retain(|(id, value)| {
                !defaults.iter().any(|(kind, default)| {
                    kind == id
                        && match (default.as_deref(), value.as_deref()) {
                            (Some(default), Some(value)) => default.equal(value),
                            (None, None) => true,
                            _ => false,
                        }
                })
            });
        }
    }
    stack
}

/// Upper bound on the number of entries in a component patch. The readers reject
/// a longer patch, and the item stack writers refuse to emit one.
const MAX_COMPONENTS: i32 = 256;

fn item_component_counts(stack: &ItemStack) -> Result<(VarInt, VarInt), WritingError> {
    let mut to_add: usize = 0;
    let mut to_remove: usize = 0;

    for (_, data) in &stack.patch {
        if data.is_none() {
            to_remove += 1;
        } else {
            to_add += 1;
        }
    }

    let to_add = i32::try_from(to_add)
        .map_err(|_| WritingError::Message("Item stack patch is too large".into()))?;
    let to_remove = i32::try_from(to_remove)
        .map_err(|_| WritingError::Message("Item stack patch is too large".into()))?;

    let total = to_add.saturating_add(to_remove);
    if total > MAX_COMPONENTS {
        return Err(WritingError::Message(format!(
            "Item stack patch names {total} components, more than the {MAX_COMPONENTS} a reader accepts"
        )));
    }

    Ok((VarInt(to_add), VarInt(to_remove)))
}

fn serialize_item_stack_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if version >= JavaMinecraftVersion::V_1_20_5 {
        if stack.is_empty() {
            write.put_var_int(&VarInt(0))
        } else {
            let (to_add, to_remove) = item_component_counts(stack)?;
            write.put_var_int(&VarInt::from(stack.item_count))?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.put_var_int(&to_add)?;
            write.put_var_int(&to_remove)?;

            for (id, data) in &stack.patch {
                if let Some(data) = data {
                    write.put_var_int(&VarInt(i32::from(id.to_id())))?;
                    serialize(*id, data.as_ref(), write)?;
                }
            }

            for (id, data) in &stack.patch {
                if data.is_none() {
                    write.put_var_int(&VarInt(i32::from(id.to_id())))?;
                }
            }

            Ok(())
        }
    } else if version >= JavaMinecraftVersion::V_1_13_2 {
        if stack.is_empty() {
            write.write_bool(false)
        } else {
            write.write_bool(true)?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.write_i8(stack.item_count as i8)?;
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    } else if version >= JavaMinecraftVersion::V_1_13 {
        // 1.13 and 1.13.1: short id (-1 if empty), byte count, TAG_End
        if stack.is_empty() {
            write.write_i16_be(-1)
        } else {
            write.write_i16_be(item_id as i16)?;
            write.write_i8(stack.item_count as i8)?;
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    } else {
        // <= 1.12.2: short id (-1 if empty), byte count, short damage, TAG_End
        if stack.is_empty() {
            write.write_i16_be(-1)
        } else {
            write.write_i16_be(item_id as i16)?;
            write.write_i8(stack.item_count as i8)?;
            write.write_i16_be(0)?; // damage / metadata
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    }
}

fn serialize_length_prefixed_item_stack_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if version >= JavaMinecraftVersion::V_1_20_5 {
        if stack.is_empty() {
            write.put_var_int(&VarInt(0))
        } else {
            let (to_add, to_remove) = item_component_counts(stack)?;
            write.put_var_int(&VarInt::from(stack.item_count))?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.put_var_int(&to_add)?;
            write.put_var_int(&to_remove)?;

            for (id, data) in &stack.patch {
                if let Some(data) = data {
                    write.put_var_int(&VarInt(i32::from(id.to_id())))?;
                    let mut comp_buf = Vec::new();
                    serialize(*id, data.as_ref(), &mut comp_buf)?;
                    write.put_var_int(&VarInt::from(comp_buf.len() as i32))?;
                    write.write_slice(&comp_buf)?;
                }
            }

            for (id, data) in &stack.patch {
                if data.is_none() {
                    write.put_var_int(&VarInt(i32::from(id.to_id())))?;
                }
            }

            Ok(())
        }
    } else {
        serialize_item_stack_with_id(stack, item_id, version, write)
    }
}

fn serialize_item_cost_with_id(
    stack: &ItemStack,
    item_id: u16,
    _version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    let component_count = stack
        .patch
        .iter()
        .filter(|(_, data)| data.is_some())
        .count();
    let component_count = i32::try_from(component_count)
        .map_err(|_| WritingError::Message("Too many item cost components".into()))?;

    write.put_var_int(&VarInt::from(item_id))?;
    write.put_var_int(&VarInt::from(stack.item_count))?;
    write.put_var_int(&VarInt(component_count))?;
    for (id, data) in &stack.patch {
        if let Some(data) = data {
            write.put_var_int(&VarInt(i32::from(id.to_id())))?;
            serialize(*id, data.as_ref(), write)?;
        }
    }
    Ok(())
}

fn read_component_id(read: &mut impl NetworkReadExt) -> Result<DataComponent, ReadingError> {
    let id_val = read.get_var_int()?.0;
    let id_u8 = id_val
        .try_into()
        .map_err(|_| ReadingError::Message(format!("Invalid component ID: {id_val}")))?;
    DataComponent::try_from_id(id_u8)
        .ok_or_else(|| ReadingError::Message(format!("Unknown component ID: {id_val}")))
}

/// Collects a component patch as it is read, keeping the last entry for a
/// component id.
///
/// Vanilla holds a patch in a map keyed by component, so a repeated id
/// overwrites the earlier value and keeps the place it was first inserted at.
struct PatchBuilder(Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>);

impl PatchBuilder {
    fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    fn push(&mut self, id: DataComponent, data: Option<Box<dyn DataComponentImpl>>) {
        if let Some((_, existing)) = self.0.iter_mut().find(|(seen, _)| *seen == id) {
            *existing = data;
        } else {
            self.0.push((id, data));
        }
    }

    fn finish(self) -> Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)> {
        self.0
    }
}

fn decode_custom_name(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode CustomName NBT: {err}")))?;
    let name = TextComponent::from_nbt(&tag);
    Ok(CustomNameImpl { name }.to_dyn())
}

fn decode_item_name(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode ItemName NBT: {err}")))?;
    let name = match tag {
        NbtTag::String(name) => name.to_string(),
        NbtTag::Compound(compound) => compound
            .get_string("translate")
            .or_else(|| compound.get_string("text"))
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    };
    Ok(ItemNameImpl {
        name: Cow::Owned(name),
    }
    .to_dyn())
}

fn decode_custom_data(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode CustomData NBT: {err}")))?;
    let data = match tag {
        NbtTag::Compound(compound) => compound,
        _ => pumpkin_nbt::compound::NbtCompound::new(),
    };
    Ok(CustomDataImpl::new(data).to_dyn())
}

fn decode_component(
    id: DataComponent,
    component_data: &[u8],
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    match id {
        DataComponent::CustomName => decode_custom_name(component_data),
        DataComponent::ItemName => decode_item_name(component_data),
        DataComponent::CustomData => decode_custom_data(component_data),
        _ => {
            let mut cursor = Cursor::new(component_data);
            deserialize(id, &mut cursor)
        }
    }
}

fn read_length_prefixed_component(
    read: &mut impl NetworkReadExt,
) -> Result<(DataComponent, Box<dyn DataComponentImpl>), ReadingError> {
    let id = read_component_id(read)?;
    let byte_len = read.get_var_int()?.0;
    let byte_len: usize = byte_len
        .try_into()
        .map_err(|_| ReadingError::Message("Negative component data length".into()))?;
    if byte_len > crate::MAX_PACKET_DATA_SIZE {
        return Err(ReadingError::TooLarge("Component data too large".into()));
    }

    let component_impl = if byte_len <= 256 {
        let mut stack_buf = [0u8; 256];
        let slice = &mut stack_buf[..byte_len];
        read.read_bytes_to_buf(slice)?;
        decode_component(id, slice)?
    } else {
        let mut component_data = vec![0u8; byte_len];
        read.read_bytes_to_buf(&mut component_data)?;
        decode_component(id, &component_data)?
    };

    Ok((id, component_impl))
}

impl ItemStackSerializer<'_> {
    pub fn read(
        read: &mut impl NetworkReadExt,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        let item_count = read.get_var_int()?;
        if item_count.0 == 0 {
            return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
        }
        let item_count_u8: u8 = item_count
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item count!".into()))?;

        let item_id = read.get_var_int()?;
        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = PatchBuilder::with_capacity(total_components as usize);

        for _ in 0..num_to_add {
            let id = read_component_id(read)?;

            let component_impl = if id == DataComponent::CustomData {
                CustomDataImpl::deserialize(read)?.to_dyn()
            } else {
                deserialize(id, read)?
            };
            patch.push(id, Some(component_impl));
        }

        for _ in 0..num_to_remove {
            patch.push(read_component_id(read)?, None);
        }

        let item_id_u16: u16 = item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;

        Ok(ItemStackSerializer(Cow::Owned(restore_content_item(
            ItemStack::new_with_component(
                item_count_u8,
                Item::from_vanilla_id(item_id_u16).unwrap_or(&Item::AIR),
                patch.finish(),
            ),
        ))))
    }

    pub fn read_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_20_5 {
            let serializer = Self::read(read)?;
            if *version < JavaMinecraftVersion::V_26_3 {
                Ok(ItemStackSerializer(Cow::Owned(
                    serializer.to_stack_for_version(version),
                )))
            } else {
                Ok(serializer)
            }
        } else if *version >= JavaMinecraftVersion::V_1_13_2 {
            let present = read.get_bool()?;
            if !present {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let raw_item_id = read.get_var_int()?.0 as u16;
            let count = read.get_i8()? as u8;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_vanilla_id(raw_item_id).unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        } else if *version >= JavaMinecraftVersion::V_1_13 {
            let raw_item_id = read.get_i16_be()?;
            if raw_item_id == -1 || raw_item_id < 0 {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let count = read.get_i8()? as u8;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_vanilla_id(raw_item_id as u16).unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        } else {
            let raw_item_id = read.get_i16_be()?;
            if raw_item_id == -1 || raw_item_id < 0 {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let count = read.get_i8()? as u8;
            let _damage = read.get_i16_be()?;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_vanilla_id(raw_item_id as u16).unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        }
    }

    pub fn read_untrusted_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            Self::read_length_prefixed_optional(read)
        } else {
            Self::read_with_version(read, version)
        }
    }

    pub fn read_template_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            Self::read_with_version(read, version)
        } else {
            Self::read_template0(read, version)
        }
    }

    pub fn read_optional_template_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            Self::read_with_version(read, version)
        } else if read.get_bool()? {
            Self::read_template0(read, version)
        } else {
            Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)))
        }
    }

    pub fn read_template0(
        read: &mut impl NetworkReadExt,
        _version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        let (item, count, patch) = Self::read_template_parts(read)?;
        let count =
            u8::try_from(count).map_err(|_| ReadingError::Message("Invalid item count!".into()))?;
        Ok(ItemStackSerializer(Cow::Owned(restore_content_item(
            ItemStack::new_with_component(count, item, patch.finish()),
        ))))
    }

    /// Consume a template without narrowing its `VarInt` count to an inventory stack count.
    pub(crate) fn skip_template(read: &mut impl NetworkReadExt) -> Result<(), ReadingError> {
        Self::read_template_parts(read).map(|_| ())
    }

    fn read_template_parts(
        read: &mut impl NetworkReadExt,
    ) -> Result<(&'static Item, i32, PatchBuilder), ReadingError> {
        let raw_item_id = read.get_var_int()?;
        let item_count = read.get_var_int()?.0;

        let item_id_u16: u16 = raw_item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;
        let item = Item::from_vanilla_id(item_id_u16).unwrap_or(&Item::AIR);

        if item_count == 0 || item == &Item::AIR {
            return Err(ReadingError::Message(
                "Can't read empty item stack template".into(),
            ));
        }

        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = PatchBuilder::with_capacity(total_components as usize);

        for _ in 0..num_to_add {
            let id = read_component_id(read)?;

            let component_impl = if id == DataComponent::CustomData {
                CustomDataImpl::deserialize(read)?.to_dyn()
            } else {
                deserialize(id, read)?
            };
            patch.push(id, Some(component_impl));
        }

        for _ in 0..num_to_remove {
            patch.push(read_component_id(read)?, None);
        }

        Ok((item, item_count, patch))
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_4)
    }

    pub fn read_length_prefixed_optional(
        read: &mut impl NetworkReadExt,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        let item_count = read.get_var_int()?;
        if item_count.0 == 0 {
            return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
        }
        let item_count_u8 = item_count
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item count!".into()))?;

        let item_id = read.get_var_int()?;
        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = PatchBuilder::with_capacity(total_components as usize);

        for _ in 0..num_to_add {
            let (id, component_impl) = read_length_prefixed_component(read)?;
            patch.push(id, Some(component_impl));
        }

        for _ in 0..num_to_remove {
            patch.push(read_component_id(read)?, None);
        }

        let item_id_u16 = item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;

        Ok(ItemStackSerializer(Cow::Owned(restore_content_item(
            ItemStack::new_with_component(
                item_count_u8,
                Item::from_vanilla_id(item_id_u16).unwrap_or(&Item::AIR),
                patch.finish(),
            ),
        ))))
    }

    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let stack = vanilla_stack(&self.0);
        serialize_item_stack_with_id(&stack, stack.item.id, *version, write)
    }

    pub fn write_length_prefixed_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let stack = vanilla_stack(&self.0);
        serialize_length_prefixed_item_stack_with_id(&stack, stack.item.id, *version, write)
    }

    pub fn write_item_cost_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let stack = vanilla_stack(&self.0);
        serialize_item_cost_with_id(&stack, stack.item.id, *version, write)
    }

    pub fn write_untrusted_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            self.write_length_prefixed_with_version(write, version)
        } else {
            self.write_with_version(write, version)
        }
    }

    pub fn write_template_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            self.write_with_version(write, version)
        } else {
            self.write_template0(write, version)
        }
    }

    pub fn write_optional_template_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            self.write_with_version(write, version)
        } else if !self.0.is_empty() {
            write.write_bool(true)?;
            self.write_template0(write, version)
        } else {
            write.write_bool(false)
        }
    }

    pub fn write_template0(
        &self,
        write: &mut impl NetworkWriteExt,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if self.0.is_empty() {
            return Err(WritingError::Message(
                "Can't write empty item stack template".into(),
            ));
        }
        let stack = vanilla_stack(&self.0);
        let (to_add, to_remove) = item_component_counts(&stack)?;
        write.put_var_int(&VarInt::from(stack.item.id))?;
        write.put_var_int(&VarInt::from(stack.item_count))?;
        write.put_var_int(&to_add)?;
        write.put_var_int(&to_remove)?;

        for (id, data) in &stack.patch {
            if let Some(data) = data {
                write.put_var_int(&VarInt(i32::from(id.to_id())))?;
                serialize(*id, data.as_ref(), write)?;
            }
        }

        for (id, data) in &stack.patch {
            if data.is_none() {
                write.put_var_int(&VarInt(i32::from(id.to_id())))?;
            }
        }

        Ok(())
    }

    #[must_use]
    pub fn to_stack(self) -> ItemStack {
        self.0.into_owned()
    }

    #[must_use]
    pub fn to_stack_for_version(self, _version: &JavaMinecraftVersion) -> ItemStack {
        self.0.into_owned()
    }
}

impl From<ItemStack> for ItemStackSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackSerializer(Cow::Owned(item))
    }
}

impl From<Option<ItemStack>> for ItemStackSerializer<'_> {
    fn from(item: Option<ItemStack>) -> Self {
        item.map_or_else(
            || ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)),
            ItemStackSerializer::from,
        )
    }
}

#[derive(Debug, Clone)]
pub struct ItemComponentHash {
    pub added: Vec<(VarInt, i32)>,
    pub removed: Vec<VarInt>,
}

impl ItemComponentHash {
    pub fn read(read: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let added_length = read.get_var_int()?;
        if added_length.0 < 0 || added_length.0 > MAX_COMPONENTS {
            return Err(ReadingError::Message("added_length out of bounds".into()));
        }
        let mut added = Vec::with_capacity(added_length.0 as usize);
        for _ in 0..added_length.0 {
            let component_id = read.get_var_int()?;
            let component_value = read.get_i32()?;
            added.push((component_id, component_value));
        }

        let removed_length = read.get_var_int()?;
        if removed_length.0 < 0 || removed_length.0 > MAX_COMPONENTS {
            return Err(ReadingError::Message("removed_length out of bounds".into()));
        }
        let mut removed = Vec::with_capacity(removed_length.0 as usize);
        for _ in 0..removed_length.0 {
            let component_id = read.get_var_int()?;
            removed.push(component_id);
        }

        Ok(Self { added, removed })
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        write.put_var_int(&VarInt::from(self.added.len() as i32))?;
        for (id, val) in &self.added {
            write.put_var_int(id)?;
            write.put_i32(*val)?;
        }
        write.put_var_int(&VarInt::from(self.removed.len() as i32))?;
        for id in &self.removed {
            write.put_var_int(id)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ItemStackHash {
    item_id: VarInt,
    count: VarInt,
    components: ItemComponentHash,
}

/// Claims the first unclaimed entry that satisfies `matches` and reports whether
/// there was one.
///
/// A patch can hold the same component id twice when server code builds it, so
/// entries are paired off one to one; without that a single hash entry stands in
/// for several patch entries and leaves its own counterpart unchecked.
fn claim_matching<T>(entries: &[T], claimed: &mut [bool], matches: impl Fn(&T) -> bool) -> bool {
    for (entry, claimed) in entries.iter().zip(claimed.iter_mut()) {
        if !*claimed && matches(entry) {
            *claimed = true;
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct OptionalItemStackHash(pub Option<ItemStackHash>);

impl OptionalItemStackHash {
    pub fn read(read: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let is_some = read.get_bool()?;
        if is_some {
            let item_id = read.get_var_int()?;
            let count = read.get_var_int()?;
            let components = ItemComponentHash::read(read)?;

            Ok(Self(Some(ItemStackHash {
                item_id,
                count,
                components,
            })))
        } else {
            Ok(Self(None))
        }
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        if let Some(hash) = &self.0 {
            write.put_bool(true)?;
            write.put_var_int(&hash.item_id)?;
            write.put_var_int(&hash.count)?;
            hash.components.write(write)?;
        } else {
            write.put_bool(false)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn hash_equals(&self, other: &ItemStack) -> bool {
        if let Some(hash) = &self.0 {
            if hash.item_id != other.item.id.into() || hash.count != other.item_count.into() {
                return false;
            }
            let to_remove = other
                .patch
                .iter()
                .filter(|(_, data)| data.is_none())
                .count();
            let to_add = other.patch.len() - to_remove;
            if to_add != hash.components.added.len() || to_remove != hash.components.removed.len() {
                return false;
            }
            let mut added_claimed = vec![false; hash.components.added.len()];
            let mut removed_claimed = vec![false; hash.components.removed.len()];

            for (other_id, data) in &other.patch {
                let wire_id = VarInt::from(other_id.to_id());
                if let Some(data) = data {
                    let checksum = data.get_hash();
                    if !claim_matching(
                        &hash.components.added,
                        &mut added_claimed,
                        |(id, entry_hash)| *id == wire_id && *entry_hash == checksum,
                    ) {
                        return false;
                    }
                } else if !claim_matching(&hash.components.removed, &mut removed_claimed, |id| {
                    *id == wire_id
                }) {
                    return false;
                }
            }
            true
        } else {
            other.is_empty()
        }
    }
}

pub struct ItemStackTemplateSerializer<'a>(pub Cow<'a, ItemStack>);

impl ItemStackTemplateSerializer<'_> {
    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let serializer = ItemStackSerializer(Cow::Borrowed(self.0.as_ref()));
        serializer.write_template_with_version(write, version)
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_4)
    }
}

impl From<ItemStack> for ItemStackTemplateSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackTemplateSerializer(Cow::Owned(item))
    }
}

pub struct ItemStackOptionalTemplateSerializer<'a>(pub Cow<'a, ItemStack>);

impl ItemStackOptionalTemplateSerializer<'_> {
    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let serializer = ItemStackSerializer(Cow::Borrowed(self.0.as_ref()));
        serializer.write_optional_template_with_version(write, version)
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_4)
    }
}

impl From<ItemStack> for ItemStackOptionalTemplateSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackOptionalTemplateSerializer(Cow::Owned(item))
    }
}

impl From<Option<ItemStack>> for ItemStackOptionalTemplateSerializer<'_> {
    fn from(item: Option<ItemStack>) -> Self {
        item.map_or_else(
            || ItemStackOptionalTemplateSerializer(Cow::Borrowed(ItemStack::EMPTY)),
            ItemStackOptionalTemplateSerializer::from,
        )
    }
}

#[cfg(test)]
mod implicit_name_tests {
    use super::*;
    use pumpkin_data::content::ItemEntry;

    #[test]
    fn anvil_echo_only_matches_a_real_synthesized_registered_name() {
        static ITEM_NAME: ItemNameImpl = ItemNameImpl {
            name: Cow::Borrowed("test.item"),
        };
        static WIRE_NAMES: [(DataComponent, &dyn DataComponentImpl); 1] =
            [(DataComponent::ItemName, &ITEM_NAME)];
        let mut entry = ItemEntry {
            item: &Item::LEATHER_HELMET,
            carrier: &Item::LEATHER_HELMET,
            block: None,
            display_name: "Registered helmet",
            wire_defaults: &[],
            wire_removals: &[],
        };
        let mut input = ItemStack::new(1, entry.item);
        assert_eq!(implicit_wire_name(&input), None, "ordinary vanilla");
        assert_eq!(
            wire_label_for_entry(&input, &entry),
            Some("Registered helmet")
        );
        input.set_custom_name("Keepsake".to_owned());
        assert_eq!(
            wire_label_for_entry(&input, &entry),
            None,
            "physically named"
        );
        input.remove_custom_name();
        entry.wire_defaults = &WIRE_NAMES;
        assert_eq!(
            wire_label_for_entry(&input, &entry),
            None,
            "registered item-name override"
        );
        input.patch.push((DataComponent::ItemName, None));
        assert_eq!(
            wire_label_for_entry(&input, &entry),
            Some("Registered helmet"),
            "physical removal wins"
        );
    }
}
