#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_protocol::java::server::play::SCloseContainer;

impl JavaClient {
    pub fn handle_close_container(&self, player: &Arc<Player>, packet: &SCloseContainer) {
        player.on_java_handled_screen_closed(packet.window_id.0);
    }
}
