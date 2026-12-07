use pumpkin_data::{
    BlockDirection, block_support::face_shape, entity::EntityType, tag::Block as BlockTag,
};
use pumpkin_util::{
    GameMode,
    math::{
        boundingbox::{BoundingBox, EntityDimensions},
        position::BlockPos,
        vector2::Vector2,
        vector3::Vector3,
    },
};
use pumpkin_world::generation::generator::WorldGenerator;
use rand::RngExt;

use super::World;

const ABSOLUTE_MAX_ATTEMPTS: i64 = 1024;
const DEFAULT_SPAWN_HEIGHT: i32 = 64;

impl World {
    /// Find a landing around the shared spawn for a new or respawning Java player.
    pub(super) async fn find_player_spawn(&self, origin: BlockPos) -> Vector3<f64> {
        let adventure = self.server.upgrade().is_some_and(|server| {
            server
                .defaultgamemode
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .gamemode
                == GameMode::Adventure
        });
        if !adventure {
            let border_distance = self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_distance_to_border(f64::from(origin.0.x), f64::from(origin.0.z))
                .floor() as i64;
            let radius = if border_distance <= 1 {
                1
            } else {
                self.level_info
                    .load()
                    .game_rules
                    .respawn_radius
                    .clamp(0, border_distance)
            };
            let width = radius * 2 + 1;
            let count = width.saturating_mul(width).min(ABSOLUTE_MAX_ATTEMPTS);
            let stride = if count <= 16 { count - 1 } else { 17 };
            let offset = rand::rng().random_range(0..count);

            for candidate in 0..count {
                let index = (offset + stride * candidate) % count;
                let x = origin.0.x + (index % width - radius) as i32;
                let z = origin.0.z + (index / width - radius) as i32;
                self.level
                    .get_or_fetch_chunk(Vector2::new(x >> 4, z >> 4), |_| ())
                    .await;
                if let Some(pos) = self.level_respawn_pos(x, z)
                    && self.no_spawn_collision(pos)
                {
                    return pos.to_f64();
                }
            }
        }

        self.level
            .get_or_fetch_chunk(Vector2::new(origin.0.x >> 4, origin.0.z >> 4), |_| ())
            .await;
        self.fixup_spawn_height(origin).to_f64()
    }

    fn level_respawn_pos(&self, x: i32, z: i32) -> Option<BlockPos> {
        let surface = self.get_top_block(Vector2::new(x, z));
        let blocks_motion = |pos: &BlockPos| {
            self.get_block_state_id(pos)
                .to_block_id()
                .has_tag(BlockTag::MINECRAFT_BLOCKS_MOTION_IN_HEIGHTMAP)
        };
        let top = if self.dimension.has_ceiling {
            match self.level.world_gen().as_ref() {
                WorldGenerator::Flat(generator) => {
                    let layers: i32 = generator.layers.iter().map(|layer| layer.height).sum();
                    self.min_y + layers.min(self.dimension.height)
                }
                _ => DEFAULT_SPAWN_HEIGHT,
            }
        } else {
            (self.min_y..=surface).rev().find(|&y| {
                let pos = BlockPos::new(x, y, z);
                blocks_motion(&pos) || !self.get_fluid_and_fluid_state(&pos).1.is_empty
            })?
        };

        // The surface also has to be the ocean floor if it is at or below the motion-blocking top.
        if top < self.min_y || (surface <= top && !blocks_motion(&BlockPos::new(x, surface, z))) {
            return None;
        }

        let unit = BoundingBox::new(Vector3::new(0.0, 0.0, 0.0), Vector3::new(1.0, 1.0, 1.0));
        for y in (self.min_y..=top + 1).rev() {
            let pos = BlockPos::new(x, y, z);
            if !self.get_fluid_and_fluid_state(&pos).1.is_empty {
                break;
            }
            let state = self.get_block_state(&pos);
            if state.is_full_cube() {
                return Some(pos.up());
            }
            let collision = state
                .get_block_collision_shapes_at(&pos)
                .collect::<Vec<_>>();
            if collision.is_empty() {
                continue;
            }
            let mut uncovered = vec![unit];
            for face in face_shape(&collision, BlockDirection::Up) {
                uncovered = uncovered
                    .iter()
                    .flat_map(|area| area.subtract(&face))
                    .collect();
            }
            if uncovered.is_empty() {
                return Some(pos.up());
            }
        }
        None
    }

    fn fixup_spawn_height(&self, mut pos: BlockPos) -> BlockPos {
        let max_y = self.min_y + self.dimension.height - 1;
        while !self.no_spawn_collision(pos) && pos.0.y < max_y {
            pos.0.y += 1;
        }
        pos.0.y -= 1;
        while self.no_spawn_collision(pos) && pos.0.y > self.min_y {
            pos.0.y -= 1;
        }
        pos.up()
    }

    fn no_spawn_collision(&self, pos: BlockPos) -> bool {
        let player = &EntityType::PLAYER;
        let size =
            EntityDimensions::new(player.dimension[0], player.dimension[1], player.eye_height);
        let center = pos.to_f64();
        let bounds = BoundingBox::new_from_pos(center.x, center.y, center.z, &size);
        self.no_block_collision(bounds)
            && self.no_entity_collision(None, bounds)
            && BlockPos::iterate(bounds.min_block_pos(), bounds.max_block_pos())
                .all(|pos| self.get_fluid_and_fluid_state(&pos).1.is_empty)
    }
}
