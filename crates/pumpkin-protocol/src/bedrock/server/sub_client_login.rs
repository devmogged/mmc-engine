use std::io::{Error, Read};

use pumpkin_macros::packet;

use crate::{bedrock::server::login::read_connection_request, serial::PacketRead};

/// Sent by a split-screen sub-client over an existing Bedrock connection to authenticate and join.
#[derive(Debug)]
#[packet(94)]
pub struct SSubClientLogin {
    /// Identity and authentication JSON/JWT payload.
    pub jwt: Vec<u8>,
    /// Raw client data JWT carrying skin parameters, device details, and locale settings.
    pub raw_token: Vec<u8>,
}

impl PacketRead for SSubClientLogin {
    fn read<R: Read>(reader: &mut R) -> Result<Self, Error> {
        let (jwt, raw_token) = read_connection_request(reader)?;
        Ok(Self { jwt, raw_token })
    }
}
