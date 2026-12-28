use pumpkin_data::block_state::PistonBehavior;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI8, AtomicI32, AtomicU8, AtomicU32, Ordering},
};

use pumpkin_data::{damage::DamageType, item_stack::ItemStack};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::{
    codec::{item_stack_seralizer::ItemStackSerializer, var_int::VarInt},
    java::client::play::MetadataSerializer,
    ser::{NetworkWriteExt, WritingError},
};
use pumpkin_util::{math::vector3::Vector3, text::TextComponent};

use crate::{
    entity::{Entity, EntityBase, living::LivingEntity},
    server::Server,
};

#[derive(Clone, Copy, Debug)]
pub struct Vector3fSerializer(pub f32, pub f32, pub f32);

impl MetadataSerializer for Vector3fSerializer {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &pumpkin_util::version::JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_f32(self.0)?;
        writer.write_f32(self.1)?;
        writer.write_f32(self.2)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct QuaternionfSerializer(pub f32, pub f32, pub f32, pub f32);

impl MetadataSerializer for QuaternionfSerializer {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &pumpkin_util::version::JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        writer.write_f32(self.0)?;
        writer.write_f32(self.1)?;
        writer.write_f32(self.2)?;
        writer.write_f32(self.3)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DisplayTransform {
    pub translation: Vector3<f32>,
    pub scale: Vector3<f32>,
    pub left_rotation: [f32; 4],
    pub right_rotation: [f32; 4],
}

impl Default for DisplayTransform {
    fn default() -> Self {
        Self {
            translation: Vector3::new(0.0, 0.0, 0.0),
            scale: Vector3::new(1.0, 1.0, 1.0),
            left_rotation: [0.0, 0.0, 0.0, 1.0],
            right_rotation: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

pub struct DisplayEntity {
    pub entity: Entity,
    pub interpolation_start_delta_ticks: AtomicI32,
    pub interpolation_duration: AtomicI32,
    pub teleport_duration: AtomicI32,
    pub view_range: AtomicU32,
    pub shadow_radius: AtomicU32,
    pub shadow_strength: AtomicU32,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub glow_color_override: AtomicI32,
    pub billboard: AtomicU8,
    pub brightness: AtomicI32,
    pub transform: Mutex<DisplayTransform>,
}

impl DisplayEntity {
    pub fn new(entity: Entity) -> Self {
        entity.no_physics.store(true, Ordering::Relaxed);
        Self {
            entity,
            interpolation_start_delta_ticks: AtomicI32::new(0),
            interpolation_duration: AtomicI32::new(0),
            teleport_duration: AtomicI32::new(0),
            view_range: AtomicU32::new(1.0f32.to_bits()),
            shadow_radius: AtomicU32::new(0.0f32.to_bits()),
            shadow_strength: AtomicU32::new(1.0f32.to_bits()),
            width: AtomicU32::new(0.0f32.to_bits()),
            height: AtomicU32::new(0.0f32.to_bits()),
            glow_color_override: AtomicI32::new(-1),
            billboard: AtomicU8::new(0),
            brightness: AtomicI32::new(-1),
            transform: Mutex::new(DisplayTransform::default()),
        }
    }

    pub fn get_interpolation_start_delta_ticks(&self) -> i32 {
        self.interpolation_start_delta_ticks.load(Ordering::Relaxed)
    }

    pub fn set_interpolation_start_delta_ticks(&self, ticks: i32) {
        self.interpolation_start_delta_ticks
            .store(ticks, Ordering::Relaxed);
        // Forced like vanilla `setTransformationInterpolationDelay`: resending the same delay is
        // what restarts the client's interpolation for a new transformation.
        self.entity.set_synced_data_forced(
            pumpkin_data::tracked_data::display::START_INTERPOLATION,
            VarInt(ticks),
        );
    }

    /// Start a new client transform blend, including successive zero-delay updates.
    pub fn restart_interpolation(&self) {
        self.interpolation_start_delta_ticks
            .store(0, Ordering::Relaxed);
        self.entity.synched_data.set_force(
            pumpkin_data::tracked_data::display::START_INTERPOLATION,
            VarInt(0),
        );
    }

    pub fn get_interpolation_duration(&self) -> i32 {
        self.interpolation_duration.load(Ordering::Relaxed)
    }

    pub fn set_interpolation_duration(&self, duration: i32) {
        if self
            .interpolation_duration
            .swap(duration, Ordering::Relaxed)
            == duration
        {
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::INTERPOLATION_DURATION,
            VarInt(duration),
        );
    }

    pub fn get_teleport_duration(&self) -> i32 {
        self.teleport_duration.load(Ordering::Relaxed)
    }

    pub fn set_teleport_duration(&self, duration: i32) {
        if self.teleport_duration.swap(duration, Ordering::Relaxed) == duration {
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::TELEPORT_DURATION,
            VarInt(duration),
        );
    }

    pub fn get_translation(&self) -> Vector3<f32> {
        self.transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .translation
    }

    pub fn set_translation(&self, translation: Vector3<f32>) {
        let mut transform = self
            .transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = transform.translation;
        if prev.x.to_bits() == translation.x.to_bits()
            && prev.y.to_bits() == translation.y.to_bits()
            && prev.z.to_bits() == translation.z.to_bits()
        {
            return;
        }
        transform.translation = translation;
        drop(transform);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::TRANSLATION,
            Vector3fSerializer(translation.x, translation.y, translation.z),
        );
    }

    pub fn get_scale(&self) -> Vector3<f32> {
        self.transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scale
    }

    pub fn set_scale(&self, scale: Vector3<f32>) {
        let mut transform = self
            .transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = transform.scale;
        if prev.x.to_bits() == scale.x.to_bits()
            && prev.y.to_bits() == scale.y.to_bits()
            && prev.z.to_bits() == scale.z.to_bits()
        {
            return;
        }
        transform.scale = scale;
        drop(transform);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::SCALE,
            Vector3fSerializer(scale.x, scale.y, scale.z),
        );
    }

    pub fn get_left_rotation(&self) -> [f32; 4] {
        self.transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .left_rotation
    }

    pub fn set_left_rotation(&self, left_rotation: [f32; 4]) {
        let mut transform = self
            .transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if transform.left_rotation.map(f32::to_bits) == left_rotation.map(f32::to_bits) {
            return;
        }
        transform.left_rotation = left_rotation;
        drop(transform);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::LEFT_ROTATION,
            QuaternionfSerializer(
                left_rotation[0],
                left_rotation[1],
                left_rotation[2],
                left_rotation[3],
            ),
        );
    }

