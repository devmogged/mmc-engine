use std::io::Read;

use aes::cipher::KeyIvInit;
use bytes::BytesMut;
use flate2::{Decompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{
    Aes128Cfb8Dec, CompressionThreshold, MAX_PACKET_DATA_SIZE, MAX_PACKET_SIZE, PacketDecodeError,
    RawPacket, ReadingError, StreamDecryptor, VarInt,
};

// decrypt -> decompress -> raw

pub enum DecryptionReader<R: AsyncRead + Unpin> {
    Decrypt(Box<StreamDecryptor<R>>),
    None(R),
}

impl<R: AsyncRead + Unpin> DecryptionReader<R> {
    #[must_use]
    pub fn upgrade(self, cipher: Aes128Cfb8Dec) -> Self {
        match self {
            Self::None(stream) => Self::Decrypt(Box::new(StreamDecryptor::new(cipher, stream))),
            Self::Decrypt(_) => self,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for DecryptionReader<R> {
    #[inline]
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Decrypt(reader) => {
                let reader = std::pin::Pin::new(reader);
                reader.poll_read(cx, buf)
            }
            Self::None(reader) => {
                let reader = std::pin::Pin::new(reader);
                reader.poll_read(cx, buf)
            }
        }
    }
}

struct StreamInflateState {
    decompressor: Decompress,
    wire_buf: Vec<u8>,
    wire_pos: usize,
    inflated: BytesMut,
}

impl StreamInflateState {
    fn new() -> Self {
        Self {
            decompressor: Decompress::new(false),
            wire_buf: Vec::new(),
            wire_pos: 0,
            inflated: BytesMut::new(),
        }
    }

    fn drain_wire(&mut self) -> Result<(), PacketDecodeError> {
        while self.wire_pos < self.wire_buf.len() {
            self.inflated.reserve(4096);
            let before_in = self.decompressor.total_in();
            let before_out = self.decompressor.total_out();
            // Inflate directly into a temporary Vec or spare capacity safely.
            let mut chunk = [0u8; 8192];
            let status = self
                .decompressor
                .decompress(
                    &self.wire_buf[self.wire_pos..],
                    &mut chunk,
                    FlushDecompress::Sync,
                )
                .map_err(|err| PacketDecodeError::FailedDecompression(err.to_string()))?;
            let consumed = (self.decompressor.total_in() - before_in) as usize;
            let produced = (self.decompressor.total_out() - before_out) as usize;
            self.wire_pos += consumed;
            if produced > 0 {
                self.inflated.extend_from_slice(&chunk[..produced]);
            }
            if matches!(status, Status::StreamEnd) || (consumed == 0 && produced == 0) {
                break;
            }
        }
        if self.wire_pos >= self.wire_buf.len() {
            self.wire_buf.clear();
            self.wire_pos = 0;
        }
        Ok(())
    }
}

/// Decoder: Client -> Server
/// Supports `ZLib` decoding/decompression
/// Supports Aes128 Encryption
pub struct TCPNetworkDecoder<R: AsyncRead + Unpin> {
    reader: Option<DecryptionReader<R>>,
    compression: Option<CompressionThreshold>,
    stream_inflate: Option<StreamInflateState>,
    payload_scratch: BytesMut,
    compressed_scratch: Vec<u8>,
}

impl<R: AsyncRead + Unpin> TCPNetworkDecoder<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader: Some(DecryptionReader::None(reader)),
            compression: None,
            stream_inflate: None,
            payload_scratch: BytesMut::new(),
            compressed_scratch: Vec::new(),
        }
    }

    pub const fn set_compression(&mut self, threshold: CompressionThreshold) {
        self.compression = Some(threshold);
    }

    /// Switches inbound reading to a persistent-dictionary raw DEFLATE stream.
    pub fn enable_stream_decompression(&mut self) {
        self.stream_inflate = Some(StreamInflateState::new());
    }

    pub const fn reader_mut(&mut self) -> Option<&mut DecryptionReader<R>> {
        self.reader.as_mut()
    }

    /// NOTE: Encryption can only be set; a minecraft stream cannot go back to being unencrypted
    pub fn set_encryption(
        &mut self,
        key: &[u8; 16],
        iv: &[u8; 16],
    ) -> Result<(), PacketDecodeError> {
        if matches!(self.reader, Some(DecryptionReader::Decrypt(_))) {
            return Err(PacketDecodeError::Message(
                "Encryption already enabled".into(),
            ));
        }
        let cipher = Aes128Cfb8Dec::new_from_slices(key, iv)
            .map_err(|_| PacketDecodeError::Message("Invalid key".into()))?;

        if let Some(reader) = self.reader.take() {
            self.reader = Some(reader.upgrade(cipher));
        }
        Ok(())
    }

    async fn get_raw_packet_stream(&mut self) -> Result<RawPacket, PacketDecodeError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| PacketDecodeError::Message("Reader missing".into()))?;
        let state = self
            .stream_inflate
            .as_mut()
            .ok_or_else(|| PacketDecodeError::Message("Stream inflate missing".into()))?;

        loop {
            state.drain_wire()?;
            if let Some((packet_len, len_bytes)) = try_decode_varint(&state.inflated)? {
                let packet_len = packet_len as u64;
                if !(0..=(MAX_PACKET_DATA_SIZE as u64)).contains(&packet_len) {
                    return Err(PacketDecodeError::OutOfBounds);
                }
                let total = len_bytes + packet_len as usize;
                if state.inflated.len() >= total {
                    let _ = state.inflated.split_to(len_bytes);
                    let mut frame = state.inflated.split_to(packet_len as usize);
                    let mut cursor = std::io::Cursor::new(&frame[..]);
                    let packet_id = VarInt::decode(&mut cursor)
                        .map_err(|_| PacketDecodeError::DecodeID)?
                        .0;
                    let id_len = cursor.position() as usize;
                    let _ = frame.split_to(id_len);
                    return Ok(RawPacket {
                        id: packet_id,
                        payload: frame.freeze(),
                    });
                }
            }
            let mut tmp = [0u8; 8192];
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|err| PacketDecodeError::FailedDecompression(err.to_string()))?;
            if n == 0 {
                return Err(PacketDecodeError::ConnectionClosed);
            }
            state.wire_buf.extend_from_slice(&tmp[..n]);
        }
    }

    #[expect(clippy::too_many_lines)]
    pub async fn get_raw_packet(&mut self) -> Result<RawPacket, PacketDecodeError> {
        if self.stream_inflate.is_some() {
            return self.get_raw_packet_stream().await;
        }
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| PacketDecodeError::Message("Reader missing".into()))?;

        let packet_len = VarInt::decode_async(reader)
            .await
            .map_err(|err| match err {
                ReadingError::CleanEOF(_) => PacketDecodeError::ConnectionClosed,
                err => PacketDecodeError::MalformedLength(err.to_string()),
            })?;

        let packet_len = packet_len.0 as u64;

        if !(0..=MAX_PACKET_SIZE).contains(&packet_len) {
            Err(PacketDecodeError::OutOfBounds)?;
        }

        let mut bounded_reader = reader.take(packet_len);

        if let Some(threshold) = self.compression {
            let decompressed_length = VarInt::decode_async(&mut bounded_reader).await?;
            let raw_packet_length = packet_len - decompressed_length.written_size() as u64;
            let decompressed_length = decompressed_length.0 as usize;

            if !(0..=MAX_PACKET_DATA_SIZE).contains(&decompressed_length) {
                Err(PacketDecodeError::TooLong)?;
            }

            if decompressed_length > 0 {
                self.compressed_scratch.clear();
                self.compressed_scratch.reserve(raw_packet_length as usize);
                bounded_reader
                    .read_to_end(&mut self.compressed_scratch)
                    .await
                    .map_err(|err| PacketDecodeError::FailedDecompression(err.to_string()))?;

                self.payload_scratch.clear();
                self.payload_scratch.reserve(decompressed_length);
                let mut decoder = flate2::read::ZlibDecoder::new(&self.compressed_scratch[..])
                    .take(decompressed_length as u64 + 1);

                let mut temp_buf = [0u8; 8192];
                loop {
                    let n = decoder
                        .read(&mut temp_buf)
                        .map_err(|err| PacketDecodeError::FailedDecompression(err.to_string()))?;
                    if n == 0 {
                        break;
                    }
                    self.payload_scratch.extend_from_slice(&temp_buf[..n]);
                }

                if self.payload_scratch.len() != decompressed_length {
                    return Err(PacketDecodeError::FailedDecompression(format!(
                        "Declared decompressed length {decompressed_length} but decoded {} bytes",
                        self.payload_scratch.len()
                    )));
                }

                let mut cursor = std::io::Cursor::new(&self.payload_scratch[..]);
                let packet_id = VarInt::decode(&mut cursor)
                    .map_err(|_| PacketDecodeError::DecodeID)?
                    .0;
                let packet_id_len = cursor.position() as usize;

                let _ = self.payload_scratch.split_to(packet_id_len);
                let payload = self
                    .payload_scratch
                    .split_to(self.payload_scratch.len())
                    .freeze();

                return Ok(RawPacket {
                    id: packet_id,
                    payload,
                });
            }

            // Validate that we are not less than the compression threshold
            if raw_packet_length > threshold as u64 {
                Err(PacketDecodeError::NotCompressed)?;
            }

            let packet_id = VarInt::decode_async(&mut bounded_reader)
                .await
                .map_err(|_| PacketDecodeError::DecodeID)?
                .0;
            let packet_id_len = VarInt(packet_id).written_size();

            let payload_len_hint = (raw_packet_length as usize).saturating_sub(packet_id_len);
            self.payload_scratch.clear();
            self.payload_scratch.reserve(payload_len_hint);

            let mut total_read = 0;
            while total_read < payload_len_hint {
                let bytes_read = bounded_reader
                    .read_buf(&mut self.payload_scratch)
                    .await
                    .map_err(|err| PacketDecodeError::FailedDecompression(err.to_string()))?;
                if bytes_read == 0 {
                    break;
                }
                total_read += bytes_read;
            }

            let payload = self
                .payload_scratch
                .split_to(self.payload_scratch.len())
                .freeze();

            return Ok(RawPacket {
                id: packet_id,
                payload,
            });
        }

        let packet_id = VarInt::decode_async(&mut bounded_reader)
            .await
            .map_err(|_| PacketDecodeError::DecodeID)?
            .0;
        let packet_id_len = VarInt(packet_id).written_size();

        let payload_len_hint = (packet_len as usize).saturating_sub(packet_id_len);
        self.payload_scratch.clear();
        self.payload_scratch.reserve(payload_len_hint);

        let mut total_read = 0;
        while total_read < payload_len_hint {
            let bytes_read = bounded_reader
                .read_buf(&mut self.payload_scratch)
                .await
                .map_err(|err| PacketDecodeError::FailedDecompression(err.to_string()))?;
            if bytes_read == 0 {
                break;
            }
            total_read += bytes_read;
        }

        let payload = self
            .payload_scratch
            .split_to(self.payload_scratch.len())
            .freeze();

        Ok(RawPacket {
            id: packet_id,
            payload,
        })
    }
}

fn try_decode_varint(buf: &[u8]) -> Result<Option<(i32, usize)>, PacketDecodeError> {
    let mut val = 0i32;
    for (idx, &byte) in buf.iter().enumerate().take(5) {
        val |= i32::from(byte & 0x7F) << (idx * 7);
        if byte & 0x80 == 0 {
            return Ok(Some((val, idx + 1)));
        }
    }
    if buf.len() >= 5 {
        return Err(PacketDecodeError::MalformedLength("VarInt too long".into()));
    }
    Ok(None)
}
