use pumpkin_data::packet::clientbound::config::KEEP_ALIVE;
use pumpkin_macros::java_packet;

use crate::ClientPacket;
use crate::ser::NetworkWriteExt;
use pumpkin_util::version::JavaMinecraftVersion;

#[java_packet(KEEP_ALIVE)]
pub struct CConfigKeepAlive {
    pub id: i64,
}

impl CConfigKeepAlive {
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self { id }
    }
}

impl ClientPacket for CConfigKeepAlive {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        write.write_i64_be(self.id)?;
        Ok(())
    }
}

impl<'a> crate::ServerPacket<'a> for CConfigKeepAlive {
    fn read(
        read: &mut &'a [u8],
        _version: &JavaMinecraftVersion,
    ) -> Result<Self, crate::ser::ReadingError> {
        use crate::ser::NetworkReadExt;
        Ok(Self {
            id: read.get_i64_be()?,
        })
    }
}
