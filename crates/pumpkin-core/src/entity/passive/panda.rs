use std::sync::{
    Arc, PoisonError, Weak,
    atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering},
};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::BlockState;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::entity::EntityType;
use pumpkin_data::entity_variant::PandaGene;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::Sound;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::GameMode;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;

use crate::entity::{
    Entity, EntityBase,
    ageable::{AgeableData, AgeableMob},
    ai::{
        behavior::fleeing::{self, Flee},
        goal::{
            avoid_entity::not_spectator,
            escape_danger::EscapeDangerGoal,
            follow_parent::FollowParentGoal,
            look_around::RandomLookAroundGoal,
            look_at_entity::{LookAtEntityGoal, LookTargetSlot},
            swim::SwimGoal,
            tempt::TemptGoal,
            wander_around::WanderAroundGoal,
        },
        target_match::TargetMatch,
    },
    item::ItemEntity,
    mob::{
        Mob, MobEntity,
        spawn::{EntitySpawnReason, SpawnGroupData},
    },
    passive::animal::Animal,
    player::Player,
};
use crate::plugin::api::events::entity::entity_drop_item::EntityDropItemEvent;
use crate::world::World;
use goals::{PandaBreedGoal, PandaGoal, PandaSitGoal, attack_goal, hurt_by_target_goal};
use lie_on_back::PandaLieOnBackGoal;
use move_control::PandaMoveControl;
use roll::PandaRollGoal;
use sneeze::PandaSneezeGoal;

mod goals;
mod lie_on_back;
mod move_control;
mod roll;
mod sneeze;

/// Vanilla `PandaAvoidGoal` x2: a worried panda keeps clear of players and monsters.
const PANDA_FLEES: &[Flee] = &[
    Flee::new(6, TargetMatch::Type(&EntityType::PLAYER), 8.0, 2.0, 2.0)
        .when(is_worried_and_can_perform_action)
        .matching(not_spectator),
    Flee::new(6, TargetMatch::Monster, 4.0, 2.0, 2.0)
        .when(is_worried_and_can_perform_action)
        .matching(not_spectator),
];

/// Vanilla `Mob.rotlerp`: moves `from` towards `to` by at most `max` degrees and leaves the
/// result signed. `MoveControl::rotlerp` wraps into 0 to 360 instead, which would turn a pitch
/// of -45 into 315 and `set_pitch` would clamp that to +90.
fn rotlerp(from: f32, to: f32, max: f32) -> f32 {
    from + pumpkin_util::math::wrap_degrees(to - from).clamp(-max, max)
}

pub const FLAG_SNEEZE: u8 = 2;
pub const FLAG_ROLL: u8 = 4;
pub const FLAG_SIT: u8 = 8;
pub const FLAG_ON_BACK: u8 = 16;

/// Speed modifier of vanilla's `PandaAttackGoal`.
const ATTACK_SPEED_MODIFIER: f64 = 1.2;
/// Vanilla `Panda.TOTAL_UNHAPPY_TIME`: ticks a panda sulks when there is no bamboo to breed near.
const TOTAL_UNHAPPY_TIME: i32 = 32;
/// Unhappy counter values at which the panda whines about the missing bamboo.
const UNHAPPY_SOUND_TICKS: [i32; 2] = [29, 14];
/// Vanilla turns the panda to its target by up to this many degrees per axis while it sulks.
const UNHAPPY_LOOK_ANGLE: f32 = 90.0;
/// Vanilla `isThundering` needs the thunder level above this.
const THUNDERING_LEVEL: f32 = 0.9;

/// A sitting panda that holds an item starts to eat with a chance of 1 in this many per tick.
const EATING_START_ODDS: i32 = 80;
/// Once the eat counter is above this, each tick has 1 chance in `EATING_STOP_ODDS` to end the meal.
const EATING_MIN_TICKS_BEFORE_STOP: i32 = 80;
const EATING_STOP_ODDS: i32 = 20;
/// A meal that ends with the eat counter above this finishes the held item.
const EATING_MIN_TICKS_TO_FINISH_ITEM: i32 = 100;
/// The eat sound and the client's item particles come every this many ticks of the eat counter.
const EATING_EFFECT_INTERVAL: i32 = 5;

const GENE_RANDOM_BOUND: i32 = 16;
const MUTATION_CHANCE: i32 = 32;
const WEAK_MAX_HEALTH: f32 = 10.0;
const LAZY_MOVEMENT_SPEED: f32 = 0.07;

