use crate::entity::living::{LivingEntity, attributes_by_id};
use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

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

/// Per-living-entity attribute map that lazily materializes `AttributeInstance` entries
/// from the entity type's static default table on first write.
///
/// Unmodified attributes incur zero heap allocation and lock-free reads.
#[derive(Debug)]
pub struct LazyAttributeMap {
    defaults: &'static [(Attributes, f64)],
    overrides: RwLock<FxHashMap<u8, AttributeInstance>>,
    has_overrides: AtomicBool,
    maybe_updated: AtomicBool,
    removed_defaults: AtomicU64,
}

impl LazyAttributeMap {
    #[must_use]
    pub fn new(defaults: &'static [(Attributes, f64)]) -> Self {
        Self {
            defaults,
            overrides: RwLock::new(FxHashMap::default()),
            has_overrides: AtomicBool::new(false),
            maybe_updated: AtomicBool::new(false),
            removed_defaults: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_removed(&self, id: u8) -> bool {
        id < 64 && (self.removed_defaults.load(Ordering::Relaxed) & (1u64 << id)) != 0
    }

    #[inline]
    fn mark_removed(&self, id: u8) {
        if id < 64 {
            self.removed_defaults
                .fetch_or(1u64 << id, Ordering::Relaxed);
        }
    }

    #[inline]
    fn clear_removed(&self, id: u8) {
        if id < 64 {
            self.removed_defaults
                .fetch_and(!(1u64 << id), Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn default_base(&self, id: u8) -> Option<f64> {
        if self.is_removed(id) {
            return None;
        }
        self.defaults
            .iter()
            .find(|(attr, _)| attr.id == id)
            .map(|(_, base)| *base)
    }

    #[inline]
    #[must_use]
    pub fn get_value(&self, attribute: &Attributes) -> f64 {
        if self.has_overrides.load(Ordering::Acquire) {
            let guard = self
                .overrides
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(instance) = guard.get(&attribute.id) {
                return instance.sanitized_value(attribute);
            }
        }
        self.default_base(attribute.id)
            .map_or(attribute.default_value, |base| {
                base.clamp(attribute.min_value, attribute.max_value)
            })
    }

    #[inline]
    #[must_use]
    pub fn get_base(&self, attribute: &Attributes) -> f64 {
        if self.has_overrides.load(Ordering::Acquire) {
            let guard = self
                .overrides
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(instance) = guard.get(&attribute.id) {
                return instance.base_value;
            }
        }
        self.default_base(attribute.id)
            .unwrap_or(attribute.default_value)
    }

    /// Drains all attribute IDs whose `updated` flag was set since the last call.
    /// Fast-paths with a single relaxed atomic load when no write has occurred.
    #[must_use]
    pub fn drain_updated(&self) -> Vec<u8> {
        if !self.maybe_updated.load(Ordering::Relaxed)
            || !self.maybe_updated.swap(false, Ordering::AcqRel)
        {
            return Vec::new();
        }
        let mut guard = self
            .overrides
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .iter_mut()
            .filter_map(|(id, instance)| std::mem::take(instance.updated.get_mut()).then_some(*id))
            .collect()
    }

    pub fn read(
        &self,
    ) -> Result<LazyAttributeReadGuard<'_>, PoisonError<LazyAttributeReadGuard<'_>>> {
        match self.overrides.read() {
            Ok(guard) => Ok(LazyAttributeReadGuard { map: self, guard }),
            Err(err) => Err(PoisonError::new(LazyAttributeReadGuard {
                map: self,
                guard: err.into_inner(),
            })),
        }
    }

    pub fn write(
        &self,
    ) -> Result<LazyAttributeWriteGuard<'_>, PoisonError<LazyAttributeWriteGuard<'_>>> {
        match self.overrides.write() {
            Ok(guard) => Ok(LazyAttributeWriteGuard { map: self, guard }),
            Err(err) => Err(PoisonError::new(LazyAttributeWriteGuard {
                map: self,
                guard: err.into_inner(),
            })),
        }
    }

    pub fn read_ignore_poison(&self) -> LazyAttributeReadGuard<'_> {
        self.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write_ignore_poison(&self) -> LazyAttributeWriteGuard<'_> {
        self.write().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn clone_overrides(&self) -> FxHashMap<u8, AttributeInstance> {
        if !self.has_overrides.load(Ordering::Acquire) {
            return FxHashMap::default();
        }
        self.overrides
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(&key, attribute)| {
                let mut copy = AttributeInstance::new(attribute.base_value);
                copy.modifiers.clone_from(&attribute.modifiers);
                copy.permanent_modifiers
                    .clone_from(&attribute.permanent_modifiers);
                (key, copy)
            })
            .collect()
    }

    pub fn replace_overrides(&self, map: FxHashMap<u8, AttributeInstance>) {
        let non_empty = !map.is_empty();
        *self
            .overrides
            .write()
            .unwrap_or_else(PoisonError::into_inner) = map;
        self.has_overrides.store(non_empty, Ordering::Release);
        if non_empty {
            self.maybe_updated.store(true, Ordering::Release);
        }
    }

    #[must_use]
    pub fn into_overrides(self) -> FxHashMap<u8, AttributeInstance> {
        self.overrides
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct LazyAttributeReadGuard<'a> {
    map: &'a LazyAttributeMap,
    guard: RwLockReadGuard<'a, FxHashMap<u8, AttributeInstance>>,
}

impl LazyAttributeReadGuard<'_> {
    #[inline]
    #[must_use]
    pub fn contains_key(&self, id: &u8) -> bool {
        self.guard.contains_key(id) || self.map.default_base(*id).is_some()
    }

    #[inline]
    #[must_use]
    pub fn get(&self, id: &u8) -> Option<&AttributeInstance> {
        self.guard.get(id)
    }
}

pub struct LazyAttributeWriteGuard<'a> {
    map: &'a LazyAttributeMap,
    guard: RwLockWriteGuard<'a, FxHashMap<u8, AttributeInstance>>,
}

impl LazyAttributeWriteGuard<'_> {
    #[inline]
    #[must_use]
    pub fn contains_key(&self, id: &u8) -> bool {
        self.guard.contains_key(id) || self.map.default_base(*id).is_some()
    }

    #[inline]
    #[must_use]
    pub fn get(&self, id: &u8) -> Option<&AttributeInstance> {
        self.guard.get(id)
    }

    #[inline]
    #[must_use]
    pub fn get_override_mut(&mut self, id: &u8) -> Option<&mut AttributeInstance> {
        self.guard.get_mut(id)
    }

    #[inline]
    pub fn get_mut(&mut self, id: &u8) -> Option<&mut AttributeInstance> {
        if !self.guard.contains_key(id) {
            let base = self.map.default_base(*id)?;
            self.guard.insert(*id, AttributeInstance::new(base));
            self.map.has_overrides.store(true, Ordering::Release);
        }
        self.guard.get_mut(id)
    }

    #[inline]
    pub fn insert(&mut self, id: u8, instance: AttributeInstance) -> Option<AttributeInstance> {
        self.map.clear_removed(id);
        let prev = self.guard.insert(id, instance);
        self.map.has_overrides.store(true, Ordering::Release);
        prev
    }

    #[inline]
    pub fn entry(&mut self, id: u8) -> Entry<'_, u8, AttributeInstance> {
        self.map.clear_removed(id);
        self.guard.entry(id)
    }

    #[inline]
    pub fn remove(&mut self, id: &u8) -> Option<AttributeInstance> {
        self.map.mark_removed(*id);
        self.guard.remove(id)
    }
}

impl Drop for LazyAttributeWriteGuard<'_> {
    fn drop(&mut self) {
        let non_empty = !self.guard.is_empty();
        self.map.has_overrides.store(non_empty, Ordering::Release);
        if non_empty {
            self.map.maybe_updated.store(true, Ordering::Release);
        }
    }
}

