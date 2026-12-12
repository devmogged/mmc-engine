use proc_macro2::TokenStream;
use quote::quote;
use rayon::prelude::*;
use std::{
    collections::HashMap,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

struct ParsedJigsaw {
    pos: [u8; 3],
    name: String,
    target: String,
    pool: String,
    final_state: String,
    joint: String,
    facing: String,
    up: String,
    selection_priority: i8,
    placement_priority: i8,
}

struct ParsedTemplate {
    id: String,
    size: [u8; 3],
    jigsaws: Vec<ParsedJigsaw>,
}

fn collect_nbt_files(dir: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            let next_prefix = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            collect_nbt_files(&path, &next_prefix, files);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("nbt"))
        {
            let stem = path.file_stem().unwrap().to_string_lossy();
            let template_id = if prefix.is_empty() {
                stem.to_string()
            } else {
                format!("{prefix}/{stem}")
            };
            files.push((template_id, path));
        }
    }
}

fn parse_template_nbt(id: String, path: &Path) -> Option<ParsedTemplate> {
    let bytes = fs::read(path).ok()?;
    let mut cursor = Cursor::new(bytes);
    let compound = pumpkin_nbt::nbt_compress::read_gzip_compound_tag(&mut cursor).ok()?;

    // 1. size
    let size_list = compound.get_list("size")?;
    if size_list.len() != 3 {
        return None;
    }
    let size_x = u8::try_from(size_list[0].extract_int()?)
        .expect("structure template size X must fit in u8");
    let size_y = u8::try_from(size_list[1].extract_int()?)
        .expect("structure template size Y must fit in u8");
    let size_z = u8::try_from(size_list[2].extract_int()?)
        .expect("structure template size Z must fit in u8");
    let size = [size_x, size_y, size_z];

    // 2. palette
    let palette_list = if let Some(p) = compound.get_list("palette") {
        p
    } else if let Some(p_list) = compound.get_list("palettes") {
        let first = p_list.first()?;
        if let pumpkin_nbt::tag::NbtTag::List(list) = first {
            list
        } else {
            return None;
        }
    } else {
        return None;
    };

    struct PaletteEntryInfo {
        is_jigsaw: bool,
        facing: String,
        up: String,
    }

    let mut palette_entries = Vec::new();
    for tag in palette_list {
        let pumpkin_nbt::tag::NbtTag::Compound(entry) = tag else {
            palette_entries.push(PaletteEntryInfo {
                is_jigsaw: false,
                facing: "north".to_string(),
                up: "up".to_string(),
            });
            continue;
        };

        let block_name = entry
            .get_string("id")
            .or_else(|| entry.get_string("Name"))
            .unwrap_or_default();
        let is_jigsaw = block_name == "minecraft:jigsaw";

        let (facing, up) = if is_jigsaw {
            let orientation = entry
                .get_compound("properties")
                .or_else(|| entry.get_compound("Properties"))
                .and_then(|p| p.get_string("orientation"));
            if let Some(orientation) = orientation {
                let mut parts = orientation.split('_');
                let f = parts.next().unwrap_or("north").to_string();
                let u = parts.next().unwrap_or("up").to_string();
                (f, u)
            } else {
                ("north".to_string(), "up".to_string())
            }
        } else {
            ("north".to_string(), "up".to_string())
        };

        palette_entries.push(PaletteEntryInfo {
            is_jigsaw,
            facing,
            up,
        });
    }

    // 3. blocks
    let mut jigsaws = Vec::new();
    if let Some(blocks_list) = compound.get_list("blocks") {
        for tag in blocks_list {
            let pumpkin_nbt::tag::NbtTag::Compound(b) = tag else {
                continue;
            };
            let state_idx = b
                .get_int("state")
                .or_else(|| b.get("state").and_then(|s| s.extract_int()))
                .unwrap_or(-1) as usize;
            if state_idx >= palette_entries.len() || !palette_entries[state_idx].is_jigsaw {
                continue;
            }

            let Some(pos_list) = b.get_list("pos") else {
                continue;
            };
            if pos_list.len() != 3 {
                continue;
            }
            let px = u8::try_from(pos_list[0].extract_int().unwrap_or(0))
                .expect("jigsaw pos X must fit in u8");
            let py = u8::try_from(pos_list[1].extract_int().unwrap_or(0))
                .expect("jigsaw pos Y must fit in u8");
            let pz = u8::try_from(pos_list[2].extract_int().unwrap_or(0))
                .expect("jigsaw pos Z must fit in u8");

            let nbt = b.get_compound("nbt");
            let name = nbt
                .and_then(|n| n.get_string("name"))
                .unwrap_or_default()
                .to_string();
            let target = nbt
                .and_then(|n| n.get_string("target"))
                .unwrap_or_default()
                .to_string();
            let pool = nbt
                .and_then(|n| n.get_string("pool"))
                .unwrap_or_default()
                .to_string();
            let final_state = nbt
                .and_then(|n| n.get_string("final_state"))
                .unwrap_or_default()
                .to_string();
            let joint = nbt
                .and_then(|n| n.get_string("joint"))
                .unwrap_or_default()
                .to_string();
            let selection_priority = i8::try_from(
                nbt.and_then(|n| n.get_int("selection_priority"))
                    .unwrap_or(0),
            )
            .expect("jigsaw selection_priority must fit in i8");
            let placement_priority = i8::try_from(
                nbt.and_then(|n| n.get_int("placement_priority"))
                    .unwrap_or(0),
            )
            .expect("jigsaw placement_priority must fit in i8");

            let pal = &palette_entries[state_idx];

            jigsaws.push(ParsedJigsaw {
                pos: [px, py, pz],
                name,
                target,
                pool,
                final_state,
                joint,
                facing: pal.facing.clone(),
                up: pal.up.clone(),
                selection_priority,
                placement_priority,
            });
        }
    }

    Some(ParsedTemplate { id, size, jigsaws })
}

