use pumpkin_data::{
    BlockState,
    material_rule::{ConditionMaterialRule, MaterialRule, SequenceMaterialRule},
};

use super::MaterialRuleContext;
use crate::{
    ProtoChunk,
    generation::{
        noise::router::surface_height_sampler::SurfaceHeightEstimateSampler,
        surface::test_condition,
    },
};

#[inline]
pub fn try_apply_material_rule(
    rule: &MaterialRule,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> Option<&'static BlockState> {
    match rule {
        MaterialRule::Badlands(_badlands) => Some(BadLandsMaterialRule::try_apply(context)),
        MaterialRule::Block(block) => Some(BlockMaterialRule::try_apply(block.result_state)),
        MaterialRule::Sequence(sequence) => {
            try_apply_sequence(sequence, chunk, context, surface_height_estimate_sampler)
        }
        MaterialRule::Condition(condition) => {
            try_apply_condition(condition, chunk, context, surface_height_estimate_sampler)
        }
        MaterialRule::OreVein(ore_vein) => context.try_apply_ore_vein(ore_vein),
    }
}

pub struct BadLandsMaterialRule;

impl BadLandsMaterialRule {
    pub fn try_apply(context: &mut MaterialRuleContext) -> &'static BlockState {
        context.terrain_builder.get_terracotta_block(
            context.block_pos_x,
            context.block_pos_y,
            context.block_pos_z,
        )
    }
}

pub struct BlockMaterialRule;

