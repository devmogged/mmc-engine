use crate::command::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::command::{
    CommandSource, context::command_context::CommandContext,
    errors::command_syntax_error::CommandSyntaxError, string_reader::StringReader,
};
use pumpkin_command::argument_types::FromStringReader;
use pumpkin_util::identifier::Identifier;

/// Parses a function name: `name`, `namespace:name` or a tag such as `#tag`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct FunctionArgumentType;

impl ArgumentType<CommandSource> for FunctionArgumentType {
    type Item = String;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        if reader.peek() == Some('#') {
            reader.skip();
            Ok(format!("#{}", Identifier::from_reader(reader)?))
        } else {
            Ok(Identifier::from_reader(reader)?.to_string())
        }
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Function
    }

    fn examples(&self) -> Vec<String> {
        examples!("foo", "foo:bar", "#tag")
    }
}

impl FunctionArgumentType {
    /// Returns a [`CommandContext`]'s parsed function name as a string slice.
    pub fn get<'a>(context: &'a CommandContext, name: &str) -> Result<&'a str, CommandSyntaxError> {
        Ok(context.get_argument::<String>(name)?.as_str())
    }
}
