#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::vector3::Vector3;

use pumpkin_util::math::wrap_degrees;
use pumpkin_util::version::JavaMinecraftVersion;

fn accept_teleport(
    pending: &mut Option<(VarInt, Vector3<f64>)>,
    id: VarInt,
    last_id: i32,
) -> Result<Option<Vector3<f64>>, &'static str> {
    if id.0 != last_id
        || pending
            .as_ref()
            .is_some_and(|(expected, _)| *expected != id)
    {
        return Ok(None);
    }
    pending
        .take()
        .map(|(_, position)| Some(position))
        .ok_or("Send Teleport confirm, but we did not teleport")
}

impl JavaClient {
    pub fn handle_confirm_teleport(&self, player: &Player, confirm: &SConfirmTeleport) {
        let result = {
            let mut pending = player
                .awaiting_teleport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match accept_teleport(
                &mut pending,
                confirm.teleport_id,
                player.teleport_id_count.load(Ordering::Relaxed),
            ) {
                Ok(None) => return,
                Ok(Some(position))
                    if !confirm.position.x.is_nan()
                        && !confirm.position.y.is_nan()
                        && !confirm.position.z.is_nan()
                        && confirm.yaw.is_finite()
                        && confirm.pitch.is_finite() =>
                {
                    let entity = player.get_entity();
                    entity.set_pos(position);
                    // Older clients only acknowledge the id and supply no rotation.
                    if self.version.load() >= JavaMinecraftVersion::V_26_3 {
                        entity.set_rotation(wrap_degrees(confirm.yaw), wrap_degrees(confirm.pitch));
                    }
                    player.is_changing_dimension.store(false, Ordering::Relaxed);
                    true
                }
                _ => false,
            }
        };
        if !result {
            self.try_kick(&TextComponent::translate_cross(
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_PLAYER_MOVEMENT,
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_PLAYER_MOVEMENT,
                [],
            ));
            return;
        }
        // Vanilla `handlePlayerPositionChange` -> `getChunkSource().move(player)`.
        // Without it the view only follows the next client move, which never comes
        // while the client stands in chunks it does not have.
        if let Some(player) = player.world().get_player_by_uuid(player.gameprofile.id) {
            chunker::update_position(&player);
        }
    }
}