#[must_use]
pub fn pack_attributes(living: &LivingEntity) -> Vec<NbtTag> {
    let attributes = living
        .attributes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut packed: Vec<(u8, NbtCompound)> =
        Vec::with_capacity(attributes.map.defaults.len() + attributes.guard.len());
    for (id, instance) in &*attributes.guard {
        if let Some(attribute) = attributes_by_id(*id) {
            packed.push((*id, instance.pack(attribute)));
        }
    }
    for (attr, base) in attributes.map.defaults {
        if !attributes.guard.contains_key(&attr.id) && !attributes.map.is_removed(attr.id) {
            let mut tag = NbtCompound::new();
            tag.put_string("id", format!("minecraft:{}", attr.name));
            tag.put_double("base", *base);
            packed.push((attr.id, tag));
        }
    }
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
        if let Some(instance) = attributes.get_override_mut(&attribute.id) {
            instance.apply(packed);
            continue;
        }
        let Some(default_base) = attributes.map.default_base(attribute.id) else {
            continue;
        };
        let has_modifiers = packed
            .get_list("modifiers")
            .is_some_and(|list| !list.is_empty());
        let base_matches = packed
            .get_double("base")
            .is_none_or(|b| b.to_bits() == default_base.to_bits());
        if !has_modifiers && base_matches {
            continue;
        }
        if let Some(instance) = attributes.get_mut(&attribute.id) {
            instance.apply(packed);
        }
    }
}

