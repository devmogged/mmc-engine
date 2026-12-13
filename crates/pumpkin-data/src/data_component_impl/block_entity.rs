use super::Digest;
use crate::data_component_impl::DataComponentImpl;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;

#[derive(Clone, Debug, PartialEq)]
pub struct BlockEntityDataImpl {
    pub nbt: NbtCompound,
}
impl BlockEntityDataImpl {
    pub fn read_data(tag: &NbtTag) -> Option<Self> {
        if let NbtTag::Compound(c) = tag {
            Some(Self { nbt: c.clone() })
        } else {
            None
        }
    }
}
impl DataComponentImpl for BlockEntityDataImpl {
    fn write_data(&self) -> NbtTag {
        NbtTag::Compound(self.nbt.clone())
    }
    default_impl!(BlockEntityData);
}

/// Entity NBT carried by an item, e.g. a spawn egg (`TypedEntityData<EntityType<?>>`).
#[derive(Clone, Debug)]
pub struct EntityDataImpl {
    pub entity_type: Option<&'static crate::entity_type::EntityType>,
    pub nbt: Option<NbtCompound>,
}
impl PartialEq for EntityDataImpl {
    fn eq(&self, other: &Self) -> bool {
        if self.get_entity_type().map(|e| e.id) != other.get_entity_type().map(|e| e.id) {
            return false;
        }
        let strip_id = |opt: &Option<NbtCompound>| -> NbtCompound {
            let mut c = opt.clone().unwrap_or_default();
            c.child_tags.remove("id");
            c
        };
        strip_id(&self.nbt) == strip_id(&other.nbt)
    }
}
impl EntityDataImpl {
    #[must_use]
    pub fn get_entity_type(&self) -> Option<&'static crate::entity_type::EntityType> {
        self.entity_type.or_else(|| {
            let id = self.nbt.as_ref()?.get_string("id")?;
            crate::entity_type::EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
        })
    }

    pub fn read_data(tag: &NbtTag) -> Option<Self> {
        let NbtTag::Compound(c) = tag else {
            return None;
        };
        let id = c.get_string("id")?;
        let entity_type =
            crate::entity_type::EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))?;
        let mut nbt = c.clone();
        nbt.child_tags.remove("id");
        Some(Self {
            entity_type: Some(entity_type),
            nbt: (!nbt.is_empty()).then_some(nbt),
        })
    }
}
impl DataComponentImpl for EntityDataImpl {
    fn write_data(&self) -> NbtTag {
        let mut out = self.nbt.clone().unwrap_or_default();
        if let Some(et) = self.get_entity_type() {
            out.put_string("id", format!("minecraft:{}", et.resource_name));
            NbtTag::Compound(out)
        } else if out.is_empty() {
            NbtTag::End
        } else {
            NbtTag::Compound(out)
        }
    }
    default_impl!(EntityData);
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct BucketEntityDataImpl {
    pub nbt: Option<NbtCompound>,
}
#[allow(non_upper_case_globals)]
pub const BucketEntityDataImpl: BucketEntityDataImpl = BucketEntityDataImpl { nbt: None };
impl BucketEntityDataImpl {
    pub fn read_data(data: &NbtTag) -> Option<Self> {
        if let NbtTag::Compound(c) = data {
            Some(Self {
                nbt: Some(c.clone()),
            })
        } else {
            Some(Self { nbt: None })
        }
    }
}
impl DataComponentImpl for BucketEntityDataImpl {
    fn write_data(&self) -> NbtTag {
        NbtTag::Compound(self.nbt.clone().unwrap_or_default())
    }
    default_impl!(BucketEntityData);
}

#[derive(Clone)]
pub struct ContainerImpl {
    pub items: Vec<(u8, crate::item_stack::ItemStack)>,
}
impl PartialEq for ContainerImpl {
    fn eq(&self, other: &Self) -> bool {
        if self.items.len() != other.items.len() {
            return false;
        }
        let mut pairs = self.items.iter().zip(&other.items);
        if pairs.clone().all(|((a, _), (b, _))| a == b) {
            return pairs.all(|((_, a), (_, b))| a.are_equal(b));
        }

        // ItemContainerContents.fromSlots indexes sparse entries by slot. Their
        // order in saved data does not affect the contents seen by a menu.
        let mut left: Vec<_> = self.items.iter().collect();
        let mut right: Vec<_> = other.items.iter().collect();
        left.sort_by_key(|(slot, _)| *slot);
        right.sort_by_key(|(slot, _)| *slot);
        left.into_iter()
            .zip(right)
            .all(|((i, a), (j, b))| i == j && a.are_equal(b))
    }
}
impl Eq for ContainerImpl {}
impl std::fmt::Debug for ContainerImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ContainerImpl")
    }
}
impl ContainerImpl {
    pub fn read_data(tag: &NbtTag) -> Option<Self> {
        let mut items = Vec::new();
        if let NbtTag::List(l) = tag {
            for item_tag in l {
                if let NbtTag::Compound(c) = item_tag
                    && let Some(slot) = c.get_int("slot")
                    && let Some(item_compound) = c.get_compound("item")
                    && let Some(stack) =
                        crate::item_stack::ItemStack::read_item_stack(item_compound)
                {
                    items.push((slot as u8, stack));
                }
            }
        }
        Some(Self { items })
    }
}
impl DataComponentImpl for ContainerImpl {
    fn write_data(&self) -> NbtTag {
        let mut list = Vec::new();
        for (slot, stack) in &self.items {
            let Some(item_compound) = stack.to_nbt() else {
                continue;
            };
            let mut entry = NbtCompound::new();
            entry.put_int("slot", *slot as i32);
            entry.put_compound("item", item_compound);
            list.push(NbtTag::Compound(entry));
        }
        NbtTag::List(list)
    }
    default_impl!(Container);
}

