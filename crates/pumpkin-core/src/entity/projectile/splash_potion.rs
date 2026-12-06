use crate::entity::projectile::owner::ProjectileOwner;
use std::sync::{Arc, RwLock};

use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{
    Block, BlockId,
    entity::EntityType,
    item::Item,
    sound::{Sound, SoundCategory},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::java::client::play::CWorldEvent;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::{boundingbox::BoundingBox, vector2::Vector2};
use pumpkin_util::math::{position::BlockPos, vector2::to_chunk_pos};
use pumpkin_world::world::BlockFlags;

const GRAVITY: f64 = 0.05;

pub struct SplashPotionEntity {
    pub thrown: ThrownItemEntity,
    pub item_stack: RwLock<ItemStack>,
    impact: RwLock<Option<FixedImpact>>,
}

#[derive(Clone, Copy)]
struct FixedImpact {
    target: uuid::Uuid,
    hit: Vector3<f64>,
}

const FIXED_IMPACT: &str = "moddedmc:fixed_splash_impact";

impl FixedImpact {
    fn read(nbt: &NbtCompound) -> Option<Self> {
        let impact = nbt.get_compound(FIXED_IMPACT)?;
        let [x, y, z] = [
            impact.get_double("x")?,
            impact.get_double("y")?,
            impact.get_double("z")?,
        ];
        if ![x, y, z].into_iter().all(f64::is_finite) {
            return None;
        }
        Some(Self {
            target: impact.get_uuid("target")?,
            hit: Vector3::new(x, y, z),
        })
    }
}

impl SplashPotionEntity {
    pub fn new(entity: Entity) -> Self {
        entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: GRAVITY,
        };

        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(1, &pumpkin_data::item::Item::SPLASH_POTION)),
            impact: RwLock::new(None),
        }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(1, &pumpkin_data::item::Item::SPLASH_POTION)),
            impact: RwLock::new(None),
        }
    }

    pub fn set_item_stack(&self, item_stack: ItemStack) {
        let mut write = self
            .item_stack
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *write = item_stack;
    }

    pub fn hurts_water_sensitive_entities(&self) -> bool {
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        potion_has_tag(
            &stack,
            pumpkin_data::tag::Potion::MINECRAFT_HURTS_WATER_SENSITIVE_ENTITIES,
        )
    }

    /// Capture the native potion that a detached use splashes against a living target.
    pub fn fixed_impact_record(
        world: &Arc<crate::world::World>,
        target: &dyn EntityBase,
        stack: ItemStack,
    ) -> Option<NbtCompound> {
        let actor = target.get_entity();
        if stack.item != &Item::SPLASH_POTION
            || stack.item_count != 1
            || !target.get_living_entity()?.is_alive()
            || target.is_spectator()
            || !Arc::ptr_eq(world, &actor.world.load_full())
        {
            return None;
        }
        let feet = actor.pos.load();
        let hit = Vector3::new(feet.x, actor.get_eye_y(), feet.z);
        let half_width = f64::from(actor.entity_dimension.load().width) / 2.0;
        let origin = Vector3::new(hit.x + half_width, hit.y, hit.z + half_width);
        let splash = Self::new(Entity::new(
            world.clone(),
            origin,
            &EntityType::SPLASH_POTION,
        ));
        splash.set_item_stack(stack);
        *splash
            .impact
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FixedImpact {
            target: actor.entity_uuid,
            hit,
        });
        let mut record = NbtCompound::new();
        splash.write_nbt(&mut record);
        Some(record)
    }

    pub fn is_fixed_impact_record(nbt: &NbtCompound) -> bool {
        FixedImpact::read(nbt).is_some()
            && nbt
                .get_compound("Item")
                .and_then(ItemStack::read_item_stack)
                .is_some_and(|stack| stack.item == &Item::SPLASH_POTION && stack.item_count == 1)
    }
}

fn is_water_potion(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        .and_then(|pc| pc.potion_id)
        == Some(pumpkin_data::potion::Potion::WATER.id as i32)
}