    pub fn get_right_rotation(&self) -> [f32; 4] {
        self.transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .right_rotation
    }

    pub fn set_right_rotation(&self, right_rotation: [f32; 4]) {
        let mut transform = self
            .transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if transform.right_rotation.map(f32::to_bits) == right_rotation.map(f32::to_bits) {
            return;
        }
        transform.right_rotation = right_rotation;
        drop(transform);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::RIGHT_ROTATION,
            QuaternionfSerializer(
                right_rotation[0],
                right_rotation[1],
                right_rotation[2],
                right_rotation[3],
            ),
        );
    }

    pub fn get_billboard(&self) -> u8 {
        self.billboard.load(Ordering::Relaxed)
    }

    pub fn set_billboard(&self, billboard: u8) {
        if self.billboard.swap(billboard, Ordering::Relaxed) == billboard {
            return;
        }
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::BILLBOARD, billboard);
    }

    pub fn get_brightness(&self) -> i32 {
        self.brightness.load(Ordering::Relaxed)
    }

    pub fn set_brightness(&self, brightness: i32) {
        if self.brightness.swap(brightness, Ordering::Relaxed) == brightness {
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::BRIGHTNESS,
            VarInt(brightness),
        );
    }

    pub fn get_view_range(&self) -> f32 {
        f32::from_bits(self.view_range.load(Ordering::Relaxed))
    }

