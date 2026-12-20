#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_protocol::bedrock::server::SShowCredits;

impl BedrockClient {
    /// The Bedrock counterpart of Java's `PERFORM_RESPAWN` after the end credits: the
    /// client reports that they ended.
    pub const fn handle_show_credits(&self, player: &Arc<Player>, packet: &SShowCredits) {
        // A client only reports its own credits, so the runtime id is not checked.
        // shortcut: moddedmc respawns the player through its own end-portal path and never
        // starts Bedrock credits; finish them here once it does.
        let _ = (player, packet.credits_state.0 == SShowCredits::END);
    }
}
