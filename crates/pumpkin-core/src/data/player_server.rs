use crate::{
    entity::{NBTStorage, player::Player},
    server::Server,
};
use crossbeam::atomic::AtomicCell;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::native_menu::MenuSave;
use pumpkin_inventory::screen_handler::ScreenHandler;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_world::data::player_data::{PlayerDataError, PlayerDataStorage};
use std::sync::{Arc, OnceLock, PoisonError};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tracing::{debug, error};

type RecoveryHook = fn(
    &ServerPlayerData,
    &std::path::Path,
    &uuid::Uuid,
    Option<NbtCompound>,
) -> Result<Option<NbtCompound>, PlayerDataError>;
static RECOVERY: OnceLock<RecoveryHook> = OnceLock::new();

pub fn install_menu_recovery(hook: RecoveryHook) -> bool {
    RECOVERY.set(hook).is_ok()
}

/// One native food effect record, saved with the player's effect state.
pub const PENDING_FOOD_EFFECTS: &str = "moddedmc:pending_food_effects";

/// Helper for managing player data in the server context.
///
/// This struct provides server-wide access to the `PlayerDataStorage` and
/// convenience methods for player handling.
pub struct ServerPlayerData {
    storage: Arc<PlayerDataStorage>,
    save_interval: Duration,
    last_save: AtomicCell<Instant>,
}

