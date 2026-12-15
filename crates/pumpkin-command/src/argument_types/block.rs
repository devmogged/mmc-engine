use pumpkin_data::{Block, BlockStateId, Property, PropertyLookupError, content, translation};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::text::TextComponent;

use crate::{
    argument_types::{
        FromStringReader,
        argument_type::{ArgumentType, JavaClientArgumentType},
        nbt::NbtCompoundArgumentType,
    },
    context::command_context::CommandContext,
    errors::command_syntax_error::CommandSyntaxError,
    errors::error_types::CommandErrorType,
    string_reader::StringReader,
    suggestion::suggestions::{Suggestions, SuggestionsBuilder},
};

pub const ERROR_NO_TAGS_ALLOWED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_TAG_DISALLOWED,
    translation::java::ARGUMENT_BLOCK_TAG_DISALLOWED,
);

pub const INVALID_BLOCK_ERROR_TYPE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_ID_INVALID,
    translation::java::ARGUMENT_BLOCK_ID_INVALID,
);

pub const ERROR_UNKNOWN_PROPERTY: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNKNOWN,
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNKNOWN,
);

pub const ERROR_DUPLICATE_PROPERTY: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_DUPLICATE,
    translation::java::ARGUMENT_BLOCK_PROPERTY_DUPLICATE,
);

pub const ERROR_INVALID_VALUE: CommandErrorType<3> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_INVALID,
    translation::java::ARGUMENT_BLOCK_PROPERTY_INVALID,
);

pub const ERROR_EXPECTED_VALUE: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_NOVALUE,
    translation::java::ARGUMENT_BLOCK_PROPERTY_NOVALUE,
);

pub const ERROR_UNCLOSED_PROPERTIES: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNCLOSED,
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNCLOSED,
);

/// Parsed block state argument matching vanilla `BlockInput`.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockInput {
    pub block: &'static Block,
    pub state_id: BlockStateId,
    pub defined_properties: Vec<Property>,
    custom_properties: Vec<(String, String)>,
    pub nbt: Option<NbtCompound>,
}

impl BlockInput {
    #[must_use]
    pub const fn new(
        block: &'static Block,
        state_id: BlockStateId,
        defined_properties: Vec<Property>,
        nbt: Option<NbtCompound>,
    ) -> Self {
        Self {
            block,
            state_id,
            defined_properties,
            custom_properties: Vec::new(),
            nbt,
        }
    }

    #[must_use]
    pub fn overwrite_defined_properties(&self, state_id: BlockStateId) -> BlockStateId {
        if state_id == self.state_id {
            return state_id;
        }
        if !self.custom_properties.is_empty() {
            return resolve_custom_state(self.block, state_id, &self.custom_properties)
                .unwrap_or(self.state_id);
        }
        self.block
            .apply_properties(state_id, &self.defined_properties)
    }
}

pub(crate) fn parse_nbt_compound(
    reader: &mut StringReader,
) -> Result<Option<NbtCompound>, CommandSyntaxError> {
    if reader.peek() == Some('{') {
        let tag =
            ArgumentType::<crate::source::DummySource>::parse(&NbtCompoundArgumentType, reader)?;
        Ok(Some(tag))
    } else {
        Ok(None)
    }
}

pub(crate) fn read_block_properties<P>(
    reader: &mut StringReader,
    block_id: &str,
    has_property: impl Fn(&str) -> bool,
    property_key: impl Fn(&P) -> &str,
    parse_property: impl Fn(&str, &str) -> Result<P, PropertyLookupError>,
) -> Result<Vec<P>, CommandSyntaxError> {
    reader.skip();
    reader.skip_whitespace();
    let mut defined = Vec::new();

    while reader.can_read_char() && reader.peek() != Some(']') {
        reader.skip_whitespace();
        let key_start = reader.cursor();
        let key = reader.read_string()?;

        if !has_property(&key) {
            reader.set_cursor(key_start);
            return Err(ERROR_UNKNOWN_PROPERTY.create(
                reader,
                TextComponent::text(block_id.to_string()),
                TextComponent::text(key),
            ));
        }

        if defined.iter().any(|property| property_key(property) == key) {
            reader.set_cursor(key_start);
            return Err(ERROR_DUPLICATE_PROPERTY.create(
                reader,
                TextComponent::text(key),
                TextComponent::text(block_id.to_string()),
            ));
        }

        reader.skip_whitespace();
        if reader.peek() != Some('=') {
            return Err(ERROR_EXPECTED_VALUE.create(
                reader,
                TextComponent::text(key),
                TextComponent::text(block_id.to_string()),
            ));
        }
        reader.skip();
        reader.skip_whitespace();

        let val_start = reader.cursor();
        let raw_value = reader.read_string()?;
        let prop = match parse_property(&key, &raw_value) {
            Ok(prop) => prop,
            Err(PropertyLookupError::UnknownProperty) => {
                reader.set_cursor(key_start);
                return Err(ERROR_UNKNOWN_PROPERTY.create(
                    reader,
                    TextComponent::text(block_id.to_string()),
                    TextComponent::text(key),
                ));
            }
            Err(PropertyLookupError::InvalidValue) => {
                reader.set_cursor(val_start);
                return Err(ERROR_INVALID_VALUE.create(
                    reader,
                    TextComponent::text(block_id.to_string()),
                    TextComponent::text(raw_value),
                    TextComponent::text(key),
                ));
            }
        };
        defined.push(prop);

        reader.skip_whitespace();
        if reader.can_read_char() {
            if reader.peek() != Some(',') {
                if reader.peek() != Some(']') {
                    return Err(ERROR_UNCLOSED_PROPERTIES.create(reader));
                }
                break;
            }
            reader.skip();
        }
    }

    if reader.can_read_char() {
        reader.skip();
        Ok(defined)
    } else {
        Err(ERROR_UNCLOSED_PROPERTIES.create(reader))
    }
}

