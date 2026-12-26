//! Guarded metadata and sign updates on the live block entity. The pending
//! chunk record and live entity map use the same lock order as entity CAS.
use super::{World, block_entity_nbt};
use crate::block::entities::{
    BlockEntity, mob_spawner::MobSpawnerBlockEntity, sign::SignEntityRef,
};
use pumpkin_data::entity::EntityType;
use pumpkin_data::{BlockStateId, block_properties::BLOCK_ENTITY_TYPES};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::chunk::io::Dirtiable;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

static NEXT_IDENTITY: AtomicU64 = AtomicU64::new(1);

pub(super) struct LiveIdentity {
    entity: Weak<dyn BlockEntity>,
    id: u64,
}

impl World {
    pub(super) fn clear_block_entity_metadata(&self, pos: &BlockPos) {
        self.native_block_entity_identities.remove(pos);
        self.custom_block_entity_data.remove(pos);
    }

    pub(super) fn copy_block_entity_metadata(&self, pos: &BlockPos, saved: &mut NbtCompound) {
        saved.child_tags.remove("PumpkinCustomData");
        saved.child_tags.remove("BukkitValues");
        if let Some(data) = self.custom_block_entity_data.get(pos)
            && !data.is_empty()
        {
            saved.put_compound("PumpkinCustomData", data.clone());
        }
    }

