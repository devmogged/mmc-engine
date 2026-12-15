use std::collections::HashMap;

use pumpkin_data::tag::{RegistryKey, get_tag_ids};
use pumpkin_data::{Block, BlockStateId, Property, content, translation};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::text::TextComponent;

use crate::argument_types::FromStringReader;
use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::argument_types::block::{
    ERROR_DUPLICATE_PROPERTY, ERROR_EXPECTED_VALUE, ERROR_UNCLOSED_PROPERTIES, parse_nbt_compound,
    read_block, read_block_input, read_custom_block_properties,
};
use crate::argument_types::nbt_path::compare_nbt;
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_UNKNOWN_TAG: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_BLOCK_TAG_UNKNOWN,
    translation::java::ARGUMENTS_BLOCK_TAG_UNKNOWN,
);

#[derive(Clone, Debug, PartialEq)]
pub enum BlockPredicate {
    Block {
        block: &'static Block,
        defined_properties: Vec<Property>,
        nbt: Option<NbtCompound>,
    },
    CustomBlock {
        block: &'static Block,
        properties: Vec<(String, String)>,
        nbt: Option<NbtCompound>,
    },
    Tag {
        block_ids: Vec<u16>,
        properties: HashMap<String, String>,
        nbt: Option<NbtCompound>,
    },
}

impl BlockPredicate {
    /// Tests a block state; `block_entity_nbt` is only called when the predicate has NBT.
    #[must_use]
    pub fn test(
        &self,
        state_id: BlockStateId,
        block_entity_nbt: impl FnOnce() -> Option<NbtCompound>,
    ) -> bool {
        let block = Block::from_state_id(state_id);
        let nbt = match self {
            Self::Block {
                block: expected,
                defined_properties,
                nbt,
            } => {
                if block.id != expected.id {
                    return false;
                }
                if !defined_properties.is_empty() {
                    let Some(state_properties) = block.properties(state_id) else {
                        return false;
                    };
                    let state_properties = state_properties.to_props();
                    if !defined_properties
                        .iter()
                        .all(|prop| state_properties.contains(prop))
                    {
                        return false;
                    }
                }
                nbt
            }
            Self::CustomBlock {
                block: expected,
                properties,
                nbt,
            } => {
                if block.id != expected.id
                    || !content::state(state_id.as_u32()).is_some_and(|state| {
                        properties.iter().all(|(key, value)| {
                            state.properties.get(key).as_deref() == Some(value.as_str())
                        })
                    })
                {
                    return false;
                }
                nbt
            }
            Self::Tag {
                block_ids,
                properties,
                nbt,
            } => {
                let id = block.id.as_u16();
                if !block_ids.contains(&id) {
                    return false;
                }
                if !properties.is_empty() {
                    let all_match = if let Some(state) = content::state(state_id.as_u32()) {
                        properties.iter().all(|(key, value)| {
                            state.properties.get(key).as_deref() == Some(value.as_str())
                        })
                    } else {
                        let Some(state_properties) = block.properties(state_id) else {
                            return false;
                        };
                        let state_properties = state_properties.to_props();
                        properties.iter().all(|(key, value)| {
                            block
                                .parse_property(key, value)
                                .is_ok_and(|prop| state_properties.contains(&prop))
                        })
                    };
                    if !all_match {
                        return false;
                    }
                }
                nbt
            }
        };

        nbt.as_ref().is_none_or(|expected| {
            block_entity_nbt().is_some_and(|actual| {
                compare_nbt(
                    &NbtTag::Compound(expected.clone()),
                    &NbtTag::Compound(actual),
                )
            })
        })
    }

    #[must_use]
    pub const fn requires_nbt(&self) -> bool {
        match self {
            Self::Block { nbt, .. } | Self::CustomBlock { nbt, .. } | Self::Tag { nbt, .. } => {
                nbt.is_some()
            }
        }
    }
}

