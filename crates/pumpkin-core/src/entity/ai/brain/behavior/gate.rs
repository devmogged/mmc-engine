use rand::Rng;

use super::super::BrainTick;
use super::super::memory::{MemoryConditionMask, MemoryModuleId, MemoryStatus};
use super::shuffling_list::ShufflingList;
use super::{BehaviorControl, Status};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrderPolicy {
    Ordered,
    Shuffled,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunningPolicy {
    RunOne,
    TryAll,
}

pub struct GateBehavior {
    name: &'static str,
    entry_mask: MemoryConditionMask,
    exit_erased_memories: Box<[MemoryModuleId]>,
    order_policy: OrderPolicy,
    running_policy: RunningPolicy,
    behaviors: ShufflingList<Box<dyn BehaviorControl>>,
    required_mask: u128,
    status: Status,
}

impl GateBehavior {
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        name: &'static str,
        entry_condition: Vec<(MemoryModuleId, MemoryStatus)>,
        exit_erased_memories: Vec<MemoryModuleId>,
        order_policy: OrderPolicy,
        running_policy: RunningPolicy,
        weighted_behaviors: Vec<(Box<dyn BehaviorControl>, i32)>,
    ) -> Self {
        let mut behaviors = ShufflingList::with_capacity(weighted_behaviors.len());
        let entry_mask = MemoryConditionMask::from_conditions(&entry_condition);
        let mut required_mask = entry_mask.required_mask();
        for (behavior, weight) in weighted_behaviors {
            required_mask |= behavior.required_memories_mask();
            behaviors.add(behavior, weight);
        }
        Self {
            name,
            entry_mask,
            exit_erased_memories: exit_erased_memories.into_boxed_slice(),
            order_policy,
            running_policy,
            behaviors,
            required_mask,
            status: Status::Stopped,
        }
    }

    pub fn pick_order<R: Rng>(&mut self, rng: &mut R) {
        if self.order_policy == OrderPolicy::Shuffled {
            self.behaviors.shuffle(rng);
        }
    }
}

impl BehaviorControl for GateBehavior {
    fn status(&self) -> Status {
        self.status
    }

    fn required_memories_mask(&self) -> u128 {
        self.required_mask
    }
    fn entry_condition_mask(&self) -> MemoryConditionMask {
        self.entry_mask
    }

    fn try_start(&mut self, tick: &mut BrainTick<'_>) -> bool {
        if !tick.state.check_mask(self.entry_mask) {
            return false;
        }
        self.status = Status::Running;
        let mut rng = tick.mob.get_random();
        self.pick_order(&mut rng);
        for behavior in self.behaviors.iter_mut() {
            if behavior.status() == Status::Stopped
                && behavior.try_start(tick)
                && self.running_policy == RunningPolicy::RunOne
            {
                break;
            }
        }
        true
    }

    fn tick_or_stop(&mut self, tick: &mut BrainTick<'_>) {
        for behavior in self.behaviors.iter_mut() {
            if behavior.status() == Status::Running {
                behavior.tick_or_stop(tick);
            }
        }
        if !self
            .behaviors
            .iter()
            .any(|behavior| behavior.status() == Status::Running)
        {
            self.do_stop(tick);
        }
    }

    fn do_stop(&mut self, tick: &mut BrainTick<'_>) {
        self.status = Status::Stopped;
        for behavior in self.behaviors.iter_mut() {
            if behavior.status() == Status::Running {
                behavior.do_stop(tick);
            }
        }
        for id in &self.exit_erased_memories {
            tick.state.erase(*id);
        }
    }

    fn debug_string(&self) -> String {
        let running: Vec<String> = self
            .behaviors
            .iter()
            .filter(|behavior| behavior.status() == Status::Running)
            .map(|behavior| behavior.debug_string())
            .collect();
        format!("{}: [{}]", self.name, running.join(", "))
    }
}

#[must_use]
pub fn run_one(weighted_behaviors: Vec<(Box<dyn BehaviorControl>, i32)>) -> GateBehavior {
    run_one_with_conditions(Vec::new(), weighted_behaviors)
}

#[must_use]
pub fn run_one_with_conditions(
    entry_condition: Vec<(MemoryModuleId, MemoryStatus)>,
    weighted_behaviors: Vec<(Box<dyn BehaviorControl>, i32)>,
) -> GateBehavior {
    GateBehavior::new(
        "RunOne",
        entry_condition,
        Vec::new(),
        OrderPolicy::Shuffled,
        RunningPolicy::RunOne,
        weighted_behaviors,
    )
}
