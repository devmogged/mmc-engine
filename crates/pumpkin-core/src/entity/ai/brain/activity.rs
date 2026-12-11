use pumpkin_data::environment_attribute::Activity;

use super::behavior::BehaviorControl;
use super::memory::{MemoryModuleId, MemoryStatus};

// Java's per-priority HashMap preserves registration order within each bucket.
pub(super) fn activity_slot(activity: Activity, activities: usize) -> usize {
    let hash = activity
        .name()
        .encode_utf16()
        .fold(0i32, |hash, unit| {
            hash.wrapping_mul(31).wrapping_add(i32::from(unit))
        })
        .cast_unsigned();
    let mut capacity = JAVA_HASH_MAP_CAPACITY;
    while activities > capacity / 4 * 3 {
        capacity *= 2;
    }
    (hash ^ (hash >> 16)) as usize & (capacity - 1)
}

const JAVA_HASH_MAP_CAPACITY: usize = 16;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ActivitySet(u32);

impl ActivitySet {
    #[must_use]
    pub const fn single(activity: Activity) -> Self {
        Self(1 << activity as u32)
    }

    #[must_use]
    pub const fn contains(self, activity: Activity) -> bool {
        self.0 & (1 << activity as u32) != 0
    }

    pub const fn insert(&mut self, activity: Activity) {
        self.0 |= 1 << activity as u32;
    }

    pub const fn remove(&mut self, activity: Activity) {
        self.0 &= !(1 << activity as u32);
    }

    pub const fn insert_all(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub const fn clear(&mut self) {
        self.0 = 0;
    }

    #[must_use]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Activity> {
        ALL_ACTIVITIES
            .iter()
            .copied()
            .filter(move |activity| self.contains(*activity))
    }
}

pub const ALL_ACTIVITIES: [Activity; 26] = [
    Activity::Core,
    Activity::Idle,
    Activity::Work,
    Activity::Play,
    Activity::Rest,
    Activity::Meet,
    Activity::Panic,
    Activity::Raid,
    Activity::PreRaid,
    Activity::Hide,
    Activity::Fight,
    Activity::Celebrate,
    Activity::AdmireItem,
    Activity::Avoid,
    Activity::Ride,
    Activity::PlayDead,
    Activity::LongJump,
    Activity::Ram,
    Activity::Tongue,
    Activity::Swim,
    Activity::LaySpawn,
    Activity::Sniff,
    Activity::Investigate,
    Activity::Roar,
    Activity::Emerge,
    Activity::Dig,
];

pub struct ActivityData {
    pub activity: Activity,
    pub behaviors: Vec<(i32, Box<dyn BehaviorControl>)>,
    pub conditions: Vec<(MemoryModuleId, MemoryStatus)>,
    pub memories_to_erase_when_stopped: Vec<MemoryModuleId>,
}

impl ActivityData {
    #[must_use]
    pub fn new(
        activity: Activity,
        behaviors: Vec<(i32, Box<dyn BehaviorControl>)>,
        conditions: Vec<(MemoryModuleId, MemoryStatus)>,
        memories_to_erase_when_stopped: Vec<MemoryModuleId>,
    ) -> Self {
        Self {
            activity,
            behaviors,
            conditions,
            memories_to_erase_when_stopped,
        }
    }

    #[must_use]
    pub fn with_pairs(activity: Activity, behaviors: Vec<(i32, Box<dyn BehaviorControl>)>) -> Self {
        Self::new(activity, behaviors, Vec::new(), Vec::new())
    }

    #[must_use]
    pub fn with_pairs_and_conditions(
        activity: Activity,
        behaviors: Vec<(i32, Box<dyn BehaviorControl>)>,
        conditions: Vec<(MemoryModuleId, MemoryStatus)>,
    ) -> Self {
        Self::new(activity, behaviors, conditions, Vec::new())
    }

    #[must_use]
    pub fn with_priority_start(
        activity: Activity,
        first_priority: i32,
        behaviors: Vec<Box<dyn BehaviorControl>>,
    ) -> Self {
        Self::with_pairs(activity, create_priority_pairs(first_priority, behaviors))
    }

    #[must_use]
    pub fn with_priority_start_and_conditions(
        activity: Activity,
        first_priority: i32,
        behaviors: Vec<Box<dyn BehaviorControl>>,
        conditions: Vec<(MemoryModuleId, MemoryStatus)>,
    ) -> Self {
        Self::with_pairs_and_conditions(
            activity,
            create_priority_pairs(first_priority, behaviors),
            conditions,
        )
    }

    #[must_use]
    pub fn with_gate_memory(
        activity: Activity,
        first_priority: i32,
        behaviors: Vec<Box<dyn BehaviorControl>>,
        memory: MemoryModuleId,
    ) -> Self {
        Self::new(
            activity,
            create_priority_pairs(first_priority, behaviors),
            vec![(memory, MemoryStatus::ValuePresent)],
            vec![memory],
        )
    }
}

#[must_use]
pub fn create_priority_pairs(
    first_priority: i32,
    behaviors: Vec<Box<dyn BehaviorControl>>,
) -> Vec<(i32, Box<dyn BehaviorControl>)> {
    behaviors
        .into_iter()
        .enumerate()
        .map(|(offset, behavior)| (first_priority + offset as i32, behavior))
        .collect()
}
