use rand::{Rng, RngExt};

use crate::entity::EntityBase;
use crate::entity::ai::target_predicate::TargetPredicate;

use super::memory::{MemoryModuleId, types};
use super::{BrainTick, VisibilityContext};

pub mod adult;
pub mod armadillo_scare_detected;
pub mod axolotl_attackables;
mod breeze_attackables;
pub mod dummy;
pub mod frog_attackables;
pub mod golem;
pub mod hoglin_specific;
pub mod hurt_by;
pub mod is_in_water;
pub mod nearest_bed;
pub mod nearest_items;
pub mod nearest_living_entities;
pub mod nearest_players;
pub mod piglin_specific;
pub mod secondary_pois;
pub mod tempting;
pub mod villager_babies;
pub mod villager_hostiles;
mod warden_entity;

pub use dummy::DummySensor;
pub use hurt_by::HurtBySensor;
pub use nearest_living_entities::NearestLivingEntitySensor;
pub use nearest_players::PlayerSensor;

pub const DEFAULT_SCAN_RATE: i32 = 20;

pub trait Sensor: Send + Sync {
    fn requires(&self) -> &'static [MemoryModuleId];
    fn do_tick(&mut self, tick: &mut BrainTick<'_>);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SensorType {
    Dummy,
    NearestLivingEntities,
    NearestPlayers,
    HurtBy,
    NearestItems,
    FoodTemptations,
    FrogTemptations,
    NautilusTemptations,
    FrogAttackables,
    IsInWater,
    NearestAdult,
    NearestAdultAnyType,
    NearestBed,
    VillagerBabies,
    VillagerHostiles,
    SecondaryPois,
    GolemDetected,
    AxolotlAttackables,
    ArmadilloScareDetected,
    PiglinSpecific,
    PiglinBruteSpecific,
    HoglinSpecific,
    BreezeAttackEntity,
    WardenEntity,
}

impl SensorType {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dummy => "minecraft:dummy",
            Self::NearestLivingEntities => "minecraft:nearest_living_entities",
            Self::NearestPlayers => "minecraft:nearest_players",
            Self::HurtBy => "minecraft:hurt_by",
            Self::NearestItems => "minecraft:nearest_items",
            Self::FoodTemptations => "minecraft:food_temptations",
            Self::FrogTemptations => "minecraft:frog_temptations",
            Self::NautilusTemptations => "minecraft:nautilus_temptations",
            Self::FrogAttackables => "minecraft:frog_attackables",
            Self::IsInWater => "minecraft:is_in_water",
            Self::NearestAdult => "minecraft:nearest_adult",
            Self::NearestAdultAnyType => "minecraft:nearest_adult_any_type",
            Self::NearestBed => "minecraft:nearest_bed",
            Self::VillagerBabies => "minecraft:villager_babies",
            Self::VillagerHostiles => "minecraft:villager_hostiles",
            Self::SecondaryPois => "minecraft:secondary_pois",
            Self::GolemDetected => "minecraft:golem_detected",
            Self::AxolotlAttackables => "minecraft:axolotl_attackables",
            Self::ArmadilloScareDetected => "minecraft:armadillo_scare_detected",
            Self::PiglinSpecific => "minecraft:piglin_specific_sensor",
            Self::PiglinBruteSpecific => "minecraft:piglin_brute_specific_sensor",
            Self::HoglinSpecific => "minecraft:hoglin_specific_sensor",
            Self::BreezeAttackEntity => "minecraft:breeze_attack_entity_sensor",
            Self::WardenEntity => "minecraft:warden_entity_sensor",
        }
    }

    #[must_use]
    pub const fn scan_rate(self) -> i32 {
        match self {
            Self::Dummy
            | Self::NearestLivingEntities
            | Self::NearestPlayers
            | Self::HurtBy
            | Self::NearestItems
            | Self::FoodTemptations
            | Self::FrogTemptations
            | Self::NautilusTemptations
            | Self::FrogAttackables
            | Self::IsInWater
            | Self::NearestAdult
            | Self::NearestAdultAnyType
            | Self::NearestBed
            | Self::VillagerBabies
            | Self::VillagerHostiles
            | Self::AxolotlAttackables
            | Self::PiglinSpecific
            | Self::PiglinBruteSpecific
            | Self::HoglinSpecific
            | Self::BreezeAttackEntity
            | Self::WardenEntity => DEFAULT_SCAN_RATE,
            Self::ArmadilloScareDetected => 5,
            Self::SecondaryPois => 40,
            Self::GolemDetected => 200,
        }
    }

    #[must_use]
    pub fn requires(self) -> &'static [MemoryModuleId] {
        match self {
            Self::Dummy => DummySensor.requires(),
            Self::NearestLivingEntities => NearestLivingEntitySensor.requires(),
            Self::NearestPlayers => PlayerSensor.requires(),
            Self::HurtBy => HurtBySensor.requires(),
            Self::NearestItems => nearest_items::NearestItemSensor.requires(),
            Self::FoodTemptations => tempting::TemptingSensor::for_animal().requires(),
            Self::FrogTemptations => tempting::TemptingSensor::for_frog().requires(),
            Self::NautilusTemptations => tempting::TemptingSensor::for_nautilus().requires(),
            Self::FrogAttackables => frog_attackables::FrogAttackablesSensor.requires(),
            Self::IsInWater => is_in_water::IsInWaterSensor.requires(),
            Self::NearestAdult => adult::AdultSensor.requires(),
            Self::NearestAdultAnyType => adult::AdultSensorAnyType.requires(),
            Self::NearestBed => nearest_bed::NearestBedSensor::default().requires(),
            Self::VillagerBabies => villager_babies::VillagerBabiesSensor.requires(),
            Self::VillagerHostiles => villager_hostiles::VillagerHostilesSensor.requires(),
            Self::SecondaryPois => secondary_pois::SecondaryPoiSensor.requires(),
            Self::GolemDetected => golem::GolemSensor.requires(),
            Self::AxolotlAttackables => axolotl_attackables::AxolotlAttackablesSensor.requires(),
            Self::ArmadilloScareDetected => {
                armadillo_scare_detected::ArmadilloScareDetectedSensor.requires()
            }
            Self::PiglinSpecific => piglin_specific::PiglinSpecificSensor.requires(),
            Self::PiglinBruteSpecific => piglin_specific::PiglinBruteSpecificSensor.requires(),
            Self::HoglinSpecific => hoglin_specific::HoglinSpecificSensor.requires(),
            Self::WardenEntity => warden_entity::WardenEntitySensor.requires(),
            Self::BreezeAttackEntity => breeze_attackables::BreezeAttackEntitySensor.requires(),
        }
    }

    pub fn create<R: Rng>(self, rng: &mut R) -> SensorEntry {
        SensorEntry::new(self, rng)
    }
}