/// A recessive main gene only shows when the hidden gene is the same one.
fn get_variant_from_genes(main_gene: PandaGene, hidden_gene: PandaGene) -> PandaGene {
    if main_gene.recessive() && main_gene != hidden_gene {
        PandaGene::Normal
    } else {
        main_gene
    }
}

/// `next_int(bound)` stands for vanilla's `RandomSource.nextInt`.
fn get_random_gene(mut next_int: impl FnMut(i32) -> i32) -> PandaGene {
    match next_int(GENE_RANDOM_BOUND) {
        0 => PandaGene::Lazy,
        1 => PandaGene::Worried,
        2 => PandaGene::Playful,
        4 => PandaGene::Aggressive,
        3 | 5..=8 => PandaGene::Weak,
        9 | 10 => PandaGene::Brown,
        _ => PandaGene::Normal,
    }
}

fn next_boolean(next_int: &mut impl FnMut(i32) -> i32) -> bool {
    next_int(2) != 0
}

/// Vanilla `getOneOfGenesRandomly` for a panda's (main, hidden) genes.
fn get_one_of_genes_randomly(
    genes: (PandaGene, PandaGene),
    next_int: &mut impl FnMut(i32) -> i32,
) -> PandaGene {
    if next_boolean(next_int) {
        genes.0
    } else {
        genes.1
    }
}

/// Vanilla `setGeneFromParents`: the (main, hidden) genes of a foal of two pandas.
fn genes_from_parents(
    parent1: (PandaGene, PandaGene),
    parent2: (PandaGene, PandaGene),
    mut next_int: impl FnMut(i32) -> i32,
) -> (PandaGene, PandaGene) {
    let (first, second) = if next_boolean(&mut next_int) {
        (parent1, parent2)
    } else {
        (parent2, parent1)
    };
    let mut main_gene = get_one_of_genes_randomly(first, &mut next_int);
    let mut hidden_gene = get_one_of_genes_randomly(second, &mut next_int);
    if next_int(MUTATION_CHANCE) == 0 {
        main_gene = get_random_gene(&mut next_int);
    }
    if next_int(MUTATION_CHANCE) == 0 {
        hidden_gene = get_random_gene(&mut next_int);
    }
    (main_gene, hidden_gene)
}

/// The panda behind a goal's mob.
fn as_panda(mob: &dyn Mob) -> Option<&PandaEntity> {
    mob.cast_any().downcast_ref::<PandaEntity>()
}

/// Whether a worried panda may flee: vanilla `PandaAvoidGoal.canUse` before the avoid check.
fn is_worried_and_can_perform_action(mob: &dyn Mob) -> bool {
    as_panda(mob).is_some_and(|panda| panda.is_worried() && panda.can_perform_action())
}

/// Vanilla `Level.isThundering`, without the check that the dimension has weather.
fn is_thundering(world: &World) -> bool {
    let weather = world.weather.lock().unwrap_or_else(PoisonError::into_inner);
    weather.thunder_level * weather.rain_level > THUNDERING_LEVEL
}

pub struct PandaEntity {
    pub mob_entity: MobEntity,
    pub ageable_data: AgeableData,
    pub main_gene: AtomicCell<PandaGene>,
    pub hidden_gene: AtomicCell<PandaGene>,
    pub flags: AtomicU8,
    pub eat_counter: AtomicI32,
    pub sneeze_counter: AtomicI32,
    pub unhappy_counter: AtomicI32,
    /// Vanilla `rollCounter`: the step of the roll in progress.
    roll_counter: AtomicI32,
    /// Vanilla `rollDelta`: the horizontal push the roll keeps up.
    roll_delta: AtomicCell<Vector3<f64>>,
    got_bamboo: AtomicBool,
    did_bite: AtomicBool,
}