    fn native_entity_identity(&self, pos: &BlockPos, entity: &Arc<dyn BlockEntity>) -> u64 {
        let weak = Arc::downgrade(entity);
        let mut identity = self
            .native_block_entity_identities
            .entry(*pos)
            .or_insert_with(|| LiveIdentity {
                entity: weak.clone(),
                id: NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed),
            });
        if !Weak::ptr_eq(&identity.entity, &weak) {
            *identity = LiveIdentity {
                entity: weak,
                id: NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed),
            };
        }
        identity.id
    }

    fn matches_native_entity(
        &self,
        pos: &BlockPos,
        entity: &Arc<dyn BlockEntity>,
        state: BlockStateId,
        expected: (BlockStateId, u64),
    ) -> bool {
        state == expected.0
            && expected.1 != 0
            && self
                .native_block_entity_identities
                .get(pos)
                .is_some_and(|identity| {
                    identity.id == expected.1
                        && Weak::ptr_eq(&identity.entity, &Arc::downgrade(entity))
                })
    }

    /// Never loads a chunk. The live map and saved record must describe the
    /// same entity and the block state must still support its entity type.
    fn with_live_block_entity<R>(
        &self,
        pos: &BlockPos,
        write: bool,
        operation: impl FnOnce(&Arc<dyn BlockEntity>, BlockStateId, &mut NbtCompound) -> Option<R>,
    ) -> Option<R> {
        let _mutation = self.block_mutation();
        if !self.is_in_build_limit(*pos) {
            return None;
        }
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entities = self.block_entities.get(&chunk_pos)?;
                let entity = entities.get(pos)?;
                let saved = pending.get_mut(pos)?;
                if saved.get_string("id") != Some(entity.resource_location()) {
                    return None;
                }
                let result = chunk
                    .section
                    .with_block_absolute_y(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        |state| {
                            let valid = pumpkin_data::content::state(state.as_u32()).map_or_else(
                                || {
                                    BLOCK_ENTITY_TYPES
                                        .get(state.to_block().block_entity_type as usize)
                                        .is_some_and(|name| {
                                            entity.resource_location().strip_prefix("minecraft:")
                                                == Some(*name)
                                        })
                                },
                                |entry| entry.entity == Some(entity.resource_location()),
                            );
                            if !valid {
                                return None;
                            }
                            operation(entity, state, saved)
                        },
                    )
                    .flatten()?;
                if write {
                    chunk.mark_dirty(true);
                }
                Some(result)
            })
            .flatten()
    }

    pub fn native_block_metadata_snapshot(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
    ) -> Option<(BlockStateId, u64, Option<NbtTag>)> {
        self.ensure_content_block_entity(pos)?;
        self.with_live_block_entity(pos, false, |entity, state, _| {
            Some((
                state,
                self.native_entity_identity(pos, entity),
                self.metadata_value(pos, namespace, key),
            ))
        })
    }

    /// Read the target of a loaded ordinary spawner.
    pub fn native_spawner_target(&self, pos: &BlockPos) -> Option<String> {
        self.get_block_entity(pos)?;
        self.with_live_block_entity(pos, false, |entity, _, _| {
            entity
                .as_any()
                .downcast_ref::<MobSpawnerBlockEntity>()?
                .target_id()
        })
    }

    /// Compare the current target and persist the changed spawner through the
    /// same guarded live/pending block entity path used by other native edits.
    pub fn compare_native_spawner_target(
        &self,
        pos: &BlockPos,
        expected: &str,
        replacement: &'static EntityType,
        custom_kind: Option<&str>,
    ) -> bool {
        if self.get_block_entity(pos).is_none() {
            return false;
        }
        let Some(entity) = self.with_live_block_entity(pos, true, |entity, _, saved| {
            let spawner = entity.as_any().downcast_ref::<MobSpawnerBlockEntity>()?;
            if !spawner.compare_spawn_target(expected, replacement, custom_kind) {
                return None;
            }
            *saved = block_entity_nbt(entity.as_ref());
            self.copy_block_entity_metadata(pos, saved);
            Some(entity.clone())
        }) else {
            return false;
        };
        self.update_block_entity(&entity);
        true
    }

    fn metadata_value(&self, pos: &BlockPos, namespace: &str, key: &str) -> Option<NbtTag> {
        self.custom_block_entity_data
            .get(pos)?
            .get_compound(namespace)?
            .get(key)
            .cloned()
    }

    /// All writers, including the older plugin interface, hold the pending
    /// record lock across comparison, live update and write-through.
    fn edit_metadata(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
        replacement: Option<NbtTag>,
        saved: &mut NbtCompound,
    ) {
        let mut data = self
            .custom_block_entity_data
            .get(pos)
            .map(|data| data.clone())
            .unwrap_or_default();
        let mut fields = data.get_compound(namespace).cloned().unwrap_or_default();
        if let Some(value) = replacement {
            fields.child_tags.insert(key.into(), value);
        } else {
            fields.child_tags.remove(key);
        }
        if fields.is_empty() {
            data.child_tags.remove(namespace);
        } else {
            data.put_compound(namespace, fields);
        }
        if data.is_empty() {
            self.custom_block_entity_data.remove(pos);
        } else {
            self.custom_block_entity_data.insert(*pos, data);
        }
        self.copy_block_entity_metadata(pos, saved);
    }

    pub fn compare_native_block_metadata(
        &self,
        pos: &BlockPos,
        identity: (BlockStateId, u64),
        namespace: &str,
        key: &str,
        expected: Option<&NbtTag>,
        replacement: Option<NbtTag>,
    ) -> bool {
        self.with_live_block_entity(pos, true, |entity, state, saved| {
            if !self.matches_native_entity(pos, entity, state, identity)
                || self.metadata_value(pos, namespace, key).as_ref() != expected
            {
                return None;
            }
            self.edit_metadata(pos, namespace, key, replacement, saved);
            Some(())
        })
        .is_some()
    }

    pub(super) fn write_block_entity_metadata(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
        replacement: Option<NbtTag>,
    ) {
        let Some(entity) = (if replacement.is_some() {
            self.ensure_content_block_entity(pos)
        } else {
            self.get_block_entity(pos)
        }) else {
            return;
        };
        self.with_live_block_entity(pos, true, |current, _, saved| {
            if !Arc::ptr_eq(current, &entity) {
                return None;
            }
            self.edit_metadata(pos, namespace, key, replacement, saved);
            Some(())
        });
    }

    pub fn native_sign_line_snapshot(
        &self,
        pos: &BlockPos,
        front: bool,
        line: usize,
    ) -> Option<(BlockStateId, u64, [Box<str>; 2])> {
        self.get_block_entity(pos)?;
        self.with_live_block_entity(pos, false, |entity, state, _| {
            let sign = SignEntityRef::from_block_entity(entity.as_ref())?;
            let text = sign.get_text(front).line_snapshot(line)?;
            Some((state, self.native_entity_identity(pos, entity), text))
        })
    }

    /// Change only one literal row, preserving both faces' other messages,
    /// formatting flags and the live sign/editor object.
    pub fn compare_native_sign_line(
        &self,
        pos: &BlockPos,
        identity: (BlockStateId, u64),
        front: bool,
        line: usize,
        expected: [&str; 2],
        replacement: &str,
    ) -> bool {
        let Some(entity) = self.with_live_block_entity(pos, true, |entity, state, saved| {
            if !self.matches_native_entity(pos, entity, state, identity) {
                return None;
            }
            let sign = SignEntityRef::from_block_entity(entity.as_ref())?;
            if !sign
                .get_text(front)
                .compare_literal_line(line, expected, replacement)
            {
                return None;
            }
            *saved = block_entity_nbt(entity.as_ref());
            self.copy_block_entity_metadata(pos, saved);
            Some(entity.clone())
        }) else {
            return false;
        };
        // The update rechecks live identity before publishing client packets.
        self.update_block_entity(&entity);
        true
    }
}