    pub fn set_view_range(&self, view_range: f32) {
        let bits = view_range.to_bits();
        if self.view_range.swap(bits, Ordering::Relaxed) == bits {
            return;
        }
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::VIEW_RANGE, view_range);
    }

    pub fn get_shadow_radius(&self) -> f32 {
        f32::from_bits(self.shadow_radius.load(Ordering::Relaxed))
    }

    pub fn set_shadow_radius(&self, shadow_radius: f32) {
        let bits = shadow_radius.to_bits();
        if self.shadow_radius.swap(bits, Ordering::Relaxed) == bits {
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::SHADOW_RADIUS,
            shadow_radius,
        );
    }

    pub fn get_shadow_strength(&self) -> f32 {
        f32::from_bits(self.shadow_strength.load(Ordering::Relaxed))
    }

    pub fn set_shadow_strength(&self, shadow_strength: f32) {
        let bits = shadow_strength.to_bits();
        if self.shadow_strength.swap(bits, Ordering::Relaxed) == bits {
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::SHADOW_STRENGTH,
            shadow_strength,
        );
    }

    pub fn get_display_width(&self) -> f32 {
        f32::from_bits(self.width.load(Ordering::Relaxed))
    }

    pub fn set_display_width(&self, width: f32) {
        let bits = width.to_bits();
        if self.width.swap(bits, Ordering::Relaxed) == bits {
            return;
        }
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::WIDTH, width);
    }

    pub fn get_display_height(&self) -> f32 {
        f32::from_bits(self.height.load(Ordering::Relaxed))
    }

    pub fn set_display_height(&self, height: f32) {
        let bits = height.to_bits();
        if self.height.swap(bits, Ordering::Relaxed) == bits {
            return;
        }
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::HEIGHT, height);
    }

    pub fn get_glow_color_override(&self) -> i32 {
        self.glow_color_override.load(Ordering::Relaxed)
    }

    pub fn set_glow_color_override(&self, color: i32) {
        if self.glow_color_override.swap(color, Ordering::Relaxed) == color {
            return;
        }
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::GLOW_COLOR_OVERRIDE,
            VarInt(color),
        );
    }

    #[allow(clippy::too_many_lines)]
    pub fn init_display_data_tracker(&self) {
        let view_range = self.get_view_range();
        let shadow_radius = self.get_shadow_radius();
        let shadow_strength = self.get_shadow_strength();
        let width = self.get_display_width();
        let height = self.get_display_height();
        let DisplayTransform {
            translation,
            scale,
            left_rotation,
            right_rotation,
        } = *self
            .transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::START_INTERPOLATION,
            VarInt(self.interpolation_start_delta_ticks.load(Ordering::Relaxed)),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::INTERPOLATION_DURATION,
            VarInt(self.interpolation_duration.load(Ordering::Relaxed)),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::TRANSLATION,
            Vector3fSerializer(translation.x, translation.y, translation.z),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::SCALE,
            Vector3fSerializer(scale.x, scale.y, scale.z),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::LEFT_ROTATION,
            QuaternionfSerializer(
                left_rotation[0],
                left_rotation[1],
                left_rotation[2],
                left_rotation[3],
            ),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::RIGHT_ROTATION,
            QuaternionfSerializer(
                right_rotation[0],
                right_rotation[1],
                right_rotation[2],
                right_rotation[3],
            ),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::BILLBOARD,
            self.billboard.load(Ordering::Relaxed),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::BRIGHTNESS,
            VarInt(self.brightness.load(Ordering::Relaxed)),
        );
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::VIEW_RANGE, view_range);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::SHADOW_RADIUS,
            shadow_radius,
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::SHADOW_STRENGTH,
            shadow_strength,
        );
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::WIDTH, width);
        self.entity
            .set_synced_data(pumpkin_data::tracked_data::display::HEIGHT, height);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::TELEPORT_DURATION,
            VarInt(self.teleport_duration.load(Ordering::Relaxed)),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::display::GLOW_COLOR_OVERRIDE,
            VarInt(self.glow_color_override.load(Ordering::Relaxed)),
        );
    }

    pub fn write_display_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int(
            "interpolation_duration",
            self.interpolation_duration.load(Ordering::Relaxed),
        );
        nbt.put_int(
            "start_interpolation",
            self.interpolation_start_delta_ticks.load(Ordering::Relaxed),
        );
        nbt.put_float("view_range", self.get_view_range());
        nbt.put_float("shadow_radius", self.get_shadow_radius());
        nbt.put_float("shadow_strength", self.get_shadow_strength());
        nbt.put_float("width", self.get_display_width());
        nbt.put_float("height", self.get_display_height());
        nbt.put_int(
            "teleport_duration",
            self.teleport_duration.load(Ordering::Relaxed),
        );

        let billboard_str = match self.billboard.load(Ordering::Relaxed) {
            1 => "vertical",
            2 => "horizontal",
            3 => "center",
            _ => "fixed",
        };
        nbt.put_string("billboard", billboard_str.into());

        let brightness = self.brightness.load(Ordering::Relaxed);
        if brightness != -1 {
            let block = brightness & 0xF;
            let sky = (brightness >> 4) & 0xF;
            let mut b_compound = NbtCompound::new();
            b_compound.put_int("block", block);
            b_compound.put_int("sky", sky);
            nbt.put("brightness", NbtTag::Compound(b_compound));
        }

        let glow_color_override = self.glow_color_override.load(Ordering::Relaxed);
        if glow_color_override != -1 {
            nbt.put_int("glow_color_override", glow_color_override);
        }

        let mut transform = NbtCompound::new();
        let DisplayTransform {
            translation: trans,
            scale,
            left_rotation: left_rot,
            right_rotation: right_rot,
        } = *self
            .transform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        transform.put(
            "translation",
            NbtTag::List(vec![trans.x.into(), trans.y.into(), trans.z.into()]),
        );
        transform.put(
            "scale",
            NbtTag::List(vec![scale.x.into(), scale.y.into(), scale.z.into()]),
        );
        transform.put(
            "left_rotation",
            NbtTag::List(vec![
                left_rot[0].into(),
                left_rot[1].into(),
                left_rot[2].into(),
                left_rot[3].into(),
            ]),
        );
        transform.put(
            "right_rotation",
            NbtTag::List(vec![
                right_rot[0].into(),
                right_rot[1].into(),
                right_rot[2].into(),
                right_rot[3].into(),
            ]),
        );
        nbt.put("transformation", NbtTag::Compound(transform));
    }

    pub fn read_display_nbt(&self, nbt: &NbtCompound) {
        if let Some(dur) = nbt.get_int("interpolation_duration") {
            self.interpolation_duration.store(dur, Ordering::Relaxed);
        }
        if let Some(start) = nbt.get_int("start_interpolation") {
            self.interpolation_start_delta_ticks
                .store(start, Ordering::Relaxed);
        }
        if let Some(vr) = nbt.get_float("view_range") {
            self.view_range.store(vr.to_bits(), Ordering::Relaxed);
        }
        if let Some(sr) = nbt.get_float("shadow_radius") {
            self.shadow_radius.store(sr.to_bits(), Ordering::Relaxed);
        }
        if let Some(ss) = nbt.get_float("shadow_strength") {
            self.shadow_strength.store(ss.to_bits(), Ordering::Relaxed);
        }
        if let Some(w) = nbt.get_float("width") {
            self.width.store(w.to_bits(), Ordering::Relaxed);
        }
        if let Some(h) = nbt.get_float("height") {
            self.height.store(h.to_bits(), Ordering::Relaxed);
        }
        if let Some(glow) = nbt.get_int("glow_color_override") {
            self.glow_color_override.store(glow, Ordering::Relaxed);
        }
        if let Some(bb) = nbt.get_string("billboard") {
            let mode = match bb {
                "vertical" => 1,
                "horizontal" => 2,
                "center" => 3,
                _ => 0,
            };
            self.billboard.store(mode, Ordering::Relaxed);
        }

        if let Some(b) = nbt.get_compound("brightness") {
            let block = b.get_int("block").unwrap_or(0);
            let sky = b.get_int("sky").unwrap_or(0);
            self.brightness
                .store((sky << 4) | (block & 0xF), Ordering::Relaxed);
        }

        if let Some(transform) = nbt.get_compound("transformation") {
            let mut state = self
                .transform
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(t_list) = transform.get_list("translation")
                && t_list.len() >= 3
            {
                let x = t_list[0].extract_float().unwrap_or(0.0);
                let y = t_list[1].extract_float().unwrap_or(0.0);
                let z = t_list[2].extract_float().unwrap_or(0.0);
                state.translation = Vector3::new(x, y, z);
            }
            if let Some(s_list) = transform.get_list("scale")
                && s_list.len() >= 3
            {
                let x = s_list[0].extract_float().unwrap_or(1.0);
                let y = s_list[1].extract_float().unwrap_or(1.0);
                let z = s_list[2].extract_float().unwrap_or(1.0);
                state.scale = Vector3::new(x, y, z);
            }
            if let Some(lr_list) = transform.get_list("left_rotation")
                && lr_list.len() >= 4
            {
                let x = lr_list[0].extract_float().unwrap_or(0.0);
                let y = lr_list[1].extract_float().unwrap_or(0.0);
                let z = lr_list[2].extract_float().unwrap_or(0.0);
                let w = lr_list[3].extract_float().unwrap_or(1.0);
                state.left_rotation = [x, y, z, w];
            }
            if let Some(rr_list) = transform.get_list("right_rotation")
                && rr_list.len() >= 4
            {
                let x = rr_list[0].extract_float().unwrap_or(0.0);
                let y = rr_list[1].extract_float().unwrap_or(0.0);
                let z = rr_list[2].extract_float().unwrap_or(0.0);
                let w = rr_list[3].extract_float().unwrap_or(1.0);
                state.right_rotation = [x, y, z, w];
            }
        }
    }
}