/// A new Java observer needs current syncable attributes even when none are dirty.
pub(crate) fn java_attribute_snapshot(
    living: &LivingEntity,
) -> Vec<pumpkin_protocol::java::client::play::Property> {
    let attributes = living
        .attributes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    java_attribute_properties_with_defaults(&attributes.guard, attributes.map)
}

#[cfg(test)]
fn java_attribute_properties(
    attributes: &FxHashMap<u8, AttributeInstance>,
) -> Vec<pumpkin_protocol::java::client::play::Property> {
    let empty = LazyAttributeMap::new(&[]);
    java_attribute_properties_with_defaults(attributes, &empty)
}

fn java_attribute_properties_with_defaults(
    overrides: &FxHashMap<u8, AttributeInstance>,
    map: &LazyAttributeMap,
) -> Vec<pumpkin_protocol::java::client::play::Property> {
    use pumpkin_protocol::java::client::play::{AttributeModifier, Property};
    Attributes::ALL
        .iter()
        .filter(|attribute| attribute.client_syncable)
        .filter_map(|attribute| {
            if let Some(instance) = overrides.get(&attribute.id) {
                return Some(Property::new(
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
                ));
            }
            let base = map.default_base(attribute.id)?;
            Some(Property::new(
                i32::from(attribute.id).into(),
                base,
                Vec::new(),
            ))
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::attributes::Attributes;
    use pumpkin_data::entity::EntityType;

    #[test]
    fn new_observer_receives_clean_saved_scale_and_modifiers() {
        let mut scale = AttributeInstance::new(1.2);
        scale.add_or_replace_permanent_modifier(Modifier {
            id: "test:scale".into(),
            amount: 0.5,
            operation: ModifierOperation::MultiplyTotal,
        });
        scale.dirty.store(false, Ordering::Relaxed);
        let mut attributes = FxHashMap::default();
        attributes.insert(Attributes::SCALE.id, scale);
        attributes.insert(Attributes::ATTACK_DAMAGE.id, AttributeInstance::new(7.0));
        let properties = java_attribute_properties(&attributes);
        assert_eq!(properties.len(), 1);
        assert_eq!(properties[0].id.0, i32::from(Attributes::SCALE.id));
        assert!((properties[0].value - 1.2).abs() < f64::EPSILON);
        assert_eq!(properties[0].modifiers.len(), 1);
        assert_eq!(properties[0].modifiers[0].id, "test:scale");
        assert!((properties[0].modifiers[0].amount - 0.5).abs() < f64::EPSILON);
        assert_eq!(properties[0].modifiers[0].operation, 2);
    }

    #[test]
    fn named_modifier_replacement_and_persistence_preserve_other_modifiers() {
        let mut instance = AttributeInstance::new(0.1);
        instance.add_or_replace_modifier(Modifier {
            id: "minecraft:sprinting".into(),
            amount: 0.3,
            operation: ModifierOperation::MultiplyTotal,
        });
        let id = "test:boots";
        assert!(instance.set_named_modifier(id, 0.1, ModifierOperation::Add, true));
        assert!((instance.value() - 0.26).abs() < 1e-9);
        assert!(!instance.set_named_modifier(id, 0.1, ModifierOperation::Add, true));
        assert!(instance.set_named_modifier(id, 0.2, ModifierOperation::Add, true));
        assert!((instance.value() - 0.39).abs() < 1e-9);
        let saved = instance.pack(&Attributes::MOVEMENT_SPEED);
        let mut restored = AttributeInstance::new(0.0);
        restored.apply(&saved);
        assert!((restored.value() - 0.3).abs() < 1e-9);
        assert!(instance.set_named_modifier(id, 0.2, ModifierOperation::Add, false));
        let mut restored = AttributeInstance::new(0.0);
        restored.apply(&instance.pack(&Attributes::MOVEMENT_SPEED));
        assert!((restored.value() - 0.1).abs() < 1e-9);
        instance.remove_modifier(id);
        assert!((instance.value() - 0.13).abs() < 1e-9);
        assert!((instance.base_value - 0.1).abs() < 1e-9);
    }

    #[test]
    fn player_base_attributes() {
        let speed_attr = EntityType::PLAYER
            .attributes
            .iter()
            .find(|(attr, _)| attr.id == Attributes::MOVEMENT_SPEED.id);
        assert!(speed_attr.is_some());
        let (_, base_speed) = speed_attr.unwrap();
        assert!((base_speed - 0.1).abs() < 1e-4);
    }

    #[test]
    fn sprinting_modifier_calculation() {
        let mut instance = AttributeInstance::new(0.1);
        assert!((instance.value() - 0.1).abs() < f64::EPSILON);

        let sprinting_mod = Modifier {
            id: "minecraft:sprinting".to_string(),
            amount: 0.300_000_011_920_928_96,
            operation: ModifierOperation::MultiplyTotal,
        };

        instance.add_or_replace_modifier(sprinting_mod);
        let sprinting_value = instance.value();
        // 0.1 * (1.0 + 0.30000001192092896) = 0.1300000011920929
        assert!((sprinting_value - 0.130_000_001_192_092_9).abs() < 1e-9);

        instance.remove_modifier("minecraft:sprinting");
        assert!((instance.value() - 0.1).abs() < f64::EPSILON);
    }

    #[test]
    fn attribute_modifier_operations() {
        let mut instance = AttributeInstance::new(10.0);

        // ADD: 10.0 + 2.0 + 3.0 = 15.0
        instance.add_or_replace_modifier(Modifier {
            id: "add_1".to_string(),
            amount: 2.0,
            operation: ModifierOperation::Add,
        });
        instance.add_or_replace_modifier(Modifier {
            id: "add_2".to_string(),
            amount: 3.0,
            operation: ModifierOperation::Add,
        });
        assert!((instance.value() - 15.0).abs() < f64::EPSILON);

        // MULTIPLY_BASE: 15.0 * (1.0 + 0.5 + 0.2) = 15.0 * 1.7 = 25.5
        instance.add_or_replace_modifier(Modifier {
            id: "mul_base_1".to_string(),
            amount: 0.5,
            operation: ModifierOperation::MultiplyBase,
        });
        instance.add_or_replace_modifier(Modifier {
            id: "mul_base_2".to_string(),
            amount: 0.2,
            operation: ModifierOperation::MultiplyBase,
        });
        assert!((instance.value() - 25.5).abs() < f64::EPSILON);

        // MULTIPLY_TOTAL: 25.5 * (1.0 + 0.1) * (1.0 + 0.2) = 25.5 * 1.1 * 1.2 = 33.66
        instance.add_or_replace_modifier(Modifier {
            id: "mul_total_1".to_string(),
            amount: 0.1,
            operation: ModifierOperation::MultiplyTotal,
        });
        instance.add_or_replace_modifier(Modifier {
            id: "mul_total_2".to_string(),
            amount: 0.2,
            operation: ModifierOperation::MultiplyTotal,
        });
        assert!((instance.value() - 33.66).abs() < 1e-9);
    }

    #[test]
    fn sanitized_value_clamps_to_ranged_attribute_bounds() {
        // ARMOR has bounds 0.0..=30.0
        let mut armor = AttributeInstance::new(10.0);
        armor.add_or_replace_modifier(Modifier {
            id: "overflow".to_string(),
            amount: 50.0,
            operation: ModifierOperation::Add,
        });
        assert!((armor.sanitized_value(&Attributes::ARMOR) - 30.0).abs() < f64::EPSILON);

        armor.add_or_replace_modifier(Modifier {
            id: "underflow".to_string(),
            amount: -100.0,
            operation: ModifierOperation::Add,
        });
        assert!((armor.sanitized_value(&Attributes::ARMOR) - 0.0).abs() < f64::EPSILON);

        // NaN sanitizes to min_value (RangedAttribute::sanitizeValue)
        let nan_instance = AttributeInstance::new(f64::NAN);
        assert!((nan_instance.sanitized_value(&Attributes::MAX_HEALTH) - 1.0).abs() < f64::EPSILON);
    }
}
