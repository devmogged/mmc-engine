use core::f32;
use std::sync::{
    Arc,
    atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering},
};

use pumpkin_data::{damage::DamageType, entity::EntityType};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{
    boundingbox::BoundingBox,
    vector3::{Axis, Vector3},
};

use crate::{
    block::blocks::bubble_column::SURFACE_UPWARD_ACCELERATION,
    plugin::api::events::player::player_teleport::TeleportCause,
    server::Server,
    world::{
        World,
        entity_islands::{self, AuditedReach},
    },
};

use super::{Entity, EntityBase, living::LivingEntity, player::Player, weak_slot::WeakSlot};

pub struct ExperienceOrbEntity {
    entity: Entity,
    /// Packed `(value: u32, count: u32)` as `(u64::from(value) << 32) | u64::from(count)`.
    value_count: AtomicU64,
    health: AtomicI32,
    orb_age: AtomicU32,
    following_player: WeakSlot<Player>,
    /// World `block_change_gen` when this orb settled into a verified resting state,
    /// or `u64::MAX` when active/unverified.
    resting_block_gen: AtomicU64,
}

impl ExperienceOrbEntity {
    #[inline]
    const fn pack_value_count(value: u32, count: u32) -> u64 {
        ((value as u64) << 32) | (count as u64)
    }

    #[inline]
    const fn unpack_value_count(packed: u64) -> (u32, u32) {
        ((packed >> 32) as u32, packed as u32)
    }

    #[inline]
    fn load_value_count(&self) -> (u32, u32) {
        Self::unpack_value_count(self.value_count.load(Ordering::Acquire))
    }

    /// Experience available to an eligible non-player collector after the spawn grace period.
    pub fn pickup_value(&self) -> u32 {
        if self.orb_age.load(Ordering::Relaxed) <= 2 {
            return 0;
        }
        self.experience_snapshot()
            .and_then(|(value, count)| value.checked_mul(count))
            .unwrap_or_default()
    }

    /// Consume a live orb of the expected value without awarding player XP.
    /// The world removal claim is also used by native player pickup.
    pub fn try_absorb(&self, expected: u32) -> bool {
        if expected == 0 || self.orb_age.load(Ordering::Relaxed) <= 2 {
            return false;
        }
        let Some(snapshot) = self.experience_snapshot() else {
            return false;
        };
        if snapshot.0.checked_mul(snapshot.1) != Some(expected) {
            return false;
        }
        self.try_debit(snapshot, u64::from(expected), || {})
    }

    /// Read the live per-unit value and count without requiring pickup grace.
    pub fn experience_snapshot(&self) -> Option<(u32, u32)> {
        let value_count = self.load_value_count();
        let world = self.entity.world.load();
        if value_count.0 == 0 || value_count.1 == 0 || !self.is_registered(&world) {
            return None;
        }
        Some(value_count)
    }

    fn is_registered(&self, world: &World) -> bool {
        self.entity.is_alive()
            && world
                .get_entity_by_id(self.entity.entity_id)
                .is_some_and(|entity| std::ptr::eq(entity.get_entity(), &raw const self.entity))
    }

    /// Consume an exact amount of XP if the live value and count still match.
    pub fn try_debit_experience(&self, expected: (u32, u32), debit: u64) -> bool {
        self.try_debit(expected, debit, || {})
    }

