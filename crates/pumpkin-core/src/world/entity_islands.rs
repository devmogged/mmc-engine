//! Splits a tick's entities into islands that touch disjoint state. Each island ticks in list
//! order on its own thread, which gives the same result as ticking the whole list in order.

use std::collections::VecDeque;

#[cfg(debug_assertions)]
use std::sync::Arc;

use pumpkin_data::{Block, attributes::Attributes, entity::EntityType, tag, tag::Taggable};
use pumpkin_util::math::{
    boundingbox::BoundingBox, get_section_cord, vector2::Vector2, vector3::Vector3,
};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use pumpkin_config::world::EntityIslandsConfig;
use pumpkin_world::chunk::CHUNK_WIDTH;

use crate::block::blocks::redstone::SIGNAL_MAX;
use crate::entity::vehicle::minecart::AbstractMinecart;
use crate::entity::velocity_transfer::PUSH_STRENGTH;
use crate::entity::{EntityBase, projectile::wind_charge::WindChargeEntity, tnt::TNTEntity};
use crate::plugin::api::events::block::block_physics::BlockPhysicsEvent;
use crate::plugin::api::events::{
    block::entity_block_form::EntityBlockFormEvent,
    entity::{
        EntityBreedEvent, EntityChangeBlockEvent, EntityMountEvent, EntityPoseChangeEvent,
        EntitySpawnEvent, EntityTargetEvent, EntityToggleSitEvent, PigZombieAngerEvent,
        StriderTemperatureChangeEvent,
    },
    vehicle::{vehicle_enter::VehicleEnterEvent, vehicle_update::VehicleUpdateEvent},
    world::GenericGameEvent,
};
use crate::plugin::{PluginManager, server::packet::PacketSentEvent};
use crate::world::World;

/// Reach of same-tick neighbour updates: a full wire line, the powered block and one component.
pub(crate) const BLOCK_UPDATE_REACH: f64 = SIGNAL_MAX as f64 + 2.0;

/// Grid cell size for large boxes.
const CELL_SIZE: f64 = 16.0;
const SMALL_CELL_SIZE: f64 = 4.0;
const FINE_CELL_SIZE: f64 = 2.0;
const MIN_COLUMN_DENSITY: usize = 32;

/// Largest speed one `Entity.push` adds.
const PUSH_SPEED: f64 = PUSH_STRENGTH * std::f64::consts::SQRT_2;

/// Extra motion covered by the contact block scan.
const SCAN_SLACK: f64 = 0.5;

/// Minimum probe margin for conservative neighbour effects.
const PUSH_SLACK: f64 = 3.0 * PUSH_SPEED;

// Larger regions retain the conservative contact-write fallback.
const MAX_CONTACT_SECTIONS: i64 = 64;
const MAX_CONTACT_BLOCKS: usize = 4096;

// Cell operations and candidate visits allowed in each planning phase.
const MAX_PLANNING_WORK: usize = 262_144;

struct PlanningBudget {
    remaining: usize,
}

impl Default for PlanningBudget {
    fn default() -> Self {
        Self {
            remaining: MAX_PLANNING_WORK,
        }
    }
}

impl PlanningBudget {
    fn for_entities(count: usize) -> Self {
        Self {
            remaining: MAX_PLANNING_WORK.max(count.saturating_mul(128)),
        }
    }

    fn spend(&mut self, work: usize) -> Option<()> {
        self.remaining = self.remaining.checked_sub(work)?;
        Some(())
    }

    fn cells(
        &mut self,
        area: &BoundingBox,
        size: f64,
    ) -> Option<[std::ops::RangeInclusive<i32>; 2]> {
        // Block reads intentionally span all Y levels.
        if area.min.y.is_nan() || area.max.y.is_nan() || area.min.y > area.max.y {
            return None;
        }
        let x = cells_of(area.min.x, area.max.x, size)?;
        let z = cells_of(area.min.z, area.max.z, size)?;
        self.spend(cell_count(&x)?.checked_mul(cell_count(&z)?)?)?;
        Some([x, z])
    }

    fn validate_bounds(&mut self, area: &BoundingBox, size: f64) -> Option<()> {
        if area.min.y.is_nan() || area.max.y.is_nan() || area.min.y > area.max.y {
            return None;
        }
        let x = cells_of(area.min.x, area.max.x, size)?;
        let z = cells_of(area.min.z, area.max.z, size)?;
        let count = cell_count(&x)?.checked_mul(cell_count(&z)?)?;
        if count > self.remaining {
            return None;
        }
        self.spend(1)
    }
}

const MIN_PARALLEL_ENTITIES: usize = 16;
const SERIAL_PROBE_INTERVAL: u8 = 20;
const PARALLEL_SHARE_DIVISOR: usize = 4;

#[derive(Default)]
pub(super) struct Schedule {
    entity_count: usize,
    ticks_until_probe: u8,
}

impl Schedule {
    pub(super) const fn should_plan(&mut self, entity_count: usize) -> bool {
        if entity_count < MIN_PARALLEL_ENTITIES {
            self.entity_count = entity_count;
            self.ticks_until_probe = 0;
            return false;
        }
        // Only reset the serial cooldown on a material population change so ±1 spawn/despawn
        // churn in exploring worlds does not re-plan and discard every tick.
        let threshold = if self.entity_count / 8 > 16 {
            self.entity_count / 8
        } else {
            16
        };
        if self.entity_count == 0 || entity_count.abs_diff(self.entity_count) >= threshold {
            self.entity_count = entity_count;
            self.ticks_until_probe = 0;
        }
        if self.ticks_until_probe > 0 {
            self.ticks_until_probe -= 1;
            return false;
        }
        self.entity_count = entity_count;
        true
    }

    pub(super) const fn record_plan(&mut self, largest_island: usize) -> bool {
        // A dominant island leaves too little parallel work to pay for planning.
        let parallel =
            largest_island < self.entity_count - self.entity_count / PARALLEL_SHARE_DIVISOR;
        // Only the serial preference is cached; parallel ticks always use a fresh plan.
        self.ticks_until_probe = if parallel {
            0
        } else {
            SERIAL_PROBE_INTERVAL - 1
        };
        parallel
    }
}

/// A plugin listens to an event an entity tick can fire. Its handler may touch anything,
/// so the tick runs in list order.
// TODO: more events fire during entity ticks, e.g. the damage and explosion events.
#[must_use]
pub(super) fn plugins_observe_entity_ticks(plugins: &PluginManager) -> bool {
    plugins.has_handlers::<EntityTargetEvent>()
        || plugins.has_handlers::<EntityBreedEvent>()
        || plugins.has_handlers::<PigZombieAngerEvent>()
        || plugins.has_handlers::<EntityToggleSitEvent>()
        || plugins.has_handlers::<EntityBlockFormEvent>()
        || plugins.has_handlers::<EntityChangeBlockEvent>()
        || plugins.has_handlers::<StriderTemperatureChangeEvent>()
        || plugins.has_handlers::<EntityPoseChangeEvent>()
        || plugins.has_handlers::<EntitySpawnEvent>()
        || plugins.has_handlers::<GenericGameEvent>()
        || plugins.has_handlers::<PacketSentEvent>()
        // Every vehicle tick, and a minecart picking up a mob.
        || plugins.has_handlers::<VehicleUpdateEvent>()
        || plugins.has_handlers::<EntityMountEvent>()
        || plugins.has_handlers::<VehicleEnterEvent>()
}

pub(super) fn plugins_observe_passive_block_writes(plugins: &PluginManager) -> bool {
    plugins.has_handlers::<BlockPhysicsEvent>()
}

/// Block effects another entity can trigger, and any notifications around the owner.
pub struct PassiveBlockWrites {
    pub blocks: BoundingBox,
    pub notification_radius: f64,
}

/// What one entity can read or change next tick.
#[derive(Clone, Debug)]
pub struct TickReach {
    /// Space it can occupy during the tick.
    pub body: BoundingBox,
    /// Touches entities whose body overlaps this.
    pub entities: BoundingBox,
    /// When false, this entity reads no other entities during its tick (e.g. a resting item
    /// off its merge tick with no collidable entities in the world). Its own `body` is still
    /// indexed so merging items or players that overlap it still join its island.
    pub reads_entities: bool,
    /// Touches players whose body overlaps this.
    pub players: BoundingBox,
    pub block_reads: BoundingBox,
    pub block_writes: Option<BoundingBox>,
    /// Can act anywhere in the world.
    pub global: bool,
    /// Entities and players touched at any distance.
    pub links: Vec<i32>,
}

impl TickReach {
    /// Anything within `radius` of the box.
    #[must_use]
    pub fn conservative(bounding_box: &BoundingBox, radius: f64, links: Vec<i32>) -> Self {
        let body = bounding_box.expand(radius, radius, radius);
        let block_writes = body.expand(BLOCK_UPDATE_REACH, BLOCK_UPDATE_REACH, BLOCK_UPDATE_REACH);
        Self {
            body,
            entities: body,
            reads_entities: true,
            players: body,
            block_reads: block_writes,
            block_writes: Some(block_writes),
            global: false,
            links,
        }
    }
}

/// Reach of an audited entity, as distances from its body.
#[derive(Clone, Debug)]
pub struct AuditedReach {
    pub bounding_box: BoundingBox,
    /// Horizontal and vertical distance it can move by itself.
    pub motion: (f64, f64),
    pub entities: f64,
    pub players: f64,
    pub block_reads: f64,
    /// Area where block changes make it recompute its path.
    pub route: Option<BoundingBox>,
    pub changes_blocks: bool,
    /// Whether `Entity::push` / `LivingEntity::push_entities` can push or be pushed by this entity.
    pub pushable: bool,
    /// Whether pathfinding / water-column scans can read blocks all the way down the chunk column.
    pub full_column_block_reads: bool,
    pub global: bool,
    pub links: Vec<i32>,
}

struct ContactSectionCache {
    last: Option<((i32, i32, i32), bool)>,
    map: FxHashMap<(i32, i32, i32), bool>,
}

