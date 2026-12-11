use crate::{
    argument_types::{
        argument_type::{ArgumentType, JavaClientArgumentType},
        core::within_or_err,
    },
    errors::{command_syntax_error::CommandSyntaxError, error_types},
    string_reader::StringReader,
};

/// Represents an argument type parsing an [`i64`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct LongArgumentType {
    pub min: i64,
    pub max: i64,
}

impl<S: crate::source::CommandSource> ArgumentType<S> for LongArgumentType {
    type Item = i64;

    fn parse(&self, reader: &mut StringReader) -> Result<i64, CommandSyntaxError> {
        let reader_start = reader.cursor();
        let result = reader.read_long()?;
        within_or_err(
            reader,
            reader_start,
            result,
            self.min,
            self.max,
            &error_types::LONG_TOO_LOW,
            &error_types::LONG_TOO_HIGH,
        )
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Long {
            min: (self.min != i64::MIN).then_some(self.min),
            max: (self.max != i64::MAX).then_some(self.max),
        }
    }

    fn examples(&self) -> Vec<String> {
        examples!("0", "123", "-123")
    }
}

impl_copy_get!(LongArgumentType, i64);

impl LongArgumentType {
    /// Constructs a new [`LongArgumentType`] with no minimum or maximum bounds.
    #[must_use]
    pub const fn any() -> Self {
        Self {
            min: i64::MIN,
            max: i64::MAX,
        }
    }

    /// Constructs a new [`LongArgumentType`] with *only* the specified minimum bound.
    #[must_use]
    pub const fn with_min(min: i64) -> Self {
        Self { min, max: i64::MAX }
    }

    /// Constructs a new [`LongArgumentType`] with *only* the specified maximum bound.
    #[must_use]
    pub const fn with_max(max: i64) -> Self {
        Self { min: i64::MIN, max }
    }

    /// Constructs a new [`LongArgumentType`] with the given bounds.
    #[must_use]
    pub const fn new(min: i64, max: i64) -> Self {
        Self { min, max }
    }
}
