use super::{NBTStorage, NBTStorageInit, player::Player};
use crossbeam::atomic::AtomicCell;
use pumpkin_data::damage::DamageType;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::Difficulty;
use std::sync::{Mutex, MutexGuard, PoisonError};

const MAX_FOOD: u8 = 20;
const EXHAUSTION_COST: f32 = 4.0;
const MAX_EXHAUSTION: f32 = 40.0;

pub struct HungerManager {
    pub level: AtomicCell<u8>,
    pub saturation: AtomicCell<f32>,
    pub exhaustion: AtomicCell<f32>,
    pub tick_timer: AtomicCell<u32>,
    food_level_mutation: Mutex<()>,
}

impl Default for HungerManager {
    fn default() -> Self {
        Self {
            level: AtomicCell::new(MAX_FOOD),
            saturation: AtomicCell::new(5.0),
            exhaustion: AtomicCell::new(0.0),
            tick_timer: AtomicCell::new(0),
            food_level_mutation: Mutex::new(()),
        }
    }
}

impl HungerManager {
    fn lock_food_level(&self) -> MutexGuard<'_, ()> {
        self.food_level_mutation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Publish a food-level edit only after the persistence callback commits.
    pub fn compare_food_level_with(
        &self,
        expected: u8,
        replacement: u8,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let Ok(_mutation) = self.food_level_mutation.try_lock() else {
            return false;
        };
        if replacement > MAX_FOOD || self.level.load() != expected || !commit() {
            return false;
        }
        self.level.store(replacement);
        true
    }

    pub fn tick(&self, player: &Player) {
        let mutation = self.lock_food_level();
        let mut level = self.level.load();
        let mut saturation = self.saturation.load();
        let mut exhaustion = self.exhaustion.load();
        let mut timer = self.tick_timer.load();

        let level_info = player.world().level_info.load();
        let difficulty = level_info.difficulty;
        let natural_regen = level_info.game_rules.natural_health_regeneration;
        let health = player.living_entity.health.load();
        let can_heal = player.can_food_heal();

        let mut needs_sync = false;
        let mut heal_amount = 0.0;
        let mut damage_amount = 0.0;

        if exhaustion > EXHAUSTION_COST {
            exhaustion -= EXHAUSTION_COST;
            if saturation > 0.0 {
                saturation = (saturation - 1.0).max(0.0);
            } else if difficulty != Difficulty::Peaceful {
                level = level.saturating_sub(1);
            }
            needs_sync = true;
        }

        if natural_regen && saturation > 0.0 && can_heal && level >= 20 {
            timer += 1;
            if timer >= 10 {
                let cost = saturation.min(6.0);
                heal_amount = cost / 6.0;
                exhaustion = (exhaustion + cost).min(MAX_EXHAUSTION);
                timer = 0;
                needs_sync = true;
            }
        } else if natural_regen && level >= 18 && can_heal {
            timer += 1;
            if timer >= 80 {
                heal_amount = 1.0;
                exhaustion = (exhaustion + 6.0).min(MAX_EXHAUSTION);
                timer = 0;
                needs_sync = true;
            }
        } else if level == 0 {
            timer += 1;
            if timer >= 80 {
                timer = 0;
                let should_starve = health > 10.0
                    || difficulty == Difficulty::Hard
                    || (health > 1.0 && difficulty == Difficulty::Normal);

                if should_starve {
                    damage_amount = 1.0;
                }
                self.tick_timer.store(0);
            }
        } else {
            timer = 0;
        }

        if needs_sync || timer != self.tick_timer.load() {
            self.level.store(level);
            self.saturation.store(saturation);
            self.exhaustion.store(exhaustion);
            self.tick_timer.store(timer);
        }

        drop(mutation);
        if needs_sync {
            player.send_health();
        }
        if heal_amount > 0.0 {
            player.heal(heal_amount);
        }
        if damage_amount > 0.0 {
            player
                .living_entity
                .damage(player, damage_amount, DamageType::STARVE);
        }
    }

