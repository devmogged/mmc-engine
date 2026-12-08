use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::{Block, BlockDirection, BlockState, BlockStateId};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};
use pumpkin_world::block::BlockStateCodec;

use crate::world::{BlockFlags, World, loot::LootContextParameters};

use super::BlockEntity;

pub struct PistonBlockEntity {
    pub position: BlockPos,
    pub pushed_block_state: &'static BlockState,
    pub facing: BlockDirection,
    pub current_progress: AtomicCell<f32>,
    pub last_progress: AtomicCell<f32>,
    pub extending: bool,
    pub source: bool,
    pub(crate) carried_entity: Option<NbtCompound>,
    pub(crate) payload_claimed: AtomicBool,
}

impl PistonBlockEntity {
    pub const ID: &'static str = "minecraft:piston";

    const fn movement_direction(&self) -> BlockDirection {
        if self.extending {
            self.facing
        } else {
            self.facing.opposite()
        }
    }

    /// Vanilla's `getAmountExtended`: how far back from the block's final position
    /// the visual is at a given animation progress. Negative for extending.
    fn amount_extended(&self, progress: f32) -> f32 {
        if self.extending {
            progress - 1.0
        } else {
            1.0 - progress
        }
    }

    fn dir_vec(dir: BlockDirection, scale: f64) -> Vector3<f64> {
        let off = dir.to_offset();
        Vector3::new(
            f64::from(off.x) * scale,
            f64::from(off.y) * scale,
            f64::from(off.z) * scale,
        )
    }

    /// `MovingPistonBlock`'s context-free collision (and support) shape.
    pub fn support_shape(&self) -> Vec<BoundingBox> {
        use pumpkin_data::block_properties::{
            PistonHeadLikeProperties, StickyPistonLikeProperties,
        };

        let mut boxes = Vec::new();
        let progress = self.current_progress.load();
        let moved_block = self.pushed_block_state.id.to_block();
        if !self.extending
            && self.source
            && (moved_block == &Block::PISTON || moved_block == &Block::STICKY_PISTON)
        {
            let mut base = StickyPistonLikeProperties::from_state_id(self.pushed_block_state.id);
            base.extended = true;
            boxes.extend(
                base.to_state_id(moved_block)
                    .to_state()
                    .get_block_collision_shapes_at(&self.position),
            );
        }
        let moved = if self.source {
            let mut head = PistonHeadLikeProperties::default(&Block::PISTON_HEAD);
            head.facing = self.facing.to_facing();
            head.short = self.extending != (1.0 - progress < 0.25);
            head.to_state_id(&Block::PISTON_HEAD).to_state()
        } else {
            self.pushed_block_state
        };
        let offset = Self::dir_vec(self.facing, f64::from(self.amount_extended(progress)));
        boxes.extend(
            moved
                .get_block_collision_shapes_at(&self.position)
                .map(|b| b.shift(offset)),
        );
        boxes
    }