    fn try_debit(&self, expected: (u32, u32), debit: u64, on_pickup: impl FnOnce()) -> bool {
        let total = u64::from(expected.0) * u64::from(expected.1);
        if debit == 0 || debit > total {
            return false;
        }
        let world = self.entity.world.load_full();
        let Some(_gate) = world.try_entity_checkpoint() else {
            return false;
        };
        let expected_packed = Self::pack_value_count(expected.0, expected.1);
        if debit == total {
            if !self.is_registered(&world) {
                return false;
            }
            if self
                .value_count
                .compare_exchange(expected_packed, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return false;
            }
            let discarded = world.discard_entity_with(self, on_pickup);
            if !discarded {
                self.value_count.store(expected_packed, Ordering::Release);
            }
            return discarded;
        }
        let Some(mutation) = self.entity.try_checkpoint_mutation() else {
            return false;
        };
        if !self.is_registered(&world) {
            return false;
        }
        let remaining = total - debit;
        let value = u64::from(expected.0);
        let count = (remaining / value) as u32;
        let tail = (remaining % value) as u32;
        let next_packed = if count == 0 {
            Self::pack_value_count(tail, 1)
        } else {
            Self::pack_value_count(expected.0, count)
        };
        if self
            .value_count
            .compare_exchange(
                expected_packed,
                next_packed,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        if count != 0 && tail != 0 {
            // Keep untouched units at their original value. A fractional unit
            // needs its own entity because vanilla stacks have one shared value.
            let split = Arc::new(Self::new(
                Entity::new(
                    world.clone(),
                    self.entity.pos.load(),
                    &EntityType::EXPERIENCE_ORB,
                ),
                tail,
            ));
            split.entity.set_velocity(self.entity.velocity.load());
            split
                .orb_age
                .store(self.orb_age.load(Ordering::Relaxed), Ordering::Relaxed);
            split
                .health
                .store(self.health.load(Ordering::Relaxed), Ordering::Relaxed);
            split.init_data_tracker();
            // This publishes an existing balance, not a new XP award.
            // A cancellable spawn event could destroy the remainder.
            if !world.add_entity_silent(split) {
                self.value_count.store(expected_packed, Ordering::Release);
                return false;
            }
        }
        drop(mutation);
        on_pickup();
        true
    }

    const AIR_DRAG: f32 = 0.98;
    const DEFAULT_HEALTH: i32 = 5;

    pub fn new(entity: Entity, amount: u32) -> Self {
        entity.yaw.store(rand::random::<f32>() * 360.0);
        Self {
            entity,
            value_count: AtomicU64::new(Self::pack_value_count(amount, 1)),
            health: AtomicI32::new(Self::DEFAULT_HEALTH),
            orb_age: AtomicU32::new(0),
            following_player: WeakSlot::new(),
            resting_block_gen: AtomicU64::new(u64::MAX),
        }
    }

    /// Prepare native orb denominations for a journaled award without spawning them.
    pub fn durable_award(
        world: &Arc<World>,
        position: Vector3<f64>,
        mut amount: u32,
        mut next_id: impl FnMut() -> uuid::Uuid,
    ) -> Vec<NbtCompound> {
        let mut records = Vec::new();
        while amount != 0 {
            let value = Self::round_to_orb_size(amount);
            let entity = Entity::from_uuid(
                next_id(),
                world.clone(),
                position,
                &EntityType::EXPERIENCE_ORB,
            );
            let orb = Self::new(entity, value);
            let count = amount / value;
            orb.value_count
                .store(Self::pack_value_count(value, count), Ordering::Relaxed);
            amount %= value;
            let mut record = NbtCompound::new();
            orb.write_nbt(&mut record);
            record.put_bool(crate::world::DURABLE_ENTITY_MARKER, true);
            records.push(record);
        }
        records
    }

    /// Only nonempty, persisted orb images can be reconstructed from a publication.
    #[must_use]
    pub fn is_durable_record(record: &NbtCompound) -> bool {
        record.get_string("id") == Some("minecraft:experience_orb")
            && record.get_bool(crate::world::DURABLE_ENTITY_MARKER) == Some(true)
            && record.get_short("Value").is_some_and(|value| value > 0)
            && record.get_int("Count").is_some_and(|count| count > 0)
            && record.get_short("Health").is_some_and(|health| health > 0)
    }

    pub fn spawn(world: &Arc<World>, position: Vector3<f64>, amount: u32) {
        Self::spawn_with_direction(world, position, Vector3::new(0.0, 0.0, 0.0), amount);
    }

    fn new_with_direction(
        world: &Arc<World>,
        position: Vector3<f64>,
        direction: Vector3<f64>,
        amount: u32,
    ) -> Self {
        let entity = Entity::new(world.clone(), position, &EntityType::EXPERIENCE_ORB);
        let orb = Self::new(entity, amount);
        let mut velocity = Vector3::new(
            (rand::random::<f64>() * 0.2 - 0.1) * 2.0,
            rand::random::<f64>() * 0.2 * 2.0,
            (rand::random::<f64>() * 0.2 - 0.1) * 2.0,
        );
        if direction.length_squared() > 0.0 && direction.dot(&velocity) < 0.0 {
            velocity = velocity.multiply(-1.0, -1.0, -1.0);
        }
        let size = orb.entity.bounding_box.load().get_average_side_length();
        let offset = direction.normalize() * (size * 0.5);
        orb.entity.set_pos(position.add(&offset));
        orb.entity.set_velocity(velocity);
        if !world.is_space_empty(orb.entity.bounding_box.load()) {
            orb.unstuck_if_possible(size);
        }
        orb
    }

    fn unstuck_if_possible(&self, max_distance: f64) {
        let bounding_box = self.entity.bounding_box.load();
        let size = bounding_box.max - bounding_box.min;
        let center = (bounding_box.min + bounding_box.max) * 0.5;
        let half_distance = Vector3::new(max_distance, max_distance, max_distance) * 0.5;
        let allowed_centers = BoundingBox {
            min: center - half_distance,
            max: center + half_distance,
        };
        let world = self.entity.world.load();
        let (mut collisions, _) =
            world.get_block_collisions(allowed_centers.expand(size.x, size.y, size.z), self);
        {
            let border = world
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let half = border.new_diameter * 0.5;
            let epsilon = f64::from(1.0e-5f32);
            collisions.retain(|shape| {
                shape.min.x >= border.center_x - half
                    && shape.max.x - epsilon < border.center_x + half
                    && shape.min.z >= border.center_z - half
                    && shape.max.z - epsilon < border.center_z + half
            });
        };
        let expanded_collisions = collisions
            .into_iter()
            .map(|shape| shape.expand(size.x * 0.5, size.y * 0.5, size.z * 0.5));
        if let Some(position) = closest_free_center(allowed_centers, center, expanded_collisions) {
            self.entity
                .set_pos(position.add_raw(0.0, -size.y * 0.5, 0.0));
        }
    }

    pub fn spawn_with_direction(
        world: &Arc<World>,
        position: Vector3<f64>,
        direction: Vector3<f64>,
        amount: u32,
    ) {
        if crate::entity::player::connectionless_actor::capture_experience(world, amount) {
            return;
        }
        let mut amount = amount;
        while amount > 0 {
            let i = Self::round_to_orb_size(amount);
            amount -= i;
            let orb = Arc::new(Self::new_with_direction(world, position, direction, i));
            world.spawn_entity(orb);
        }
    }

    /// Vanilla `ExperienceOrb.followNearbyPlayer`
    /// accelerate towards a player within 8 blocks.
    fn follow_nearby_player(&self) {
        let entity = &self.entity;
        let pos = entity.pos.load();
        let current = self.following_player.get();
        let had_target = current.is_some();
        let target_player = match current {
            Some(player)
                if !player.get_entity().is_removed()
                    && !player.is_spectator()
                    && player.get_entity().pos.load().squared_distance_to_vec(&pos) <= 64.0 =>
            {
                Some(player)
            }
            _ => {
                let nearest = entity.world.load().get_nearest_player(pos, 8.0, |player| {
                    !player.is_spectator() && !player.living_entity.is_dead_or_dying()
                });
                nearest.map_or_else(
                    || {
                        if had_target {
                            self.following_player.clear();
                        }
                        None
                    },
                    |player| {
                        self.following_player.set(&player);
                        Some(player)
                    },
                )
            }
        };
        let Some(player) = target_player else {
            return;
        };

        let target = player.get_entity();
        let target_pos = target
            .pos
            .load()
            .add_raw(0.0, target.get_eye_height() / 2.0, 0.0);
        let delta = target_pos.sub(&pos);
        let power = 1.0 - delta.length() / 8.0;
        entity
            .velocity
            .store(entity.velocity.load() + delta.normalize() * (power * power * 0.1));
        entity.velocity_dirty.store(true, Ordering::SeqCst);
    }

    #[inline]
    fn can_rest_pos(&self, world: &World) -> Option<Vector3<f64>> {
        let entity = &self.entity;
        if !entity.on_ground.load(Ordering::Relaxed)
            || entity.removed.load(Ordering::Relaxed)
            || entity.no_physics.load(Ordering::Relaxed)
            || entity.first_tick.load(Ordering::Relaxed)
            || entity.yaw.load().to_bits() != entity.last_yaw.load().to_bits()
            || entity.touching_water.load(Ordering::Relaxed)
            || entity.touching_lava.load(Ordering::Relaxed)
            || entity.touching_native_fluid.load(Ordering::Relaxed)
            || entity.is_in_powder_snow.load(Ordering::Relaxed)
            || entity.was_in_powder_snow.load(Ordering::Relaxed)
            || entity.fire_ticks.load(Ordering::Relaxed) > 0
            || entity.has_visual_fire.load(Ordering::Relaxed)
            || (entity.flags.load(Ordering::Relaxed) & 1) != 0
            || entity.has_any_internal_flag(
                super::INTERNAL_FLAG_HAS_PORTAL_MANAGER
                    | super::INTERNAL_FLAG_HAS_VEHICLE
                    | super::INTERNAL_FLAG_HAS_PASSENGERS,
                Ordering::Relaxed,
            )
            || entity.portal_cooldown.load(Ordering::Relaxed) != 0
            || entity.riding_cooldown.load(Ordering::Relaxed) != 0
        {
            return None;
        }
        if entity.velocity.load() != Vector3::default() || entity.has_movement_multiplier() {
            return None;
        }
        if world.collidable_entity_count.load(Ordering::Relaxed) != 0
            && world.has_collidable_entity_near(&entity.bounding_box.load().expand(1.5, 1.5, 1.5))
        {
            return None;
        }
        let pos = entity.pos.load();
        (pos == entity.last_pos.load() && pos.y >= f64::from(world.get_bottom_y()) - 64.0)
            .then_some(pos)
    }

    #[inline]
    fn can_rest(&self, world: &World) -> bool {
        self.can_rest_pos(world).is_some()
    }

    #[inline]
    fn resting_pos(&self, world: &World) -> Option<Vector3<f64>> {
        let packed_section = self.entity.packed_section_pos.load(Ordering::Relaxed);
        if self.resting_block_gen.load(Ordering::Relaxed)
            == world.section_block_change_gen(packed_section)
        {
            self.can_rest_pos(world)
        } else {
            None
        }
    }

    const fn round_to_orb_size(value: u32) -> u32 {
        if value >= 2477 {
            2477
        } else if value >= 1237 {
            1237
        } else if value >= 617 {
            617
        } else if value >= 307 {
            307
        } else if value >= 149 {
            149
        } else if value >= 73 {
            73
        } else if value >= 37 {
            37
        } else if value >= 17 {
            17
        } else if value >= 7 {
            7
        } else if value >= 3 {
            3
        } else {
            1
        }
    }
}

fn closest_free_center(
    allowed_centers: BoundingBox,
    center: Vector3<f64>,
    collisions: impl Iterator<Item = BoundingBox>,
) -> Option<Vector3<f64>> {
    // Subtract expanded collision boxes, matching vanilla's ONLY_FIRST shape operation.
    let mut free_boxes = vec![allowed_centers];
    for collision in collisions {
        let mut remaining = Vec::new();
        for mut free in free_boxes {
            if !free.intersects(&collision) {
                remaining.push(free);
                continue;
            }
            for axis in [Axis::X, Axis::Y, Axis::Z] {
                if free.min.get_axis(axis) < collision.min.get_axis(axis) {
                    let mut piece = free;
                    piece.max.set_axis(axis, collision.min.get_axis(axis));
                    remaining.push(piece);
                    free.min.set_axis(axis, collision.min.get_axis(axis));
                }
                if free.max.get_axis(axis) > collision.max.get_axis(axis) {
                    let mut piece = free;
                    piece.min.set_axis(axis, collision.max.get_axis(axis));
                    remaining.push(piece);
                    free.max.set_axis(axis, collision.max.get_axis(axis));
                }
            }
        }
        free_boxes = remaining;
    }
    free_boxes
        .into_iter()
        .map(|free| {
            Vector3::new(
                center.x.clamp(free.min.x, free.max.x),
                center.y.clamp(free.min.y, free.max.y),
                center.z.clamp(free.min.z, free.max.z),
            )
        })
        .min_by(|a, b| {
            a.squared_distance_to_vec(&center)
                .total_cmp(&b.squared_distance_to_vec(&center))
        })
}

impl EntityBase for ExperienceOrbEntity {
    /// Vanilla `ExperienceOrb.doWaterSplashEffect` does nothing.
    fn do_water_splash_effect(&self, _caller: &dyn EntityBase) {}

