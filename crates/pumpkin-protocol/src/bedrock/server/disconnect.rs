use std::io::{Error, Read};

use pumpkin_macros::packet;

use crate::{codec::var_int::VarInt, serial::PacketRead};

/// Sent by a Bedrock client (including split-screen sub-clients) when cleanly leaving the server.
#[packet(5)]
pub struct SDisconnect {
    /// Disconnect reason code reported by the client.
    pub reason: VarInt,
    /// Whether the message fields are omitted on the wire.
    pub skip_message: bool,
    /// Optional disconnect explanation message.
    pub message: String,
    /// Optional profanity-filtered disconnect message.
    pub filtered_message: String,
}

impl PacketRead for SDisconnect {
    fn read<R: Read>(reader: &mut R) -> Result<Self, Error> {
        let reason = VarInt::read(reader)?;
        let skip_message = bool::read(reader)?;
        let (message, filtered_message) = if skip_message {
            (String::new(), String::new())
        } else {
            (String::read(reader)?, String::read(reader)?)
        };

        Ok(Self {
            reason,
            skip_message,
            message,
            filtered_message,
        })
    }
}