    /// Ports vanilla `PistonBlockEntity.pushEntities`: pushes entities whose
    /// bounding box intersects the moving block's swept volume during this tick.
    fn push_entities(&self, world: &Arc<World>, new_progress: f32) {
        let last = self.last_progress.load();
        let delta = f64::from(new_progress - last);
        if delta <= 0.0 {
            return;
        }

        let motion_dir = self.movement_direction();
        let amount = f64::from(self.amount_extended(last));

        // Block AABB at the current visual position (start of this tick).
        // For source=true (the piston head BE), vanilla uses the piston-head
        // collision shape — a 4-pixel-thick slab at the front face — rather than
        // the full cube. Without this, the head "sweeps" too much volume and
        // drags entities (e.g. end crystals) back with it during retraction.
        let raw_block_aabb = BoundingBox::from_block(&self.position);
        let block_aabb = if self.source {
            Self::head_shape_aabb(raw_block_aabb, self.facing)
        } else {
            raw_block_aabb
        }
        .shift(Self::dir_vec(self.facing, amount));

        // Stretch by motion to get the swept volume (one tick of animation).
        let motion = Self::dir_vec(motion_dir, delta);
        let swept = block_aabb.stretch(motion);

        for entity in world.get_entities_at_box(&swept) {
            let e = entity.get_entity();
            if e.no_physics.load(Ordering::Relaxed) {
                continue;
            }
            // Player movement is client-authoritative; vanilla still nudges them
            // via Entity.move(PISTON), but we skip them here to avoid teleport jank.
            if entity.get_player().is_some() {
                continue;
            }

            let entity_aabb = e.bounding_box.load();
            let intersection = Self::intersection_size(swept, motion_dir, entity_aabb);
            if intersection <= 0.0 {
                continue;
            }
            let push_amount = intersection.min(delta) + 0.01;
            Self::move_entity(e, motion_dir, push_amount);

            // For a retracting head, vanilla also shoves the entity OUT of the
            // piston body cube. Without this, entities get pulled into the
            // piston and "stick" to it (looks like a sticky-piston drag).
            // For a retract-head BE, `self.position` already IS the piston
            // block position (it replaces the piston during animation).
            if !self.extending && self.source {
                Self::push_out_of_piston_body(e, &self.position, motion_dir, delta);
            }
        }
    }

    /// Vanilla `getIntersectionSize`: how much `entity` overlaps `swept` along
    /// `motion_dir`. Positive means the entity is in the path of the moving block.
    fn intersection_size(
        swept: BoundingBox,
        motion_dir: BlockDirection,
        entity: BoundingBox,
    ) -> f64 {
        match motion_dir {
            BlockDirection::East => swept.max.x - entity.min.x,
            BlockDirection::West => entity.max.x - swept.min.x,
            BlockDirection::Up => swept.max.y - entity.min.y,
            BlockDirection::Down => entity.max.y - swept.min.y,
            BlockDirection::South => swept.max.z - entity.min.z,
            BlockDirection::North => entity.max.z - swept.min.z,
        }
    }

    fn move_entity(entity: &crate::entity::Entity, dir: BlockDirection, distance: f64) {
        let new_pos = entity.pos.load() + Self::dir_vec(dir, distance);
        entity.set_pos(new_pos);
    }

    /// Vanilla `push`: when a piston head retracts, shove entities that ended up
    /// inside the piston-body cube back out the opposite direction (slightly past
    /// the move they just got, so the net motion is essentially zero).
    fn push_out_of_piston_body(
        entity: &crate::entity::Entity,
        piston_pos: &BlockPos,
        motion_dir: BlockDirection,
        amount: f64,
    ) {
        let body_aabb = BoundingBox::from_block(piston_pos);
        let entity_aabb = entity.bounding_box.load();
        if !body_aabb.intersects(&entity_aabb) {
            return;
        }
        let back = motion_dir.opposite();
        let e = Self::intersection_size(body_aabb, back, entity_aabb) + 0.01;
        let f = Self::intersection_size(
            body_aabb,
            back,
            Self::aabb_intersection(body_aabb, entity_aabb),
        ) + 0.01;
        if (e - f).abs() < 0.01 {
            let distance = e.min(amount) + 0.01;
            Self::move_entity(entity, back, distance);
        }
    }

    /// Approximation of vanilla `PistonHeadBlock` collision shape: a 4-pixel
    /// (0.25 block) slab at the front face of the block in the facing direction.
    fn head_shape_aabb(block_aabb: BoundingBox, facing: BlockDirection) -> BoundingBox {
        const HEAD_THICKNESS: f64 = 0.25;
        let mut min = block_aabb.min;
        let mut max = block_aabb.max;
        match facing {
            BlockDirection::East => min.x = max.x - HEAD_THICKNESS,
            BlockDirection::West => max.x = min.x + HEAD_THICKNESS,
            BlockDirection::Up => min.y = max.y - HEAD_THICKNESS,
            BlockDirection::Down => max.y = min.y + HEAD_THICKNESS,
            BlockDirection::South => min.z = max.z - HEAD_THICKNESS,
            BlockDirection::North => max.z = min.z + HEAD_THICKNESS,
        }
        BoundingBox::new(min, max)
    }

