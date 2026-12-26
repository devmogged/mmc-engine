use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityPose;
use pumpkin_data::environment_attribute::Activity;
use pumpkin_util::math::position::BlockPos;

use crate::entity::mob::Mob;
use crate::world::World;

use activity::{ActivityData, ActivitySet, activity_slot};
use behavior::{ActivityBehaviors, BehaviorSlot, Status};
use memory::{
    MemoryConditionMask, MemoryModuleId, MemoryModuleType, MemoryStatus, MemoryStore, MemoryValue,
    PackedMemories,
};
use sensing::{SensorEntry, SensorType};

pub mod activity;
pub mod behavior;
pub mod memory;
pub mod sensing;

/// Memory and activity state borrowed by the current sensor or behavior.
/// Use this state rather than calling `MobEntity::with_brain` from a callback.
pub struct BrainTick<'a> {
    pub state: &'a mut BrainState,
    pub world: &'a Arc<World>,
    pub mob: &'a dyn Mob,
    pub time: i64,
}

impl BrainTick<'_> {
    #[must_use]
    pub fn visibility(&self) -> VisibilityContext<'_> {
        VisibilityContext {
            state: self.state,
            world: self.world,
            mob: self.mob,
            follow_range: self
                .mob
                .get_mob_entity()
                .living_entity
                .get_attribute_value(&Attributes::FOLLOW_RANGE),
        }
    }

    pub fn set_pose(&mut self, pose: EntityPose) {
        self.defer(move |mob| {
            let living = &mob.get_mob_entity().living_entity;
            living.entity.set_pose_if(pose, || living.is_alive());
        });
    }

    /// Runs the action outside the brain lock before the next Brain callback.
    pub fn defer(&mut self, action: impl FnOnce(&dyn Mob) + Send + 'static) {
        self.state.effects.push(Box::new(move |mob| {
            action(mob);
            None
        }));
    }

    /// Queues an event and updates the originating Brain's target on approval.
    pub(crate) fn defer_target_change(
        &mut self,
        target: Option<Arc<dyn crate::entity::EntityBase>>,
        reason: crate::plugin::api::events::entity::entity_target::TargetReason,
        apply: impl FnOnce(&mut BrainTick<'_>, Option<Arc<dyn crate::entity::EntityBase>>)
        + Send
        + 'static,
    ) {
        let revision = self.state.attack_target_revision();
        let previous_id = self
            .state
            .get(memory::types::ATTACK_TARGET)
            .map(|target| target.get_entity().entity_id);
        self.defer_with_update(
            move |mob| crate::entity::mob::resolve_target_change(mob, previous_id, target, reason),
            move |tick, decision| {
                if let Ok(target) = decision
                    && tick.state.attack_target_revision() == revision
                {
                    apply(tick, target);
                }
            },
        );
    }

    pub(crate) fn defer_drop_attack_target(
        &mut self,
        reason: crate::plugin::api::events::entity::entity_target::TargetReason,
        backoff: &mut VetoBackoff<(i32, u64)>,
        retry_ticks: i32,
        on_dropped: impl FnOnce(&mut BrainState) + Send + 'static,
    ) -> bool {
        let Some(target) = self.state.get(memory::types::ATTACK_TARGET) else {
            backoff.reset();
            on_dropped(self.state);
            return true;
        };
        let key = (
            target.get_entity().entity_id,
            self.state.attack_target_revision(),
        );
        if !backoff.try_attempt(key, self.time, retry_ticks) {
            return false;
        }
        self.defer_target_change(None, reason, move |tick, approved| {
            if tick.state.keeps_attack_target(approved.as_ref()) {
                return;
            }
            let dropped = approved.is_none();
            crate::entity::mob::MobEntity::store_brain_target(tick.state, approved);
            if dropped {
                on_dropped(tick.state);
            }
        });
        true
    }

    /// Applies the update after the action and before the next Brain callback.
    /// Effects queued by the update also run before that callback.
    pub(crate) fn defer_with_update<T: Send + 'static>(
        &mut self,
        action: impl FnOnce(&dyn Mob) -> T + Send + 'static,
        update: impl FnOnce(&mut BrainTick<'_>, T) + Send + 'static,
    ) {
        self.state.effects.push(Box::new(move |mob| {
            let result = action(mob);
            Some(Box::new(move |state| update(state, result)))
        }));
    }
}