pub struct BlockDisplayEntity {
    pub display: DisplayEntity,
    pub block_state: AtomicI32,
    transient: bool,
}

impl BlockDisplayEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        Self::with_transience(entity, false)
    }

    /// A display that is never saved with its chunk, for content mods that draw moving blocks.
    pub fn transient(entity: Entity) -> Arc<Self> {
        Self::with_transience(entity, true)
    }

    fn with_transience(entity: Entity, transient: bool) -> Arc<Self> {
        Arc::new(Self {
            display: DisplayEntity::new(entity),
            block_state: AtomicI32::new(0),
            transient,
        })
    }

    pub fn get_block_state(&self) -> i32 {
        self.block_state.load(Ordering::Relaxed)
    }

    pub fn set_block_state(&self, block_state: i32) {
        self.block_state.store(block_state, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::block_display::BLOCK_STATE,
            VarInt(i32::from(
                pumpkin_data::BlockStateId::runtime_or_air(block_state as u32)
                    .block_display_view()
                    .as_u16(),
            )),
        );
    }
}

impl EntityBase for BlockDisplayEntity {
    fn saves_with_chunk(&self) -> bool {
        !self.transient
    }

    fn piston_push_reaction(&self) -> PistonBehavior {
        PistonBehavior::Ignore
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.display.write_display_nbt(nbt);
        nbt.put_int("block_state", self.block_state.load(Ordering::Relaxed));
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.display.read_display_nbt(nbt);
        if let Some(state) = nbt.get_int("block_state") {
            self.block_state.store(state, Ordering::Relaxed);
        }
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {}

    fn init_data_tracker(&self) {
        self.display.init_display_data_tracker();
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::block_display::BLOCK_STATE,
            VarInt(i32::from(
                pumpkin_data::BlockStateId::runtime_or_air(
                    self.block_state.load(Ordering::Relaxed) as u32,
                )
                .block_display_view()
                .as_u16(),
            )),
        );
    }