    const fn aabb_intersection(a: BoundingBox, b: BoundingBox) -> BoundingBox {
        BoundingBox::new(
            Vector3::new(
                a.min.x.max(b.min.x),
                a.min.y.max(b.min.y),
                a.min.z.max(b.min.z),
            ),
            Vector3::new(
                a.max.x.min(b.max.x),
                a.max.y.min(b.max.y),
                a.max.z.min(b.max.z),
            ),
        )
    }

    fn write_movement_nbt(&self, nbt: &mut NbtCompound, state_id: BlockStateId) {
        let mut state = BlockStateCodec::state_to_nbt(state_id);
        // Java 26.3 uses StateHolder.CODEC for stored and clientbound movement.
        for (legacy, current) in [("Name", "id"), ("Properties", "properties")] {
            if let Some(tag) = state.child_tags.remove(legacy) {
                state.put(current, tag);
            }
        }
        nbt.put_compound(BLOCK_STATE, state);
        nbt.put_byte(FACING, self.facing.to_index().cast_signed());
        nbt.put_float(LAST_PROGRESS, self.last_progress.load());
        nbt.put_bool(EXTENDING, self.extending);
        nbt.put_bool(SOURCE, self.source);
    }

    fn finish_carried_entity(&self, world: &Arc<World>) -> bool {
        let Some(payload) = &self.carried_entity else {
            return false;
        };
        if self.payload_claimed.swap(true, Ordering::AcqRel) {
            return true;
        }
        let pos = self.position;
        let moving = world
            .get_block_state_id_if_loaded(&pos)
            .filter(|state| state.to_block() == &Block::MOVING_PISTON && self.owns_cell(world));
        if let Some(moving) = moving {
            let state = world.update_from_neighbor_shapes(self.pushed_block_state.id, &pos);
            if world
                .set_block_state_if(
                    &pos,
                    state,
                    BlockFlags::NOTIFY_LISTENERS | BlockFlags::MOVED,
                    |current| current == moving,
                )
                .is_some()
            {
                let restored = state.to_block() == self.pushed_block_state.id.to_block()
                    && world.restore_piston_block_entity(pos, payload);
                world.update_neighbors(&pos, None);
                if restored {
                    return true;
                }
            } else if self.owns_cell(world) {
                self.payload_claimed.store(false, Ordering::Release);
                return true;
            }
        }
        self.drop_carried_entity(world, payload);
        true
    }

    fn owns_cell(&self, world: &World) -> bool {
        world
            .get_block_entity(&self.position)
            .is_some_and(|current| {
                current
                    .as_any()
                    .downcast_ref::<Self>()
                    .is_some_and(|piston| std::ptr::eq(piston, self))
            })
    }

    fn drop_carried_entity(&self, world: &Arc<World>, payload: &NbtCompound) {
        let pos = self.position;
        let block = self.pushed_block_state.id.to_block();
        let expected = super::create_block_entity_for_state(self.pushed_block_state.id, pos);
        let entity = expected
            .filter(|entity| payload.get_string("id") == Some(entity.resource_location()))
            .and_then(|_| {
                let mut saved = payload.clone();
                saved.put_int("x", pos.0.x);
                saved.put_int("y", pos.0.y);
                saved.put_int("z", pos.0.z);
                super::block_entity_from_nbt(&saved)
            });
        if world.level_info.load().game_rules.block_drops {
            let params = LootContextParameters {
                world: Some(world),
                block_state: Some(self.pushed_block_state),
                position: Some(pos.to_centered_f64()),
                ..Default::default()
            };
            for mut stack in crate::block::collect_loot(world, block, &pos, &params) {
                if let Some(entity) = &entity
                    && Block::from_item_id(stack.item.id) == Some(block)
                {
                    entity.collect_item_components(&mut stack);
                }
                world.drop_stack(&pos, stack);
            }
        }
        if let Some(entity) = entity {
            entity.on_block_replaced(world, &pos);
        }
    }