    pub fn eat(&self, player: &Player, food: u8, saturation: f32) {
        let _mutation = player.living_entity.entity.checkpoint_mutation();
        let mutation = self.lock_food_level();
        let (new_level, new_sat) =
            Self::after_eating(self.level.load(), self.saturation.load(), food, saturation);

        self.level.store(new_level);
        self.saturation.store(new_sat);
        drop(mutation);

        player.send_health();
    }

    pub(super) fn after_eating(level: u8, saturation: f32, food: u8, gained: f32) -> (u8, f32) {
        let level = level.saturating_add(food).min(MAX_FOOD);
        (level, (saturation + gained).clamp(0.0, f32::from(level)))
    }

    /// Add exhaustion to trigger hunger decrease
    pub fn add_exhaustion(&self, exhaustion: f32) {
        let current = self.exhaustion.load();
        self.exhaustion
            .store((current + exhaustion).min(MAX_EXHAUSTION));
    }

    /// Add hunger manually
    pub fn add_hunger(&self, hunger: u8) {
        let _mutation = self.lock_food_level();
        let current = self.level.load();
        self.level
            .store(current.saturating_add(hunger).min(MAX_FOOD));
    }

    /// Add saturation manually
    pub fn add_saturation(&self, saturation: f32) {
        let current = self.saturation.load();
        self.saturation
            .store((current + saturation).min(f32::from(self.level.load())));
    }

    pub fn set_level(&self, level: u8) {
        let _mutation = self.lock_food_level();
        self.level.store(level);
    }

    pub fn set_saturation(&self, saturation: f32) {
        self.saturation.store(saturation);
    }

    pub fn get_exhaustion(&self) -> f32 {
        self.exhaustion.load()
    }

    pub fn set_exhaustion(&self, exhaustion: f32) {
        self.exhaustion.store(exhaustion.min(MAX_EXHAUSTION));
    }

    pub fn restart(&self) {
        let _mutation = self.lock_food_level();
        self.level.store(MAX_FOOD);
        self.saturation.store(5.0);
        self.exhaustion.store(0.0);
        self.tick_timer.store(0);
    }
}

impl NBTStorage for HungerManager {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int("foodLevel", self.level.load().into());
        nbt.put_float("foodSaturationLevel", self.saturation.load());
        nbt.put_float("foodExhaustionLevel", self.exhaustion.load());
        nbt.put_int("foodTickTimer", self.tick_timer.load() as i32);
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        let _mutation = self.lock_food_level();
        self.level
            .store(nbt.get_int("foodLevel").unwrap_or(20) as u8);
        self.saturation
            .store(nbt.get_float("foodSaturationLevel").unwrap_or(5.0));
        self.exhaustion
            .store(nbt.get_float("foodExhaustionLevel").unwrap_or(0.0));
        self.tick_timer
            .store(nbt.get_int("foodTickTimer").unwrap_or(0) as u32);
    }
}

impl NBTStorageInit for HungerManager {}

#[cfg(test)]
mod tests {
    use super::{HungerManager, MAX_FOOD};

    #[test]
    fn food_debit_follows_the_durable_decision() {
        let hunger = HungerManager::default();
        assert!(!hunger.compare_food_level_with(MAX_FOOD, 15, || false));
        assert_eq!(hunger.level.load(), MAX_FOOD);
        assert!(hunger.compare_food_level_with(MAX_FOOD, 15, || true));
        assert!(!hunger.compare_food_level_with(MAX_FOOD, 14, || true));
        assert_eq!(hunger.level.load(), 15);
    }

    #[test]
    fn saturation_amplifier_255_at_full_food_stays_at_max() {
        // Vanilla `FoodData.add` clamps `food + foodLevel` in int, so it cannot wrap.
        let hunger = HungerManager::default();
        hunger.add_hunger(u8::MAX);
        assert_eq!(hunger.level.load(), MAX_FOOD);
    }
}