pub struct SensorEntry {
    ty: SensorType,
    time_to_tick: i16,
    nearest_bed: Option<Box<nearest_bed::NearestBedSensor>>,
}

impl SensorEntry {
    pub fn new<R: Rng>(ty: SensorType, rng: &mut R) -> Self {
        let scan_rate = ty.scan_rate();
        let initial = i16::try_from(rng.random_range(0..scan_rate)).unwrap_or(0);
        Self {
            ty,
            time_to_tick: initial,
            nearest_bed: None,
        }
    }

    #[must_use]
    pub const fn sensor_type(&self) -> SensorType {
        self.ty
    }

    #[must_use]
    pub fn requires(&self) -> &'static [MemoryModuleId] {
        self.ty.requires()
    }

    pub fn tick(&mut self, tick: &mut BrainTick<'_>) {
        self.time_to_tick -= 1;
        if self.time_to_tick <= 0 {
            self.time_to_tick = i16::try_from(self.ty.scan_rate()).unwrap_or(i16::MAX);
            match self.ty {
                SensorType::Dummy => DummySensor.do_tick(tick),
                SensorType::NearestLivingEntities => NearestLivingEntitySensor.do_tick(tick),
                SensorType::NearestPlayers => PlayerSensor.do_tick(tick),
                SensorType::HurtBy => HurtBySensor.do_tick(tick),
                SensorType::NearestItems => nearest_items::NearestItemSensor.do_tick(tick),
                SensorType::FoodTemptations => tempting::TemptingSensor::for_animal().do_tick(tick),
                SensorType::FrogTemptations => tempting::TemptingSensor::for_frog().do_tick(tick),
                SensorType::NautilusTemptations => {
                    tempting::TemptingSensor::for_nautilus().do_tick(tick);
                }
                SensorType::FrogAttackables => {
                    frog_attackables::FrogAttackablesSensor.do_tick(tick);
                }
                SensorType::IsInWater => is_in_water::IsInWaterSensor.do_tick(tick),
                SensorType::NearestAdult => adult::AdultSensor.do_tick(tick),
                SensorType::NearestAdultAnyType => adult::AdultSensorAnyType.do_tick(tick),
                SensorType::PiglinSpecific => piglin_specific::PiglinSpecificSensor.do_tick(tick),
                SensorType::PiglinBruteSpecific => {
                    piglin_specific::PiglinBruteSpecificSensor.do_tick(tick);
                }
                SensorType::HoglinSpecific => hoglin_specific::HoglinSpecificSensor.do_tick(tick),
                SensorType::WardenEntity => warden_entity::WardenEntitySensor.do_tick(tick),
                SensorType::BreezeAttackEntity => {
                    breeze_attackables::BreezeAttackEntitySensor.do_tick(tick);
                }
                SensorType::NearestBed => self
                    .nearest_bed
                    .get_or_insert_with(Box::default)
                    .do_tick(tick),
                SensorType::VillagerBabies => villager_babies::VillagerBabiesSensor.do_tick(tick),
                SensorType::VillagerHostiles => {
                    villager_hostiles::VillagerHostilesSensor.do_tick(tick);
                }
                SensorType::SecondaryPois => secondary_pois::SecondaryPoiSensor.do_tick(tick),
                SensorType::GolemDetected => golem::GolemSensor.do_tick(tick),
                SensorType::AxolotlAttackables => {
                    axolotl_attackables::AxolotlAttackablesSensor.do_tick(tick);
                }
                SensorType::ArmadilloScareDetected => {
                    armadillo_scare_detected::ArmadilloScareDetectedSensor.do_tick(tick);
                }
            }
        }
    }
}

