use std::io::{Error, Write};

use pumpkin_data::bedrock_biome::BIOME_DEFINITIONS;
use pumpkin_macros::packet;

use crate::serial::PacketWrite;

/// Sent by the server to synchronize all available biome definitions and properties with the client.
#[packet(122)]
pub struct CBiomeDefinitionList;

impl PacketWrite for CBiomeDefinitionList {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        writer.write_all(BIOME_DEFINITIONS)
    }
}