fn potion_has_tag(stack: &ItemStack, tag: pumpkin_data::tag::Tag) -> bool {
    let (names, ids, _) = tag;
    stack
        .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        .and_then(|contents| contents.potion_id)
        .and_then(|id| u8::try_from(id).ok())
        .and_then(pumpkin_data::potion::Potion::from_id)
        .is_some_and(|potion| names.contains(&potion.name) || ids.contains(&u16::from(potion.id)))
}

fn rehydrates_axolotls(stack: &ItemStack) -> bool {
    potion_has_tag(
        stack,
        pumpkin_data::tag::Potion::MINECRAFT_REHYDRATES_AXOLOTLS,
    )
}

pub(crate) fn rehydrate_axolotls_around(
    world: &Arc<crate::world::World>,
    stack: &ItemStack,
    search_box: &BoundingBox,
) {
    if !rehydrates_axolotls(stack) {
        return;
    }
    for entity in world.get_all_at_box(search_box) {
        if let Some(axolotl) = entity
            .cast_any()
            .downcast_ref::<crate::entity::passive::axolotl::AxolotlEntity>()
        {
            axolotl.rehydrate();
        }
    }
}

/// Extinguishes fire and candles at the hit position and its four horizontal neighbors.
fn extinguish_fire(world: &Arc<crate::world::World>, hit_pos: Vector3<f64>) {
    let air_state_id = Block::AIR.default_state.id;

    let neighbors = [
        hit_pos,
        Vector3::new(hit_pos.x + 1.0, hit_pos.y, hit_pos.z),
        Vector3::new(hit_pos.x - 1.0, hit_pos.y, hit_pos.z),
        Vector3::new(hit_pos.x, hit_pos.y, hit_pos.z + 1.0),
        Vector3::new(hit_pos.x, hit_pos.y, hit_pos.z - 1.0),
    ];

    for p in neighbors {
        let pos = BlockPos(Vector3::new(
            p.x.floor() as i32,
            p.y.floor() as i32,
            p.z.floor() as i32,
        ));
        let state_id = world.get_block_state_id(&pos);
        let raw_block_id = state_id.to_block_id();
        if raw_block_id == BlockId::FIRE || raw_block_id == BlockId::SOUL_FIRE {
            world.set_block_state(&pos, air_state_id, BlockFlags::NOTIFY_ALL);
        } else {
            crate::block::blocks::candles::CandleBlock::extinguish(world, &pos);
        }
    }
}

pub(crate) fn extinguish_fire_if_water_potion(
    world: &Arc<crate::world::World>,
    hit_pos: Vector3<f64>,
    stack: &ItemStack,
) {
    if is_water_potion(stack) {
        extinguish_fire(world, hit_pos);
    }
}

impl EntityBase for SplashPotionEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(stack) = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_nbt()
        {
            nbt.put_compound("Item", stack);
        }
        if let Some(fixed) = &*self
            .impact
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            let mut saved = NbtCompound::new();
            saved.put_uuid("target", fixed.target);
            saved.put_double("x", fixed.hit.x);
            saved.put_double("y", fixed.hit.y);
            saved.put_double("z", fixed.hit.z);
            nbt.put_compound(FIXED_IMPACT, saved);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        if let Some(stack) = nbt
            .get_compound("Item")
            .and_then(ItemStack::read_item_stack)
            && stack.item == &Item::SPLASH_POTION
        {
            self.set_item_stack(stack.copy_with_count(1));
            *self
                .impact
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = FixedImpact::read(nbt);
        }
    }

    fn hurt_knockback_direction(&self, hurt: &Entity) -> Option<(f64, f64)> {
        super::knockback_away_from(self.get_entity(), hurt)
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Sync the item stack
        entity.set_synced_data(
            pumpkin_data::tracked_data::splash_potion::ITEM_STACK,
            pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer::from(stack.clone()),
        );
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let fixed = *self
            .impact
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(fixed) = fixed {
            let world = self.get_entity().world.load();
            let mut position = self.get_entity().pos.load();
            position.y = world
                .get_entity_by_uuid(fixed.target)
                .map_or(fixed.hit.y, |target| target.get_entity().pos.load().y);
            world.play_sound_fine(
                Sound::EntitySplashPotionThrow,
                SoundCategory::Players,
                &position,
                0.5,
                0.4 / (rand::random::<f32>() * 0.4 + 0.8),
            );
            self.splash_at(fixed.hit);
            self.get_entity().remove();
            return;
        }
        self.thrown.process_tick(caller, server);
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, hit: crate::entity::projectile::ProjectileHit) {
        self.splash_at(hit.hit_pos());
    }
}

