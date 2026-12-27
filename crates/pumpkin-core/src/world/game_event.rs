use pumpkin_data::{BlockState, game_event::GameEvent};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::{
    boundingbox::BoundingBox,
    position::{BlockPos, chunk_section_from_pos},
    vector3::Vector3,
};
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::generation::section_coords::section_to_block;
use std::sync::{Arc, Weak, atomic::Ordering};

pub use super::vibration::is_occluded as is_vibration_occluded;
use super::{World, entity_islands};
use crate::entity::EntityBase;

/// Observe a dispatched vanilla game event, including its original source.
pub type GameEventObserver = fn(&World, GameEvent, Vector3<f64>, &GameEventContext<'_>);

static OBSERVER: std::sync::OnceLock<GameEventObserver> = std::sync::OnceLock::new();

/// Install an embedder's event observer. Only the first registration succeeds.
pub fn install_game_event_observer(observer: GameEventObserver) -> bool {
    OBSERVER.set(observer).is_ok()
}

pub struct GameEventContext<'a> {
    pub source_entity: Option<&'a dyn EntityBase>,
    pub affected_state: Option<&'a BlockState>,
    pub(crate) captured_source: Option<Arc<dyn EntityBase>>,
}

impl<'a> GameEventContext<'a> {
    #[must_use]
    pub fn new(
        source_entity: Option<&'a dyn EntityBase>,
        affected_state: Option<&'a BlockState>,
    ) -> Self {
        // A synchronous game-event callback can remove the source before listeners run.
        let captured_source = source_entity.and_then(|source| {
            let entity = source.get_entity();
            entity
                .world
                .load()
                .get_entity_by_uuid(entity.entity_uuid)
                .filter(|found| std::ptr::eq(found.get_entity(), entity))
        });
        Self {
            source_entity,
            affected_state,
            captured_source,
        }
    }

    pub(crate) fn from_source(
        source: Option<&'a Arc<dyn EntityBase>>,
        affected_state: Option<&'a BlockState>,
    ) -> Self {
        Self {
            source_entity: source.map(AsRef::as_ref),
            affected_state,
            captured_source: source.cloned(),
        }
    }
}

pub trait GameEventListener {
    fn listener_position(&self) -> Vector3<f64>;

    fn listener_radius(&self) -> i32;

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        source_position: Vector3<f64>,
    ) -> bool;
}

/// Vanilla `VibrationSystem.getRedstoneStrengthForDistance`.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to [1, 15]"
)]
pub fn redstone_strength_for_distance(distance: f32, listener_radius: i32) -> u8 {
    let power_scale = 15.0 / f64::from(listener_radius);
    let strength = 15 - (power_scale * f64::from(distance)).floor() as i32;
    strength.clamp(1, 15) as u8
}

fn notified_sections(center: BlockPos, radius: i32) -> (Vector3<i32>, Vector3<i32>) {
    (
        chunk_section_from_pos(&center.offset(Vector3::new(-radius, -radius, -radius))),
        chunk_section_from_pos(&center.offset(Vector3::new(radius, radius, radius))),
    )
}

/// The chunk sections whose listeners an event at `position` can notify.
#[must_use]
pub fn notified_area(position: Vector3<f64>, radius: i32) -> BoundingBox {
    let (section_min, section_max) = notified_sections(BlockPos::floored_v(position), radius);
    let block_min = |section: i32| f64::from(section_to_block(section));
    BoundingBox::new(
        Vector3::new(
            block_min(section_min.x),
            block_min(section_min.y),
            block_min(section_min.z),
        ),
        Vector3::new(
            block_min(section_max.x + 1),
            block_min(section_max.y + 1),
            block_min(section_max.z + 1),
        ),
    )
}

impl World {
    // Saved entries remain in the chunk after promotion. Cache only the latest snapshots
    // in a small neighbourhood per thread. A collision simply repeats the lazy lookup.
    fn prepare_event_listeners(&self, pos: Vector2<i32>) -> bool {
        thread_local! {
            static PROMOTED: std::cell::RefCell<[(Weak<ChunkData>, u64); 16]> =
                const { std::cell::RefCell::new([const { (Weak::new(), 0) }; 16]) };
        }
        let slot = ((pos.x & 3) + 4 * (pos.y & 3)) as usize;
        let Some(snapshot) = self.level.read_chunk_sync(&pos, |chunk| {
            let revision = chunk.block_entity_snapshot_revision.load(Ordering::Acquire);
            let seen = PROMOTED.with_borrow(|entries| {
                let (previous, version) = &entries[slot];
                *version == revision && std::ptr::eq(previous.as_ptr(), Arc::as_ptr(chunk))
            });
            (!seen).then(|| (Arc::downgrade(chunk), revision))
        }) else {
            return false;
        };
        if let Some(snapshot) = snapshot {
            // Callbacks can write new NBT or unload the chunk. Only remember the revision
            // we actually inspected, and release all guards before promotion.
            self.migrate_pending_block_entities(pos);
            PROMOTED.with_borrow_mut(|entries| entries[slot] = snapshot);
        }
        true
    }

