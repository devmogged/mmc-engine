use crate::{
    argument_types::{
        argument_type::{ArgumentType, JavaClientArgumentType},
        core::within_or_err,
    },
    errors::{command_syntax_error::CommandSyntaxError, error_types},
    string_reader::StringReader,
};

/// Represents an argument type parsing an [`i32`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct IntegerArgumentType {
    pub min: i32,
    pub max: i32,
}

impl<S: crate::source::CommandSource> ArgumentType<S> for IntegerArgumentType {
    type Item = i32;

    fn parse(&self, reader: &mut StringReader) -> Result<i32, CommandSyntaxError> {
        let reader_start = reader.cursor();
        let result = reader.read_int()?;
        within_or_err(
            reader,
            reader_start,
            result,
            self.min,
            self.max,
            &error_types::INTEGER_TOO_LOW,
            &error_types::INTEGER_TOO_HIGH,
        )
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Integer {
            min: (self.min != i32::MIN).then_some(self.min),
            max: (self.max != i32::MAX).then_some(self.max),
        }
    }

    fn examples(&self) -> Vec<String> {
        examples!("0", "123", "-123")
    }
}

impl_copy_get!(IntegerArgumentType, i32);

impl IntegerArgumentType {
    /// Constructs a new [`IntegerArgumentType`] with no minimum or maximum bounds.
    #[must_use]
    pub const fn any() -> Self {
        Self {
            min: i32::MIN,
            max: i32::MAX,
        }
    }

    /// Constructs a new [`IntegerArgumentType`] with *only* the specified minimum bound.
    #[must_use]
    pub const fn with_min(min: i32) -> Self {
        Self { min, max: i32::MAX }
    }

    /// Constructs a new [`IntegerArgumentType`] with *only* the specified maximum bound.
    #[must_use]
    pub const fn with_max(max: i32) -> Self {
        Self { min: i32::MIN, max }
    }

    /// Constructs a new [`IntegerArgumentType`] with the given bounds.
    #[must_use]
    pub const fn new(min: i32, max: i32) -> Self {
        Self { min, max }
    }
}
