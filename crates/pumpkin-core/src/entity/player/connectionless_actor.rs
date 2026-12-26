//! Native survival actions for machinery without a network player.
use std::{
    cell::RefCell,
    sync::{Arc, atomic::Ordering},
};

use pumpkin_data::{BlockDirection, BlockStateId, item_stack::ItemStack};
use pumpkin_protocol::{
    codec::var_int::VarInt,
    java::server::play::{ActionType, SUseItemOn},
};
use pumpkin_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use uuid::Uuid;

use crate::{
    block::{self, registry::BlockActionResult},
    entity::{
        EntityBase,
        player::{Player, block_attack_start_handled},
    },
    net::java::{JavaClient, play::attack::is_invalid_attack_target},
    plugin::api::events::{
        block::block_damage::BlockDamageEvent,
        player::{
            player_interact_entity_event::PlayerInteractEntityEvent,
            player_interact_event::{InteractAction, PlayerInteractEvent},
        },
    },
    world::World,
};

/// One detached actor. The owner retains it between actions for crack animation
/// identity and can persist its inventory independently of player saves.
pub struct ConnectionlessActor {
    player: Arc<Player>,
    mining: Option<(BlockPos, BlockStateId, f32)>,
}

/// Exact native stacks and XP emitted synchronously by an action.
#[derive(Default)]
pub struct ActionOutputs {
    pub items: Vec<ItemStack>,
    pub experience: u64,
}

struct Capture {
    world: *const World,
    outputs: ActionOutputs,
}

thread_local! {
    static OUTPUTS: RefCell<Vec<Capture>> = const { RefCell::new(Vec::new()) };
}

/// Captures only synchronous outputs from this action and this world.
/// Nested actions get their own output scope; other simulation threads are unaffected.
pub fn capture_outputs<T>(world: &World, action: impl FnOnce() -> T) -> (T, ActionOutputs) {
    struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            OUTPUTS.with(|scopes| {
                scopes.borrow_mut().pop();
            });
        }
    }
    OUTPUTS.with(|scopes| {
        scopes.borrow_mut().push(Capture {
            world: std::ptr::from_ref(world),
            outputs: ActionOutputs::default(),
        });
    });
    let scope = Scope;
    let result = action();
    let outputs = OUTPUTS.with(|scopes| {
        scopes
            .borrow_mut()
            .last_mut()
            .map(|capture| std::mem::take(&mut capture.outputs))
            .unwrap_or_default()
    });
    drop(scope);
    (result, outputs)
}

pub(crate) fn capture_item(world: &World, entity: &dyn EntityBase) -> bool {
    OUTPUTS.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let Some(capture) = scopes
            .last_mut()
            .filter(|capture| std::ptr::eq(capture.world, world))
        else {
            return false;
        };
        let Some(item) = entity.get_item_entity() else {
            return false;
        };
        let stack = item
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !stack.is_empty() {
            capture.outputs.items.push(stack.clone());
        }
        true
    })
}

pub(crate) fn capture_experience(world: &World, amount: u32) -> bool {
    OUTPUTS.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let Some(capture) = scopes
            .last_mut()
            .filter(|capture| std::ptr::eq(capture.world, world))
        else {
            return false;
        };
        capture.outputs.experience += u64::from(amount);
        true
    })
}

impl ConnectionlessActor {
    pub fn new(world: &Arc<World>, identity: Uuid, name: String) -> Self {
        let player = Arc::new(Player::connectionless_actor(world, identity, name));
        let _ = player.connectionless_self.set(Arc::downgrade(&player));
        let entity = player.get_entity();
        let mut dimensions = entity.entity_dimension.load();
        dimensions.eye_height = 0.0;
        entity.set_default_dimensions(dimensions);
        entity.on_ground.store(true, Ordering::Relaxed);
        Self {
            player,
            mining: None,
        }
    }

    pub fn set_pose(&self, position: Vector3<f64>, yaw: f32, pitch: f32) {
        let entity = self.player.get_entity();
        entity.set_pos(position);
        entity.set_rotation(yaw, pitch);
    }

    pub fn set_hand(&self, stack: ItemStack) {
        self.player
            .inventory()
            .set_stack_in_hand(Hand::Right, stack.clone());
        self.player
            .living_entity
            .apply_current_equipment_attribute_modifiers(Some(stack));
    }

    #[must_use]
    pub fn hand(&self) -> ItemStack {
        self.player.inventory().get_stack_in_hand(Hand::Right)
    }

    #[must_use]
    pub const fn player(&self) -> &Arc<Player> {
        &self.player
    }

    /// Drain native remainder slots as well as action drops. The caller owns
    /// their routing/persistence rather than writing a player data file.
    #[must_use]
    pub fn take_overflow(&self) -> Vec<ItemStack> {
        let inventory = self.player.inventory();
        let mut stacks = Vec::new();
        for slot in 1..=40 {
            let stack = inventory.get_slot(slot);
            if !stack.is_empty() {
                inventory.set_slot(slot, ItemStack::EMPTY.clone());
                stacks.push(stack);
            }
        }
        stacks
    }

