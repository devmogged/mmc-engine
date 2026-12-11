use super::{Controls, Goal, GoalReach};

use crate::entity::EntityBase;
use crate::entity::ai::target_match::{SearchArea, TargetMatch};
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::mob::Mob;
use crate::entity::predicate::EntityPredicate;
use pumpkin_data::data_component_impl::MobVisibilityImpl;
use pumpkin_data::entity::EntityType;
use rand::RngExt;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// A hand on a [`LookAtEntityGoal`] that is already registered: the owner of the mob sets the
/// entity the goal looks at, as vanilla `PandaLookAtPlayerGoal.setTarget` does.
#[derive(Default)]
pub struct LookTargetSlot {
    pending: Mutex<PendingTarget>,
}

/// A `set_target` that the goal has not picked up yet; `Set(None)` is `setTarget(null)`.
#[derive(Default)]
enum PendingTarget {
    #[default]
    Idle,
    Set(Option<Arc<dyn EntityBase>>),
}

impl LookTargetSlot {
    pub fn set_target(&self, target: Option<Arc<dyn EntityBase>>) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = PendingTarget::Set(target);
    }

    fn take(&self) -> PendingTarget {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn pending_id(&self) -> Option<i32> {
        match &*self.pending.lock().unwrap_or_else(PoisonError::into_inner) {
            PendingTarget::Set(Some(target)) => Some(target.get_entity().entity_id),
            _ => None,
        }
    }
}

pub struct LookAtEntityGoal {
    goal_control: Controls,
    target: Option<Weak<dyn EntityBase>>,
    // The slot hands over sole ownership of its target, so the goal keeps the
    // strong reference alive while the target is set; a bare Weak would drop
    // the entity before the next tick.
    slot_keep_alive: Option<Arc<dyn EntityBase>>,
    range: f32,
    look_time: i32,
    chance: f32,
    look_forward: bool,
    target_match: TargetMatch,
    target_predicate: TargetPredicate,
    target_slot: Option<Arc<LookTargetSlot>>,
}

impl LookAtEntityGoal {
    #[must_use]
    pub fn new(
        mob_weak: Weak<dyn Mob>,
        target_type: &'static EntityType,
        range: f32,
        chance: f32,
        look_forward: bool,
    ) -> Self {
        Self::matching(
            mob_weak,
            TargetMatch::Type(target_type),
            range,
            chance,
            look_forward,
        )
    }

    #[must_use]
    pub fn matching(
        mob_weak: Weak<dyn Mob>,
        target_match: TargetMatch,
        range: f32,
        chance: f32,
        look_forward: bool,
    ) -> Self {
        Self::matching_entity(mob_weak, target_match, range, chance, look_forward)
    }

    /// Construct from a loaded entity handle, including dynamically registered mobs.
    #[must_use]
    pub fn matching_entity(
        mob_weak: Weak<dyn EntityBase>,
        target_match: TargetMatch,
        range: f32,
        chance: f32,
        look_forward: bool,
    ) -> Self {
        let target_predicate = Self::create_target_predicate(mob_weak, target_match, range);
        Self {
            goal_control: Controls::LOOK,
            target: None,
            range,
            look_time: 0,
            chance,
            look_forward,
            target_match,
            target_predicate,
            slot_keep_alive: None,
            target_slot: None,
        }
    }

    /// The target can be set through `slot`, and a target that is set is kept instead of being
    /// replaced by the nearest entity: vanilla `PandaLookAtPlayerGoal.canUse` only searches while
    /// it has no target, and it ignores the mob's attack target.
    #[must_use]
    pub fn with_target_slot(mut self, slot: Arc<LookTargetSlot>) -> Self {
        self.target_slot = Some(slot);
        self
    }

    fn take_slot_target(&mut self) {
        if let Some(PendingTarget::Set(target)) = self.target_slot.as_ref().map(|slot| slot.take())
        {
            self.target = target.as_ref().map(Arc::downgrade);
            self.slot_keep_alive = target;
        }
    }