pub(crate) struct VetoBackoff<K>(Option<(K, i64)>);

impl<K> Default for VetoBackoff<K> {
    fn default() -> Self {
        Self(None)
    }
}

impl<K: PartialEq> VetoBackoff<K> {
    pub(crate) fn try_attempt(&mut self, key: K, now: i64, retry_ticks: i32) -> bool {
        if self
            .0
            .as_ref()
            .is_some_and(|(previous, retry_at)| *previous == key && now < *retry_at)
        {
            return false;
        }
        self.0 = Some((key, now.saturating_add(i64::from(retry_ticks))));
        true
    }

    pub(crate) fn reset(&mut self) {
        self.0 = None;
    }
}

/// Read once per sensor scan, where vanilla re-ranges its shared `TargetingConditions`.
pub struct VisibilityContext<'a> {
    pub state: &'a BrainState,
    pub world: &'a Arc<World>,
    pub mob: &'a dyn Mob,
    pub follow_range: f64,
}

type ActivityConditions = MemoryConditionMask;
pub(crate) type BrainEffectUpdate = Box<dyn FnOnce(&mut BrainTick<'_>) + Send>;
pub(crate) type BrainEffect = Box<dyn FnOnce(&dyn Mob) -> Option<BrainEffectUpdate> + Send>;

#[derive(Clone, Copy)]
enum BrainCursor {
    Sensor(usize),
    Start(usize),
    Tick(usize),
    Stop(usize),
}

pub(crate) fn run_brain_effects(
    effects: Vec<BrainEffect>,
    mob: &dyn Mob,
    world: &Arc<World>,
    is_current: impl Fn() -> bool,
) -> Option<Vec<BrainEffectUpdate>> {
    let still_present = || {
        let entity = mob.get_entity();
        !entity.is_removed() && Arc::ptr_eq(&entity.world.load(), world)
    };

    let mut updates = Vec::new();
    for effect in effects {
        if !still_present() || !is_current() {
            return None;
        }
        updates.extend(effect(mob));
    }
    still_present().then_some(updates)
}

pub type LazyActivityBuilder = fn(&dyn Mob, Activity) -> Option<ActivityData>;

#[derive(Clone, Copy)]
pub struct LazyActivityMeta<'a> {
    pub activity: Activity,
    pub conditions: &'a [(MemoryModuleId, MemoryStatus)],
    pub memories_to_erase: &'a [MemoryModuleId],
}

impl<'a> LazyActivityMeta<'a> {
    #[must_use]
    pub const fn new(
        activity: Activity,
        conditions: &'a [(MemoryModuleId, MemoryStatus)],
        memories_to_erase: &'a [MemoryModuleId],
    ) -> Self {
        Self {
            activity,
            conditions,
            memories_to_erase,
        }
    }
}

