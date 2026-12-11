use crate::{
    argument_types::argument_type::{ArgumentType, JavaClientArgumentType},
    errors::command_syntax_error::CommandSyntaxError,
    string_reader::StringReader,
};

/// Represents an argument type parsing a [`bool`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct BoolArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for BoolArgumentType {
    type Item = bool;

    fn parse(&self, reader: &mut StringReader) -> Result<bool, CommandSyntaxError> {
        reader.read_bool()
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Bool
    }

    fn examples(&self) -> Vec<String> {
        examples!("true", "false")
    }
}

impl_copy_get!(BoolArgumentType, bool);
