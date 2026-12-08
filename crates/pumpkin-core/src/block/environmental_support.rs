//! Policies for native block checks that depend on their supporting block.

use std::sync::OnceLock;

use pumpkin_data::Block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockAccessor;

#[derive(Clone, Copy)]
pub enum EnvironmentalSupport {
    ConcreteHardening,
    FloorCoralMoisture,
    FloorCoralSurvival,
}

pub type EnvironmentalSupportPolicy = fn(EnvironmentalSupport, &'static Block) -> Option<bool>;

static POLICY: OnceLock<EnvironmentalSupportPolicy> = OnceLock::new();

/// Install a policy before the server starts. None preserves the native result.
pub fn install_environmental_support_policy(policy: EnvironmentalSupportPolicy) {
    let _ = POLICY.set(policy);
}

pub(crate) fn override_result(
    check: EnvironmentalSupport,
    world: &dyn BlockAccessor,
    pos: &BlockPos,
) -> Option<bool> {
    let policy = POLICY.get()?;
    policy(check, world.get_block_state(&pos.down()).id.to_block())
}
