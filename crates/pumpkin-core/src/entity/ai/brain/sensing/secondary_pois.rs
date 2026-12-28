use pumpkin_data::{Block, dimension::Dimension};

use crate::entity::passive::villager::{VillagerEntity, VillagerFarmland, VillagerProfession};

use super::super::BrainTick;
use super::super::memory::{GlobalPos, MemoryModuleId, types};
use super::Sensor;

const REQUIRES: [MemoryModuleId; 1] = [types::SECONDARY_JOB_SITE.id()];

pub struct SecondaryPoiSensor;

impl Sensor for SecondaryPoiSensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        let Some(villager) = tick.mob.cast_any().downcast_ref::<VillagerEntity>() else {
            return;
        };
        let profession = villager
            .villager_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .profession_enum();
        let secondary_poi = profession.secondary_poi();
        let farmland = (profession == VillagerProfession::Farmer).then(VillagerFarmland::load);
        let matches_secondary = |block: &Block| {
            secondary_poi.contains(&block)
                || farmland
                    .as_ref()
                    .is_some_and(|farmland| farmland.contains(block))
        };
        if secondary_poi.is_empty() {
            tick.state.erase(types::SECONDARY_JOB_SITE.id());
            return;
        }
        let Some(dimension) = Dimension::from_name(tick.world.dimension.minecraft_name) else {
            return;
        };
        let center = tick.mob.get_entity().block_pos.load();
        let min_x = center.0.x - 4;
        let max_x = center.0.x + 4;
        let min_y = center.0.y - 2;
        let max_y = center.0.y + 2;
        let min_z = center.0.z - 4;
        let max_z = center.0.z + 4;
        let min_cx = min_x >> 4;
        let max_cx = max_x >> 4;
        let min_sy = min_y >> 4;
        let max_sy = max_y >> 4;
        let min_cz = min_z >> 4;
        let max_cz = max_z >> 4;
        let mut job_sites = Vec::new();
        for cx in min_cx..=max_cx {
            let x_lo = min_x.max(cx << 4);
            let x_hi = max_x.min((cx << 4) + 15);
            for cz in min_cz..=max_cz {
                let z_lo = min_z.max(cz << 4);
                let z_hi = max_z.min((cz << 4) + 15);
                tick.world.with_cached_chunk(
                    &pumpkin_util::math::vector2::Vector2::new(cx, cz),
                    |chunk| {
                        let blocks = chunk
                            .section
                            .block_sections
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let min_section_y = chunk.section.min_y >> 4;
                        for sy in min_sy..=max_sy {
                            let Ok(idx) = usize::try_from(sy - min_section_y) else {
                                continue;
                            };
                            let Some(palette) = blocks.get(idx) else {
                                continue;
                            };
                            if !palette.contains_matching(|state| {
                                let block = pumpkin_data::Block::from_state_id(state);
                                matches_secondary(block)
                            }) {
                                continue;
                            }
                            let y_lo = min_y.max(sy << 4);
                            let y_hi = max_y.min((sy << 4) + 15);
                            for x in x_lo..=x_hi {
                                let rx = (x & 15) as usize;
                                for y in y_lo..=y_hi {
                                    let ry = (y & 15) as usize;
                                    for z in z_lo..=z_hi {
                                        let rz = (z & 15) as usize;
                                        let block = pumpkin_data::Block::from_state_id(
                                            palette.get(rx, ry, rz),
                                        );
                                        if matches_secondary(block) {
                                            job_sites.push(GlobalPos::new(
                                                dimension,
                                                pumpkin_util::math::position::BlockPos::new(
                                                    x, y, z,
                                                ),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    },
                );
            }
        }
        if job_sites.is_empty() {
            tick.state.erase(types::SECONDARY_JOB_SITE.id());
        } else {
            // Preserve the vanilla `x, y, z` scan order across chunk and section boundaries.
            job_sites.sort_unstable_by_key(|site| (site.pos.0.x, site.pos.0.y, site.pos.0.z));
            tick.state.set(types::SECONDARY_JOB_SITE, job_sites);
        }
    }
}