impl ServerPlayerData {
    /// Enumerate the persisted UUIDs; a failed directory read is not evidence
    /// of absence. Live inventories must supersede these saved snapshots.
    pub fn persisted_player_ids(&self) -> Result<Vec<uuid::Uuid>, PlayerDataError> {
        if !self.storage.is_save_enabled() {
            return Err(PlayerDataError::Nbt("player saving disabled".into()));
        }
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(self.storage.get_data_path())? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("dat") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| uuid::Uuid::parse_str(name).ok())
                .ok_or_else(|| PlayerDataError::Nbt("invalid player data identity".into()))?;
            ids.push(id);
        }
        ids.sort_unstable();
        Ok(ids)
    }
    pub fn save_root(&self) -> Option<&std::path::Path> {
        self.storage.get_data_path().parent()?.parent()
    }

    /// Read the persisted snapshot without invoking login recovery. The caller
    /// must exclude concurrent player mutation when using this for a journal.
    pub fn load_persisted_data(
        &self,
        uuid: &uuid::Uuid,
    ) -> Result<Option<NbtCompound>, PlayerDataError> {
        if !self.storage.is_save_enabled() {
            return Err(PlayerDataError::Nbt("player saving disabled".into()));
        }
        let (found, data) = self.storage.load_player_data(uuid)?;
        Ok(found.then_some(data))
    }

    fn snapshot(&self, player: &Player, cursor: &ItemStack) -> (u64, NbtCompound) {
        let order = self.storage.reserve_snapshot();
        let mut nbt = NbtCompound::new();
        let pending = player
            .pending_food_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        player.write_nbt(&mut nbt);
        if let Some(stack) = pending.as_ref().and_then(ItemStack::to_nbt) {
            nbt.put_compound(PENDING_FOOD_EFFECTS, stack);
        }
        drop(pending);
        player
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_nbt(&mut nbt);
        let (revision, proof) = player.menu_checkpoint.load();
        if revision > 0 {
            nbt.put_long("moddedmc:menu_checkpoint", revision);
            nbt.put(
                "moddedmc:menu_checkpoint_proof",
                NbtTag::ByteArray(proof.map(|byte| byte as i8).to_vec().into()),
            );
        }
        if let Some(cursor) = cursor.to_nbt() {
            nbt.put_compound("moddedmc:menu_cursor", cursor);
        }
        (order, nbt)
    }

    fn ordinary_snapshot(&self, player: &Player) -> (u64, NbtCompound) {
        let _transition = player
            .menu_cursor_transition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
        let _gate = player
            .menu_save_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cursor = screen
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.snapshot(player, &cursor)
    }

    pub fn prepare_menu_save<'a>(
        &self,
        player: &'a Player,
        cursor: &ItemStack,
    ) -> Option<MenuSave<'a>> {
        if !self.storage.is_save_enabled() || !player.client.should_persist_player_data() {
            return None;
        }
        let gate = player
            .menu_save_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (before_order, nbt) = self.snapshot(player, cursor);
        let order = self.storage.reserve_snapshot();
        Some(MenuSave::new(
            before_order,
            order,
            nbt,
            player.menu_checkpoint.load(),
            gate,
        ))
    }

    /// Keep the current cursor and save lineage stable during an external
    /// inventory transaction. Call before acquiring any inventory or entity
    /// participant locks; the operation must compare the complete inventory
    /// against the snapshot again under its own inventory locks.
    pub fn with_transfer_save<T>(
        &self,
        player: &Player,
        operation: impl FnOnce(&MenuSave<'_>) -> Option<T>,
    ) -> Option<T> {
        self.with_transfer_cursor(player, |save, _, _| operation(save))
    }

    /// As `with_transfer_save`, additionally permit publishing the journaled
    /// cursor under its existing lock. Synchronize only after publication.
    pub fn with_transfer_cursor<T>(
        &self,
        player: &Player,
        operation: impl FnOnce(
            &MenuSave<'_>,
            &mut ItemStack,
            &pumpkin_inventory::player::player_inventory::SelectionGuard<'_>,
        ) -> Option<T>,
    ) -> Option<T> {
        if !self.storage.is_save_enabled() || !player.client.should_persist_player_data() {
            return None;
        }
        let _transition = player.menu_cursor_transition.try_lock().ok()?;
        let screen = player.current_screen_handler.try_lock().ok()?.clone();
        let mut screen = screen.try_lock().ok()?;
        let gate = player.menu_save_lock.try_lock().ok()?;
        let cursor_lock = screen.get_behaviour().cursor_stack.clone();
        let mut cursor = cursor_lock.try_lock().ok()?;
        let selection = player.inventory().try_selection_gate()?;
        let (before_order, nbt) = self.snapshot(player, &cursor);
        let save = MenuSave::new(
            before_order,
            self.storage.reserve_snapshot(),
            nbt,
            player.menu_checkpoint.load(),
            gate,
        );
        let before_cursor = cursor.clone();
        let result = operation(&save, &mut cursor, &selection);
        let cursor_changed =
            !(before_cursor.are_equal(&cursor) || before_cursor.is_empty() && cursor.is_empty());
        drop(cursor);
        if result.is_some() && cursor_changed {
            screen.send_content_updates();
        }
        result
    }

    pub fn save_menu_snapshot(
        &self,
        uuid: &uuid::Uuid,
        order: Option<u64>,
        nbt: NbtCompound,
    ) -> Result<NbtCompound, PlayerDataError> {
        if !self.storage.is_save_enabled() {
            return Err(PlayerDataError::Nbt("player saving disabled".into()));
        }
        self.storage.save_checkpoint_snapshot(
            uuid,
            order.unwrap_or_else(|| self.storage.reserve_snapshot()),
            nbt,
        )?;
        let (found, saved) = self.storage.load_player_data(uuid)?;
        if !found {
            return Err(PlayerDataError::Nbt(
                "missing checkpoint player file".into(),
            ));
        }
        Ok(saved)
    }

    pub fn save_menu_preimage(
        &self,
        uuid: &uuid::Uuid,
        order: u64,
        nbt: NbtCompound,
    ) -> Result<NbtCompound, PlayerDataError> {
        self.storage.save_preimage_snapshot(uuid, order, nbt)?;
        let (found, saved) = self.storage.load_player_data(uuid)?;
        if !found {
            return Err(PlayerDataError::Nbt("missing preimage player file".into()));
        }
        Ok(saved)
    }

    /// Creates a new `ServerPlayerData` with specified configuration.
    pub fn new(data_path: impl Into<PathBuf>, save_interval: Duration, enabled: bool) -> Self {
        Self {
            storage: Arc::new(PlayerDataStorage::new(data_path, enabled)),
            save_interval,
            last_save: AtomicCell::new(Instant::now()),
        }
    }

    /// Handles a player leaving the server.
    ///
    /// This function saves player data when they disconnect.
    ///
    /// # Arguments
    ///
    /// * `player` - The player who left.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn handle_player_leave(&self, player: &Arc<Player>) -> Result<(), PlayerDataError> {
        if !self.storage.is_save_enabled() || !player.client.should_persist_player_data() {
            player
                .player_screen_handler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .on_closed(player.as_ref());
            player.on_handled_screen_closed();
            return Ok(());
        }
        let base: Arc<std::sync::Mutex<dyn ScreenHandler>> = player.player_screen_handler.clone();
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if !Arc::ptr_eq(&base, &current) {
            player.on_handled_screen_closed();
        }
        player
            .player_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .close_for_disconnect(player.as_ref());

        self.extract_data_and_save_player(player)
    }

    /// Performs periodic maintenance tasks.
    ///
    /// This function is called synchronously on the server tick loop to check
    /// if it is time to save player data.
    pub fn tick(&self, server: &Server) {
        let now = Instant::now();

        // Only save players periodically based on save_interval
        let last_save = self.last_save.load();
        let should_save = now.duration_since(last_save) >= self.save_interval;

        if should_save && self.storage.is_save_enabled() {
            self.last_save.store(now);
            // Snapshot all online players periodically across all worlds
            let mut snapshots = Vec::new();
            for world in server.worlds.load().iter() {
                for player in world.players.load().iter() {
                    if !player.client.should_persist_player_data() {
                        continue;
                    }
                    let (revision, nbt) = self.ordinary_snapshot(player);
                    snapshots.push((player.gameprofile.id, revision, nbt));
                }
            }

            if snapshots.is_empty() {
                return;
            }

            let storage = self.storage.clone();
            // The tick runs on a simulation thread with no Tokio context, so use the
            // server's runtime handle instead of `tokio::task::spawn_blocking`.
            server.runtime.spawn_blocking(move || {
                for (uuid, revision, nbt) in snapshots {
                    if let Err(e) = storage.save_player_snapshot(&uuid, revision, nbt) {
                        error!("Failed to save player data for {uuid}: {e}");
                    }
                }
                debug!("Periodic player data save completed");
            });
        }
    }

    /// Saves all players' data immediately.
    ///
    /// This function immediately saves all online players' data to disk.
    /// Useful for server shutdown or backup operations.
    pub fn save_all_players(&self, server: &Server) -> Result<(), PlayerDataError> {
        let mut total_players = 0;

        // Save players from all worlds
        for world in server.worlds.load().iter() {
            for player in world
                .players
                .load()
                .iter()
                .filter(|player| player.client.should_persist_player_data())
            {
                self.extract_data_and_save_player(player)?;
                total_players += 1;
            }
        }

        debug!("Saved data for {total_players} online players");
        Ok(())
    }

    /// Loads player data and applies it to a player.
    ///
    /// This function loads a player's data and applies it to their Player instance.
    /// For new players, it creates default data without errors.
    ///
    /// # Arguments
    ///
    /// * `player` - The player to load data for and apply to.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn load_data(&self, uuid: &uuid::Uuid) -> Result<Option<NbtCompound>, PlayerDataError> {
        if let Some(recover) = RECOVERY.get() {
            let (found, data) = self.storage.load_player_data(uuid)?;
            let root = self
                .save_root()
                .ok_or_else(|| PlayerDataError::Nbt("missing save root".into()))?;
            return recover(self, root, uuid, found.then_some(data));
        }
        let result = self.storage.load_player_data(uuid);

        match result {
            Ok((should_load, data)) => {
                if !should_load {
                    // No data to load, continue with default data
                    return Ok(None);
                }
                Ok(Some(data))
            }
            Err(e) => {
                if self.storage.is_save_enabled() {
                    // Only log as error if player data saving is enabled
                    error!("Error loading player data for {uuid}: {e}");
                } else {
                    // Otherwise just log as info since it's expected
                    debug!("Not loading player data for {uuid} (saving disabled)");
                }
                // Continue with default data even if there's an error
                Ok(None)
            }
        }
    }

    /// Extracts and saves data from a player.
    ///
    /// This function extracts NBT data from a player and saves it to disk.
    ///
    /// # Arguments
    ///
    /// * `player` - The player to extract and save data for.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn extract_data_and_save_player(&self, player: &Player) -> Result<(), PlayerDataError> {
        if !self.storage.is_save_enabled() || !player.client.should_persist_player_data() {
            return Ok(());
        }

        let uuid = player.gameprofile.id;
        let (revision, nbt) = self.ordinary_snapshot(player);

        self.storage.save_player_snapshot(&uuid, revision, nbt)
    }
}