fn read_vague_properties(
    reader: &mut StringReader,
    tag_id: &str,
) -> Result<HashMap<String, String>, CommandSyntaxError> {
    reader.skip();
    let mut value_start: Option<usize> = None;
    reader.skip_whitespace();
    let mut properties = HashMap::new();

    while reader.can_read_char() && reader.peek() != Some(']') {
        reader.skip_whitespace();
        let key_start = reader.cursor();
        let key = reader.read_string()?;
        if properties.contains_key(&key) {
            reader.set_cursor(key_start);
            return Err(ERROR_DUPLICATE_PROPERTY.create(
                reader,
                TextComponent::text(key),
                TextComponent::text(tag_id.to_string()),
            ));
        }

        reader.skip_whitespace();
        if !reader.can_read_char() || reader.peek() != Some('=') {
            reader.set_cursor(key_start);
            return Err(ERROR_EXPECTED_VALUE.create(
                reader,
                TextComponent::text(key),
                TextComponent::text(tag_id.to_string()),
            ));
        }

        reader.skip();
        reader.skip_whitespace();
        value_start = Some(reader.cursor());
        let value = reader.read_string()?;
        properties.insert(key, value);
        reader.skip_whitespace();
        if reader.can_read_char() {
            value_start = None;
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
        Ok(properties)
    } else {
        if let Some(pos) = value_start {
            reader.set_cursor(pos);
        }
        Err(ERROR_UNCLOSED_PROPERTIES.create(reader))
    }
}

fn parse_tag_predicate(reader: &mut StringReader) -> Result<BlockPredicate, CommandSyntaxError> {
    let initial_cursor = reader.cursor();
    parse_tag_predicate_inner(reader).inspect_err(|_| reader.set_cursor(initial_cursor))
}

fn parse_tag_predicate_inner(
    reader: &mut StringReader,
) -> Result<BlockPredicate, CommandSyntaxError> {
    let tag_start = reader.cursor();
    reader.skip();
    let id = Identifier::from_reader(reader)?;
    let normalized = id.to_string();
    let stripped = normalized.strip_prefix("minecraft:").unwrap_or(&normalized);

    let tag_ids = pumpkin_data::tag_overlay::block_tag_ids(&normalized).or_else(|| {
        get_tag_ids(RegistryKey::Block, &normalized)
            .or_else(|| get_tag_ids(RegistryKey::Block, stripped))
            .map(<[u16]>::to_vec)
    });
    let Some(ids) = tag_ids else {
        reader.set_cursor(tag_start);
        return Err(ERROR_UNKNOWN_TAG.create(reader, TextComponent::text(normalized)));
    };

    let properties = if reader.peek() == Some('[') {
        read_vague_properties(reader, &normalized)?
    } else {
        HashMap::new()
    };
    let nbt = parse_nbt_compound(reader)?;

    Ok(BlockPredicate::Tag {
        block_ids: ids,
        properties,
        nbt,
    })
}

fn parse_concrete_predicate(
    reader: &mut StringReader,
) -> Result<BlockPredicate, CommandSyntaxError> {
    let (block, id) = read_block(reader)?;
    if content::state(block.default_state.id.as_u32()).is_none() {
        let input = read_block_input(reader, block, &id, true)?;
        return Ok(BlockPredicate::Block {
            block,
            defined_properties: input.defined_properties,
            nbt: input.nbt,
        });
    }

    let properties = if reader.peek() == Some('[') {
        read_custom_block_properties(reader, block, &id)?
    } else {
        Vec::new()
    };

    Ok(BlockPredicate::CustomBlock {
        block,
        properties,
        nbt: parse_nbt_compound(reader)?,
    })
}

pub struct BlockPredicateArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for BlockPredicateArgumentType {
    type Item = BlockPredicate;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        if reader.peek() == Some('#') {
            parse_tag_predicate(reader)
        } else {
            let initial_cursor = reader.cursor();
            parse_concrete_predicate(reader).inspect_err(|_| reader.set_cursor(initial_cursor))
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::BlockPredicate
    }

    fn examples(&self) -> Vec<String> {
        vec![
            "stone".to_string(),
            "minecraft:stone".to_string(),
            "stone[foo=bar]".to_string(),
            "#stone".to_string(),
            "#stone[foo=bar]{baz=nbt}".to_string(),
        ]
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        builder.build()
    }
}

impl BlockPredicateArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<BlockPredicate, CommandSyntaxError> {
        Ok(context.get_argument::<BlockPredicate>(name)?.clone())
    }
}
