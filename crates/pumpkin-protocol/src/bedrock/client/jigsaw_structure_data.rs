use std::io::{Error, Write};

use pumpkin_data::bedrock_jigsaw::JIGSAW_STRUCTURE_DATA;
use pumpkin_macros::packet;

use crate::serial::PacketWrite;

/// Transmits server-defined jigsaw structure generation rules, processors, and template pools.
#[packet(313)]
pub struct CJigsawStructureData;

impl PacketWrite for CJigsawStructureData {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        writer.write_all(JIGSAW_STRUCTURE_DATA)
    }
}
