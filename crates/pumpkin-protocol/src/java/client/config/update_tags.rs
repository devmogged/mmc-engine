use std::{collections::BTreeMap, io::Write};

use crate::{ClientPacket, WritingError, ser::NetworkWriteExt};

use crate::codec::var_int::VarInt;
use pumpkin_data::{
    packet::clientbound::config::UPDATE_TAGS,
    tag::{RegistryKey, get_registry_key_tags},
};
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;

#[java_packet(UPDATE_TAGS)]
pub struct CUpdateTags<'a> {
    block_tags: Option<&'a BTreeMap<String, Vec<u16>>>,
    item_tags: Option<&'a BTreeMap<String, Vec<u16>>>,
    enchantment_tags: Option<&'a BTreeMap<String, Vec<u16>>>,
    banner_pattern_tags: Option<&'a BTreeMap<String, Vec<u16>>>,
    damage_type_tags: Option<&'a BTreeMap<String, Vec<u16>>>,
    pub tags: &'a [pumpkin_data::tag::RegistryKey],
}

impl<'a> CUpdateTags<'a> {
    #[must_use]
    pub const fn new(tags: &'a [RegistryKey]) -> Self {
        Self {
            tags,
            block_tags: None,
            item_tags: None,
            enchantment_tags: None,
            banner_pattern_tags: None,
            damage_type_tags: None,
        }
    }

    #[must_use]
    pub const fn with_block_tags(mut self, tags: &'a BTreeMap<String, Vec<u16>>) -> Self {
        self.block_tags = Some(tags);
        self
    }

    #[must_use]
    pub const fn with_item_tags(mut self, tags: &'a BTreeMap<String, Vec<u16>>) -> Self {
        self.item_tags = Some(tags);
        self
    }

    #[must_use]
    pub const fn with_enchantment_tags(mut self, tags: &'a BTreeMap<String, Vec<u16>>) -> Self {
        self.enchantment_tags = Some(tags);
        self
    }

    #[must_use]
    pub const fn with_banner_pattern_tags(mut self, tags: &'a BTreeMap<String, Vec<u16>>) -> Self {
        self.banner_pattern_tags = Some(tags);
        self
    }

    #[must_use]
    pub const fn with_damage_type_tags(mut self, tags: &'a BTreeMap<String, Vec<u16>>) -> Self {
        self.damage_type_tags = Some(tags);
        self
    }
}

impl ClientPacket for CUpdateTags<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let valid_keys: Vec<_> = self
            .tags
            .iter()
            .copied()
            .filter(|key| key.is_valid_for_version(*version))
            .collect();

        write.write_list(&valid_keys, |p, &registry_key| {
            p.write_string(&format!("minecraft:{}", registry_key.identifier_string()))?;

            let resolved = match registry_key {
                RegistryKey::Block => self.block_tags,
                RegistryKey::Item => self.item_tags,
                RegistryKey::Enchantment => self.enchantment_tags,
                RegistryKey::BannerPattern => self.banner_pattern_tags,
                RegistryKey::DamageType => self.damage_type_tags,
                _ => None,
            };
            if *version >= JavaMinecraftVersion::V_26_3
                && let Some(tags) = resolved.filter(|tags| !tags.is_empty())
            {
                p.write_var_int(&VarInt(tags.len() as i32))?;
                for (key, ids) in tags {
                    p.write_string_bounded(key, u16::MAX as usize)?;
                    p.write_list(ids, |p, &id| p.write_var_int(&VarInt::from(id)))?;
                }
                return Ok(());
            }

            let Some(values) = get_registry_key_tags(*version, registry_key) else {
                // no tags defined for that registry key in this version
                // write an empty list and continue
                p.write_var_int(&VarInt::from(0))?;
                return Ok(());
            };
            p.write_var_int(&values.len().try_into().map_err(|_| {
                WritingError::Message(format!("{} isn't representable as a VarInt", values.len()))
            })?)?;

            for (key, values) in values.entries() {
                // This is technically a `ResourceLocation` but same thing
                p.write_string_bounded(key, u16::MAX as usize)?;
                p.write_list(values.1, |p, &id| p.write_var_int(&VarInt::from(id)))?;
            }

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ser::NetworkReadExt;
    use pumpkin_data::BlockId;

    #[test]
    fn writes_registered_damage_types_in_resolved_tags() -> Result<(), Box<dyn std::error::Error>> {
        let tags = BTreeMap::from([("example:impales".to_owned(), vec![127, 128])]);
        let mut packet = Vec::new();
        CUpdateTags::new(&[RegistryKey::DamageType])
            .with_damage_type_tags(&tags)
            .write_packet_data(&mut packet, &JavaMinecraftVersion::V_26_3)?;

        let mut input = packet.as_slice();
        assert_eq!(input.get_var_int()?.0, 1);
        assert_eq!(&*input.get_str()?, "minecraft:damage_type");
        assert_eq!(input.get_var_int()?.0, 1);
        assert_eq!(&*input.get_str()?, "example:impales");
        assert_eq!(input.get_var_int()?.0, 2);
        assert_eq!(input, &[0x7f, 0x80, 0x01]);
        Ok(())
    }

    #[test]
    fn writes_resolved_block_tags_to_the_client() -> Result<(), Box<dyn std::error::Error>> {
        let carrier = BlockId::WAXED_COPPER_TRAPDOOR.as_u16();
        let block_tags = BTreeMap::from([
            ("example:empty".to_owned(), vec![]),
            (
                "example:mineable".to_owned(),
                vec![BlockId::CACTUS.as_u16()],
            ),
            (
                "minecraft:climbable".to_owned(),
                vec![BlockId::LADDER.as_u16(), carrier],
            ),
        ]);
        let keys = [RegistryKey::Block];
        let mut packet = Vec::new();
        CUpdateTags::new(&keys)
            .with_block_tags(&block_tags)
            .write_packet_data(&mut packet, &JavaMinecraftVersion::V_26_3)?;

        let mut input = packet.as_slice();
        assert_eq!(input.get_var_int()?.0, 1);
        assert_eq!(&*input.get_str()?, "minecraft:block");
        let count = input.get_var_int()?.0;
        assert_eq!(count as usize, block_tags.len());
        for _ in 0..count {
            let name = input.get_str()?;
            let size = input.get_var_int()?.0;
            let values: Vec<_> = (0..size)
                .map(|_| input.get_var_int().map(|value| value.0 as u16))
                .collect::<Result<_, _>>()?;
            assert_eq!(block_tags.get(&*name), Some(&values));
        }
        assert!(input.is_empty());
        Ok(())
    }
}
