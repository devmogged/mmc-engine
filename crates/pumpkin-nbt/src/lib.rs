//! Reading, writing, and manipulating Minecraft's Named Binary Tag (NBT) data.
//!
//! The crate supports the standard Java Edition representation, unnamed network
//! NBT, Bedrock network NBT, and gzip-compressed NBT. Data is handled directly
//! via [`Nbt`], [`NbtCompound`], and [`NbtTag`].

#![deny(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::{
    io::{self, Write},
    ops::Deref,
};

use bytes::Bytes;
use deserializer::NbtReadHelper;
use serializer::{NbtWriteHelper, NbtWriteHelperBedrock, NbtWriteHelperJava};
use tag::NbtTag;
use thiserror::Error;

/// CESU-8 string conversion helpers.
pub mod cesu8;
/// Compound-tag storage and construction helpers.
pub mod compound;
/// Low-level NBT deserialization support.
pub mod deserializer;
/// Reading and writing gzip-compressed NBT.
pub mod nbt_compress;
/// Integration with Pumpkin's dynamic codec operations.
pub mod nbt_ops;
/// Low-level NBT serialization support.
pub mod serializer;
/// The individual NBT tag types.
pub mod tag;

pub use compound::NbtCompound;

// This NBT crate is inspired from CrabNBT

/// Numeric identifier for an end tag.
pub const END_ID: u8 = 0x00;
/// Numeric identifier for a byte tag.
pub const BYTE_ID: u8 = 0x01;
/// Numeric identifier for a short tag.
pub const SHORT_ID: u8 = 0x02;
/// Numeric identifier for an integer tag.
pub const INT_ID: u8 = 0x03;
/// Numeric identifier for a long tag.
pub const LONG_ID: u8 = 0x04;
/// Numeric identifier for a float tag.
pub const FLOAT_ID: u8 = 0x05;
/// Numeric identifier for a double tag.
pub const DOUBLE_ID: u8 = 0x06;
/// Numeric identifier for a byte-array tag.
pub const BYTE_ARRAY_ID: u8 = 0x07;
/// Numeric identifier for a string tag.
pub const STRING_ID: u8 = 0x08;
/// Numeric identifier for a list tag.
pub const LIST_ID: u8 = 0x09;
/// Numeric identifier for a compound tag.
pub const COMPOUND_ID: u8 = 0x0A;
/// Numeric identifier for an integer-array tag.
pub const INT_ARRAY_ID: u8 = 0x0B;
/// Numeric identifier for a long-array tag.
pub const LONG_ARRAY_ID: u8 = 0x0C;

/// Maximum number of elements accepted when decoding a list or array.
pub const MAX_ARRAY_LENGTH: usize = 512_000;
/// Maximum nesting depth allowed when decoding NBT compound or list tags.
pub const MAX_NBT_DEPTH: usize = 512;

/// Errors produced while reading, writing, or converting NBT data.
#[derive(Error, Debug)]
pub enum Error {
    /// The root tag was not a compound tag and contains the reported tag ID.
    #[error("The root tag of the NBT file is not a compound tag. Received tag id: {0}")]
    NoRootCompound(u8),
    /// A tag ID not defined by the NBT format was encountered.
    #[error("Encountered an unknown NBT tag id: {0}.")]
    UnknownTagId(u8),
    /// A Java CESU-8 string could not be decoded.
    #[error("Failed to Cesu 8 Decode")]
    Cesu8DecodingError,
    /// A string could not be decoded as UTF-8.
    #[error("Failed to UTF-8 Decode")]
    Utf8DecodingError,
    /// Serde reported an invalid value or serializer state.
    #[error("Serde error: {0}")]
    SerdeError(String),
    /// The requested Rust type has no NBT representation.
    #[error("NBT doesn't support this type: {0}")]
    UnsupportedType(String),
    /// The underlying reader or writer returned an I/O error.
    #[error("NBT reading was cut short: {0}")]
    Incomplete(io::Error),
    /// A list or array declared a negative element count.
    #[error("Negative list length: {0}")]
    NegativeLength(i32),
    /// A string, list, or array exceeded the supported length.
    #[error("Length too large: {0}")]
    LargeLength(usize),
    /// A Bedrock variable-length integer exceeded its maximum encoded size.
    #[error("Failed to decode varint - value too large")]
    VarIntTooLarge,
    /// A Bedrock variable-length long exceeded its maximum encoded size.
    #[error("Failed to decode varlong - value too large")]
    VarLongTooLarge,
    /// NBT nesting depth exceeded the maximum allowed limit.
    #[error("NBT depth exceeded maximum allowed limit")]
    MaxDepthExceeded,
    /// A list tag specified an invalid element tag type.
    #[error("Invalid element tag type for list: {0}")]
    InvalidListTag(u8),
    /// A strict document contains the same key twice in a compound.
    #[error("Duplicate compound key in strict NBT document")]
    DuplicateCompoundKey,
    /// A strict document has unconsumed bytes after the root compound.
    #[error("Trailing bytes after strict NBT document")]
    TrailingData,
}