impl PandaEntity {
    /// Vanilla `Panda` constructor: registers the goals and swaps in the panda move control.
    pub fn new(entity: Entity) -> Arc<Self> {
        let mut mob_entity = MobEntity::new(entity);
        *mob_entity
            .move_control
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = Box::new(PandaMoveControl::default());
        mob_entity.set_can_pick_up_loot(true);
        let panda = Self {
            mob_entity,
            ageable_data: AgeableData::default(),
            main_gene: AtomicCell::new(PandaGene::Normal),
            hidden_gene: AtomicCell::new(PandaGene::Normal),
            flags: AtomicU8::new(0),
            eat_counter: AtomicI32::new(0),
            sneeze_counter: AtomicI32::new(0),
            unhappy_counter: AtomicI32::new(0),
            roll_counter: AtomicI32::new(0),
            roll_delta: AtomicCell::new(Vector3::new(0.0, 0.0, 0.0)),
            got_bamboo: AtomicBool::new(false),
            did_bite: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(panda);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;
            let look_target = Arc::new(LookTargetSlot::default());

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(
                2,
                EscapeDangerGoal::new(2.0)
                    .with_panic_tag(|_| &tag::DamageType::MINECRAFT_PANIC_ENVIRONMENTAL_CAUSES)
                    .giving_up_when(|mob| as_panda(mob).is_some_and(Self::is_sitting)),
            );
            goal_selector.add_goal(2, Box::new(PandaBreedGoal::new(1.0, look_target.clone())));
            goal_selector.add_goal(3, Box::new(attack_goal(ATTACK_SPEED_MODIFIER)));
            goal_selector.add_goal(
                4,
                Box::new(TemptGoal::with_tag(
                    1.0,
                    &tag::Item::MINECRAFT_PANDA_FOOD,
                    false,
                )),
            );
            fleeing::apply(goal_selector, PANDA_FLEES);
            goal_selector.add_goal(7, Box::new(PandaSitGoal::default()));
            goal_selector.add_goal(8, Box::new(PandaSneezeGoal));
            goal_selector.add_goal(8, Box::new(PandaLieOnBackGoal::default()));
            goal_selector.add_goal(
                9,
                Box::new(PandaGoal::new(
                    (*LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0))
                        .with_target_slot(look_target),
                    Self::can_perform_action,
                )),
            );
            goal_selector.add_goal(10, Box::new(RandomLookAroundGoal::default()));
            goal_selector.add_goal(12, Box::new(PandaRollGoal));
            goal_selector.add_goal(13, Box::new(FollowParentGoal::new(1.25)));
            goal_selector.add_goal(14, Box::new(WanderAroundGoal::water_avoiding(1.0)));

            mob_arc
                .mob_entity
                .target_selector
                .add_goal(1, Box::new(hurt_by_target_goal()));
        };

