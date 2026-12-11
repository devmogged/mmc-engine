#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_protocol::bedrock::server::player_hotbar::SPlayerHotbar;

impl BedrockClient {
    pub fn handle_player_hotbar(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        packet: &SPlayerHotbar,
    ) {
        let slot = packet.selected_slot.0;
        if slot >= 9 {
            return;
        }
        self.select_hotbar_slot(server, player, slot as u8, packet.container_id);
    }
}
