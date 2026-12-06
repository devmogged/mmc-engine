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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{ai::test_support, r#type::from_type};
    use crate::net::{ClientPlatform, GameProfile, PlayerConfig, SimulatedPlayerClient};
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::{GameMode, math::vector2::Vector2};
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};
    use uuid::Uuid;

    #[tokio::test]
    async fn fence_binding_keeps_foreign_mobs_and_managed_leashes_with_their_holders()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let chunk = world.level.get_entity_chunk(Vector2::new(0, 0)).await;
        assert!(world.activate_entity_chunk(&chunk).await.is_some());
        let post = BlockPos::new(7, 64, 7);
        let adjacent = BlockPos::new(8, 64, 7);
        for pos in [post, adjacent] {
            world.set_block_state(&pos, Block::OAK_FENCE.default_state.id, BlockFlags::empty());
        }
        let player = |name: &str| {
            Arc::new(Player::new(
                Arc::new(ClientPlatform::SimulatedPlayer(
                    SimulatedPlayerClient::default(),
                )),
                GameProfile {
                    id: Uuid::new_v4(),
                    name: name.into(),
                    properties: Arc::new(Vec::new()).into(),
                    profile_actions: None,
                },
                PlayerConfig::default(),
                &world,
                GameMode::Survival,
            ))
        };
        let a = player("LeashA");
        let b = player("LeashB");
        world.add_player(&a)?;
        world.add_player(&b)?;
        let a_holder: Arc<dyn EntityBase> = a.clone();
        let b_holder: Arc<dyn EntityBase> = b.clone();
        let spawn = |kind: &'static EntityType, x, holder: &Arc<dyn EntityBase>| {
            let entity = from_type(kind, Vector3::new(x, 64., 7.5), &world, Uuid::new_v4());
            assert!(world.spawn_entity(entity.clone()));
            assert!(entity.get_entity().attach_leash(holder));
            entity
        };
        let carrier = spawn(&EntityType::INTERACTION, 7.5, &a_holder);
        let foreign = spawn(&EntityType::COW, 8.5, &b_holder);
        let holder_id = |entity: &Arc<dyn EntityBase>| {
            entity
                .get_entity()
                .get_leash_holder()
                .map(|holder| holder.get_entity().entity_id)
        };
        assert!(matches!(
            LeadItem::bind_player_mobs(&a, &world, post),
            BlockActionResult::Pass
        ));
        let outside = spawn(&EntityType::COW, 15.9, &a_holder);
        assert!(!LeadItem::bind_player_mobs_at_fence(&a, post, None));
        assert!(LeashKnotEntity::get_knot(&world, post).is_none());

        let cow = spawn(&EntityType::COW, 15.1, &a_holder);
        let wrong_knot = LeashKnotEntity::with_knot(&world, adjacent, None, |_| true);
        assert!(wrong_knot.is_some());
        assert!(LeadItem::bind_player_mobs_at_fence(&a, post, wrong_knot));
        assert_eq!(holder_id(&cow), Some(a.entity_id()));
        assert!(LeashKnotEntity::get_knot(&world, post).is_none());

        assert!(LeadItem::bind_player_mobs_at_fence(&a, post, None));
        let knot = LeashKnotEntity::get_knot(&world, post).ok_or("missing knot at clicked post")?;
        let exact_id = Some(knot.get_entity().entity_id);
        assert_eq!(holder_id(&cow), exact_id);
        let second = spawn(&EntityType::COW, 8., &a_holder);
        assert!(LeadItem::bind_player_mobs_at_fence(&a, post, exact_id));
        assert_eq!(holder_id(&second), exact_id);
        assert_eq!(holder_id(&foreign), Some(b.entity_id()));
        assert_eq!(holder_id(&outside), Some(a.entity_id()));
        assert_eq!(holder_id(&carrier), Some(a.entity_id()));
        assert!(!LeadItem::bind_player_mobs_at_fence(&a, post, exact_id));

        knot.get_entity().remove();
        let third = spawn(&EntityType::COW, 8., &a_holder);
        assert!(LeadItem::bind_player_mobs_at_fence(&a, post, None));
        let replacement =
            LeashKnotEntity::get_knot(&world, post).ok_or("missing replacement knot")?;
        let replacement_id = Some(replacement.get_entity().entity_id);
        assert_ne!(replacement_id, exact_id);
        assert_eq!(holder_id(&third), replacement_id);
        let fourth = spawn(&EntityType::COW, 8., &a_holder);
        assert!(LeadItem::bind_player_mobs_at_fence(&a, post, exact_id));
        assert_eq!(holder_id(&fourth), Some(a.entity_id()));
        assert!(matches!(
            LeadItem::bind_player_mobs(&a, &world, post),
            BlockActionResult::SuccessServer
        ));
        assert_eq!(holder_id(&outside), replacement_id);
        server.shutdown().await;
        Ok(())
    }
}
