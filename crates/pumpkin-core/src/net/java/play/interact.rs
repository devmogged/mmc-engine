#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    #[expect(clippy::too_many_lines)]
    pub fn handle_interact(
        &self,
        player: &Arc<Player>,
        interact: &SInteract,
        server: &Arc<Server>,
    ) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();
        let entity_id = interact.entity_id;

        let sneaking = interact.sneaking;
        let player_entity = &player.get_entity();
        if player_entity.is_sneaking() != sneaking {
            player_entity.set_sneaking(sneaking);
        }
        let Ok(action) = ActionType::try_from(interact.r#type.0) else {
            self.try_kick(&TextComponent::text("Invalid action type"));
            return;
        };
        let hand = interact
            .hand
            .and_then(|hand| Hand::from_packet_id(hand.0).ok())
            .unwrap_or(Hand::Right);
        // The client can predict Pass on a carrier and try the other hand.
        if action != ActionType::Attack && self.pre_use_gesture.handled() {
            player.resync_predicted_hand(hand);
            return;
        }

        // Resolve the target entity for the event
        let world = player_entity.world.load_full();
        let player_target = world.get_player_by_id(entity_id.0);
        let target: Option<Arc<dyn EntityBase>> = player_target
            .as_ref()
            .map(|p| Arc::clone(p) as Arc<dyn EntityBase>)
            .or_else(|| world.get_entity_or_part(entity_id.0));

        if let Some(target) = target {
            if !player.can_interact_with_entity_packet(target.as_ref(), 1.0) {
                return;
            }
            if player.gamemode.load() == GameMode::Spectator {
                player.camera_target_id.store(Some(entity_id.0));
                player.try_send_client_packet(&CSetCamera::new(entity_id));
                return;
            }
            send_cancellable_blocking! {{
                server;
                PlayerInteractEntityEvent::new(
                    player,
                    Arc::clone(&target),
                    action,
                    interact.target_position,
                    sneaking,
                )
                .with_hand(hand);

                'cancelled: {
                    // A mod handles the interaction by cancelling the carrier's default.
                    if action != ActionType::Attack {
                        self.pre_use_gesture.finish_action();
                    }
                }
                'after: {
                    if event.target.get_entity().is_removed() {
                        return;
                    }
                    match event.action {
                        ActionType::Attack => {
                            let config = &server.advanced_config.pvp;
                            if !config.enabled {
                                return;
                            }

                            if entity_id.0 == player.entity_id() {
                                self.try_kick(&TextComponent::translate_cross(translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, []));
                                return;
                            }

                            if let Some(player_victim) = &player_target {
                                if player_victim.living_entity.health.load() <= 0.0 {
                                    return;
                                }
                                if config.protect_creative
                                    && player_victim.gamemode.load() == GameMode::Creative
                                {
                                    world
                                        .play_sound(
                                            Sound::EntityPlayerAttackNodamage,
                                            SoundCategory::Players,
                                            &player_victim.position(),
                                        )
                                        ;
                                    return;
                                }
                            }
                            player.attack(&event.target);
                        }
                        ActionType::Interact | ActionType::InteractAt => {
                            if event.action == ActionType::InteractAt
                                && let Some(pos) = interact.target_position
                            {
                                let mut at_event = crate::plugin::api::events::player::player_interact_at_entity::PlayerInteractAtEntityEvent::new(
                                    player.clone(),
                                    entity_id.0,
                                    pos.x,
                                    pos.y,
                                    pos.z,
                                    u8::from(interact.hand.map_or(0, |h| h.0) != 0),
                                );
                                at_event = server.plugin_manager.fire_blocking(server, at_event);
                                if at_event.cancelled {
                                    self.pre_use_gesture.finish_action();
                                    return;
                                }
                            }
                            let packet_hand = interact.hand.map_or(0, |hand| hand.0);
                            let Ok(hand) = pumpkin_util::Hand::from_packet_id(packet_hand) else {
                                return;
                            };
                            if Self::interact_entity_item(player, &event.target, hand, event.target_position, server) {
                                self.pre_use_gesture.finish_action();
                            }
                        }
                    }
                }
            }}
        } else {
            // Entity not found
            send_cancellable_blocking! {{
                server;
                PlayerInteractUnknownEntityEvent::new(player, entity_id.0, action);

                'after: {
                    if event.action == ActionType::Attack {
                        error!(
                            "Player id {} interacted with entity id {}, which was not found.",
                            player.entity_id(),
                            event.entity_id
                        );
                        self.try_kick(&TextComponent::translate_cross(translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, []));
                    }
                }
            }}
        }
    }

    pub(crate) fn interact_entity_item(
        player: &Arc<Player>,
        target: &Arc<dyn EntityBase>,
        hand: Hand,
        target_position: Option<Vector3<f64>>,
        server: &Server,
    ) -> bool {
        let mut stack = player.inventory().get_stack_in_hand(hand);
        let before = stack.clone();
        let native_interaction =
            target.interact_with_hand_at(player, &mut stack, hand, target_position);
        let mut interacted =
            native_interaction.unwrap_or_else(|| target.interact(player, &mut stack));
        let item_id = before.item.id;
        if !interacted {
            interacted = server
                .item_registry
                .use_on_entity(&mut stack, player, target.clone());
        }
        if interacted || !stack.are_equal(&before) {
            let is_baby = target.get_entity().age.load(Ordering::Relaxed) < 0;
            let player_wearing_safe_armor =
                crate::entity::mob::piglin_ai::PiglinAi::is_wearing_safe_armor(
                    &player.living_entity,
                );
            player.trigger_advancement(
                                    crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerInteractedWithEntity {
                                        entity_type: crate::entity::player::advancement::trigger::criterion_entity_type(target.as_ref()),
                                        item_id: before.item.registry_key.to_string(),
                                        is_baby,
                                        player_wearing_safe_armor,
                                    },
                                );
        }
        if native_interaction.is_none() && !stack.are_equal(&before) {
            player.increment_stat(StatisticCategory::Used, item_id as i32, 1);
            if before.is_damageable() && stack.is_empty() {
                player.increment_stat(StatisticCategory::Broken, item_id as i32, 1);
                player.world().send_entity_status(
                    player.get_entity(),
                    crate::entity::equipment_break_status(&crate::entity::hand_equipment_slot(
                        hand,
                    )),
                    ActorEventID::None,
                );
            }
        }
        let changed = !stack.are_equal(&before);
        if changed {
            player.inventory().set_stack_in_hand(hand, stack);
        }
        interacted || changed
    }
}