        mob_arc
    }

    #[must_use]
    pub fn get_main_gene(&self) -> PandaGene {
        self.main_gene.load()
    }

    pub fn set_main_gene(&self, gene: PandaGene) {
        self.main_gene.store(gene);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::MAIN_GENE_ID,
            gene.id() as i8,
        );
    }

    #[must_use]
    pub fn get_hidden_gene(&self) -> PandaGene {
        self.hidden_gene.load()
    }

    pub fn set_hidden_gene(&self, gene: PandaGene) {
        self.hidden_gene.store(gene);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::HIDDEN_GENE_ID,
            gene.id() as i8,
        );
    }

    #[must_use]
    pub fn get_variant(&self) -> PandaGene {
        get_variant_from_genes(self.get_main_gene(), self.get_hidden_gene())
    }

    #[must_use]
    pub fn is_lazy(&self) -> bool {
        self.get_variant() == PandaGene::Lazy
    }

    #[must_use]
    pub fn is_worried(&self) -> bool {
        self.get_variant() == PandaGene::Worried
    }

    #[must_use]
    pub fn is_playful(&self) -> bool {
        self.get_variant() == PandaGene::Playful
    }

    #[must_use]
    pub fn is_brown(&self) -> bool {
        self.get_variant() == PandaGene::Brown
    }

    #[must_use]
    pub fn is_weak(&self) -> bool {
        self.get_variant() == PandaGene::Weak
    }

    #[must_use]
    pub fn is_aggressive(&self) -> bool {
        self.get_variant() == PandaGene::Aggressive
    }

    pub fn set_attributes(&self) {
        let living = &self.mob_entity.living_entity;
        if self.is_weak() {
            living.set_max_health(WEAK_MAX_HEALTH);
        }
        if self.is_lazy() {
            living.set_attribute_base(&Attributes::MOVEMENT_SPEED, f64::from(LAZY_MOVEMENT_SPEED));
        }
    }

    pub fn set_gene_from_parents(&self, parent1: &Self, parent2: &Self) {
        let mut rng = self.get_random();
        let (main_gene, hidden_gene) = genes_from_parents(
            (parent1.get_main_gene(), parent1.get_hidden_gene()),
            (parent2.get_main_gene(), parent2.get_hidden_gene()),
            |bound| rng.random_range(0..bound),
        );
        self.set_main_gene(main_gene);
        self.set_hidden_gene(hidden_gene);
    }

    #[must_use]
    pub fn has_flag(&self, flag: u8) -> bool {
        (self.flags.load(Ordering::Relaxed) & flag) != 0
    }

    pub fn set_flag(&self, flag: u8, val: bool) {
        let current = self.flags.load(Ordering::Relaxed);
        let new_flags = if val { current | flag } else { current & !flag };
        self.flags.store(new_flags, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::DATA_ID_FLAGS,
            new_flags as i8,
        );
    }

    #[must_use]
    pub fn is_sneezing(&self) -> bool {
        self.has_flag(FLAG_SNEEZE)
    }

    #[must_use]
    pub fn is_sitting(&self) -> bool {
        self.has_flag(FLAG_SIT)
    }

    pub fn set_sitting(&self, val: bool) {
        self.set_flag(FLAG_SIT, val);
    }

    /// Vanilla `Mob.lookAt(entity, yMax, xMax)`: unlike the look control it turns the body at once.
    fn turn_towards(&self, target: &Arc<dyn EntityBase>, max_yaw: f32, max_pitch: f32) {
        let entity = self.get_entity();
        let pos = entity.pos.load();
        let target_entity = target.get_entity();
        let target_pos = target_entity.pos.load();
        let xd = target_pos.x - pos.x;
        let zd = target_pos.z - pos.z;
        let yd = if target.get_living_entity().is_some() {
            target_entity.get_eye_y() - entity.get_eye_y()
        } else {
            let bounding_box = target_entity.bounding_box.load();
            f64::midpoint(bounding_box.min.y, bounding_box.max.y) - entity.get_eye_y()
        };
        let y_rot_d = (zd.atan2(xd).to_degrees() as f32) - 90.0;
        let x_rot_d = -(yd.atan2(xd.hypot(zd)).to_degrees() as f32);
        entity.set_pitch(rotlerp(entity.pitch.load(), x_rot_d, max_pitch));
        entity
            .yaw
            .store(rotlerp(entity.yaw.load(), y_rot_d, max_yaw));
    }

    #[must_use]
    pub fn is_on_back(&self) -> bool {
        self.has_flag(FLAG_ON_BACK)
    }

    pub fn set_on_back(&self, val: bool) {
        self.set_flag(FLAG_ON_BACK, val);
    }

    #[must_use]
    pub fn is_rolling(&self) -> bool {
        self.has_flag(FLAG_ROLL)
    }

    pub fn set_rolling(&self, val: bool) {
        self.set_flag(FLAG_ROLL, val);
    }

    #[must_use]
    pub fn get_unhappy_counter(&self) -> i32 {
        self.unhappy_counter.load(Ordering::Relaxed)
    }

    pub fn set_unhappy_counter(&self, value: i32) {
        self.unhappy_counter.store(value, Ordering::Relaxed);
        self.get_entity().set_synced_data(
            pumpkin_data::tracked_data::panda::UNHAPPY_COUNTER,
            VarInt(value),
        );
    }

    #[must_use]
    pub fn is_eating(&self) -> bool {
        self.get_eat_counter() > 0
    }

    #[must_use]
    fn get_eat_counter(&self) -> i32 {
        self.eat_counter.load(Ordering::Relaxed)
    }

    /// Vanilla `setEatCounter`: also synched, the client counts item particles from it.
    fn set_eat_counter(&self, value: i32) {
        self.eat_counter.store(value, Ordering::Relaxed);
        self.get_entity().set_synced_data(
            pumpkin_data::tracked_data::panda::EAT_COUNTER,
            VarInt(value),
        );
    }

    pub fn eat(&self, value: bool) {
        self.set_eat_counter(i32::from(value));
    }

    fn main_hand_item(&self) -> ItemStack {
        self.mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&EquipmentSlot::MAIN_HAND)
    }

    /// Whether the main hand holds anything: vanilla `!getItemBySlot(MAINHAND).isEmpty()`.
    #[must_use]
    pub fn is_holding_item(&self) -> bool {
        !self.mob_entity.is_slot_empty(&EquipmentSlot::MAIN_HAND)
    }

    /// Vanilla `setItemSlot(MAINHAND, stack)`: tells the tracking clients and returns what was held.
    fn set_main_hand_item(&self, stack: ItemStack) -> ItemStack {
        self.mob_entity
            .set_item_slot(&EquipmentSlot::MAIN_HAND, stack)
    }

    /// A plugin can cancel the drop through `EntityDropItemEvent`, and the panda then keeps what it holds.
    pub fn drop_main_hand_item(&self) -> bool {
        self.drop_main_hand_item_if(|held| self.plugin_allows_drop(held))
    }

    /// `drop_main_hand_item` with the plugin decision passed in.
    fn drop_main_hand_item_if(&self, allowed: impl FnOnce(&ItemStack) -> bool) -> bool {
        let held = self.main_hand_item();
        if held.is_empty() {
            return false;
        }
        if allowed(&held) {
            let held = self.set_main_hand_item(ItemStack::EMPTY.clone());
            self.get_entity().spawn_at_location(held);
        }
        true
    }

    fn spawn_stack_at_feet(&self, stack: ItemStack) -> bool {
        if stack.is_empty() || !self.plugin_allows_drop(&stack) {
            return false;
        }
        self.get_entity().spawn_at_location(stack);
        true
    }

    /// Fires `EntityDropItemEvent` for a drop at the panda's feet; false when a plugin cancelled it.
    fn plugin_allows_drop(&self, stack: &ItemStack) -> bool {
        let entity = self.get_entity();
        let mut drop_event = EntityDropItemEvent::new(
            entity.entity_id,
            format!("minecraft:{}", stack.item.registry_key),
            stack.item_count,
        );
        if let Some(server) = entity.world.load().server.upgrade() {
            drop_event = server.plugin_manager.fire_blocking(&server, drop_event);
        }
        !drop_event.cancelled
    }

    /// Vanilla `tryToSit`: out of the water the panda stops walking and sits down.
    pub fn try_to_sit(&self) {
        if self.get_entity().is_in_water() {
            return;
        }
        let living = &self.mob_entity.living_entity;
        let input = living.movement_input.load();
        living
            .movement_input
            .store(Vector3::new(input.x, input.y, 0.0));
        self.mob_entity.steered().navigator().stop();
        self.set_sitting(true);
    }

    /// Vanilla `handleEating` with `next_int(bound)` standing for `RandomSource.nextInt`. The client
    /// makes the item particles from the synched eat counter, so none are sent.
    fn handle_eating_with(&self, mut next_int: impl FnMut(i32) -> i32) {
        let holds_item = self.is_holding_item();
        if !self.is_eating()
            && self.is_sitting()
            && !self.is_scared()
            && holds_item
            && next_int(EATING_START_ODDS) == 1
        {
            self.eat(true);
        } else if !holds_item || !self.is_sitting() {
            self.eat(false);
        }
        if !self.is_eating() {
            return;
        }

        let counter = self.get_eat_counter();
        if counter % EATING_EFFECT_INTERVAL == 0 {
            let mut rng = self.get_random();
            let volume = 0.5 + 0.5 * f32::from(rng.random_range(0i8..2));
            let pitch = (rng.random::<f32>() - rng.random::<f32>()).mul_add(0.2, 1.0);
            self.play_entity_sound(Sound::EntityPandaEat, volume, pitch);
        }
        if counter > EATING_MIN_TICKS_BEFORE_STOP && next_int(EATING_STOP_ODDS) == 1 {
            if counter > EATING_MIN_TICKS_TO_FINISH_ITEM
                && self
                    .main_hand_item()
                    .item
                    .has_tag(&tag::Item::MINECRAFT_PANDA_EATS_FROM_GROUND)
            {
                self.set_main_hand_item(ItemStack::EMPTY.clone());
                let entity = self.get_entity();
                entity.emit_own_game_event(self, GameEvent::Eat);
                self.set_sitting(false);
            }
            self.eat(false);
            return;
        }
        self.set_eat_counter(counter + 1);
    }

    fn handle_eating(&self) {
        let mut rng = self.get_random();
        self.handle_eating_with(|bound| rng.random_range(0..bound));
    }

    /// Vanilla `isScared`: a worried panda during a thunderstorm.
    #[must_use]
    pub fn is_scared(&self) -> bool {
        self.is_worried() && is_thundering(&self.get_entity().world.load())
    }

    /// The last branch of vanilla `Panda.mobInteract` for food: it drops what the panda held (unless the
    /// player has infinite materials) and a plugin that cancels that drop leaves everything as it was.
    fn sit_and_eat(&self, item_stack: &mut ItemStack, gamemode: GameMode) -> bool {
        if self.is_baby() || self.is_sitting() || self.get_entity().is_in_water() {
            return false;
        }
        if gamemode != GameMode::Creative && self.drop_main_hand_item() && self.is_holding_item() {
            return false;
        }
        self.try_to_sit();
        self.eat(true);
        self.set_main_hand_item(ItemStack::new(1, item_stack.item));
        item_stack.decrement_unless_creative(gamemode, 1);
        true
    }

    fn ground_items_to_eat(&self, range: f64) -> Vec<Arc<dyn EntityBase>> {
        let entity = self.get_entity();
        let area = entity.bounding_box.load().expand(range, range, range);
        let mut items = Vec::new();
        entity.world.load().visit_entities_of_type_at_box(
            &area,
            |ty| ty == &pumpkin_data::entity::EntityType::ITEM,
            |candidate| {
                if candidate.get_item_entity().is_some_and(can_pick_up_and_eat) {
                    items.push(candidate);
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        items
    }

    /// Vanilla `canPerformAction`: the panda is free to walk, attack, flee and look around.
    #[must_use]
    pub fn can_perform_action(&self) -> bool {
        !self.is_on_back()
            && !self.is_scared()
            && !self.is_eating()
            && !self.is_rolling()
            && !self.is_sitting()
    }
}

/// Vanilla `Panda.canPickUpAndEat`: an item entity that is still there, can be picked up and
/// holds something from `#minecraft:panda_eats_from_ground`.
fn can_pick_up_and_eat(item: &ItemEntity) -> bool {
    item.get_item_stack()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .item
        .has_tag(&tag::Item::MINECRAFT_PANDA_EATS_FROM_GROUND)
        && item.get_entity().is_alive()
        && item.get_pickup_delay() == 0
}

impl AgeableMob for PandaEntity {
    fn get_ageable_data(&self) -> &AgeableData {
        &self.ageable_data
    }

    fn default_baby_spawn_chance(&self) -> f32 {
        crate::entity::ageable::PANDA_BABY_SPAWN_CHANCE
    }
}

impl Animal for PandaEntity {
    fn is_food(&self, item_stack: &ItemStack) -> bool {
        item_stack.item.has_tag(&tag::Item::MINECRAFT_PANDA_FOOD)
    }

    fn get_breed_offspring(&self, partner: &dyn EntityBase) -> Arc<dyn EntityBase> {
        let entity = self.get_entity();
        let baby = Self::new(Entity::new(
            entity.world.load_full(),
            entity.pos.load(),
            &EntityType::PANDA,
        ));
        if let Some(partner) = partner.cast_any().downcast_ref::<Self>() {
            baby.set_gene_from_parents(self, partner);
        }
        baby.set_attributes();
        baby
    }
}

impl Mob for PandaEntity {
    fn can_dispenser_equip_into_slot(
        &self,
        slot: &pumpkin_data::data_component_impl::EquipmentSlot,
    ) -> bool {
        *slot == pumpkin_data::data_component_impl::EquipmentSlot::MAIN_HAND
            && self.mob_entity.can_pick_up_loot()
    }

    /// Vanilla `Panda.pickUpItem`: a panda with an empty mouth takes a whole stack of an item it
    /// eats from the ground, and the item is dropped for sure when the panda is killed.
    /// `Mob.wantsToPickUp` is not overridden, so the item filter lives here, as in vanilla.
    fn pick_up_item(&self, item: &ItemEntity) {
        if self.is_holding_item() || !can_pick_up_and_eat(item) {
            return;
        }
        let stack = item
            .get_item_stack()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let count = stack.item_count;
        let living = &self.mob_entity.living_entity;
        if !living.pickup(item.get_entity(), u32::from(count)) {
            return;
        }
        living.on_item_pickup(item, &stack);
        let taken = std::mem::replace(
            &mut *item
                .get_item_stack()
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            ItemStack::EMPTY.clone(),
        );
        self.mob_entity
            .set_item_slot_and_drop_when_killed(&EquipmentSlot::MAIN_HAND, taken);
        item.get_entity().remove();
    }

    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.play_entity_sound(Sound::EntityPandaStep, 0.15, 1.0);
    }

    fn can_be_leashed(&self) -> bool {
        false
    }

    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(if self.is_aggressive() {
            Sound::EntityPandaAggressiveAmbient
        } else if self.is_worried() {
            Sound::EntityPandaWorriedAmbient
        } else {
            Sound::EntityPandaAmbient
        })
    }

    fn as_ageable(&self) -> Option<&dyn AgeableMob> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn Animal> {
        Some(self)
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_string("MainGene", self.get_main_gene().name().to_string());
        nbt.put_string("HiddenGene", self.get_hidden_gene().name().to_string());
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.set_main_gene(
            nbt.get_string("MainGene")
                .and_then(PandaGene::from_name)
                .unwrap_or(PandaGene::Normal),
        );
        self.set_hidden_gene(
            nbt.get_string("HiddenGene")
                .and_then(PandaGene::from_name)
                .unwrap_or(PandaGene::Normal),
        );
    }

    fn finalize_spawn(
        &self,
        _world: &Arc<World>,
        _reason: EntitySpawnReason,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        let mut rng = self.get_random();
        let mut next_int = |bound| rng.random_range(0..bound);
        self.set_main_gene(get_random_gene(&mut next_int));
        self.set_hidden_gene(get_random_gene(&mut next_int));
        self.set_attributes();
        self.finalize_spawn_super(group_data)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        let is_baby = entity.age.load(Ordering::Relaxed) < 0;
        if is_baby {
            entity.set_synced_data(pumpkin_data::tracked_data::panda::DATA_BABY_ID, true);
        }
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::MAIN_GENE_ID,
            self.main_gene.load().id() as i8,
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::HIDDEN_GENE_ID,
            self.hidden_gene.load().id() as i8,
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::DATA_ID_FLAGS,
            self.flags.load(Ordering::Relaxed) as i8,
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::UNHAPPY_COUNTER,
            VarInt(self.unhappy_counter.load(Ordering::Relaxed)),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::SNEEZE_COUNTER,
            VarInt(self.sneeze_counter.load(Ordering::Relaxed)),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::panda::EAT_COUNTER,
            VarInt(self.eat_counter.load(Ordering::Relaxed)),
        );
    }

    /// Vanilla `Panda.tick` after the super tick.
    fn post_tick(&self) {
        if self.is_worried() {
            if self.is_scared() && !self.get_entity().is_in_water() {
                self.set_sitting(true);
                self.eat(false);
            } else if !self.is_eating() {
                self.set_sitting(false);
            }
        }

        let target = self.mob_entity.get_target();
        if target.is_none() {
            self.got_bamboo.store(false, Ordering::Relaxed);
            self.did_bite.store(false, Ordering::Relaxed);
        }

        let unhappy_counter = self.get_unhappy_counter();
        if unhappy_counter > 0 {
            if let Some(target) = &target {
                self.turn_towards(target, UNHAPPY_LOOK_ANGLE, UNHAPPY_LOOK_ANGLE);
            }
            if UNHAPPY_SOUND_TICKS.contains(&unhappy_counter) {
                self.play_entity_sound(Sound::EntityPandaCantBreed, 1.0, 1.0);
            }
            self.set_unhappy_counter(unhappy_counter - 1);
        }

        self.tick_sneeze();
        self.tick_roll();

        if self.is_sitting() {
            self.get_entity().set_pitch(0.0);
        }

        self.handle_eating();
    }

    /// Vanilla `Panda.playAttackSound`, which `Mob.doHurtTarget` plays after a hit that hurt.
    fn on_attack(&self, _target: &dyn EntityBase) {
        self.play_entity_sound(Sound::EntityPandaBite, 1.0, 1.0);
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        if self.is_scared() {
            return false;
        }
        if self.is_on_back() {
            self.set_on_back(false);
            return true;
        }
        let is_food = self.is_food(item_stack);
        if is_food && self.mob_entity.get_target().is_some() {
            self.got_bamboo.store(true, Ordering::Relaxed);
        }
        let breeds = self.get_age() >= 0
            && self.mob_entity.is_breeding_ready()
            && !self.mob_entity.is_in_love();
        if is_food && !breeds && !self.can_age_up() {
            return self.sit_and_eat(item_stack, player.gamemode.load());
        }
        self.animal_interact(player, item_stack)
    }

    /// Vanilla `Panda.hurtServer`: any damage makes the panda stand up first.
    fn pre_damage(&self, _damage_type: DamageType, _source: Option<&dyn EntityBase>) -> bool {
        self.set_sitting(false);
        true
    }
}
