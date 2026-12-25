use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use crate::entity::{Entity, EntityBase, living::LivingEntity};
use crate::world::{Explosion, ExplosionInteraction};
use pumpkin_data::{
    damage::DamageType,
    tag::{self, Taggable},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

pub struct EndCrystalEntity {
    entity: Entity,
    has_beam_target: AtomicBool,
    beam_target: AtomicI64,
    show_bottom: AtomicBool,
    invulnerable: AtomicBool,
}

impl EndCrystalEntity {
    #[must_use]
    pub const fn new(mut entity: Entity) -> Self {
        entity.blocks_building = true;
        Self {
            entity,
            has_beam_target: AtomicBool::new(false),
            beam_target: AtomicI64::new(0),
            show_bottom: AtomicBool::new(true),
            invulnerable: AtomicBool::new(false),
        }
    }

    pub fn set_show_bottom(&self, show_bottom: bool) {
        self.show_bottom.store(show_bottom, Ordering::Relaxed);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::end_crystal::SHOW_BOTTOM,
            show_bottom,
        );
    }

    pub fn show_bottom(&self) -> bool {
        self.show_bottom.load(Ordering::Relaxed)
    }

    pub fn set_beam_target(&self, beam_target: Option<BlockPos>) {
        if let Some(pos) = beam_target {
            self.beam_target.store(pos.as_long(), Ordering::Relaxed);
            self.has_beam_target.store(true, Ordering::Release);
        } else {
            self.has_beam_target.store(false, Ordering::Release);
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::end_crystal::BEAM_TARGET,
            beam_target,
        );
    }

    pub fn beam_target(&self) -> Option<BlockPos> {
        self.has_beam_target.load(Ordering::Acquire).then(|| {
            let val = self.beam_target.load(Ordering::Relaxed);
            BlockPos::new(
                (val >> 38) as i32,
                (val << 52 >> 52) as i32,
                (val << 26 >> 38) as i32,
            )
        })
    }

    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.invulnerable.store(invulnerable, Ordering::Relaxed);
    }

    pub fn is_invulnerable(&self) -> bool {
        self.invulnerable.load(Ordering::Relaxed)
    }
}

impl EntityBase for EndCrystalEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("ShowBottom", self.show_bottom());
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.set_show_bottom(nbt.get_bool("ShowBottom").unwrap_or(true));
    }

    fn can_hit(&self) -> bool {
        true
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if self.is_invulnerable() || self.entity.is_invulnerable_to(&damage_type, cause) {
            return false;
        }

        self.entity.remove();
        let world = self.entity.world.load();
        if !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION) {
            let pos = self.entity.pos.load();
            let cause =
                cause.and_then(|cause| world.get_entity_by_id(cause.get_entity().entity_id));
            let explosion = Explosion::new(
                6.0,
                pos,
                world.get_block_interaction(ExplosionInteraction::Block),
            )
            .with_source(self);
            // Without an attacker nobody gets the credit.
            world.run_explosion(&explosion.with_indirect_source(cause));
        }

        if let Some(ref fight_mutex) = world.dragon_fight
            && let Ok(mut fight) = fight_mutex.lock()
        {
            fight.on_crystal_destroyed(&world, self.entity.entity_uuid);
        }

        true
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