/// Computes the union of required memory module bitmasks across a mob's lazy activities.
/// Intended to be cached once in a `OnceLock<u128>` per mob archetype.
#[must_use]
pub fn activity_memory_mask(
    meta: &[LazyActivityMeta<'_>],
    build: impl Fn(Activity) -> Option<ActivityData>,
) -> u128 {
    let mut mask = 0u128;
    for entry in meta {
        if let Some(data) = build(entry.activity) {
            for (_, behavior) in data.behaviors {
                mask |= behavior.required_memories_mask();
            }
        }
    }
    mask
}

/// Checks that each lazy activity's conditions and erase list match the activity it builds.
#[cfg(test)]
pub(crate) fn assert_lazy_meta_matches(
    meta: &[LazyActivityMeta<'_>],
    build: impl Fn(Activity) -> Option<ActivityData>,
) {
    for entry in meta {
        let data = build(entry.activity);
        assert!(data.is_some(), "{:?} has no builder", entry.activity);
        if let Some(data) = data {
            assert_eq!(data.activity, entry.activity);
            assert_eq!(
                data.conditions.as_slice(),
                entry.conditions,
                "{:?}",
                entry.activity
            );
            assert_eq!(
                data.memories_to_erase_when_stopped.as_slice(),
                entry.memories_to_erase,
                "{:?}",
                entry.activity
            );
        }
    }
}

#[derive(Default)]
pub struct Brain {
    identity: Option<Arc<()>>,
    state: BrainState,
    sensors: Vec<SensorEntry>,
    behaviors: Vec<ActivityBehaviors>,
    lazy_activity_builder: Option<LazyActivityBuilder>,
    materialized_activities: ActivitySet,
    next_callback: Option<(BrainCursor, Arc<()>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    Villager,
    BabyVillager,
}

pub struct BrainState {
    memories: MemoryStore,
    effects: Vec<BrainEffect>,
    registered_activities: ActivitySet,
    activity_requirements: Vec<(Activity, ActivityConditions)>,
    activity_memories_to_erase: Vec<(Activity, Box<[MemoryModuleId]>)>,
    core_activities: ActivitySet,
    active_activities: ActivitySet,
    default_activity: Activity,
    schedule: Option<Schedule>,
    last_schedule_update: i64,
    pub(crate) attack_target_is_plugin_override: bool,
}

impl Default for BrainState {
    fn default() -> Self {
        let mut state = Self {
            memories: MemoryStore::default(),
            effects: Vec::new(),
            registered_activities: ActivitySet::default(),
            activity_requirements: Vec::new(),
            activity_memories_to_erase: Vec::new(),
            core_activities: ActivitySet::single(Activity::Core),
            active_activities: ActivitySet::default(),
            default_activity: Activity::Idle,
            schedule: None,
            last_schedule_update: -9999,
            attack_target_is_plugin_override: false,
        };
        state.use_default_activity();
        state
    }
}

impl Deref for Brain {
    type Target = BrainState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for Brain {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl BrainState {
    pub(crate) fn keeps_attack_target(
        &mut self,
        approved: Option<&Arc<dyn crate::entity::EntityBase>>,
    ) -> bool {
        let kept = approved.is_some_and(|next| {
            self.get(memory::types::ATTACK_TARGET)
                .is_some_and(|current| {
                    current.get_entity().entity_id == next.get_entity().entity_id
                })
        });
        if kept {
            self.attack_target_is_plugin_override = true;
        }
        kept
    }

    pub(crate) const fn attack_target_revision(&self) -> u64 {
        self.memories.attack_target_revision
    }

    pub const fn register_memory(&mut self, id: MemoryModuleId) {
        self.memories.register(id);
    }

    #[must_use]
    pub const fn check(&self, id: MemoryModuleId, status: MemoryStatus) -> bool {
        self.memories.check(id, status)
    }

    #[must_use]
    #[inline]
    pub const fn check_mask(&self, mask: MemoryConditionMask) -> bool {
        self.memories.check_mask(mask)
    }

    #[must_use]
    pub fn check_all(&self, conditions: &[(MemoryModuleId, MemoryStatus)]) -> bool {
        conditions
            .iter()
            .all(|(id, status)| self.memories.check(*id, *status))
    }

    #[must_use]
    pub const fn has_memory_value(&self, id: MemoryModuleId) -> bool {
        self.memories.has_value(id)
    }

    #[must_use]
    pub fn get<T: MemoryValue>(&self, key: MemoryModuleType<T>) -> Option<&T> {
        self.memories.get(key)
    }

    pub fn set<T: MemoryValue>(&mut self, key: MemoryModuleType<T>, value: T) {
        self.memories.set(key, value);
    }

    pub fn set_optional<T: MemoryValue>(&mut self, key: MemoryModuleType<T>, value: Option<T>) {
        self.memories.set_optional(key, value);
    }

    pub fn set_with_expiry<T: MemoryValue>(
        &mut self,
        key: MemoryModuleType<T>,
        value: T,
        ttl: i64,
    ) {
        self.memories.set_with_expiry(key, value, ttl);
    }

    pub fn erase(&mut self, id: MemoryModuleId) {
        if id == memory::types::ATTACK_TARGET.id() {
            self.attack_target_is_plugin_override = false;
        }
        self.memories.erase(id);
    }

    pub fn clear_memories(&mut self) {
        self.attack_target_is_plugin_override = false;
        self.memories.clear_all();
    }

    #[must_use]
    pub fn is_value<T: MemoryValue + PartialEq>(
        &self,
        key: MemoryModuleType<T>,
        value: &T,
    ) -> bool {
        self.memories.is_value(key, value)
    }

    #[must_use]
    pub fn is_entity_value(
        &self,
        key: MemoryModuleType<Arc<dyn crate::entity::EntityBase>>,
        entity: &dyn crate::entity::EntityBase,
    ) -> bool {
        self.memories
            .get(key)
            .is_some_and(|stored| stored.get_entity().entity_id == entity.get_entity().entity_id)
    }

    #[must_use]
    pub fn time_until_expiry(&self, id: MemoryModuleId) -> Option<i64> {
        self.memories.time_until_expiry(id)
    }

    pub const fn set_core_activities(&mut self, activities: ActivitySet) {
        self.core_activities = activities;
    }

    pub const fn set_default_activity(&mut self, activity: Activity) {
        self.default_activity = activity;
    }

    #[must_use]
    pub fn visibility<'a>(
        &'a self,
        world: &'a Arc<World>,
        mob: &'a dyn Mob,
    ) -> VisibilityContext<'a> {
        VisibilityContext {
            state: self,
            world,
            mob,
            follow_range: mob
                .get_mob_entity()
                .living_entity
                .get_attribute_value(&Attributes::FOLLOW_RANGE),
        }
    }

    pub const fn set_schedule(&mut self, schedule: Option<Schedule>) {
        self.schedule = schedule;
    }

    pub fn use_default_activity(&mut self) {
        self.set_active_activity(self.default_activity);
    }

    pub fn update_activity_from_schedule(&mut self, world: &World, game_time: i64, pos: &BlockPos) {
        if game_time - self.last_schedule_update > 20 {
            self.last_schedule_update = game_time;
            let scheduled_activity = self.schedule.map_or(Activity::Idle, |schedule| {
                world
                    .environment_attributes()
                    .get_value_activity(schedule == Schedule::BabyVillager, pos)
            });
            if !self.active_activities.contains(scheduled_activity) {
                self.set_active_activity_if_possible(scheduled_activity);
            }
        }
    }

    #[must_use]
    pub const fn is_active(&self, activity: Activity) -> bool {
        self.active_activities.contains(activity)
    }

    #[must_use]
    pub const fn active_activities(&self) -> ActivitySet {
        self.active_activities
    }

    #[must_use]
    pub fn get_active_non_core_activity(&self) -> Option<Activity> {
        self.active_activities
            .iter()
            .find(|activity| !self.core_activities.contains(*activity))
    }

    pub fn set_active_activity_if_possible(&mut self, activity: Activity) {
        if self.activity_requirements_are_met(activity) {
            self.set_active_activity(activity);
        } else {
            self.use_default_activity();
        }
    }

    pub fn set_active_activity_to_first_valid(&mut self, activities: &[Activity]) {
        for activity in activities {
            if self.activity_requirements_are_met(*activity) {
                self.set_active_activity(*activity);
                break;
            }
        }
    }

    fn set_active_activity(&mut self, activity: Activity) {
        if self.is_active(activity) {
            return;
        }
        self.erase_memories_for_other_activities_than(activity);
        self.active_activities.clear();
        self.active_activities.insert_all(self.core_activities);
        self.active_activities.insert(activity);
    }

    fn erase_memories_for_other_activities_than(&mut self, activity: Activity) {
        if self.activity_memories_to_erase.is_empty() {
            return;
        }
        for old in self.active_activities.iter() {
            if old == activity {
                continue;
            }
            if let Some((_, memories)) = self
                .activity_memories_to_erase
                .iter()
                .find(|(act, _)| *act == old)
            {
                for id in memories {
                    self.memories.erase(*id);
                }
            }
        }
    }

    #[must_use]
    pub fn activity_requirements_are_met(&self, activity: Activity) -> bool {
        if !self.registered_activities.contains(activity) {
            return false;
        }
        self.activity_requirements
            .iter()
            .find(|(act, _)| *act == activity)
            .is_none_or(|(_, mask)| self.check_mask(*mask))
    }
}

impl Brain {
    fn register_activity_metadata(
        &mut self,
        activity: Activity,
        conditions: &[(MemoryModuleId, MemoryStatus)],
        memories_to_erase_when_stopped: &[MemoryModuleId],
    ) {
        self.state.registered_activities.insert(activity);
        if conditions.is_empty() {
            self.state
                .activity_requirements
                .retain(|(act, _)| *act != activity);
        } else {
            let mask = MemoryConditionMask::from_conditions(conditions);
            if let Some((_, existing)) = self
                .state
                .activity_requirements
                .iter_mut()
                .find(|(act, _)| *act == activity)
            {
                *existing = mask;
            } else {
                self.state.activity_requirements.push((activity, mask));
            }
        }
        if !memories_to_erase_when_stopped.is_empty() {
            let boxed = memories_to_erase_when_stopped.to_vec().into_boxed_slice();
            if let Some((_, existing)) = self
                .state
                .activity_memories_to_erase
                .iter_mut()
                .find(|(act, _)| *act == activity)
            {
                *existing = boxed;
            } else {
                self.state
                    .activity_memories_to_erase
                    .push((activity, boxed));
            }
        }
    }

    fn add_activity_behaviors(
        &mut self,
        activity: Activity,
        behaviors: Vec<(i32, Box<dyn behavior::BehaviorControl>)>,
    ) {
        for (priority, behavior) in behaviors {
            self.state
                .memories
                .register_mask(behavior.required_memories_mask());
            let range_start = self.behaviors.partition_point(|g| g.priority < priority);
            let mut range_end = range_start;
            while range_end < self.behaviors.len() && self.behaviors[range_end].priority == priority
            {
                range_end += 1;
            }
            let group_idx = if let Some(rel) = self.behaviors[range_start..range_end]
                .iter()
                .position(|group| group.activity == activity)
            {
                range_start + rel
            } else {
                self.behaviors.insert(
                    range_end,
                    ActivityBehaviors {
                        priority,
                        activity,
                        running_count: 0,
                        behaviors: Vec::new(),
                    },
                );
                let idx = range_end;
                range_end += 1;
                idx
            };
            let entry_mask = behavior.entry_condition_mask();
            // A behavior may arrive already running (restored or started by its owner).
            let running = behavior.status() == Status::Running;
            let group = &mut self.behaviors[group_idx];
            group.running_count += u32::from(running);
            group.behaviors.push(BehaviorSlot {
                entry_mask,
                running,
                behavior,
            });
            let slice = &mut self.behaviors[range_start..range_end];
            let count = slice.len();
            slice.sort_by_key(|group| activity_slot(group.activity, count));
        }
    }

    pub fn add_activity(&mut self, data: ActivityData) {
        self.register_activity_metadata(
            data.activity,
            &data.conditions,
            &data.memories_to_erase_when_stopped,
        );
        self.materialized_activities.insert(data.activity);
        self.add_activity_behaviors(data.activity, data.behaviors);
    }

    fn materialize_active_activities(&mut self, mob: &dyn Mob) -> ActivitySet {
        let Some(builder) = self.lazy_activity_builder else {
            return ActivitySet::default();
        };
        let missing = self
            .state
            .active_activities
            .difference(self.materialized_activities);
        if missing.is_empty() {
            return ActivitySet::default();
        }
        for activity in missing.iter() {
            self.materialized_activities.insert(activity);
            if let Some(data) = builder(mob, activity) {
                self.add_activity_behaviors(data.activity, data.behaviors);
            }
        }
        self.compact();
        missing
    }

    fn apply_pending_memory_clear(state: &mut BrainState, mob: &dyn Mob) {
        if mob.get_mob_entity().take_brain_memory_clear_request() {
            state.clear_memories();
        }
    }

    /// Ticks a directly owned brain. A mob's stored brain must use `MobEntity::tick_brain`.
    pub fn tick(&mut self, world: &Arc<World>, mob: &dyn Mob, time: i64) {
        let effects = self.begin_tick(world, mob, time);
        self.complete_callbacks(world, mob, time, effects);
    }

    pub fn stop_all(&mut self, world: &Arc<World>, mob: &dyn Mob, time: i64) {
        let effects = self.begin_stop(world, mob, time);
        self.complete_callbacks(world, mob, time, effects);
    }

    fn complete_callbacks(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
        mut effects: Vec<BrainEffect>,
    ) {
        while !effects.is_empty() {
            let Some(updates) = run_brain_effects(effects, mob, world, || true) else {
                self.cancel_callbacks();
                return;
            };
            let Some(next) = self.resume_callbacks(world, mob, time, updates) else {
                return;
            };
            effects = next;
        }
    }

    /// Identity used when a deferred effect depends on another mob's installed Brain.
    pub(crate) fn identity(&mut self) -> Arc<()> {
        self.identity.get_or_insert_with(|| Arc::new(())).clone()
    }

    pub(crate) fn has_identity(&self, identity: &Arc<()>) -> bool {
        self.identity
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, identity))
    }

    /// Identity of the suspended callback that owns the current effect batch.
    pub(crate) fn effect_owner(&self) -> Option<&Arc<()>> {
        self.next_callback.as_ref().map(|(_, owner)| owner)
    }

    pub(crate) fn cancel_callbacks(&mut self) -> bool {
        self.next_callback.take().is_some()
    }

    pub(crate) fn begin_tick(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
    ) -> Vec<BrainEffect> {
        self.next_callback = None;
        Self::apply_pending_memory_clear(&mut self.state, mob);
        self.state.memories.tick();
        self.tick_sensors(world, mob, time, 0)
    }

    pub(crate) fn begin_stop(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
    ) -> Vec<BrainEffect> {
        self.next_callback = None;
        self.advance_running_behaviors(world, mob, time, 0, true)
    }

    /// A callback may rebuild the brain while its lock is released.
    pub(crate) fn resume_callbacks(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
        updates: Vec<BrainEffectUpdate>,
    ) -> Option<Vec<BrainEffect>> {
        let (cursor, _) = self.next_callback.take()?;
        for update in updates {
            update(&mut BrainTick {
                state: &mut self.state,
                world,
                mob,
                time,
            });
        }
        Self::apply_pending_memory_clear(&mut self.state, mob);
        // An update can enqueue a follow-up that observes its committed state.
        if !self.state.effects.is_empty() {
            return Some(self.take_effects_at(cursor));
        }
        let effects = match cursor {
            BrainCursor::Sensor(first) => self.tick_sensors(world, mob, time, first),
            BrainCursor::Start(first) => self.start_behaviors(world, mob, time, first),
            BrainCursor::Tick(first) => {
                self.advance_running_behaviors(world, mob, time, first, false)
            }
            BrainCursor::Stop(first) => {
                self.advance_running_behaviors(world, mob, time, first, true)
            }
        };
        Some(effects)
    }

    fn take_effects_at(&mut self, cursor: BrainCursor) -> Vec<BrainEffect> {
        self.next_callback = Some((cursor, Arc::new(())));
        std::mem::take(&mut self.state.effects)
    }

    fn tick_sensors(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
        first: usize,
    ) -> Vec<BrainEffect> {
        for (index, sensor) in self.sensors.iter_mut().enumerate().skip(first) {
            sensor.tick(&mut BrainTick {
                state: &mut self.state,
                world,
                mob,
                time,
            });
            if !self.state.effects.is_empty() {
                return self.take_effects_at(BrainCursor::Sensor(index + 1));
            }
            Self::apply_pending_memory_clear(&mut self.state, mob);
        }
        self.start_behaviors(world, mob, time, 0)
    }

    fn start_behaviors(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
        first: usize,
    ) -> Vec<BrainEffect> {
        if first == 0 {
            self.materialize_active_activities(mob);
        }
        let mut offset = 0;
        for group in &mut self.behaviors {
            let start = offset;
            offset += group.behaviors.len();
            if offset <= first || (first <= start && !self.state.is_active(group.activity)) {
                continue;
            }
            let skip = first.saturating_sub(start);
            for (index, slot) in group.behaviors.iter_mut().enumerate().skip(skip) {
                if slot.running || !self.state.check_mask(slot.entry_mask) {
                    continue;
                }
                if slot.behavior.try_start(&mut BrainTick {
                    state: &mut self.state,
                    world,
                    mob,
                    time,
                }) {
                    slot.running = true;
                    group.running_count += 1;
                }
                if !self.state.effects.is_empty() {
                    return self.take_effects_at(BrainCursor::Start(start + index + 1));
                }
                Self::apply_pending_memory_clear(&mut self.state, mob);
            }
        }
        let newly = self.materialize_active_activities(mob);
        if !newly.is_empty() {
            for group in &mut self.behaviors {
                if !newly.contains(group.activity) || !self.state.is_active(group.activity) {
                    continue;
                }
                for slot in &mut group.behaviors {
                    if slot.running || !self.state.check_mask(slot.entry_mask) {
                        continue;
                    }
                    if slot.behavior.try_start(&mut BrainTick {
                        state: &mut self.state,
                        world,
                        mob,
                        time,
                    }) {
                        slot.running = true;
                        group.running_count += 1;
                    }
                    if !self.state.effects.is_empty() {
                        return self.take_effects_at(BrainCursor::Tick(0));
                    }
                    Self::apply_pending_memory_clear(&mut self.state, mob);
                }
            }
        }
        self.advance_running_behaviors(world, mob, time, 0, false)
    }

    fn advance_running_behaviors(
        &mut self,
        world: &Arc<World>,
        mob: &dyn Mob,
        time: i64,
        first: usize,
        stop: bool,
    ) -> Vec<BrainEffect> {
        let mut offset = 0usize;
        for group in &mut self.behaviors {
            let start = offset;
            offset += group.behaviors.len();
            if offset <= first || group.running_count == 0 {
                continue;
            }
            let skip = first.saturating_sub(start);
            for (rel, slot) in group.behaviors.iter_mut().enumerate().skip(skip) {
                if !slot.running {
                    continue;
                }
                let mut tick = BrainTick {
                    state: &mut self.state,
                    world,
                    mob,
                    time,
                };
                if stop {
                    slot.behavior.do_stop(&mut tick);
                    slot.running = false;
                    group.running_count -= 1;
                } else {
                    slot.behavior.tick_or_stop(&mut tick);
                    if slot.behavior.status() != Status::Running {
                        slot.running = false;
                        group.running_count -= 1;
                    }
                }
                if !self.state.effects.is_empty() {
                    let next = start + rel + 1;
                    return self.take_effects_at(if stop {
                        BrainCursor::Stop(next)
                    } else {
                        BrainCursor::Tick(next)
                    });
                }
                Self::apply_pending_memory_clear(&mut self.state, mob);
            }
        }
        Vec::new()
    }

    fn compact(&mut self) {
        self.sensors.shrink_to_fit();
        self.behaviors.shrink_to_fit();
        for group in &mut self.behaviors {
            group.behaviors.shrink_to_fit();
        }
        self.state.activity_requirements.shrink_to_fit();
        self.state.activity_memories_to_erase.shrink_to_fit();
    }

    #[must_use]
    pub const fn is_brain_dead(&self) -> bool {
        self.state.memories.is_empty()
            && self.sensors.is_empty()
            && self.behaviors.is_empty()
            && self.lazy_activity_builder.is_none()
    }

    #[must_use]
    pub fn pack(&self) -> PackedMemories {
        self.state.memories.pack()
    }

    pub fn load_packed(&mut self, packed: &PackedMemories) {
        self.state.memories.load_packed(packed);
    }

    #[must_use]
    pub fn debug_dump(&self) -> BrainDebugDump {
        BrainDebugDump {
            activities: self
                .state
                .active_activities
                .iter()
                .map(|activity| activity.name())
                .collect(),
            behaviors: self
                .behaviors
                .iter()
                .flat_map(|group| &group.behaviors)
                .filter(|slot| slot.running)
                .map(|slot| slot.behavior.debug_string())
                .collect(),
            memories: self.state.memories.debug_lines(),
        }
    }
}

impl fmt::Debug for Brain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.debug_dump(), f)
    }
}

