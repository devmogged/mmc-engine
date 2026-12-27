use std::sync::Arc;

use pumpkin_data::damage::DamageType;
use pumpkin_macros::{Event, cancellable};

use crate::world::World;

/// An event that occurs when an entity takes damage.
#[cancellable]
#[derive(Event, Clone)]
pub struct EntityDamageEvent {
    pub world: Arc<World>,

    /// The ID of the entity taking damage.
    pub entity_id: i32,

    /// The amount of damage taken.
    pub damage: f32,

    /// The damage type.
    pub damage_type: DamageType,

    /// The entity responsible for the damage (for example, a projectile's owner).
    pub causing_entity_id: Option<i32>,

    /// The entity directly dealing the damage (for example, a projectile).
    pub direct_entity_id: Option<i32>,
    /// The zero-based multipart region selected for this hit, if any.
    pub hit_region: Option<usize>,
}

impl EntityDamageEvent {
    #[must_use]
    pub const fn new(
        world: Arc<World>,
        entity_id: i32,
        damage_type: DamageType,
        damage_amount: f32,
    ) -> Self {
        Self {
            world,
            entity_id,
            damage: damage_amount,
            damage_type,
            causing_entity_id: None,
            direct_entity_id: None,
            hit_region: None,
            cancelled: false,
        }
    }

    #[must_use]
    pub const fn with_source(mut self, causing: Option<i32>, direct: Option<i32>) -> Self {
        self.causing_entity_id = causing;
        self.direct_entity_id = direct;
        self
    }

    #[must_use]
    pub const fn with_hit_region(mut self, hit_region: Option<usize>) -> Self {
        self.hit_region = hit_region;
        self
    }
}