    fn get_entity(&self) -> &Entity {
        &self.display.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_pushable(&self) -> bool {
        false
    }

    fn is_pushed_by_fluids(&self) -> bool {
        false
    }

    fn can_hit(&self) -> bool {
        false
    }

    fn ignore_explosion(
        &self,
        _explosion: &crate::world::Explosion<'_>,
        _world: &crate::world::World,
    ) -> bool {
        true
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        false
    }
}

pub struct ItemDisplayEntity {
    pub display: DisplayEntity,
    pub item_stack: Mutex<ItemStack>,
    pub item_display: AtomicU8,
    transient: bool,
    tameable_seat: AtomicBool,
}

impl ItemDisplayEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        Self::with_transience(entity, false)
    }

    pub fn transient(entity: Entity) -> Arc<Self> {
        Self::with_transience(entity, true)
    }

    fn with_transience(entity: Entity, transient: bool) -> Arc<Self> {
        Arc::new(Self {
            display: DisplayEntity::new(entity),
            transient,
            item_stack: Mutex::new(ItemStack::new(0, &pumpkin_data::item::Item::AIR)),
            item_display: AtomicU8::new(0),
            tameable_seat: AtomicBool::new(false),
        })
    }

    /// Enable the native sitting pose for pets using this invisible seat carrier.
    /// This is separate from the owner's standing/sitting order.
    pub fn enable_tameable_seat(&self) {
        self.tameable_seat.store(true, Ordering::Relaxed);
    }

    fn should_discard_fixed_seat(&self, world: &crate::world::World) -> bool {
        let entity = self.get_entity();
        let Some(saved) = entity.custom_data_if_present() else {
            return false;
        };
        let occupied = entity.has_passengers();
        // Read the supporting cell before taking the entity-data lock. Missing
        // chunks never turn an occupied, paid seat into a removal candidate.
        let support = occupied
            .then(|| world.get_block_state_if_loaded(&entity.block_pos.load()))
            .flatten();
        let saved = saved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tag) = saved
            .get_compound("moddedmc:stationary_seat")
            .and_then(|state| state.get_string("support_tag"))
        else {
            return false;
        };
        !occupied
            || support.is_some_and(|state| {
                !pumpkin_data::tag_overlay::contains(
                    pumpkin_data::tag::RegistryKey::Block,
                    pumpkin_data::Block::from_state_id(state.id).id.as_u16(),
                    tag,
                )
            })
    }

    /// An optional ordinary player rise on the existing stationary-seat rule.
    /// Removed support, unloaded cells and malformed or legacy rules retain
    /// the native default. Read the loaded cell before the entity-data lock,
    /// as the stationary-seat lifetime check does.
    fn fixed_seat_player_dismount_rise(&self) -> Option<f64> {
        if !self.tameable_seat.load(Ordering::Relaxed) {
            return None;
        }
        let entity = self.get_entity();
        let world = entity.world.load();
        let support = world.get_block_state_if_loaded(&entity.block_pos.load())?;
        let saved = entity.custom_data_if_present()?;
        let saved = saved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rule = saved.get_compound("moddedmc:stationary_seat")?;
        let tag = rule.get_string("support_tag")?;
        if !pumpkin_data::tag_overlay::contains(
            pumpkin_data::tag::RegistryKey::Block,
            pumpkin_data::Block::from_state_id(support.id).id.as_u16(),
            tag,
        ) {
            return None;
        }
        Self::bounded_player_dismount_rise(rule)
    }

    fn bounded_player_dismount_rise(rule: &NbtCompound) -> Option<f64> {
        rule.get_double("player_dismount_rise")
            .filter(|rise| (0.0..=1.0).contains(rise))
    }

    fn update_rider_pose(&self, rider: &dyn EntityBase, seated: bool) {
        if self.tameable_seat.load(Ordering::Relaxed)
            && let Some(pet) = rider.get_mob().and_then(|mob| mob.as_tamable())
        {
            pet.set_in_sitting_pose(seated);
        }
    }

    pub fn get_item(&self) -> ItemStack {
        self.item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_item(&self, item: ItemStack) {
        *self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = item.clone();
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::item_display::ITEM,
            ItemStackSerializer::from(item),
        );
    }

    pub fn get_item_display_mode(&self) -> u8 {
        self.item_display.load(Ordering::Relaxed)
    }

    pub fn set_item_display_mode(&self, mode: u8) {
        if self.item_display.swap(mode, Ordering::Relaxed) == mode {
            return;
        }
        self.display
            .entity
            .set_synced_data(pumpkin_data::tracked_data::item_display::ITEM_DISPLAY, mode);
    }
}