    fn is_trivially_isolated(&self) -> bool {
        if self.resting_block_gen.load(Ordering::Relaxed) == u64::MAX
            || self.orb_age.load(Ordering::Relaxed) >= 6000
        {
            return false;
        }
        let world = self.entity.world.load();
        self.resting_pos(&world)
            .is_some_and(|pos| !world.has_nearby_alive_player(pos, 8.5))
    }

    fn tick_isolated(&self, _caller: &dyn EntityBase, _server: &Server) {
        self.orb_age.fetch_add(1, Ordering::Relaxed);
    }

    fn try_sleep_schedule(
        &self,
        world: &World,
        current_tick: u64,
    ) -> Option<crate::world::sleeping_entities::SleepSchedule> {
        if self.resting_block_gen.load(Ordering::Relaxed) == u64::MAX {
            return None;
        }
        let age = self.orb_age.load(Ordering::Relaxed);
        // Wait until past the 2-tick initial pickup delay and stop before despawn tick 6000.
        if age <= 2 || age >= 6000 {
            return None;
        }
        let pos = self.resting_pos(world)?;
        if world.has_nearby_alive_player(pos, 8.5) {
            return None;
        }
        let wake_tick = current_tick.saturating_add(u64::from(6000 - age));
        Some(crate::world::sleeping_entities::SleepSchedule {
            wake_tick,
            player_proximity: Some(pos),
        })
    }

