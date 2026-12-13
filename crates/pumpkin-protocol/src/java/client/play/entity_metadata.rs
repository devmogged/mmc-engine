use std::io::{Cursor, Write};

use pumpkin_data::{
    meta_data_type::MetaDataType,
    packet::clientbound::play::SET_ENTITY_DATA,
    tracked_data::{TrackedData, TrackedId},
};
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;

use crate::{
    ClientPacket, VarInt,
    codec::var_long::VarLong,
    ser::{NetworkWriteExt, WritingError},
};

pub trait MetadataSerializer {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError>;
}

impl<T: MetadataSerializer + ?Sized> MetadataSerializer for &T {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        (*self).write_metadata(writer, version)
    }
}

/// Updates the "Data Tracker" values for an entity.
///
/// Entity Metadata (or `DataWatchers`) controls persistent visual states that
/// don't require a full packet to update, such as whether an entity is on fire,
/// crouching, glowing, or the custom name displayed above its head.
#[java_packet(SET_ENTITY_DATA)]
pub struct CSetEntityMetadata {
    /// The Entity ID of the entity whose metadata is being updated.
    pub entity_id: VarInt,
    /// A serialized collection of metadata entries.
    /// Ends with a terminal byte (0xFF).
    pub metadata: Box<[u8]>,
}

impl CSetEntityMetadata {
    #[must_use]
    pub const fn new(entity_id: VarInt, metadata: Box<[u8]>) -> Self {
        Self {
            entity_id,
            metadata,
        }
    }
}

impl ClientPacket for CSetEntityMetadata {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_1_8 {
            write.write_i32_be(self.entity_id.0)?;
        } else {
            write.write_var_int(&self.entity_id)?;
        }

        write.write_slice(&self.metadata)
    }
}

/// Borrowed-slice variant of [`CSetEntityMetadata`] for zero-allocation hot-path
/// broadcasts from a reusable scratch buffer.
#[java_packet(SET_ENTITY_DATA)]
pub struct CSetEntityMetadataRef<'a> {
    pub entity_id: VarInt,
    pub metadata: &'a [u8],
}

impl<'a> CSetEntityMetadataRef<'a> {
    #[must_use]
    pub const fn new(entity_id: VarInt, metadata: &'a [u8]) -> Self {
        Self {
            entity_id,
            metadata,
        }
    }
}

impl ClientPacket for CSetEntityMetadataRef<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_1_8 {
            write.write_i32_be(self.entity_id.0)?;
        } else {
            write.write_var_int(&self.entity_id)?;
        }

        write.write_slice(self.metadata)
    }
}

impl<'a> crate::ServerPacket<'a> for CSetEntityMetadata {
    fn read(
        bytebuf: &mut &'a [u8],
        version: &JavaMinecraftVersion,
    ) -> Result<Self, crate::ser::ReadingError> {
        use crate::ser::{NetworkReadExt, NetworkReadSliceExt};
        let entity_id = if *version <= JavaMinecraftVersion::V_1_7_6 {
            VarInt(bytebuf.get_i32_be()?)
        } else {
            bytebuf.get_var_int()?
        };
        let metadata = bytebuf.read_remaining_slice_borrowed(usize::MAX)?;
        Ok(Self {
            entity_id,
            metadata: metadata.into(),
        })
    }
}

pub struct Metadata<T> {
    pub index: TrackedId,
    pub r#type: MetaDataType,
    pub value: T,
}

impl<T> Metadata<T> {
    pub const fn new(tracked: TrackedData, value: T) -> Self {
        Self {
            index: tracked.id,
            r#type: tracked.r#type,
            value,
        }
    }

    pub const fn new_raw(index: TrackedId, r#type: MetaDataType, value: T) -> Self {
        Self {
            index,
            r#type,
            value,
        }
    }

    pub fn write<W: std::io::Write>(
        &self,
        mut writer: W,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError>
    where
        T: MetadataSerializer,
    {
        let resolved_index = self.index.get(version);

        if resolved_index == 255 {
            return Ok(());
        }

        let remapped_type_id = self.r#type.id(*version);
        if remapped_type_id < 0 {
            // Metadata type does not exist in this protocol version.
            return Ok(());
        }

        writer.write_u8(resolved_index)?;
        writer.write_var_int(&VarInt(remapped_type_id))?;

        if self.r#type == MetaDataType::BLOCK_STATE
            || self.r#type == MetaDataType::OPTIONAL_BLOCK_STATE
        {
            if *version >= JavaMinecraftVersion::V_1_9 {
                self.value.write_metadata(&mut writer, version)?;
            } else {
                let mut serialized_value = Vec::new();
                self.value.write_metadata(&mut serialized_value, version)?;

                let mut cursor = Cursor::new(serialized_value);
                let decoded_state = VarInt::decode(&mut cursor).map_err(|e| {
                    WritingError::Message(format!("Failed to decode block state metadata: {e}"))
                })?;
                writer.write_i32(decoded_state.0)?;
            }
            return Ok(());
        }

        if self.r#type == MetaDataType::ITEM_STACK {
            self.value.write_metadata(&mut writer, version)?;
            return Ok(());
        }

        if self.r#type == MetaDataType::PARTICLE {
            let mut serialized_value = Vec::new();
            self.value.write_metadata(&mut serialized_value, version)?;

            let mut cursor = Cursor::new(serialized_value);
            let particle_id = VarInt::decode(&mut cursor).map_err(|e| {
                WritingError::Message(format!("Failed to decode particle metadata: {e}"))
            })?;
            writer.write_var_int(&particle_id)?;

            let remainder_start = cursor.position() as usize;
            let inner = cursor.into_inner();
            writer.write_slice(&inner[remainder_start..])?;
            return Ok(());
        }