/// A complete NBT document containing a named root compound.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Nbt {
    /// Name stored alongside the root compound.
    pub name: String,
    /// Root compound containing the document's tags.
    pub root_tag: NbtCompound,
}

impl Nbt {
    /// Creates a document from a root name and compound.
    #[must_use]
    pub const fn new(name: String, tag: NbtCompound) -> Self {
        Self {
            name,
            root_tag: tag,
        }
    }

    /// Reads a named NBT document from a format-specific reader.
    ///
    /// Returns [`Error::NoRootCompound`] when the first tag is not a compound.
    pub fn read<'a, R: NbtReadHelper<'a>>(reader: &mut R) -> Result<Self, Error> {
        let tag_type_id = reader.get_u8()?;

        if tag_type_id != COMPOUND_ID {
            return Err(Error::NoRootCompound(tag_type_id));
        }

        Ok(Self {
            name: reader.get_string()?.into_owned(),
            root_tag: NbtCompound::deserialize_content(reader)?,
        })
    }

    /// Reads exactly one complete named Java NBT document.
    ///
    /// Unlike the compatibility readers, this rejects truncated compounds, duplicate keys,
    /// invalid or oversized lists and trailing bytes. List contents retain their wire shape.
    /// This is for bounded offline inspection, not a replacement for ordinary world loading.
    pub fn read_strict_java(bytes: &[u8]) -> Result<Self, Error> {
        let mut cursor = io::Cursor::new(bytes);
        let nbt = Self::read(&mut deserializer::NbtReadHelperJava::new_strict(&mut cursor))?;
        if cursor.position() != bytes.len() as u64 {
            return Err(Error::TrailingData);
        }
        Ok(nbt)
    }

    /// Reads an NBT document that omits the root compound's name.
    ///
    /// The returned document has an empty [`Self::name`].
    pub fn read_unnamed<'a, R: NbtReadHelper<'a>>(reader: &mut R) -> Result<Self, Error> {
        let tag_type_id = reader.get_u8()?;

        if tag_type_id != COMPOUND_ID {
            return Err(Error::NoRootCompound(tag_type_id));
        }

        Ok(Self {
            name: String::new(),
            root_tag: NbtCompound::deserialize_content(reader)?,
        })
    }

    /// Serializes this document using the Java Edition NBT representation.
    #[must_use]
    pub fn write(self) -> Bytes {
        self.write_java(false)
    }

    /// Serializes like [`Self::write`] with compound keys sorted, so equal documents
    /// always give equal bytes. Compound iteration order is otherwise unspecified.
    #[must_use]
    pub fn write_canonical(self) -> Bytes {
        self.write_java(true)
    }

    fn write_java(self, sorted: bool) -> Bytes {
        let mut bytes = Vec::new();
        let mut writer = NbtWriteHelperJava::new(&mut bytes);
        if writer.write_u8(COMPOUND_ID).is_ok()
            && NbtTag::String(self.name.into())
                .serialize_data(&mut writer)
                .is_ok()
        {
            let _ = self.root_tag.serialize_content_with(&mut writer, sorted);
        }

        bytes.into()
    }

    /// Serializes this document using the Bedrock network NBT representation.
    #[must_use]
    pub fn write_bedrock(self) -> Bytes {
        let mut bytes = Vec::new();
        let mut writer = NbtWriteHelperBedrock::new(&mut bytes);
        if writer.write_u8(COMPOUND_ID).is_ok()
            && NbtTag::String(self.name.into())
                .serialize_data(&mut writer)
                .is_ok()
        {
            let _ = self.root_tag.serialize_content(&mut writer);
        }

        bytes.into()
    }

    /// Writes this document in the Java Edition representation.
    pub fn write_to_writer<W: Write>(self, mut writer: W) -> Result<(), io::Error> {
        writer.write_all(&self.write())?;
        Ok(())
    }

