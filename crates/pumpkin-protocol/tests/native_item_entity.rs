use pumpkin_data::{
    Block,
    content::{BlockDefinition, Registry, StateDefinition, StatePredicates},
    data_component::DataComponent,
    data_component_impl::{BlockEntityDataImpl, ItemModelImpl},
    item::Item,
    item_stack::ItemStack,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use std::{borrow::Cow, error::Error, io::Cursor, sync::Arc};

fn variant(name: &str) -> BlockDefinition {
    BlockDefinition {
        name: name.into(),
        display_name: name.into(),
        entity: Some(name.into()),
        item_carrier: &Item::PAPER,
        item_alias: None,
        item_components: Vec::new(),
        material: None,
        fire: None,
        experience: None,
        lazy_entity: false,
        states: vec![StateDefinition {
            properties: Arc::default(),
            physical: Block::STONE.default_state,
            luminance: None,
            face_support: None,
            connections: None,
            predicates: StatePredicates::default(),
            water_fill: None,
            random_ticks: false,
            carrier: Block::NOTE_BLOCK.default_state.id,
            carrier_replacement: None,
            shape: Vec::new(),
        }],
    }
}

fn round_trip(stack: ItemStack) -> Result<ItemStack, Box<dyn Error>> {
    let mut bytes = Vec::new();
    ItemStackSerializer::from(stack).write(&mut bytes)?;
    Ok(ItemStackSerializer::read(&mut Cursor::new(bytes))?
        .0
        .into_owned())
}

#[test]
fn variants_share_only_the_declared_portable_entity_type() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let mut dyed = variant("test:dyed");
    let mut nbt = NbtCompound::new();
    nbt.put_string("id", "test:cell".into());
    dyed.item_components.push((
        DataComponent::BlockEntityData,
        Box::new(BlockEntityDataImpl { nbt: nbt.clone() }),
    ));
    Registry::open(&temp.path().join("ids"), &[variant("test:cell"), dyed], &[])?.install()?;

    let item = Item::from_registry_key("test:dyed").ok_or("missing item")?;
    let mut stack = ItemStack::new(1, item);
    assert!(round_trip(stack.clone())?.patch.is_empty());
    nbt.put_long("amount", 731);
    stack.set_data_component(BlockEntityDataImpl { nbt: nbt.clone() });
    let result = round_trip(stack)?;
    assert_eq!(result.item.id, item.id);
    assert_eq!(
        result.get_data_component::<BlockEntityDataImpl>(),
        Some(&BlockEntityDataImpl { nbt })
    );

    // A different registered entity in the same namespace cannot select its own type.
    let mut carrier = ItemStack::new(1, &Item::PAPER);
    carrier.set_data_component(ItemModelImpl {
        id: Cow::Borrowed("test:dyed"),
    });
    let mut payload = NbtCompound::new();
    payload.put_string("id", "test:dyed".into());
    let mut wire = NbtCompound::new();
    wire.put_string("id", "minecraft:barrel".into());
    wire.put_compound("moddedmc:native_block_entity_data", payload);
    carrier.set_data_component(BlockEntityDataImpl { nbt: wire.clone() });
    let result = round_trip(carrier)?;
    assert_eq!(
        result.get_data_component::<BlockEntityDataImpl>(),
        Some(&BlockEntityDataImpl { nbt: wire })
    );
    Ok(())
}
