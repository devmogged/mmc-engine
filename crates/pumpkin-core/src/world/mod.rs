use crate::block::entities::{BlockEntity, block_entity_from_nbt};
use crossbeam::channel::Receiver;
use dashmap::DashMap;
use pumpkin_data::chunk::Biome;
use pumpkin_data::item::{BedrockItem, BedrockItemVersion};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::poi_type::PoiType;
use pumpkin_protocol::bedrock::client::item_registry::{CItemRegistry, ItemData};
use pumpkin_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use pumpkin_protocol::bedrock::client::{
    CBiomeDefinitionList, CJigsawStructureData, CVoxelShapes, block_actor_data::CBlockActorData,
};
use pumpkin_protocol::bedrock::network_item::NetworkItemDescriptor;
use pumpkin_protocol::codec::data_component::data_to_proto_sound;
use pumpkin_world::generation::generator::WorldGenerator;
use pumpkin_world::generation::proto_chunk::GenerationCache;
use pumpkin_world::poi::{PoiStorage, SectionPos};
use rayon::prelude::*;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, RwLock, Weak};
use std::{collections::HashMap, sync::atomic::Ordering};
use tracing::{debug, error, info, trace, warn};

#[cfg(test)]
thread_local! {
    pub(crate) static DISCARD_LEASH_CONTENTION: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const {
        std::cell::Cell::new(None)
    };
}

mod active_chunks;
mod block_checkpoint;
mod block_support;
pub mod brightness;
mod passenger_checkpoint;
pub use block_checkpoint::{BlockCellChange, BlockCellCheckpoint, BlockCellSnapshot};
pub use passenger_checkpoint::RootEntityCheckpoint;
pub mod chunker;
pub mod container_conversion;
mod entity_index;
pub(crate) use entity_index::EntityIndex;
pub mod cat_spawner;
pub mod entity_islands;
pub mod explosion;
pub mod game_event;
pub mod generation_cache;
pub mod loaded_volume;
pub mod loot;
pub mod map;
mod native_block_entity;
mod neighbor_updater;

/// Live and dormant chunk positions for a saved entity UUID.
pub type EntityUuidLocations = (Vec<Vector2<i32>>, Vec<Vector2<i32>>);

pub(crate) struct DimensionTransferTree {
    nodes: Vec<(Arc<dyn EntityBase>, Option<i32>)>,
    pub(crate) players: Vec<Arc<Player>>,
}

pub(crate) struct DimensionTransferArrival {
    pub(crate) players: Vec<Arc<Player>>,
    pub(crate) unwatched: Vec<Vector2<i32>>,
}
pub mod phantom_spawner;
pub mod poi_scan;
pub mod portal;
pub mod raid;
pub mod random_sequences;
pub mod sleep;
pub mod stopwatches;
pub mod time;
pub mod village_siege;
pub mod wandering_trader_spawner;

