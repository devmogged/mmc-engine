use std::sync::Arc;

use pumpkin_data::Block;
use pumpkin_data::block_properties::{HorizontalAxis, NetherPortalLikeProperties};
use pumpkin_data::dimension::Dimension;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;

use super::{ChunkLoadTicket, World};

pub mod end;
pub mod nether;
pub mod poi;

pub use nether::{NetherPortal, PortalSearchResult};
pub use poi::PortalPoiStorage;

/// A fetch ticket ends as soon as its chunk arrives. Keep the destination
/// resident across the rest of the lookup, the tick queue and player transfer.
#[derive(Default)]
pub(crate) struct PortalChunks(Vec<ChunkLoadTicket>);

impl PortalChunks {
    async fn load(&mut self, world: &Arc<World>, pos: Vector2<i32>) -> Option<()> {
        if self.0.iter().any(|ticket| ticket.pos == pos) {
            return Some(());
        }
        let ticket = world.chunk_load_ticket(pos, false);
        world.level.try_get_or_fetch_chunk(pos, |_| ()).await?;
        self.0.push(ticket);
        Some(())
    }

    /// Switch from the search area to the frame without releasing their overlap.
    async fn load_area(
        &mut self,
        world: &Arc<World>,
        start: BlockPos,
        end: BlockPos,
    ) -> Option<()> {
        let min = start.chunk_position();
        let max = end.chunk_position();
        for x in min.x..=max.x {
            for z in min.y..=max.y {
                self.load(world, Vector2::new(x, z)).await?;
            }
        }
        self.0.retain(|ticket| {
            (min.x..=max.x).contains(&ticket.pos.x) && (min.y..=max.y).contains(&ticket.pos.y)
        });
        Some(())
    }
}

#[derive(Clone)]
pub struct SourcePortalInfo {
    pub lower_corner: BlockPos,
    pub axis: HorizontalAxis,
    pub width: u32,
    pub height: u32,
}

