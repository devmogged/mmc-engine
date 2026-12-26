use crate::plugin::api::events::player::player_teleport::TeleportCause;
use std::sync::Arc;

use pumpkin_data::translation;
use pumpkin_util::PermissionLvl;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::coordinates::rotation::RotationArgumentType;
use crate::command::argument_types::coordinates::vec3::Vec3ArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::entity_anchor::{
    EntityAnchor, EntityAnchorArgumentType, EntityAnchorExt,
};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::EntityBase;
use crate::world::World;

const DESCRIPTION: &str = "Teleports entities, including players.";
const PERMISSION: &str = "minecraft:command.teleport";

const ERROR_INVALID_POSITION: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_TELEPORT_INVALIDPOSITION,
    translation::java::COMMANDS_TELEPORT_INVALIDPOSITION,
);

fn teleport_target(
    target: &dyn EntityBase,
    pos: Vector3<f64>,
    yaw: Option<f32>,
    pitch: Option<f32>,
    world: &Arc<World>,
) -> bool {
    // Command teleports are never passenger transitions. Avoid sending a
    // normal dismount position before the requested destination.
    let entity = target.get_entity();
    if let Some(vehicle) = entity.get_vehicle() {
        vehicle
            .get_entity()
            .remove_passenger_before_teleport(entity.entity_id);
        if entity.get_vehicle().is_some() {
            return false; // A plugin cancelled the dismount.
        }
    }
    target.teleport_with_cause(pos, yaw, pitch, world.clone(), TeleportCause::Command);
    true
}

fn yaw_pitch_facing_position(
    looking_from: &Vector3<f64>,
    looking_towards: &Vector3<f64>,
) -> (f32, f32) {
    let direction_vector = (looking_towards.sub(looking_from)).normalize();

    let yaw_radians = -direction_vector.x.atan2(direction_vector.z);
    let pitch_radians = (-direction_vector.y).asin();

    let yaw_degrees = yaw_radians.to_degrees();
    let pitch_degrees = pitch_radians.to_degrees();

    (yaw_degrees as f32, pitch_degrees as f32)
}

fn success_key_and_arg(
    targets: &[Arc<dyn EntityBase>],
    single_key: &'static str,
    multiple_key: &'static str,
) -> (&'static str, TextComponent) {
    if targets.len() == 1 {
        (single_key, targets[0].get_display_name())
    } else {
        (multiple_key, TextComponent::text(targets.len().to_string()))
    }
}

struct SelfToPosExecutor;

impl CommandExecutor for SelfToPosExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let entity = context.source.entity_or_err()?;

        let pos = Vec3ArgumentType::get_coordinates(context, "location")?.resolve(&context.source);
        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        // Vanilla sends an omitted rotation as relative, so the client keeps its view.
        let world = context.source.world();
        if !teleport_target(entity.as_ref(), pos, None, None, world) {
            return Ok(0);
        }

        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_SINGLE,
                translation::bedrock::COMMANDS_TP_SUCCESS_COORDINATES,
                [
                    entity.get_display_name(),
                    TextComponent::text(pos.x.to_string()),
                    TextComponent::text(pos.y.to_string()),
                    TextComponent::text(pos.z.to_string()),
                ],
            ),
            true,
        );

        Ok(1)
    }
}

struct SelfToEntityExecutor;

impl CommandExecutor for SelfToEntityExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let entity = context.source.entity_or_err()?;

        let destination = EntityArgumentType::get_entity(context, "destination")?;
        let destination_entity = destination.get_entity();
        let pos = destination_entity.pos.load();
        let yaw = destination_entity.yaw.load();
        let pitch = destination_entity.pitch.load();
        let world = destination_entity.world.load_full();

        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        if !teleport_target(entity.as_ref(), pos, Some(yaw), Some(pitch), &world) {
            return Ok(0);
        }

        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_TELEPORT_SUCCESS_ENTITY_SINGLE,
                translation::bedrock::COMMANDS_TP_SUCCESSVICTIM,
                [
                    entity.get_display_name(),
                    destination_entity.get_display_name(),
                ],
            ),
            true,
        );

        Ok(1)
    }
}

struct EntitiesToEntityExecutor;