impl SplashPotionEntity {
    #[allow(clippy::too_many_lines)]
    fn splash_at(&self, hit_pos: Vector3<f64>) {
        let world = self.get_entity().world.load();

        // Extinguish fire if it's a water potion
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        extinguish_fire_if_water_potion(&world, hit_pos, &stack);

        // Send impact entity status (plays break particles)
        world.send_entity_status(
            self.get_entity(),
            pumpkin_data::entity::EntityStatus::Death,
            pumpkin_protocol::bedrock::server::actor_event::ActorEventID::Death,
        );

        let effects = crate::item::potion::PotionContents::read_potion_effects(&stack);

        // Calculate color: custom_color if present, else blend of effects, else default water color
        let mut color = 0x385dc6; // default water-like color
        if let Some(pc) =
            stack.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        {
            if let Some(c) = pc.custom_color {
                color = c;
            } else if !effects.is_empty() {
                let mut r_sum = 0.0;
                let mut g_sum = 0.0;
                let mut b_sum = 0.0;
                let count = effects.len() as f32;
                for (eff, _, _, _, _, _) in &effects {
                    let c = eff.color;
                    r_sum += ((c >> 16) & 0xFF) as f32;
                    g_sum += ((c >> 8) & 0xFF) as f32;
                    b_sum += (c & 0xFF) as f32;
                }
                let r = (r_sum / count) as i32;
                let g = (g_sum / count) as i32;
                let b = (b_sum / count) as i32;
                color = (r << 16) | (g << 8) | b;
            }
        } else if !effects.is_empty() {
            let mut r_sum = 0.0;
            let mut g_sum = 0.0;
            let mut b_sum = 0.0;
            let count = effects.len() as f32;
            for (eff, _, _, _, _, _) in &effects {
                let c = eff.color;
                r_sum += ((c >> 16) & 0xFF) as f32;
                g_sum += ((c >> 8) & 0xFF) as f32;
                b_sum += (c & 0xFF) as f32;
            }
            let r = (r_sum / count) as i32;
            let g = (g_sum / count) as i32;
            let b = (b_sum / count) as i32;
            color = (r << 16) | (g << 8) | b;
        }

        // Play splash particles
        let has_instant = effects.iter().any(|(e, _, _, _, _, _)| {
            e.id == pumpkin_data::effect::StatusEffect::INSTANT_DAMAGE.id
                || e.id == pumpkin_data::effect::StatusEffect::INSTANT_HEALTH.id
        });
        let event_id = if has_instant { 2007 } else { 2002 };

        // Convert hit_pos to BlockPos
        let block_pos = BlockPos(Vector3::new(
            hit_pos.x.floor() as i32,
            hit_pos.y.floor() as i32,
            hit_pos.z.floor() as i32,
        ));
        world.broadcast_to_chunk(
            to_chunk_pos(&Vector2::new(block_pos.0.x, block_pos.0.z)),
            &CWorldEvent::new(event_id, block_pos, color, false),
        );

        let search_box = self.get_entity().bounding_box.load().expand(4.0, 2.0, 4.0);
        rehydrate_axolotls_around(&world, &stack, &search_box);
        if self.hurts_water_sensitive_entities() {
            let owner = self.thrown.owner.get(&world);
            let potion_pos = self.get_entity().pos.load();
            for entity in world.get_all_at_box(&search_box) {
                if entity.get_living_entity().is_some()
                    && entity.is_sensitive_to_water()
                    && entity
                        .get_entity()
                        .pos
                        .load()
                        .squared_distance_to_vec(&potion_pos)
                        < 16.0
                {
                    entity.damage_with_context(
                        entity.as_ref(),
                        1.0,
                        pumpkin_data::damage::DamageType::INDIRECT_MAGIC,
                        None,
                        Some(self),
                        owner.as_deref(),
                    );
                }
            }
        }

        // If no effects, just splash (like water bottles)
        if effects.is_empty() {
            return;
        }

        let potion = self.get_entity();
        let delta = hit_pos - potion.pos.load();
        let body = potion.bounding_box.load();
        let impact = BoundingBox::new(body.min + delta, body.max + delta);
        let candidates = world.get_all_at_box(&impact.expand(4.0, 2.0, 4.0));
        let margin = f64::from(
            ((potion.tick_count.load(std::sync::atomic::Ordering::Relaxed) - 2) as f32 / 20.0)
                .clamp(0.0, 0.3),
        );
        let mut affected: Vec<(Arc<dyn EntityBase>, f32)> = Vec::new();
        for cand in candidates {
            if cand
                .get_living_entity()
                .is_some_and(crate::entity::living::LivingEntity::is_alive)
                && !cand.is_spectator()
            {
                let body = cand
                    .get_entity()
                    .bounding_box
                    .load()
                    .expand(margin, margin, margin);
                if let Some(scale) = splash_strength(impact, body) {
                    affected.push((cand, scale));
                }
            }
        }

        let affected_ids: Vec<i32> = affected
            .iter()
            .map(|(c, _)| c.get_entity().entity_id)
            .collect();
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::potion_splash::PotionSplashEvent::new(
                    self.get_entity().entity_id,
                    block_pos,
                    stack.item.registry_key.to_string(),
                    affected_ids,
                );
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return;
            }
            affected.retain(|(c, _)| event.affected_entities.contains(&c.get_entity().entity_id));
        }

        let owner = self.thrown.owner.get(&world);
        let effect_source: &dyn crate::entity::EntityBase = owner.as_deref().unwrap_or(self);
        let duration_scale = f64::from(
            stack
                .get_data_component::<pumpkin_data::data_component_impl::PotionDurationScaleImpl>()
                .map_or(1.0, |data| data.scale),
        );
        for (cand, scale) in affected {
            if let Some(living) = cand.get_living_entity() {
                for &(effect_type, duration, amplifier, ambient, show_particles, _) in &effects {
                    if living.apply_instant_effect(
                        effect_type,
                        amplifier,
                        Some(f64::from(scale)),
                        Some(crate::entity::living::EffectSource {
                            direct: self,
                            owner: owner.as_deref(),
                        }),
                    ) {
                        continue;
                    }
                    let duration = if duration == -1 {
                        -1
                    } else {
                        (f64::from(scale) * f64::from(duration) * duration_scale + 0.5) as i32
                    };
                    if duration == -1 || duration > 20 {
                        living.add_effect_with_source(
                            pumpkin_data::potion::Effect {
                                effect_type,
                                duration,
                                amplifier,
                                ambient,
                                show_particles,
                                show_icon: show_particles,
                                blend: false,
                            },
                            Some(effect_source),
                        );
                    }
                }
            }
        }
    }
}

