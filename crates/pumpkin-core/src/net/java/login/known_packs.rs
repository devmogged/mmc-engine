#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::version::JavaMinecraftVersion;

impl PendingConnection {
    /// Registries and tags are sent in the 26.3 format; for older clients the multiversion
    /// plugin rewrites them in `JavaConnectionPacketSentEvent`.
    pub async fn handle_known_packs(&mut self, server: &Server, client_knows_vanilla_core: bool) {
        let include_mob_effect_tags = self.version.load() == JavaMinecraftVersion::V_26_3;
        let packets = server
            .datapack_manager
            .encoded_known_packs_packets(client_knows_vanilla_core, include_mob_effect_tags);
        for packet_data in packets.iter() {
            self.send_packet_bytes_now(packet_data.clone()).await;
        }
        self.send_packet_now(&CFinishConfig).await;
    }
}
