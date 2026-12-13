use super::BlockEntity;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
pub struct SkullData {
    pub note_block_sound: Option<String>,
    pub profile: Option<NbtCompound>,
    pub custom_name: Option<String>,
}

type SkullDataSlot = OnceLock<Box<Mutex<SkullData>>>;

pub struct SkullBlockEntity {
    pub position: BlockPos,
    data: SkullDataSlot,
}

impl BlockEntity for SkullBlockEntity {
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
        let note_block_sound = nbt.get_string("note_block_sound").map(ToString::to_string);
        let profile = nbt.get_compound("profile").cloned();
        let custom_name = nbt
            .get_string("custom_name")
            .or_else(|| nbt.get_string("CustomName"))
            .map(ToString::to_string);
        let data = OnceLock::new();
        if note_block_sound.is_some() || profile.is_some() || custom_name.is_some() {
            let _ = data.set(Box::new(Mutex::new(SkullData {
                note_block_sound,
                profile,
                custom_name,
            })));
        }
        Self { position, data }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let Some(lock) = self.data.get() else {
            return;
        };
        if let Ok(data) = lock.lock() {
            if let Some(sound) = data.note_block_sound.as_ref() {
                nbt.put_string("note_block_sound", sound.clone());
            }
            if let Some(prof) = data.profile.as_ref() {
                nbt.put_compound("profile", prof.clone());
            }
            if let Some(name) = data.custom_name.as_ref() {
                nbt.put_string("custom_name", name.clone());
            }
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Some(lock) = self.data.get()
            && let Ok(data) = lock.try_lock()
        {
            if let Some(ref sound) = data.note_block_sound {
                nbt.put_string("note_block_sound", sound.clone());
            }
            if let Some(ref prof) = data.profile {
                nbt.put_compound("profile", prof.clone());
            }
            if let Some(ref name) = data.custom_name {
                nbt.put_string("custom_name", name.clone());
            }
        }
        Some(nbt)
    }

    fn collect_item_components(&self, stack: &mut pumpkin_data::item_stack::ItemStack) {
        let Some(lock) = self.data.get() else {
            return;
        };
        if let Ok(data) = lock.lock() {
            if let Some(sound) = data.note_block_sound.as_ref() {
                stack.set_data_component(pumpkin_data::data_component_impl::NoteBlockSoundImpl {
                    sound: sound.clone(),
                });
            }
            if let Some(prof) = data.profile.as_ref()
                && let Some(profile) = pumpkin_data::data_component_impl::ProfileImpl::read_data(
                    &pumpkin_nbt::tag::NbtTag::Compound(prof.clone()),
                )
            {
                stack.set_data_component(profile);
            }
            if let Some(name) = data.custom_name.as_ref() {
                stack.set_data_component(pumpkin_data::data_component_impl::CustomNameImpl {
                    name: pumpkin_util::text::TextComponent::text(name.clone()),
                });
            }
        }
    }

    fn apply_item_components(&self, stack: &pumpkin_data::item_stack::ItemStack) {
        let sound = stack
            .get_data_component::<pumpkin_data::data_component_impl::NoteBlockSoundImpl>()
            .map(|s| s.sound.clone());
        let profile = stack
            .get_data_component::<pumpkin_data::data_component_impl::ProfileImpl>()
            .and_then(|profile| {
                use pumpkin_data::data_component_impl::DataComponentImpl;
                match profile.write_data() {
                    pumpkin_nbt::tag::NbtTag::Compound(prof) => Some(prof),
                    _ => None,
                }
            });
        let custom_name = stack
            .get_data_component::<pumpkin_data::data_component_impl::CustomNameImpl>()
            .map(|c| c.name.clone().get_text());
        if sound.is_none() && profile.is_none() && custom_name.is_none() {
            return;
        }
        let mut data = self
            .data
            .get_or_init(|| Box::new(Mutex::new(SkullData::default())))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sound) = sound {
            data.note_block_sound = Some(sound);
        }
        if let Some(prof) = profile {
            data.profile = Some(prof);
        }
        if let Some(name) = custom_name {
            data.custom_name = Some(name);
        }
    }

    fn bedrock_block_actor_data(
        &self,
        state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        use pumpkin_data::{
            Block, BlockState,
            block_properties::{SkeletonSkullLikeProperties, SkeletonWallSkullLikeProperties},
        };

        let (block, _) = BlockState::from_id_with_block(state_id);
        let skull_type: i8 = if block == &Block::WITHER_SKELETON_SKULL
            || block == &Block::WITHER_SKELETON_WALL_SKULL
        {
            1
        } else if block == &Block::ZOMBIE_HEAD || block == &Block::ZOMBIE_WALL_HEAD {
            2
        } else if block == &Block::PLAYER_HEAD || block == &Block::PLAYER_WALL_HEAD {
            3
        } else if block == &Block::CREEPER_HEAD || block == &Block::CREEPER_WALL_HEAD {
            4
        } else if block == &Block::DRAGON_HEAD || block == &Block::DRAGON_WALL_HEAD {
            5
        } else if block == &Block::PIGLIN_HEAD || block == &Block::PIGLIN_WALL_HEAD {
            6
        } else {
            0
        };

        let is_wall = block == &Block::SKELETON_WALL_SKULL
            || block == &Block::WITHER_SKELETON_WALL_SKULL
            || block == &Block::ZOMBIE_WALL_HEAD
            || block == &Block::PLAYER_WALL_HEAD
            || block == &Block::CREEPER_WALL_HEAD
            || block == &Block::DRAGON_WALL_HEAD
            || block == &Block::PIGLIN_WALL_HEAD;

        let (rotation, powered) = if is_wall {
            let props = SkeletonWallSkullLikeProperties::from_state_id(state_id);
            (0.0, props.powered)
        } else if block == &Block::SKELETON_SKULL
            || block == &Block::WITHER_SKELETON_SKULL
            || block == &Block::ZOMBIE_HEAD
            || block == &Block::PLAYER_HEAD
            || block == &Block::CREEPER_HEAD
            || block == &Block::DRAGON_HEAD
            || block == &Block::PIGLIN_HEAD
        {
            let props = SkeletonSkullLikeProperties::from_state_id(state_id);
            (f32::from(props.rotation) * 22.5, props.powered)
        } else {
            (0.0, false)
        };

        Some(
            super::bedrock::BedrockBlockActorBuilder::new("Skull", self.position)
                .put_byte("SkullType", skull_type)
                .put_float("Rotation", rotation)
                .put_bool("DoingAnimation", powered)
                .put_int("MouthTickCount", 0)
                .finish(),
        )
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SkullBlockEntity {
    pub const ID: &'static str = "minecraft:skull";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            data: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn note_block_sound(&self) -> Option<String> {
        self.data.get().and_then(|lock| {
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .note_block_sound
                .clone()
        })
    }

    #[must_use]
    pub fn try_note_block_sound(&self) -> Option<String> {
        self.data.get().and_then(|lock| {
            lock.try_lock()
                .ok()
                .and_then(|g| g.note_block_sound.clone())
        })
    }
}
