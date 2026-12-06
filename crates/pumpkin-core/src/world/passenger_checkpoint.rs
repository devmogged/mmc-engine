use super::{
    DURABLE_ENTITY_MARKER, DurableEntityTicket, World, entity_record_chunk,
    is_durable_controlled_projectile, replace_root_record,
};
use crate::entity::r#type::load_entity_from_nbt;
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
use pumpkin_world::chunk::io::Dirtiable;
use pumpkin_world::level::SyncEntityChunk;
use std::sync::{Arc, atomic::Ordering};
use tokio::sync::MutexGuard;
use uuid::Uuid;

impl World {
    /// Read the complete active checkpoint or dormant recovery chunk without
    /// changing its lifecycle. The gate is held across every compare and write.
    pub async fn passenger_checkpoint_records(
        &self,
        gate: &MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        active: bool,
    ) -> Result<Vec<NbtCompound>, String> {
        let chunk = self.passenger_checkpoint_chunk(gate, pos, active).await?;
        let data = chunk.data.lock().map_err(|error| error.to_string())?;
        Ok(data.clone())
    }

    /// Compare and replace one entity chunk, retaining every unrelated record.
    /// Only the scoped dismount adapter may supply mount-tree replacements.
    pub async fn replace_passenger_checkpoint_records(
        &self,
        gate: &MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        active: bool,
        ids: [Uuid; 2],
        before: &[NbtCompound],
        after: Vec<NbtCompound>,
    ) -> Result<(), String> {
        let chunk = self.passenger_checkpoint_chunk(gate, pos, active).await?;
        let changed = before != after;
        {
            let mut data = chunk.data.lock().map_err(|error| error.to_string())?;
            if data.as_slice() != before {
                return Err("stale passenger checkpoint chunk".into());
            }
            if changed {
                *data = after;
                chunk.mark_dirty(true);
            }
        }
        if changed {
            self.level
                .write_entity_chunk_durable(gate, pos, chunk.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        let data = chunk.data.lock().map_err(|error| error.to_string())?;
        let cached = self
            .level
            .get_entity_chunk_sync(&pos)
            .ok_or("missing entity chunk")?;
        let live = cached.live.load(Ordering::Acquire);
        if !live || cached.is_dirty() {
            // Keep unrelated roots of a pending snapshot separate from the saved image.
            let mut snapshot = cached.data.lock().map_err(|error| error.to_string())?;
            reconcile_roots(&mut snapshot, &ids, data.iter());
            if live {
                self.level
                    .replace_active_entity_snapshot_uuids(pos, &snapshot);
            } else {
                self.level.replace_dormant_entity_uuids(pos, &snapshot);
            }
        }
        Ok(())
    }

    async fn passenger_checkpoint_chunk(
        &self,
        gate: &MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        active: bool,
    ) -> Result<SyncEntityChunk, String> {
        if active {
            return self
                .level
                .active_passenger_checkpoint_chunk(gate, pos)
                .await;
        }
        // Pin the canonical cache before reading so an in-flight load cannot
        // publish a stale dormant row behind this transaction's reconciliation.
        self.level
            .get_entity_checkpoint_chunk(pos, true)
            .await
            .map_err(|error| error.to_string())?;
        self.level.saved_entity_checkpoint_chunk(gate, pos).await
    }
}

/// A pinned canonical chunk and its detached saved image. The lifecycle gate
/// excludes activation, eviction and ordinary save admission while this is held.
pub struct RootEntityCheckpoint<'a, 'g> {
    world: &'a World,
    gate: &'g MutexGuard<'a, ()>,
    pos: Vector2<i32>,
    id: Uuid,
    cached: SyncEntityChunk,
    saved: SyncEntityChunk,
}

impl World {
    pub async fn root_entity_checkpoint<'a, 'g>(
        &'a self,
        gate: &'g MutexGuard<'a, ()>,
        pos: Vector2<i32>,
        id: Uuid,
    ) -> Result<RootEntityCheckpoint<'a, 'g>, String> {
        self.level.drain_entity_checkpoint_writes(gate).await?;
        let cached = self
            .level
            .get_entity_checkpoint_chunk(pos, true)
            .await
            .map_err(|error| error.to_string())?;
        let saved = self.level.saved_entity_checkpoint_chunk(gate, pos).await?;
        Ok(RootEntityCheckpoint {
            world: self,
            gate,
            pos,
            id,
            cached,
            saved,
        })
    }

    /// Persist a fenced item, interaction or controlled projectile record
    /// and acknowledge its transaction before it can enter the live entity set.
    pub async fn publish_durable_entity(
        self: &Arc<Self>,
        record: &NbtCompound,
        acknowledge: impl FnOnce() -> bool + Send,
    ) -> bool {
        let Some(id) = record.get_uuid("UUID") else {
            return false;
        };
        if record.get_bool(DURABLE_ENTITY_MARKER) != Some(true)
            || !(matches!(
                record.get_string("id"),
                Some("minecraft:item" | "minecraft:interaction")
            ) || is_durable_controlled_projectile(record))
        {
            return false;
        }
        let Some(entity) = load_entity_from_nbt(record, Vector3::default(), self) else {
            return false;
        };
        let pos = entity.get_entity().chunk_pos.load();
        let gate = self.level.lock_entity_checkpoint().await;
        let _ticket = DurableEntityTicket::new(&self.level, pos);
        if self.get_entity_by_uuid(id).is_some() {
            return false;
        }
        let Ok(mut checkpoint) = self.root_entity_checkpoint(&gate, pos, id).await else {
            return false;
        };
        let (Ok(saved), Ok(cached)) = (
            checkpoint.record(),
            checkpoint.find_root(&checkpoint.cached),
        ) else {
            return false;
        };
        if saved.as_ref().is_some_and(|saved| saved != record)
            || cached.as_ref().is_some_and(|cached| cached != record)
        {
            return false;
        }
        // Leave the marker in the cache on write or acknowledgement failure.
        // Activation and ordinary saves must continue to fence that UUID.
        if checkpoint
            .replace(saved.as_ref(), Some(record))
            .await
            .is_err()
            || !acknowledge()
        {
            return false;
        }
        if checkpoint.is_active() {
            entity.init_data_tracker();
            if !self.add_entity_silent(entity) || checkpoint.reconcile_cache(None).is_err() {
                return false;
            }
        }
        true
    }
}

impl RootEntityCheckpoint<'_, '_> {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.cached.live.load(Ordering::Acquire)
    }

    fn validate_root(&self, record: &NbtCompound) -> Result<(), String> {
        if record.get_uuid("UUID") != Some(self.id)
            || entity_record_chunk(record) != Some(self.pos)
            || record.get_string("id").is_none_or(str::is_empty)
            || record
                .get("Passengers")
                .is_some_and(|tag| !matches!(tag, NbtTag::List(list) if list.is_empty()))
        {
            return Err("invalid checkpoint root".into());
        }
        Ok(())
    }

    fn find_root(&self, chunk: &SyncEntityChunk) -> Result<Option<NbtCompound>, String> {
        let data = chunk.data.lock().map_err(|error| error.to_string())?;
        let mut matching = data
            .iter()
            .filter(|record| record.get_uuid("UUID") == Some(self.id));
        let record = matching.next();
        if matching.next().is_some() {
            return Err("duplicate checkpoint root".into());
        }
        if let Some(record) = record {
            self.validate_root(record)?;
        }
        Ok(record.cloned())
    }

    pub fn record(&self) -> Result<Option<NbtCompound>, String> {
        self.find_root(&self.saved)
    }

    /// Compare the saved root and write its replacement in the same saved
    /// image. Keep unrelated cache records and their pending dirty bit intact.
    /// If the write fails, discard this checkpoint and reopen under the gate.
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "serialize edits to this saved image"
    )]
    pub async fn replace(
        &mut self,
        before: Option<&NbtCompound>,
        after: Option<&NbtCompound>,
    ) -> Result<(), String> {
        for record in before.into_iter().chain(after) {
            self.validate_root(record)?;
        }
        if let (Some(before), Some(after)) = (before, after)
            && before.get_string("id") != after.get_string("id")
        {
            return Err("changed checkpoint root type".into());
        }
        let replacement = {
            let mut data = self.saved.data.lock().map_err(|error| error.to_string())?;
            replace_root_record(&mut data, self.id, before, after)
        };
        replacement?;
        self.reconcile_cache(after)?;
        if before != after {
            self.world
                .level
                .write_entity_chunk_durable(self.gate, self.pos, self.saved.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn reconcile_cache(&self, after: Option<&NbtCompound>) -> Result<(), String> {
        let mut records = self.cached.data.lock().map_err(|error| error.to_string())?;
        reconcile_roots(&mut records, &[self.id], after);
        if self.is_active() {
            self.world
                .level
                .replace_active_entity_snapshot_uuids(self.pos, &records);
            let pending: Vec<_> = records
                .iter()
                .filter(|record| record.get_bool(DURABLE_ENTITY_MARKER) == Some(true))
                .cloned()
                .collect();
            self.world
                .level
                .replace_dormant_entity_uuids(self.pos, &pending);
        } else {
            self.world
                .level
                .replace_dormant_entity_uuids(self.pos, &records);
        }
        Ok(())
    }
}

fn reconcile_roots<'a>(
    cached: &mut Vec<NbtCompound>,
    ids: &[Uuid],
    saved: impl IntoIterator<Item = &'a NbtCompound>,
) {
    let participant =
        |record: &NbtCompound| record.get_uuid("UUID").is_some_and(|id| ids.contains(&id));
    cached.retain(|record| !participant(record));
    cached.extend(
        saved
            .into_iter()
            .filter(|record| participant(record))
            .cloned(),
    );
}