    pub fn finish(&self, world: &Arc<World>) {
        if self.last_progress.load() < 1.0 {
            if self.finish_carried_entity(world) {
                return;
            }
            let pos = self.position;
            world.remove_block_entity(&pos);
            if world.get_block(&pos) == &Block::MOVING_PISTON {
                let state = if self.source {
                    Block::AIR.default_state.id
                } else {
                    world.update_from_neighbor_shapes(self.pushed_block_state.id, &pos)
                };
                world.set_block_state(&pos, state, BlockFlags::NOTIFY_ALL);
                world.update_neighbors(&pos, None);
            }
        }
    }
}

const BLOCK_STATE: &str = "blockState";
const FACING: &str = "facing";
const LAST_PROGRESS: &str = "progress";
const EXTENDING: &str = "extending";
const SOURCE: &str = "source";
const CARRIED_ENTITY: &str = "moddedmc_carried_entity";

impl BlockEntity for PistonBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn tick(&self, world: &Arc<World>) {
        let current_progress = self.current_progress.load();
        self.last_progress.store(current_progress);
        if current_progress >= 1.0 {
            if self.finish_carried_entity(world) {
                return;
            }
            let pos = self.position;
            world.remove_block_entity(&pos);
            if world.get_block(&pos) == &Block::MOVING_PISTON {
                if self.pushed_block_state.is_air() {
                    world.set_block_state(
                        &pos,
                        self.pushed_block_state.id,
                        BlockFlags::FORCE_STATE | BlockFlags::MOVED,
                    );
                } else {
                    let updated_state =
                        world.update_from_neighbor_shapes(self.pushed_block_state.id, &pos);
                    world.set_block_state(
                        &pos,
                        updated_state,
                        BlockFlags::NOTIFY_ALL | BlockFlags::MOVED,
                    );
                    world.update_neighbors(&pos, None);
                }
            }
            return;
        }
        let new_progress = (current_progress + 0.5).min(1.0);
        self.push_entities(world, new_progress);
        self.current_progress.store(new_progress);
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let pushed_block_state = nbt
            .get_compound(BLOCK_STATE)
            .and_then(|state| {
                state.get_string("id").map_or_else(
                    || BlockStateCodec::state_from_nbt(state),
                    |id| {
                        let mut saved_state = NbtCompound::new();
                        saved_state.put_string("Name", id.to_owned());
                        if let Some(properties) = state.get_compound("properties") {
                            saved_state.put_compound("Properties", properties.clone());
                        }
                        BlockStateCodec::state_from_nbt(&saved_state)
                    },
                )
            })
            .map_or(Block::AIR.default_state, BlockStateId::to_state);
        let facing = nbt
            .get_numeric_int(FACING)
            .and_then(|index| u8::try_from(index).ok())
            .and_then(BlockDirection::from_index)
            .unwrap_or(BlockDirection::Down);
        let last_progress = nbt.get_float(LAST_PROGRESS).unwrap_or(0.0);
        let extending = nbt.get_bool(EXTENDING).unwrap_or(false);
        let source = nbt.get_bool(SOURCE).unwrap_or(false);
        let carried_entity = if source {
            None
        } else {
            nbt.get_compound(CARRIED_ENTITY).cloned()
        };
        Self {
            pushed_block_state,
            position,
            facing,
            current_progress: last_progress.into(),
            last_progress: last_progress.into(),
            extending,
            source,
            carried_entity,
            payload_claimed: AtomicBool::new(false),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_movement_nbt(nbt, self.pushed_block_state.id);
        nbt.put_compound("components", NbtCompound::new());
        nbt.put_bool("keepPacked", false);
        if let Some(carried_entity) = &self.carried_entity {
            nbt.put_compound(CARRIED_ENTITY, carried_entity.clone());
        }
    }

