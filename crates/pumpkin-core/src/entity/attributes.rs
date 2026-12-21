use crate::entity::living::{LivingEntity, attributes_by_id};
use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use rustc_hash::FxHashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

#[derive(Clone, Debug, Copy, PartialEq, Eq)]
#[repr(i8)]
pub enum ModifierOperation {
    Add = 0,           // add value
    MultiplyBase = 1,  // multiply base (base * (1 + x))
    MultiplyTotal = 2, // multiply total (applied last)
}

impl ModifierOperation {
    const fn name(self) -> &'static str {
        match self {
            Self::Add => "add_value",
            Self::MultiplyBase => "add_multiplied_base",
            Self::MultiplyTotal => "add_multiplied_total",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "add_value" => Some(Self::Add),
            "add_multiplied_base" => Some(Self::MultiplyBase),
            "add_multiplied_total" => Some(Self::MultiplyTotal),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Modifier {
    pub id: String,
    pub amount: f64,
    pub operation: ModifierOperation,
}

/// Per-entity attribute instance used at runtime.
#[derive(Debug)]
pub struct AttributeInstance {
    pub base_value: f64,
    pub modifiers: Vec<Modifier>,
    pub permanent_modifiers: Vec<String>,
    pub cached_value: AtomicU64,
    pub dirty: AtomicBool,
    /// Vanilla `AttributeMap.attributesToUpdate` membership, drained by the owner's tick.
    pub updated: AtomicBool,
}

impl AttributeInstance {
    #[must_use]
    pub const fn new(base_value: f64) -> Self {
        Self {
            base_value,
            modifiers: Vec::new(),
            permanent_modifiers: Vec::new(),
            cached_value: AtomicU64::new(base_value.to_bits()),
            dirty: AtomicBool::new(true),
            updated: AtomicBool::new(false),
        }
    }

    /// Invalidates the cached value and queues an attribute update for the owner.
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.updated.store(true, Ordering::Relaxed);
    }

    fn calculate_raw_value(&self) -> f64 {
        let mut value = self.base_value;

        let mut add_sum = 0.0;
        let mut mul_base = 0.0;
        let mut mul_total = 1.0;
        for m in &self.modifiers {
            match m.operation {
                ModifierOperation::Add => add_sum += m.amount,
                ModifierOperation::MultiplyBase => mul_base += m.amount,
                ModifierOperation::MultiplyTotal => mul_total *= 1.0 + m.amount,
            }
        }

        value += add_sum;
        value *= 1.0 + mul_base;
        value *= mul_total;
        value
    }

    /// Computes and caches the attribute value clamped to `attribute.min_value..=attribute.max_value`
    /// (`AttributeInstance::calculateValue` -> `Attribute::sanitizeValue`).
    pub fn sanitized_value(&self, attribute: &Attributes) -> f64 {
        if !self.dirty.load(Ordering::Relaxed) {
            return f64::from_bits(self.cached_value.load(Ordering::Relaxed));
        }

        let value = attribute.sanitize_value(self.calculate_raw_value());
        self.cached_value.store(value.to_bits(), Ordering::Relaxed);
        self.dirty.store(false, Ordering::Relaxed);

        value
    }

    pub fn value(&self) -> f64 {
        if !self.dirty.load(Ordering::Relaxed) {
            return f64::from_bits(self.cached_value.load(Ordering::Relaxed));
        }

        let mut value = self.calculate_raw_value();
        if value.is_nan() || value.is_infinite() {
            value = self.base_value;
        }

        self.cached_value.store(value.to_bits(), Ordering::Relaxed);
        self.dirty.store(false, Ordering::Relaxed);

        value
    }

    pub fn add_or_replace_modifier(&mut self, modifier: Modifier) {
        if let Some(pos) = self.modifiers.iter().position(|m| m.id == modifier.id) {
            self.modifiers.remove(pos);
        }
        self.modifiers.push(modifier);
        self.mark_dirty();
    }

    pub fn add_or_replace_permanent_modifier(&mut self, modifier: Modifier) {
        if !self.permanent_modifiers.contains(&modifier.id) {
            self.permanent_modifiers.push(modifier.id.clone());
        }
        self.add_or_replace_modifier(modifier);
    }

    pub fn remove_modifier(&mut self, id: &str) {
        if let Some(pos) = self.modifiers.iter().position(|m| m.id == id) {
            self.modifiers.swap_remove(pos);
        }
        self.permanent_modifiers.retain(|permanent| permanent != id);
        self.mark_dirty();
    }

    /// Set a named modifier and its persistence. Return whether anything changed.
    pub fn set_named_modifier(
        &mut self,
        id: &str,
        amount: f64,
        operation: ModifierOperation,
        permanent: bool,
    ) -> bool {
        let saved = self
            .permanent_modifiers
            .iter()
            .any(|existing| existing == id);
        if saved == permanent
            && self.modifiers.iter().any(|existing| {
                existing.id == id
                    && existing.amount.to_bits() == amount.to_bits()
                    && existing.operation == operation
            })
        {
            return false;
        }
        let modifier = Modifier {
            id: id.to_string(),
            amount,
            operation,
        };
        if permanent {
            self.add_or_replace_permanent_modifier(modifier);
        } else {
            self.permanent_modifiers.retain(|existing| existing != id);
            self.add_or_replace_modifier(modifier);
        }
        true
    }

    fn pack(&self, attribute: &Attributes) -> NbtCompound {
        let mut packed = NbtCompound::new();
        packed.put_string("id", attribute.name.to_string());
        packed.put_double("base", self.base_value);
        let modifiers: Vec<NbtTag> = self
            .modifiers
            .iter()
            .filter(|modifier| self.permanent_modifiers.contains(&modifier.id))
            .map(|modifier| {
                let mut tag = NbtCompound::new();
                tag.put_string("id", modifier.id.clone());
                tag.put_double("amount", modifier.amount);
                tag.put_string("operation", modifier.operation.name().to_string());
                NbtTag::Compound(tag)
            })
            .collect();
        if !modifiers.is_empty() {
            packed.put_list("modifiers", modifiers);
        }
        packed
    }

    fn apply(&mut self, packed: &NbtCompound) {
        self.base_value = packed.get_double("base").unwrap_or(0.0);
        for modifier in packed.get_list("modifiers").unwrap_or_default() {
            let Some(modifier) = modifier.extract_compound() else {
                continue;
            };
            let (Some(id), Some(amount), Some(operation)) = (
                modifier.get_string("id"),
                modifier.get_double("amount"),
                modifier
                    .get_string("operation")
                    .and_then(ModifierOperation::from_name),
            ) else {
                continue;
            };
            self.add_or_replace_permanent_modifier(Modifier {
                id: id.to_string(),
                amount,
                operation,
            });
        }
        self.mark_dirty();
    }
}

#[must_use]
pub fn pack_attributes(living: &LivingEntity) -> Vec<NbtTag> {
    let attributes = living
        .attributes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut packed: Vec<(u8, NbtCompound)> = attributes
        .iter()
        .filter_map(|(id, instance)| {
            attributes_by_id(*id).map(|attribute| (*id, instance.pack(attribute)))
        })
        .collect();
    packed.sort_unstable_by_key(|(id, _)| *id);
    packed
        .into_iter()
        .map(|(_, tag)| NbtTag::Compound(tag))
        .collect()
}

pub fn apply_attributes(living: &LivingEntity, packed: &[NbtTag]) {
    let mut attributes = living
        .attributes
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for packed in packed {
        let Some(packed) = packed.extract_compound() else {
            continue;
        };
        let Some(id) = packed.get_string("id") else {
            continue;
        };
        let Some(attribute) = Attributes::ALL.iter().find(|attribute| {
            attribute.name == id || attribute.name.strip_prefix("minecraft:") == Some(id)
        }) else {
            continue;
        };
        if let Some(instance) = attributes.get_mut(&attribute.id) {
            instance.apply(packed);
        }
    }
}

/// A new Java observer only needs syncable attributes that differ from the entity type's
/// vanilla defaults or carry modifiers (matching vanilla `AttributeMap.getSyncableAttributes`).
/// Keeping untouched `LazyAttributes` uninitialized avoids both per-mob map allocation and
/// default-only `CUpdateAttributes` packets on pairing.
pub(crate) fn java_attribute_snapshot(
    living: &LivingEntity,
) -> Vec<pumpkin_protocol::java::client::play::Property> {
    living.attributes.java_non_default_syncable_properties()
}

/// Send updates for multiple attributes in a single packet for the given living entity.
pub fn send_attribute_updates_for_living(
    living: &crate::entity::living::LivingEntity,
    attributes: Vec<Attributes>,
) {
    use pumpkin_protocol::bedrock::client::update_attributes::{
        AttributeData as BeAttribute, CUpdateAttributes as BePacket,
    };
    use pumpkin_protocol::codec::var_int::VarInt;
    use pumpkin_protocol::codec::var_ulong::VarULong;
    use pumpkin_protocol::java::client::play::AttributeModifier as JeAttrMod;
    use pumpkin_protocol::java::client::play::CUpdateAttributes as JePacket;
    use pumpkin_protocol::java::client::play::Property as JeProperty;

    let mut je_properties: Vec<JeProperty> = Vec::with_capacity(attributes.len());
    let mut be_attributes: Vec<BeAttribute> = Vec::with_capacity(attributes.len());

    for attribute in attributes {
        let base_value = living.get_attribute_base(&attribute);
        let effective_value = living.get_attribute_value(&attribute);

        if attribute.client_syncable {
            // Pull modifiers for this attribute
            let mut modifiers = Vec::new();
            if let Some(inst) = living
                .attributes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&attribute.id)
            {
                for mod_inst in &inst.modifiers {
                    modifiers.push(JeAttrMod::new(
                        mod_inst.id.clone(),
                        mod_inst.amount,
                        mod_inst.operation as i8,
                    ));
                }
            }

            // Move modifiers into the property
            je_properties.push(JeProperty::new(
                VarInt(i32::from(attribute.id)),
                base_value,
                modifiers,
            ));
        }

        let name = match attribute.id {
            id if id == Attributes::MOVEMENT_SPEED.id => "minecraft:movement".to_string(),
            id if id == Attributes::MAX_HEALTH.id => "minecraft:health".to_string(),
            id if id == Attributes::MAX_ABSORPTION.id => "minecraft:absorption".to_string(),
            id if id == Attributes::ATTACK_DAMAGE.id => "minecraft:attack_damage".to_string(),
            id if id == Attributes::KNOCKBACK_RESISTANCE.id => {
                "minecraft:knockback_resistance".to_string()
            }
            id if id == Attributes::LUCK.id => "minecraft:luck".to_string(),
            id if id == Attributes::FOLLOW_RANGE.id => "minecraft:follow_range".to_string(),
            id if id == Attributes::JUMP_STRENGTH.id => "minecraft:horse.jump_strength".to_string(),
            // Java-only attributes must not be sent under unsupported Bedrock names.
            _ => continue,
        };

        let be_attribute = BeAttribute {
            min_value: attribute.min_value as f32,
            max_value: attribute.max_value as f32,
            current_value: effective_value as f32,
            default_min_value: attribute.min_value as f32,
            default_max_value: attribute.max_value as f32,
            default_value: base_value as f32,
            name,
            // Bedrock receives the already-computed effective value above. Do not advertise
            // modifier entries until their payload is encoded as well.
            modifiers: Vec::new(),
        };

        be_attributes.push(be_attribute);
    }