    fn post_block_game_event(
        &self,
        event: GameEvent,
        position: Vector3<f64>,
        context: &GameEventContext<'_>,
        center: BlockPos,
        section_min: Vector3<i32>,
        section_max: Vector3<i32>,
    ) {
        for x in section_min.x..=section_max.x {
            for z in section_min.z..=section_max.z {
                let chunk = Vector2::new(x, z);
                if !self.prepare_event_listeners(chunk) {
                    continue;
                }
                let Some(entries) = self.block_game_event_listeners.get(&chunk) else {
                    continue;
                };
                let listeners: Vec<_> = entries
                    .iter()
                    .filter(|(pos, entity)| {
                        let section_y = chunk_section_from_pos(pos).y;
                        (section_min.y..=section_max.y).contains(&section_y)
                            && entity.game_event_listener().is_some_and(|listener| {
                                let radius = listener.listener_radius();
                                pos.squared_distance(&center) <= radius * radius
                            })
                    })
                    .map(|(_, entity)| std::sync::Arc::clone(entity))
                    .collect();
                drop(entries);
                for entity in listeners {
                    if let Some(listener) = entity.game_event_listener() {
                        listener.handle_game_event(self, event, context, position);
                    }
                }
            }
        }
    }

    pub(super) fn post_game_event(
        &self,
        event: GameEvent,
        position: Vector3<f64>,
        context: &GameEventContext<'_>,
    ) {
        if let Some(observer) = OBSERVER.get() {
            observer(self, event, position, context);
        }
        let entity_listeners = self.has_game_event_listeners.load(Ordering::Acquire);
        if !entity_listeners
            && !self
                .has_seen_block_game_event_listener
                .load(Ordering::Acquire)
        {
            return;
        }
        let radius = event.notification_radius();
        let center = BlockPos::floored_v(position);
        let (section_min, section_max) = notified_sections(center, radius);
        self.post_block_game_event(event, position, context, center, section_min, section_max);
        if !entity_listeners {
            return;
        }
        let area = notified_area(position, radius);
        for entity in self.entity_index.listeners(&self.entities, area) {
            let Some(mob) = entity.get_mob() else {
                continue;
            };
            if !self
                .level
                .is_chunk_loaded(&entity.get_entity().chunk_pos.load())
            {
                continue;
            }
            mob.for_each_game_event_listener(&mut |listener| {
                let listener_block = BlockPos::floored_v(listener.listener_position());
                let section = chunk_section_from_pos(&listener_block);
                let listener_radius = listener.listener_radius();
                if section.x < section_min.x
                    || section.y < section_min.y
                    || section.z < section_min.z
                    || section.x > section_max.x
                    || section.y > section_max.y
                    || section.z > section_max.z
                    || listener_block.squared_distance(&center) > listener_radius * listener_radius
                {
                    return;
                }
                entity_islands::check_reached(entity.get_entity().entity_id);
                listener.handle_game_event(self, event, context, position);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support;
    use pumpkin_data::{Block, dimension::Dimension};
    use pumpkin_world::{level::ChunkSaveHook, world::BlockFlags};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sensor_index_replaces_releases_and_restores_the_last_listener()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let pos = BlockPos::new(8, 64, 8);
        let key = pos.chunk_position();
        let chunk = ChunkData::empty_sync(key.x, key.y);
        world.level.loaded_chunks.insert(key, Arc::clone(&chunk));
        let indexed = || {
            world
                .block_game_event_listeners
                .get(&key)
                .and_then(|entries| entries.get(&pos).cloned())
        };
        let count = || {
            world
                .block_game_event_listener_count
                .load(Ordering::Acquire)
        };
        for block in [&Block::SCULK_SENSOR, &Block::CALIBRATED_SCULK_SENSOR] {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
            let live = world.get_live_block_entity(&pos).ok_or("missing sensor")?;
            assert_eq!(count(), 1);
            assert!(Arc::ptr_eq(&indexed().ok_or("missing listener")?, &live));
        }
        let before = indexed().ok_or("missing calibrated sensor")?;
        world.before_chunk_save(&chunk, true);
        assert_eq!(count(), 0);
        assert!(!world.block_game_event_listeners.contains_key(&key));

        world.emit_game_event_kind(GameEvent::BlockPlace, pos.up().to_centered_f64());
        let restored = world
            .get_live_block_entity(&pos)
            .ok_or("sensor did not wake")?;
        assert!(!Arc::ptr_eq(&before, &restored));
        assert!(Arc::ptr_eq(&indexed().ok_or("lost listener")?, &restored));
        assert_eq!(count(), 1);

        world.set_block_state(&pos, Block::STONE.default_state.id, BlockFlags::NOTIFY_ALL);
        assert_eq!(count(), 0);
        assert!(indexed().is_none());
        server.shutdown().await;
        Ok(())
    }
}