    fn catch_up_sleep(&self, current_tick: u64) {
        if let Some(elapsed) = self.entity.claim_sleep_elapsed(current_tick)
            && elapsed > 0
        {
            let delta = u32::try_from(elapsed).unwrap_or(u32::MAX);
            self.entity.tick_count.fetch_add(
                i32::try_from(elapsed).unwrap_or(i32::MAX),
                Ordering::Relaxed,
            );
            self.orb_age.fetch_add(delta, Ordering::Relaxed);
        }
    }

    fn audited_reach(&self) -> Option<AuditedReach> {
        let entity = &self.entity;
        let world = entity.world.load();
        if self
            .resting_pos(&world)
            .is_some_and(|pos| !world.has_nearby_alive_player(pos, 8.5))
        {
            return Some(AuditedReach {
                bounding_box: entity.bounding_box.load(),
                motion: (0.0, 0.0),
                entities: -1.0,
                players: 0.0,
                block_reads: 1.0,
                route: None,
                changes_blocks: false,
                pushable: false,
                full_column_block_reads: false,
                global: false,
                links: entity_islands::links_of_simple(self),
            });
        }
        let fluid_push = super::max_fluid_push_speed(world.dimension.fast_lava);
        let velocity = entity.velocity.load();
        let horizontal = velocity.x.hypot(velocity.z) + fluid_push;
        let vertical =
            velocity.y.abs() + self.get_gravity() + SURFACE_UPWARD_ACCELERATION + fluid_push;
        let moved_box = entity
            .bounding_box
            .load()
            .expand(horizontal, vertical, horizontal);
        let entities = if world.collidable_entity_count.load(Ordering::Relaxed) > 0
            && world.has_collidable_entity_near(&moved_box.expand(1.0, 1.0, 1.0))
        {
            0.0
        } else {
            -1.0
        };
        let mut reach = AuditedReach {
            bounding_box: entity.bounding_box.load(),
            motion: (horizontal, vertical),
            entities,
            players: 0.0,
            block_reads: 2.0,
            route: None,
            changes_blocks: false,
            pushable: false,
            full_column_block_reads: false,
            global: false,
            links: entity_islands::links_of_simple(self),
        };
        reach.scan_contact_blocks(&world);
        Some(reach)
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        nbt.put_short("Health", self.health.load(Ordering::Relaxed) as i16);
        let (value, count) = self.load_value_count();
        nbt.put_short("Value", value as i16);
        nbt.put_int("Count", count as i32);
    }

