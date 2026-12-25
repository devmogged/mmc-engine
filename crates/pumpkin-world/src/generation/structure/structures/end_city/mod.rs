mod layout;

use std::sync::{Arc, Mutex, OnceLock};

use pumpkin_data::{
    Block, BlockDirection, BlockState, Mirror, Rotation,
    block_properties::{ChestLikeProperties, HorizontalFacing},
    item::Item,
    item_stack::ItemStack,
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::{
    math::{block_box::BlockBox, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::{
    ProtoChunk,
    generation::structure::{
        piece::StructurePieceType,
        structures::{
            StructureGenerator, StructureGeneratorContext, StructurePiece, StructurePieceBase,
            StructurePiecesCollector, StructurePosition,
        },
        template::{BlockStateResolver, PaletteEntry, get_block_entity_id},
    },
    world::WorldPortalExt,
};

use self::layout::{EndCityLayout, PieceDescriptor};

const LOOT_TABLE: &str = "minecraft:chests/end_city_treasure";

/// How a registered generation provider handles the Elytra marker.
pub enum ElytraMarker {
    Frame,
    Chest(String),
}

static ELYTRA_MARKER: OnceLock<ElytraMarker> = OnceLock::new();

/// Install before worlds generate chunks. Frame markers carry provenance
/// to entity admission so they can have a policy distinct from template frames.
pub fn install_elytra_marker(marker: ElytraMarker) -> bool {
    ELYTRA_MARKER.set(marker).is_ok()
}

pub struct EndCityGenerator;

impl EndCityGenerator {
    #[must_use]
    pub fn get_structure_position_checked(
        &self,
        mut context: StructureGeneratorContext<'_>,
        is_valid_biome: impl FnOnce(BlockPos) -> bool,
    ) -> Option<StructurePosition> {
        let rotation = Rotation::from_index(context.random.next_bounded_i32(4) as u8);
        let x = context.chunk_x * 16 + 7;
        let z = context.chunk_z * 16 + 7;
        let (offset_x, offset_z) = match rotation {
            Rotation::None => (5, 5),
            Rotation::Clockwise90 => (-5, 5),
            Rotation::Rotate180 => (-5, -5),
            Rotation::CounterClockwise90 => (5, -5),
        };
        let y = {
            let sampler = context.height_sampler.as_deref_mut()?;
            let mut min_y = sampler.estimate_height(x, z) - 1;
            if min_y < 60 {
                return None;
            }
            for (cx, cz) in [
                (x, z + offset_z),
                (x + offset_x, z),
                (x + offset_x, z + offset_z),
            ] {
                min_y = min_y.min(sampler.estimate_height(cx, cz) - 1);
                if min_y < 60 {
                    return None;
                }
            }
            min_y
        };

        let start_pos = BlockPos::new(x, y, z);
        if !is_valid_biome(start_pos) {
            return None;
        }

        let descriptors =
            EndCityLayout::create(Vector3::new(x, y, z), rotation, &mut context.random)?;
        let mut collector = StructurePiecesCollector::default();
        for descriptor in descriptors {
            collector.add_piece(Box::new(EndCityTemplatePiece::new(descriptor)));
        }
        Some(StructurePosition {
            start_pos,
            collector: Arc::new(Mutex::new(collector)),
        })
    }
}

impl StructureGenerator for EndCityGenerator {
    fn get_structure_position(
        &self,
        context: StructureGeneratorContext<'_>,
    ) -> Option<StructurePosition> {
        self.get_structure_position_checked(context, |_| true)
    }
}

struct EndCityTemplatePiece {
    piece: StructurePiece,
    descriptor: PieceDescriptor,
}

impl EndCityTemplatePiece {
    const fn new(descriptor: PieceDescriptor) -> Self {
        Self {
            piece: StructurePiece::new(StructurePieceType::EndCity, descriptor.bounding_box, 0),
            descriptor,
        }
    }

    const fn world_position(&self, local: Vector3<i32>) -> Vector3<i32> {
        let (x, z) = self.descriptor.rotation.rotate_offset(local.x, local.z);
        Vector3::new(
            self.descriptor.template_position.x + x,
            self.descriptor.template_position.y + local.y,
            self.descriptor.template_position.z + z,
        )
    }

    fn place_blocks(
        &self,
        chunk: &mut ProtoChunk,
        random: &mut RandomGenerator,
        chunk_box: &BlockBox,
    ) {
        for block in &self.descriptor.template.blocks {
            let palette = &self.descriptor.template.palette[block.state as usize];
            if matches!(
                palette.name.as_ref(),
                "minecraft:structure_void" | "minecraft:structure_block"
            ) || (!self.descriptor.overwrite && palette.name == "minecraft:air")
            {
                continue;
            }
            let position = self.world_position(block.pos);
            if !chunk_box.contains_pos(&position) {
                continue;
            }
            let Some(state) =
                BlockStateResolver::resolve(palette, self.descriptor.rotation, Mirror::None)
            else {
                continue;
            };
            chunk.set_block_state(position.x, position.y, position.z, state);
            Self::place_block_entity(chunk, palette, block.nbt.as_deref(), position, random);
        }

        for block in &self.descriptor.template.blocks {
            let palette = &self.descriptor.template.palette[block.state as usize];
            if palette.name != "minecraft:structure_block" {
                continue;
            }
            let Some(marker) = block
                .nbt
                .as_ref()
                .and_then(|nbt| nbt.get_string("metadata"))
            else {
                continue;
            };
            self.handle_marker(
                chunk,
                random,
                marker,
                self.world_position(block.pos),
                chunk_box,
            );
        }
    }

    fn place_block_entity(
        chunk: &mut ProtoChunk,
        palette: &PaletteEntry,
        template_nbt: Option<&NbtCompound>,
        position: Vector3<i32>,
        random: &mut RandomGenerator,
    ) {
        let block_entity_id = get_block_entity_id(&palette.name);
        if template_nbt.is_none() && block_entity_id.is_none() {
            return;
        }
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", block_entity_id.unwrap_or(&palette.name).to_string());
        nbt.put_int("x", position.x);
        nbt.put_int("y", position.y);
        nbt.put_int("z", position.z);
        if let Some(template_nbt) = template_nbt {
            for (key, value) in &template_nbt.child_tags {
                if !matches!(key.as_ref(), "x" | "y" | "z" | "id") {
                    nbt.child_tags.insert(key.clone(), value.clone());
                }
            }
        }
        if nbt.get_string("LootTable").is_some() && nbt.get_long("LootTableSeed").is_none() {
            nbt.put_long("LootTableSeed", random.next_i64());
        }
        chunk.add_block_entity(nbt);
    }

    fn handle_marker(
        &self,
        chunk: &mut ProtoChunk,
        random: &mut RandomGenerator,
        marker: &str,
        position: Vector3<i32>,
        chunk_box: &BlockBox,
    ) {
        if marker.starts_with("Chest") {
            let chest_position = Vector3::new(position.x, position.y - 1, position.z);
            if chunk_box.contains_pos(&chest_position) {
                let mut nbt = NbtCompound::new();
                nbt.put_string("id", "minecraft:chest".to_string());
                nbt.put_int("x", chest_position.x);
                nbt.put_int("y", chest_position.y);
                nbt.put_int("z", chest_position.z);
                nbt.put_string("LootTable", LOOT_TABLE.to_string());
                nbt.put_long("LootTableSeed", random.next_i64());
                chunk.add_block_entity(nbt);
            }
            return;
        }
        if marker.starts_with("Elytra")
            && let Some(ElytraMarker::Chest(table)) = ELYTRA_MARKER.get()
        {
            let chest = Vector3::new(position.x, position.y - 1, position.z);
            if chunk_box.contains_pos(&chest) {
                let mut props = ChestLikeProperties::default(&Block::CHEST);
                props.facing = match self.descriptor.rotation {
                    Rotation::None => HorizontalFacing::South,
                    Rotation::Clockwise90 => HorizontalFacing::West,
                    Rotation::Rotate180 => HorizontalFacing::North,
                    Rotation::CounterClockwise90 => HorizontalFacing::East,
                };
                chunk.set_block_state(
                    chest.x,
                    chest.y,
                    chest.z,
                    BlockState::from_id(props.to_state_id(&Block::CHEST)),
                );
                let mut nbt = NbtCompound::new();
                nbt.put_string("id", "minecraft:chest".to_owned());
                nbt.put_int("x", chest.x);
                nbt.put_int("y", chest.y);
                nbt.put_int("z", chest.z);
                nbt.put_string("LootTable", table.clone());
                nbt.put_long("LootTableSeed", random.next_i64());
                chunk.add_block_entity(nbt);
            }
            return;
        }
        if !chunk_box.contains_pos(&position) {
            return;
        }
        if marker.starts_with("Sentry") {
            chunk.add_structure_entity(entity_nbt(
                "minecraft:shulker",
                Vector3::new(
                    f64::from(position.x) + 0.5,
                    f64::from(position.y),
                    f64::from(position.z) + 0.5,
                ),
            ));
        } else if marker.starts_with("Elytra") {
            chunk.add_structure_entity(self.item_frame_nbt(position));
        }
    }

    fn item_frame_nbt(&self, position: Vector3<i32>) -> NbtCompound {
        let facing = match self.descriptor.rotation {
            Rotation::None => BlockDirection::South,
            Rotation::Clockwise90 => BlockDirection::West,
            Rotation::Rotate180 => BlockDirection::North,
            Rotation::CounterClockwise90 => BlockDirection::East,
        };
        let offset = facing.to_offset();
        let mut nbt = entity_nbt(
            "minecraft:item_frame",
            Vector3::new(
                f64::from(position.x) + 0.5 - f64::from(offset.x) * 0.46875,
                f64::from(position.y) + 0.5,
                f64::from(position.z) + 0.5 - f64::from(offset.z) * 0.46875,
            ),
        );
        nbt.put_byte("Facing", facing.to_index() as i8);
        if matches!(ELYTRA_MARKER.get(), Some(ElytraMarker::Frame)) {
            nbt.put_bool("PumpkinEndShipMarker", true);
        }
        nbt.put(
            "block_pos",
            NbtTag::IntArray(vec![position.x, position.y, position.z]),
        );
        nbt.put_byte("ItemRotation", 0);
        nbt.child_tags.insert(
            "Rotation".into(),
            NbtTag::List(vec![
                match facing {
                    BlockDirection::South => 0.0f32,
                    BlockDirection::West => 90.0,
                    BlockDirection::North => 180.0,
                    BlockDirection::East => 270.0,
                    BlockDirection::Down | BlockDirection::Up => unreachable!(),
                }
                .into(),
                0.0f32.into(),
            ]),
        );
        if let Some(item) = ItemStack::new(1, &Item::ELYTRA).to_nbt() {
            nbt.put_compound("Item", item);
        }
        nbt
    }
}

impl StructurePieceBase for EndCityTemplatePiece {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get_structure_piece(&self) -> &StructurePiece {
        &self.piece
    }

    fn get_structure_piece_mut(&mut self) -> &mut StructurePiece {
        &mut self.piece
    }

    fn place(
        &mut self,
        chunk: &mut ProtoChunk,
        _block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        _seed: i64,
        chunk_box: &BlockBox,
    ) {
        self.place_blocks(chunk, random, chunk_box);
    }
}

fn entity_nbt(id: &str, position: Vector3<f64>) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    nbt.put_string("id", id.to_string());
    nbt.put(
        "Pos",
        NbtTag::List(vec![
            position.x.into(),
            position.y.into(),
            position.z.into(),
        ]),
    );
    nbt.put(
        "Motion",
        NbtTag::List(vec![0.0.into(), 0.0.into(), 0.0.into()]),
    );
    nbt.put("Rotation", NbtTag::List(vec![0.0f32.into(), 0.0f32.into()]));
    nbt
}
