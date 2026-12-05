//! Native cart and frame providers retain the engine entity and its UUID.
//! Proposals run before publication, outside inventory and tracking locks.
use std::sync::{Arc, OnceLock};

use pumpkin_data::{damage::DamageType, item_stack::ItemStack};

use super::{
    EntityBase, decoration::item_frame::ItemFrameEntity, player::Player,
    vehicle::minecart::AbstractMinecart,
};

pub enum Source {
    Cart { table: String, seed: i64 },
    Frame(ItemStack),
}

pub type DamageHook = fn(
    &dyn EntityBase,
    &str,
    f32,
    DamageType,
    Option<&dyn EntityBase>,
    Option<&dyn EntityBase>,
) -> bool;

pub struct Hooks {
    /// A successful proposal returns the provider's persistent namespace.
    pub propose: fn(&dyn EntityBase, &Source, bool) -> Option<String>,
    /// For frames, true permits the ordinary rotation action. For carts,
    /// the provider owns the entire interaction and the result is ignored.
    pub interact: fn(&dyn EntityBase, &str, &Arc<Player>, bool) -> bool,
    /// True permits native destruction, never release of the private reference.
    pub damage: DamageHook,
    /// Whether the reference item is visible to this particular player.
    pub frame_visible: fn(&dyn EntityBase, &str, &Player) -> bool,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

pub fn install(hooks: Hooks) -> bool {
    HOOKS.set(hooks).is_ok()
}

pub(crate) fn prepare(entity: &dyn EntityBase, structure: bool) {
    let Some(hooks) = HOOKS.get() else {
        return;
    };
    if let Some(cart) = entity.cast_any().downcast_ref::<AbstractMinecart>() {
        if let Some((table, seed)) = cart.deferred_private_source() {
            let source = Source::Cart { table, seed };
            if let Some(owner) = (hooks.propose)(entity, &source, structure)
                && let Source::Cart { table, seed } = source
            {
                cart.reserve_private_source(&(table, seed), &owner);
            }
        }
    } else if let Some(frame) = entity.cast_any().downcast_ref::<ItemFrameEntity>()
        && let Some(item) = frame.deferred_private_source()
    {
        let source = Source::Frame(item);
        if let Some(owner) = (hooks.propose)(entity, &source, structure)
            && let Source::Frame(item) = source
        {
            frame.reserve_private_source(&item, &owner);
        }
    }
}

pub(crate) fn interact(
    entity: &dyn EntityBase,
    owner: &str,
    player: &Arc<Player>,
    held: bool,
) -> bool {
    HOOKS
        .get()
        .is_some_and(|hooks| (hooks.interact)(entity, owner, player, held))
}

pub(crate) fn damage(
    entity: &dyn EntityBase,
    owner: &str,
    amount: f32,
    kind: DamageType,
    source: Option<&dyn EntityBase>,
    cause: Option<&dyn EntityBase>,
) -> bool {
    HOOKS
        .get()
        .is_some_and(|hooks| (hooks.damage)(entity, owner, amount, kind, source, cause))
}

pub(crate) fn frame_visible(entity: &dyn EntityBase, owner: &str, player: &Player) -> bool {
    HOOKS
        .get()
        .is_some_and(|hooks| (hooks.frame_visible)(entity, owner, player))
}