fn is_living_alive(entity: &dyn EntityBase) -> bool {
    entity
        .get_living_entity()
        .is_some_and(|living| living.entity.is_alive() && !living.is_dead_or_dying())
}

fn is_current_attack_target(ctx: &VisibilityContext<'_>, target: &dyn EntityBase) -> bool {
    ctx.state
        .get(types::ATTACK_TARGET)
        .is_some_and(|current| current.get_entity().entity_id == target.get_entity().entity_id)
}

// Vanilla's `ignoreInvisibilityTesting` drops the visibility-percent range scaling, which is
// `use_distance_scaling_factor` here, not the line of sight check.
fn targeting_predicate(
    ctx: &VisibilityContext<'_>,
    target: &dyn EntityBase,
    attackable: bool,
) -> TargetPredicate {
    let predicate = if attackable {
        TargetPredicate::create_attackable()
    } else {
        TargetPredicate::create_non_attackable()
    }
    .set_base_max_distance(ctx.follow_range);
    if is_current_attack_target(ctx, target) {
        predicate.ignore_distance_scaling_factor()
    } else {
        predicate
    }
}

#[must_use]
pub fn is_entity_targetable(ctx: &VisibilityContext<'_>, target: &dyn EntityBase) -> bool {
    targeting_predicate(ctx, target, false).test(ctx.world, Some(ctx.mob), target)
}

#[must_use]
pub fn is_entity_attackable(ctx: &VisibilityContext<'_>, target: &dyn EntityBase) -> bool {
    targeting_predicate(ctx, target, true).test_with_alliance(
        ctx.world,
        Some(ctx.mob),
        target,
        |tester, target| is_allied(ctx, tester, target),
    )
}

fn is_allied(
    ctx: &VisibilityContext<'_>,
    tester: &dyn EntityBase,
    target: &dyn EntityBase,
) -> bool {
    tester.get_entity().entity_id == target.get_entity().entity_id
        || ctx
            .mob
            .mob_considers_entity_as_ally(target, Some(ctx.state))
            .unwrap_or_else(|| tester.considers_entity_as_ally(target))
        || target.considers_entity_as_ally(tester)
}

#[must_use]
pub fn is_entity_attackable_ignoring_line_of_sight(
    ctx: &VisibilityContext<'_>,
    target: &dyn EntityBase,
) -> bool {
    targeting_predicate(ctx, target, true)
        .ignore_visibility()
        .test_with_alliance(ctx.world, Some(ctx.mob), target, |tester, target| {
            is_allied(ctx, tester, target)
        })
}

pub fn remember_positives<T>(
    invocations: i32,
    predicate: impl Fn(&T) -> bool,
) -> impl FnMut(&T) -> bool {
    let mut positives_left = 0;
    move |value| {
        if predicate(value) {
            positives_left = invocations;
            true
        } else {
            positives_left -= 1;
            positives_left >= 0
        }
    }
}