impl EntityBase for ItemDisplayEntity {
    fn saves_with_chunk(&self) -> bool {
        !self.transient
    }

    fn piston_push_reaction(&self) -> PistonBehavior {
        PistonBehavior::Ignore
    }

    fn on_passenger_added(&self, rider: &dyn EntityBase, _first: bool) {
        self.update_rider_pose(rider, true);
    }

    fn on_passenger_restored(&self, rider: &dyn EntityBase) {
        self.update_rider_pose(rider, true);
    }

    fn on_passenger_removed(&self, rider: &dyn EntityBase, _last: bool) {
        self.update_rider_pose(rider, false);
    }

    fn dismount_location_for_passenger(&self, passenger: &dyn EntityBase) -> Vector3<f64> {
        let top = crate::entity::dismount_helper::vehicle_top(self.get_entity());
        if passenger.get_player().is_none() {
            return top;
        }
        self.fixed_seat_player_dismount_rise()
            .map_or(top, |rise| top.add_raw(0.0, rise, 0.0))
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.display.write_display_nbt(nbt);
        if self.tameable_seat.load(Ordering::Relaxed) {
            nbt.put_bool("moddedmc_tameable_seat", true);
        }
        let display_mode_str = match self.item_display.load(Ordering::Relaxed) {
            1 => "thirdperson_lefthand",
            2 => "thirdperson_righthand",
            3 => "firstperson_lefthand",
            4 => "firstperson_righthand",
            5 => "head",
            6 => "gui",
            7 => "ground",
            8 => "fixed",
            _ => "none",
        };
        nbt.put_string("item_display", display_mode_str.to_string());
        if let Some(item) = self.get_item().to_nbt() {
            nbt.put_compound("item", item);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.display.read_display_nbt(nbt);
        self.tameable_seat.store(
            nbt.get_bool("moddedmc_tameable_seat").unwrap_or(false),
            Ordering::Relaxed,
        );
        if let Some(item) = nbt
            .get_compound("item")
            .and_then(ItemStack::read_item_stack)
        {
            *self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = item;
        }
        if let Some(mode_str) = nbt.get_string("item_display") {
            let mode = match mode_str {
                "thirdperson_lefthand" => 1,
                "thirdperson_righthand" => 2,
                "firstperson_lefthand" => 3,
                "firstperson_righthand" => 4,
                "head" => 5,
                "gui" => 6,
                "ground" => 7,
                "fixed" => 8,
                _ => 0,
            };
            self.item_display.store(mode, Ordering::Relaxed);
        }
    }

    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        if !self.tameable_seat.load(Ordering::Relaxed) {
            return;
        }
        let world = self.get_entity().world.load_full();
        if self.should_discard_fixed_seat(&world) {
            world.discard_entity_if(caller, || self.should_discard_fixed_seat(&world));
        }
    }