/// The brain's share of vanilla's `DebugBrainDump`: active activities, running behaviors and
/// one line per registered memory, in the formats the debug subscription sends to the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrainDebugDump {
    pub activities: Vec<&'static str>,
    pub behaviors: Vec<String>,
    pub memories: Vec<String>,
}

impl fmt::Display for BrainDebugDump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "active: [{}]", self.activities.join(", "))?;
        writeln!(f, "running: [{}]", self.behaviors.join(", "))?;
        for memory in &self.memories {
            writeln!(f, "  {memory}")?;
        }
        Ok(())
    }
}

pub struct BrainProvider {
    pub memory_types: &'static [MemoryModuleId],
    pub sensor_types: &'static [SensorType],
    pub activities: fn(&dyn Mob) -> Vec<ActivityData>,
}

impl BrainProvider {
    #[must_use]
    pub fn make_brain(&self, mob: &dyn Mob, packed: &PackedMemories) -> Brain {
        let mut brain = Self::empty_brain();
        for id in self.memory_types {
            brain.memories.register(*id);
        }
        let mut rng = mob.get_random();
        for ty in self.sensor_types {
            let sensor = SensorEntry::new(*ty, &mut rng);
            for id in sensor.requires() {
                brain.memories.register(*id);
            }
            brain.sensors.push(sensor);
        }
        for data in (self.activities)(mob) {
            brain.add_activity(data);
        }
        brain.compact();
        brain.load_packed(packed);
        brain.set_core_activities(ActivitySet::single(Activity::Core));
        brain.use_default_activity();
        brain
    }

