use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use crate::entity::EntityBase;
use crate::entity::ai::brain::VisibilityContext;
use crate::entity::ai::brain::sensing::is_entity_targetable;

use super::value::describe_entity;

pub struct NearestVisibleLivingEntities {
    nearby: Arc<[Arc<dyn EntityBase>]>,
    /// 0 = unknown, 1 = false, 2 = true, indexed parallel to `nearby`.
    /// Allocated lazily on first visibility check.
    targetable: OnceLock<Box<[AtomicU8]>>,
}

impl Default for NearestVisibleLivingEntities {
    fn default() -> Self {
        Self {
            nearby: Arc::from([]),
            targetable: OnceLock::new(),
        }
    }
}

impl NearestVisibleLivingEntities {
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn new(nearby: Arc<[Arc<dyn EntityBase>]>) -> Self {
        Self {
            nearby,
            targetable: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn nearby(&self) -> &[Arc<dyn EntityBase>] {
        &self.nearby
    }

    fn is_targetable_at(
        &self,
        index: usize,
        entity: &Arc<dyn EntityBase>,
        ctx: &VisibilityContext<'_>,
    ) -> bool {
        let cache = self.targetable.get_or_init(|| {
            (0..self.nearby.len())
                .map(|_| AtomicU8::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        let state = cache[index].load(Ordering::Relaxed);
        if state != 0 {
            return state == 2;
        }
        let result = is_entity_targetable(ctx, entity.as_ref());
        cache[index].store(if result { 2 } else { 1 }, Ordering::Relaxed);
        result
    }

    pub fn find_closest(
        &self,
        ctx: &VisibilityContext<'_>,
        filter: impl Fn(&Arc<dyn EntityBase>) -> bool,
    ) -> Option<Arc<dyn EntityBase>> {
        self.nearby
            .iter()
            .enumerate()
            .find(|&(idx, entity)| filter(entity) && self.is_targetable_at(idx, entity, ctx))
            .map(|(_, entity)| entity.clone())
    }

    pub fn find_all<'s>(
        &'s self,
        ctx: &'s VisibilityContext<'_>,
        filter: impl Fn(&Arc<dyn EntityBase>) -> bool + 's,
    ) -> impl Iterator<Item = &'s Arc<dyn EntityBase>> + 's {
        self.nearby
            .iter()
            .enumerate()
            .filter(move |&(idx, entity)| filter(entity) && self.is_targetable_at(idx, entity, ctx))
            .map(|(_, entity)| entity)
    }

    #[must_use]
    pub fn contains(&self, target: &dyn EntityBase, ctx: &VisibilityContext<'_>) -> bool {
        let target_id = target.get_entity().entity_id;
        self.nearby.iter().enumerate().any(|(idx, entity)| {
            entity.get_entity().entity_id == target_id && self.is_targetable_at(idx, entity, ctx)
        })
    }

    pub fn contains_any(
        &self,
        ctx: &VisibilityContext<'_>,
        filter: impl Fn(&Arc<dyn EntityBase>) -> bool,
    ) -> bool {
        self.nearby
            .iter()
            .enumerate()
            .any(|(idx, entity)| filter(entity) && self.is_targetable_at(idx, entity, ctx))
    }
}

impl fmt::Debug for NearestVisibleLivingEntities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let described: Vec<String> = self
            .nearby
            .iter()
            .map(|entity| describe_entity(entity.as_ref()))
            .collect();
        write!(f, "[{}]", described.join(", "))
    }
}