    fn teleport_with_cause(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
        cause: TeleportCause,
    ) -> Option<Vector3<f64>> {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.resting_block_gen.store(u64::MAX, Ordering::Relaxed);
        self.entity
            .teleport_with_event(position, yaw, pitch, &world, cause)
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.resting_block_gen.store(u64::MAX, Ordering::Relaxed);
        self.health.store(
            nbt.get_short("Health")
                .map_or(Self::DEFAULT_HEALTH, i32::from),
            Ordering::Relaxed,
        );
        let (mut value, _) = self.load_value_count();
        if let Some(v) = nbt.get_short("Value") {
            value = u32::try_from(v).unwrap_or_default();
        }
        let count = nbt
            .get_int("Count")
            .and_then(|count| u32::try_from(count).ok())
            .filter(|&count| count > 0)
            .unwrap_or(1);
        self.value_count
            .store(Self::pack_value_count(value, count), Ordering::Release);
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let entity = &self.entity;
        let world = entity.world.load();
        let packed_section = entity.packed_section_pos.load(Ordering::Relaxed);
        let block_gen = world.section_block_change_gen(packed_section);
        let mut followed = false;
        if self.resting_block_gen.load(Ordering::Relaxed) == block_gen && self.can_rest(&world) {
            self.follow_nearby_player();
            followed = true;
            if entity.velocity.load() == Vector3::default() {
                let age = self.orb_age.fetch_add(1, Ordering::Relaxed);
                if age >= 6000 {
                    entity.remove();
                }
                return;
            }
        }
        if self.resting_block_gen.load(Ordering::Relaxed) != u64::MAX {
            self.resting_block_gen.store(u64::MAX, Ordering::Relaxed);
        }

        entity.tick(caller, server);
        let bounding_box = entity.bounding_box.load();

        let original_velo = entity.velocity.load();

        let mut velo = original_velo;

        let no_physics = !world.is_space_empty(bounding_box.expand(-1.0e-7, -1.0e-7, -1.0e-7));
        self.entity.no_physics.store(no_physics, Ordering::Relaxed);
        // TODO: isSubmergedIn
        if !no_physics {
            velo.y -= self.get_gravity();
        }

        entity.velocity.store(velo);
        if !followed {
            self.follow_nearby_player();
        }
        let velo = entity.velocity.load();

        entity.move_entity(caller, velo);

        entity.apply_effects_from_blocks(caller);

        let on_ground = entity.on_ground.load(Ordering::Relaxed);
        let mut friction = Self::AIR_DRAG;
        if on_ground {
            let pos = entity.get_on_pos_with_offset(0.999_999);
            let block = world.get_block(&pos);
            friction *= block.slipperiness;
        }
        let mut velocity = entity.velocity.load() * f64::from(friction);
        if on_ground && velo.y < -self.get_gravity() {
            velocity.y = -velo.y * 0.4;
        }
        if on_ground && velocity.y.abs() <= 0.0 && velocity.horizontal_length_squared() < 1.0e-12 {
            velocity.x = 0.0;
            velocity.z = 0.0;
        }
        entity.velocity.store(velocity);

        let age = self.orb_age.fetch_add(1, Ordering::Relaxed);
        if age >= 6000 {
            entity.remove();
        } else if entity.packed_section_pos.load(Ordering::Relaxed) == packed_section
            && world.section_block_change_gen(packed_section) == block_gen
            && self.can_rest(&world)
            && world.is_box_pure_air(entity.bounding_box.load().expand(-1.0e-7, -1.0e-7, -1.0e-7))
        {
            self.resting_block_gen.store(block_gen, Ordering::Relaxed);
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn receives_player_touch(&self) -> bool {
        true
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if self.entity.is_invulnerable_to(&damage_type, cause) {
            return false;
        }

        let event_world = self.entity.world.load_full();
        let mut event = crate::plugin::api::events::entity::entity_damage::EntityDamageEvent::new(
            event_world.clone(),
            self.entity.entity_id,
            damage_type,
            amount,
        )
        .with_source(
            cause.map(|entity| entity.get_entity().entity_id),
            source.map(|entity| entity.get_entity().entity_id),
        );
        if let Some(server) = event_world.server.upgrade() {
            event = server.plugin_manager.fire_blocking(&server, event);
        }
        if event.cancelled {
            return false;
        }
        if !event.damage.is_finite() || event.damage <= 0.0 {
            return false;
        }

        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        self.entity.velocity_dirty.store(true, Ordering::Relaxed);
        let mut health = self.health.load(Ordering::Relaxed);
        loop {
            let remaining = (health as f32 - event.damage) as i32;
            match self.health.compare_exchange_weak(
                health,
                remaining,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if remaining <= 0 {
                        self.entity.remove();
                    }
                    return true;
                }
                Err(current) => health = current,
            }
        }
    }

    fn on_player_collision(&self, player: &Arc<Player>) {
        self.catch_up_sleep(self.entity.world.load().current_sleep_tick());
        let can_pickup = player
            .experience_pick_up_delay
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
        if can_pickup
            && let Some(expected) = self.experience_snapshot()
            && self.try_debit(expected, u64::from(expected.0), || {
                player.living_entity.pickup(&self.entity, 1);
            })
        {
            let amount = expected.0 as i32;
            let remaining = player.apply_mending_from_xp(amount);
            if remaining > 0 {
                player.add_experience_points(remaining);
            }
        }
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }
    fn get_gravity(&self) -> f64 {
        0.03
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