    fn on_block_replaced(self: Arc<Self>, world: &Arc<World>, _position: &BlockPos) {
        if let Some(payload) = &self.carried_entity
            && !self.payload_claimed.swap(true, Ordering::AcqRel)
        {
            self.drop_carried_entity(world, payload);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_movement_nbt(&mut nbt, self.pushed_block_state.id.vanilla_view());
        Some(nbt)
    }

    fn update_packet_nbt(&self) -> Option<NbtCompound> {
        // Vanilla `PistonMovingBlockEntity` overrides `getUpdateTag` for chunk data
        // but does not override `getUpdatePacket`; clients animate from `CBlockEvent`.
        None
    }

    fn needs_world_ref(&self) -> bool {
        false
    }

    fn eager_pending_nbt(&self) -> bool {
        self.carried_entity.is_some()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_piston_round_trips_a_non_default_vanilla_state() {
        let mut properties = NbtCompound::new();
        properties.put_string("axis", "x".into());
        let mut state = NbtCompound::new();
        state.put_string("Name", "minecraft:oak_log".into());
        state.put_compound("Properties", properties.clone());

        let mut nbt = NbtCompound::new();
        nbt.put_compound("blockState", state);
        nbt.put_int("facing", 5);
        nbt.put_float("progress", 0.5);
        nbt.put_bool("extending", true);
        nbt.put_bool("source", false);

        let piston = PistonBlockEntity::from_nbt(&nbt, BlockPos::new(5, 60, 7));
        assert_eq!(piston.facing, BlockDirection::East);
        assert!(piston.extending);
        assert_eq!(piston.current_progress.load(), 0.5);
        assert_ne!(
            piston.pushed_block_state.id,
            Block::OAK_LOG.default_state.id
        );
        let mut saved = NbtCompound::new();
        piston.write_nbt(&mut saved);
        let mut wire_state = NbtCompound::new();
        wire_state.put_string("id", "minecraft:oak_log".into());
        wire_state.put_compound("properties", properties);
        assert_eq!(saved.get_compound("blockState"), Some(&wire_state));
        assert_eq!(saved.get_byte("facing"), Some(5));
        let reloaded = PistonBlockEntity::from_nbt(&saved, piston.position);
        assert_eq!(reloaded.pushed_block_state.id, piston.pushed_block_state.id);
        assert_eq!(saved.get_bool("keepPacked"), Some(false));
        assert!(saved.get_compound("components").is_some());
        let _ = saved.child_tags.remove("components");
        let _ = saved.child_tags.remove("keepPacked");
        assert_eq!(piston.chunk_data_nbt(), Some(saved));
        assert!(piston.update_packet_nbt().is_none());
    }

    #[test]
    fn moving_piston_saves_container_payload_without_sending_it_to_clients() {
        let mut chest = NbtCompound::new();
        chest.put_string("id", "minecraft:chest".into());
        chest.put_string("CustomName", "Carried supplies".into());
        let mut nbt = NbtCompound::new();
        nbt.put_compound(
            BLOCK_STATE,
            BlockStateCodec::state_to_nbt(Block::CHEST.default_state.id),
        );
        nbt.put_compound(CARRIED_ENTITY, chest.clone());
        let piston = PistonBlockEntity::from_nbt(&nbt, BlockPos::new(5, 60, 7));

        let mut saved = NbtCompound::new();
        piston.write_nbt(&mut saved);
        assert_eq!(saved.get_compound(CARRIED_ENTITY), Some(&chest));
        let network = piston.chunk_data_nbt();
        assert!(network.is_some_and(|tag| tag.get_compound(CARRIED_ENTITY).is_none()));
    }

    #[test]
    fn moving_piston_accepts_legacy_byte_facing_without_a_saved_state() {
        let mut nbt = NbtCompound::new();
        nbt.put_byte("facing", 2);
        let piston = PistonBlockEntity::from_nbt(&nbt, BlockPos::new(5, 60, 7));
        assert_eq!(piston.facing, BlockDirection::North);
        assert!(piston.pushed_block_state.is_air());
    }
}
