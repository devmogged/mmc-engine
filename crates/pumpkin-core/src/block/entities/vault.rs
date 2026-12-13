use super::BlockEntity;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use rustc_hash::FxHashSet;
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

#[derive(Default)]
pub struct VaultData {
    pub config: Option<NbtCompound>,
    pub server_data: Option<NbtCompound>,
    pub shared_data: Option<NbtCompound>,
    pub rewarded_players: FxHashSet<Uuid>,
}

type VaultDataSlot = OnceLock<Box<Mutex<VaultData>>>;

pub struct VaultBlockEntity {
    pub position: BlockPos,
    data: VaultDataSlot,
}

impl BlockEntity for VaultBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let config = nbt.get_compound("config").cloned();
        let server_data = nbt.get_compound("server_data").cloned();
        let shared_data = nbt.get_compound("shared_data").cloned();
        let data = OnceLock::new();
        if config.is_some() || server_data.is_some() || shared_data.is_some() {
            let _ = data.set(Box::new(Mutex::new(VaultData {
                config,
                server_data,
                shared_data,
                rewarded_players: FxHashSet::default(),
            })));
        }
        Self { position, data }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let Some(lock) = self.data.get() else {
            return;
        };
        if let Ok(data) = lock.lock() {
            if let Some(cfg) = data.config.as_ref() {
                nbt.put_compound("config", cfg.clone());
            }
            if let Some(server) = data.server_data.as_ref() {
                nbt.put_compound("server_data", server.clone());
            }
            if let Some(shared) = data.shared_data.as_ref() {
                nbt.put_compound("shared_data", shared.clone());
            }
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Some(lock) = self.data.get()
            && let Ok(data) = lock.try_lock()
            && let Some(ref shared) = data.shared_data
        {
            nbt.put_compound("shared_data", shared.clone());
        }
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl VaultBlockEntity {
    pub const ID: &'static str = "minecraft:vault";

    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            data: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn has_rewarded(&self, player_id: &Uuid) -> bool {
        self.data.get().is_some_and(|lock| {
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .rewarded_players
                .contains(player_id)
        })
    }

    #[must_use]
    pub fn custom_loot_table(&self) -> Option<String> {
        self.data.get().and_then(|lock| {
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .config
                .as_ref()
                .and_then(|cfg| cfg.get_string("loot_table").map(str::to_owned))
        })
    }

    pub fn mark_rewarded(&self, player_id: Uuid) {
        self.data
            .get_or_init(|| Box::new(Mutex::new(VaultData::default())))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rewarded_players
            .insert(player_id);
    }
}
