use std::io::{Error, Write};

use flate2::{Compression, write::DeflateEncoder};

use crate::{
    CompressionLevel, CompressionThreshold,
    bedrock::{BEDROCK_GAME_PACKET, SubClient},
    codec::var_uint::VarUInt,
    ser::NetworkWriteExt,
};

/// Encodes outgoing Bedrock game packets and batches them into compressed frames.
pub struct BedrockBatchEncoder {
    // compression and compression threshold
    compression: Option<(CompressionThreshold, CompressionLevel)>,
    prefixed_compression: bool,
}

impl Default for BedrockBatchEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl BedrockBatchEncoder {
    /// Creates a new uncompressed batch encoder.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            compression: None,
            prefixed_compression: true,
        }
    }

    /// Sets the compression threshold and Deflate level for batched frames.
    pub const fn set_compression(
        &mut self,
        compression_info: (CompressionThreshold, CompressionLevel),
    ) {
        self.compression = Some(compression_info);
    }

    /// Sets whether compressed batch frames include the 1-byte compression method prefix (`1.20.60+`).
    pub const fn set_prefixed_compression(&mut self, prefixed: bool) {
        self.prefixed_compression = prefixed;
    }

    /// Encodes a raw packet payload with the 14-bit Bedrock game packet header into a batch frame.
    pub fn write_game_packet(
        &self,
        packet_id: u16,
        sub_client_sender: SubClient,
        sub_client_target: SubClient,
        packet_payload: &[u8],
        mut writer: impl Write,
    ) -> Result<(), Error> {
        let mut inner_buffer = Vec::new();

        // Gamepacket ID Header (14 bits)
        let header_value: u32 = u32::from(packet_id)
            | ((sub_client_sender as u32) << 10)
            | ((sub_client_target as u32) << 12);
        let fourteen_bit_header = header_value & 0x3FFF;

        let header_varint = VarUInt(fourteen_bit_header);
        let total_content_length = (header_varint.written_size() + packet_payload.len()) as u32;

        inner_buffer
            .write_var_uint(&VarUInt(total_content_length))
            .map_err(|_| Error::other("Failed to write total content length"))?;
        inner_buffer
            .write_var_uint(&header_varint)
            .map_err(|_| Error::other("Failed to write header varint"))?;
        inner_buffer.write_all(packet_payload)?;

        // Handle Outer Container
        writer
            .write_u8(BEDROCK_GAME_PACKET)
            .map_err(|e| Error::other(e.to_string()))?; // Bedrock Game Packet Header

        let mut data_to_write = Vec::new();

        if let Some((_threshold, level)) = self.compression {
            if self.prefixed_compression {
                // Write Compression Method (0x00 for Zlib)
                data_to_write.push(0x00);
            }

            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(level));
            encoder.write_all(&inner_buffer)?;
            let compressed_data = encoder.finish()?;

            data_to_write.extend_from_slice(&compressed_data);
        } else {
            data_to_write.extend_from_slice(&inner_buffer);
        }

        writer.write_all(&data_to_write)?;

        Ok(())
    }

    /// Encodes a typed Bedrock clientbound packet into a batch frame and writes it.
    pub fn write_packet<P: crate::BClientPacket + ?Sized>(
        &self,
        packet: &P,
        writer: impl Write,
    ) -> Result<(), Error> {
        let mut packet_payload = Vec::new();
        packet.write_packet(&mut packet_payload)?;
        self.write_game_packet(
            P::PACKET_ID as u16,
            SubClient::Main,
            SubClient::Main,
            &packet_payload,
            writer,
        )
    }

    /// Serializes a typed Bedrock clientbound packet into an in-memory byte buffer.
    pub fn serialize_packet<P: crate::BClientPacket + ?Sized>(
        &self,
        packet: &P,
    ) -> Result<bytes::Bytes, Error> {
        let mut buf = Vec::new();
        self.write_packet(packet, &mut buf)?;
        Ok(buf.into())
    }
}

/// Encodes a typed Bedrock clientbound packet with default encoder settings.
pub fn write_packet<P: crate::BClientPacket + ?Sized>(
    packet: &P,
    writer: impl Write,
) -> Result<(), Error> {
    BedrockBatchEncoder::new().write_packet(packet, writer)
}

/// Serializes a typed Bedrock clientbound packet to bytes with default encoder settings.
pub fn serialize_packet<P: crate::BClientPacket + ?Sized>(
    packet: &P,
) -> Result<bytes::Bytes, Error> {
    BedrockBatchEncoder::new().serialize_packet(packet)
}
