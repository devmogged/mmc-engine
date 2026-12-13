use pumpkin_util::math::vector2::Vector2;
use std::{num::NonZero, sync::Arc};

use pumpkin_protocol::{
    bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
    java::client::play::CCenterChunk,
};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;

use crate::{
    entity::{EntityBase, player::Player},
    net::ClientPlatform,
};

/// Full requested view distance for this player (up to 2048 chunks for Java Edition).
pub fn get_horizon_view_distance(player: &Player) -> NonZero<u16> {
    let fallback = NonZero::new(2u16).unwrap_or(NonZero::<u16>::MIN);
    let Some(server) = player.world().server.upgrade() else {
        return fallback;
    };
    let client_vd = NonZero::<u16>::from(player.config.load().view_distance);
    match player.client.as_ref() {
        ClientPlatform::Java(_) => {
            let server_vd = server.advanced_config.networking.java.view_distance;
            if client_vd.get() >= 127 && server_vd.get() > 127 {
                server_vd
            } else {
                client_vd.clamp(fallback, server_vd)
            }
        }
        ClientPlatform::Bedrock(_) => {
            let server_vd =
                NonZero::<u16>::from(server.advanced_config.networking.bedrock.view_distance);
            client_vd.clamp(fallback, server_vd)
        }
        ClientPlatform::SimulatedPlayer(_) => fallback,
    }
}

/// Active/resident view distance kept loaded in `ChunkLoading` and `Level.loaded_chunks`.
pub fn get_view_distance(player: &Player) -> NonZero<u8> {
    let fallback = NonZero::new(2u8).unwrap_or(NonZero::<u8>::MIN);
    let horizon = get_horizon_view_distance(player).get();
    let resident = horizon.min(crate::net::horizon_streamer::RESIDENT_VIEW_DISTANCE_CAP) as u8;
    NonZero::new(resident).unwrap_or(fallback)
}

// Checks if the target chunk is within Chebyshev distance (L_infinity) of the center chunk.
#[must_use]
#[inline]
pub fn is_within_chebyshev_distance(
    center: Vector2<i32>,
    target: Vector2<i32>,
    distance: i32,
) -> bool {
    (target.x - center.x).abs().max((target.y - center.y).abs()) <= distance
}

#[allow(clippy::too_many_lines)]
pub fn update_position(player: &Arc<Player>) {
    if matches!(player.client.as_ref(), ClientPlatform::SimulatedPlayer(_)) {
        return;
    }
    let entity = &player.get_entity();
    let new_chunk_center = entity.chunk_pos.load();
    let old_cylindrical = player.watched_section.load();

    // Vanilla `ChunkMap.move` -> re-pair on every move, not only on a view change.
    let world = player.world();
    world.entity_tracker.update_player_position(player, &world);

    // This does break when a new player spawns
    // if old_cylindrical.center == new_chunk_center {
    //     return;
    // }

    let horizon_vd = get_horizon_view_distance(player).get();
    let view_distance = get_view_distance(player);
    let resident_vd = NonZero::<u16>::from(view_distance).get();
    let new_cylindrical = Cylindrical::new(new_chunk_center, view_distance);

    if matches!(player.client.as_ref(), ClientPlatform::Java(_)) {
        let to_unload = {
            let mut hs = player
                .horizon_streamer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if horizon_vd > resident_vd {
                if hs.is_none() {
                    *hs = Some(crate::net::horizon_streamer::HorizonStreamer::new(
                        new_chunk_center,
                        resident_vd,
                        horizon_vd,
                    ));
                    Vec::new()
                } else if let Some(streamer) = hs.as_mut() {
                    streamer.update(new_chunk_center, resident_vd, horizon_vd)
                } else {
                    Vec::new()
                }
            } else {
                *hs = None;
                Vec::new()
            }
        };
        if !to_unload.is_empty() {
            crate::net::horizon_streamer::send_horizon_unloads(&player.client, &to_unload);
        }
    }

    if old_cylindrical == new_cylindrical {
        return;
    }

    match player.client.as_ref() {
        ClientPlatform::Java(java_client) => {
            java_client.try_send_packet(&CCenterChunk {
                chunk_x: new_chunk_center.x.into(),
                chunk_z: new_chunk_center.y.into(),
            });
        }
        ClientPlatform::Bedrock(bedrock_client) => {
            if let Ok(data) = bedrock_client.serialize_packet(&CNetworkChunkPublisherUpdate::new(
                player.get_entity().block_pos.load(),
                u32::from(view_distance.get()) * 16,
            )) {
                bedrock_client.try_enqueue_packet(data);
            }
        }
        ClientPlatform::SimulatedPlayer(_) => {}
    }
    let (loading_iter, unloading_iter) =
        Cylindrical::changed_chunks(old_cylindrical, new_cylindrical);
    let loading_chunks: Vec<_> = loading_iter.collect();
    let unloading_chunks: Vec<_> = unloading_iter.collect();

    let level = &world.level;
    let mut held_tickets = player
        .held_chunk_tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let is_spectator = player.is_spectator();
    let spectators_generate_chunks = world
        .level_info
        .load()
        .game_rules
        .spectators_generate_chunks;

    let new_view_level = (!is_spectator || spectators_generate_chunks).then(|| {
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_view_distance(
            u8::from(view_distance) + 1,
        )
    });

    let new_sim_level = (!is_spectator || spectators_generate_chunks).then(|| {
        let sim_dist = world.server.upgrade().map_or(16, |s| {
            s.advanced_config.networking.java.simulation_distance.get()
        });
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_simulation_distance(sim_dist)
    });

    {
        let mut lock = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(view) = new_view_level {
            lock.add_ticket(new_chunk_center, view);
        }
        if let Some(sim) = new_sim_level {
            lock.add_ticket(new_chunk_center, sim);
        }

        if let Some((held_center, held_view, held_sim)) =
            held_tickets.replace((new_chunk_center, new_view_level, new_sim_level))
        {
            if let Some(view) = held_view {
                lock.remove_ticket(held_center, view);
            }
            if let Some(sim) = held_sim {
                lock.remove_ticket(held_center, sim);
            }
        }
        lock.send_change();
    };
    drop(held_tickets);

    {
        let mut sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pos in &unloading_chunks {
            sender.unload_chunk(&player.client, *pos);
        }
        for pos in &loading_chunks {
            sender.enqueue_chunk(*pos);
        }
    }
    player.watched_section.store(new_cylindrical);

    // Make sure the watched section and the chunk watcher updates are async atomic. We want to
    // ensure what we unload when the player disconnects is correct.
    if !loading_chunks.is_empty() || !unloading_chunks.is_empty() {
        let level = world.level.clone();
        let world_clone = world.clone();
        let loading_chunks_clone = loading_chunks.clone();
        let unloading_chunks_clone = unloading_chunks;

        if let Some(server) = world.server.upgrade() {
            server.spawn_task(async move {
                level.mark_chunks_as_newly_watched(&loading_chunks_clone);
                let chunks_to_clean = level.mark_chunks_as_not_watched(&unloading_chunks_clone);

                if !chunks_to_clean.is_empty() {
                    world_clone
                        .remove_entities_in_chunks(&chunks_to_clean)
                        .await;
                    world_clone.level.clean_entity_chunks(&chunks_to_clean);
                }
            });
        }
    }

    if !loading_chunks.is_empty() {
        world.spawn_world_entity_chunks(player.clone(), loading_chunks);
    }
}
