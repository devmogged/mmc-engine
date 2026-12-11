use crate::block::registry::BlockActionResult;
use crate::entity::decoration::leash_knot::LeashKnotEntity;
use crate::entity::player::Player;
use crate::entity::{EntityBase, can_have_a_leash_attached_to, leashable_in_area};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use crate::world::World;
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::entity::EntityType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::Taggable;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::sync::Arc;

pub struct LeadItem;

const MOB_FENCE_REACH: f64 = 7.0;

impl LeadItem {
    pub fn bind_player_mobs(
        player: &Player,
        world: &Arc<World>,
        pos: BlockPos,
    ) -> BlockActionResult {
        let player = player.entity_id();
        let leashables: Vec<_> = leashable_in_area(world, pos.to_centered_f64(), player)
            .into_iter()
            // Managed interaction carriers are maintained by their owning mod.
            .filter(|entity| entity.get_entity().entity_type != &EntityType::INTERACTION)
            .collect();
        if !leashables.is_empty()
            && Self::bind_leashes(
                world,
                player,
                pos,
                None,
                leashables,
                can_have_a_leash_attached_to,
            )
        {
            return BlockActionResult::SuccessServer;
        }
        BlockActionResult::Pass
    }

    /// Claim fence use if the player holds a native mob inside the seven-block box.
    pub fn bind_player_mobs_at_fence(player: &Player, pos: BlockPos, knot: Option<i32>) -> bool {
        let world = player.world();
        if player.is_spectator()
            || !world
                .get_block_state_id_if_loaded(&pos)
                .is_some_and(|state| {
                    state
                        .to_block()
                        .has_tag(&pumpkin_data::tag::Block::MINECRAFT_FENCES)
                })
        {
            return false;
        }
        let player_id = player.entity_id();
        let reach = BoundingBox::from_block(&pos).expand_all(MOB_FENCE_REACH);
        let mobs: Vec<_> = world
            .get_entities_at_box(&reach)
            .into_iter()
            .filter(|entity| is_held_mob(entity.as_ref(), player_id, &reach))
            .collect();
        if mobs.is_empty() {
            return false;
        }
        Self::bind_leashes(&world, player_id, pos, knot, mobs, |entity, _| {
            is_held_mob(entity, player_id, &reach)
        });
        true
    }

    fn bind_leashes(
        world: &Arc<World>,
        player: i32,
        pos: BlockPos,
        expected: Option<i32>,
        candidates: Vec<Arc<dyn EntityBase>>,
        eligible: impl Fn(&dyn EntityBase, &dyn EntityBase) -> bool,
    ) -> bool {
        LeashKnotEntity::with_knot(world, pos, expected, |knot| {
            let mut transferred = false;
            for entity in candidates {
                if eligible(entity.as_ref(), knot.entity())
                    && knot.attach(entity.get_entity(), Some(player))
                {
                    transferred = true;
                }
            }
            if transferred {
                LeashKnotEntity::play_placement_sound(knot.entity().get_entity());
                world.emit_game_event(GameEvent::BlockAttach.name(), pos.to_centered_f64());
            }
            transferred
        })
        .is_some()
    }
}

fn is_held_mob(entity: &dyn EntityBase, player: i32, bounds: &BoundingBox) -> bool {
    let base = entity.get_entity();
    entity.get_mob().is_some()
        && !base.is_removed()
        && bounds.intersects(&base.bounding_box.load())
        && base
            .get_leash_holder()
            .is_some_and(|holder| holder.get_entity().entity_id == player)
}

impl ItemMetadata for LeadItem {
    fn ids() -> Box<[u16]> {
        [Item::LEAD.id].into()
    }
}

impl ItemBehaviour for LeadItem {
    fn use_on_block(
        &self,
        _item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        if !block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_FENCES) {
            return BlockActionResult::Pass;
        }
        Self::bind_player_mobs(player, &player.world(), location)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
