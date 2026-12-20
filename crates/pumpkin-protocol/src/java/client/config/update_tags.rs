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
    mob_effect_tags: Option<&'a BTreeMap<String, Vec<u16>>>,
    pub tags: &'a [pumpkin_data::tag::RegistryKey],
}

impl<'a> CUpdateTags<'a> {
    #[must_use]
    pub const fn new(tags: &'a [RegistryKey]) -> Self {
        Self {
            tags,
            mob_effect_tags: None,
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
    pub const fn with_mob_effect_tags(mut self, tags: &'a BTreeMap<String, Vec<u16>>) -> Self {
        self.mob_effect_tags = Some(tags);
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
        #[derive(Clone, Copy)]
        enum Section<'a> {
            Known(RegistryKey),
            Effects(&'a BTreeMap<String, Vec<u16>>),
        }
        let mut valid_keys: Vec<_> = self
            .tags
            .iter()
            .copied()
            .filter(|key| key.is_valid_for_version(*version))
            .map(Section::Known)
            .collect();

        let mob_effects = self
            .mob_effect_tags
            .filter(|sets| !sets.is_empty() && *version == JavaMinecraftVersion::V_26_3);
        if let Some(sets) = mob_effects {
            valid_keys.push(Section::Effects(sets));
        }
        write.write_list(&valid_keys, |p, &key| {
            let registry_key = match key {
                Section::Known(key) => key,
                Section::Effects(sets) => return write_mob_effect_tags(p, sets),
            };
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

/// One complete effect registry mapping, including valid empty holder sets.
pub(in crate::java::client) fn write_mob_effect_tags(
    mut out: impl Write,
    sets: &BTreeMap<String, Vec<u16>>,
) -> Result<(), WritingError> {
    out.write_string("minecraft:mob_effect")?;
    out.write_var_int(&VarInt(
        sets.len()
            .try_into()
            .map_err(|_| WritingError::Message("too many effect tags".into()))?,
    ))?;
    for (name, holders) in sets {
        out.write_string_bounded(name, u16::MAX as usize)?;
        out.write_list(holders, |p, &id| p.write_var_int(&VarInt::from(id)))?;
    }
    Ok(())
}
