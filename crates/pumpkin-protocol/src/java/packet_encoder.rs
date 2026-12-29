use aes::cipher::KeyIvInit;
use bytes::Bytes;
use flate2::{Compress, Compression, FlushCompress, Status};
use pumpkin_util::version::JavaMinecraftVersion;
use thiserror::Error;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{
    Aes128Cfb8Enc, ClientPacket, CompressionLevel, CompressionThreshold, MAX_PACKET_DATA_SIZE,
    MAX_PACKET_SIZE, PacketEncodeError, VarInt, WritingError, ser::NetworkWriteExt,
};

const MAX_RETAINED_SCRATCH: usize = 64 * 1024;

// raw -> compress -> encrypt

/// Encoder: Server -> Client
/// Supports `ZLib` endecoding/compression
/// Supports Aes128 Encryption
pub struct TCPNetworkEncoder<W: AsyncWrite + Unpin> {
    writer: W,
    cipher: Option<Aes128Cfb8Enc>,
    // compression and compression threshold
    compression: Option<(CompressionThreshold, CompressionLevel)>,
    // Reused compressor to avoid constructing zlib state per packet.
    compressor: Option<(CompressionLevel, Compress)>,
    // Persistent-window raw DEFLATE stream negotiated for Play traffic.
    stream_compressor: Option<Compress>,
    stream_dirty: bool,
    // Reused compression buffer to avoid allocating a new Vec for each packet.
    compression_scratch: Vec<u8>,
    frame_scratch: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> TCPNetworkEncoder<W> {
    pub const fn new(writer: W) -> Self {
        Self {
            writer,
            cipher: None,
            compression: None,
            compressor: None,
            stream_compressor: None,
            stream_dirty: false,
            compression_scratch: Vec::new(),
            frame_scratch: Vec::new(),
        }
    }

    pub const fn set_compression(
        &mut self,
        compression_info: (CompressionThreshold, CompressionLevel),
    ) {
        self.compression = Some(compression_info);
    }

    /// Switches outbound framing to a persistent-dictionary raw DEFLATE stream
    /// (sync-flushed once per tick flush) so consecutive packets share a 32 KiB LZ77 window.
    pub fn enable_stream_compression(&mut self, level: CompressionLevel) {
        self.stream_compressor = Some(Compress::new(Compression::new(level.max(6)), false));
        self.stream_dirty = false;
        self.compressor = None;
        self.compression_scratch = Vec::new();
    }

    #[must_use]
    pub const fn is_stream_compressing(&self) -> bool {
        self.stream_compressor.is_some()
    }

    /// NOTE: Encryption can only be set; a minecraft stream cannot go back to being unencrypted
    pub fn set_encryption(
        &mut self,
        key: &[u8; 16],
        iv: &[u8; 16],
    ) -> Result<(), PacketEncodeError> {
        if self.cipher.is_some() {
            return Err(PacketEncodeError::Message(
                "Encryption already enabled".into(),
            ));
        }
        let cipher = Aes128Cfb8Enc::new_from_slices(key, iv)
            .map_err(|_| PacketEncodeError::Message("Invalid key".into()))?;
        self.cipher = Some(cipher);
        Ok(())
    }

    fn compress_packet_data(
        &mut self,
        packet_data: &[u8],
        compression_level: CompressionLevel,
    ) -> Result<(), PacketEncodeError> {
        self.compression_scratch.clear();
        let reserve_hint = packet_data
            .len()
            .saturating_add(packet_data.len() / 16)
            .saturating_add(64);
        // reserve() counts from len, which is zero after clear(). It already
        // reuses the allocation when the entire output estimate fits.
        self.compression_scratch.reserve(reserve_hint);

        let needs_new_compressor = match self.compressor.as_ref() {
            Some((level, _)) => *level != compression_level,
            None => true,
        };
        if needs_new_compressor {
            self.compressor = Some((
                compression_level,
                Compress::new(Compression::new(compression_level), true),
            ));
        }

        let (_, compressor) = self.compressor.as_mut().ok_or_else(|| {
            PacketEncodeError::Message("compressor must be present after initialization".into())
        })?;
        compressor.reset();
        let status = compressor
            .compress_vec(
                packet_data,
                &mut self.compression_scratch,
                FlushCompress::Finish,
            )
            .map_err(|err| PacketEncodeError::CompressionFailed(err.to_string()))?;

        if !matches!(status, Status::StreamEnd) {
            return Err(PacketEncodeError::CompressionFailed(format!(
                "Unexpected compressor status: {status:?}"
            )));
        }
        Ok(())
    }

    /// Appends a Clientbound `ClientPacket` to the internal buffer and applies compression when needed.
    ///
    /// If compression is enabled and the packet size exceeds the threshold, the packet is compressed.
    /// The packet is prefixed with its length and, if compressed, the uncompressed data length.
    /// The packet format is as follows:
    ///
    /// **Uncompressed:**
    /// |-----------------------|
    /// | Packet Length (`VarInt`)|
    /// |-----------------------|
    /// | Packet ID (`VarInt`)    |
    /// |-----------------------|
    /// | Data (Byte Array)     |
    /// |-----------------------|
    ///
    /// **Compressed:**
    /// |------------------------|
    /// | Packet Length (`VarInt`) |
    /// |------------------------|
    /// | Data Length (`VarInt`)   |
    /// |------------------------|
    /// | Packet ID (`VarInt`)     |
    /// |------------------------|
    /// | Data (Byte Array)      |
    /// |------------------------|
    ///
    /// -   `Packet Length`: The total length of the packet *excluding* the `Packet Length` field itself.
    /// -   `Data Length`: (Only present in compressed packets) The length of the uncompressed `Packet ID` and `Data`.
    /// -   `Packet ID`: The ID of the packet.
    /// -   `Data`: The packet's data.
    ///
    /// NOTE: This method does not flush. Call [`Self::flush`] to flush buffered data.
    /// Takes the encoder's reusable framing scratch buffer, cleared for a new batch.
    pub fn take_frame_scratch(&mut self) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.frame_scratch);
        buf.clear();
        buf
    }

    /// Returns a framing scratch buffer for reuse while its capacity stays bounded.
    pub fn return_frame_scratch(&mut self, mut buf: Vec<u8>) {
        buf.clear();
        if buf.capacity() <= MAX_RETAINED_SCRATCH {
            self.frame_scratch = buf;
        }
    }

    pub async fn write_packet(&mut self, packet_data: Bytes) -> Result<(), PacketEncodeError> {
        let mut frame = self.take_frame_scratch();
        let framed = self.frame_packet(&packet_data, &mut frame);
        let result = match framed {
            Ok(()) => self.write_frame(&mut frame).await,
            Err(err) => Err(err),
        };
        self.return_frame_scratch(frame);
        result
    }

    /// Encrypts the owned frame in place, then writes the resulting ciphertext through
    /// the existing writer. On a write error, the connection must be discarded:
    /// the cipher has already advanced and the frame cannot be retried.
    pub async fn write_frame(&mut self, frame: &mut [u8]) -> Result<(), PacketEncodeError> {
        if let Some(cipher) = &mut self.cipher {
            cipher.encrypt(frame);
        }
        self.writer
            .write_all(frame)
            .await
            .map_err(|err| PacketEncodeError::Message(err.to_string()))
    }

    #[must_use]
    pub fn is_compressing_packet(&self, packet_data: &Bytes) -> bool {
        self.stream_compressor.is_some()
            || self
                .compression
                .is_some_and(|(threshold, _)| packet_data.len() >= threshold)
    }

    /// Frames a batch of packets into a single sync-flushed raw DEFLATE stream chunk
    /// when stream compression is active, or falls back to per-packet framing otherwise.
    pub fn frame_packet_slice<'a>(
        &mut self,
        packets: impl IntoIterator<Item = &'a Bytes>,
        out: &mut Vec<u8>,
    ) -> Result<(), PacketEncodeError> {
        if self.stream_compressor.is_none() {
            for packet in packets {
                self.frame_packet(packet, out)?;
            }
            return Ok(());
        }
        self.compression_scratch.clear();
        for packet in packets {
            let data_len = packet.len();
            if data_len > MAX_PACKET_DATA_SIZE {
                return Err(PacketEncodeError::TooLong(data_len));
            }
            let len_var: VarInt = data_len.try_into().map_err(|_| {
                PacketEncodeError::Message(format!(
                    "Packet data length is too large to fit in VarInt! ({data_len})"
                ))
            })?;
            len_var
                .encode(&mut self.compression_scratch)
                .map_err(|err| PacketEncodeError::Message(err.to_string()))?;
            self.compression_scratch.extend_from_slice(packet.as_ref());
        }
        if self.compression_scratch.is_empty() {
            return Ok(());
        }
        self.compress_stream_scratch(out)
    }

    fn compress_stream_scratch(&mut self, out: &mut Vec<u8>) -> Result<(), PacketEncodeError> {
        let Some(compressor) = self.stream_compressor.as_mut() else {
            return Ok(());
        };
        let input = &self.compression_scratch;
        let mut consumed = 0usize;
        // Feed packets into the persistent DEFLATE stream without sync-flushing per micro-batch;
        // `flush()` emits one sync flush marker per tick flush so all tick packets share one block.
        while consumed < input.len() {
            out.reserve((input.len() - consumed).max(64) + 64);
            let before_in = compressor.total_in();
            let status = compressor
                .compress_vec(&input[consumed..], out, FlushCompress::None)
                .map_err(|err| PacketEncodeError::CompressionFailed(err.to_string()))?;
            consumed += (compressor.total_in() - before_in) as usize;
            if matches!(status, Status::StreamEnd) {
                break;
            }
        }
        self.stream_dirty = true;
        if self.compression_scratch.capacity() > MAX_RETAINED_SCRATCH {
            self.compression_scratch = Vec::new();
        }
        Ok(())
    }

    /// Emits a DEFLATE sync flush marker into `out` so the peer can immediately inflate
    /// every packet framed so far.
    pub fn flush_stream_sync(&mut self, out: &mut Vec<u8>) -> Result<(), PacketEncodeError> {
        if !self.stream_dirty {
            return Ok(());
        }
        let Some(compressor) = self.stream_compressor.as_mut() else {
            self.stream_dirty = false;
            return Ok(());
        };
        loop {
            out.reserve(64);
            let before_out = compressor.total_out();
            let status = compressor
                .compress_vec(&[], out, FlushCompress::Sync)
                .map_err(|err| PacketEncodeError::CompressionFailed(err.to_string()))?;
            let produced = (compressor.total_out() - before_out) as usize;
            match status {
                Status::Ok if out.ends_with(&[0, 0, 0xFF, 0xFF]) => {
                    self.stream_dirty = false;
                    return Ok(());
                }
                Status::Ok | Status::BufError => {
                    if produced == 0 && out.ends_with(&[0, 0, 0xFF, 0xFF]) {
                        self.stream_dirty = false;
                        return Ok(());
                    }
                    out.reserve(out.capacity().max(256));
                }
                Status::StreamEnd => {
                    self.stream_dirty = false;
                    return Ok(());
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn frame_packet(
        &mut self,
        packet_data: &Bytes,
        out: &mut Vec<u8>,
    ) -> Result<(), PacketEncodeError> {
        if self.stream_compressor.is_some() {
            return self.frame_packet_slice(std::iter::once(packet_data), out);
        }
        let data_len = packet_data.len();
        if data_len > MAX_PACKET_DATA_SIZE {
            return Err(PacketEncodeError::TooLong(data_len));
        }

        let data_len_var_int: VarInt = data_len.try_into().map_err(|_| {
            PacketEncodeError::Message(format!(
                "Packet data length is too large to fit in VarInt! ({data_len})"
            ))
        })?;

        let mut header_buf = [0u8; 10];
        let mut header_cursor = std::io::Cursor::new(&mut header_buf[..]);

        let payload_to_write: &[u8] = if let Some((compression_threshold, compression_level)) =
            self.compression
        {
            if data_len >= compression_threshold {
                self.compress_packet_data(packet_data.as_ref(), compression_level)?;
                debug_assert!(!self.compression_scratch.is_empty());

                let full_packet_len_var_int: VarInt = (data_len_var_int.written_size()
                    + self.compression_scratch.len())
                .try_into()
                .map_err(|_| {
                    PacketEncodeError::Message(format!(
                        "Full packet length is too large to fit in VarInt! ({data_len})"
                    ))
                })?;

                let complete_serialization_length =
                    full_packet_len_var_int.written_size() + full_packet_len_var_int.0 as usize;
                if complete_serialization_length > MAX_PACKET_SIZE as usize {
                    return Err(PacketEncodeError::TooLong(complete_serialization_length));
                }

                full_packet_len_var_int
                    .encode(&mut header_cursor)
                    .map_err(|err| PacketEncodeError::Message(err.to_string()))?;
                data_len_var_int
                    .encode(&mut header_cursor)
                    .map_err(|err| PacketEncodeError::Message(err.to_string()))?;

                self.compression_scratch.as_slice()
            } else {
                let data_len_var_int: VarInt = 0.into();
                let full_packet_len_var_int: VarInt = (data_len_var_int.written_size() + data_len)
                    .try_into()
                    .map_err(|_| {
                        PacketEncodeError::Message(format!(
                            "Full packet length is too large to fit in VarInt! ({data_len})"
                        ))
                    })?;

                let complete_serialization_length =
                    full_packet_len_var_int.written_size() + full_packet_len_var_int.0 as usize;
                if complete_serialization_length > MAX_PACKET_SIZE as usize {
                    return Err(PacketEncodeError::TooLong(complete_serialization_length));
                }

                full_packet_len_var_int
                    .encode(&mut header_cursor)
                    .map_err(|err| PacketEncodeError::Message(err.to_string()))?;
                data_len_var_int
                    .encode(&mut header_cursor)
                    .map_err(|err| PacketEncodeError::Message(err.to_string()))?;

                packet_data.as_ref()
            }
        } else {
            let full_packet_len_var_int: VarInt = data_len_var_int;

            let complete_serialization_length =
                full_packet_len_var_int.written_size() + full_packet_len_var_int.0 as usize;
            if complete_serialization_length > MAX_PACKET_SIZE as usize {
                return Err(PacketEncodeError::TooLong(complete_serialization_length));
            }

            full_packet_len_var_int
                .encode(&mut header_cursor)
                .map_err(|err| PacketEncodeError::Message(err.to_string()))?;

            packet_data.as_ref()
        };

        let header_len = header_cursor.position() as usize;
        let header_bytes = &header_buf[..header_len];

        out.reserve(header_len + payload_to_write.len());
        out.extend_from_slice(header_bytes);
        out.extend_from_slice(payload_to_write);

        if self.compression_scratch.capacity() > MAX_RETAINED_SCRATCH {
            self.compression_scratch = Vec::new();
        }

        Ok(())
    }

    pub async fn flush(&mut self) -> Result<(), PacketEncodeError> {
        if self.stream_dirty && self.stream_compressor.is_some() {
            let mut tail = std::mem::take(&mut self.frame_scratch);
            tail.clear();
            let res = self.flush_stream_sync(&mut tail);
            let write_res = match res {
                Ok(()) if !tail.is_empty() => self.write_frame(&mut tail).await,
                Ok(()) => Ok(()),
                Err(err) => Err(err),
            };
            if tail.capacity() > MAX_RETAINED_SCRATCH {
                self.frame_scratch = Vec::new();
            } else {
                self.frame_scratch = tail;
            }
            write_res?;
        }
        self.writer
            .flush()
            .await
            .map_err(|err| PacketEncodeError::Message(err.to_string()))
    }
}

pub fn write_packet<P: ClientPacket + ?Sized>(
    packet: &P,
    version: &JavaMinecraftVersion,
    mut write: impl std::io::Write,
) -> Result<(), WritingError> {
    let version_number = P::to_id(*version);
    if version_number == -1 {
        return Err(WritingError::UnsupportedVersion(*version));
    }
    write.write_var_int(&VarInt(version_number))?;
    packet.write_packet_data(write, version)
}

pub fn serialize_packet<P: ClientPacket + ?Sized>(
    packet: &P,
    version: &JavaMinecraftVersion,
) -> Result<Bytes, WritingError> {
    let mut packet_buf = Vec::new();
    write_packet(packet, version, &mut packet_buf)?;
    Ok(packet_buf.into())
}

#[derive(Error, Debug)]
#[error("Invalid compression Level")]
pub struct CompressionLevelError;
