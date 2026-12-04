//! A custom block entity carried in ordinary item custom data.
use pumpkin_data::{
    Block,
    data_component_impl::{CustomDataImpl, MaxStackSizeImpl},
    item_stack::ItemStack,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;

use super::create_block_entity_for_state;

pub const KEY: &str = "pumpkin:portable_block_entity";

/// Serialize a saved entity into its matching custom block item.
pub fn attach(stack: &mut ItemStack, mut saved: NbtCompound) -> bool {
    if stack.item_count != 1 {
        return false;
    }
    let Some(block) = Block::from_item_id(stack.item.id) else {
        return false;
    };
    let Some(entry) = pumpkin_data::content::state(block.default_state.id.as_u32()) else {
        return false;
    };
    let Some(expected) = entry.entity else {
        return false;
    };
    if !strip_coordinates(&mut saved, expected) {
        return false;
    }
    let mut data = stack
        .get_data_component::<CustomDataImpl>()
        .map(|component| component.data.clone())
        .unwrap_or_default();
    if data.child_tags.contains_key(KEY) {
        return false;
    }
    data.put_compound(KEY, saved);
    stack.set_data_component(CustomDataImpl::new(data));
    stack.set_data_component(MaxStackSizeImpl { size: 1 });
    true
}

#[must_use]
pub fn has_marker(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<CustomDataImpl>()
        .is_some_and(|data| data.data.child_tags.contains_key(KEY))
}

/// Validate the item against the actual destination state and relocate its metadata.
#[must_use]
pub fn placement_data(
    stack: &ItemStack,
    state: pumpkin_data::BlockStateId,
    pos: BlockPos,
) -> Option<NbtCompound> {
    if stack.item_count != 1 || pumpkin_data::content::state(state.as_u32()).is_none() {
        return None;
    }
    let mut saved = stack
        .get_data_component::<CustomDataImpl>()?
        .data
        .get_compound(KEY)?
        .clone();
    let prototype = create_block_entity_for_state(state, pos)?;
    if !strip_coordinates(&mut saved, prototype.resource_location()) {
        return None;
    }
    saved.put_int("x", pos.0.x);
    saved.put_int("y", pos.0.y);
    saved.put_int("z", pos.0.z);
    Some(saved)
}

fn strip_coordinates(saved: &mut NbtCompound, expected: &str) -> bool {
    if saved.get_string("id") != Some(expected) {
        return false;
    }
    for coordinate in ["x", "y", "z"] {
        saved.child_tags.remove(coordinate);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_payload_preserves_contents_and_rejects_wrong_type() {
        let mut saved = NbtCompound::new();
        saved.put_string("id", "test:station".into());
        saved.put_int("x", 5);
        saved.put_int("y", 6);
        saved.put_int("z", 7);
        let mut contents = NbtCompound::new();
        contents.put_int("count", 32);
        saved.put_compound("contents", contents.clone());
        let before = saved.clone();
        assert!(!strip_coordinates(&mut saved, "test:other"));
        assert_eq!(saved, before);
        assert!(strip_coordinates(&mut saved, "test:station"));
        assert_eq!(saved.get_compound("contents"), Some(&contents));
        assert_eq!(saved.get_string("id"), Some("test:station"));
        assert!(!saved.child_tags.contains_key("x"));
        assert!(!saved.child_tags.contains_key("y"));
        assert!(!saved.child_tags.contains_key("z"));
    }
}