use std::borrow::Cow;

#[derive(Clone, Debug)]
pub struct BlockStateImpl {
    pub properties: Cow<'static, [(Cow<'static, str>, Cow<'static, str>)]>,
}
impl PartialEq for BlockStateImpl {
    fn eq(&self, other: &Self) -> bool {
        let mut self_props = self.properties.to_vec();
        self_props.sort_by(|a, b| a.0.cmp(&b.0));
        let mut other_props = other.properties.to_vec();
        other_props.sort_by(|a, b| a.0.cmp(&b.0));
        self_props == other_props
    }
}
impl Eq for BlockStateImpl {}
impl std::hash::Hash for BlockStateImpl {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let mut props = self.properties.to_vec();
        props.sort_by(|a, b| a.0.cmp(&b.0));
        for (k, v) in props {
            k.hash(state);
            v.hash(state);
        }
    }
}
impl BlockStateImpl {
    pub fn read_data(data: &NbtTag) -> Option<Self> {
        let compound = data.extract_compound()?;
        let mut properties = Vec::new();
        for (key, val) in compound.child_tags.iter() {
            if let Some(s) = val.extract_string() {
                properties.push((Cow::Owned(key.to_string()), Cow::Owned(s.to_string())));
            }
        }
        Some(Self {
            properties: Cow::Owned(properties),
        })
    }
}
impl DataComponentImpl for BlockStateImpl {
    fn write_data(&self) -> NbtTag {
        let mut compound = NbtCompound::new();
        for (k, v) in self.properties.iter() {
            compound.put_string(k.as_ref(), v.to_string());
        }
        NbtTag::Compound(compound)
    }
    fn get_hash(&self) -> i32 {
        let mut digest = Digest::new();
        let mut props = self.properties.to_vec();
        props.sort_by(|a, b| a.0.cmp(&b.0));
        for (k, v) in props {
            digest.update(k.as_ref().as_bytes());
            digest.update(v.as_ref().as_bytes());
        }
        digest.finalize() as i32
    }
    default_impl!(BlockState);
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct BeesImpl {
    pub bees: Vec<NbtTag>,
}
#[allow(non_upper_case_globals)]
pub const BeesImpl: BeesImpl = BeesImpl { bees: Vec::new() };
impl BeesImpl {
    pub fn read_data(data: &NbtTag) -> Option<Self> {
        let bees = if let NbtTag::List(list) = data {
            list.clone()
        } else {
            Vec::new()
        };
        Some(Self { bees })
    }
}
impl DataComponentImpl for BeesImpl {
    fn write_data(&self) -> NbtTag {
        NbtTag::List(self.bees.clone())
    }
    default_impl!(Bees);
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct ContainerLootImpl {
    pub loot_table: String,
    pub seed: i64,
}
impl ContainerLootImpl {
    pub fn read_data(data: &NbtTag) -> Option<Self> {
        let compound = data.extract_compound()?;
        let loot_table = compound.get_string("loot_table")?.to_string();
        let seed = compound.get_long("seed").unwrap_or(0);
        Some(Self { loot_table, seed })
    }
}
impl DataComponentImpl for ContainerLootImpl {
    fn write_data(&self) -> NbtTag {
        let mut compound = NbtCompound::new();
        compound.put_string("loot_table", self.loot_table.clone());
        compound.put_long("seed", self.seed);
        NbtTag::Compound(compound)
    }
    default_impl!(ContainerLoot);
}

#[derive(Clone)]
pub struct SulfurCubeContentImpl {
    pub item: crate::item_stack::ItemStack,
}
impl PartialEq for SulfurCubeContentImpl {
    fn eq(&self, other: &Self) -> bool {
        self.item.are_equal(&other.item)
    }
}
impl Eq for SulfurCubeContentImpl {}
impl std::fmt::Debug for SulfurCubeContentImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SulfurCubeContentImpl")
    }
}
impl SulfurCubeContentImpl {
    pub fn read_data(data: &NbtTag) -> Option<Self> {
        let compound = data.extract_compound()?;
        let item = crate::item_stack::ItemStack::read_item_stack(compound)?;
        Some(Self { item })
    }
}
impl DataComponentImpl for SulfurCubeContentImpl {
    fn write_data(&self) -> NbtTag {
        // Unsaveable item: empty compound, read back as no component.
        NbtTag::Compound(self.item.to_nbt().unwrap_or_default())
    }
    default_impl!(SulfurCubeContent);
}