#[cfg(test)]
mod test {
    use crate::data::player_server::ServerPlayerData;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_world::data::player_data::PlayerDataStorage;
    use std::time::Duration;
    use std::time::Instant;
    use tempfile::tempdir;
    use uuid::Uuid;

    #[tokio::test]
    async fn player_data_storage_new() {
        // Create a temporary directory for testing
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path.clone(), true);

        assert_eq!(storage.get_data_path().as_path(), path.as_path());
        // Note: save_enabled might be configured differently in your actual code
    }

    #[tokio::test]
    async fn player_data_storage_get_player_data_path() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path.clone(), true);

        let uuid = Uuid::new_v4();
        let expected_path = path.join(format!("{uuid}.dat"));

        assert_eq!(storage.get_player_data_path(&uuid), expected_path);
    }

    #[tokio::test]
    async fn player_data_storage_save_and_load() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path, true); // Ensure saving is enabled for this test

        let uuid = Uuid::new_v4();

        // Create test data
        let mut nbt = NbtCompound::new();
        nbt.put_string("TestKey", "TestValue".to_string());
        nbt.put_int("TestInt", 42);

        // Save the data
        storage.save_player_data(&uuid, nbt).unwrap();

        // Load the data
        let (load_success, loaded_nbt) = storage.load_player_data(&uuid).unwrap();

        assert!(load_success);
        assert_eq!(loaded_nbt.get_string("TestKey").unwrap(), "TestValue");
        assert_eq!(loaded_nbt.get_int("TestInt").unwrap(), 42);
    }

    #[tokio::test]
    async fn player_data_storage_load_nonexistent() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path, true); // Ensure saving is enabled for this test

        let uuid = Uuid::new_v4();

        // Try to load non-existent data
        let (load_success, empty_nbt) = storage.load_player_data(&uuid).unwrap();

        assert!(!load_success);
        assert_eq!(empty_nbt.child_tags.len(), 0);
    }

    #[tokio::test]
    async fn player_data_storage_disabled() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path, false);

        let uuid = Uuid::new_v4();
        let mut nbt = NbtCompound::new();
        nbt.put_string("TestKey", "TestValue".to_string());

        // Save should succeed but do nothing
        let save_result = storage.save_player_data(&uuid, nbt);
        assert!(save_result.is_ok());

        // Load should return empty data
        let (load_success, empty_nbt) = storage.load_player_data(&uuid).unwrap();
        assert!(!load_success);
        assert_eq!(empty_nbt.child_tags.len(), 0);
    }

    #[tokio::test]
    async fn server_player_data_new() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();
        let save_interval = Duration::from_mins(5);

        let player_data = ServerPlayerData::new(path, save_interval, true);

        assert_eq!(player_data.save_interval, save_interval);
        assert!(
            Instant::now().duration_since(player_data.last_save.load()) < Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn player_data_file_structure() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let uuid = Uuid::new_v4();
        let storage = PlayerDataStorage::new(path, true);

        // Create and save player data
        let mut nbt = NbtCompound::new();
        nbt.put_string("name", "TestPlayer".to_string());
        nbt.put_int("level", 42);
        storage.save_player_data(&uuid, nbt).unwrap();

        // Verify the file exists
        let player_data_path = storage.get_player_data_path(&uuid);
        assert!(player_data_path.exists());

        // Load it again and verify content
        let (success, loaded_data) = storage.load_player_data(&uuid).unwrap();
        assert!(success);
        assert_eq!(loaded_data.get_string("name").unwrap(), "TestPlayer");
        assert_eq!(loaded_data.get_int("level").unwrap(), 42);
    }
}