fn splash_strength(impact: BoundingBox, target: BoundingBox) -> Option<f32> {
    let gap = |a_min: f64, a_max: f64, b_min: f64, b_max: f64| {
        (a_min - b_max).max(b_min - a_max).max(0.0)
    };
    let dx = gap(impact.min.x, impact.max.x, target.min.x, target.max.x);
    let dy = gap(impact.min.y, impact.max.y, target.min.y, target.max.y);
    let dz = gap(impact.min.z, impact.max.z, target.min.z, target.max.z);
    let distance_squared = dx * dx + dy * dy + dz * dz;
    (distance_squared < 16.0).then(|| (1.0 - distance_squared.sqrt() / 4.0) as f32)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use pumpkin_data::{
        data_component::DataComponent, data_component_impl::PotionContentsImpl, entity::EntityType,
        item::Item, potion::Potion,
    };

    use super::*;
    use crate::entity::{ai::test_support::world, passive::axolotl::AxolotlEntity};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn splash_strength_measures_between_bounding_boxes() {
        let impact = BoundingBox::new(Vector3::new(0.0, 0.0, 0.0), Vector3::new(1.0, 1.0, 1.0));
        let target =
            |x| BoundingBox::new(Vector3::new(x, 0.0, 0.0), Vector3::new(x + 1.0, 2.0, 1.0));
        assert_eq!(splash_strength(impact, target(1.0)), Some(1.0));
        assert_eq!(splash_strength(impact, target(3.0)), Some(0.5));
        assert_eq!(splash_strength(impact, target(5.0)), None);
    }

    fn potion_stack(potion: &Potion) -> ItemStack {
        ItemStack::new_with_component(
            1,
            &Item::SPLASH_POTION,
            vec![(
                DataComponent::PotionContents,
                Some(Box::new(PotionContentsImpl {
                    potion_id: Some(i32::from(potion.id)),
                    custom_color: None,
                    custom_effects: Vec::new(),
                    custom_name: None,
                }) as Box<_>),
            )],
        )
    }

    fn axolotl_at(world: &Arc<crate::world::World>, x: f64, y: f64) -> Arc<AxolotlEntity> {
        let axolotl = AxolotlEntity::new(Entity::new(
            world.clone(),
            Vector3::new(x, y, 0.0),
            &EntityType::AXOLOTL,
        ));
        axolotl
            .get_entity()
            .air_supply
            .store(100, Ordering::Relaxed);
        world.spawn_entity(axolotl.clone());
        axolotl
    }

    #[tokio::test]
    async fn a_thrown_water_potion_rehydrates_the_axolotls_it_lands_next_to() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let throw = |stack: ItemStack| {
            let potion = SplashPotionEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.0, 64.0, 0.0),
                &EntityType::SPLASH_POTION,
            ));
            *potion
                .item_stack
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = stack;
            potion.on_hit(crate::entity::projectile::ProjectileHit::Block {
                pos: BlockPos(Vector3::new(0, 63, 0)),
                face: pumpkin_data::BlockDirection::Up,
                hit_pos: Vector3::new(0.0, 64.0, 0.0),
                normal: Vector3::new(0.0, 1.0, 0.0),
                world_border: false,
            });
        };
        let air =
            |axolotl: &Arc<AxolotlEntity>| axolotl.get_entity().air_supply.load(Ordering::Relaxed);
        let near = axolotl_at(&world, 2.0, 64.0);
        let far = axolotl_at(&world, 9.0, 64.0);

        throw(potion_stack(&Potion::AWKWARD));
        let awkward = (air(&near), air(&far));
        throw(potion_stack(&Potion::WATER));
        let water = (air(&near), air(&far));
        near.get_entity().air_supply.store(100, Ordering::Relaxed);
        let lingering = super::super::lingering_potion::LingeringPotionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::LINGERING_POTION,
        ));
        lingering.set_item_stack(potion_stack(&Potion::WATER));
        lingering.on_hit(crate::entity::projectile::ProjectileHit::Block {
            pos: BlockPos(Vector3::new(0, 63, 0)),
            face: pumpkin_data::BlockDirection::Up,
            hit_pos: Vector3::new(0.0, 64.0, 0.0),
            normal: Vector3::new(0.0, 1.0, 0.0),
            world_border: false,
        });
        let lingering_water = (air(&near), air(&far));
        world.level.shutdown().await;

        assert_eq!(awkward, (100, 100));
        assert_eq!(water, (1900, 100));
        assert_eq!(lingering_water, (1900, 100));
        Ok(())
    }
}
