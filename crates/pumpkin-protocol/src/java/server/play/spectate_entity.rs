use pumpkin_data::packet::serverbound::play::SPECTATOR_ACTION;
use pumpkin_macros::java_packet;

use crate::{
    ServerPacket, VarInt,
    ser::{NetworkReadExt, ReadingError},
};
use pumpkin_util::version::JavaMinecraftVersion;

#[java_packet(SPECTATOR_ACTION)]
pub struct SSpectateEntity {
    /// Vanilla `OPTIONAL_VAR_INT`: 0 for no target, otherwise the entity ID plus one.
    pub target: VarInt,
}

impl SSpectateEntity {
    #[must_use]
    pub const fn target_entity_id(&self) -> Option<i32> {
        if self.target.0 == 0 {
            None
        } else {
            Some(self.target.0.wrapping_sub(1))
        }
    }
}

impl<'a> ServerPacket<'a> for SSpectateEntity {
    fn read(bytebuf: &mut &'a [u8], _version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        Ok(Self {
            target: bytebuf.get_var_int()?,
        })
    }
}

impl crate::ClientPacket for SSpectateEntity {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        use crate::ser::NetworkWriteExt;
        write.write_var_int(&self.target)?;
        Ok(())
    }
}
