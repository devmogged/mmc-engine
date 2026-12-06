//! Embedder hooks for native bed transitions and the sleep quorum.

use std::sync::OnceLock;

use pumpkin_util::math::position::BlockPos;

use crate::entity::EntityBase;

use super::World;

pub type SleepObserver = fn(&World, &dyn EntityBase, BlockPos, bool);
static SLEEP: OnceLock<SleepObserver> = OnceLock::new();

pub fn install_sleep_observer(observer: SleepObserver) -> bool {
    SLEEP.set(observer).is_ok()
}

pub(crate) fn notify(world: &World, sleeper: &dyn EntityBase, bed: BlockPos, sleeping: bool) {
    if let Some(observer) = SLEEP.get() {
        observer(world, sleeper, bed, sleeping);
    }
}

pub type NightSkipVeto = fn(&World, i64, i64) -> bool;
pub type NightSkipObserver = fn(&World, i64, i64);

static NIGHT_SKIP_VETO: OnceLock<NightSkipVeto> = OnceLock::new();
static NIGHT_SKIPPED: OnceLock<NightSkipObserver> = OnceLock::new();

pub fn install_night_skip_veto(veto: NightSkipVeto) -> bool {
    NIGHT_SKIP_VETO.set(veto).is_ok()
}

pub fn install_night_skip_observer(observer: NightSkipObserver) -> bool {
    NIGHT_SKIPPED.set(observer).is_ok()
}

pub(super) fn veto_night_skip(world: &World, from: i64, to: i64) -> bool {
    NIGHT_SKIP_VETO
        .get()
        .is_some_and(|veto| veto(world, from, to))
}

pub(super) fn night_skipped(world: &World, from: i64, to: i64) {
    if let Some(observer) = NIGHT_SKIPPED.get() {
        observer(world, from, to);
    }
}
