use super::{
    Advancement, AdvancementCondition, AdvancementCriterion, BredAnimalsCondition, EntityCondition,
};
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Mutex, PoisonError};

/// The built-in advancement families a registered logical mob participates in.
#[derive(Clone, Copy, Default)]
pub struct MobAdvancementMembership {
    pub monster_hunter: bool,
    pub two_by_two: bool,
}

type Pending = BTreeMap<&'static str, MobAdvancementMembership>;
static MEMBERSHIPS: Mutex<Option<Pending>> = Mutex::new(Some(BTreeMap::new()));

/// Registers a logical mob before the built-in advancements are first read.
/// Returns false for vanilla names, duplicate or late registration.
pub fn register_mob_advancement_membership(
    kind: &'static str,
    membership: MobAdvancementMembership,
) -> bool {
    if !(membership.monster_hunter || membership.two_by_two)
        || !kind.split_once(':').is_some_and(|(namespace, path)| {
            !namespace.is_empty() && namespace != "minecraft" && !path.is_empty()
        })
    {
        return false;
    }
    let mut pending = MEMBERSHIPS.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(Entry::Vacant(entry)) = pending.as_mut().map(|members| members.entry(kind)) else {
        return false;
    };
    entry.insert(membership);
    true
}

pub(crate) fn take_mob_advancement_memberships() -> Pending {
    MEMBERSHIPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .unwrap_or_default()
}

/// Produce the shared copy used by the native trigger index, commands, and client tree.
pub(crate) fn extend_mob_advancement(advancement: &mut Advancement, members: &Pending) {
    if members.is_empty() || advancement.id.namespace() != "minecraft" {
        return;
    }
    let (breeding, alternatives) = match advancement.id.path() {
        "adventure/kill_a_mob" if advancement.requirements.len() == 1 => (false, true),
        "adventure/kill_all_mobs" => (false, false),
        "husbandry/bred_all_animals" => (true, false),
        _ => return,
    };
    let mut additions = Vec::new();
    for (&kind, membership) in members {
        if !(if breeding {
            membership.two_by_two
        } else {
            membership.monster_hunter
        }) || advancement.get_criterion(kind).is_some()
        {
            continue;
        }
        let entity = EntityCondition {
            entity_type: Some(kind),
            ..EntityCondition::default()
        };
        let (trigger, conditions) = if breeding {
            let condition = Box::leak(Box::new(BredAnimalsCondition {
                child: Some(entity),
                ..BredAnimalsCondition::default()
            }));
            (
                "minecraft:bred_animals",
                AdvancementCondition::BredAnimals(condition),
            )
        } else {
            (
                "minecraft:player_killed_entity",
                AdvancementCondition::PlayerKilledEntity(Box::leak(Box::new(entity))),
            )
        };
        additions.push(AdvancementCriterion {
            name: kind,
            trigger,
            conditions,
        });
    }
    if additions.is_empty() {
        return;
    }
    let mut criteria = advancement.criteria_definitions.to_vec();
    let mut requirements = advancement.requirements.to_vec();
    if alternatives {
        let mut group = requirements[0].to_vec();
        group.extend(additions.iter().map(|criterion| criterion.name));
        requirements[0] = Box::leak(group.into_boxed_slice());
    } else {
        for criterion in &additions {
            let required: &'static [&'static str] = Box::leak(Box::new([criterion.name]));
            requirements.push(required);
        }
    }
    criteria.extend(additions);
    advancement.criteria_definitions = Box::leak(criteria.into_boxed_slice());
    advancement.requirements = Box::leak(requirements.into_boxed_slice());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monster_or_and_required_kill_and_child_rules_keep_vanilla_groups() {
        let members = Pending::from([
            (
                "demo:guard",
                MobAdvancementMembership {
                    monster_hunter: true,
                    two_by_two: false,
                },
            ),
            (
                "demo:pet",
                MobAdvancementMembership {
                    monster_hunter: true,
                    two_by_two: true,
                },
            ),
        ]);
        for (path, alternatives, breeding) in [
            ("minecraft:adventure/kill_a_mob", true, false),
            ("minecraft:adventure/kill_all_mobs", false, false),
            ("minecraft:husbandry/bred_all_animals", false, true),
        ] {
            let original = Advancement::from_minecraft_name(path).unwrap();
            let mut patched = original.clone();
            extend_mob_advancement(&mut patched, &members);
            extend_mob_advancement(&mut patched, &members);
            assert_eq!(patched.id, original.id);
            assert_eq!(patched.parent, original.parent);
            assert_eq!(patched.send_telemetry, original.send_telemetry);
            assert_eq!(
                &patched.criteria_definitions[..original.criteria_definitions.len()],
                original.criteria_definitions
            );
            if alternatives {
                assert_eq!(patched.requirements.len(), 1);
                assert!(patched.requirements[0].starts_with(original.requirements[0]));
                assert!(patched.requirements[0].ends_with(&["demo:guard", "demo:pet"]));
            } else {
                assert!(patched.requirements.starts_with(original.requirements));
                let end: &[&[&str]] = if breeding {
                    &[&["demo:pet"]]
                } else {
                    &[&["demo:guard"], &["demo:pet"]]
                };
                assert!(patched.requirements.ends_with(end));
            }
            let condition = patched.get_criterion("demo:pet").unwrap().conditions;
            if breeding {
                assert!(patched.get_criterion("demo:guard").is_none());
                assert!(
                    matches!(condition, AdvancementCondition::BredAnimals(v) if v.child.and_then(|c| c.entity_type) == Some("demo:pet") && v.parent.is_none() && v.partner.is_none())
                );
            } else {
                assert!(
                    matches!(condition, AdvancementCondition::PlayerKilledEntity(v) if v.entity_type == Some("demo:pet"))
                );
            }
        }
    }
}