    #[must_use]
    pub fn with_default(
        mob_weak: Weak<dyn Mob>,
        target_type: &'static EntityType,
        range: f32,
    ) -> Box<Self> {
        Box::new(Self::new(mob_weak, target_type, range, 0.02, false))
    }

    fn create_target_predicate(
        mob_weak: Weak<dyn EntityBase>,
        target_match: TargetMatch,
        range: f32,
    ) -> TargetPredicate {
        let mut target_predicate = TargetPredicate::create_non_attackable();
        target_predicate.base_max_distance = f64::from(range);
        if target_match.is_player() {
            target_predicate.set_predicate(move |living_entity, _world| {
                mob_weak.upgrade().is_some_and(|mob_arc| {
                    let predicate = EntityPredicate::Rides(mob_arc.get_entity());
                    predicate.test(&living_entity.entity)
                })
            });
        }
        target_predicate
    }
}

impl Goal for LookAtEntityGoal {
    fn tick_reach(&self, _mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
        let range = f64::from(self.range);
        let looks_at_players = self.target_match.is_player();
        Some(GoalReach {
            entities: if looks_at_players { 0.0 } else { range },
            // The player search is unbounded, only the visibility-scaled range limits it.
            players: if looks_at_players {
                range * f64::from(MobVisibilityImpl::MAX_VISIBILITY)
            } else {
                0.0
            },
            links: self
                .target
                .as_ref()
                .and_then(Weak::upgrade)
                .map(|target| target.get_entity().entity_id)
                .into_iter()
                .chain(self.target_slot.as_ref().and_then(|slot| slot.pending_id()))
                .collect(),
            ..GoalReach::default()
        })
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        self.take_slot_target();
        if mob.get_random().random::<f32>() >= self.chance {
            return false;
        }
        if self.target_slot.is_some() && self.target.is_some() {
            return true;
        }

        let mob_entity = mob.get_mob_entity();

        if let Some(mob_target) = mob_entity.raw_target() {
            self.target = Some(mob_target);
        }

        let entity = &mob_entity.living_entity.entity;
        let world = entity.world.load();
        // Players anywhere, other mobs within 3 blocks of height; the conditions carry the range.
        let area = SearchArea::from_eyes(entity, self.range.into(), 3.0).players_anywhere();

        // The conditions filter the candidates instead of being applied to the nearest one.
        let predicate = &self.target_predicate;
        self.target = self
            .target_match
            .find_nearest(&world, &area, |candidate| {
                predicate.test(&world, Some(mob), candidate)
            })
            .as_ref()
            .map(Arc::downgrade);

        self.target.is_some()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.take_slot_target();
        let mob_entity = mob.get_mob_entity();
        if let Some(target) = self.target.as_ref().and_then(Weak::upgrade) {
            if !target.get_entity().is_alive() {
                return false;
            }
            let mob_pos = mob_entity.living_entity.entity.pos.load();
            let target_pos = target.get_entity().pos.load();
            if mob_pos.squared_distance_to_vec(&target_pos) as f32 > (self.range * self.range) {
                return false;
            }
            return self.look_time > 0;
        }
        false
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.look_time = self.get_tick_count(40 + mob.get_random().random_range(0..40));
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        self.target = None;
        self.slot_keep_alive = None;
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.take_slot_target();
        let mob_entity = mob.get_mob_entity();
        if let Some(target) = self.target.as_ref().and_then(Weak::upgrade)
            && target.get_entity().is_alive()
        {
            let target_entity = target.get_entity();
            let target_pos = target_entity.pos.load();
            let look_y = if self.look_forward {
                mob_entity.living_entity.entity.get_eye_y()
            } else {
                target_entity.get_eye_y()
            };
            mob_entity
                .look_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .look_at(mob, target_pos.x, look_y, target_pos.z);
            self.look_time -= 1;
        }
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}