impl CommandExecutor for EntitiesToEntityExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let mut targets = EntityArgumentType::get_entities(context, "targets")?;
        let destination = EntityArgumentType::get_entity(context, "destination")?;
        let destination_entity = destination.get_entity();
        let pos = destination_entity.pos.load();
        let yaw = destination_entity.yaw.load();
        let pitch = destination_entity.pitch.load();
        let world = destination_entity.world.load_full();

        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        targets
            .retain(|target| teleport_target(target.as_ref(), pos, Some(yaw), Some(pitch), &world));
        if targets.is_empty() {
            return Ok(0);
        }

        let (key, target_arg) = success_key_and_arg(
            &targets,
            translation::java::COMMANDS_TELEPORT_SUCCESS_ENTITY_SINGLE,
            translation::java::COMMANDS_TELEPORT_SUCCESS_ENTITY_MULTIPLE,
        );
        context.source.send_feedback(
            TextComponent::translate_cross(
                key,
                translation::bedrock::COMMANDS_TP_SUCCESSVICTIM,
                [target_arg, destination_entity.get_display_name()],
            ),
            true,
        );

        Ok(targets.len() as i32)
    }
}

struct EntitiesToPosExecutor;

impl CommandExecutor for EntitiesToPosExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let mut targets = EntityArgumentType::get_entities(context, "targets")?;
        let pos = Vec3ArgumentType::get_coordinates(context, "location")?.resolve(&context.source);

        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        let world = context.source.world();
        // Vanilla sends an omitted rotation as relative, so the client keeps its view.
        targets.retain(|target| teleport_target(target.as_ref(), pos, None, None, world));
        if targets.is_empty() {
            return Ok(0);
        }

        let (key, target_arg) = success_key_and_arg(
            &targets,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_SINGLE,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_MULTIPLE,
        );
        context.source.send_feedback(
            TextComponent::translate_cross(
                key,
                translation::bedrock::COMMANDS_TP_SUCCESS_COORDINATES,
                [
                    target_arg,
                    TextComponent::text(pos.x.to_string()),
                    TextComponent::text(pos.y.to_string()),
                    TextComponent::text(pos.z.to_string()),
                ],
            ),
            true,
        );

        Ok(targets.len() as i32)
    }
}

struct EntitiesToPosWithRotationExecutor;

impl CommandExecutor for EntitiesToPosWithRotationExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let mut targets = EntityArgumentType::get_entities(context, "targets")?;
        let pos = Vec3ArgumentType::get_coordinates(context, "location")?.resolve(&context.source);

        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        let rot = RotationArgumentType::get(context, "rotation")?.rotation(&context.source);
        let yaw = rot.y;
        let pitch = rot.x;
        let world = context.source.world();

        targets
            .retain(|target| teleport_target(target.as_ref(), pos, Some(yaw), Some(pitch), world));
        if targets.is_empty() {
            return Ok(0);
        }

        let (key, target_arg) = success_key_and_arg(
            &targets,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_SINGLE,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_MULTIPLE,
        );
        context.source.send_feedback(
            TextComponent::translate_cross(
                key,
                translation::bedrock::COMMANDS_TP_SUCCESS_COORDINATES,
                [
                    target_arg,
                    TextComponent::text(pos.x.to_string()),
                    TextComponent::text(pos.y.to_string()),
                    TextComponent::text(pos.z.to_string()),
                ],
            ),
            true,
        );

        Ok(targets.len() as i32)
    }
}

struct EntitiesToPosFacingPosExecutor;

impl CommandExecutor for EntitiesToPosFacingPosExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let mut targets = EntityArgumentType::get_entities(context, "targets")?;
        let pos = Vec3ArgumentType::get_coordinates(context, "location")?.resolve(&context.source);

        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        let facing_pos =
            Vec3ArgumentType::get_coordinates(context, "facingLocation")?.resolve(&context.source);
        let world = context.source.world();

        targets.retain(|target| {
            let eye_offset = match context.source.entity_anchor {
                EntityAnchor::Feet => 0.0,
                EntityAnchor::Eyes => target.get_entity().get_eye_height(),
            };
            let looking_from = Vector3::new(pos.x, pos.y + eye_offset, pos.z);
            let (yaw, pitch) = yaw_pitch_facing_position(&looking_from, &facing_pos);
            teleport_target(target.as_ref(), pos, Some(yaw), Some(pitch), world)
        });
        if targets.is_empty() {
            return Ok(0);
        }

        let (key, target_arg) = success_key_and_arg(
            &targets,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_SINGLE,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_MULTIPLE,
        );
        context.source.send_feedback(
            TextComponent::translate_cross(
                key,
                translation::bedrock::COMMANDS_TP_SUCCESS_COORDINATES,
                [
                    target_arg,
                    TextComponent::text(pos.x.to_string()),
                    TextComponent::text(pos.y.to_string()),
                    TextComponent::text(pos.z.to_string()),
                ],
            ),
            true,
        );

        Ok(targets.len() as i32)
    }
}