    fn init_data_tracker(&self) {
        self.display.init_display_data_tracker();
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::item_display::ITEM,
            ItemStackSerializer::from(
                self.item_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
        );
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::item_display::ITEM_DISPLAY,
            self.item_display.load(Ordering::Relaxed),
        );
    }

    fn get_entity(&self) -> &Entity {
        &self.display.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_pushable(&self) -> bool {
        false
    }

    fn is_pushed_by_fluids(&self) -> bool {
        false
    }

    fn can_hit(&self) -> bool {
        false
    }

    fn ignore_explosion(
        &self,
        _explosion: &crate::world::Explosion<'_>,
        _world: &crate::world::World,
    ) -> bool {
        true
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        false
    }
}

pub struct TextDisplayEntity {
    pub display: DisplayEntity,
    pub text: Mutex<TextComponent>,
    pub line_width: AtomicI32,
    pub background: AtomicI32,
    pub text_opacity: AtomicI8,
    pub flags: AtomicU8,
    transient: bool,
}

impl TextDisplayEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        Self::with_transience(entity, false)
    }

    pub fn transient(entity: Entity) -> Arc<Self> {
        Self::with_transience(entity, true)
    }

    fn with_transience(entity: Entity, transient: bool) -> Arc<Self> {
        Arc::new(Self {
            display: DisplayEntity::new(entity),
            transient,
            text: Mutex::new(TextComponent::text("")),
            line_width: AtomicI32::new(200),
            background: AtomicI32::new(1_073_741_824),
            text_opacity: AtomicI8::new(-1),
            flags: AtomicU8::new(0),
        })
    }

    pub fn get_text(&self) -> TextComponent {
        self.text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_text(&self, text: TextComponent) {
        *self
            .text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = text.clone();
        self.display
            .entity
            .set_synced_data(pumpkin_data::tracked_data::text_display::TEXT, text);
    }

    pub fn get_line_width(&self) -> i32 {
        self.line_width.load(Ordering::Relaxed)
    }

    pub fn set_line_width(&self, width: i32) {
        self.line_width.store(width, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::LINE_WIDTH,
            VarInt(width),
        );
    }

    pub fn get_background_color(&self) -> i32 {
        self.background.load(Ordering::Relaxed)
    }

    pub fn set_background_color(&self, color: i32) {
        self.background.store(color, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::BACKGROUND,
            VarInt(color),
        );
    }

    pub fn get_text_opacity(&self) -> i8 {
        self.text_opacity.load(Ordering::Relaxed)
    }

    pub fn set_text_opacity(&self, opacity: i8) {
        self.text_opacity.store(opacity, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_OPACITY,
            opacity as u8,
        );
    }

    pub fn get_shadow(&self) -> bool {
        (self.flags.load(Ordering::Relaxed) & 1) != 0
    }

    pub fn set_shadow(&self, shadow: bool) {
        let mut flags = self.flags.load(Ordering::Relaxed);
        if shadow {
            flags |= 1;
        } else {
            flags &= !1;
        }
        self.flags.store(flags, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_DISPLAY_FLAGS,
            flags,
        );
    }

    pub fn get_see_through(&self) -> bool {
        (self.flags.load(Ordering::Relaxed) & 2) != 0
    }

    pub fn set_see_through(&self, see_through: bool) {
        let mut flags = self.flags.load(Ordering::Relaxed);
        if see_through {
            flags |= 2;
        } else {
            flags &= !2;
        }
        self.flags.store(flags, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_DISPLAY_FLAGS,
            flags,
        );
    }

    pub fn get_use_default_background(&self) -> bool {
        (self.flags.load(Ordering::Relaxed) & 4) != 0
    }

    pub fn set_use_default_background(&self, default_bg: bool) {
        let mut flags = self.flags.load(Ordering::Relaxed);
        if default_bg {
            flags |= 4;
        } else {
            flags &= !4;
        }
        self.flags.store(flags, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_DISPLAY_FLAGS,
            flags,
        );
    }

    pub fn get_alignment(&self) -> u8 {
        let flags = self.flags.load(Ordering::Relaxed);
        if flags & 8 != 0 {
            1
        } else if flags & 16 != 0 {
            2
        } else {
            0
        }
    }

    pub fn set_alignment(&self, align: u8) {
        let mut flags = self.flags.load(Ordering::Relaxed) & !0b1_1000;
        if align == 1 {
            flags |= 8;
        } else if align == 2 {
            flags |= 16;
        }
        self.flags.store(flags, Ordering::Relaxed);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_DISPLAY_FLAGS,
            flags,
        );
    }
}