fn read_sign_messages(list: &[NbtTag]) -> [Cow<'static, str>; 4] {
    std::array::from_fn(|i| {
        list.get(i)
            .and_then(|tag| match tag {
                NbtTag::String(s) => Some(Cow::Owned(s.to_string())),
                NbtTag::Compound(c) => c
                    .get_string("text")
                    .or_else(|| c.get_string("translate"))
                    .map(|s| Cow::Owned(s.to_string())),
                _ => None,
            })
            .unwrap_or(Cow::Borrowed(""))
    })
}

fn write_sign_text(
    messages: &[Cow<'static, str>; 4],
    filtered_messages: Option<&[Cow<'static, str>; 4]>,
    color: crate::dye_color::DyeColor,
    has_glowing_text: bool,
) -> NbtTag {
    let mut compound = NbtCompound::new();
    compound.put_list(
        "messages",
        messages
            .iter()
            .map(|m| NbtTag::String(m.to_string().into()))
            .collect(),
    );
    if let Some(filtered) = filtered_messages {
        compound.put_list(
            "filtered_messages",
            filtered
                .iter()
                .map(|m| NbtTag::String(m.to_string().into()))
                .collect(),
        );
    }
    compound.put_string("color", color.name().to_string());
    compound.put_bool("has_glowing_text", has_glowing_text);
    NbtTag::Compound(compound)
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct SignTextFrontImpl {
    pub messages: [Cow<'static, str>; 4],
    pub filtered_messages: Option<[Cow<'static, str>; 4]>,
    pub color: crate::dye_color::DyeColor,
    pub has_glowing_text: bool,
}
impl Default for SignTextFrontImpl {
    fn default() -> Self {
        Self::DEFAULT
    }
}
impl SignTextFrontImpl {
    pub const DEFAULT: Self = Self {
        messages: [
            Cow::Borrowed(""),
            Cow::Borrowed(""),
            Cow::Borrowed(""),
            Cow::Borrowed(""),
        ],
        filtered_messages: None,
        color: crate::dye_color::DyeColor::Black,
        has_glowing_text: false,
    };

    pub fn read_data(data: &NbtTag) -> Option<Self> {
        let Some(compound) = data.extract_compound() else {
            return Some(Self::DEFAULT);
        };
        let messages = compound
            .get_list("messages")
            .map(|l| read_sign_messages(l))
            .unwrap_or(Self::DEFAULT.messages);
        let filtered_messages = compound
            .get_list("filtered_messages")
            .map(|l| read_sign_messages(l));
        let color = compound
            .get_string("color")
            .and_then(crate::dye_color::DyeColor::by_name)
            .unwrap_or(crate::dye_color::DyeColor::Black);
        let has_glowing_text = compound.get_bool("has_glowing_text").unwrap_or(false);
        Some(Self {
            messages,
            filtered_messages,
            color,
            has_glowing_text,
        })
    }
}
impl DataComponentImpl for SignTextFrontImpl {
    fn write_data(&self) -> NbtTag {
        write_sign_text(
            &self.messages,
            self.filtered_messages.as_ref(),
            self.color,
            self.has_glowing_text,
        )
    }
    default_impl!(SignTextFront);
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct SignTextBackImpl {
    pub messages: [Cow<'static, str>; 4],
    pub filtered_messages: Option<[Cow<'static, str>; 4]>,
    pub color: crate::dye_color::DyeColor,
    pub has_glowing_text: bool,
}
impl Default for SignTextBackImpl {
    fn default() -> Self {
        Self::DEFAULT
    }
}
impl SignTextBackImpl {
    pub const DEFAULT: Self = Self {
        messages: [
            Cow::Borrowed(""),
            Cow::Borrowed(""),
            Cow::Borrowed(""),
            Cow::Borrowed(""),
        ],
        filtered_messages: None,
        color: crate::dye_color::DyeColor::Black,
        has_glowing_text: false,
    };

    pub fn read_data(data: &NbtTag) -> Option<Self> {
        let front = SignTextFrontImpl::read_data(data)?;
        Some(Self {
            messages: front.messages,
            filtered_messages: front.filtered_messages,
            color: front.color,
            has_glowing_text: front.has_glowing_text,
        })
    }
}
impl DataComponentImpl for SignTextBackImpl {
    fn write_data(&self) -> NbtTag {
        write_sign_text(
            &self.messages,
            self.filtered_messages.as_ref(),
            self.color,
            self.has_glowing_text,
        )
    }
    default_impl!(SignTextBack);
}

#[cfg(test)]
mod tests {
    use super::ContainerImpl;
    use crate::{data_component_impl::DamageImpl, item::Item, item_stack::ItemStack};

    #[test]
    fn container_equality_compares_occupied_slots_and_nested_stacks() {
        let mut tool = ItemStack::new(1, &Item::IRON_PICKAXE);
        tool.set_data_component(DamageImpl { damage: 9 });
        let contents = ContainerImpl {
            items: vec![(2, tool), (26, ItemStack::new(5, &Item::DIAMOND))],
        };
        let mut carrier = ItemStack::new(1, &Item::BLUE_SHULKER_BOX);
        carrier.set_data_component(contents.clone());
        assert!(carrier.are_equal(&carrier.clone()));

        let mut changed = contents.clone();
        changed.items.reverse();
        assert_eq!(contents, changed);
        changed.items[0].1.item_count = 4;
        assert_ne!(contents, changed);
        changed.items[0].1.item_count = 5;
        changed.items[0].0 = 25;
        assert_ne!(contents, changed);
        changed.items[0].0 = 26;
        changed.items[1]
            .1
            .set_data_component(DamageImpl { damage: 10 });
        assert_ne!(contents, changed);
    }
}
