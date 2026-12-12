use super::super::BrainTick;
use super::super::memory::{MemoryConditionMask, MemoryModuleId, MemoryStatus};
use super::gate::{OrderPolicy, RunningPolicy};
use super::shuffling_list::ShufflingList;
use super::{BehaviorControl, Status};

pub type Trigger = Box<dyn FnMut(&mut BrainTick<'_>) -> bool + Send + Sync>;

pub struct OneShot {
    name: &'static str,
    entry_mask: MemoryConditionMask,
    required_mask: u128,
    trigger: Trigger,
    status: Status,
}

impl OneShot {
    pub fn new(
        name: &'static str,
        conditions: Vec<(MemoryModuleId, MemoryStatus)>,
        trigger: impl FnMut(&mut BrainTick<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self::with_required(name, conditions, Vec::new(), trigger)
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn with_required(
        name: &'static str,
        conditions: Vec<(MemoryModuleId, MemoryStatus)>,
        extra_required: Vec<MemoryModuleId>,
        trigger: impl FnMut(&mut BrainTick<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        let entry_mask = MemoryConditionMask::from_conditions(&conditions);
        let mut required_mask = entry_mask.required_mask();
        for id in extra_required {
            required_mask |= id.bit();
        }
        Self {
            name,
            entry_mask,
            required_mask,
            trigger: Box::new(trigger),
            status: Status::Stopped,
        }
    }
}

impl OneShot {
    fn fire(&mut self, tick: &mut BrainTick<'_>) -> bool {
        tick.state.check_mask(self.entry_mask) && (self.trigger)(tick)
    }
}

impl BehaviorControl for OneShot {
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
        if !self.fire(tick) {
            return false;
        }
        self.status = Status::Running;
        true
    }

    fn tick_or_stop(&mut self, tick: &mut BrainTick<'_>) {
        self.do_stop(tick);
    }

    fn do_stop(&mut self, _tick: &mut BrainTick<'_>) {
        self.status = Status::Stopped;
    }

    fn debug_string(&self) -> String {
        self.name.to_owned()
    }
}

#[must_use]
pub fn trigger_if(
    name: &'static str,
    conditions: Vec<(MemoryModuleId, MemoryStatus)>,
    predicate: impl Fn(&BrainTick<'_>) -> bool + Send + Sync + 'static,
) -> OneShot {
    OneShot::new(name, conditions, move |tick| predicate(tick))
}

#[must_use]
pub fn sequence(
    name: &'static str,
    mut first: impl FnMut(&mut BrainTick<'_>) -> bool + Send + Sync + 'static,
    mut second: OneShot,
) -> OneShot {
    let required_mask = second.required_mask;
    OneShot {
        name,
        entry_mask: MemoryConditionMask::default(),
        required_mask,
        trigger: Box::new(move |tick| first(tick) && second.fire(tick)),
        status: Status::Stopped,
    }
}

#[must_use]
pub fn trigger_gate(
    name: &'static str,
    weighted_triggers: Vec<(Trigger, i32)>,
    order: OrderPolicy,
    running: RunningPolicy,
) -> OneShot {
    let mut triggers = ShufflingList::with_capacity(weighted_triggers.len());
    for (trigger, weight) in weighted_triggers {
        triggers.add(trigger, weight);
    }
    OneShot::new(name, Vec::new(), move |tick| {
        if order == OrderPolicy::Shuffled {
            let mut rng = tick.mob.get_random();
            triggers.shuffle(&mut rng);
        }
        for trigger in triggers.iter_mut() {
            if trigger(tick) && running == RunningPolicy::RunOne {
                break;
            }
        }
        true
    })
}

#[must_use]
pub fn trigger_one_shuffled(name: &'static str, weighted_triggers: Vec<(Trigger, i32)>) -> OneShot {
    trigger_gate(
        name,
        weighted_triggers,
        OrderPolicy::Shuffled,
        RunningPolicy::RunOne,
    )
}
