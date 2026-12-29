use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::text::TextComponent;
use pumpkin_util::version::JavaMinecraftVersion;
use std::sync::{Mutex, OnceLock};

use super::BlockEntity;

const COMPONENTS: &str = "components";
const CUSTOM_NAME_COMPONENT: &str = "minecraft:custom_name";

type LazyCustomName = OnceLock<Box<Mutex<Option<TextComponent>>>>;

pub struct CopperGolemStatueBlockEntity {
    pub position: BlockPos,
    custom_name: LazyCustomName,
}

impl BlockEntity for CopperGolemStatueBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        // Earlier Pumpkin saves kept the name as plain text under `custom_name`.
        let custom_name = nbt
            .get_compound(COMPONENTS)
            .and_then(|components| components.get(CUSTOM_NAME_COMPONENT))
            .map(TextComponent::from_nbt)
            .or_else(|| {
                nbt.get_string("custom_name")
                    .or_else(|| nbt.get_string("CustomName"))
                    .map(|name| TextComponent::text(name.to_string()))
            });
        let slot = OnceLock::new();
        if custom_name.is_some() {
            let _ = slot.set(Box::new(Mutex::new(custom_name)));
        }
        Self {
            position,
            custom_name: slot,
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(components) = self.components_nbt() {
            nbt.put_compound(COMPONENTS, components);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_nbt(&mut nbt);
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl CopperGolemStatueBlockEntity {
    pub const ID: &'static str = "minecraft:copper_golem_statue";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            custom_name: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn custom_name(&self) -> Option<TextComponent> {
        self.custom_name
            .get()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_custom_name(&self, name: Option<TextComponent>) {
        if name.is_none() && self.custom_name.get().is_none() {
            return;
        }
        let slot = self.custom_name.get_or_init(|| Box::new(Mutex::new(None)));
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = name;
    }

    fn components_nbt(&self) -> Option<NbtCompound> {
        let name = self.custom_name()?;
        let mut components = NbtCompound::new();
        components.put(
            CUSTOM_NAME_COMPONENT,
            name.to_nbt_tag_for_version(&JavaMinecraftVersion::V_26_4),
        );
        Some(components)
    }
}
