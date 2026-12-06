use super::{World, entity_record_chunk, replace_root_record};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_world::chunk::io::Dirtiable;
use pumpkin_world::level::SyncEntityChunk;
use std::sync::atomic::Ordering;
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
        self.world
            .index_durable_snapshot(self.pos, &records, self.is_active());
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
