use std::io::{Error, Write};

use pumpkin_data::bedrock_voxel_shape::VOXEL_SHAPES;
use pumpkin_macros::packet;

use crate::serial::PacketWrite;

/// Sends collision and selection voxel shapes to the client before `CStartGame`.
#[packet(337)]
pub struct CVoxelShapes;

impl PacketWrite for CVoxelShapes {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        writer.write_all(VOXEL_SHAPES)
    }
}
