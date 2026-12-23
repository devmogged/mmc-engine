pub(crate) mod vibration;

use pumpkin_data::{
    BlockDirection,
    game_event::GameEvent,
    tag::{self, Taggable},
};
use pumpkin_util::math::{
    boundingbox::BoundingBox,
    position::{BlockPos, chunk_section_from_pos},
    vector2::Vector2,
    vector3::Vector3,
};
use pumpkin_world::generation::section_coords::section_to_block;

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
}

/// Test the common source-side spectator, sneaking and vibration-damping rules.
pub(crate) fn vibration_source_allows(event: GameEvent, context: &GameEventContext<'_>) -> bool {
    let Some(source) = context.source_entity else {
        return true;
    };
    let ignored_while_sneaking = tag::GameEvent::MINECRAFT_IGNORE_VIBRATIONS_SNEAKING
        .0
        .contains(event.name());
    !source.is_spectator()
        && (!source.is_stepping_carefully() || !ignored_while_sneaking)
        && !source.dampens_vibrations()
}

/// Vanilla vibration rays nudge the source in every face direction before a wool occlusion test.
pub(crate) fn vibration_occluded(
    world: &World,
    origin: Vector3<f64>,
    destination: Vector3<f64>,
) -> bool {
    let from = BlockPos::floored_v(origin).to_centered_f64();
    let to = BlockPos::floored_v(destination).to_centered_f64();
    BlockDirection::all().iter().all(|direction| {
        let nudged_source = from + direction.to_offset().to_f64() * f64::from(1.0e-5f32);
        pumpkin_world::clip::traverse_blocks(nudged_source, to, |pos| {
            world
                .get_block(pos)
                .has_tag(&tag::Block::MINECRAFT_OCCLUDES_VIBRATION_SIGNALS)
                .then_some(())
        })
        .is_some()
    })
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
                let Some(entries) = self.block_game_event_listeners.get(&chunk) else {
                    continue;
                };
                if !self.level.is_chunk_loaded(&chunk) {
                    continue;
                }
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
        let entity_listeners = self
            .has_game_event_listeners
            .load(std::sync::atomic::Ordering::Acquire);
        let block_listeners = self
            .block_game_event_listener_count
            .load(std::sync::atomic::Ordering::Acquire)
            != 0;
        if !entity_listeners && !block_listeners {
            return;
        }
        let radius = event.notification_radius();
        let center = BlockPos::floored_v(position);
        let (section_min, section_max) = notified_sections(center, radius);
        if block_listeners {
            self.post_block_game_event(event, position, context, center, section_min, section_max);
        }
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
