use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::damage::DamageType;
use pumpkin_nbt::compound::NbtCompound;
use uuid::Uuid;

use pumpkin_data::entity::EntityType;

use crate::entity::ai::behavior::hunting::{self, Hunt};
use crate::entity::ai::target_match::TargetMatch;
use crate::entity::mob::raider;
use crate::entity::{
    Entity, EntityBase,
    ai::goal::{
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal,
        melee_attack::MeleeAttackGoal, swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity},
};

const VEX_HUNTS: &[Hunt] = &[Hunt::new(3, TargetMatch::Type(&EntityType::PLAYER), true)];

static DIE_WITH_OWNER: AtomicBool = AtomicBool::new(false);

/// End a vex's life when its loaded summoner is dead or dying.
pub fn enable_death_with_owner() {
    DIE_WITH_OWNER.store(true, Ordering::Relaxed);
}

pub struct VexEntity {
    pub mob_entity: MobEntity,
    owner: AtomicCell<Option<Uuid>>,
}

impl VexEntity {
    pub(super) fn set_owner(&self, owner: Uuid) {
        self.owner.store(Some(owner));
    }

    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let vex = Self {
            mob_entity,
            owner: AtomicCell::new(None),
        };
        let mob_arc = Arc::new(vex);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(4, Box::new(MeleeAttackGoal::new(1.0, true)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let target_selector = &mob_arc.mob_entity.target_selector;
            target_selector.add_goal(1, raider::revenge_goal());
            // TODO: VexCopyOwnerTargetGoal at 2.
            hunting::apply(target_selector, &mob_arc.mob_entity, VEX_HUNTS);
        };

        mob_arc
    }
}

impl Mob for VexEntity {
    fn conservative_writes_blocks(&self) -> bool {
        false
    }

    fn conservative_body_margin(&self) -> Option<f64> {
        Some(2.5)
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(owner) = self.owner.load() {
            nbt.put_uuid("owner", owner);
        }
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.owner.store(nbt.get_uuid("owner"));
    }

    fn get_owner_uuid(&self) -> Option<Uuid> {
        self.owner.load()
    }

    fn mob_tick(&self, caller: &dyn EntityBase) {
        if !DIE_WITH_OWNER.load(Ordering::Relaxed)
            || self.mob_entity.living_entity.is_dead_or_dying()
        {
            return;
        }
        let Some(owner) = self.owner.load() else {
            return;
        };
        let world = self.get_entity().world.load_full();
        // An unloaded owner is not evidence of death.
        if let Some(owner) = world.get_entity_by_uuid(owner)
            && let Some(mob) = owner.get_mob()
            && mob.get_mob_entity().living_entity.is_dead_or_dying()
        {
            caller.damage(caller, f32::MAX, DamageType::GENERIC_KILL);
        }
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }
}