    let world = living.entity.world.load();
    match (!je_properties.is_empty(), !be_attributes.is_empty()) {
        (false, false) => {}
        (true, false) => {
            let je_packet = JePacket::new(living.entity.entity_id.into(), je_properties);
            world.broadcast_packet_all(&je_packet);
        }
        (false, true) => {
            let runtime_id = living.entity.entity_id as u64;
            let be_packet = BePacket {
                target_runtime_id: VarULong(runtime_id),
                attribute_list: be_attributes,
                tick: VarULong(0),
            };
            world.broadcast_bedrock_all(&be_packet);
        }
        (true, true) => {
            let je_packet = JePacket::new(living.entity.entity_id.into(), je_properties);
            let runtime_id = living.entity.entity_id as u64;
            let be_packet = BePacket {
                target_runtime_id: VarULong(runtime_id),
                attribute_list: be_attributes,
                tick: VarULong(0),
            };
            world.broadcast_editioned(&je_packet, &be_packet);
        }
    }
}

impl Clone for AttributeInstance {
    fn clone(&self) -> Self {
        Self {
            base_value: self.base_value,
            modifiers: self.modifiers.clone(),
            permanent_modifiers: self.permanent_modifiers.clone(),
            cached_value: AtomicU64::new(self.cached_value.load(Ordering::Relaxed)),
            dirty: AtomicBool::new(self.dirty.load(Ordering::Relaxed)),
            updated: AtomicBool::new(self.updated.load(Ordering::Relaxed)),
        }
    }
}

