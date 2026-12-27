use std::sync::{Arc, Weak};

use super::{Controls, Goal};
use crate::entity::EntityBase;
use crate::plugin::api::events::entity::entity_target::TargetReason;

use crate::entity::ai::goal::track_target::TrackTargetGoal;
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::ai::util::goal_utils;
use crate::entity::mob::Mob;
use pumpkin_data::entity::EntityType;

/// A function pointer also covers whole hierarchies, like every raider.
pub type EntityTypeFilter = fn(&'static EntityType) -> bool;

/// A check on a single mob.
pub type MobFilter = fn(&dyn Mob) -> bool;
type FamilyFilter = Box<dyn Fn(&dyn EntityBase) -> bool + Send + Sync>;

pub struct RevengeGoal {
    track_target_goal: TrackTargetGoal,
    target: Option<Weak<dyn EntityBase>>,
    timestamp: i32,
    target_predicate: TargetPredicate,
    ignore_damage_from: Option<EntityTypeFilter>,
    ignore_damage_family: Option<FamilyFilter>,
    alert_others: bool,
    alert_when: Option<MobFilter>,
    alert_same_owner: bool,
    ignore_alert: Option<EntityTypeFilter>,
    alert_only: Option<MobFilter>,
    alert_family: Option<FamilyFilter>,
    alarm_when: Option<MobFilter>,
    continue_while: Option<MobFilter>,
    alert_in_sight: bool,
}

impl RevengeGoal {
    #[must_use]
    pub fn new(check_visibility: bool) -> Self {
        let target_predicate = TargetPredicate::create_attackable()
            .ignore_visibility()
            .ignore_distance_scaling_factor();
        Self {
            track_target_goal: TrackTargetGoal::with_default(check_visibility),
            target: None,
            timestamp: 0,
            target_predicate,
            ignore_damage_from: None,
            ignore_damage_family: None,
            alert_others: false,
            alert_when: None,
            alert_same_owner: false,
            ignore_alert: None,
            alert_only: None,
            alert_family: None,
            alarm_when: None,
            continue_while: None,
            alert_in_sight: false,
        }
    }

    #[must_use]
    pub const fn ignoring(mut self, filter: EntityTypeFilter) -> Self {
        self.ignore_damage_from = Some(filter);
        self
    }

    #[must_use]
    pub const fn alerting_others(mut self) -> Self {
        self.alert_others = true;
        self
    }

    #[must_use]
    pub const fn alerting_others_except(mut self, filter: EntityTypeFilter) -> Self {
        self.alert_others = true;
        self.ignore_alert = Some(filter);
        self
    }

    /// Only mobs passing `filter` can be alerted.
    #[must_use]
    pub const fn alerting_only(mut self, filter: MobFilter) -> Self {
        self.alert_only = Some(filter);
        self
    }

    /// Alert only this logical family instead of the vanilla carrier family.
    /// The predicate is read-only and used inside the same native follow-range search.
    #[must_use]
    pub fn alerting_family(
        mut self,
        accepts: impl Fn(&dyn EntityBase) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.alert_others = true;
        self.alert_family = Some(Box::new(accepts));
        self
    }

    /// Native HurtByTarget for an exact logical animal family. Every age retains its own
    /// grudge, but only a juvenile alerts idle same-owner family members.
    #[must_use]
    pub fn defending_juveniles(
        mut self,
        family: impl Fn(&dyn EntityBase) -> bool + Send + Sync + 'static,
    ) -> Self {
        let family = Arc::new(family);
        let ignored = Arc::clone(&family);
        self.ignore_damage_family = Some(Box::new(move |candidate| ignored(candidate)));
        self.alert_family = Some(Box::new(move |candidate| family(candidate)));
        self.alert_others = true;
        self.alert_when = Some(|mob| {
            if mob.has_logical_breeding() {
                mob.get_entity().age.load(std::sync::atomic::Ordering::Relaxed) < 0
            } else {
                mob.as_ageable().is_some_and(|ageable| ageable.get_age() < 0)
            }
        });
        self.alert_same_owner = true;
        self
    }

    /// While `filter` holds for the mob, being hurt only raises the alarm: the mob alerts
    /// others, then drops the grudge itself.
    #[must_use]
    pub const fn raising_alarm_when(mut self, filter: MobFilter) -> Self {
        self.alarm_when = Some(filter);
        self
    }

    /// Extra condition for keeping the target, e.g. a bee that is still angry.
    #[must_use]
    pub const fn continuing_while(mut self, filter: MobFilter) -> Self {
        self.continue_while = Some(filter);
        self
    }

    /// Others are only alerted while the mob can see the attacker.
    #[must_use]
    pub const fn alerting_in_sight(mut self) -> Self {
        self.alert_in_sight = true;
        self
    }

    /// Wake up nearby mobs of the same kind.
    fn alert_others(&self, mob: &dyn Mob, attacker: &Arc<dyn EntityBase>) {
        if self.alert_in_sight && !mob.has_line_of_sight(attacker.get_entity()) {
            return;
        }
        let nearby = self.alert_family.as_ref().map_or_else(
            || goal_utils::nearby_same_type(mob),
            |accepts| goal_utils::nearby_retaliation_mobs(mob, accepts),
        );
        for other in nearby {
            let other_entity = other.get_entity();
            let Some(other_mob) = other.get_mob() else {
                continue;
            };
            if other_mob.get_mob_entity().get_target().is_some() {
                continue;
            }
            if (self.alert_same_owner || mob.as_tamable().is_some())
                && mob.get_owner_uuid() != other_mob.get_owner_uuid()
            {
                continue;
            }
            if other.is_allied_to(attacker.as_ref()) {
                continue;
            }
            if self.alert_only.is_some_and(|filter| !filter(other_mob)) {
                continue;
            }
            if self
                .ignore_alert
                .is_some_and(|filter| filter(other_entity.entity_type))
            {
                continue;
            }
            other_mob.set_mob_target(
                Some(attacker.clone()),
                TargetReason::TargetAttackedNearbyEntity,
            );
        }
    }
}

impl Goal for RevengeGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let mob_entity = mob.get_mob_entity();
        let living = &mob_entity.living_entity;

        let timestamp = living.get_last_hurt_by_mob_timestamp();
        let Some(attacker) = living.get_last_hurt_by_mob() else {
            return false;
        };
        if timestamp == self.timestamp {
            return false;
        }

        let world = living.entity.world.load();

        // Universal anger is handled by its own goal instead.
        if attacker.get_entity().entity_type == &EntityType::PLAYER
            && world.level_info.load().game_rules.universal_anger
        {
            return false;
        }

        if self
            .ignore_damage_from
            .is_some_and(|filter| filter(attacker.get_entity().entity_type))
            || self
                .ignore_damage_family
                .as_ref()
                .is_some_and(|filter| filter(attacker.as_ref()))
        {
            return false;
        }

        if !self
            .track_target_goal
            .can_track(mob, Some(attacker.as_ref()), &self.target_predicate)
        {
            return false;
        }

        self.target = Some(Arc::downgrade(&attacker));
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.continue_while.is_none_or(|filter| filter(mob))
            && self.track_target_goal.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        let target = self.target.as_ref().and_then(Weak::upgrade);
        self.track_target_goal.start_targeting(
            mob,
            target.clone(),
            TargetReason::TargetAttackedEntity,
        );

        let mob_entity = mob.get_mob_entity();
        // Vanilla `targetMob = mob.getTarget()`: what the event left, not the attacker.
        self.track_target_goal
            .set_target_mob(mob_entity.get_target().as_ref());
        self.timestamp = mob_entity.living_entity.get_last_hurt_by_mob_timestamp();
        self.track_target_goal.max_time_without_visibility = 300;

        let alarm = self.alarm_when.is_some_and(|filter| filter(mob));
        let alert = self.alert_others && self.alert_when.is_none_or(|filter| filter(mob));
        if (alert || alarm)
            && let Some(attacker) = target
            // A logical filter may veto a friendly attacker. Do not relay
            // the alarm before the hurt mob actually accepts that threat.
            && (self.alert_family.is_none()
                || mob_entity.get_target().is_some_and(|actual| {
                    actual.get_entity().entity_id == attacker.get_entity().entity_id
                }))
        {
            self.alert_others(mob, &attacker);
        }

        self.track_target_goal.start(mob);
        if alarm {
            self.track_target_goal.stop(mob);
        }
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        self.track_target_goal.stop(mob);
    }

    fn controls(&self) -> Controls {
        self.track_target_goal.controls()
    }

    fn tick_reach(&self, mob: &dyn Mob, _running: bool) -> Option<super::GoalReach> {
        let mut reach = super::GoalReach::default();
        if self.alert_others || self.alarm_when.is_some() {
            reach.entities = mob
                .get_mob_entity()
                .living_entity
                .get_attribute_value(&pumpkin_data::attributes::Attributes::FOLLOW_RANGE)
                .max(0.0);
        }
        if let Some(target) = self.target.as_ref().and_then(Weak::upgrade) {
            reach.links.push(target.get_entity().entity_id);
        }
        Some(reach)
    }
}

#[cfg(test)]
mod tests {
    use super::RevengeGoal;

    #[test]
    fn juvenile_defense_does_not_modify_ordinary_revenge() {
        let ordinary = RevengeGoal::new(true);
        assert!(!ordinary.alert_others);
        assert!(ordinary.alert_when.is_none());
        assert!(!ordinary.alert_same_owner);
        assert!(ordinary.ignore_damage_family.is_none());

        let family = RevengeGoal::new(true).defending_juveniles(|_| false);
        assert!(family.alert_others);
        assert!(family.alert_when.is_some());
        assert!(family.alert_same_owner);
        assert!(family.ignore_damage_family.is_some());
        assert!(family.alert_family.is_some());
        assert!(family.alarm_when.is_none());
    }
}
