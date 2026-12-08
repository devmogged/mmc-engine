use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
use pumpkin_world::{SavedEntityUuidLocation, chunk::io::Dirtiable, level::SyncEntityChunk};
use std::sync::atomic::Ordering;
use tokio::sync::MutexGuard;
use uuid::Uuid;

use super::{World, entity_record_chunk, replace_root_record};
use crate::entity::EntityBase;

/// The two fenced entity records participating in a cross-world arrival.
pub struct EntityTreeArrival<'a, 'g> {
    pub source: EntityTreeSlot<'a, 'g>,
    pub destination: EntityTreeSlot<'a, 'g>,
    pub after: NbtCompound,
}

impl<'a, 'g> EntityTreeArrival<'a, 'g> {
    pub(super) fn prepare(
        source: &'a World,
        destination: &'a World,
        source_gate: &'g MutexGuard<'a, ()>,
        destination_gate: &'g MutexGuard<'a, ()>,
        root: &dyn EntityBase,
        position: Vector3<f64>,
        rotation: (f32, f32),
    ) -> Option<Self> {
        let base = root.get_entity();
        let mut before = NbtCompound::new();
        root.write_nbt(&mut before);
        Some(Self {
            source: EntityTreeSlot {
                world: source,
                gate: source_gate,
                pos: base.chunk_pos.load(),
                id: base.entity_uuid,
                saved: None,
            },
            destination: EntityTreeSlot {
                world: destination,
                gate: destination_gate,
                pos: Vector2::new(
                    (position.x.floor() as i32) >> 4,
                    (position.z.floor() as i32) >> 4,
                ),
                id: base.entity_uuid,
                saved: None,
            },
            after: projected_arrival(&before, position, rotation)?,
        })
    }
}

pub type EntityTreeSettlement =
    Box<dyn FnOnce(&dyn EntityBase, EntityTreeArrival<'_, '_>) -> bool + Send>;

pub struct EntityTreeSlot<'a, 'g> {
    pub world: &'a World,
    pub gate: &'g MutexGuard<'a, ()>,
    pub pos: Vector2<i32>,
    pub id: Uuid,
    pub(super) saved: Option<SyncEntityChunk>,
}

impl EntityTreeSlot<'_, '_> {
    /// Use the previous durable source record if the root has moved since its last save.
    pub async fn persisted_source(&self) -> Result<Self, String> {
        let level = &self.world.level;
        level.drain_entity_checkpoint_writes(self.gate).await?;
        let (pos, saved) = match level.unique_saved_entity_uuid_location(self.gate, self.id) {
            SavedEntityUuidLocation::Absent => {
                self.world
                    .flush_entity_checkpoint(self.gate, self.pos)
                    .await?;
                (self.pos, None)
            }
            SavedEntityUuidLocation::Unique(pos) => (
                pos,
                Some(level.saved_entity_checkpoint_chunk(self.gate, pos).await?),
            ),
            SavedEntityUuidLocation::Unproven => {
                return Err("ambiguous saved source entity tree".into());
            }
        };
        Ok(Self {
            world: self.world,
            gate: self.gate,
            pos,
            id: self.id,
            saved,
        })
    }

    pub fn read(&self) -> Result<Option<NbtCompound>, String> {
        if let Some(chunk) = &self.saved {
            let records = chunk
                .data
                .lock()
                .map_err(|_| "poisoned saved entity chunk".to_owned())?;
            let mut roots = records
                .iter()
                .filter(|record| record.get_uuid("UUID") == Some(self.id));
            let Some(root) = roots.next() else {
                return Ok(None);
            };
            if roots.next().is_some() || entity_record_chunk(root) != Some(self.pos) {
                return Err("ambiguous saved entity tree".into());
            }
            return Ok(Some(root.clone()));
        }
        self.world
            .checkpointed_root_record(self.gate, self.pos, self.id)
    }

    pub async fn replace(
        &self,
        before: Option<&NbtCompound>,
        after: Option<&NbtCompound>,
    ) -> Result<(), String> {
        if self.read()?.as_ref() != before
            || after.is_some_and(|record| {
                record.get_uuid("UUID") != Some(self.id)
                    || entity_record_chunk(record) != Some(self.pos)
            })
        {
            return Err("stale entity tree checkpoint".into());
        }
        let chunk = self
            .saved
            .clone()
            .or_else(|| self.world.level.get_entity_chunk_sync(&self.pos))
            .ok_or_else(|| "missing entity tree checkpoint chunk".to_owned())?;
        let replacement = {
            let mut records = chunk
                .data
                .lock()
                .map_err(|_| "poisoned entity chunk".to_owned())?;
            replace_root_record(&mut records, self.id, before, after)
        };
        replacement?;
        chunk.mark_dirty(true);
        self.world
            .level
            .write_entity_chunk_durable(self.gate, self.pos, chunk.clone())
            .await
            .map_err(|error| error.to_string())?;
        if self.saved.is_some() && after.is_none() {
            let cached = self.world.level.get_entity_chunk_sync(&self.pos);
            if let Some(cached) = cached.as_ref() {
                cached
                    .data
                    .lock()
                    .map_err(|_| "poisoned cached entity chunk".to_owned())?
                    .retain(|record| record.get_uuid("UUID") != Some(self.id));
            }
            if cached.is_none_or(|cached| !cached.live.load(Ordering::Acquire)) {
                let records = chunk
                    .data
                    .lock()
                    .map_err(|_| "poisoned saved entity chunk".to_owned())?;
                self.world
                    .level
                    .replace_dormant_entity_uuids(self.pos, &records);
            }
        }
        Ok(())
    }
}

pub(super) fn projected_arrival(
    record: &NbtCompound,
    position: Vector3<f64>,
    rotation: (f32, f32),
) -> Option<NbtCompound> {
    let root_y = record.get_list("Pos")?.get(1)?.extract_double()?;
    let root_yaw = record.get_list("Rotation")?.first()?.extract_float()?;
    let mut arrival = record.clone();
    project(
        &mut arrival,
        position,
        root_y,
        rotation.0 - root_yaw,
        Some(rotation),
    )?;
    Some(arrival)
}

fn project(
    record: &mut NbtCompound,
    position: Vector3<f64>,
    root_y: f64,
    delta_yaw: f32,
    rotation: Option<(f32, f32)>,
) -> Option<()> {
    let y = record.get_list("Pos")?.get(1)?.extract_double()?;
    let angles = record.get_list("Rotation")?;
    let (yaw, pitch) = match rotation {
        Some(rotation) => rotation,
        None => (
            angles.first()?.extract_float()? + delta_yaw,
            angles.get(1)?.extract_float()?,
        ),
    };
    // Entity NBT uses the vehicle's horizontal position for riders. The first
    // ride tick restores the seat offset and any rider-specific rotation policy.
    record.put_list(
        "Pos",
        vec![
            position.x.into(),
            (position.y + y - root_y).into(),
            position.z.into(),
        ],
    );
    record.put_list(
        "Rotation",
        vec![yaw.into(), pitch.clamp(-90.0, 90.0).into()],
    );
    record.put_int(
        "PortalCooldown",
        crate::entity::NON_PLAYER_PORTAL_COOLDOWN.cast_signed(),
    );
    if let Some(NbtTag::List(passengers)) = record.child_tags.get_mut("Passengers") {
        for passenger in passengers {
            let NbtTag::Compound(passenger) = passenger else {
                return None;
            };
            project(passenger, position, root_y, delta_yaw, None)?;
        }
    }
    Some(())
}
