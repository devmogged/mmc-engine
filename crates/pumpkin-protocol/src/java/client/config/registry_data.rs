use std::io::Write;

use crate::{
    ClientPacket,
    codec::var_int::VarInt,
    ser::{NetworkWriteExt, WritingError},
};
use pumpkin_data::{packet::clientbound::config::REGISTRY_DATA, registry::RegistryEntryData};
use pumpkin_macros::java_packet;
use pumpkin_util::{resource_location::ResourceLocation, version::JavaMinecraftVersion};

/// Added in 1.20.2
#[java_packet(REGISTRY_DATA)]
pub struct CRegistryData<'a> {
    pub registry_id: &'a ResourceLocation,
    pub entries: &'a [RegistryEntryData],
}

impl<'a> CRegistryData<'a> {
    #[must_use]
    pub const fn new(registry_id: &'a ResourceLocation, entries: &'a [RegistryEntryData]) -> Self {
        Self {
            registry_id,
            entries,
        }
    }
}

impl ClientPacket for CRegistryData<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let mut write = write;

        write.write_string(&self.registry_id.clone())?;

        write.write_var_int(&VarInt(self.entries.len() as i32))?;
        for entry in self.entries {
            write.write_string(&entry.entry_id.clone())?;

            if let Some(data) = &entry.data {
                write.write_bool(true)?;
                write.write_all(data).map_err(WritingError::IoError)?;
            } else {
                write.write_bool(false)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::packet::CURRENT_MC_VERSION;

    #[test]
    fn raw_chat_payload_does_not_shift_next_registry_key() {
        let id = "minecraft:chat_type".to_owned();
        let entries = [
            RegistryEntryData {
                entry_id: "minecraft:raw".to_owned(),
                data: Some(vec![10, 0].into_boxed_slice()),
            },
            RegistryEntryData {
                entry_id: "minecraft:chat".to_owned(),
                data: None,
            },
        ];
        let mut actual = Vec::new();
        assert!(
            CRegistryData::new(&id, &entries)
                .write_packet_data(&mut actual, &CURRENT_MC_VERSION)
                .is_ok()
        );
        assert_eq!(
            actual.as_slice(),
            b"\x13minecraft:chat_type\x02\x0dminecraft:raw\x01\x0a\x00\x0eminecraft:chat\x00"
        );
    }
}