/// Registry storing per-entity-type base attribute overrides.
/// Internally stores a map from `entity_type.id` -> `FxHashMap`<attribute.id, f64> for O(1) lookup.
#[derive(Default)]
pub struct AttributeRegistry {
    map: FxHashMap<u16, FxHashMap<u8, f64>>,
}

impl AttributeRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Get the base value for `attribute` for the given entity type id.
    /// If no override exists, returns `attribute.default_value`.
    #[must_use]
    pub fn get_base_value(&self, entity_type_id: u16, attribute: &Attributes) -> f64 {
        self.map
            .get(&entity_type_id)
            .and_then(|map| map.get(&attribute.id))
            .copied()
            .unwrap_or(attribute.default_value)
    }

    /// Return a vector of overrides for the given entity type id.
    /// This allows populating per-entity local attribute instances at spawn time.
    #[must_use]
    pub fn get_overrides_for_entity(&self, entity_type_id: u16) -> Option<Vec<(u8, f64)>> {
        self.map
            .get(&entity_type_id)
            .map(|m| m.iter().map(|(&k, &v)| (k, v)).collect())
    }
}

/// Builder to declaratively assemble attribute overrides for an entity type.
#[derive(Default)]
pub struct AttributeBuilder {
    entries: Vec<(Attributes, f64)>,
}