        if self.r#type == MetaDataType::PARTICLES {
            let mut serialized_value = Vec::new();
            self.value.write_metadata(&mut serialized_value, version)?;

            let mut cursor = Cursor::new(serialized_value);
            let count = VarInt::decode(&mut cursor).map_err(|e| {
                WritingError::Message(format!("Failed to decode effect particle count: {e}"))
            })?;
            writer.write_var_int(&count)?;
            for _ in 0..count.0 {
                let particle_id = VarInt::decode(&mut cursor).map_err(|e| {
                    WritingError::Message(format!("Failed to decode effect particle id: {e}"))
                })?;
                writer.write_var_int(&particle_id)?;
                let remainder_start = cursor.position() as usize;
                let inner = cursor.get_ref();
                if remainder_start + 4 > inner.len() {
                    return Err(WritingError::Message(
                        "Truncated effect particle color".into(),
                    ));
                }
                writer.write_slice(&inner[remainder_start..remainder_start + 4])?;
                cursor.set_position((remainder_start + 4) as u64);
            }
            return Ok(());
        }

        self.value.write_metadata(&mut writer, version)?;

        Ok(())
    }
}

impl MetadataSerializer for bool {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_bool(*self)
    }
}

impl MetadataSerializer for i8 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_i8(*self)
    }
}

impl MetadataSerializer for u8 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_u8(*self)
    }
}

impl MetadataSerializer for i16 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_i16(*self)
    }
}

impl MetadataSerializer for u16 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_u16(*self)
    }
}

impl MetadataSerializer for i32 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_var_int(&VarInt(*self))
        } else {
            writer.write_i32(*self)
        }
    }
}

impl MetadataSerializer for u32 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_var_int(&VarInt(*self as i32))
        } else {
            writer.write_u32(*self)
        }
    }
}

impl MetadataSerializer for i64 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_var_long(&VarLong(*self))
        } else {
            writer.write_i64_be(*self)
        }
    }
}

impl MetadataSerializer for u64 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_var_long(&VarLong(*self as i64))
        } else {
            writer.write_u64_be(*self)
        }
    }
}

impl MetadataSerializer for VarLong {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_var_long(self)
        } else {
            writer.write_i64_be(self.0)
        }
    }
}

impl MetadataSerializer for f32 {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_f32(*self)
    }
}

impl MetadataSerializer for VarInt {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_var_int(self)
    }
}

impl MetadataSerializer for String {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_string(self)
    }
}

impl MetadataSerializer for pumpkin_util::text::TextComponent {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_1_20_3 {
            let json = self.to_json_for_version(version);
            writer.write_string(&json)
        } else {
            writer.write_slice(&self.encode_for_version(version))
        }
    }
}

impl MetadataSerializer for Option<pumpkin_util::text::TextComponent> {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if let Some(text) = self {
            writer.write_bool(true)?;
            text.write_metadata(writer, version)?;
        } else {
            writer.write_bool(false)?;
        }
        Ok(())
    }
}

impl MetadataSerializer for crate::codec::item_stack_seralizer::ItemStackSerializer<'_> {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.write_with_version(writer, version)
    }
}

impl MetadataSerializer for Option<String> {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if let Some(s) = self {
            writer.write_bool(true)?;
            writer.write_string(s)?;
        } else {
            writer.write_bool(false)?;
        }
        Ok(())
    }
}

impl MetadataSerializer for pumpkin_util::math::vector3::Vector3<f32> {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_f32(self.x)?;
        writer.write_f32(self.y)?;
        writer.write_f32(self.z)
    }
}

impl MetadataSerializer for [f32; 4] {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_f32(self[0])?;
        writer.write_f32(self[1])?;
        writer.write_f32(self[2])?;
        writer.write_f32(self[3])
    }
}

impl MetadataSerializer for pumpkin_util::math::position::BlockPos {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_block_pos(self, version)
        } else {
            writer.write_i32(self.0.x)?;
            writer.write_i32(self.0.y)?;
            writer.write_i32(self.0.z)
        }
    }
}

impl MetadataSerializer for Option<pumpkin_util::math::position::BlockPos> {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if let Some(pos) = self {
            writer.write_bool(true)?;
            pos.write_metadata(writer, version)?;
        } else {
            writer.write_bool(false)?;
        }
        Ok(())
    }
}

impl MetadataSerializer for crate::codec::optional_int::OptionalInt {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let val = self.0.map_or(0, |id| id + 1);
        if *version >= JavaMinecraftVersion::V_1_9 {
            writer.write_var_int(&VarInt(val))
        } else {
            writer.write_i32(val)
        }
    }
}

impl MetadataSerializer for uuid::Uuid {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_uuid(self)
    }
}

impl MetadataSerializer for Option<uuid::Uuid> {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if let Some(uuid) = self {
            writer.write_bool(true)?;
            writer.write_uuid(uuid)?;
        } else {
            writer.write_bool(false)?;
        }
        Ok(())
    }
}

impl MetadataSerializer for pumpkin_data::data_component_impl::ProfileImpl {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        use crate::codec::data_component::DataComponentCodec;
        self.serialize(writer)
    }
}