impl EntityBase for TextDisplayEntity {
    fn saves_with_chunk(&self) -> bool {
        !self.transient
    }

    fn piston_push_reaction(&self) -> PistonBehavior {
        PistonBehavior::Ignore
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.display.write_display_nbt(nbt);
        let text_json_res = pumpkin_util::serde_json::to_string(
            &*self
                .text
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if let Ok(text_json) = text_json_res {
            nbt.put_string("text", text_json);
        }
        nbt.put_int("line_width", self.line_width.load(Ordering::Relaxed));
        nbt.put_int("background", self.background.load(Ordering::Relaxed));
        nbt.put_byte("text_opacity", self.text_opacity.load(Ordering::Relaxed));

        let flags = self.flags.load(Ordering::Relaxed);
        nbt.put_bool("shadow", flags & 1 != 0);
        nbt.put_bool("see_through", flags & 2 != 0);
        nbt.put_bool("default_background", flags & 4 != 0);
        let align_str = if flags & 8 != 0 {
            "left"
        } else if flags & 16 != 0 {
            "right"
        } else {
            "center"
        };
        nbt.put_string("alignment", align_str.to_string());
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.display.read_display_nbt(nbt);
        if let Some(text_json) = nbt.get_string("text")
            && let Ok(component) = pumpkin_util::serde_json::from_str(text_json)
        {
            *self
                .text
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = component;
        }
        if let Some(lw) = nbt.get_int("line_width") {
            self.line_width.store(lw, Ordering::Relaxed);
        }
        if let Some(bg) = nbt.get_int("background") {
            self.background.store(bg, Ordering::Relaxed);
        }
        if let Some(opacity) = nbt.get_byte("text_opacity") {
            self.text_opacity.store(opacity, Ordering::Relaxed);
        }

        let mut flags = 0u8;
        if nbt.get_bool("shadow").unwrap_or(false) {
            flags |= 1;
        }
        if nbt.get_bool("see_through").unwrap_or(false) {
            flags |= 2;
        }
        if nbt.get_bool("default_background").unwrap_or(false) {
            flags |= 4;
        }
        if let Some(align) = nbt.get_string("alignment") {
            match align {
                "left" => flags |= 8,
                "right" => flags |= 16,
                _ => {}
            }
        }
        self.flags.store(flags, Ordering::Relaxed);
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {}

    fn init_data_tracker(&self) {
        self.display.init_display_data_tracker();
        let text = self
            .text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.display
            .entity
            .set_synced_data(pumpkin_data::tracked_data::text_display::TEXT, text);
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::LINE_WIDTH,
            VarInt(self.line_width.load(Ordering::Relaxed)),
        );
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::BACKGROUND,
            VarInt(self.background.load(Ordering::Relaxed)),
        );
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_OPACITY,
            self.text_opacity.load(Ordering::Relaxed) as u8,
        );
        self.display.entity.set_synced_data(
            pumpkin_data::tracked_data::text_display::TEXT_DISPLAY_FLAGS,
            self.flags.load(Ordering::Relaxed),
        );
    }

    fn get_entity(&self) -> &Entity {
        &self.display.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_pushable(&self) -> bool {
        false
    }

    fn is_pushed_by_fluids(&self) -> bool {
        false
    }

    fn can_hit(&self) -> bool {
        false
    }

    fn ignore_explosion(
        &self,
        _explosion: &crate::world::Explosion<'_>,
        _world: &crate::world::World,
    ) -> bool {
        true
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        false
    }
}

#[cfg(test)]
mod fixed_seat_dismount_tests {
    use super::{ItemDisplayEntity, NbtCompound};

    #[test]
    fn optional_player_rise_is_typed_and_bounded() {
        let mut rule = NbtCompound::new();
        assert_eq!(ItemDisplayEntity::bounded_player_dismount_rise(&rule), None);
        rule.put_float("player_dismount_rise", 0.5);
        assert_eq!(ItemDisplayEntity::bounded_player_dismount_rise(&rule), None);
        for rise in [f64::NAN, f64::INFINITY, -0.1, 1.01] {
            rule.put_double("player_dismount_rise", rise);
            assert_eq!(ItemDisplayEntity::bounded_player_dismount_rise(&rule), None);
        }
        for rise in [0.0, 0.6124999970197678, 1.0] {
            rule.put_double("player_dismount_rise", rise);
            assert_eq!(ItemDisplayEntity::bounded_player_dismount_rise(&rule), Some(rise));
        }
    }
}