    pub fn use_block(
        &mut self,
        position: BlockPos,
        face: BlockDirection,
        cursor: Vector3<f32>,
    ) -> BlockActionResult {
        self.cancel_mining();
        let Some(server) = self.player.world().server.upgrade() else {
            return BlockActionResult::Fail;
        };
        JavaClient::use_item_on(
            &self.player,
            &SUseItemOn {
                hand: VarInt(0),
                position,
                face: VarInt(i32::from(face.to_index())),
                cursor_pos: cursor,
                inside_block: false,
                is_against_world_border: false,
                sequence: VarInt(0),
            },
            &server,
            None,
        )
        .unwrap_or(BlockActionResult::Fail)
    }

    pub fn use_item(&mut self) -> BlockActionResult {
        self.cancel_mining();
        if self.hand().is_empty() {
            return BlockActionResult::Pass;
        }
        if let Some(server) = self.player.world().server.upgrade() {
            let rotation = self.player.rotation();
            let result = JavaClient::use_item(&self.player, Hand::Right, rotation, &server, None);
            self.player.living_entity.clear_active_hand();
            result
        } else {
            BlockActionResult::Fail
        }
    }

    pub fn interact(&mut self, target: &Arc<dyn EntityBase>, attack: bool) -> BlockActionResult {
        self.cancel_mining();
        let world = self.player.world();
        let Some(server) = world.server.upgrade() else {
            return BlockActionResult::Fail;
        };
        if !Arc::ptr_eq(&world, &target.get_entity().world.load_full())
            || !target.get_entity().is_alive()
            || !self.player.can_interact_with_entity(target.as_ref(), 1.0)
            || (attack && is_invalid_attack_target(&self.player, target.as_ref()))
        {
            return BlockActionResult::Fail;
        }
        let event = PlayerInteractEntityEvent::new(
            &self.player,
            target.clone(),
            if attack {
                ActionType::Attack
            } else {
                ActionType::Interact
            },
            None,
            false,
        )
        .with_hand(Hand::Right);
        let event = server.plugin_manager.fire_blocking(&server, event);
        if event.cancelled {
            return BlockActionResult::Fail;
        }
        if attack {
            if let Some(victim) = event.target.get_player()
                && (!server.advanced_config.pvp.enabled
                    || (server.advanced_config.pvp.protect_creative
                        && victim.gamemode.load() == GameMode::Creative))
            {
                return BlockActionResult::Fail;
            }
            self.player
                .last_attacked_ticks
                .store(u32::MAX / 2, Ordering::Relaxed);
            self.player
                .living_entity
                .apply_current_equipment_attribute_modifiers(Some(self.hand()));
            self.player.attack(&event.target);
            BlockActionResult::Success
        } else if JavaClient::interact_entity_item(
            &self.player,
            &event.target,
            Hand::Right,
            None,
            &server,
        ) {
            BlockActionResult::Success
        } else {
            BlockActionResult::Pass
        }
    }

    /// Advance native survival destroy progress by an explicit number of ticks.
    /// Returns true only when the native harvest actually breaks the block.
    pub fn punch_block(&mut self, position: BlockPos, face: BlockDirection, ticks: u32) -> bool {
        let world = self.player.world();
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let (block, state) = world.get_block_and_state(&position);
        let id = world.get_block_state_id(&position);
        if self
            .mining
            .is_some_and(|(pos, old, _)| pos != position || old != id)
        {
            self.cancel_mining();
        }
        if state.is_air()
            || !self.player.can_interact_with_block_at(&position, 1.0)
            || self
                .player
                .cannot_mine_block(Some(&server), block, GameMode::Survival)
        {
            self.cancel_mining();
            return false;
        }
        let event = PlayerInteractEvent::new(
            &self.player,
            InteractAction::LeftClickBlock,
            block,
            Some(position),
            Some(face),
            Hand::Right,
        );
        if server
            .plugin_manager
            .fire_blocking(&server, event)
            .cancelled
            || server
                .plugin_manager
                .fire_blocking(
                    &server,
                    BlockDamageEvent::new(self.player.clone(), block, position, false),
                )
                .cancelled
        {
            self.cancel_mining();
            return false;
        }
        if block_attack_start_handled(&self.player, position, state, face) {
            self.cancel_mining();
            return false;
        }
        server
            .block_registry
            .attack(&world, block, state, &position, &self.player);
        if ticks == 0 || world.get_block_state_id(&position) != id {
            self.cancel_mining();
            return false;
        }
        let progress = block::calc_block_breaking(&self.player, state, block) * ticks as f32
            + self.mining.map_or(0.0, |(_, _, progress)| progress);
        if progress >= 1.0 {
            self.cancel_mining();
            self.player.break_block(&self.player.world(), &position)
        } else if progress > 0.0 {
            self.mining = Some((position, id, progress));
            world.set_block_destroy_stage(
                self.player.entity_id(),
                position,
                (progress * 10.0) as i8,
            );
            false
        } else {
            self.cancel_mining();
            false
        }
    }

    pub fn cancel_mining(&mut self) {
        if let Some((position, _, _)) = self.mining.take() {
            self.player
                .world()
                .set_block_destroy_stage(self.player.entity_id(), position, -1);
        }
    }
}

impl Drop for ConnectionlessActor {
    fn drop(&mut self) {
        self.cancel_mining();
    }
}
