use pumpkin_util::math::bounds::{DoubleBounds, IntBounds};

use crate::{
    argument_types::{
        FromStringReader,
        argument_type::{ArgumentType, JavaClientArgumentType},
    },
    errors::command_syntax_error::CommandSyntaxError,
    string_reader::StringReader,
};

/// Parses an inclusive range of `i32`s that can be represented in the following ways:
/// - `value`: Only includes the integer `value`.
/// - `min..`: All integers above or equal to `min`.
/// - `..max`: All integers below or equal to `max`.
/// - `min..max`: All integers that are between `min` and `max`, inclusive. Mathematically representable as `[min, max]`.
pub struct IntRangeArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for IntRangeArgumentType {
    type Item = IntBounds;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        IntBounds::from_reader(reader)
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::IntRange
    }

    fn examples(&self) -> Vec<String> {
        examples!("8", "2..", "..-3", "-4..5")
    }
}

impl_copy_get!(IntRangeArgumentType, IntBounds);

/// Parses an inclusive range of `f64`s that can be represented in the following ways:
/// - `value`: Only includes the number `value`.
/// - `min..`: All numbers above or equal to `min`.
/// - `..max`: All numbers below or equal to `max`.
/// - `min..max`: All numbers that are between `min` and `max`, inclusive. Mathematically representable as `[min, max]`.
pub struct FloatRangeArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for FloatRangeArgumentType {
    type Item = DoubleBounds;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        DoubleBounds::from_reader(reader)
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::FloatRange
    }

    fn examples(&self) -> Vec<String> {
        examples!("8", "8.0", "5..", "..-3.8", "-4.2..5", "0.1..0.2")
    }
}

impl_copy_get!(FloatRangeArgumentType, DoubleBounds);