    #[must_use]
    pub fn make_lazy_brain(
        &self,
        mob: &dyn Mob,
        packed: &PackedMemories,
        extra_memory_mask: u128,
        lazy_metadata: &[LazyActivityMeta<'_>],
        builder: LazyActivityBuilder,
    ) -> Brain {
        let mut brain = Self::empty_brain();
        for id in self.memory_types {
            brain.memories.register(*id);
        }
        brain.memories.register_mask(extra_memory_mask);
        let mut rng = mob.get_random();
        for ty in self.sensor_types {
            let sensor = SensorEntry::new(*ty, &mut rng);
            for id in sensor.requires() {
                brain.memories.register(*id);
            }
            brain.sensors.push(sensor);
        }
        for meta in lazy_metadata {
            brain.register_activity_metadata(
                meta.activity,
                meta.conditions,
                meta.memories_to_erase,
            );
        }
        brain.lazy_activity_builder = Some(builder);
        brain.compact();
        brain.load_packed(packed);
        brain.set_core_activities(ActivitySet::single(Activity::Core));
        brain.use_default_activity();
        brain
    }

    fn empty_brain() -> Brain {
        Brain {
            identity: None,
            state: BrainState {
                core_activities: ActivitySet::default(),
                active_activities: ActivitySet::default(),
                ..BrainState::default()
            },
            sensors: Vec::new(),
            behaviors: Vec::new(),
            lazy_activity_builder: None,
            materialized_activities: ActivitySet::default(),
            next_callback: None,
        }
    }
}