impl AttributeBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn add(mut self, attribute: Attributes, base: f64) -> Self {
        self.entries.push((attribute, base));
        self
    }

    #[must_use]
    pub fn build(self) -> Vec<(Attributes, f64)> {
        self.entries
    }
}

impl AttributeRegistry {
    /// Register overrides created by an `AttributeBuilder` for `entity_type`.
    pub fn register_builder(
        &mut self,
        entity_type: &'static EntityType,
        builder: AttributeBuilder,
    ) {
        let inner = self.map.entry(entity_type.id).or_default();
        for (attr, val) in builder.build() {
            inner.insert(attr.id, val);
        }
    }
}

use std::sync::{LockResult, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Lazy, lock-free-on-unmodified-reads attribute storage for `LivingEntity`.
pub struct LazyAttributes {
    defaults: &'static [(Attributes, f64)],
    default_mask: u64,
    initialized: AtomicBool,
    dirty: AtomicBool,
    write_gen: AtomicU64,
    cache_gen: AtomicU64,
    cached_values: OnceLock<Box<[AtomicU64; 64]>>,
    inner: RwLock<FxHashMap<u8, AttributeInstance>>,
}

impl LazyAttributes {
    #[must_use]
    pub fn new(defaults: &'static [(Attributes, f64)]) -> Self {
        let mut default_mask = 0u64;
        for (attr, _) in defaults {
            if attr.id < 64 {
                default_mask |= 1u64 << attr.id;
            }
        }
        Self {
            defaults,
            default_mask,
            initialized: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            write_gen: AtomicU64::new(1),
            cache_gen: AtomicU64::new(0),
            cached_values: OnceLock::new(),
            inner: RwLock::new(FxHashMap::default()),
        }
    }

    #[cold]
    #[inline(never)]
    fn refresh_cache_and_get(&self, attribute: &Attributes) -> f64 {
        let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let epoch = self.write_gen.load(Ordering::Acquire);
        let cache = self
            .cached_values
            .get_or_init(|| Box::new(std::array::from_fn(|_| AtomicU64::new(0))));
        for attr in Attributes::ALL {
            let val = map.get(&attr.id).map_or(attr.default_value, |instance| {
                instance.sanitized_value(attr)
            });
            if usize::from(attr.id) < 64 {
                cache[usize::from(attr.id)].store(val.to_bits(), Ordering::Relaxed);
            }
        }
        self.cache_gen.store(epoch, Ordering::Release);
        map.get(&attribute.id)
            .map_or(attribute.default_value, |instance| {
                instance.sanitized_value(attribute)
            })
    }

    #[inline]
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// Returns Java wire properties for client-syncable attributes that differ from this entity
    /// type's default base value or have active modifiers, without materializing untouched maps.
    #[must_use]
    pub(crate) fn java_non_default_syncable_properties(
        &self,
    ) -> Vec<pumpkin_protocol::java::client::play::Property> {
        use pumpkin_protocol::java::client::play::{AttributeModifier, Property};
        if !self.is_initialized() {
            return Vec::new();
        }
        let attributes = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        Attributes::ALL
            .iter()
            .filter(|attribute| attribute.client_syncable)
            .filter_map(|attribute| {
                let instance = attributes.get(&attribute.id)?;
                if instance.modifiers.is_empty()
                    && instance.base_value.to_bits() == self.default_base(attribute).to_bits()
                {
                    return None;
                }
                Some(Property::new(
                    i32::from(attribute.id).into(),
                    instance.base_value,
                    instance
                        .modifiers
                        .iter()
                        .map(|modifier| {
                            AttributeModifier::new(
                                modifier.id.clone(),
                                modifier.amount,
                                modifier.operation as i8,
                            )
                        })
                        .collect(),
                ))
            })
            .collect()
    }

    #[inline]
    #[must_use]
    pub fn default_base(&self, attribute: &Attributes) -> f64 {
        if attribute.id < 64 && (self.default_mask & (1u64 << attribute.id)) == 0 {
            return attribute.default_value;
        }
        self.defaults
            .iter()
            .find(|a| a.0.id == attribute.id)
            .map_or(attribute.default_value, |a| a.1)
    }

    #[cold]
    #[inline(never)]
    fn ensure_initialized_locked(&self, map: &mut FxHashMap<u8, AttributeInstance>) {
        if !self.initialized.load(Ordering::Relaxed) {
            map.reserve(self.defaults.len());
            for (attr, base) in self.defaults {
                map.entry(attr.id)
                    .or_insert_with(|| AttributeInstance::new(*base));
            }
            self.initialized.store(true, Ordering::Release);
        }
    }

    fn ensure_initialized(&self) {
        if !self.initialized.load(Ordering::Acquire) {
            let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            self.ensure_initialized_locked(&mut map);
        }
    }

    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, FxHashMap<u8, AttributeInstance>>> {
        self.ensure_initialized();
        self.inner.read()
    }

    pub fn read_ignore_poison(&self) -> RwLockReadGuard<'_, FxHashMap<u8, AttributeInstance>> {
        self.ensure_initialized();
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write(&self) -> LockResult<RwLockWriteGuard<'_, FxHashMap<u8, AttributeInstance>>> {
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        self.ensure_initialized_locked(&mut guard);
        self.write_gen.fetch_add(1, Ordering::Release);
        self.dirty.store(true, Ordering::Release);
        Ok(guard)
    }

    pub fn write_ignore_poison(&self) -> RwLockWriteGuard<'_, FxHashMap<u8, AttributeInstance>> {
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        self.ensure_initialized_locked(&mut guard);
        self.write_gen.fetch_add(1, Ordering::Release);
        self.dirty.store(true, Ordering::Release);
        guard
    }

    pub fn into_inner(self) -> LockResult<FxHashMap<u8, AttributeInstance>> {
        self.ensure_initialized();
        self.inner.into_inner()
    }

    #[inline]
    #[must_use]
    pub fn get_value(&self, attribute: &Attributes) -> f64 {
        if !self.initialized.load(Ordering::Acquire) {
            return attribute.sanitize_value(self.default_base(attribute));
        }
        let id = usize::from(attribute.id);
        if id < 64 {
            let epoch = self.write_gen.load(Ordering::Acquire);
            if self.cache_gen.load(Ordering::Acquire) == epoch
                && let Some(cache) = self.cached_values.get()
            {
                return f64::from_bits(cache[id].load(Ordering::Relaxed));
            }
            return self.refresh_cache_and_get(attribute);
        }
        let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        map.get(&attribute.id)
            .map_or(attribute.default_value, |instance| {
                instance.sanitized_value(attribute)
            })
    }

    #[inline]
    #[must_use]
    pub fn get_base(&self, attribute: &Attributes) -> f64 {
        if !self.initialized.load(Ordering::Acquire) {
            return self.default_base(attribute);
        }
        let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(instance) = map.get(&attribute.id) {
            return instance.base_value;
        }
        self.default_base(attribute)
    }

    #[inline]
    pub fn drain_dirty(&self) -> Vec<u8> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
            .filter_map(|(id, instance)| std::mem::take(instance.updated.get_mut()).then_some(*id))
            .collect()
    }
}