    /// Writes this document in the Bedrock network representation.
    pub fn write_to_writer_bedrock<W: Write>(self, mut writer: W) -> Result<(), io::Error> {
        writer.write_all(&self.write_bedrock())?;
        Ok(())
    }

    /// Serializes this document without the root compound's name.
    #[must_use]
    pub fn write_unnamed(self) -> Bytes {
        let mut bytes = Vec::new();
        let mut writer = NbtWriteHelperJava::new(&mut bytes);

        if writer.write_u8(COMPOUND_ID).is_ok() {
            let _ = self.root_tag.serialize_content(&mut writer);
        }

        bytes.into()
    }

    /// Serializes this document without the root compound's name, sorting compound keys
    /// deterministically at every depth.
    #[must_use]
    pub fn write_unnamed_canonical(self) -> Bytes {
        let mut bytes = Vec::new();
        let mut writer = NbtWriteHelperJava::new(&mut bytes);

        if writer.write_u8(COMPOUND_ID).is_ok() {
            let _ = self.root_tag.serialize_content_with(&mut writer, true);
        }

        bytes.into()
    }

    /// Writes this document without the root compound's name.
    pub fn write_unnamed_to_writer<W: Write>(self, mut writer: W) -> Result<(), io::Error> {
        writer.write_all(&self.write_unnamed())?;
        Ok(())
    }
}

impl Deref for Nbt {
    type Target = NbtCompound;

    fn deref(&self) -> &Self::Target {
        &self.root_tag
    }
}

impl From<NbtCompound> for Nbt {
    fn from(value: NbtCompound) -> Self {
        Self::new(String::new(), value)
    }
}

impl<T> AsRef<T> for Nbt
where
    T: ?Sized,
    <Self as Deref>::Target: AsRef<T>,
{
    fn as_ref(&self) -> &T {
        self.deref().as_ref()
    }
}

impl AsMut<NbtCompound> for Nbt {
    fn as_mut(&mut self) -> &mut NbtCompound {
        &mut self.root_tag
    }
}

#[cfg(test)]
mod strict_document_tests {
    use super::*;

    #[test]
    fn strict_java_does_not_reinterpret_or_accept_incomplete_documents() {
        let empty = [COMPOUND_ID, 0, 0, END_ID];
        assert!(Nbt::read_strict_java(&empty).is_ok());
        assert!(Nbt::read_strict_java(&empty[..3]).is_err());
        assert!(
            Nbt::read(&mut deserializer::NbtReadHelperJava::new(io::Cursor::new(&empty[..3])))
                .is_ok()
        );
        assert!(Nbt::read_strict_java(&[COMPOUND_ID, 0, 0, END_ID, 0]).is_err());
        let duplicate = [
            COMPOUND_ID, 0, 0, BYTE_ID, 0, 1, b'x', 1, BYTE_ID, 0, 1, b'x', 2, END_ID,
        ];
        assert!(matches!(
            Nbt::read_strict_java(&duplicate),
            Err(Error::DuplicateCompoundKey)
        ));
        assert!(
            Nbt::read(&mut deserializer::NbtReadHelperJava::new(io::Cursor::new(&duplicate[..])))
                .is_ok()
        );
        let nested_duplicate = [
            COMPOUND_ID, 0, 0, COMPOUND_ID, 0, 1, b'c',
            BYTE_ID, 0, 1, b'x', 1, BYTE_ID, 0, 1, b'x', 2, END_ID, END_ID,
        ];
        assert!(matches!(
            Nbt::read_strict_java(&nested_duplicate),
            Err(Error::DuplicateCompoundKey)
        ));
        let missing_nested_end = [COMPOUND_ID, 0, 0, COMPOUND_ID, 0, 1, b'c', END_ID];
        assert!(Nbt::read_strict_java(&missing_nested_end).is_err());
        let invalid_list = [
            COMPOUND_ID, 0, 0, LIST_ID, 0, 1, b'x', 99, 0, 0, 0, 0, END_ID,
        ];
        assert!(matches!(
            Nbt::read_strict_java(&invalid_list),
            Err(Error::InvalidListTag(99))
        ));
        let wrapped = [
            COMPOUND_ID, 0, 0, LIST_ID, 0, 1, b'x', COMPOUND_ID, 0, 0, 0, 1,
            BYTE_ID, 0, 0, 1, END_ID, END_ID,
        ];
        let strict = Nbt::read_strict_java(&wrapped).unwrap();
        assert!(matches!(
            strict.get_list("x"),
            Some([NbtTag::Compound(compound)]) if compound.get_byte("") == Some(1)
        ));
    }
}