thread_local! {
    /// Per-worker cache of `contact_section_may_change_blocks` during entity-island reach collection.
    static CONTACT_SECTION_CACHE: std::cell::RefCell<Option<ContactSectionCache>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct ContactSectionCacheGuard;

impl ContactSectionCacheGuard {
    pub(crate) fn enter() -> Self {
        CONTACT_SECTION_CACHE.with(|cell| {
            *cell.borrow_mut() = Some(ContactSectionCache {
                last: None,
                map: FxHashMap::default(),
            });
        });
        Self
    }
}

impl Drop for ContactSectionCacheGuard {
    fn drop(&mut self) {
        CONTACT_SECTION_CACHE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

#[inline]
fn contact_section_may_change_blocks_cached(world: &World, x: i32, y: i32, z: i32) -> bool {
    CONTACT_SECTION_CACHE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(cache) = guard.as_mut()
        {
            let key = (x, y, z);
            if let Some((last_key, last_val)) = cache.last
                && last_key == key
            {
                return last_val;
            }
            let val = *cache
                .map
                .entry(key)
                .or_insert_with(|| contact_section_may_change_blocks(world, x, y, z));
            cache.last = Some((key, val));
            return val;
        }
        contact_section_may_change_blocks(world, x, y, z)
    })
}

impl AuditedReach {
    /// Flags blocks it can touch that change or teleport on contact.
    pub fn scan_contact_blocks(&mut self, world: &World) {
        let area = self
            .bounding_box
            .expand(
                self.motion.0 + SCAN_SLACK,
                self.motion.1 + SCAN_SLACK,
                self.motion.0 + SCAN_SLACK,
            )
            // Blocks stepped and landed on.
            .expand_towards(0.0, -1.0, 0.0);
        let blocks = (|| {
            let x = cells_of(area.min.x, area.max.x, 1.0)?;
            let y = cells_of(area.min.y, area.max.y, 1.0)?;
            let z = cells_of(area.min.z, area.max.z, 1.0)?;
            cell_count(&x)?
                .checked_mul(cell_count(&y)?)?
                .checked_mul(cell_count(&z)?)
        })();
        if blocks.is_none_or(|blocks| blocks > MAX_CONTACT_BLOCKS) {
            self.global = true;
            return;
        }
        let (min, max) = (area.min_block_pos().0, area.max_block_pos().0);
        let bottom = world.get_bottom_y();
        let top = world.get_top_y();
        let clamped_min_y = min.y.max(bottom);
        let clamped_max_y = max.y.min(top);
        let sx0 = get_section_cord(min.x);
        let sx1 = get_section_cord(max.x);
        let sy0 = get_section_cord(clamped_min_y);
        let sy1 = get_section_cord(clamped_max_y);
        let sz0 = get_section_cord(min.z);
        let sz1 = get_section_cord(max.z);
        let mut scan_section = |sx: i32, sy: i32, sz: i32| -> bool {
            if !contact_section_may_change_blocks_cached(world, sx, sy, sz) {
                return false;
            }
            let start = Vector3::new(sx, sy, sz) * CHUNK_WIDTH as i32;
            let end = start.add_raw(
                CHUNK_WIDTH as i32 - 1,
                CHUNK_WIDTH as i32 - 1,
                CHUNK_WIDTH as i32 - 1,
            );
            let x0 = (min.x.max(start.x) & 15) as usize;
            let x1 = (max.x.min(end.x) & 15) as usize;
            let y0 = (clamped_min_y.max(start.y) & 15) as usize;
            let y1 = (clamped_max_y.min(end.y) & 15) as usize;
            let z0 = (min.z.max(start.z) & 15) as usize;
            let z1 = (max.z.min(end.z) & 15) as usize;
            let scanned = world.with_cached_chunk(&Vector2::new(sx, sz), |chunk| {
                let sec_idx = sy - get_section_cord(chunk.section.min_y);
                let Ok(sec_idx) = usize::try_from(sec_idx) else {
                    return;
                };
                let sections = chunk
                    .section
                    .block_sections
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(section) = sections.get(sec_idx) else {
                    return;
                };
                for ly in y0..=y1 {
                    for lz in z0..=z1 {
                        for lx in x0..=x1 {
                            let state = section.get(lx, ly, lz);
                            if state == pumpkin_data::BlockStateId::AIR {
                                continue;
                            }
                            let block = Block::from_state_id(state);
                            // Shrieker warnings can affect players beyond block-update reach.
                            if block.id == Block::END_GATEWAY.id
                                || block.id == Block::SCULK_SHRIEKER.id
                            {
                                self.global = true;
                                return;
                            }
                            if !self.changes_blocks && changes_on_contact(block) {
                                self.changes_blocks = true;
                            }
                        }
                    }
                }
            });
            if scanned.is_none() {
                self.changes_blocks = true;
            }
            self.global
        };
        if sx0 == sx1 && sy0 == sy1 && sz0 == sz1 {
            scan_section(sx0, sy0, sz0);
            return;
        }
        for sx in sx0..=sx1 {
            for sz in sz0..=sz1 {
                for sy in sy0..=sy1 {
                    if scan_section(sx, sy, sz) {
                        return;
                    }
                }
            }
        }
    }
}

/// Blocks whose contact, step or landing callbacks change blocks or change dimension.
// TODO: a touched tripwire updates hooks about 40 blocks along the wire, past the
// `BLOCK_UPDATE_REACH` that the writer's reach adds.
#[inline]
fn changes_on_contact(block: &Block) -> bool {
    matches!(
        block.id,
        pumpkin_data::BlockId::DETECTOR_RAIL
            | pumpkin_data::BlockId::TRIPWIRE
            | pumpkin_data::BlockId::REDSTONE_ORE
            | pumpkin_data::BlockId::DEEPSLATE_REDSTONE_ORE
            | pumpkin_data::BlockId::BIG_DRIPLEAF
            | pumpkin_data::BlockId::TURTLE_EGG
            | pumpkin_data::BlockId::POWDER_SNOW
            | pumpkin_data::BlockId::SCULK_SHRIEKER
            | pumpkin_data::BlockId::SCULK_SENSOR
            | pumpkin_data::BlockId::CALIBRATED_SCULK_SENSOR
            | pumpkin_data::BlockId::LILY_PAD
            | pumpkin_data::BlockId::FARMLAND
            | pumpkin_data::BlockId::NETHER_PORTAL
            | pumpkin_data::BlockId::END_PORTAL
    ) || block.has_tag(&tag::Block::MINECRAFT_PRESSURE_PLATES)
}

pub enum EntityReach {
    Audited(AuditedReach),
    Conservative(TickReach),
}

#[derive(Clone, Copy)]
pub(crate) enum BlockWriteCheck {
    Unconditional,
    /// Contact callbacks anywhere in the reach body.
    Contact,
}

const MOD_BEHAVIOR_OVERRIDES: u32 = crate::entity::mob::carrier_behavior::TICK
    | crate::entity::mob::carrier_behavior::TRAVEL
    | crate::entity::mob::carrier_behavior::REPLACE_TRAVEL
    | crate::entity::mob::carrier_behavior::GROUND_MOVEMENT
    | crate::entity::mob::carrier_behavior::MOVE_CONTROL;

fn mob_conservative_writes_blocks(mob: &dyn crate::entity::mob::Mob) -> bool {
    let me = mob.get_mob_entity();
    if me.carrier_behavior_disabled(MOD_BEHAVIOR_OVERRIDES) {
        !me.carrier_behavior_disabled(crate::entity::mob::carrier_behavior::NO_BLOCK_WRITES)
    } else {
        mob.conservative_writes_blocks()
    }
}

fn mob_conservative_body_margin(mob: &dyn crate::entity::mob::Mob) -> Option<f64> {
    let me = mob.get_mob_entity();
    if me.carrier_behavior_disabled(MOD_BEHAVIOR_OVERRIDES) {
        me.carrier_behavior_disabled(crate::entity::mob::carrier_behavior::LOCAL_REACH)
            .then_some(2.5)
    } else {
        mob.conservative_body_margin()
    }
}

impl EntityReach {
    #[must_use]
    pub(crate) fn block_write_check(&self, entity: &dyn EntityBase) -> BlockWriteCheck {
        match self {
            Self::Audited(audited) if !audited.changes_blocks => BlockWriteCheck::Contact,
            // Chest carts change blocks only through contact callbacks along their move. Knockback
            // before their turn isn't clamped vertically, so the whole body counts.
            Self::Conservative(reach)
                if reach.links.is_empty()
                    && ((entity.get_entity().entity_type == &EntityType::CHEST_MINECART
                        && entity.cast_any().is::<AbstractMinecart>())
                        || entity.get_mob().is_some_and(|mob| {
                            !mob_conservative_writes_blocks(mob)
                                && mob_conservative_body_margin(mob).is_some()
                        })) =>
            {
                let world = entity.get_entity().world.load();
                if world
                    .server
                    .upgrade()
                    .is_some_and(|server| server.plugin_manager.has_handlers::<PacketSentEvent>())
                {
                    return BlockWriteCheck::Unconditional;
                }
                BlockWriteCheck::Contact
            }
            _ => BlockWriteCheck::Unconditional,
        }
    }

    #[must_use]
    pub fn of(entity: &dyn EntityBase, config: &EntityIslandsConfig) -> Self {
        let base = entity.get_entity();
        // Parts can be republished anywhere within the host's ±64 block bound during this tick.
        let multipart = base.internal_flag(
            crate::entity::INTERNAL_FLAG_HAS_MULTIPART_REGIONS,
            std::sync::atomic::Ordering::Acquire,
        );
        if !multipart && let Some(reach) = entity.audited_reach() {
            return Self::Audited(reach);
        }
        let minecart = entity.cast_any().downcast_ref::<AbstractMinecart>();
        // A cart clamps its own track and horizontal speed, so pushes before its turn can't
        // carry it sideways past this.
        let movement = base
            .velocity
            .load()
            .length()
            .max(minecart.map_or(0.0, AbstractMinecart::max_tick_travel))
            + entity
                .get_mob()
                .map_or(0.0, crate::entity::mob::Mob::additional_tick_movement);
        // A TNT cart set off by a push or a hit still keeps its blast inside the island.
        let margin = entity
            .get_mob()
            .and_then(mob_conservative_body_margin)
            .unwrap_or(config.unaudited_reach)
            .max(
                minecart
                    .and_then(AbstractMinecart::explosion_reach)
                    .unwrap_or(0.0),
            );
        let body_radius = movement + margin;
        let follow_range = entity.get_living_entity().map_or(0.0, |living| {
            living
                .get_attribute_value(&Attributes::FOLLOW_RANGE)
                .max(0.0)
        });
        let sense_radius = body_radius + follow_range;
        let body = if multipart {
            base.bounding_box.load().expand_all(64.0)
        } else {
            base.bounding_box.load()
        };
        // Physical occupancy (`body`) and block mutations (`block_writes`) happen within
        // `body_radius`, whereas targeting/sensing (`entities`, `players`, `block_reads`)
        // can inspect out to `sense_radius` (which includes `FOLLOW_RANGE`). Keeping
        // `body` and `block_writes` tight prevents modded/conservative mobs with large
        // follow ranges from chaining into a single giant island.
        let mut reach = TickReach::conservative(&body, body_radius, links_of(entity));
        let sense_blocks = sense_radius.max(body_radius + BLOCK_UPDATE_REACH);
        if follow_range > 0.0 {
            reach.entities = body.expand(sense_radius, sense_radius, sense_radius);
            reach.players = body.expand(sense_radius, sense_radius, sense_radius);
            reach.block_reads = body.expand(sense_blocks, sense_blocks, sense_blocks);
        }
        if let Some(mob) = entity.get_mob() {
            let player_radius = sense_radius.max(mob.player_tick_range() + movement);
            reach.players =
                base.bounding_box
                    .load()
                    .expand(player_radius, player_radius, player_radius);
            let block_radius = mob.conservative_block_read_radius() + movement;
            if block_radius > sense_blocks {
                reach.block_reads =
                    base.bounding_box
                        .load()
                        .expand(block_radius, block_radius, block_radius);
            }
        }
        // Blast power and chained block effects can exceed the configured margins.
        // Wind charges can hit after gateway contact, and their impacts can trigger remote
        // damage effects such as death protection teleports.
        reach.global = entity.cast_any().is::<WindChargeEntity>()
            || entity.get_mob().is_some_and(|mob| {
                crate::entity::mob::has_global_target_veto_hook()
                    || (!mob
                        .get_mob_entity()
                        .carrier_behavior_disabled(crate::entity::mob::carrier_behavior::TICK)
                        && mob.has_global_tick_reach())
            })
            || entity
                .cast_any()
                .downcast_ref::<TNTEntity>()
                .is_some_and(TNTEntity::is_about_to_explode)
            || minecart.is_some_and(AbstractMinecart::may_explode_next_tick);
        Self::Conservative(reach)
    }
}

/// Fast link extraction for non-mob, non-living entities (items and experience orbs)
/// that cannot hold leashes, mob targets, or living-entity combat credits.
#[must_use]
pub fn links_of_simple(entity: &dyn EntityBase) -> Vec<i32> {
    let base = entity.get_entity();
    let mut links: Vec<i32> = Vec::new();
    if base.has_passengers() {
        let passengers = base
            .passengers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !passengers.is_empty() {
            links.extend(passengers.iter().map(|p| p.get_entity().entity_id));
        }
    }
    if let Some(vehicle) = base.get_vehicle() {
        links.push(vehicle.get_entity().entity_id);
    }
    if let Some(owner) = entity.get_owner_entity() {
        links.push(owner.get_entity().entity_id);
    }
    links
}

/// Vehicle, passengers, leash holder, owner, target and recent attackers.
#[must_use]
pub fn links_of(entity: &dyn EntityBase) -> Vec<i32> {
    let base = entity.get_entity();
    let mut links: Vec<i32> = if base.has_passengers() {
        let passengers = base
            .passengers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if passengers.is_empty() {
            Vec::new()
        } else {
            passengers
                .iter()
                .map(|passenger| passenger.get_entity().entity_id)
                .collect()
        }
    } else {
        Vec::new()
    };
    links.extend(
        base.get_vehicle()
            .map(|vehicle| vehicle.get_entity().entity_id),
    );
    let (holder, pending_holder) = base.leash_tick_links();
    links.extend(holder);
    if let Some(uuid) = pending_holder {
        let world = base.world.load();
        links.extend(
            world
                .get_entity_by_uuid(uuid)
                .map(|holder| holder.get_entity().entity_id)
                .or_else(|| {
                    world
                        .get_player_by_uuid(uuid)
                        .map(|player| player.entity_id())
                }),
        );
    }
    if let Some(owner) = entity.get_owner_entity() {
        links.push(owner.get_entity().entity_id);
    }
    if let Some(fish) = entity.get_mob().and_then(|mob| mob.as_schooling_fish())
        && let Some(leader) = fish.leader()
    {
        links.push(leader.get_entity().entity_id);
    }
    if let Some(bullet) = entity
        .cast_any()
        .downcast_ref::<crate::entity::projectile::shulker_bullet::ShulkerBulletEntity>(
    ) && let Some(target) = bullet.target()
    {
        links.push(target.get_entity().entity_id);
    }
    if let Some(mob) = entity.get_mob() {
        links.extend(mob.tick_links());
        if let Some(target) = mob.get_mob_entity().get_target() {
            links.push(target.get_entity().entity_id);
        }
    }
    if let Some(living) = entity.get_living_entity() {
        // Kill credit on death.
        links.extend(
            living
                .get_last_hurt_by_player()
                .map(|player| player.get_entity().entity_id),
        );
        links.extend(living.get_last_hurt_by_mob_id().filter(|id| *id != 0));
        // Last damaged target is checked for death during the living tick.
        links.extend(living.get_last_hurt_mob().map(|(id, _)| id));
    }
    links
}

/// Summary flags produced during [`resolve_with_flags`] so downstream phases
/// (`prune_block_writes`, `partition_reaches_with_flags`) can skip full scans.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResolveFlags {
    pub has_block_writes: bool,
    pub has_links: bool,
    pub has_entity_reads: bool,
}

/// Turns reports into reaches.
///
/// Audited bodies grow by the pushes they can receive, and by
/// `knockback_reach` within reach of an unaudited entity.
/// Returns `None` when the tick needs serial execution or planning exceeds its budget.
#[must_use]
pub fn resolve(reports: Vec<EntityReach>, config: &EntityIslandsConfig) -> Option<Vec<TickReach>> {
    resolve_with_flags(reports, config).map(|(reaches, _)| reaches)
}

