use std::sync::Arc;
use std::sync::Mutex;

use crate::block::{
    GetComparatorOutputArgs, GetScreenHandlerFactoryArgs, OnPlaceArgs, OnSyncedBlockEventArgs,
    PlacedArgs,
};
use crate::block::{
    registry::BlockActionResult,
    {BlockBehaviour, NormalUseArgs},
};

use crate::block::entities::shulker_box::ShulkerBoxBlockEntity;
use crate::entity::mob::shulker::ShulkerEntity;
use crate::world::World;
use pumpkin_data::block_properties::ShulkerBoxProperties;
use pumpkin_data::translation;
use pumpkin_data::{BlockDirection, BlockStateId, FacingExt};
use pumpkin_inventory::Inventory;
use pumpkin_inventory::generic_container_screen_handler::create_shulker_box;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::text::TextComponent;

struct ShulkerBoxScreenFactory(Arc<dyn Inventory>);

impl ScreenHandlerFactory for ShulkerBoxScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let handler = create_shulker_box(sync_id, player_inventory, self.0.clone(), player);
        let screen_handler_arc = Arc::new(Mutex::new(handler));

        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        pumpkin_macros::translate_cross!(
            translation::java::CONTAINER_SHULKERBOX,
            translation::bedrock::CONTAINER_SHULKERBOX
        )
    }
}

#[pumpkin_block_from_tag("minecraft:shulker_boxes")]
pub struct ShulkerBoxBlock;

type EndRodLikeProperties = pumpkin_data::block_properties::EndRodLikeProperties;

impl BlockBehaviour for ShulkerBoxBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = EndRodLikeProperties::default(args.block);
        props.facing = args.direction.to_facing().opposite();
        props.to_state_id(args.block)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        if args.r#type != Self::OPEN_ANIMATION_EVENT_TYPE {
            return false;
        }
        if let Some(entity) = args.world.get_block_entity(args.position)
            && let Some(shulker) = entity.as_any().downcast_ref::<ShulkerBoxBlockEntity>()
        {
            shulker.trigger_event(args.data);
            shulker.support_animation_event(args.data);
        }
        true
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        {
            let barrel_block_entity = ShulkerBoxBlockEntity::new(*args.position);
            args.world.add_block_entity(Arc::new(barrel_block_entity));
        }
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if !Self::can_open(args.world, args.position) {
            return BlockActionResult::Success;
        }

        if let Some(factory) = self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server: args.server,
            world: args.world,
            block: args.block,
            position: args.position,
            player: args.player,
        }) && args
            .player
            .open_handled_screen(factory.as_ref(), Some(*args.position))
            .is_some()
        {
            args.player.increment_stat(
                pumpkin_data::statistic::StatisticCategory::Custom,
                pumpkin_data::statistic::CustomStatistic::OpenShulkerBox as i32,
                1,
            );
            crate::entity::mob::piglin_ai::PiglinAi::anger_nearby_piglins(
                args.world,
                args.player,
                true,
            );
        }

        BlockActionResult::Success
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        let block_entity = args.world.get_block_entity(args.position)?;
        if (args.player.gamemode.load() == pumpkin_util::GameMode::Spectator
            && block_entity.has_loot_table())
            || !super::chests::unpack_loot_table(args.world, &block_entity, Some(args.player))
        {
            return None;
        }
        let inventory = block_entity.get_inventory()?;
        Some(Box::new(ShulkerBoxScreenFactory(inventory)))
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        crate::block::container_comparator_output(&args)
    }
}

impl ShulkerBoxBlock {
    pub const OPEN_ANIMATION_EVENT_TYPE: u8 = 1;

    const LID_OPEN_PROGRESS: f32 = 0.5;
    const LID_OPEN_INSET: f64 = 1.0E-6;

    fn can_open(world: &World, position: &BlockPos) -> bool {
        if let Some(block_entity) = world.get_block_entity(position)
            && let Some(shulker_box) = block_entity
                .as_any()
                .downcast_ref::<ShulkerBoxBlockEntity>()
            && !shulker_box.is_closed()
        {
            return true;
        }

        let state = world.get_block_state(position);
        let facing = ShulkerBoxProperties::from_state_id(state.id)
            .facing
            .to_block_direction();
        let lid_open_bounding_box = Self::lid_open_bounding_box(position, facing);

        world.no_block_collision(lid_open_bounding_box)
            && world.no_entity_collision(None, lid_open_bounding_box)
    }

    /// Vanilla `Shulker.getProgressDeltaAabb(1.0, facing, 0.0, 0.5, bottom center)`:
    /// the half of the neighbouring block the lid opens into.
    fn lid_open_bounding_box(position: &BlockPos, facing: BlockDirection) -> BoundingBox {
        ShulkerEntity::progress_aabb(1.0, facing, 0.0, Self::LID_OPEN_PROGRESS, position.to_f64())
            .contract_all(Self::LID_OPEN_INSET)
    }
}