pub(crate) fn parse_block_input(
    reader: &mut StringReader,
    allow_nbt: bool,
) -> Result<BlockInput, CommandSyntaxError> {
    let initial_cursor = reader.cursor();
    parse_block_input_inner(reader, allow_nbt).inspect_err(|_| reader.set_cursor(initial_cursor))
}

fn parse_block_input_inner(
    reader: &mut StringReader,
    allow_nbt: bool,
) -> Result<BlockInput, CommandSyntaxError> {
    let (block, id) = read_block(reader)?;
    read_block_input(reader, block, &id, allow_nbt)
}

pub(crate) fn read_block(
    reader: &mut StringReader,
) -> Result<(&'static Block, String), CommandSyntaxError> {
    if reader.peek() == Some('#') {
        return Err(ERROR_NO_TAGS_ALLOWED.create(reader));
    }

    let id_start = reader.cursor();
    let id = Identifier::from_reader(reader)?;
    let id_str = id.to_string();
    let Some(block) = Block::from_name(&id_str) else {
        reader.set_cursor(id_start);
        return Err(INVALID_BLOCK_ERROR_TYPE.create(reader, TextComponent::text(id_str)));
    };

    Ok((block, id_str))
}

pub(crate) fn read_block_input(
    reader: &mut StringReader,
    block: &'static Block,
    id: &str,
    allow_nbt: bool,
) -> Result<BlockInput, CommandSyntaxError> {
    if reader.peek() == Some('[') && content::state(block.default_state.id.as_u32()).is_some() {
        let custom_properties = read_custom_block_properties(reader, block, id)?;
        let mut state_id = block.default_state.id;
        if let Some((key, value)) = custom_properties.last() {
            state_id =
                resolve_custom_state(block, state_id, &custom_properties).ok_or_else(|| {
                    ERROR_INVALID_VALUE.create(
                        reader,
                        TextComponent::text(id.to_owned()),
                        TextComponent::text(value.clone()),
                        TextComponent::text(key.clone()),
                    )
                })?;
        }
        return Ok(BlockInput {
            block,
            state_id,
            defined_properties: Vec::new(),
            custom_properties,
            nbt: if allow_nbt {
                parse_nbt_compound(reader)?
            } else {
                None
            },
        });
    }

    let defined_properties = if reader.peek() == Some('[') {
        read_block_properties(
            reader,
            id,
            |key| block.has_property(key),
            |property: &Property| property.key_str(),
            |key, value| block.parse_property(key, value),
        )?
    } else {
        Vec::new()
    };

    let state_id = block.apply_properties(block.default_state.id, &defined_properties);
    let nbt = if allow_nbt {
        parse_nbt_compound(reader)?
    } else {
        None
    };

    Ok(BlockInput::new(block, state_id, defined_properties, nbt))
}

pub(crate) fn read_custom_block_properties(
    reader: &mut StringReader,
    block: &Block,
    id: &str,
) -> Result<Vec<(String, String)>, CommandSyntaxError> {
    let states = || {
        block
            .states
            .iter()
            .filter_map(|state| content::state(state.id.as_u32()))
    };
    read_block_properties(
        reader,
        id,
        |key| states().any(|state| state.properties.contains_key(key)),
        |(key, _): &(String, String)| key,
        |key, value| {
            states()
                .any(|state| state.properties.get(key).is_some_and(|v| v == value))
                .then(|| (key.to_owned(), value.to_owned()))
                .ok_or(PropertyLookupError::InvalidValue)
        },
    )
}

fn resolve_custom_state(
    block: &Block,
    base: BlockStateId,
    overrides: &[(String, String)],
) -> Option<BlockStateId> {
    let entry = content::state(base.as_u32()).filter(|state| state.block.id == block.id)?;
    if !overrides
        .iter()
        .all(|(key, _)| entry.properties.contains_key(key))
    {
        return None;
    }
    content::state_from_properties(
        block,
        entry.properties.iter().map(|(key, base_value)| {
            let value = overrides
                .iter()
                .find_map(|(name, value)| (name.as_str() == key.as_str()).then_some(value.as_str()))
                .unwrap_or_else(|| base_value.as_str());
            (key.as_str(), value)
        }),
    )
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct BlockArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for BlockArgumentType {
    type Item = BlockInput;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        parse_block_input(reader, true)
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::BlockState
    }

    fn examples(&self) -> Vec<String> {
        examples!("stone", "minecraft:stone", "stone[foo=bar]", "foo{bar=baz}")
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        builder.build()
    }
}

impl BlockArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<BlockInput, CommandSyntaxError> {
        Ok(context.get_argument::<BlockInput>(name)?.clone())
    }
}
