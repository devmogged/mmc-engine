use pumpkin_macros::packet;

use crate::{codec::var_int::VarInt, serial::PacketRead};

/// Sent by the client when selecting a recipe in the stonecutter container.
#[derive(Debug, PartialEq, Eq, PacketRead)]
#[packet(332)]
pub struct SStonecutterSetRecipe {
    /// Container ID of the stonecutter.
    pub container_id: u8,
    /// Selected recipe index.
    pub recipe_index: VarInt,
}