#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "serial and parallel resolve paths share the same pusher/threat setup"
)]
pub(crate) fn resolve_with_flags(
    reports: Vec<EntityReach>,
    config: &EntityIslandsConfig,
) -> Option<(Vec<TickReach>, ResolveFlags)> {
    let (any_global, any_conservative, any_pushable, any_links) = if reports.len() >= 32_768 {
        reports
            .par_iter()
            .fold(
                || (false, false, false, false),
                |(g, c, p, l), report| match report {
                    EntityReach::Audited(reach) => (
                        g || reach.global,
                        c,
                        p || reach.pushable,
                        l || !reach.links.is_empty(),
                    ),
                    EntityReach::Conservative(reach) => {
                        (g || reach.global, true, p, l || !reach.links.is_empty())
                    }
                },
            )
            .reduce(
                || (false, false, false, false),
                |(g1, c1, p1, l1), (g2, c2, p2, l2)| (g1 || g2, c1 || c2, p1 || p2, l1 || l2),
            )
    } else {
        let mut g = false;
        let mut c = false;
        let mut p = false;
        let mut l = false;
        for report in &reports {
            match report {
                EntityReach::Audited(reach) => {
                    g |= reach.global;
                    p |= reach.pushable;
                    l |= !reach.links.is_empty();
                }
                EntityReach::Conservative(reach) => {
                    g |= reach.global;
                    c = true;
                    l |= !reach.links.is_empty();
                }
            }
        }
        (g, c, p, l)
    };
    if any_global {
        return None;
    }
    if !any_conservative && !any_pushable {
        let has_writes = std::sync::atomic::AtomicBool::new(false);
        let has_entity_reads = std::sync::atomic::AtomicBool::new(false);
        let reaches = if reports.len() >= 32_768 {
            reports
                .into_par_iter()
                .map(|report| {
                    let reach = match report {
                        EntityReach::Audited(audited) => finish(audited, 0.0),
                        EntityReach::Conservative(reach) => reach,
                    };
                    if reach.block_writes.is_some()
                        && !has_writes.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        has_writes.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    if reach.reads_entities
                        && !has_entity_reads.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        has_entity_reads.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    reach
                })
                .collect()
        } else {
            let mut writes = false;
            let mut reads = false;
            let mut out = Vec::with_capacity(reports.len());
            for report in reports {
                let reach = match report {
                    EntityReach::Audited(audited) => finish(audited, 0.0),
                    EntityReach::Conservative(reach) => reach,
                };
                writes |= reach.block_writes.is_some();
                reads |= reach.reads_entities;
                out.push(reach);
            }
            has_writes.store(writes, std::sync::atomic::Ordering::Relaxed);
            has_entity_reads.store(reads, std::sync::atomic::Ordering::Relaxed);
            out
        };
        return Some((
            reaches,
            ResolveFlags {
                has_block_writes: has_writes.into_inner(),
                has_links: any_links,
                has_entity_reads: has_entity_reads.into_inner(),
            },
        ));
    }
    let mut budget = PlanningBudget::for_entities(reports.len());
    budget.spend(reports.len())?;
    let (conservative_indices, pushable_indices): (Vec<usize>, Vec<usize>) =
        if reports.len() >= 1024 {
            let chunk_sz = (reports.len() / 32).max(512);
            let parts: Vec<(Vec<usize>, Vec<usize>)> = reports
                .par_chunks(chunk_sz)
                .enumerate()
                .map(|(chunk_idx, slice)| {
                    let base = chunk_idx * chunk_sz;
                    let mut cons = Vec::new();
                    let mut push = Vec::new();
                    for (offset, report) in slice.iter().enumerate() {
                        match report {
                            EntityReach::Conservative(_) => cons.push(base + offset),
                            EntityReach::Audited(a) if a.pushable => push.push(base + offset),
                            EntityReach::Audited(_) => {}
                        }
                    }
                    (cons, push)
                })
                .collect();
            let total_cons: usize = parts.iter().map(|(c, _)| c.len()).sum();
            let total_push: usize = parts.iter().map(|(_, p)| p.len()).sum();
            let mut cons = Vec::with_capacity(total_cons);
            let mut push = Vec::with_capacity(total_push);
            for (c, p) in parts {
                cons.extend(c);
                push.extend(p);
            }
            (cons, push)
        } else {
            let mut cons = Vec::new();
            let mut push = Vec::new();
            for (idx, report) in reports.iter().enumerate() {
                match report {
                    EntityReach::Conservative(_) => cons.push(idx),
                    EntityReach::Audited(a) if a.pushable => push.push(idx),
                    EntityReach::Audited(_) => {}
                }
            }
            (cons, push)
        };
    let mut pushers = Grid::default();
    let mut threats = Grid::default();
    let mut threats_bounds: Option<BoundingBox> = None;
    for &idx in &conservative_indices {
        if let EntityReach::Conservative(reach) = &reports[idx] {
            pushers.insert(pushers.boxes.len(), reach.body, &mut budget)?;
            threats.insert(threats.boxes.len(), reach.entities, &mut budget)?;
            threats_bounds =
                Some(threats_bounds.map_or(reach.entities, |b| union(&b, &reach.entities)));
        }
    }
    let has_threats = !threats.boxes.is_empty();
    let knockback_reach = config.knockback_reach;
    let probe_pad = knockback_reach.max(PUSH_SLACK);

    // Parallel resolve for large entity counts: precompute pushable extras (in parallel
    // across disjoint 64x64 coarse spatial components when possible, verified exact), then
    // finish all reaches in one parallel pass.
    if reports.len() >= 512 {
        let mut pushable_extra: Vec<f64> = if any_pushable {
            vec![0.0; reports.len()]
        } else {
            Vec::new()
        };
        if any_pushable {
            let parallel_ok = if pushable_indices.len() >= 512 {
                resolve_pushables_parallel(
                    &reports,
                    &conservative_indices,
                    &pushable_indices,
                    &threats.boxes,
                    knockback_reach,
                    probe_pad,
                    &mut pushable_extra,
                )?
            } else {
                false
            };
            if !parallel_ok {
                let mut query = Query::new(conservative_indices.len() + pushable_indices.len());
                let threat_boxes = &threats.boxes;
                for &idx in &pushable_indices {
                    let EntityReach::Audited(audited) = &reports[idx] else {
                        continue;
                    };
                    let pushes = if pushers.boxes.is_empty() {
                        0.0
                    } else {
                        let mut count = 0;
                        pushers.for_each_overlapping(
                            &mut query,
                            &audited.bounding_box,
                            &mut budget,
                            |_| count += 1,
                        )?;
                        PUSH_SPEED * count as f64
                    };
                    let threatened = if has_threats {
                        let probe = grown_body(audited, pushes + probe_pad);
                        if threats_bounds.is_some_and(|bounds| overlaps(&probe, &bounds)) {
                            if threat_boxes.len() <= 32 {
                                threat_boxes.iter().any(|b| overlaps(&probe, b))
                            } else {
                                budget.spend(1)?;
                                threats.any_overlapping(&probe)
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    let extra = pushes + if threatened { knockback_reach } else { 0.0 };
                    let body = grown_body(audited, extra);
                    pushers.insert(pushers.boxes.len(), body, &mut budget)?;
                    pushable_extra[idx] = extra;
                }
            }
        }
        let has_writes = std::sync::atomic::AtomicBool::new(false);
        let has_entity_reads = std::sync::atomic::AtomicBool::new(false);
        let finish_report = |(idx, report): (usize, EntityReach)| -> TickReach {
            let reach = match report {
                EntityReach::Conservative(reach) => reach,
                EntityReach::Audited(audited) => {
                    let extra = if audited.pushable {
                        pushable_extra[idx]
                    } else if has_threats {
                        let probe = grown_body(&audited, probe_pad);
                        if threats_bounds.is_some_and(|bounds| overlaps(&probe, &bounds))
                            && threats.any_overlapping(&probe)
                        {
                            knockback_reach
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    finish(audited, extra)
                }
            };
            if reach.block_writes.is_some()
                && !has_writes.load(std::sync::atomic::Ordering::Relaxed)
            {
                has_writes.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if reach.reads_entities && !has_entity_reads.load(std::sync::atomic::Ordering::Relaxed)
            {
                has_entity_reads.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            reach
        };
        let reaches: Vec<TickReach> = if reports.len() >= 2048 {
            reports
                .into_par_iter()
                .enumerate()
                .map(finish_report)
                .collect()
        } else {
            reports.into_iter().enumerate().map(finish_report).collect()
        };
        return Some((
            reaches,
            ResolveFlags {
                has_block_writes: has_writes.into_inner(),
                has_links: any_links,
                has_entity_reads: has_entity_reads.into_inner(),
            },
        ));
    }

    let mut query = Query::new(reports.len());
    let mut reaches = Vec::with_capacity(reports.len());
    let mut has_writes = false;
    let mut has_entity_reads = false;
    for report in reports {
        let reach = match report {
            EntityReach::Conservative(reach) => reach,
            EntityReach::Audited(audited) => {
                let pushable = audited.pushable;
                let pushes = if pushable && !pushers.boxes.is_empty() {
                    let mut count = 0;
                    pushers.for_each_overlapping(
                        &mut query,
                        &audited.bounding_box,
                        &mut budget,
                        |_| count += 1,
                    )?;
                    PUSH_SPEED * count as f64
                } else {
                    0.0
                };
                let threatened = if has_threats {
                    let probe = grown_body(&audited, pushes + probe_pad);
                    if threats_bounds.is_some_and(|bounds| overlaps(&probe, &bounds)) {
                        budget.spend(1)?;
                        threats.any_overlapping(&probe)
                    } else {
                        false
                    }
                } else {
                    false
                };
                let extra = pushes + if threatened { knockback_reach } else { 0.0 };
                let reach = finish(audited, extra);
                // Travel precedes pushing. Later audited turns can only change this body's
                // velocity for the next tick, so they do not grow its current movement bound.
                if pushable {
                    pushers.insert(pushers.boxes.len(), reach.body, &mut budget)?;
                }
                reach
            }
        };
        has_writes |= reach.block_writes.is_some();
        has_entity_reads |= reach.reads_entities;
        reaches.push(reach);
    }
    Some((
        reaches,
        ResolveFlags {
            has_block_writes: has_writes,
            has_links: any_links,
            has_entity_reads,
        },
    ))
}

/// Computes pushable-entity extras in parallel across disjoint 64x64 spatial components.
/// Self-verifies that no grown pusher body crosses into another component's cells,
/// returning `Some(false)` to fall back to the serial loop if any spill occurs, or
/// `None` if planning budget is exhausted.
#[expect(
    clippy::too_many_lines,
    reason = "self-verifying parallel pusher resolution shares threat and budget state"
)]
fn resolve_pushables_parallel(
    reports: &[EntityReach],
    conservative_indices: &[usize],
    pushable_indices: &[usize],
    threat_boxes: &[BoundingBox],
    knockback_reach: f64,
    probe_pad: f64,
    pushable_extra: &mut [f64],
) -> Option<bool> {
    const PUSH_REGION_SIZE: f64 = 64.0;
    const PUSH_MARGIN: f64 = 4.0;
    const MAX_CELLS: usize = 16;
    type CompPushResult = Option<Vec<(usize, f64)>>;

    let mut region_map: FxHashMap<(i32, i32), usize> =
        FxHashMap::with_capacity_and_hasher(64, rustc_hash::FxBuildHasher);
    let mut region_dsu = DisjointSets::new(0);
    let intern = |cx: i32,
                  cz: i32,
                  map: &mut FxHashMap<(i32, i32), usize>,
                  dsu: &mut DisjointSets|
     -> usize { *map.entry((cx, cz)).or_insert_with(|| dsu.push()) };

    let mut cons_region = Vec::with_capacity(conservative_indices.len());
    for &idx in conservative_indices {
        let EntityReach::Conservative(reach) = &reports[idx] else {
            continue;
        };
        let Some(xs) = cells_of(reach.body.min.x, reach.body.max.x, PUSH_REGION_SIZE) else {
            return Some(false);
        };
        let Some(zs) = cells_of(reach.body.min.z, reach.body.max.z, PUSH_REGION_SIZE) else {
            return Some(false);
        };
        if cell_count(&xs).is_none_or(|c| c > MAX_CELLS)
            || cell_count(&zs).is_none_or(|c| c > MAX_CELLS)
        {
            return Some(false);
        }
        let first = intern(*xs.start(), *zs.start(), &mut region_map, &mut region_dsu);
        for cx in xs {
            for cz in zs.clone() {
                let rid = intern(cx, cz, &mut region_map, &mut region_dsu);
                region_dsu.union(first, rid);
            }
        }
        cons_region.push((idx, first));
    }

    let mut push_region = Vec::with_capacity(pushable_indices.len());
    for &idx in pushable_indices {
        let EntityReach::Audited(audited) = &reports[idx] else {
            continue;
        };
        let pad = PUSH_MARGIN + audited.motion.0;
        let area = audited.bounding_box.expand(pad, 0.0, pad);
        let Some(xs) = cells_of(area.min.x, area.max.x, PUSH_REGION_SIZE) else {
            return Some(false);
        };
        let Some(zs) = cells_of(area.min.z, area.max.z, PUSH_REGION_SIZE) else {
            return Some(false);
        };
        if cell_count(&xs).is_none_or(|c| c > MAX_CELLS)
            || cell_count(&zs).is_none_or(|c| c > MAX_CELLS)
        {
            return Some(false);
        }
        let first = intern(*xs.start(), *zs.start(), &mut region_map, &mut region_dsu);
        for cx in xs {
            for cz in zs.clone() {
                let rid = intern(cx, cz, &mut region_map, &mut region_dsu);
                region_dsu.union(first, rid);
            }
        }
        push_region.push((idx, first));
    }

    let mut comp_of_root = vec![usize::MAX; region_dsu.len()];
    let mut comp_count = 0usize;
    let mut cell_owner: FxHashMap<(i32, i32), usize> =
        FxHashMap::with_capacity_and_hasher(region_map.len(), rustc_hash::FxBuildHasher);
    for (&cell, &rid) in &region_map {
        let root = region_dsu.find(rid);
        let comp = if comp_of_root[root] == usize::MAX {
            let id = comp_count;
            comp_of_root[root] = id;
            comp_count += 1;
            id
        } else {
            comp_of_root[root]
        };
        cell_owner.insert(cell, comp);
    }
    if comp_count < 2 {
        return Some(false);
    }

    let mut comp_cons: Vec<Vec<usize>> = vec![Vec::new(); comp_count];
    for (idx, rid) in cons_region {
        let comp = comp_of_root[region_dsu.find(rid)];
        comp_cons[comp].push(idx);
    }
    let mut comp_push: Vec<Vec<usize>> = vec![Vec::new(); comp_count];
    let mut comp_push_bounds: Vec<Option<BoundingBox>> = vec![None; comp_count];
    for (idx, rid) in push_region {
        let comp = comp_of_root[region_dsu.find(rid)];
        comp_push[comp].push(idx);
        if let EntityReach::Audited(audited) = &reports[idx] {
            let b = audited.bounding_box;
            comp_push_bounds[comp] = Some(comp_push_bounds[comp].map_or(b, |cur| union(&cur, &b)));
        }
    }

    // Assign each threat box only to components whose padded probe envelope it can overlap.
    let probe_envelope_pad = 32.0 + probe_pad;
    let comp_envelopes: Vec<Option<BoundingBox>> = comp_push_bounds
        .iter()
        .map(|opt| {
            opt.map(|b| b.expand(probe_envelope_pad, probe_envelope_pad, probe_envelope_pad))
        })
        .collect();
    let mut comp_threats: Vec<Vec<BoundingBox>> = vec![Vec::new(); comp_count];
    if !threat_boxes.is_empty() {
        for (comp_id, env) in comp_envelopes.iter().enumerate() {
            let Some(env) = env else {
                continue;
            };
            for &tb in threat_boxes {
                if overlaps(env, &tb) {
                    comp_threats[comp_id].push(tb);
                }
            }
        }
    }

    // Each component returns: None => budget exhausted; Some(None) => cell/envelope spill (fallback serial);
    // Some(Some(pairs)) => exact extras.
    let results: Option<Vec<CompPushResult>> = comp_cons
        .into_par_iter()
        .zip(comp_push.into_par_iter())
        .zip(comp_threats.into_par_iter())
        .zip(comp_envelopes.into_par_iter())
        .enumerate()
        .map(
            |(comp_id, (((cons_idxs, push_idxs), local_threats), envelope))| {
                if push_idxs.is_empty() {
                    return Some(Some(Vec::new()));
                }
                let total = cons_idxs.len() + push_idxs.len();
                let mut budget = PlanningBudget::for_entities(total);
                let mut pushers = Grid::with_capacity(total);
                for &idx in &cons_idxs {
                    if let EntityReach::Conservative(reach) = &reports[idx] {
                        pushers.insert(pushers.boxes.len(), reach.body, &mut budget)?;
                    }
                }
                let has_local_threats = !local_threats.is_empty();
                let mut query = Query::new(total);
                let mut out = Vec::with_capacity(push_idxs.len());
                for &idx in &push_idxs {
                    let EntityReach::Audited(audited) = &reports[idx] else {
                        continue;
                    };
                    let pushes = if pushers.boxes.is_empty() {
                        0.0
                    } else {
                        let mut count = 0;
                        pushers.for_each_overlapping(
                            &mut query,
                            &audited.bounding_box,
                            &mut budget,
                            |_| count += 1,
                        )?;
                        PUSH_SPEED * count as f64
                    };
                    let threatened = if threat_boxes.is_empty() {
                        false
                    } else {
                        let probe = grown_body(audited, pushes + probe_pad);
                        if envelope.is_none_or(|env| !contains(&env, &probe)) {
                            return Some(None);
                        }
                        has_local_threats && local_threats.iter().any(|b| overlaps(&probe, b))
                    };
                    let extra = pushes + if threatened { knockback_reach } else { 0.0 };
                    let body = grown_body(audited, extra);
                    // Verify the grown body did not enter any other component's coarse cells.
                    let Some(xs) = cells_of(body.min.x, body.max.x, PUSH_REGION_SIZE) else {
                        return Some(None);
                    };
                    let Some(zs) = cells_of(body.min.z, body.max.z, PUSH_REGION_SIZE) else {
                        return Some(None);
                    };
                    for cx in xs {
                        for cz in zs.clone() {
                            if cell_owner
                                .get(&(cx, cz))
                                .is_some_and(|&owner| owner != comp_id)
                            {
                                return Some(None);
                            }
                        }
                    }
                    pushers.insert(pushers.boxes.len(), body, &mut budget)?;
                    out.push((idx, extra));
                }
                Some(Some(out))
            },
        )
        .collect();

    let results = results?;
    if results.iter().any(Option::is_none) {
        return Some(false);
    }
    for pairs in results.into_iter().flatten() {
        for (idx, extra) in pairs {
            pushable_extra[idx] = extra;
        }
    }
    Some(true)
}

/// Removes contact-write fallbacks that no writer can make necessary.
/// Returns whether any entity still has `block_writes` after pruning.
pub(crate) fn prune_block_writes(
    world: &World,
    reaches: &mut [TickReach],
    checks: &[BlockWriteCheck],
    passive_writes: &[(i32, PassiveBlockWrites)],
) -> Option<bool> {
    let (any_global, writer_slots): (bool, Vec<usize>) = if reaches.len() >= 32_768 {
        let any_global = reaches.par_iter().any(|reach| reach.global);
        if any_global {
            return Some(true);
        }
        let writers: Vec<usize> = reaches
            .par_iter()
            .enumerate()
            .filter_map(|(slot, reach)| reach.block_writes.is_some().then_some(slot))
            .collect();
        (false, writers)
    } else {
        let mut any_global = false;
        let mut writers = Vec::new();
        for (slot, reach) in reaches.iter().enumerate() {
            if reach.global {
                any_global = true;
                break;
            }
            if reach.block_writes.is_some() {
                writers.push(slot);
            }
        }
        (any_global, writers)
    };
    if any_global {
        return Some(true);
    }
    if writer_slots.is_empty() {
        return Some(false);
    }
    let mut budget = PlanningBudget::for_entities(reaches.len());
    budget.spend(reaches.len())?;
    let mut candidates = Vec::new();
    let mut contacts = Grid::default();
    let mut active_writers = Vec::new();
    for &slot in &writer_slots {
        let contact = match checks[slot] {
            BlockWriteCheck::Unconditional => {
                active_writers.push(slot);
                continue;
            }
            BlockWriteCheck::Contact => reaches[slot].body,
        };
        let area = contact.expand_towards(0.0, -1.0, 0.0);
        let contact = BoundingBox::new(
            area.min_block_pos().0.to_f64(),
            area.max_block_pos().0.to_f64() + Vector3::new(1.0, 1.0, 1.0),
        );
        if contact_may_change_blocks(world, &contact) {
            active_writers.push(slot);
            continue;
        }
        contacts.insert(candidates.len(), contact, &mut budget)?;
        candidates.push(slot);
    }
    if candidates.is_empty() {
        return Some(!active_writers.is_empty());
    }
    let mut cand_active = vec![false; candidates.len()];
    let mut pending: VecDeque<usize> = active_writers.iter().copied().collect();
    let mut query = Query::new(candidates.len());
    let mut any_still_active = !active_writers.is_empty();
    for (_, writes) in passive_writes {
        contacts.drain_overlapping(&mut query, &writes.blocks, &mut budget, |candidate| {
            if !cand_active[candidate] {
                cand_active[candidate] = true;
                any_still_active = true;
                pending.push_back(candidates[candidate]);
            }
            true
        })?;
    }
    while let Some(slot) = pending.pop_front() {
        let Some(writes) = reaches[slot].block_writes else {
            continue;
        };
        contacts.drain_overlapping(&mut query, &writes, &mut budget, |candidate| {
            if !cand_active[candidate] {
                cand_active[candidate] = true;
                any_still_active = true;
                pending.push_back(candidates[candidate]);
            }
            true
        })?;
    }
    for (cand_idx, &slot) in candidates.iter().enumerate() {
        if !cand_active[cand_idx] {
            reaches[slot].block_writes = None;
        }
    }
    Some(any_still_active)
}

fn contact_may_change_blocks(world: &World, contact: &BoundingBox) -> bool {
    if [
        contact.min.x,
        contact.min.y,
        contact.min.z,
        contact.max.x,
        contact.max.y,
        contact.max.z,
    ]
    .iter()
    .any(|value| !value.is_finite())
    {
        return true;
    }
    let bottom = world.dimension.min_y;
    let top = bottom + world.dimension.height;
    let min_y = (contact.min.y as i32).max(bottom);
    let max_y = ((contact.max.y - 1.0) as i32).min(top - 1);
    if min_y > max_y {
        return false;
    }
    let min = [
        get_section_cord(contact.min.x as i32),
        get_section_cord(min_y),
        get_section_cord(contact.min.z as i32),
    ];
    let max = [
        get_section_cord((contact.max.x - 1.0) as i32),
        get_section_cord(max_y),
        get_section_cord((contact.max.z - 1.0) as i32),
    ];
    let volume = (0..3).fold(1i64, |volume, axis| {
        volume.saturating_mul(i64::from(max[axis]) - i64::from(min[axis]) + 1)
    });
    if volume > MAX_CONTACT_SECTIONS {
        return true;
    }
    for x in min[0]..=max[0] {
        for z in min[2]..=max[2] {
            for y in min[1]..=max[1] {
                if contact_section_may_change_blocks_cached(world, x, y, z) {
                    return true;
                }
            }
        }
    }
    false
}

fn contact_section_may_change_blocks(world: &World, x: i32, y: i32, z: i32) -> bool {
    world
        .with_cached_chunk(&Vector2::new(x, z), |chunk| {
            let index = y - get_section_cord(chunk.section.min_y);
            usize::try_from(index).ok().is_none_or(|index| {
                if index >= chunk.section.count {
                    return true;
                }
                chunk.section.section_has_contact_hazard(index, |state| {
                    let block = Block::from_state_id(state);
                    block.id == Block::END_GATEWAY.id || changes_on_contact(block)
                })
            })
        })
        .unwrap_or(true)
}

fn grown_body(audited: &AuditedReach, extra: f64) -> BoundingBox {
    let (horizontal, vertical) = audited.motion;
    audited
        .bounding_box
        .expand(horizontal + extra, vertical + extra, horizontal + extra)
}

fn finish(audited: AuditedReach, extra: f64) -> TickReach {
    let body = grown_body(&audited, extra);
    let around = |distance: f64| body.expand(distance, distance, distance);
    // Player pickup range in `World::tick`.
    let players = body.expand(
        audited.players.max(1.0),
        audited.players.max(0.5),
        audited.players.max(1.0),
    );
    let changes_blocks = audited.changes_blocks || extra > SCAN_SLACK;
    let block_writes = changes_blocks.then(|| around(BLOCK_UPDATE_REACH));
    let mut block_reads = around(if changes_blocks {
        audited.block_reads.max(BLOCK_UPDATE_REACH)
    } else {
        audited.block_reads
    });
    if let Some(route) = audited.route {
        block_reads = union(&block_reads, &route);
    }
    // Searches follow water columns down to the bottom of the world for pathfinding mobs.
    if audited.full_column_block_reads {
        block_reads.min.y = f64::NEG_INFINITY;
    }
    let reads_entities = audited.entities >= 0.0;
    let entities = if reads_entities {
        around(audited.entities)
    } else {
        body
    };
    TickReach {
        body,
        entities,
        reads_entities,
        players,
        block_reads,
        block_writes,
        global: audited.global,
        links: audited.links,
    }
}

const fn union(a: &BoundingBox, b: &BoundingBox) -> BoundingBox {
    BoundingBox::new(
        pumpkin_util::math::vector3::Vector3::new(
            a.min.x.min(b.min.x),
            a.min.y.min(b.min.y),
            a.min.z.min(b.min.z),
        ),
        pumpkin_util::math::vector3::Vector3::new(
            a.max.x.max(b.max.x),
            a.max.y.max(b.max.y),
            a.max.z.max(b.max.z),
        ),
    )
}

pub struct Islands {
    /// CSR offsets into `members` (`offsets.len() == island_count + 1`).
    pub offsets: Vec<usize>,
    /// Node indices in list order, packed contiguously per island.
    pub members: Vec<usize>,
    #[cfg(debug_assertions)]
    pub island_of: Arc<IslandMap>,
}

impl Islands {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn island(&self, index: usize) -> &[usize] {
        &self.members[self.offsets[index]..self.offsets[index + 1]]
    }

    #[must_use]
    pub fn max_island_len(&self) -> usize {
        self.offsets
            .windows(2)
            .map(|w| w[1] - w[0])
            .max()
            .unwrap_or(0)
    }

    /// Packs consecutive islands into about `batches` groups of similar size. Islands are
    /// independent, so a group can tick them back to back; thousands of one-entity islands
    /// otherwise cost a Rayon task each.
    pub fn coalesce(&mut self, batches: usize) {
        if self.len() <= batches {
            return;
        }
        let target = self.members.len().div_ceil(batches.max(1));
        let mut offsets = Vec::with_capacity(batches + 2);
        offsets.push(0);
        let mut start = 0;
        for &end in &self.offsets[1..] {
            if end - start >= target {
                offsets.push(end);
                start = end;
            }
        }
        if start != self.members.len() {
            offsets.push(self.members.len());
        }
        self.offsets = offsets;
    }

    /// Reorders islands largest-first (only worthwhile for small island counts).
    pub fn sort_by_len_desc(&mut self) {
        let n = self.len();
        if n <= 1 {
            return;
        }
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_unstable_by_key(|&i| std::cmp::Reverse(self.offsets[i + 1] - self.offsets[i]));
        let mut new_offsets = Vec::with_capacity(n + 1);
        let mut new_members = Vec::with_capacity(self.members.len());
        new_offsets.push(0);
        for i in order {
            new_members.extend_from_slice(self.island(i));
            new_offsets.push(new_members.len());
        }
        self.offsets = new_offsets;
        self.members = new_members;
    }
}

/// Island of each entity and player.
pub type IslandMap = FxHashMap<i32, usize>;

/// Splits `nodes` (ticking entities in list order) into islands. Idle entities and players only
/// connect islands.
/// Returns `None` when the tick needs serial execution or planning exceeds its budget.
#[must_use]
pub fn partition(
    nodes: &[(i32, TickReach)],
    idle_entities: &[(i32, BoundingBox)],
    players: &[(i32, BoundingBox)],
) -> Option<Islands> {
    partition_impl(
        nodes.len(),
        |slot| (nodes[slot].0, &nodes[slot].1),
        idle_entities,
        players,
        None,
        &[],
    )
}

/// Zero-copy entry point for `World::tick`: partitions parallel `ids` and `reaches` slices
/// without moving `TickReach` structs into a temporary `(i32, TickReach)` vector.
/// In non-debug builds without entity links, `ids` may be empty.
#[must_use]
pub(crate) fn partition_reaches(
    ids: &[i32],
    reaches: &[TickReach],
    idle_entities: &[(i32, BoundingBox)],
    players: &[(i32, BoundingBox)],
    flags: ResolveFlags,
    passive_writes: &[(i32, PassiveBlockWrites)],
) -> Option<Islands> {
    debug_assert!(ids.is_empty() || ids.len() == reaches.len());
    if passive_writes.is_empty()
        && reaches.len() >= 512
        && (flags.has_entity_reads || flags.has_block_writes || flags.has_links)
        && let ParallelPartition::Partitioned(result) =
            partition_reaches_parallel(ids, reaches, idle_entities, players, flags)
    {
        return result;
    }
    partition_impl(
        reaches.len(),
        |slot| (ids.get(slot).copied().unwrap_or(0), &reaches[slot]),
        idle_entities,
        players,
        Some(flags),
        passive_writes,
    )
}

enum ParallelPartition {
    Fallback,
    Partitioned(Option<Islands>),
}

type CoarseChunkMeta = (
    rustc_hash::FxHashSet<(i32, i32)>,
    rustc_hash::FxHashSet<((i32, i32), (i32, i32))>,
);

/// Groups entities into disjoint coarse spatial components and runs exact
/// `partition_impl` on each component in parallel across Rayon workers.
fn partition_reaches_parallel(
    ids: &[i32],
    reaches: &[TickReach],
    idle_entities: &[(i32, BoundingBox)],
    players: &[(i32, BoundingBox)],
    flags: ResolveFlags,
) -> ParallelPartition {
    let Some(result) =
        partition_reaches_parallel_inner(ids, reaches, idle_entities, players, flags)
    else {
        return ParallelPartition::Fallback;
    };
    ParallelPartition::Partitioned(result)
}

#[expect(
    clippy::too_many_lines,
    clippy::option_option,
    reason = "coarse spatial grouping distinguishes fallback from budget exhaustion"
)]
fn partition_reaches_parallel_inner(
    ids: &[i32],
    reaches: &[TickReach],
    idle_entities: &[(i32, BoundingBox)],
    players: &[(i32, BoundingBox)],
    flags: ResolveFlags,
) -> Option<Option<Islands>> {
    const REGION_SIZE: f64 = 32.0;
    const FAST_REGION_SIZE: f64 = 16.0;
    const MAX_REGIONS_PER_ENTITY: usize = 64;

    let n = reaches.len();
    let has_block_writes = flags.has_block_writes;
    let has_links = flags.has_links;

    let mut region_map: FxHashMap<(i32, i32), usize> =
        FxHashMap::with_capacity_and_hasher(64, rustc_hash::FxBuildHasher);
    let mut region_dsu = DisjointSets::new(0);
    let intern_region = |rx: i32,
                         rz: i32,
                         region_map: &mut FxHashMap<(i32, i32), usize>,
                         region_dsu: &mut DisjointSets|
     -> usize {
        *region_map
            .entry((rx, rz))
            .or_insert_with(|| region_dsu.push())
    };

    let mut slot_region: Vec<usize> = Vec::new();
    let mut fast_comp_slots: Option<Vec<Vec<usize>>> = None;

    // Fast parallel bucketing for large entity counts (item floods, scaled mob farms,
    // and villager halls).
    if n >= 2048 {
        let fast_size = if has_block_writes && n < 32_768 {
            REGION_SIZE
        } else {
            FAST_REGION_SIZE
        };
        let players_bounds = players.iter().map(|(_, b)| *b).reduce(|a, b| union(&a, &b));
        let writers_bounds: Option<BoundingBox> = if has_block_writes {
            reaches
                .par_iter()
                .filter_map(|r| r.block_writes)
                .reduce_with(|a, b| union(&a, &b))
        } else {
            None
        };
        let chunk_sz = (n / 32).max(512);
        let mut slot_keys: Vec<(i32, i32)> = vec![(0, 0); n];
        let chunks: Option<Vec<CoarseChunkMeta>> = reaches
            .par_chunks(chunk_sz)
            .zip(slot_keys.par_chunks_mut(chunk_sz))
            .map(|(slice, out_keys)| {
                let mut local_keys: rustc_hash::FxHashSet<(i32, i32)> =
                    rustc_hash::FxHashSet::default();
                let mut local_edges: rustc_hash::FxHashSet<((i32, i32), (i32, i32))> =
                    rustc_hash::FxHashSet::default();
                for (r, out_key) in slice.iter().zip(out_keys.iter_mut()) {
                    let mut area = if r.reads_entities {
                        union(&r.body, &r.entities)
                    } else {
                        r.body
                    };
                    if let Some(pb) = players_bounds
                        && overlaps(&r.players, &pb)
                    {
                        area = union(&area, &r.players);
                    }
                    if let Some(wb) = writers_bounds {
                        if let Some(writes) = &r.block_writes {
                            area = union(&area, writes);
                        }
                        if overlaps(&r.block_reads, &wb) {
                            area = union(&area, &r.block_reads);
                        }
                    }
                    let xs = cells_of(area.min.x, area.max.x, fast_size)?;
                    let zs = cells_of(area.min.z, area.max.z, fast_size)?;
                    let cx = cell_count(&xs)?;
                    let cz = cell_count(&zs)?;
                    if cx.saturating_mul(cz) > MAX_REGIONS_PER_ENTITY {
                        return None;
                    }
                    let first_key = (*xs.start(), *zs.start());
                    *out_key = first_key;
                    local_keys.insert(first_key);
                    if cx > 1 || cz > 1 {
                        for rx in xs {
                            for rz in zs.clone() {
                                let k = (rx, rz);
                                if k != first_key {
                                    let edge = if first_key < k {
                                        (first_key, k)
                                    } else {
                                        (k, first_key)
                                    };
                                    local_edges.insert(edge);
                                }
                            }
                        }
                    }
                }
                Some((local_keys, local_edges))
            })
            .collect();
        let chunks = chunks?;
        for (local_keys, local_edges) in &chunks {
            for &key in local_keys {
                intern_region(key.0, key.1, &mut region_map, &mut region_dsu);
            }
            for &(a, b) in local_edges {
                let ra = intern_region(a.0, a.1, &mut region_map, &mut region_dsu);
                let rb = intern_region(b.0, b.1, &mut region_map, &mut region_dsu);
                region_dsu.union(ra, rb);
            }
        }
        // Attach idle entities and players before building components.
        let mut idle_regions: Vec<(usize, usize)> = Vec::with_capacity(idle_entities.len());
        for (i_idx, (_, body)) in idle_entities.iter().enumerate() {
            let xs = cells_of(body.min.x, body.max.x, fast_size)?;
            let zs = cells_of(body.min.z, body.max.z, fast_size)?;
            let mut first: Option<usize> = None;
            for rx in xs {
                for rz in zs.clone() {
                    if let Some(&rid) = region_map.get(&(rx, rz)) {
                        if let Some(f) = first {
                            region_dsu.union(f, rid);
                        } else {
                            first = Some(rid);
                        }
                    }
                }
            }
            if let Some(f) = first {
                idle_regions.push((i_idx, f));
            }
        }
        let mut player_regions: Vec<(usize, usize)> = Vec::with_capacity(players.len());
        for (p_idx, (_, body)) in players.iter().enumerate() {
            let xs = cells_of(body.min.x, body.max.x, fast_size)?;
            let zs = cells_of(body.min.z, body.max.z, fast_size)?;
            let mut first: Option<usize> = None;
            for rx in xs {
                for rz in zs.clone() {
                    if let Some(&rid) = region_map.get(&(rx, rz)) {
                        if let Some(f) = first {
                            region_dsu.union(f, rid);
                        } else {
                            first = Some(rid);
                        }
                    }
                }
            }
            if let Some(f) = first {
                player_regions.push((p_idx, f));
            }
        }
        if has_links {
            let mut id_to_region: FxHashMap<i32, usize> = FxHashMap::with_capacity_and_hasher(
                n + idle_entities.len() + players.len(),
                rustc_hash::FxBuildHasher,
            );
            for (slot, &key) in slot_keys.iter().enumerate() {
                id_to_region.insert(ids[slot], region_map[&key]);
            }
            for &(i_idx, rid) in &idle_regions {
                id_to_region.insert(idle_entities[i_idx].0, rid);
            }
            for &(p_idx, rid) in &player_regions {
                id_to_region.insert(players[p_idx].0, rid);
            }
            let mut external_link_region: FxHashMap<i32, usize> = FxHashMap::default();
            for (slot, r) in reaches.iter().enumerate() {
                if r.links.is_empty() {
                    continue;
                }
                let own = region_map[&slot_keys[slot]];
                for &link in &r.links {
                    if let Some(&other) = id_to_region.get(&link) {
                        region_dsu.union(own, other);
                    } else {
                        let prev = *external_link_region.entry(link).or_insert(own);
                        region_dsu.union(own, prev);
                    }
                }
            }
        }
        let mut comp_of_root = vec![usize::MAX; region_dsu.len()];
        let mut comp_counts: Vec<usize> = Vec::new();
        let mut key_to_comp: FxHashMap<(i32, i32), usize> =
            FxHashMap::with_capacity_and_hasher(region_map.len(), rustc_hash::FxBuildHasher);
        for (&key, &rid) in &region_map {
            let root = region_dsu.find(rid);
            let comp = if comp_of_root[root] == usize::MAX {
                let id = comp_counts.len();
                comp_of_root[root] = id;
                comp_counts.push(0);
                id
            } else {
                comp_of_root[root]
            };
            key_to_comp.insert(key, comp);
        }
        if comp_counts.len() < 2 {
            return None;
        }
        let slot_comps: Vec<usize> = if slot_keys.len() >= 32_768 {
            slot_keys.par_iter().map(|key| key_to_comp[key]).collect()
        } else {
            slot_keys.iter().map(|key| key_to_comp[key]).collect()
        };
        for &comp in &slot_comps {
            comp_counts[comp] += 1;
        }
        let mut comp_slots: Vec<Vec<usize>> =
            comp_counts.into_iter().map(Vec::with_capacity).collect();
        for (slot, comp) in slot_comps.into_iter().enumerate() {
            comp_slots[comp].push(slot);
        }
        let mut comp_idle: Vec<Vec<(i32, BoundingBox)>> = vec![Vec::new(); comp_slots.len()];
        for (i_idx, rid) in idle_regions {
            let root = region_dsu.find(rid);
            let comp = comp_of_root[root];
            if comp != usize::MAX {
                comp_idle[comp].push(idle_entities[i_idx]);
            }
        }
        let mut comp_players: Vec<Vec<(i32, BoundingBox)>> = vec![Vec::new(); comp_slots.len()];
        for (p_idx, rid) in player_regions {
            let root = region_dsu.find(rid);
            let comp = comp_of_root[root];
            if comp != usize::MAX {
                comp_players[comp].push(players[p_idx]);
            }
        }
        return Some(finish_parallel_components(
            ids,
            reaches,
            players.len(),
            comp_slots,
            comp_idle,
            comp_players,
            flags,
        ));
    }

    slot_region.reserve(n);
    for r in reaches {
        let mut area = if r.reads_entities {
            union(&r.body, &r.entities)
        } else {
            r.body
        };
        if !players.is_empty() {
            area = union(&area, &r.players);
        }
        if has_block_writes {
            area = union(&area, &r.block_reads);
            if let Some(writes) = &r.block_writes {
                area = union(&area, writes);
            }
        }
        let xs = cells_of(area.min.x, area.max.x, REGION_SIZE)?;
        let zs = cells_of(area.min.z, area.max.z, REGION_SIZE)?;
        let cx = cell_count(&xs)?;
        let cz = cell_count(&zs)?;
        if cx.saturating_mul(cz) > MAX_REGIONS_PER_ENTITY {
            return None;
        }
        let first = intern_region(*xs.start(), *zs.start(), &mut region_map, &mut region_dsu);
        for rx in xs {
            for rz in zs.clone() {
                let rid = intern_region(rx, rz, &mut region_map, &mut region_dsu);
                region_dsu.union(first, rid);
            }
        }
        slot_region.push(first);
    }
    let _ = &mut fast_comp_slots;

    // Attach idle entities to any coarse regions they overlap (and bridge if spanning multiple).
    let mut idle_regions: Vec<(usize, usize)> = Vec::with_capacity(idle_entities.len());
    for (i_idx, (_, body)) in idle_entities.iter().enumerate() {
        let xs = cells_of(body.min.x, body.max.x, REGION_SIZE)?;
        let zs = cells_of(body.min.z, body.max.z, REGION_SIZE)?;
        let mut first: Option<usize> = None;
        for rx in xs {
            for rz in zs.clone() {
                if let Some(&rid) = region_map.get(&(rx, rz)) {
                    if let Some(f) = first {
                        region_dsu.union(f, rid);
                    } else {
                        first = Some(rid);
                    }
                }
            }
        }
        if let Some(f) = first {
            idle_regions.push((i_idx, f));
        }
    }

    // Union regions bridged by players.
    let mut player_regions: Vec<(usize, usize)> = Vec::with_capacity(players.len());
    for (p_idx, (_, body)) in players.iter().enumerate() {
        let xs = cells_of(body.min.x, body.max.x, REGION_SIZE)?;
        let zs = cells_of(body.min.z, body.max.z, REGION_SIZE)?;
        let mut first: Option<usize> = None;
        for rx in xs {
            for rz in zs.clone() {
                if let Some(&rid) = region_map.get(&(rx, rz)) {
                    if let Some(f) = first {
                        region_dsu.union(f, rid);
                    } else {
                        first = Some(rid);
                    }
                }
            }
        }
        if let Some(f) = first {
            player_regions.push((p_idx, f));
        }
    }

    // Union regions bridged by entity links (targets, riders, leashes).
    if has_links {
        let mut id_to_region: FxHashMap<i32, usize> = FxHashMap::with_capacity_and_hasher(
            n + idle_entities.len() + players.len(),
            rustc_hash::FxBuildHasher,
        );
        for (slot, &id) in ids.iter().enumerate() {
            id_to_region.insert(id, slot_region[slot]);
        }
        for &(i_idx, rid) in &idle_regions {
            id_to_region.insert(idle_entities[i_idx].0, rid);
        }
        for &(p_idx, rid) in &player_regions {
            id_to_region.insert(players[p_idx].0, rid);
        }
        let mut external_link_region: FxHashMap<i32, usize> = FxHashMap::default();
        for (slot, r) in reaches.iter().enumerate() {
            if r.links.is_empty() {
                continue;
            }
            let own = slot_region[slot];
            for &link in &r.links {
                if let Some(&other) = id_to_region.get(&link) {
                    region_dsu.union(own, other);
                } else {
                    let prev = *external_link_region.entry(link).or_insert(own);
                    region_dsu.union(own, prev);
                }
            }
        }
    }

    // Assign compact component IDs to coarse region roots.
    let mut comp_of_root = vec![usize::MAX; region_dsu.len()];
    let mut comp_counts: Vec<usize> = Vec::new();
    for rid in &mut slot_region {
        let root = region_dsu.find(*rid);
        let comp = if comp_of_root[root] == usize::MAX {
            let id = comp_counts.len();
            comp_of_root[root] = id;
            comp_counts.push(0);
            id
        } else {
            comp_of_root[root]
        };
        comp_counts[comp] += 1;
        *rid = comp;
    }

    if comp_counts.len() < 2 {
        return None;
    }

    let mut comp_slots: Vec<Vec<usize>> = comp_counts.into_iter().map(Vec::with_capacity).collect();
    for (slot, comp) in slot_region.into_iter().enumerate() {
        comp_slots[comp].push(slot);
    }
    let mut comp_idle: Vec<Vec<(i32, BoundingBox)>> = vec![Vec::new(); comp_slots.len()];
    for (i_idx, rid) in idle_regions {
        let root = region_dsu.find(rid);
        let comp = comp_of_root[root];
        if comp != usize::MAX {
            comp_idle[comp].push(idle_entities[i_idx]);
        }
    }
    let mut comp_players: Vec<Vec<(i32, BoundingBox)>> = vec![Vec::new(); comp_slots.len()];
    for (p_idx, rid) in player_regions {
        let root = region_dsu.find(rid);
        let comp = comp_of_root[root];
        if comp != usize::MAX {
            comp_players[comp].push(players[p_idx]);
        }
    }

    Some(finish_parallel_components(
        ids,
        reaches,
        players.len(),
        comp_slots,
        comp_idle,
        comp_players,
        flags,
    ))
}

fn finish_parallel_components(
    ids: &[i32],
    reaches: &[TickReach],
    player_count: usize,
    comp_slots: Vec<Vec<usize>>,
    comp_idle: Vec<Vec<(i32, BoundingBox)>>,
    comp_players: Vec<Vec<(i32, BoundingBox)>>,
    flags: ResolveFlags,
) -> Option<Islands> {
    #[cfg(not(debug_assertions))]
    let _ = player_count;
    let per_comp: Option<Vec<Islands>> = comp_slots
        .into_par_iter()
        .zip(comp_idle.into_par_iter())
        .zip(comp_players.into_par_iter())
        .map(|((mut slots, local_idle), local_players)| {
            if !slots.is_sorted() {
                slots.sort_unstable();
            }
            let local_flags = ResolveFlags {
                has_block_writes: flags.has_block_writes
                    && slots.iter().any(|&g| reaches[g].block_writes.is_some()),
                has_links: flags.has_links && slots.iter().any(|&g| !reaches[g].links.is_empty()),
                has_entity_reads: flags.has_entity_reads
                    && slots.iter().any(|&g| reaches[g].reads_entities),
            };
            let mut local = partition_impl(
                slots.len(),
                |i| {
                    let g = slots[i];
                    (ids.get(g).copied().unwrap_or(0), &reaches[g])
                },
                &local_idle,
                &local_players,
                Some(local_flags),
                &[],
            )?;
            for s in &mut local.members {
                *s = slots[*s];
            }
            Some(local)
        })
        .collect();

    let per_comp = per_comp?;
    let total_islands: usize = per_comp.iter().map(Islands::len).sum();
    let total_members: usize = per_comp.iter().map(|c| c.members.len()).sum();
    let mut offsets = Vec::with_capacity(total_islands + 1);
    let mut members = Vec::with_capacity(total_members);
    offsets.push(0);
    #[cfg(debug_assertions)]
    let mut map = FxHashMap::with_capacity_and_hasher(
        reaches.len() + player_count,
        rustc_hash::FxBuildHasher,
    );
    for local in per_comp {
        #[cfg(debug_assertions)]
        {
            let island_base = offsets.len() - 1;
            for (&id, &local_idx) in local.island_of.iter() {
                map.insert(id, island_base + local_idx);
            }
        }
        let member_base = members.len();
        members.extend_from_slice(&local.members);
        for &end in &local.offsets[1..] {
            offsets.push(member_base + end);
        }
    }

    Some(Islands {
        offsets,
        members,
        #[cfg(debug_assertions)]
        island_of: Arc::new(map),
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "entity, player, link, and block-write partitioning share DSU state"
)]
fn partition_impl<'a>(
    node_count: usize,
    node_at: impl Fn(usize) -> (i32, &'a TickReach),
    idle_entities: &[(i32, BoundingBox)],
    players: &[(i32, BoundingBox)],
    known_flags: Option<ResolveFlags>,
    passive_writes: &[(i32, PassiveBlockWrites)],
) -> Option<Islands> {
    if known_flags.is_none() {
        for slot in 0..node_count {
            if node_at(slot).1.global {
                return None;
            }
        }
    }
    let has_links = known_flags.map_or_else(
        || (0..node_count).any(|slot| !node_at(slot).1.links.is_empty()),
        |f| f.has_links,
    );
    let has_block_writes =
        !passive_writes.is_empty() || known_flags.is_none_or(|f| f.has_block_writes);
    let known_no_entity_reads = known_flags.is_some_and(|f| !f.has_entity_reads);
    let mut readers: Vec<usize> = Vec::new();
    if !known_no_entity_reads {
        for slot in 0..node_count {
            if node_at(slot).1.reads_entities {
                readers.push(slot);
            }
        }
    }
    let any_reads_entities = !readers.is_empty() || !passive_writes.is_empty();

    // Fast path: isolated non-interacting entities (e.g. resting items off their merge tick
    // with no overlapping players, links, or block writers in this component).
    if !any_reads_entities
        && !has_links
        && !has_block_writes
        && (players.is_empty()
            || !(0..node_count).any(|slot| {
                let pr = &node_at(slot).1.players;
                players.iter().any(|(_, body)| overlaps(pr, body))
            }))
    {
        let mut budget = PlanningBudget::for_entities(node_count + idle_entities.len());
        budget.spend(node_count)?;
        budget.spend(idle_entities.len())?;
        for slot in 0..node_count {
            budget.validate_bounds(&node_at(slot).1.body, CELL_SIZE)?;
        }
        for &(_, body) in idle_entities {
            budget.validate_bounds(&body, CELL_SIZE)?;
        }
        if node_count >= 512 {
            let batch_count = (rayon::current_num_threads() * 4)
                .clamp(16, 128)
                .min(node_count);
            let mut offsets = Vec::with_capacity(batch_count + 1);
            offsets.push(0);
            for b in 1..=batch_count {
                offsets.push(node_count * b / batch_count);
            }
            #[cfg(debug_assertions)]
            let island_of = {
                let mut map =
                    FxHashMap::with_capacity_and_hasher(node_count, rustc_hash::FxBuildHasher);
                for (island_idx, win) in offsets.windows(2).enumerate() {
                    for slot in win[0]..win[1] {
                        map.insert(node_at(slot).0, island_idx);
                    }
                }
                Arc::new(map)
            };
            return Some(Islands {
                offsets,
                members: (0..node_count).collect(),
                #[cfg(debug_assertions)]
                island_of,
            });
        }
        #[cfg(debug_assertions)]
        let island_of = {
            let mut map =
                FxHashMap::with_capacity_and_hasher(node_count, rustc_hash::FxBuildHasher);
            for slot in 0..node_count {
                map.insert(node_at(slot).0, slot);
            }
            Arc::new(map)
        };
        return Some(Islands {
            offsets: (0..=node_count).collect(),
            members: (0..node_count).collect(),
            #[cfg(debug_assertions)]
            island_of,
        });
    }

    // Sparse-reader fast path: when only a handful of entities read neighbours (e.g. a 16x16
    // item chunk where 1..=8 items are on their 40-tick merge check), skip building Grid/Query.
    if readers.len() <= 8
        && !has_links
        && !has_block_writes
        && players.is_empty()
        && idle_entities.is_empty()
    {
        let mut budget = PlanningBudget::for_entities(node_count);
        budget.spend(node_count)?;
        let mut reader_boxes: Vec<(usize, BoundingBox)> = Vec::with_capacity(readers.len());
        let mut union_readers = node_at(readers[0]).1.entities;
        for &rslot in &readers {
            let area = node_at(rslot).1.entities;
            budget.validate_bounds(&area, CELL_SIZE)?;
            union_readers = union(&union_readers, &area);
            reader_boxes.push((rslot, area));
        }
        let mut sets = DisjointSets::new(node_count);
        for slot in 0..node_count {
            let body = node_at(slot).1.body;
            budget.validate_bounds(&body, CELL_SIZE)?;
            if !overlaps(&body, &union_readers) {
                continue;
            }
            for &(rslot, area) in &reader_boxes {
                if overlaps(&body, &area) {
                    sets.union(slot, rslot);
                }
            }
        }
        let mut island_of_root = vec![usize::MAX; node_count];
        let mut island_sizes: Vec<usize> = Vec::new();
        let mut slot_island: Vec<usize> = Vec::with_capacity(node_count);
        for slot in 0..node_count {
            let root = sets.find(slot);
            let island = if island_of_root[root] == usize::MAX {
                let id = island_sizes.len();
                island_of_root[root] = id;
                island_sizes.push(0);
                id
            } else {
                island_of_root[root]
            };
            island_sizes[island] += 1;
            slot_island.push(island);
        }
        let mut offsets = Vec::with_capacity(island_sizes.len() + 1);
        let mut sum = 0;
        offsets.push(0);
        for size in &island_sizes {
            sum += *size;
            offsets.push(sum);
        }
        let mut write_pos = offsets[..island_sizes.len()].to_vec();
        let mut members = vec![0usize; node_count];
        for (slot, island) in slot_island.into_iter().enumerate() {
            let pos = write_pos[island];
            members[pos] = slot;
            write_pos[island] = pos + 1;
        }
        #[cfg(debug_assertions)]
        let island_of = {
            let mut map =
                FxHashMap::with_capacity_and_hasher(node_count, rustc_hash::FxBuildHasher);
            for slot in 0..node_count {
                map.insert(node_at(slot).0, island_of_root[sets.find(slot)]);
            }
            Arc::new(map)
        };
        return Some(Islands {
            offsets,
            members,
            #[cfg(debug_assertions)]
            island_of,
        });
    }

    let mut budget = PlanningBudget::for_entities(node_count + idle_entities.len());
    budget.spend(node_count)?;
    budget.spend(idle_entities.len())?;
    budget.spend(players.len())?;

    let mut sets = DisjointSets::new(node_count + idle_entities.len() + players.len());
    let need_slots = cfg!(debug_assertions) || has_links || !passive_writes.is_empty();
    let mut slots: FxHashMap<i32, usize> = if need_slots {
        FxHashMap::with_capacity_and_hasher(
            node_count + idle_entities.len() + players.len(),
            rustc_hash::FxBuildHasher,
        )
    } else {
        FxHashMap::default()
    };
    let mut entity_grid = if any_reads_entities {
        Grid::with_capacity(node_count + idle_entities.len())
    } else {
        Grid::default()
    };
    for slot in 0..node_count {
        let (id, reach) = node_at(slot);
        if need_slots {
            slots.insert(id, slot);
        }
        if any_reads_entities {
            entity_grid.insert(slot, reach.body, &mut budget)?;
        } else {
            budget.validate_bounds(&reach.body, CELL_SIZE)?;
        }
    }
    for (offset, &(id, body)) in idle_entities.iter().enumerate() {
        let slot = node_count + offset;
        if need_slots {
            slots.insert(id, slot);
        }
        if any_reads_entities {
            entity_grid.insert(slot, body, &mut budget)?;
        } else {
            budget.validate_bounds(&body, CELL_SIZE)?;
        }
    }
    let first_player = node_count + idle_entities.len();
    if need_slots {
        for (offset, (id, _)) in players.iter().enumerate() {
            slots.insert(*id, first_player + offset);
        }
    }

    let mut query = if any_reads_entities {
        Query::new(sets.len())
    } else {
        Query::new(0)
    };
    let mut prev_query: Option<(usize, BoundingBox)> = None;
    let has_players = !players.is_empty();
    for slot in 0..node_count {
        let (_, reach) = node_at(slot);
        if reach.reads_entities {
            let skipped = if let Some((prev_slot, prev_area)) = prev_query
                && contains(&prev_area, &reach.entities)
                && sets.find(slot) == sets.find(prev_slot)
            {
                true
            } else if !entity_grid.small_cells.is_empty() {
                let small_size = entity_grid.small_cell_size();
                let home = (
                    (reach.body.min.x / small_size).floor() as i32,
                    (reach.body.min.z / small_size).floor() as i32,
                );
                entity_grid
                    .small_cells
                    .get(&home)
                    .and_then(|cell| cell.last_query)
                    .is_some_and(|(q_slot, q_area)| {
                        contains(&q_area, &reach.entities) && sets.find(slot) == sets.find(q_slot)
                    })
            } else {
                false
            };
            if !skipped {
                entity_grid.union_overlapping(
                    &mut sets,
                    &mut query,
                    slot,
                    &reach.entities,
                    None,
                    &mut budget,
                )?;
                prev_query = Some((slot, reach.entities));
                if !entity_grid.small_cells.is_empty() {
                    let small_size = entity_grid.small_cell_size();
                    let home = (
                        (reach.body.min.x / small_size).floor() as i32,
                        (reach.body.min.z / small_size).floor() as i32,
                    );
                    if let Some(cell) = entity_grid.small_cells.get_mut(&home) {
                        cell.last_query = Some((slot, reach.entities));
                    }
                }
            }
        }
        if has_players {
            budget.spend(players.len())?;
            for (offset, (_, body)) in players.iter().enumerate() {
                if overlaps(&reach.players, body) {
                    sets.union(slot, first_player + offset);
                }
            }
        }
        if has_links && !reach.links.is_empty() {
            budget.spend(reach.links.len())?;
            for link in &reach.links {
                let other = *slots.entry(*link).or_insert_with(|| sets.push());
                sets.union(slot, other);
            }
        }
    }

    if has_block_writes {
        let writers: Vec<_> = (0..node_count)
            .filter_map(|slot| node_at(slot).1.block_writes.map(|writes| (slot, writes)))
            .collect();
        if !writers.is_empty() {
            for &(_, writes) in &writers {
                budget.validate_bounds(&writes, CELL_SIZE)?;
            }
            let mut writers_bounds = writers[0].1;
            for &(_, writes) in &writers[1..] {
                writers_bounds = union(&writers_bounds, &writes);
            }
            // Group readers and writers by their current DSU root so crowded farms/halls
            // whose members already share an island are checked once per island instead of
            // inserting hundreds of overlapping large block_reads boxes into a grid.
            let mut root_id_of = vec![usize::MAX; sets.len()];
            let mut root_slots: Vec<usize> = Vec::new();
            let mut root_reads_bbox: Vec<BoundingBox> = Vec::new();
            let mut root_readers: Vec<Vec<usize>> = Vec::new();
            for slot in 0..node_count {
                let (_, reach) = node_at(slot);
                budget.validate_bounds(&reach.block_reads, CELL_SIZE)?;
                if !overlaps(&reach.block_reads, &writers_bounds) {
                    continue;
                }
                let root = sets.find(slot);
                let rid = root_id_of[root];
                if rid == usize::MAX {
                    let id = root_slots.len();
                    root_id_of[root] = id;
                    root_slots.push(root);
                    root_reads_bbox.push(reach.block_reads);
                    root_readers.push(vec![slot]);
                } else {
                    root_reads_bbox[rid] = union(&root_reads_bbox[rid], &reach.block_reads);
                    root_readers[rid].push(slot);
                }
            }
            if !root_slots.is_empty() {
                let mut writer_root_id_of = vec![usize::MAX; sets.len()];
                let mut writer_roots: Vec<usize> = Vec::new();
                let mut writer_bbox: Vec<BoundingBox> = Vec::new();
                let mut writer_list: Vec<Vec<BoundingBox>> = Vec::new();
                for (writer_slot, writes) in writers {
                    let root = sets.find(writer_slot);
                    let wid = writer_root_id_of[root];
                    if wid == usize::MAX {
                        let id = writer_roots.len();
                        writer_root_id_of[root] = id;
                        writer_roots.push(root);
                        writer_bbox.push(writes);
                        writer_list.push(vec![writes]);
                    } else {
                        writer_bbox[wid] = union(&writer_bbox[wid], &writes);
                        writer_list[wid].push(writes);
                    }
                }
                let check_root_pair = |wi: usize,
                                       ri: usize,
                                       sets: &mut DisjointSets,
                                       budget: &mut PlanningBudget|
                 -> Option<()> {
                    let wr = writer_roots[wi];
                    let rr = root_slots[ri];
                    if sets.find(wr) == sets.find(rr) {
                        return Some(());
                    }
                    if !overlaps(&writer_bbox[wi], &root_reads_bbox[ri]) {
                        return Some(());
                    }
                    'outer: for &writes in &writer_list[wi] {
                        if !overlaps(&writes, &root_reads_bbox[ri]) {
                            continue;
                        }
                        budget.spend(root_readers[ri].len())?;
                        for &rslot in &root_readers[ri] {
                            if overlaps(&writes, &node_at(rslot).1.block_reads) {
                                sets.union(wr, rr);
                                break 'outer;
                            }
                        }
                    }
                    Some(())
                };
                if writer_roots.len() <= 32 || root_slots.len() <= 32 {
                    for wi in 0..writer_roots.len() {
                        budget.spend(root_slots.len())?;
                        for ri in 0..root_slots.len() {
                            check_root_pair(wi, ri, &mut sets, &mut budget)?;
                        }
                    }
                } else {
                    let mut root_grid = Grid::with_capacity(root_slots.len());
                    for (ri, &bbox) in root_reads_bbox.iter().enumerate() {
                        root_grid.insert(ri, bbox, &mut budget)?;
                    }
                    let mut root_query = Query::new(root_slots.len());
                    let mut candidates = Vec::new();
                    for (wi, wb) in writer_bbox.iter().enumerate().take(writer_roots.len()) {
                        candidates.clear();
                        root_grid.for_each_overlapping(&mut root_query, wb, &mut budget, |ri| {
                            candidates.push(ri);
                        })?;
                        for &ri in &candidates {
                            check_root_pair(wi, ri, &mut sets, &mut budget)?;
                        }
                    }
                }
            }
        }
    }

    if !passive_writes.is_empty() {
        let mut block_grid = Grid::with_capacity(node_count);
        for slot in 0..node_count {
            block_grid.insert(slot, node_at(slot).1.block_reads, &mut budget)?;
        }
        let mut query = Query::new(sets.len());
        // Anyone who can hit the owner is already joined to its slot, even for an idle owner.
        let mut passive_grid = Grid::default();
        let mut owners = Vec::with_capacity(passive_writes.len());
        let mut passive_query = Query::new(passive_writes.len());
        for (id, writes) in passive_writes {
            let slot = *slots.get(id)?;
            block_grid.union_overlapping(
                &mut sets,
                &mut query,
                slot,
                &writes.blocks,
                None,
                &mut budget,
            )?;
            entity_grid.union_overlapping(
                &mut sets,
                &mut query,
                slot,
                &writes.blocks,
                None,
                &mut budget,
            )?;
            let notifications = entity_grid
                .boxes
                .get(slot)?
                .expand_all(writes.notification_radius);
            entity_grid.union_overlapping(
                &mut sets,
                &mut query,
                slot,
                &notifications,
                None,
                &mut budget,
            )?;
            passive_grid.for_each_overlapping(
                &mut passive_query,
                &writes.blocks,
                &mut budget,
                |other| {
                    sets.union(slot, owners[other]);
                },
            )?;
            passive_grid.insert(owners.len(), writes.blocks, &mut budget)?;
            owners.push(slot);
        }
    }

    let mut island_of_root = vec![usize::MAX; sets.len()];
    let mut island_sizes: Vec<usize> = Vec::new();
    let mut slot_island: Vec<usize> = Vec::with_capacity(node_count);
    for slot in 0..node_count {
        let root = sets.find(slot);
        let island = if island_of_root[root] == usize::MAX {
            let id = island_sizes.len();
            island_of_root[root] = id;
            island_sizes.push(0);
            id
        } else {
            island_of_root[root]
        };
        island_sizes[island] += 1;
        slot_island.push(island);
    }
    let mut offsets = Vec::with_capacity(island_sizes.len() + 1);
    let mut sum = 0;
    offsets.push(0);
    for size in &island_sizes {
        sum += *size;
        offsets.push(sum);
    }
    let mut write_pos = offsets[..island_sizes.len()].to_vec();
    let mut members = vec![0usize; node_count];
    for (slot, island) in slot_island.into_iter().enumerate() {
        let pos = write_pos[island];
        members[pos] = slot;
        write_pos[island] = pos + 1;
    }
    #[cfg(debug_assertions)]
    let island_of = slots
        .into_iter()
        .filter_map(|(id, slot)| {
            let root = sets.find(slot);
            let island = island_of_root[root];
            (island != usize::MAX).then_some((id, island))
        })
        .collect();
    Some(Islands {
        offsets,
        members,
        #[cfg(debug_assertions)]
        island_of: Arc::new(island_of),
    })
}

#[cfg(debug_assertions)]
thread_local! {
    static TICKING: std::cell::RefCell<Option<(i32, Arc<IslandMap>)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(debug_assertions)]
static REPORTED_ESCAPES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Marks `entity_id` as ticking on this thread until [`leave`].
#[cfg(debug_assertions)]
pub fn enter(islands: &Islands, entity_id: i32) {
    TICKING.set(Some((entity_id, islands.island_of.clone())));
}

#[cfg(debug_assertions)]
pub fn leave() {
    TICKING.set(None);
}

/// Warns in debug builds when the ticking entity reaches `entity_id` in another island.
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::missing_const_for_fn,
        reason = "The debug implementation accesses thread-local state"
    )
)]
pub fn check_reached(entity_id: i32) {
    #[cfg(debug_assertions)]
    {
        let escaped = TICKING.with_borrow(|ticking| {
            ticking.as_ref().and_then(|(ticking, island_of)| {
                let own = island_of.get(ticking)?;
                let other = island_of.get(&entity_id)?;
                (own != other).then_some(*ticking)
            })
        });
        if let Some(ticking) = escaped
            && REPORTED_ESCAPES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20
        {
            tracing::warn!(
                "Entity {ticking} reached entity {entity_id} outside its tick island; its tick reach is too small"
            );
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = entity_id;
}

/// Touching faces count as overlapping.
#[inline]
fn overlaps(a: &BoundingBox, b: &BoundingBox) -> bool {
    a.min.x <= b.max.x
        && a.max.x >= b.min.x
        && a.min.y <= b.max.y
        && a.max.y >= b.min.y
        && a.min.z <= b.max.z
        && a.max.z >= b.min.z
}

/// True when `outer` completely encloses `inner` on all three axes.
#[inline]
fn contains(outer: &BoundingBox, inner: &BoundingBox) -> bool {
    outer.min.x <= inner.min.x
        && outer.max.x >= inner.max.x
        && outer.min.y <= inner.min.y
        && outer.max.y >= inner.max.y
        && outer.min.z <= inner.min.z
        && outer.max.z >= inner.max.z
}

fn cells_of(min: f64, max: f64, size: f64) -> Option<std::ops::RangeInclusive<i32>> {
    if !min.is_finite() || !max.is_finite() || min > max {
        return None;
    }
    Some(((min / size).floor() as i32)..=((max / size).floor() as i32))
}

fn cell_count(range: &std::ops::RangeInclusive<i32>) -> Option<usize> {
    usize::try_from(i64::from(*range.end()) - i64::from(*range.start()) + 1).ok()
}

const NO_MEMBER: u32 = u32::MAX;

struct Cell {
    head: u32,
    len: u32,
    /// Union bounding box of all members in this cell (for O(1) miss rejection).
    outer_min: Vector3<f64>,
    outer_max: Vector3<f64>,
    /// Tight inner bounds (`lowest_max`, `highest_min`) across all members: any query `area`
    /// with `area.min <= lowest_max` and `area.max >= highest_min` overlaps every member.
    lowest_max: Vector3<f64>,
    highest_min: Vector3<f64>,
    /// Every member is already in one set.
    merged: bool,
    /// Last full `union_overlapping` query executed from a member of this cell.
    last_query: Option<(usize, BoundingBox)>,
}

/// Boxes bucketed by column. Slots are inserted in order from zero.
#[derive(Default)]
struct Grid {
    refined: bool,
    fine: bool,
    has_small_box: bool,
    small_cells: FxHashMap<(i32, i32), Cell>,
    /// Bitmask of occupied `small_cells` inside each 16x16 coarse cell (4x4 for 4.0, 8x8 for 2.0).
    small_coarse: FxHashMap<(i32, i32), u64>,
    cells: FxHashMap<(i32, i32), Cell>,
    member_slot: Vec<u32>,
    member_next: Vec<u32>,
    boxes: Vec<BoundingBox>,
}

impl Grid {
    const fn small_cell_size(&self) -> f64 {
        if self.fine {
            FINE_CELL_SIZE
        } else {
            SMALL_CELL_SIZE
        }
    }

    const fn small_per_coarse(&self) -> i32 {
        if self.fine { 8 } else { 4 }
    }

    const fn small_shift(&self) -> u32 {
        if self.fine { 3 } else { 2 }
    }

    fn with_capacity(capacity: usize) -> Self {
        let refined = capacity >= MIN_COLUMN_DENSITY * 4;
        let fine = capacity >= 256;
        Self {
            refined,
            fine,
            has_small_box: false,
            small_cells: if refined {
                FxHashMap::with_capacity_and_hasher(
                    (capacity / 8).max(64),
                    rustc_hash::FxBuildHasher,
                )
            } else {
                FxHashMap::default()
            },
            small_coarse: FxHashMap::default(),
            cells: FxHashMap::default(),
            member_slot: Vec::with_capacity(capacity),
            member_next: Vec::with_capacity(capacity),
            boxes: Vec::with_capacity(capacity),
        }
    }

    fn any_overlapping(&self, area: &BoundingBox) -> bool {
        if self.boxes.is_empty() {
            return false;
        }
        let check_cell = |cell: &Cell| -> bool {
            if area.min.x > cell.outer_max.x
                || area.max.x < cell.outer_min.x
                || area.min.y > cell.outer_max.y
                || area.max.y < cell.outer_min.y
                || area.min.z > cell.outer_max.z
                || area.max.z < cell.outer_min.z
            {
                return false;
            }
            if area.min.x <= cell.lowest_max.x
                && area.max.x >= cell.highest_min.x
                && area.min.y <= cell.lowest_max.y
                && area.max.y >= cell.highest_min.y
                && area.min.z <= cell.lowest_max.z
                && area.max.z >= cell.highest_min.z
            {
                return true;
            }
            let mut idx = cell.head;
            while idx != NO_MEMBER {
                let slot = self.member_slot[idx as usize] as usize;
                if overlaps(area, &self.boxes[slot]) {
                    return true;
                }
                idx = self.member_next[idx as usize];
            }
            false
        };
        if !self.cells.is_empty()
            && let (Some(xs), Some(zs)) = (
                cells_of(area.min.x, area.max.x, CELL_SIZE),
                cells_of(area.min.z, area.max.z, CELL_SIZE),
            )
        {
            for cx in xs {
                for cz in zs.clone() {
                    if let Some(cell) = self.cells.get(&(cx, cz))
                        && check_cell(cell)
                    {
                        return true;
                    }
                }
            }
        }
        if !self.small_cells.is_empty() {
            let small_size = self.small_cell_size();
            if let (Some(xs), Some(zs)) = (
                cells_of(area.min.x, area.max.x, small_size),
                cells_of(area.min.z, area.max.z, small_size),
            ) {
                let min_sx = *xs.start();
                let max_sx = *xs.end();
                let min_sz = *zs.start();
                let max_sz = *zs.end();
                let per = self.small_per_coarse();
                let shift = self.small_shift();
                let min_cx = min_sx.div_euclid(per);
                let max_cx = max_sx.div_euclid(per);
                let min_cz = min_sz.div_euclid(per);
                let max_cz = max_sz.div_euclid(per);
                for cx in min_cx..=max_cx {
                    for cz in min_cz..=max_cz {
                        let Some(&mask) = self.small_coarse.get(&(cx, cz)) else {
                            continue;
                        };
                        let sx_lo = min_sx.max(cx * per) - cx * per;
                        let sx_hi = max_sx.min(cx * per + per - 1) - cx * per;
                        let sz_lo = min_sz.max(cz * per) - cz * per;
                        let sz_hi = max_sz.min(cz * per + per - 1) - cz * per;
                        for lx in sx_lo..=sx_hi {
                            for lz in sz_lo..=sz_hi {
                                let bit = 1u64 << ((lx << shift) | lz);
                                if (mask & bit) != 0
                                    && let Some(cell) =
                                        self.small_cells.get(&(cx * per + lx, cz * per + lz))
                                    && check_cell(cell)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
        }
        false
    }

    fn insert(
        &mut self,
        slot: usize,
        area: BoundingBox,
        budget: &mut PlanningBudget,
    ) -> Option<()> {
        debug_assert_eq!(slot, self.boxes.len());
        self.insert_cells(slot, area, budget)?;
        self.boxes.push(area);
        if !self.refined
            && self.has_small_box
            && !self.cells.is_empty()
            && self.boxes.len() / MIN_COLUMN_DENSITY >= self.cells.len()
        {
            // Sparse grids retain the cheaper coarse-only query path.
            self.refined = true;
            self.cells.clear();
            self.member_slot.clear();
            self.member_next.clear();
            for slot in 0..self.boxes.len() {
                self.insert_cells(slot, self.boxes[slot], budget)?;
            }
        }
        Some(())
    }

    fn insert_cells(
        &mut self,
        slot: usize,
        area: BoundingBox,
        budget: &mut PlanningBudget,
    ) -> Option<()> {
        let small_size = self.small_cell_size();
        let per_coarse = self.small_per_coarse();
        let shift = self.small_shift();
        let fits_small =
            area.max.x - area.min.x <= small_size && area.max.z - area.min.z <= small_size;
        if fits_small {
            self.has_small_box = true;
        }
        let is_small = self.refined && fits_small;
        let (cells, size) = if is_small {
            (&mut self.small_cells, small_size)
        } else {
            (&mut self.cells, CELL_SIZE)
        };
        let [xs, zs] = budget.cells(&area, size)?;
        for x in xs {
            for z in zs.clone() {
                if is_small {
                    let cx = x.div_euclid(per_coarse);
                    let cz = z.div_euclid(per_coarse);
                    let bit = ((x.rem_euclid(per_coarse) as u32) << shift)
                        | (z.rem_euclid(per_coarse) as u32);
                    *self.small_coarse.entry((cx, cz)).or_insert(0) |= 1u64 << bit;
                }
                let cell = cells.entry((x, z)).or_insert_with(|| Cell {
                    head: NO_MEMBER,
                    len: 0,
                    outer_min: Vector3::new(f64::INFINITY, f64::INFINITY, f64::INFINITY),
                    outer_max: Vector3::new(
                        f64::NEG_INFINITY,
                        f64::NEG_INFINITY,
                        f64::NEG_INFINITY,
                    ),
                    lowest_max: Vector3::new(f64::INFINITY, f64::INFINITY, f64::INFINITY),
                    highest_min: Vector3::new(
                        f64::NEG_INFINITY,
                        f64::NEG_INFINITY,
                        f64::NEG_INFINITY,
                    ),
                    merged: false,
                    last_query: None,
                });
                let node_idx = self.member_slot.len() as u32;
                self.member_slot.push(slot as u32);
                self.member_next.push(cell.head);
                cell.head = node_idx;
                cell.len += 1;
                cell.outer_min.x = cell.outer_min.x.min(area.min.x);
                cell.outer_min.y = cell.outer_min.y.min(area.min.y);
                cell.outer_min.z = cell.outer_min.z.min(area.min.z);
                cell.outer_max.x = cell.outer_max.x.max(area.max.x);
                cell.outer_max.y = cell.outer_max.y.max(area.max.y);
                cell.outer_max.z = cell.outer_max.z.max(area.max.z);
                cell.lowest_max.x = cell.lowest_max.x.min(area.max.x);
                cell.lowest_max.y = cell.lowest_max.y.min(area.max.y);
                cell.lowest_max.z = cell.lowest_max.z.min(area.max.z);
                cell.highest_min.x = cell.highest_min.x.max(area.min.x);
                cell.highest_min.y = cell.highest_min.y.max(area.min.y);
                cell.highest_min.z = cell.highest_min.z.max(area.min.z);
            }
        }
        Some(())
    }

    fn for_each_overlapping(
        &self,
        query: &mut Query,
        area: &BoundingBox,
        budget: &mut PlanningBudget,
        mut visit: impl FnMut(usize),
    ) -> Option<()> {
        query.next();
        let small_size = self.small_cell_size();
        for (cells, size) in [(&self.small_cells, small_size), (&self.cells, CELL_SIZE)] {
            if cells.is_empty() {
                continue;
            }
            let [xs, zs] = budget.cells(area, size)?;
            for x in xs {
                for z in zs.clone() {
                    if let Some(cell) = cells.get(&(x, z)) {
                        if area.min.x > cell.outer_max.x
                            || area.max.x < cell.outer_min.x
                            || area.min.y > cell.outer_max.y
                            || area.max.y < cell.outer_min.y
                            || area.min.z > cell.outer_max.z
                            || area.max.z < cell.outer_min.z
                        {
                            budget.spend(1)?;
                            continue;
                        }
                        budget.spend(cell.len as usize)?;
                        let mut cur = cell.head;
                        while cur != NO_MEMBER {
                            let member = self.member_slot[cur as usize] as usize;
                            if query.visit(member) && overlaps(area, &self.boxes[member]) {
                                visit(member);
                            }
                            cur = self.member_next[cur as usize];
                        }
                    }
                }
            }
        }
        Some(())
    }

    /// Visits overlapping members and unlinks any member for which `visit` returns `true`
    /// so repeated queries over already-activated candidates run in O(1).
    fn drain_overlapping(
        &mut self,
        query: &mut Query,
        area: &BoundingBox,
        budget: &mut PlanningBudget,
        mut visit: impl FnMut(usize) -> bool,
    ) -> Option<()> {
        query.next();
        let small_size = self.small_cell_size();
        let member_slot = &self.member_slot;
        let member_next = &mut self.member_next;
        let boxes = &self.boxes;
        for (cells, size) in [
            (&mut self.small_cells, small_size),
            (&mut self.cells, CELL_SIZE),
        ] {
            if cells.is_empty() {
                continue;
            }
            let [xs, zs] = budget.cells(area, size)?;
            for x in xs {
                for z in zs.clone() {
                    let Some(cell) = cells.get_mut(&(x, z)) else {
                        continue;
                    };
                    if cell.head == NO_MEMBER
                        || area.min.x > cell.outer_max.x
                        || area.max.x < cell.outer_min.x
                        || area.min.y > cell.outer_max.y
                        || area.max.y < cell.outer_min.y
                        || area.min.z > cell.outer_max.z
                        || area.max.z < cell.outer_min.z
                    {
                        budget.spend(1)?;
                        continue;
                    }
                    budget.spend(cell.len as usize)?;
                    let mut prev = NO_MEMBER;
                    let mut cur = cell.head;
                    while cur != NO_MEMBER {
                        let next = member_next[cur as usize];
                        let member = member_slot[cur as usize] as usize;
                        let remove =
                            query.visit(member) && overlaps(area, &boxes[member]) && visit(member);
                        if remove {
                            if prev == NO_MEMBER {
                                cell.head = next;
                            } else {
                                member_next[prev as usize] = next;
                            }
                            cell.len -= 1;
                        } else {
                            prev = cur;
                        }
                        cur = next;
                    }
                }
            }
        }
        Some(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dense/small/large grid tiers share visited query tracking and cell merging"
    )]
    fn union_overlapping(
        &mut self,
        sets: &mut DisjointSets,
        query: &mut Query,
        slot: usize,
        area: &BoundingBox,
        slot_map: Option<&[usize]>,
        budget: &mut PlanningBudget,
    ) -> Option<()> {
        query.next();
        let member_slot = &self.member_slot;
        let member_next = &self.member_next;
        let boxes = &self.boxes;
        let visit_cell = |cell: &mut Cell,
                          sets: &mut DisjointSets,
                          query: &mut Query,
                          budget: &mut PlanningBudget|
         -> Option<()> {
            if cell.head == NO_MEMBER
                || area.min.x > cell.outer_max.x
                || area.max.x < cell.outer_min.x
                || area.min.y > cell.outer_max.y
                || area.max.y < cell.outer_min.y
                || area.min.z > cell.outer_max.z
                || area.max.z < cell.outer_min.z
            {
                budget.spend(1)?;
                return Some(());
            }
            if cell.merged {
                let first = member_slot[cell.head as usize] as usize;
                let rep = slot_map.map_or(first, |m| m[first]);
                if sets.find(slot) == sets.find(rep) {
                    budget.spend(1)?;
                    return Some(());
                }
            }
            let covered = area.min.x <= cell.lowest_max.x
                && area.max.x >= cell.highest_min.x
                && area.min.y <= cell.lowest_max.y
                && area.max.y >= cell.highest_min.y
                && area.min.z <= cell.lowest_max.z
                && area.max.z >= cell.highest_min.z;
            if covered {
                if cell.merged {
                    budget.spend(1)?;
                    let first = member_slot[cell.head as usize] as usize;
                    sets.union(slot, slot_map.map_or(first, |m| m[first]));
                } else {
                    budget.spend(cell.len as usize)?;
                    let mut cur = cell.head;
                    while cur != NO_MEMBER {
                        let member = member_slot[cur as usize] as usize;
                        sets.union(slot, slot_map.map_or(member, |m| m[member]));
                        cur = member_next[cur as usize];
                    }
                    cell.merged = true;
                }
                return Some(());
            }
            budget.spend(cell.len as usize)?;
            let mut cur = cell.head;
            let mut common_root: Option<usize> = None;
            let mut all_same = true;
            while cur != NO_MEMBER {
                let member = member_slot[cur as usize] as usize;
                let mapped = slot_map.map_or(member, |m| m[member]);
                if query.visit(member) && overlaps(area, &boxes[member]) {
                    sets.union(slot, mapped);
                }
                if all_same {
                    let root = sets.find(mapped);
                    match common_root {
                        None => common_root = Some(root),
                        Some(r) if sets.find(r) == root => common_root = Some(root),
                        Some(_) => all_same = false,
                    }
                }
                cur = member_next[cur as usize];
            }
            if all_same {
                cell.merged = true;
            }
            Some(())
        };

        if !self.small_cells.is_empty() {
            let small_size = self.small_cell_size();
            let per_coarse = self.small_per_coarse();
            let shift = self.small_shift();
            let low_mask = (1u32 << shift) - 1;
            let broad_limit = small_size * 8.0;
            let broad_query =
                area.max.x - area.min.x > broad_limit || area.max.z - area.min.z > broad_limit;
            if broad_query {
                let [cxs, czs] = budget.cells(area, CELL_SIZE)?;
                for cx in cxs {
                    for cz in czs.clone() {
                        let Some(&mask) = self.small_coarse.get(&(cx, cz)) else {
                            continue;
                        };
                        let mut bits = mask;
                        while bits != 0 {
                            let bit = bits.trailing_zeros();
                            bits &= bits - 1;
                            let sx = cx * per_coarse + (bit >> shift) as i32;
                            let sz = cz * per_coarse + (bit & low_mask) as i32;
                            if let Some(cell) = self.small_cells.get_mut(&(sx, sz)) {
                                visit_cell(cell, sets, query, budget)?;
                            }
                        }
                    }
                }
            } else {
                let [xs, zs] = budget.cells(area, small_size)?;
                for x in xs {
                    for z in zs.clone() {
                        if let Some(cell) = self.small_cells.get_mut(&(x, z)) {
                            visit_cell(cell, sets, query, budget)?;
                        }
                    }
                }
            }
        }
        if !self.cells.is_empty() {
            let [xs, zs] = budget.cells(area, CELL_SIZE)?;
            for x in xs {
                for z in zs.clone() {
                    if let Some(cell) = self.cells.get_mut(&(x, z)) {
                        visit_cell(cell, sets, query, budget)?;
                    }
                }
            }
        }
        Some(())
    }
}

/// Visits each member once per query.
struct Query {
    stamps: Vec<u32>,
    current: u32,
}

impl Query {
    fn new(len: usize) -> Self {
        Self {
            stamps: vec![0; len],
            current: 0,
        }
    }

    const fn next(&mut self) {
        self.current += 1;
    }

    fn visit(&mut self, member: usize) -> bool {
        let stamp = &mut self.stamps[member];
        let first = *stamp != self.current;
        *stamp = self.current;
        first
    }
}

struct DisjointSets {
    parent: Vec<usize>,
}

impl DisjointSets {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    const fn len(&self) -> usize {
        self.parent.len()
    }

    fn push(&mut self) -> usize {
        self.parent.push(self.parent.len());
        self.parent.len() - 1
    }

    fn find(&mut self, mut index: usize) -> usize {
        while self.parent[index] != index {
            self.parent[index] = self.parent[self.parent[index]];
            index = self.parent[index];
        }
        index
    }

    fn union(&mut self, a: usize, b: usize) {
        let a = self.find(a);
        let b = self.find(b);
        if a != b {
            // Keep the lower index as root so it does not depend on union order.
            self.parent[a.max(b)] = a.min(b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_ignores_small_entity_count_churn_during_serial_cooldown() {
        let mut schedule = Schedule::default();
        assert!(schedule.should_plan(200));
        // Dominant island triggers serial cooldown.
        assert!(!schedule.record_plan(190));

        // ±1..±10 entity churn must not reset the serial cooldown every tick.
        assert!(!schedule.should_plan(201));
        assert!(!schedule.should_plan(199));
        assert!(!schedule.should_plan(205));

        // A large population change (>= 200 / 8 = 25) resets immediately.
        assert!(schedule.should_plan(230));
    }

    fn cube(x: f64, size: f64) -> BoundingBox {
        BoundingBox::new(
            Vector3::new(x, 64.0, 0.0),
            Vector3::new(x + size, 64.0 + size, size),
        )
    }

    fn node(id: i32, x: f64, range: f64) -> (i32, TickReach) {
        let body = cube(x, 1.0);
        let area = body.expand(range, range, range);
        (
            id,
            TickReach {
                body,
                entities: area,
                players: area,
                block_reads: body,
                block_writes: None,
                global: false,
                reads_entities: true,
                links: Vec::new(),
            },
        )
    }

    #[tokio::test]
    async fn idle_linked_creaking_connects_attackers_to_remote_heart_readers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity,
            mob::{Mob, creaking::CreakingEntity},
        };
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::position::BlockPos;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let creaking = CreakingEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::CREAKING,
        ));
        let nodes = [
            node(10, 1.0, 1.0),
            node(11, 30.0, 0.0),
            node(12, 500.0, 0.0),
        ];
        let idle = [(20, cube(0.0, 1.0))];
        let joined = || -> Result<bool, &'static str> {
            let writes = creaking.passive_block_writes().map(|writes| (20, writes));
            let plan = partition_impl(
                nodes.len(),
                |i| (nodes[i].0, &nodes[i].1),
                &idle,
                &[],
                None,
                writes.as_slice(),
            )
            .ok_or("fixture should have parallel islands")?;
            Ok((0..plan.len()).any(|i| plan.island(i).contains(&0) && plan.island(i).contains(&1)))
        };
        assert!(!joined()?);
        creaking.set_transient(BlockPos::new(30, 64, 0));
        assert!(joined()?);
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn passive_block_writes_join_attackers_to_remote_readers_and_writers()
    -> Result<(), &'static str> {
        let nodes = [
            node(10, 1.0, 1.0),
            node(11, 100.0, 0.0),
            node(12, 500.0, 0.0),
            node(13, 900.0, 1.0),
        ];
        let idle = [(20, cube(0.0, 1.0)), (21, cube(901.0, 1.0))];
        let writes = [(20, cube(100.0, 2.0)), (21, cube(102.0, 1.0))].map(|(id, blocks)| {
            (
                id,
                PassiveBlockWrites {
                    blocks,
                    notification_radius: 0.0,
                },
            )
        });
        let ordinary = partition(&nodes, &idle, &[]).ok_or("ordinary nodes")?;
        assert_eq!(ordinary.len(), 4);
        let planned = partition_impl(
            nodes.len(),
            |i| (nodes[i].0, &nodes[i].1),
            &idle,
            &[],
            None,
            &writes,
        )
        .ok_or("passive writes exceed the budget")?;
        assert_eq!(planned.len(), 2);
        assert_eq!(planned.island(0), &[0, 1, 3]);
        assert_eq!(planned.island(1), &[2]);
        Ok(())
    }

    #[test]
    fn block_physics_listener_requires_serial_passive_writes() {
        use crate::plugin::{BoxFuture, EventRwHandler, api::events::EventPriority};
        use std::sync::Arc;

        struct PhysicsHandler;
        impl EventRwHandler<BlockPhysicsEvent> for PhysicsHandler {
            fn handle<'a>(
                &'a self,
                _server: &'a Arc<crate::server::Server>,
                _event: &'a mut BlockPhysicsEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(std::future::ready(()))
            }
        }

        let plugins = PluginManager::new(Vec::new());
        assert!(!plugins_observe_passive_block_writes(&plugins));
        plugins.register_blocking::<BlockPhysicsEvent, _>(
            Arc::new(PhysicsHandler),
            EventPriority::Normal,
            None,
        );
        assert!(plugins_observe_passive_block_writes(&plugins));
    }
}
