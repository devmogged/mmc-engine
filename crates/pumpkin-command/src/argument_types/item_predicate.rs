use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag_overlay;
use pumpkin_data::translation;
use pumpkin_util::text::TextComponent;

use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_UNKNOWN_ITEM: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ITEM_ID_INVALID,
    translation::java::ARGUMENT_ITEM_ID_INVALID,
);

pub const ERROR_UNKNOWN_TAG: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_TAG_UNKNOWN,
    translation::java::ARGUMENTS_ITEM_TAG_UNKNOWN,
);

#[derive(Clone)]
pub enum ItemPredicate {
    Item(&'static Item),
    Tag(Vec<u16>),
    Any,
}

impl ItemPredicate {
    #[must_use]
    pub fn test(&self, stack: &ItemStack) -> bool {
        match self {
            Self::Any => true,
            Self::Item(item) => stack.get_item().id == item.id,
            Self::Tag(tag) => tag.contains(&stack.get_item().id),
        }
    }
}

pub struct ItemPredicateArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for ItemPredicateArgumentType {
    type Item = ItemPredicate;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        if reader.peek() == Some('#') {
            reader.skip();
            let start = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric() || c == '_' || c == ':' || c == '/' || c == '.' || c == '-' {
                    reader.skip();
                } else {
                    break;
                }
            }
            let tag_str = &reader.string()[start..reader.cursor()];
            let normalized = if tag_str.contains(':') {
                tag_str.to_string()
            } else {
                format!("minecraft:{tag_str}")
            };
            let Some(items) = tag_overlay::item_tag_ids(&normalized) else {
                return Err(ERROR_UNKNOWN_TAG.create(reader, TextComponent::text(normalized)));
            };

            skip_components_and_nbt(reader);

            Ok(ItemPredicate::Tag(items))
        } else {
            let start = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric()
                    || c == '_'
                    || c == ':'
                    || c == '/'
                    || c == '.'
                    || c == '-'
                    || c == '*'
                {
                    reader.skip();
                } else {
                    break;
                }
            }
            let item_str = &reader.string()[start..reader.cursor()];
            if item_str == "*" {
                return Ok(ItemPredicate::Any);
            }

            let normalized = if item_str.contains(':') {
                item_str.to_string()
            } else {
                format!("minecraft:{item_str}")
            };
            let stripped = normalized.strip_prefix("minecraft:").unwrap_or(&normalized);

            let item = Item::from_registry_key(&normalized)
                .or_else(|| Item::from_registry_key(stripped))
                .ok_or_else(|| {
                    ERROR_UNKNOWN_ITEM.create(reader, TextComponent::text(normalized))
                })?;

            skip_components_and_nbt(reader);

            Ok(ItemPredicate::Item(item))
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::ItemPredicate
    }

    fn examples(&self) -> Vec<String> {
        vec![
            "stick".to_string(),
            "minecraft:stick".to_string(),
            "#stick".to_string(),
            "#stick{foo:'bar'}".to_string(),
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

fn skip_components_and_nbt(reader: &mut StringReader) {
    if reader.peek() == Some('[') {
        reader.skip();
        let mut depth = 1;
        while reader.can_read_char() && depth > 0 {
            match reader.read() {
                Some('[') => depth += 1,
                Some(']') => depth -= 1,
                _ => {}
            }
        }
    }
    if reader.peek() == Some('{') {
        reader.skip();
        let mut depth = 1;
        while reader.can_read_char() && depth > 0 {
            match reader.read() {
                Some('{') => depth += 1,
                Some('}') => depth -= 1,
                _ => {}
            }
        }
    }
}

impl ItemPredicateArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<ItemPredicate, CommandSyntaxError> {
        Ok(context.get_argument::<ItemPredicate>(name)?.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::DummySource;
    use std::collections::HashMap;

    #[test]
    #[expect(clippy::unwrap_used, reason = "fixture assertions")]
    fn item_predicates_resolve_effective_tags() {
        let parse = |input| {
            ArgumentType::<DummySource>::parse(
                &ItemPredicateArgumentType,
                &mut StringReader::new(input),
            )
        };
        let stick = ItemStack::new(1, &Item::STICK);
        let stone = ItemStack::new(1, &Item::STONE);
        let axe = ItemStack::new(1, &Item::IRON_AXE);
        assert!(parse("#axes").unwrap().test(&axe));

        tag_overlay::set_item_tags(Some(HashMap::from([
            ("test:runtime".to_owned(), vec![Item::STICK.id]),
            ("test:empty".to_owned(), vec![]),
            ("minecraft:axes".to_owned(), vec![Item::STONE.id]),
        ])));
        let runtime = parse("#test:runtime").unwrap();
        assert!(runtime.test(&stick));
        assert!(!runtime.test(&stone));
        assert!(!parse("#test:empty").unwrap().test(&stick));
        assert!(matches!(parse("#test:unknown"), Err(err) if err.is(&ERROR_UNKNOWN_TAG)));
        let replaced = parse("#axes").unwrap();
        assert!(replaced.test(&stone));
        assert!(!replaced.test(&axe));

        tag_overlay::set_item_tags(Some(HashMap::from([(
            "test:runtime".to_owned(),
            vec![Item::STONE.id],
        )])));
        let reloaded = parse("#test:runtime").unwrap();
        assert!(reloaded.test(&stone));
        assert!(!reloaded.test(&stick));
        assert!(matches!(parse("#axes"), Err(err) if err.is(&ERROR_UNKNOWN_TAG)));
        tag_overlay::set_item_tags(None);
    }
}
