use pumpkin_protocol::java::client::play::StringProtoArgBehavior;

use crate::context::command_context::CommandContext;
use crate::{
    argument_types::argument_type::{ArgumentType, JavaClientArgumentType},
    errors::command_syntax_error::CommandSyntaxError,
    string_reader::StringReader,
};

pub enum StringArgumentType {
    /// Accepts a single unquoted word.
    SingleWord,

    /// Accepts a quoted or unquoted string.
    QuotablePhrase,

    /// Takes the remaining text from the [`StringReader`] and returns that.
    GreedyPhrase,
}

impl<S: crate::source::CommandSource> ArgumentType<S> for StringArgumentType {
    type Item = String;

    fn parse(&self, reader: &mut StringReader) -> Result<String, CommandSyntaxError> {
        match self {
            Self::SingleWord => Ok(reader.read_unquoted_string()),
            Self::QuotablePhrase => reader.read_string(),
            Self::GreedyPhrase => {
                let text = reader.remaining_part().to_owned();
                reader.set_cursor(reader.total_length());
                Ok(text)
            }
        }
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::String(match self {
            Self::SingleWord => StringProtoArgBehavior::SingleWord,
            Self::QuotablePhrase => StringProtoArgBehavior::QuotablePhrase,
            Self::GreedyPhrase => StringProtoArgBehavior::GreedyPhrase,
        })
    }

    fn examples(&self) -> Vec<String> {
        match self {
            Self::SingleWord => examples!("word", "words_with_underscores"),
            Self::QuotablePhrase => examples!("\"quoted phrase\"", "word", "\"\""),
            Self::GreedyPhrase => examples!("word", "words with spaces", "\"and symbols\""),
        }
    }
}

impl StringArgumentType {
    /// Returns a [`CommandContext`]'s parsed `String` argument as a string slice.
    pub fn get<'a, S: crate::source::CommandSource>(
        context: &'a CommandContext<S>,
        name: &str,
    ) -> Result<&'a str, CommandSyntaxError> {
        Ok(context.get_argument::<String>(name)?.as_str())
    }
}
