use std::io::Read;
use std::io::Write;

use crate::ReadingError;
use crate::WritingError;
use crate::codec::var_int::VarInt;
use crate::ser::NetworkReadExt;
use crate::ser::NetworkWriteExt;
use pumpkin_util::version::JavaMinecraftVersion;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BitSet(pub Box<[i64]>);

impl BitSet {
    const MAX_LENGTH: i32 = 1024;

    #[must_use]
    pub fn from_u64(val: u64) -> Self {
        Self(Box::new([val as i64]))
    }

    #[must_use]
    pub fn from_i64(val: i64) -> Self {
        Self(Box::new([val]))
    }

    #[must_use]
    pub fn from_longs(longs: Vec<i64>) -> Self {
        Self(longs.into_boxed_slice())
    }

    #[must_use]
    pub fn as_u64(&self) -> u64 {
        self.0.first().copied().unwrap_or(0) as u64
    }

    #[must_use]
    pub fn as_i64(&self) -> i64 {
        self.0.first().copied().unwrap_or(0)
    }

    #[must_use]
    pub fn get_bit(&self, index: usize) -> bool {
        let word_idx = index / 64;
        let bit_idx = index % 64;
        self.0
            .get(word_idx)
            .is_some_and(|&w| (w & (1i64 << bit_idx)) != 0)
    }

    pub fn set_bit(&mut self, index: usize, val: bool) {
        let word_idx = index / 64;
        let bit_idx = index % 64;
        if word_idx >= self.0.len() {
            let mut vec = self.0.to_vec();
            vec.resize(word_idx + 1, 0);
            self.0 = vec.into_boxed_slice();
        }
        if val {
            self.0[word_idx] |= 1i64 << bit_idx;
        } else {
            self.0[word_idx] &= !(1i64 << bit_idx);
        }
    }

    #[must_use]
    pub fn count_ones(&self) -> u32 {
        self.0.iter().map(|&w| (w as u64).count_ones()).sum()
    }

    fn checked_len(length: i32) -> Result<usize, ReadingError> {
        if !(0..=Self::MAX_LENGTH).contains(&length) {
            return Err(ReadingError::TooLarge("BitSet".to_string()));
        }
        Ok(length as usize)
    }

    pub fn encode(&self, write: &mut impl Write) -> Result<(), WritingError> {
        write.write_var_int(&self.0.len().try_into().map_err(|_| {
            WritingError::Message(format!("{} isn't representable as a VarInt", self.0.len()))
        })?)?;

        for b in &self.0 {
            write.write_i64_be(*b)?;
        }

        Ok(())
    }

    pub fn decode(read: &mut impl Read) -> Result<Self, ReadingError> {
        // Read length
        let length = Self::checked_len(read.get_var_int()?.0)?;
        let mut array: Vec<i64> = Vec::with_capacity(length);
        for _ in 0..length {
            let long = read.get_i64_be()?;
            array.push(long);
        }
        Ok(Self(array.into_boxed_slice()))
    }

    /// Since 26.3 bit sets are sent as a little endian byte array without its trailing zero bytes
    /// instead of a long array.
    pub fn encode_with_version(
        &self,
        write: &mut impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_3 {
            return self.encode(write);
        }

        let mut bytes = Vec::with_capacity(self.0.len() * 8);
        for word in &self.0 {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        while bytes.last() == Some(&0) {
            bytes.pop();
        }

        write.write_var_int(&bytes.len().try_into().map_err(|_| {
            WritingError::Message(format!("{} isn't representable as a VarInt", bytes.len()))
        })?)?;
        write.write_slice(&bytes)
    }

    /// Encodes a single-word bit set without allocating.
    pub fn encode_word_with_version(
        word: u64,
        write: &mut impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_3 {
            write.write_var_int(&VarInt(1))?;
            return write.write_i64_be(word as i64);
        }

        let len = (u64::BITS - word.leading_zeros()).div_ceil(8);
        write.write_var_int(&VarInt(len as i32))?;
        write.write_slice(&word.to_le_bytes()[..len as usize])
    }

    pub fn decode_with_version(
        read: &mut impl Read,
        version: &JavaMinecraftVersion,
    ) -> Result<Self, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_3 {
            return Self::decode(read);
        }

        let length = Self::checked_len(read.get_var_int()?.0)?;
        let mut bytes = vec![0u8; length];
        read.read_bytes_to_buf(&mut bytes)?;

        let mut array = vec![0i64; length.div_ceil(8)];
        for (word, chunk) in array.iter_mut().zip(bytes.chunks(8)) {
            let mut buf = [0u8; 8];
            buf[..chunk.len()].copy_from_slice(chunk);
            *word = i64::from_le_bytes(buf);
        }
        Ok(Self(array.into_boxed_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_word_light_masks_follow_protocol_version() -> Result<(), Box<dyn std::error::Error>> {
        let masks: [(JavaMinecraftVersion, u64, &[u8]); 3] = [
            (JavaMinecraftVersion::V_26_3, 0x0102_0001, &[4, 1, 0, 2, 1]),
            (JavaMinecraftVersion::V_26_3, 0, &[0]),
            (
                JavaMinecraftVersion::V_26_2,
                0x0102_0001,
                &[1, 0, 0, 0, 0, 1, 2, 0, 1],
            ),
        ];
        for (version, word, expected) in masks {
            let mut bytes = Vec::new();
            BitSet::encode_word_with_version(word, &mut bytes, &version)?;
            assert_eq!(bytes, expected);
            let decoded = BitSet::decode_with_version(&mut bytes.as_slice(), &version)?;
            assert_eq!(decoded.as_u64(), word);
        }
        Ok(())
    }
}