use crate::block::RandomTickArgs;
use crate::world::chunker::is_within_chebyshev_distance;
use crate::{block::BlockEvent, entity::item::ItemEntity};
use crate::{
    block::{
        registry::BlockRegistry,
        {OnNeighborUpdateArgs, OnScheduledTickArgs},
    },
    command::client_suggestions,
    entity::{
        Entity, EntityBase, RemovalReason,
        player::Player,
        r#type::{load_entity_from_nbt, load_static_entity_from_nbt, self_and_passengers},
    },
    error::PumpkinError,
    net::{ClientPlatform, bedrock::BedrockClient, java::JavaClient},
    plugin::{
        block::block_break::BlockBreakEvent,
        player::{
            player_change_world::PlayerChangeWorldEvent, player_join::PlayerJoinEvent,
            player_leave::PlayerLeaveEvent, player_respawn::PlayerRespawnEvent,
        },
    },
    server::Server,
};
use active_chunks::{ActiveChunkTracker, ActivePlayerArea};
use arc_swap::ArcSwap;
use border::Worldborder;
use bytes::BufMut;
pub use explosion::{
    BlockInteraction, DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator,
    ExplosionInteraction, SimpleExplosionDamageCalculator,
};
use pumpkin_config::BasicConfiguration;
use pumpkin_data::block_properties::{blocks_movement, is_air};
use pumpkin_data::block_rotation::{Mirror, Rotation};
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::MobCategory;
use pumpkin_data::fluid::FluidState;
use pumpkin_data::game_rules::{GameRule, GameRuleValue};
use pumpkin_data::noise_settings::NoiseSettings;
use pumpkin_data::{
    Block, BlockStateId,
    entity::{EntityStatus, EntityType},
    fluid::Fluid,
    item_stack::ItemStack,
    particle::Particle,
    sound::{Sound, SoundCategory},
    world::{RAW, WorldEvent},
};
use pumpkin_data::{BlockDirection, BlockState, HorizontalFacingExt, translation};
use pumpkin_inventory::crafting::recipe_provider::RecipeProvider;
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_inventory::{Clearable, Inventory};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::bedrock::client::set_actor_data::{CSetActorData, PropertySyncData};
use pumpkin_protocol::bedrock::client::start_game::{CStartGame, ServerTelemetryData};
use pumpkin_protocol::java::client::play::{
    CBlockUpdate, CDisguisedChatMessage, CExplosion, CRespawn, CSetBlockDestroyStage, CWorldEvent,
    PlayerSpawnData,
};
use pumpkin_protocol::java::client::play::{
    CPlayerSpawnPosition, CRecipeBookAdd, CRecipeBookSettings, CSystemChatMessage,
};
use pumpkin_protocol::java::client::play::{CSetEntityMetadata, Metadata};
use pumpkin_protocol::{
    BClientPacket, ClientPacket, IdOr, SoundEvent,
    bedrock::{
        client::{
            block_event::CBlockEvent as CBedrockBlockEvent,
            common::BuildPlatform,
            creative_content::{
                CCreativeContent, CreativeCategory, CreativeGroupInfoPayload,
                CreativeItemEntryPayload,
            },
            level_sound_event::CLevelSoundEvent,
            player_list::{CPlayerList, PlayerListEntry, Skin},
            remove_actor::CRemoveActor,
            start_game::{Experiments, GamePublishSetting, LevelSettings},
            update_attributes::{AttributeData, CUpdateAttributes},
        },
        server::{
            actor_event::{ActorEventID, SActorEvent},
            text::SText,
        },
    },
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    java::{
        self,
        client::play::{
            CBlockEntityData, CDamageEvent, CEntityStatus, CGameEvent, CLogin, CMultiBlockUpdate,
            CPlayerInfoUpdate, CRemoveEntities, CRemovePlayerInfo, CSetSelectedSlot, CSoundEffect,
            GameEvent, InitChat, PlayerAction, PlayerInfoFlags,
        },
        server::play::SChatMessage,
    },
};
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{
        CBlockEvent, CParticle, CRemoveMobEffect, CSetEquipment, CUpdateMobEffect,
    },
};
use pumpkin_util::resource_location::ResourceLocation;
use pumpkin_util::text::{TextComponent, color::NamedColor};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_util::{
    Difficulty,
    math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3},
};
use pumpkin_util::{
    math::{position::chunk_section_from_pos, vector2::Vector2},
    random::{RandomImpl, get_seed, legacy_rand::LegacyRand, xoroshiro128::Xoroshiro},
};
use pumpkin_world::world::{GetBlockError, WorldPortalExt};
use pumpkin_world::{
    CURRENT_BEDROCK_MC_VERSION, biome,
    chunk::{io::Dirtiable, palette::bedrock_water_state},
};
use pumpkin_world::{chunk::ChunkData, chunk_system::ChunkPos, world::BlockAccessor};
use pumpkin_world::{
    level::Level,
    tick::{TickPriority, order},
};
pub use pumpkin_world::{world::BlockFlags, world_info::LevelData};
use rand::seq::{IndexedRandom, SliceRandom};
use rand::{RngExt, rng};
use scoreboard::Scoreboard;
use time::LevelTime;

pub mod block_placer;
pub mod border;
pub mod bossbar;
pub mod custom_bossbar;
pub mod dragon_fight;
pub mod end_podium;
pub mod entity_tracker;
pub mod environment;
pub mod natural_spawner;
mod player_touch;
#[cfg(test)]
mod tnt_bench;
pub(crate) use player_touch::pickup_area;
pub mod scoreboard;
pub mod weather;

pub use environment::EnvironmentAttributes;
pub use pumpkin_data::environment_attribute::{Activity, MoonPhase};

use crate::plugin::api::events::{Cancellable, Payload};
use crate::world::natural_spawner::{SpawnState, spawn_for_chunk};
use crate::world::player_touch::{pickup_body, touch_entities};
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::effect::StatusEffect;
use pumpkin_world::chunk::ChunkHeightmapType::{self, MotionBlocking, WorldSurface};
use uuid::Uuid;
use weather::Weather;

const MAX_LIGHT_LEVEL: u8 = 15;
pub(crate) const POI_TYPE_TEST_INSTANCE: &str = "minecraft:test_instance";
const LIGHTNING_ROD_SEARCH_RADIUS: i32 = 128;
pub const MOON_BRIGHTNESS_PER_PHASE: [f32; 8] = [1.0, 0.75, 0.5, 0.25, 0.0, 0.25, 0.5, 0.75];

fn bedrock_chest_block_actor(state_id: BlockStateId, position: BlockPos) -> Option<NbtCompound> {
    crate::block::entities::chest_like_block_entity::build_chest_actor(position, state_id, None)
}

fn tick_entity(entity: &dyn EntityBase, server: &Server) {
    let base = entity.get_entity();
    let mutation = base.checkpoint_mutation();
    base.tick_count.fetch_add(1, Relaxed);
    // Vanilla `rideTick`: a rider starts its tick without motion.
    if base.has_vehicle() {
        base.velocity.store(Vector3::default());
    }
    entity.tick(entity, server);
    drop(mutation);
    // A journaled suction transfer needs an exclusive fence on the live cart.
    if base.entity_type.id == EntityType::HOPPER_MINECART.id
        && !base.is_removed()
        && let Some(cart) = entity
            .cast_any()
            .downcast_ref::<crate::entity::vehicle::minecart::AbstractMinecart>()
    {
        cart.tick_hopper_inventory();
    }
    crate::entity::private_container::tick(entity, server.tick_count.load(Relaxed));
