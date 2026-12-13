use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering};

use crate::{
    entity::{Entity, EntityBase, living::LivingEntity},
    net::{bedrock::BedrockClient, java::JavaClient},
    server::Server,
};
use pumpkin_data::damage::DamageType;
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::vector3::Vector3;

pub struct MarkerEntity {
    pub entity: Entity,
    pub data: OnceLock<Box<Mutex<NbtCompound>>>,
}

impl MarkerEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        entity.no_physics.store(true, Ordering::Relaxed);
        Arc::new(Self {
            entity,
            data: OnceLock::new(),
        })
    }
}

impl EntityBase for MarkerEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(data_lock) = self.data.get() {
            let data = data_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !data.is_empty() {
                nbt.put("data", NbtTag::Compound(data.clone()));
            }
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        if let Some(data) = nbt.get_compound("data") {
            if data.is_empty() {
                if let Some(data_lock) = self.data.get() {
                    *data_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = NbtCompound::new();
                }
                return;
            }
            *self
                .data
                .get_or_init(|| Box::new(Mutex::new(NbtCompound::new())))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = data.clone();
        }
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {}

    fn is_trivially_isolated(&self) -> bool {
        !self.entity.has_vehicle() && !self.entity.has_passengers()
    }

    fn try_sleep_schedule(
        &self,
        _world: &crate::world::World,
        _current_tick: u64,
    ) -> Option<crate::world::sleeping_entities::SleepSchedule> {
        self.is_trivially_isolated()
            .then_some(crate::world::sleeping_entities::SleepSchedule {
                wake_tick: u64::MAX,
                player_proximity: None,
                wake_on_block_change: false,
            })
    }

    fn catch_up_sleep(&self, current_tick: u64) {
        if let Some(elapsed) = self.entity.claim_sleep_elapsed(current_tick) {
            self.entity
                .tick_count
                .fetch_add(elapsed as i32, Ordering::Relaxed);
        }
    }

    fn init_data_tracker(&self) {}

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_pushable(&self) -> bool {
        false
    }

    fn is_pushed_by_fluids(&self) -> bool {
        false
    }

    fn can_hit(&self) -> bool {
        false
    }

    fn is_immune_to_explosion(&self) -> bool {
        true
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        false
    }

    fn send_java_spawn_packet(&self, _client: &JavaClient) {}

    fn send_bedrock_spawn_packet(&self, _client: &BedrockClient) {}
}