impl BlockMaterialRule {
    pub const fn try_apply(state: &'static BlockState) -> &'static BlockState {
        state
    }
}

#[inline]
pub fn try_apply_sequence(
    rule: &SequenceMaterialRule,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> Option<&'static BlockState> {
    for seq in rule.sequence {
        if let Some(state) =
            try_apply_material_rule(seq, chunk, context, surface_height_estimate_sampler)
        {
            return Some(state);
        }
    }
    None
}

#[inline]
pub fn try_apply_condition(
    rule: &ConditionMaterialRule,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> Option<&'static BlockState> {
    if test_condition(
        &rule.if_true,
        chunk,
        context,
        surface_height_estimate_sampler,
    ) {
        return try_apply_material_rule(
            rule.then_run,
            chunk,
            context,
            surface_height_estimate_sampler,
        );
    }
    None
}

use super::{
    BiomeMaterialCondition, HoleMaterialCondition, SurfaceMaterialCondition,
    steep_material_condition, test_noise_threshold,
};
use crate::chunk_system::generation_cache::SurfaceBiomeNeighborhood;
use pumpkin_data::{
    chunk::Biome,
    material_rule::{MaterialCondition, NoiseThresholdMaterialCondition, OreVeinMaterialRule},
};
use pumpkin_util::{
    math::vertical_surface_type::VerticalSurfaceType,
    random::{
        RandomImpl, hash_block_pos, legacy_rand::LegacyRand, xoroshiro128::XoroshiroSplitter,
    },
};

enum GradientRandom {
    Xoroshiro(XoroshiroSplitter),
    Legacy(u64),
}

enum CompiledCondition {
    BiomeMask(u128),
    Biome(&'static [&'static Biome]),
    NoiseThreshold {
        cond: &'static NoiseThresholdMaterialCondition,
        cached: std::cell::Cell<(i64, bool)>,
    },
    NoiseThreshold3d(&'static NoiseThresholdMaterialCondition),
    VerticalGradient {
        true_at: i32,
        false_at: i32,
        inv_span: f64,
        random: GradientRandom,
    },
    YAbove {
        anchor_y: i32,
        surface_depth_multiplier: i32,
        add_stone_depth: bool,
    },
    Water {
        offset: i32,
        surface_depth_multiplier: i32,
        add_stone_depth: bool,
    },
    Temperature,
    Steep,
    Not(u32),
    Hole,
    AbovePreliminarySurface,
    StoneDepth {
        offset: i32,
        add_surface_depth: bool,
        secondary_depth_range: i32,
        is_ceiling: bool,
    },
}

#[derive(Clone, Copy)]
enum CompiledRule {
    Block(&'static BlockState),
    Badlands,
    OreVein(&'static OreVeinMaterialRule),
    Condition { cond: u32, then_run: u32 },
    Sequence { start: u32, len: u32 },
}

enum FoldedCond {
    Const(bool),
    Dynamic(u32),
}

#[derive(Clone, Copy)]
pub enum BelowPrelimYAction {
    None,
    Const(&'static BlockState),
    Dynamic,
}

pub struct CompiledSurfaceRule {
    nodes: Vec<CompiledRule>,
    children: Vec<u32>,
    conditions: Vec<CompiledCondition>,
    root: Option<u32>,
    below_prelim_root: Option<u32>,
    below_prelim_min_y: i32,
    below_prelim_max_y: i32,
    below_prelim_uses_column_state: bool,
    below_prelim_y_table: Vec<BelowPrelimYAction>,
    below_prelim_no_vein_root: Option<u32>,
    below_prelim_no_vein_min_y: i32,
    below_prelim_no_vein_max_y: i32,
    below_prelim_no_vein_y_table: Vec<BelowPrelimYAction>,
    uses_preliminary_surface: bool,
    uses_ceiling: bool,
    ceiling_max_depth_gt_one: bool,
}

fn cond_uses_preliminary_surface(cond: &MaterialCondition) -> bool {
    match cond {
        MaterialCondition::AbovePreliminarySurface(_) => true,
        MaterialCondition::Not(not) => cond_uses_preliminary_surface(not.invert),
        _ => false,
    }
}

fn rule_uses_preliminary_surface(rule: &MaterialRule) -> bool {
    match rule {
        MaterialRule::Condition(c) => {
            cond_uses_preliminary_surface(&c.if_true) || rule_uses_preliminary_surface(c.then_run)
        }
        MaterialRule::Sequence(s) => s.sequence.iter().any(rule_uses_preliminary_surface),
        MaterialRule::Block(_) | MaterialRule::Badlands(_) | MaterialRule::OreVein(_) => false,
    }
}

impl CompiledSurfaceRule {
    pub fn compile(
        rule: &'static MaterialRule,
        surface_biomes: &SurfaceBiomeNeighborhood,
        has_ore_vein: bool,
        context: &MaterialRuleContext,
    ) -> Self {
        let uses_preliminary_surface = rule_uses_preliminary_surface(rule);
        let mut compiled = Self {
            nodes: Vec::with_capacity(32),
            children: Vec::with_capacity(32),
            conditions: Vec::with_capacity(32),
            root: None,
            below_prelim_root: None,
            below_prelim_min_y: i32::MIN,
            below_prelim_max_y: i32::MAX,
            below_prelim_uses_column_state: false,
            below_prelim_y_table: Vec::new(),
            below_prelim_no_vein_root: None,
            below_prelim_no_vein_min_y: i32::MAX,
            below_prelim_no_vein_max_y: i32::MIN,
            below_prelim_no_vein_y_table: Vec::new(),
            uses_preliminary_surface,
            uses_ceiling: false,
            ceiling_max_depth_gt_one: false,
        };
        if uses_preliminary_surface {
            let cmin = i32::from(context.min_y);
            let cmax = cmin + i32::from(context.height) - 1;
            compiled.root =
                compiled.compile_rule(rule, surface_biomes, has_ore_vein, context, Some(true));
            compiled.below_prelim_root =
                compiled.compile_rule(rule, surface_biomes, has_ore_vein, context, Some(false));
            if let Some(below_root) = compiled.below_prelim_root {
                compiled.below_prelim_uses_column_state =
                    compiled.rule_uses_column_state(below_root);
                let (min_y, max_y, table) = compiled.build_y_table(below_root, cmin, cmax);
                if table.is_empty() {
                    compiled.below_prelim_root = None;
                } else {
                    compiled.below_prelim_min_y = min_y;
                    compiled.below_prelim_max_y = max_y;
                    compiled.below_prelim_y_table = table;
                }
            }
            if compiled.below_prelim_root.is_none() {
                compiled.below_prelim_min_y = i32::MAX;
                compiled.below_prelim_max_y = i32::MIN;
            }
            if has_ore_vein {
                compiled.below_prelim_no_vein_root =
                    compiled.compile_rule(rule, surface_biomes, false, context, Some(false));
                if let Some(no_vein_root) = compiled.below_prelim_no_vein_root {
                    let (min_y, max_y, table) = compiled.build_y_table(no_vein_root, cmin, cmax);
                    if table.is_empty() {
                        compiled.below_prelim_no_vein_root = None;
                    } else {
                        compiled.below_prelim_no_vein_min_y = min_y;
                        compiled.below_prelim_no_vein_max_y = max_y;
                        compiled.below_prelim_no_vein_y_table = table;
                    }
                }
            } else {
                compiled.below_prelim_no_vein_root = compiled.below_prelim_root;
                compiled.below_prelim_no_vein_min_y = compiled.below_prelim_min_y;
                compiled.below_prelim_no_vein_max_y = compiled.below_prelim_max_y;
                compiled.below_prelim_no_vein_y_table = compiled.below_prelim_y_table.clone();
            }
        } else {
            compiled.root =
                compiled.compile_rule(rule, surface_biomes, has_ore_vein, context, None);
            compiled.below_prelim_root = compiled.root;
        }
        compiled
    }

    #[inline]
    pub const fn below_prelim_uses_column_state(&self) -> bool {
        self.below_prelim_uses_column_state
    }

    #[inline]
    pub const fn below_prelim_bounds(&self) -> (i32, i32) {
        (self.below_prelim_min_y, self.below_prelim_max_y)
    }

    #[inline]
    pub fn below_prelim_action(&self, y: i32) -> BelowPrelimYAction {
        if y < self.below_prelim_min_y || y > self.below_prelim_max_y {
            return BelowPrelimYAction::None;
        }
        self.below_prelim_y_table
            .get((y - self.below_prelim_min_y) as usize)
            .copied()
            .unwrap_or(BelowPrelimYAction::Dynamic)
    }

    #[inline]
    pub fn eval_below_prelim(
        &self,
        chunk: &mut ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        self.eval_rule(
            self.below_prelim_root?,
            chunk,
            context,
            surface_height_estimate_sampler,
        )
    }

    fn build_y_table(
        &self,
        root: u32,
        cmin: i32,
        cmax: i32,
    ) -> (i32, i32, Vec<BelowPrelimYAction>) {
        let (rmin, rmax) = self.rule_y_bounds(root);
        let (lo, hi) = (rmin.max(cmin), rmax.min(cmax));
        if lo > hi {
            return (i32::MAX, i32::MIN, Vec::new());
        }
        let table: Vec<_> = (lo..=hi).map(|y| self.eval_rule_const_y(root, y)).collect();
        let first = table
            .iter()
            .position(|a| !matches!(a, BelowPrelimYAction::None));
        let last = table
            .iter()
            .rposition(|a| !matches!(a, BelowPrelimYAction::None));
        if let (Some(f), Some(l)) = (first, last) {
            (lo + f as i32, lo + l as i32, table[f..=l].to_vec())
        } else {
            (i32::MAX, i32::MIN, Vec::new())
        }
    }

    #[inline]
    pub const fn below_prelim_no_vein_bounds(&self) -> (i32, i32) {
        (
            self.below_prelim_no_vein_min_y,
            self.below_prelim_no_vein_max_y,
        )
    }

    #[inline]
    pub fn below_prelim_no_vein_action(&self, y: i32) -> BelowPrelimYAction {
        if y < self.below_prelim_no_vein_min_y || y > self.below_prelim_no_vein_max_y {
            return BelowPrelimYAction::None;
        }
        self.below_prelim_no_vein_y_table
            .get((y - self.below_prelim_no_vein_min_y) as usize)
            .copied()
            .unwrap_or(BelowPrelimYAction::Dynamic)
    }

    #[inline]
    pub fn eval_below_prelim_no_vein(
        &self,
        chunk: &mut ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        self.eval_rule(
            self.below_prelim_no_vein_root?,
            chunk,
            context,
            surface_height_estimate_sampler,
        )
    }

    #[inline]
    pub const fn uses_ceiling(&self) -> bool {
        self.uses_ceiling
    }

    #[inline]
    pub const fn ceiling_only_depth_one(&self) -> bool {
        self.uses_ceiling && !self.ceiling_max_depth_gt_one
    }

    #[inline]
    pub const fn uses_preliminary_surface(&self) -> bool {
        self.uses_preliminary_surface
    }

    fn cond_y_bounds(&self, cond_idx: u32) -> (i32, i32) {
        match &self.conditions[cond_idx as usize] {
            CompiledCondition::VerticalGradient {
                true_at, false_at, ..
            } => (i32::MIN, (*true_at).max(*false_at - 1)),
            CompiledCondition::YAbove {
                anchor_y,
                surface_depth_multiplier,
                add_stone_depth,
            } if *surface_depth_multiplier == 0 && !*add_stone_depth => (*anchor_y, i32::MAX),
            _ => (i32::MIN, i32::MAX),
        }
    }

    fn cond_uses_column_state(&self, cond_idx: u32) -> bool {
        match &self.conditions[cond_idx as usize] {
            CompiledCondition::StoneDepth { .. } | CompiledCondition::Water { .. } => true,
            CompiledCondition::YAbove {
                add_stone_depth, ..
            } => *add_stone_depth,
            CompiledCondition::Not(inner) => self.cond_uses_column_state(*inner),
            _ => false,
        }
    }

    fn rule_uses_column_state(&self, node_idx: u32) -> bool {
        match self.nodes[node_idx as usize] {
            CompiledRule::Block(_) | CompiledRule::Badlands | CompiledRule::OreVein(_) => false,
            CompiledRule::Condition { cond, then_run } => {
                self.cond_uses_column_state(cond) || self.rule_uses_column_state(then_run)
            }
            CompiledRule::Sequence { start, len } => {
                let s = start as usize;
                self.children[s..s + len as usize]
                    .iter()
                    .any(|&c| self.rule_uses_column_state(c))
            }
        }
    }

    fn eval_cond_const_y(&self, cond_idx: u32, y: i32) -> Option<bool> {
        match &self.conditions[cond_idx as usize] {
            CompiledCondition::VerticalGradient {
                true_at, false_at, ..
            } => {
                if y <= *true_at {
                    Some(true)
                } else if y >= *false_at {
                    Some(false)
                } else {
                    None
                }
            }
            CompiledCondition::YAbove {
                anchor_y,
                surface_depth_multiplier: 0,
                add_stone_depth: false,
            } => Some(y >= *anchor_y),
            CompiledCondition::Not(inner) => self.eval_cond_const_y(*inner, y).map(|v| !v),
            _ => None,
        }
    }

    fn eval_rule_const_y(&self, node_idx: u32, y: i32) -> BelowPrelimYAction {
        match self.nodes[node_idx as usize] {
            CompiledRule::Block(state) => BelowPrelimYAction::Const(state),
            CompiledRule::Badlands => BelowPrelimYAction::Dynamic,
            CompiledRule::OreVein(ov) => {
                if y < ov.min_y || y >= ov.max_y {
                    BelowPrelimYAction::None
                } else {
                    BelowPrelimYAction::Dynamic
                }
            }
            CompiledRule::Condition { cond, then_run } => match self.eval_cond_const_y(cond, y) {
                Some(true) => self.eval_rule_const_y(then_run, y),
                Some(false) => BelowPrelimYAction::None,
                None => match self.eval_rule_const_y(then_run, y) {
                    BelowPrelimYAction::None => BelowPrelimYAction::None,
                    _ => BelowPrelimYAction::Dynamic,
                },
            },
            CompiledRule::Sequence { start, len } => {
                let s = start as usize;
                for &child in &self.children[s..s + len as usize] {
                    match self.eval_rule_const_y(child, y) {
                        BelowPrelimYAction::None => {}
                        action => return action,
                    }
                }
                BelowPrelimYAction::None
            }
        }
    }

    fn rule_y_bounds(&self, node_idx: u32) -> (i32, i32) {
        match self.nodes[node_idx as usize] {
            CompiledRule::Block(_) | CompiledRule::Badlands => (i32::MIN, i32::MAX),
            CompiledRule::OreVein(ov) => (ov.min_y, ov.max_y - 1),
            CompiledRule::Condition { cond, then_run } => {
                let (c_min, c_max) = self.cond_y_bounds(cond);
                let (r_min, r_max) = self.rule_y_bounds(then_run);
                (c_min.max(r_min), c_max.min(r_max))
            }
            CompiledRule::Sequence { start, len } => {
                let s = start as usize;
                let mut lo = i32::MAX;
                let mut hi = i32::MIN;
                for &child in &self.children[s..s + len as usize] {
                    let (c_min, c_max) = self.rule_y_bounds(child);
                    if c_min <= c_max {
                        lo = lo.min(c_min);
                        hi = hi.max(c_max);
                    }
                }
                (lo, hi)
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    fn compile_condition(
        &mut self,
        cond: &'static MaterialCondition,
        surface_biomes: &SurfaceBiomeNeighborhood,
        context: &MaterialRuleContext,
        prelim_override: Option<bool>,
    ) -> FoldedCond {
        let compiled = match cond {
            MaterialCondition::Biome(biome) => {
                if let Some(single_id) = surface_biomes.single_biome() {
                    return FoldedCond::Const(biome.biome_is.iter().any(|b| b.id == single_id));
                }
                if !biome
                    .biome_is
                    .iter()
                    .any(|b| surface_biomes.contains_biome(b.id))
                {
                    return FoldedCond::Const(false);
                }
                if biome.biome_is.iter().all(|b| b.id < 128) {
                    let mut mask = 0u128;
                    for b in biome.biome_is {
                        mask |= 1u128 << b.id;
                    }
                    CompiledCondition::BiomeMask(mask)
                } else {
                    CompiledCondition::Biome(biome.biome_is)
                }
            }
            MaterialCondition::NoiseThreshold(nt) => CompiledCondition::NoiseThreshold {
                cond: nt,
                cached: std::cell::Cell::new((i64::MIN, false)),
            },
            MaterialCondition::NoiseThreshold3d(nt) => CompiledCondition::NoiseThreshold3d(nt),
            MaterialCondition::VerticalGradient(vg) => {
                let min_y = i32::from(context.min_y);
                let max_y_excl = min_y + i32::from(context.height);
                let true_at = vg.true_at_and_below.resolve_y(
                    context.min_y as i16,
                    context.height,
                    context.sea_level,
                );
                let false_at = vg.false_at_and_above.resolve_y(
                    context.min_y as i16,
                    context.height,
                    context.sea_level,
                );
                if true_at >= max_y_excl - 1 {
                    return FoldedCond::Const(true);
                }
                if false_at <= min_y && true_at < min_y {
                    return FoldedCond::Const(false);
                }
                let inv_span = if false_at > true_at {
                    1.0 / f64::from(false_at - true_at)
                } else {
                    0.0
                };
                let random = if context.legacy_random_source {
                    let mut root = LegacyRand::from_seed(context.world_seed);
                    let root_seed = root.next_i64();
                    let mut derived =
                        LegacyRand::from_seed((i64::from(vg.random_hash) ^ root_seed) as u64);
                    GradientRandom::Legacy(derived.next_i64() as u64)
                } else {
                    GradientRandom::Xoroshiro(
                        context
                            .random_deriver
                            .from_lo_and_hi(vg.random_lo, vg.random_hi)
                            .next_splitter(),
                    )
                };
                CompiledCondition::VerticalGradient {
                    true_at,
                    false_at,
                    inv_span,
                    random,
                }
            }
            MaterialCondition::YAbove(ay) => CompiledCondition::YAbove {
                anchor_y: ay.anchor.resolve_y(
                    context.min_y as i16,
                    context.height,
                    context.sea_level,
                ),
                surface_depth_multiplier: ay.surface_depth_multiplier,
                add_stone_depth: ay.add_stone_depth,
            },
            MaterialCondition::Water(w) => CompiledCondition::Water {
                offset: w.offset,
                surface_depth_multiplier: w.surface_depth_multiplier,
                add_stone_depth: w.add_stone_depth,
            },
            MaterialCondition::Temperature => CompiledCondition::Temperature,
            MaterialCondition::Steep => CompiledCondition::Steep,
            MaterialCondition::Not(not) => {
                return match self.compile_condition(
                    not.invert,
                    surface_biomes,
                    context,
                    prelim_override,
                ) {
                    FoldedCond::Const(v) => FoldedCond::Const(!v),
                    FoldedCond::Dynamic(inner) => {
                        let idx = self.conditions.len() as u32;
                        self.conditions.push(CompiledCondition::Not(inner));
                        FoldedCond::Dynamic(idx)
                    }
                };
            }
            MaterialCondition::Hole(_) => CompiledCondition::Hole,
            MaterialCondition::AbovePreliminarySurface(_) => {
                if let Some(v) = prelim_override {
                    return FoldedCond::Const(v);
                }
                CompiledCondition::AbovePreliminarySurface
            }
            MaterialCondition::StoneDepth(sd) => {
                let is_ceiling = matches!(sd.surface_type, VerticalSurfaceType::Ceiling);
                if is_ceiling {
                    self.uses_ceiling = true;
                    if sd.offset != 0 || sd.add_surface_depth || sd.secondary_depth_range != 0 {
                        self.ceiling_max_depth_gt_one = true;
                    }
                }
                CompiledCondition::StoneDepth {
                    offset: sd.offset,
                    add_surface_depth: sd.add_surface_depth,
                    secondary_depth_range: sd.secondary_depth_range,
                    is_ceiling,
                }
            }
        };
        let idx = self.conditions.len() as u32;
        self.conditions.push(compiled);
        FoldedCond::Dynamic(idx)
    }

    fn compile_rule(
        &mut self,
        rule: &'static MaterialRule,
        surface_biomes: &SurfaceBiomeNeighborhood,
        has_ore_vein: bool,
        context: &MaterialRuleContext,
        prelim_override: Option<bool>,
    ) -> Option<u32> {
        match rule {
            MaterialRule::Badlands(_) => {
                let idx = self.nodes.len() as u32;
                self.nodes.push(CompiledRule::Badlands);
                Some(idx)
            }
            MaterialRule::Block(block) => {
                let idx = self.nodes.len() as u32;
                self.nodes.push(CompiledRule::Block(block.result_state));
                Some(idx)
            }
            MaterialRule::OreVein(ore_vein) => {
                if !has_ore_vein {
                    return None;
                }
                let idx = self.nodes.len() as u32;
                self.nodes.push(CompiledRule::OreVein(ore_vein));
                Some(idx)
            }
            MaterialRule::Condition(condition) => {
                match self.compile_condition(
                    &condition.if_true,
                    surface_biomes,
                    context,
                    prelim_override,
                ) {
                    FoldedCond::Const(false) => None,
                    FoldedCond::Const(true) => self.compile_rule(
                        condition.then_run,
                        surface_biomes,
                        has_ore_vein,
                        context,
                        prelim_override,
                    ),
                    FoldedCond::Dynamic(cond) => {
                        let then_run = self.compile_rule(
                            condition.then_run,
                            surface_biomes,
                            has_ore_vein,
                            context,
                            prelim_override,
                        )?;
                        let idx = self.nodes.len() as u32;
                        self.nodes.push(CompiledRule::Condition { cond, then_run });
                        Some(idx)
                    }
                }
            }
            MaterialRule::Sequence(sequence) => {
                let mut local_children = Vec::with_capacity(sequence.sequence.len());
                for seq in sequence.sequence {
                    let Some(child) = self.compile_rule(
                        seq,
                        surface_biomes,
                        has_ore_vein,
                        context,
                        prelim_override,
                    ) else {
                        continue;
                    };
                    match self.nodes[child as usize] {
                        CompiledRule::Sequence { start, len } => {
                            let s = start as usize;
                            local_children.extend_from_slice(&self.children[s..s + len as usize]);
                        }
                        CompiledRule::Block(_) | CompiledRule::Badlands => {
                            local_children.push(child);
                            break;
                        }
                        _ => local_children.push(child),
                    }
                }
                match local_children.len() {
                    0 => None,
                    1 => Some(local_children[0]),
                    _ => {
                        let start = self.children.len() as u32;
                        let len = local_children.len() as u32;
                        self.children.extend_from_slice(&local_children);
                        let idx = self.nodes.len() as u32;
                        self.nodes.push(CompiledRule::Sequence { start, len });
                        Some(idx)
                    }
                }
            }
        }
    }

    #[inline]
    pub fn try_apply(
        &self,
        chunk: &mut ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        if self.uses_preliminary_surface {
            let above_prelim =
                SurfaceMaterialCondition::test(context, surface_height_estimate_sampler);
            self.try_apply_with_prelim(
                above_prelim,
                chunk,
                context,
                surface_height_estimate_sampler,
            )
        } else {
            self.eval_rule(self.root?, chunk, context, surface_height_estimate_sampler)
        }
    }

    #[inline]
    pub fn try_apply_with_prelim(
        &self,
        above_prelim: bool,
        chunk: &mut ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        if above_prelim {
            self.eval_rule(self.root?, chunk, context, surface_height_estimate_sampler)
        } else {
            match self.below_prelim_action(context.block_pos_y) {
                BelowPrelimYAction::None => None,
                BelowPrelimYAction::Const(state) => Some(state),
                BelowPrelimYAction::Dynamic => self.eval_rule(
                    self.below_prelim_root?,
                    chunk,
                    context,
                    surface_height_estimate_sampler,
                ),
            }
        }
    }

    #[inline]
    fn eval_rule(
        &self,
        node_idx: u32,
        chunk: &mut ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> Option<&'static BlockState> {
        match self.nodes[node_idx as usize] {
            CompiledRule::Block(state) => Some(state),
            CompiledRule::Badlands => Some(BadLandsMaterialRule::try_apply(context)),
            CompiledRule::OreVein(ore_vein) => context.try_apply_ore_vein(ore_vein),
            CompiledRule::Condition { cond, then_run } => {
                if self.eval_cond(cond, chunk, context, surface_height_estimate_sampler) {
                    self.eval_rule(then_run, chunk, context, surface_height_estimate_sampler)
                } else {
                    None
                }
            }
            CompiledRule::Sequence { start, len } => {
                let s = start as usize;
                for &child in &self.children[s..s + len as usize] {
                    if let Some(state) =
                        self.eval_rule(child, chunk, context, surface_height_estimate_sampler)
                    {
                        return Some(state);
                    }
                }
                None
            }
        }
    }

    #[inline]
    #[expect(clippy::too_many_lines)]
    fn eval_cond(
        &self,
        cond_idx: u32,
        chunk: &mut ProtoChunk,
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> bool {
        match &self.conditions[cond_idx as usize] {
            CompiledCondition::BiomeMask(mask) => {
                let id = context.get_biome(chunk).id;
                id < 128 && (*mask & (1u128 << id)) != 0
            }
            CompiledCondition::Biome(biome_is) => {
                BiomeMaterialCondition::test(biome_is, chunk, context)
            }
            CompiledCondition::NoiseThreshold { cond, cached } => {
                let key = context.unique_horizontal_pos_value;
                let (cached_key, cached_val) = cached.get();
                if cached_key == key {
                    cached_val
                } else {
                    let result = test_noise_threshold(cond, 0, context);
                    cached.set((key, result));
                    result
                }
            }
            CompiledCondition::NoiseThreshold3d(nt) => {
                test_noise_threshold(nt, context.block_pos_y, context)
            }
            CompiledCondition::VerticalGradient {
                true_at,
                false_at,
                inv_span,
                random,
            } => {
                let block_y = context.block_pos_y;
                if block_y <= *true_at {
                    return true;
                }
                if block_y >= *false_at {
                    return false;
                }
                let mapped = 1.0 - f64::from(block_y - *true_at) * *inv_span;
                match random {
                    GradientRandom::Xoroshiro(splitter) => {
                        let mut rng =
                            splitter.split_pos(context.block_pos_x, block_y, context.block_pos_z);
                        f64::from(rng.next_f32()) < mapped
                    }
                    GradientRandom::Legacy(derived_seed) => {
                        let pos_seed =
                            hash_block_pos(context.block_pos_x, block_y, context.block_pos_z)
                                as u64;
                        let mut block_rand = LegacyRand::from_seed(pos_seed ^ *derived_seed);
                        f64::from(block_rand.next_f32()) < mapped
                    }
                }
            }
            CompiledCondition::YAbove {
                anchor_y,
                surface_depth_multiplier,
                add_stone_depth,
            } => {
                context.block_pos_y
                    + if *add_stone_depth {
                        context.stone_depth_above
                    } else {
                        0
                    }
                    >= *anchor_y + context.run_depth * *surface_depth_multiplier
            }
            CompiledCondition::Water {
                offset,
                surface_depth_multiplier,
                add_stone_depth,
            } => {
                context.fluid_height == i32::MIN
                    || context.block_pos_y
                        + if *add_stone_depth {
                            context.stone_depth_above
                        } else {
                            0
                        }
                        >= context.fluid_height
                            + *offset
                            + context.run_depth * *surface_depth_multiplier
            }
            CompiledCondition::Temperature => {
                let biome = context.get_biome(chunk);
                biome.weather.compute_temperature_cached(
                    f64::from(context.block_pos_x),
                    context.block_pos_y,
                    f64::from(context.block_pos_z),
                    context.sea_level,
                    &mut context.column_temperature_noise,
                    &mut context.column_frozen_ocean_warm,
                ) < 0.15f32
            }
            CompiledCondition::Steep => {
                if let Some(steep) = context.steep_material_condition {
                    steep
                } else {
                    *context.computed_steep_condition.get_or_insert_with(|| {
                        steep_material_condition(chunk, context.block_pos_x, context.block_pos_z)
                    })
                }
            }
            CompiledCondition::Not(inner) => {
                !self.eval_cond(*inner, chunk, context, surface_height_estimate_sampler)
            }
            CompiledCondition::Hole => HoleMaterialCondition::test(context),
            CompiledCondition::AbovePreliminarySurface => {
                SurfaceMaterialCondition::test(context, surface_height_estimate_sampler)
            }
            CompiledCondition::StoneDepth {
                offset,
                add_surface_depth,
                secondary_depth_range,
                is_ceiling,
            } => {
                let stone_depth = if *is_ceiling {
                    context.stone_depth_below(chunk)
                } else {
                    context.stone_depth_above
                };
                let depth = if *add_surface_depth {
                    context.run_depth
                } else {
                    0
                };
                let depth_range = if *secondary_depth_range == 0 {
                    0
                } else {
                    let sec = f64::from(context.get_secondary_depth());
                    (f64::midpoint(sec, 1.0) * f64::from(*secondary_depth_range)) as i32
                };
                stone_depth <= 1 + *offset + depth + depth_range
            }
        }
    }
}
