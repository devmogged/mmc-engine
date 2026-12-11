// Last verified for v2169

use crate::{
    bedrock::network_item::NetworkItemStackDescriptor, codec::var_ulong::VarULong,
    serial::PacketRead,
};
use pumpkin_macros::packet;

/// Sent by the client to update the item held or equipped in a mob or player slot.
#[derive(Debug, PacketRead)]
#[packet(31)]
pub struct SMobEquipment {
    /// Runtime entity ID of the mob or player changing equipment.
    pub entity_runtime_id: VarULong,
    /// Item descriptor being equipped.
    pub item: NetworkItemStackDescriptor,
    /// Slot index in the container.
    pub slot: u8,
    /// Currently selected hotbar slot.
    pub selected_slot: u8,
    /// Container identifier (e.g. inventory or armor).
    pub container_id: u8,
}