struct EntitiesToPosFacingEntityExecutor {
    has_anchor: bool,
}

impl CommandExecutor for EntitiesToPosFacingEntityExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let mut targets = EntityArgumentType::get_entities(context, "targets")?;
        let pos = Vec3ArgumentType::get_coordinates(context, "location")?.resolve(&context.source);

        if !World::is_valid(BlockPos(pos.floor_to_i32())) {
            return Err(ERROR_INVALID_POSITION.create_without_context());
        }

        let facing_entity = EntityArgumentType::get_entity(context, "facingEntity")?;
        let anchor = if self.has_anchor {
            EntityAnchorArgumentType::get(context, "facingAnchor")?
        } else {
            EntityAnchor::Feet
        };

        let facing_pos = anchor.position_at_entity(facing_entity.get_entity());
        let world = context.source.world();

        targets.retain(|target| {
            let eye_offset = match context.source.entity_anchor {
                EntityAnchor::Feet => 0.0,
                EntityAnchor::Eyes => target.get_entity().get_eye_height(),
            };
            let looking_from = Vector3::new(pos.x, pos.y + eye_offset, pos.z);
            let (yaw, pitch) = yaw_pitch_facing_position(&looking_from, &facing_pos);
            teleport_target(target.as_ref(), pos, Some(yaw), Some(pitch), world)
        });
        if targets.is_empty() {
            return Ok(0);
        }

        let (key, target_arg) = success_key_and_arg(
            &targets,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_SINGLE,
            translation::java::COMMANDS_TELEPORT_SUCCESS_LOCATION_MULTIPLE,
        );
        context.source.send_feedback(
            TextComponent::translate_cross(
                key,
                translation::bedrock::COMMANDS_TP_SUCCESS_COORDINATES,
                [
                    target_arg,
                    TextComponent::text(pos.x.to_string()),
                    TextComponent::text(pos.y.to_string()),
                    TextComponent::text(pos.z.to_string()),
                ],
            ),
            true,
        );

        Ok(targets.len() as i32)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let cmd = command("teleport", DESCRIPTION)
        .requires(PERMISSION)
        .then(argument("location", Vec3ArgumentType::Default).executes(SelfToPosExecutor))
        .then(argument("destination", EntityArgumentType::Entity).executes(SelfToEntityExecutor))
        .then(
            argument("targets", EntityArgumentType::Entities)
                .then(
                    argument("location", Vec3ArgumentType::Default)
                        .executes(EntitiesToPosExecutor)
                        .then(
                            argument("rotation", RotationArgumentType)
                                .executes(EntitiesToPosWithRotationExecutor),
                        )
                        .then(
                            literal("facing")
                                .then(
                                    literal("entity").then(
                                        argument("facingEntity", EntityArgumentType::Entity)
                                            .executes(EntitiesToPosFacingEntityExecutor {
                                                has_anchor: false,
                                            })
                                            .then(
                                                argument("facingAnchor", EntityAnchorArgumentType)
                                                    .executes(EntitiesToPosFacingEntityExecutor {
                                                        has_anchor: true,
                                                    }),
                                            ),
                                    ),
                                )
                                .then(
                                    argument("facingLocation", Vec3ArgumentType::Default)
                                        .executes(EntitiesToPosFacingPosExecutor),
                                ),
                        ),
                )
                .then(
                    argument("destination", EntityArgumentType::Entity)
                        .executes(EntitiesToEntityExecutor),
                ),
        );

    dispatcher.register_with_aliases(cmd, &["tp"]);
}
