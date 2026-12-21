#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::version::JavaMinecraftVersion;

impl PendingConnection {
    /// Registries and tags are sent in the 26.3 format; for older clients the multiversion
    /// plugin rewrites them in `JavaConnectionPacketSentEvent`.
    pub async fn handle_known_packs(&mut self, server: &Server, client_knows_vanilla_core: bool) {
        let version = CURRENT_MC_VERSION;
        let synced = server
            .datapack_manager
            .get_all_synced_registries_for_known_packs(client_knows_vanilla_core);
        for reg in &synced {
            self.send_packet_now(&CRegistryData::new(&reg.registry_id, &reg.registry_entries))
                .await;
        }
        let mut tags = Vec::new();
        for &key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
            if pumpkin_data::tag::get_registry_key_tags(version, key)
                .is_some_and(|map| !map.is_empty())
            {
                tags.push(key);
            }
        }
        let block_tags = server.datapack_manager.network_block_tags();
        let item_tags = server.datapack_manager.network_item_tags();
        let enchantment_tags = server.datapack_manager.network_enchantment_tags();
        let banner_pattern_tags = server.datapack_manager.network_banner_pattern_tags();
        let mob_effect_tags = if self.version.load() >= JavaMinecraftVersion::V_26_3 {
            server.datapack_manager.network_mob_effect_tags()
        } else {
            std::collections::BTreeMap::new()
        };
        let damage_type_tags = server.datapack_manager.network_damage_type_tags();
        self.send_packet_now(
            &CUpdateTags::new(&tags)
                .with_block_tags(&block_tags)
                .with_item_tags(&item_tags)
                .with_enchantment_tags(&enchantment_tags)
                .with_banner_pattern_tags(&banner_pattern_tags)
                .with_mob_effect_tags(&mob_effect_tags)
                .with_damage_type_tags(&damage_type_tags),
        )
        .await;
        self.finish_config_sent = true;
        self.send_packet_now(&CFinishConfig).await;
    }
}