fn direction_to_tokens(dir: &str) -> TokenStream {
    match dir {
        "down" => quote!(pumpkin_util::BlockDirection::Down),
        "up" => quote!(pumpkin_util::BlockDirection::Up),
        "north" => quote!(pumpkin_util::BlockDirection::North),
        "south" => quote!(pumpkin_util::BlockDirection::South),
        "west" => quote!(pumpkin_util::BlockDirection::West),
        "east" => quote!(pumpkin_util::BlockDirection::East),
        _ => quote!(pumpkin_util::BlockDirection::North),
    }
}

fn joint_to_tokens(joint: &str) -> TokenStream {
    match joint {
        "aligned" => quote!(StaticJigsawJointType::Aligned),
        _ => quote!(StaticJigsawJointType::Rollable),
    }
}

pub fn build() -> TokenStream {
    println!("cargo:rerun-if-changed=../../assets/datapack/data/minecraft/structure");

    let root_dir = Path::new("../../assets/datapack/data/minecraft/structure");
    let mut files = Vec::new();
    collect_nbt_files(root_dir, "", &mut files);

    let mut parsed_templates: Vec<ParsedTemplate> = files
        .par_iter()
        .filter_map(|(id, path)| parse_template_nbt(id.clone(), path))
        .collect();

    parsed_templates.sort_by(|a, b| a.id.cmp(&b.id));

    let mut string_pool: Vec<String> = Vec::new();
    let mut string_to_idx: HashMap<String, u16> = HashMap::new();
    let mut intern_str = |s: &str| -> u16 {
        if let Some(&idx) = string_to_idx.get(s) {
            idx
        } else {
            let idx = u16::try_from(string_pool.len()).expect("jigsaw string pool overflow");
            string_pool.push(s.to_string());
            string_to_idx.insert(s.to_string(), idx);
            idx
        }
    };

    let mut metadata_entries = Vec::with_capacity(parsed_templates.len());
    let mut all_jigsaws = Vec::new();
    let mut by_id_entries: Vec<(String, u16)> = Vec::with_capacity(parsed_templates.len());
    let mut all_names = Vec::with_capacity(parsed_templates.len());

    for (tmpl_idx, tmpl) in parsed_templates.iter().enumerate() {
        let tmpl_idx_u16 = u16::try_from(tmpl_idx).expect("structure metadata count overflow");
        let id_str = &tmpl.id;
        let full_id = format!("minecraft:{id_str}");
        let [sx, sy, sz] = tmpl.size;

        let jigsaws_start =
            u16::try_from(all_jigsaws.len()).expect("total static jigsaw count overflow");
        let jigsaws_len =
            u16::try_from(tmpl.jigsaws.len()).expect("template static jigsaw count overflow");

        for j in &tmpl.jigsaws {
            let [jx, jy, jz] = j.pos;
            let name_idx = intern_str(&j.name);
            let target_idx = intern_str(&j.target);
            let pool_idx = intern_str(&j.pool);
            let final_state_idx = intern_str(&j.final_state);
            let j_joint = joint_to_tokens(&j.joint);
            let j_facing = direction_to_tokens(&j.facing);
            let j_up = direction_to_tokens(&j.up);
            let j_sel = j.selection_priority;
            let j_place = j.placement_priority;

            all_jigsaws.push(quote! {
                StaticJigsawBlock::new([#jx, #jy, #jz], #j_sel, #j_place, #j_joint, #j_facing, #j_up, #name_idx, #target_idx, #pool_idx, #final_state_idx)
            });
        }

        metadata_entries.push(quote! {
            StaticStructureMetadata::new([#sx, #sy, #sz], #jigsaws_start, #jigsaws_len)
        });

        by_id_entries.push((id_str.clone(), tmpl_idx_u16));

        all_names.push(full_id);
    }

    by_id_entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let by_id_tokens = by_id_entries
        .iter()
        .map(|(id_str, idx)| quote! { (#id_str, #idx) });
    let metadata_len = metadata_entries.len();
    let jigsaws_len = all_jigsaws.len();
    let strings_len = string_pool.len();

    quote! {
        /* This file is generated. Do not edit manually. */

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
        pub enum StaticJigsawJointType {
            #[default]
            Rollable,
            Aligned,
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct StaticJigsawBlock {
            pub pos: [u8; 3],
            pub selection_priority: i8,
            pub placement_priority: i8,
            pub joint: StaticJigsawJointType,
            pub facing: pumpkin_util::BlockDirection,
            pub up: pumpkin_util::BlockDirection,
            name_idx: u16,
            target_idx: u16,
            pool_idx: u16,
            final_state_idx: u16,
        }

        impl StaticJigsawBlock {
            #[allow(clippy::too_many_arguments)]
            const fn new(
                pos: [u8; 3],
                selection_priority: i8,
                placement_priority: i8,
                joint: StaticJigsawJointType,
                facing: pumpkin_util::BlockDirection,
                up: pumpkin_util::BlockDirection,
                name_idx: u16,
                target_idx: u16,
                pool_idx: u16,
                final_state_idx: u16,
            ) -> Self {
                Self {
                    pos,
                    selection_priority,
                    placement_priority,
                    joint,
                    facing,
                    up,
                    name_idx,
                    target_idx,
                    pool_idx,
                    final_state_idx,
                }
            }

            #[must_use]
            pub const fn name(&self) -> &'static str {
                JIGSAW_STRINGS[self.name_idx as usize]
            }

            #[must_use]
            pub const fn target(&self) -> &'static str {
                JIGSAW_STRINGS[self.target_idx as usize]
            }

            #[must_use]
            pub const fn pool(&self) -> &'static str {
                JIGSAW_STRINGS[self.pool_idx as usize]
            }

            #[must_use]
            pub const fn final_state(&self) -> &'static str {
                JIGSAW_STRINGS[self.final_state_idx as usize]
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct StaticStructureMetadata {
            pub size: [u8; 3],
            jigsaws_start: u16,
            jigsaws_len: u16,
        }

        impl StaticStructureMetadata {
            const fn new(size: [u8; 3], jigsaws_start: u16, jigsaws_len: u16) -> Self {
                Self {
                    size,
                    jigsaws_start,
                    jigsaws_len,
                }
            }

            #[must_use]
            pub fn jigsaws(&self) -> &'static [StaticJigsawBlock] {
                let start = self.jigsaws_start as usize;
                let end = start + self.jigsaws_len as usize;
                &ALL_JIGSAWS[start..end]
            }
        }

        pub struct StaticStructureMetadataList;

        static JIGSAW_STRINGS: [&str; #strings_len] = [
            #(#string_pool),*
        ];

        static ALL_JIGSAWS: [StaticJigsawBlock; #jigsaws_len] = [
            #(#all_jigsaws),*
        ];

        static METADATA_TABLE: [StaticStructureMetadata; #metadata_len] = [
            #(#metadata_entries),*
        ];

        static STRUCTURE_METADATA_BY_ID: &[(&str, u16)] = &[
            #(#by_id_tokens),*
        ];

        impl StaticStructureMetadataList {
            #[must_use]
            pub fn get(id: &str) -> Option<&'static StaticStructureMetadata> {
                let key = id.strip_prefix("minecraft:").unwrap_or(id);
                let pos = STRUCTURE_METADATA_BY_ID
                    .binary_search_by_key(&key, |&(k, _)| k)
                    .ok()?;
                Some(&METADATA_TABLE[STRUCTURE_METADATA_BY_ID[pos].1 as usize])
            }

            #[must_use]
            pub const fn all_names() -> &'static [&'static str] {
                &[
                    #(#all_names),*
                ]
            }
        }
    }
}
