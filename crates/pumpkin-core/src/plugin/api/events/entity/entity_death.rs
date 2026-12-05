use crate::entity::player::Player;
use pumpkin_data::damage::DamageType;
use pumpkin_macros::{Event, cancellable};
use pumpkin_util::text::TextComponent;
use std::sync::Arc;

/// An event that occurs when an entity dies.
#[derive(Event, Clone)]
pub struct EntityDeathEvent {
    /// The ID of the entity that died.
    pub entity_id: i32,

    /// The amount of experience dropped by the entity.
    pub dropped_exp: i32,
    /// Damage type of the lethal hit, when supplied by the damage pipeline.
    pub damage_type: Option<DamageType>,
    /// Direct entity (for example an arrow), and entity responsible for the hit.
    pub direct_entity_id: Option<i32>,
    pub causing_entity_id: Option<i32>,
}

impl EntityDeathEvent {
    #[must_use]
    pub const fn new(entity_id: i32, dropped_exp: i32) -> Self {
        Self {
            entity_id,
            dropped_exp,
            damage_type: None,
            direct_entity_id: None,
            causing_entity_id: None,
        }
    }
}

/// An event that occurs when a player dies.
#[cancellable]
#[derive(Event, Clone)]
pub struct PlayerDeathEvent {
    /// The player that died.
    pub player: Arc<Player>,

    /// The death message to be broadcasted.
    pub death_message: TextComponent,

    /// The amount of experience dropped by the player.
    pub dropped_exp: i32,

    /// Whether the player keeps their inventory upon death.
    pub keep_inventory: bool,
}

impl PlayerDeathEvent {
    #[must_use]
    pub const fn new(player: Arc<Player>, death_message: TextComponent, dropped_exp: i32) -> Self {
        Self {
            player,
            death_message,
            dropped_exp,
            keep_inventory: false,
            cancelled: false,
        }
    }
}