impl From<&PortalSearchResult> for SourcePortalInfo {
    fn from(result: &PortalSearchResult) -> Self {
        Self {
            lower_corner: result.lower_corner,
            axis: result.axis,
            width: result.width,
            height: result.height,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PortalType {
    EndGateway(BlockPos),
    Nether,
    End,
}

impl PortalType {
    pub fn get_portal_transition_time(
        &self,
        current_world: &World,
        entity: &dyn crate::entity::EntityBase,
    ) -> u32 {
        match self {
            Self::End | Self::EndGateway(_) => 0,
            Self::Nether => {
                let entity_type = entity.get_entity().entity_type;
                let level_info = current_world.level_info.load();
                match entity_type.id {
                    id if id == pumpkin_data::entity::EntityType::PLAYER.id => (current_world
                        .get_player_by_id(entity.get_entity().entity_id))
                    .map_or(80, |player| match player.gamemode.load() {
                        pumpkin_util::GameMode::Creative => {
                            level_info.game_rules.players_nether_portal_creative_delay as u32
                        }
                        _ => level_info.game_rules.players_nether_portal_default_delay as u32,
                    }),
                    _ => 0,
                }
            }
        }
    }

    pub async fn get_portal_destination(
        &self,
        current_level: &World,
        dest_world: Arc<World>,
        caller: &dyn crate::entity::EntityBase,
        entry_pos: BlockPos,
        source_portal: Option<&SourcePortalInfo>,
    ) -> Option<TeleportTransition> {
        self.prepare_destination(
            current_level,
            dest_world,
            caller,
            entry_pos,
            source_portal,
            &mut PortalChunks::default(),
        )
        .await
    }

    #[expect(clippy::too_many_lines)]
    pub(crate) async fn prepare_destination(
        &self,
        current_level: &World,
        dest_world: Arc<World>,
        caller: &dyn crate::entity::EntityBase,
        entry_pos: BlockPos,
        source_portal: Option<&SourcePortalInfo>,
        chunks: &mut PortalChunks,
    ) -> Option<TeleportTransition> {
        match self {
            Self::EndGateway(entry) => {
                let block_entity = current_level.get_block_entity(entry)?;
                let gateway = block_entity
                    .as_any()
                    .downcast_ref::<crate::block::entities::end_gateway::EndGatewayBlockEntity>(
                )?;
                let position = gateway.get_portal_position(&dest_world, *entry).await?;
                Some(TeleportTransition {
                    new_world: dest_world,
                    position,
                    yaw: None,
                    pitch: None,
                    relative_rotation: false,
                    missing_respawn_block: false,
                })
            }
            Self::End => {
                let is_end_portal = dest_world.dimension == Dimension::THE_END
                    || current_level.dimension == Dimension::THE_END;

                if is_end_portal {
                    if dest_world.dimension == Dimension::THE_END {
                        // Entering the End: spawn on the obsidian platform at (100, 49, 0) for players, or (100, 50, 0) for other entities
                        let is_player = caller
                            .get_living_entity()
                            .is_some_and(crate::entity::living::LivingEntity::is_player);
                        let y = if is_player { 49.0 } else { 50.0 };

                        let platform_pos = BlockPos::new(100, 49, 0);

                        chunks
                            .load_area(
                                &dest_world,
                                platform_pos.add(-2, 0, -2),
                                platform_pos.add(2, 0, 2),
                            )
                            .await?;

                        // Generate/regenerate the obsidian platform (5x5 obsidian at Y=48, and 5x5x3 air above it)
                        for dx in -2..=2 {
                            for dz in -2..=2 {
                                for dy in -1..3 {
                                    let block = if dy == -1 {
                                        Block::OBSIDIAN
                                    } else {
                                        Block::AIR
                                    };
                                    let target_pos = BlockPos::new(
                                        platform_pos.0.x + dx,
                                        platform_pos.0.y + dy,
                                        platform_pos.0.z + dz,
                                    );
                                    dest_world.set_block_state(
                                        &target_pos,
                                        block.default_state.id,
                                        BlockFlags::NOTIFY_ALL,
                                    );
                                }
                            }
                        }

                        Some(TeleportTransition {
                            new_world: dest_world,
                            position: Vector3::new(100.5f64, y, 0.5f64),
                            yaw: Some(90.0f32),
                            pitch: None,
                            relative_rotation: false,
                            missing_respawn_block: false,
                        })
                    } else {
                        // Leaving the End through the exit portal, also once a Java
                        // player's credits end (`Player::finish_end_credits`).
                        // Also a player watching the credits, which is out of the level.
                        let player = caller.get_player();
                        let mut missing_respawn_block = false;
                        // Vanilla `findRespawnPositionAndUseSpawnBlock(false)`: the respawn
                        // point while its block is valid, without using up an anchor charge.
                        // One in a world that is not loaded counts as none.
                        if let Some(player) = player
                            && let Some(server) = current_level.server.upgrade()
                        {
                            let respawn_dimension = player
                                .respawn_point
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .as_ref()
                                .map(|point| point.dimension.clone());
                            if let Some(dimension) = respawn_dimension
                                && server.get_loaded_world(&dimension).is_some()
                            {
                                if let Some(respawn) = player.calculate_respawn_point(false).await
                                    && let Some(respawn_world) =
                                        server.get_loaded_world(&respawn.dimension)
                                {
                                    return Some(TeleportTransition {
                                        new_world: respawn_world,
                                        position: respawn.position,
                                        yaw: Some(respawn.yaw),
                                        pitch: Some(respawn.pitch),
                                        relative_rotation: false,
                                        missing_respawn_block: false,
                                    });
                                }
                                missing_respawn_block = true;
                            }
                        }

                        let info = dest_world.level_info.load();
                        let position = Vector3::new(
                            f64::from(info.spawn_x) + 0.5,
                            f64::from(info.spawn_y),
                            f64::from(info.spawn_z) + 0.5,
                        );
                        let (spawn_yaw, spawn_pitch) = (info.spawn_yaw, info.spawn_pitch);
                        drop(info);
                        Some(TeleportTransition {
                            new_world: dest_world,
                            position,
                            yaw: Some(spawn_yaw),
                            pitch: Some(spawn_pitch),
                            // A player faces the spawn angle; any other entity turns by it.
                            relative_rotation: player.is_none(),
                            missing_respawn_block,
                        })
                    }
                } else {
                    None
                }
            }
            Self::Nether => {
                let pos = caller.get_entity().pos.load();
                let dimensions = caller.get_entity().entity_dimension.load();
                let scale_factor_new = dest_world.dimension.coordinate_scale;
                let scale_factor_current = current_level.dimension.coordinate_scale;

                let teleportation_scale = scale_factor_current / scale_factor_new;
                let (clamped_x, clamped_z) = {
                    let worldborder = dest_world
                        .worldborder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    worldborder.clamp_block(
                        (pos.x * teleportation_scale).floor() as i32,
                        (pos.z * teleportation_scale).floor() as i32,
                    )
                };

                let approximate_exit_pos =
                    BlockPos::new(clamped_x, pos.y.floor() as i32, clamped_z);
                // Vanilla `getExitPortal`: the axis of the block the entity entered by,
                // as it is now, or X if that is no longer a portal.
                let (entry_block, entry_state) = current_level.get_block_and_state_id(&entry_pos);
                let source_portal_axis = if entry_block == &Block::NETHER_PORTAL {
                    NetherPortalLikeProperties::from_state_id(entry_state).axis
                } else {
                    HorizontalAxis::X
                };

                let exit_portal = NetherPortal::resolve_exit(
                    &dest_world,
                    approximate_exit_pos,
                    source_portal_axis,
                    chunks,
                )
                .await?;
                let relative_offset = source_portal.map_or_else(
                    || Vector3::new(0.5, 0.0, 0.0),
                    |source| {
                        let source_result = PortalSearchResult {
                            lower_corner: source.lower_corner,
                            axis: source.axis,
                            width: source.width,
                            height: source.height,
                        };
                        source_result.entity_pos_in_portal(pos, &dimensions)
                    },
                );
                let target_pos = exit_portal.calculate_exit_position(relative_offset, &dimensions);
                let final_pos =
                    exit_portal.try_find_open_position(&dest_world, target_pos, &dimensions)?;
                let yaw = Some(exit_portal.teleport_yaw_turn(source_portal_axis));

                Some(TeleportTransition {
                    new_world: dest_world,
                    position: final_pos,
                    yaw,
                    pitch: None,
                    relative_rotation: true,
                    missing_respawn_block: false,
                })
            }
        }
    }
}

pub struct TeleportTransition {
    pub new_world: Arc<World>,
    pub position: Vector3<f64>,
    pub yaw: Option<f32>,
    pub pitch: Option<f32>,
    /// Vanilla `Relative.ROTATION`: `yaw` and `pitch` turn the rotation the entity has at teleport.
    pub relative_rotation: bool,
    pub missing_respawn_block: bool,
}

impl TeleportTransition {
    pub(crate) const fn absolute(
        new_world: Arc<World>,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) -> Self {
        Self {
            new_world,
            position,
            yaw,
            pitch,
            relative_rotation: false,
            missing_respawn_block: false,
        }
    }
}

pub struct PortalProcessor {
    pub portal_type: PortalType,
    pub entry_position: BlockPos,
    pub portal_time: u32,
    pub inside_portal_this_tick: bool,
    pub destination_world: Arc<World>,
    pub source_portal: Option<SourcePortalInfo>,
}

impl PortalProcessor {
    pub const fn new(
        portal_type: PortalType,
        entry_position: BlockPos,
        destination_world: Arc<World>,
    ) -> Self {
        Self {
            portal_type,
            entry_position,
            portal_time: 0,
            inside_portal_this_tick: true,
            destination_world,
            source_portal: None,
        }
    }

    pub const fn set_source_portal(&mut self, info: SourcePortalInfo) {
        self.source_portal = Some(info);
    }

    pub fn process_portal_teleportation(
        &mut self,
        current_world: &World,
        entity: &dyn crate::entity::EntityBase,
        allowed_to_teleport: bool,
    ) -> bool {
        if self.inside_portal_this_tick {
            self.inside_portal_this_tick = false;
            if allowed_to_teleport {
                self.portal_time += 1;
                let transition_time = self
                    .portal_type
                    .get_portal_transition_time(current_world, entity);
                self.portal_time >= transition_time
            } else {
                false
            }
        } else {
            self.decay_tick();
            false
        }
    }

    pub const fn decay_tick(&mut self) {
        self.portal_time = self.portal_time.saturating_sub(4);
    }

    #[must_use]
    pub const fn has_expired(&self) -> bool {
        self.portal_time == 0
    }
}
