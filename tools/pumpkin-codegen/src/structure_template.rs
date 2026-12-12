use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};

use flate2::Compression;
use flate2::write::DeflateEncoder;
use std::path::{Path, PathBuf};

use proc_macro2::{Literal, TokenStream};
use quote::quote;
use rayon::prelude::*;
use serde::Deserialize;

const DEFAULT_NAMESPACE: &str = "minecraft";

#[derive(Deserialize)]
struct MinimalBlockAssets {
    blocks: Vec<MinimalBlock>,
}

#[derive(Deserialize)]
struct MinimalBlock {
    name: String,
    default_state_id: u16,
    properties: Vec<i32>,
    states: Vec<MinimalBlockState>,
}

#[derive(Deserialize)]
struct MinimalBlockState {
    id: u16,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum MinimalPropertyType {
    #[serde(rename = "boolean")]
    Boolean,
    #[serde(rename = "int")]
    Int { min: u8, max: u8 },
    #[serde(rename = "enum")]
    Enum { values: Vec<String> },
}

#[derive(Deserialize)]
struct MinimalProperty {
    hash_key: i32,
    serialized_name: String,
    #[serde(flatten)]
    property_type: MinimalPropertyType,
}

fn resolve_state_id(
    block_map: &BTreeMap<String, MinimalBlock>,
    prop_map: &BTreeMap<i32, MinimalProperty>,
    name: &str,
    properties: &[(String, String)],
) -> u16 {
    let clean_name = name.strip_prefix("minecraft:").unwrap_or(name);
    let Some(block) = block_map.get(clean_name) else {
        panic!("Unknown block in structure template: {name}");
    };
    if block.properties.is_empty() || properties.is_empty() {
        return block.default_state_id;
    }

    let min_state_id = block.states[0].id;
    let mut default_idx = block.default_state_id - min_state_id;
    let mut curr = 0u16;
    let mut mul = 1u16;

    for &prop_hash in block.properties.iter().rev() {
        let prop = &prop_map[&prop_hash];
        let count = match &prop.property_type {
            MinimalPropertyType::Boolean => 2,
            MinimalPropertyType::Int { min, max } => u16::from(*max - *min + 1),
            MinimalPropertyType::Enum { values } => values.len() as u16,
        };
        let default_val_idx = default_idx % count;
        default_idx /= count;

        let val_idx = if let Some((_, v)) = properties
            .iter()
            .find(|(k, _)| k.as_str() == prop.serialized_name.as_str())
        {
            match &prop.property_type {
                MinimalPropertyType::Boolean => match v.as_str() {
                    "true" => 0,
                    "false" => 1,
                    _ => default_val_idx,
                },
                MinimalPropertyType::Int { min, max } => v
                    .parse::<u8>()
                    .ok()
                    .filter(|&n| n >= *min && n <= *max)
                    .map_or(default_val_idx, |n| u16::from(n - *min)),
                MinimalPropertyType::Enum { values } => values
                    .iter()
                    .position(|s| s == v)
                    .map_or(default_val_idx, |idx| idx as u16),
            }
        } else {
            default_val_idx
        };

        curr += val_idx * mul;
        mul *= count;
    }

    block.states[curr as usize].id
}

struct EmbeddedPack {
    id: String,
    path: PathBuf,
}

struct ParsedPaletteEntry {
    name: String,
    properties: Vec<(String, String)>,
}

struct ParsedBlockEntity {
    pos: [u8; 3],
    nbt: Vec<u8>,
}

struct ParsedEntity {
    pos: [f64; 3],
    block_pos: [i32; 3],
    nbt: Vec<u8>,
}

struct ParsedStructureTemplate {
    resource_id: String,
    bare_id: String,
    is_default: bool,
    size: [i32; 3],
    author: String,
    palettes: Vec<Vec<ParsedPaletteEntry>>,
    block_count: u32,
    packed_blocks_deflated: Vec<u8>,
    block_entities: Vec<ParsedBlockEntity>,
    entities: Vec<ParsedEntity>,
}

fn parse_palette_entry(entry: &pumpkin_nbt::compound::NbtCompound) -> ParsedPaletteEntry {
    let name = entry
        .get_string("id")
        .or_else(|| entry.get_string("Name"))
        .unwrap_or_default()
        .to_string();

    let mut properties = Vec::new();
    if let Some(props) = entry
        .get_compound("properties")
        .or_else(|| entry.get_compound("Properties"))
    {
        for (k, v) in &props.child_tags {
            if let pumpkin_nbt::tag::NbtTag::String(val) = v {
                properties.push((k.to_string(), val.to_string()));
            }
        }
    }
    properties.sort_by(|a, b| a.0.cmp(&b.0));
    ParsedPaletteEntry { name, properties }
}

fn parse_template_nbt(
    resource_id: String,
    bare_id: String,
    is_default: bool,
    path: &Path,
) -> Option<ParsedStructureTemplate> {
    let bytes = fs::read(path).ok()?;
    let mut cursor = Cursor::new(bytes);
    let compound = pumpkin_nbt::nbt_compress::read_gzip_compound_tag(&mut cursor).ok()?;

    // 1. size
    let size_list = compound.get_list("size")?;
    if size_list.len() != 3 {
        return None;
    }
    let sx = size_list[0].extract_int()?;
    let sy = size_list[1].extract_int()?;
    let sz = size_list[2].extract_int()?;
    let size = [sx, sy, sz];

    // 2. author
    let author = compound.get_string("author").unwrap_or("?").to_string();

    // 3. palettes
    let mut palettes = Vec::new();
    if let Some(palettes_list) = compound.get_list("palettes") {
        for tag in palettes_list {
            if let pumpkin_nbt::tag::NbtTag::List(list) = tag {
                let mut pal = Vec::new();
                for entry_tag in list {
                    if let pumpkin_nbt::tag::NbtTag::Compound(entry) = entry_tag {
                        pal.push(parse_palette_entry(entry));
                    }
                }
                palettes.push(pal);
            }
        }
    } else if let Some(palette_list) = compound.get_list("palette") {
        let mut pal = Vec::new();
        for entry_tag in palette_list {
            if let pumpkin_nbt::tag::NbtTag::Compound(entry) = entry_tag {
                pal.push(parse_palette_entry(entry));
            }
        }
        palettes.push(pal);
    }

    // 4. blocks (Structure-of-Arrays + raw deflate for ~92% .rodata reduction)
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut zs = Vec::new();
    let mut states = Vec::new();
    let mut block_entities = Vec::new();
    if let Some(blocks_list) = compound.get_list("blocks") {
        xs.reserve(blocks_list.len());
        ys.reserve(blocks_list.len());
        zs.reserve(blocks_list.len());
        states.reserve(blocks_list.len());
        for tag in blocks_list {
            let pumpkin_nbt::tag::NbtTag::Compound(b) = tag else {
                continue;
            };
            let Some(pos_list) = b.get_list("pos") else {
                continue;
            };
            if pos_list.len() != 3 {
                continue;
            }
            let px = pos_list[0].extract_int().unwrap_or(0);
            let py = pos_list[1].extract_int().unwrap_or(0);
            let pz = pos_list[2].extract_int().unwrap_or(0);

            let state = b
                .get_int("state")
                .or_else(|| b.get("state").and_then(|s| s.extract_int()))
                .unwrap_or(0);

            assert!(
                (0..256).contains(&px),
                "Block coordinate x out of u8 range: {px}"
            );
            assert!(
                (0..256).contains(&py),
                "Block coordinate y out of u8 range: {py}"
            );
            assert!(
                (0..256).contains(&pz),
                "Block coordinate z out of u8 range: {pz}"
            );
            assert!(
                (0..256).contains(&state),
                "Palette index out of u8 range: {state}"
            );

            xs.push(px as u8);
            ys.push(py as u8);
            zs.push(pz as u8);
            states.push(state as u8);

            if let Some(nbt) = b.get_compound("nbt") {
                let nbt_bytes = pumpkin_nbt::Nbt::from(nbt.clone()).write_unnamed_canonical();
                block_entities.push(ParsedBlockEntity {
                    pos: [px as u8, py as u8, pz as u8],
                    nbt: nbt_bytes.to_vec(),
                });
            }
        }
    }
    let block_count = xs.len() as u32;
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&xs).expect("deflate xs");
    encoder.write_all(&ys).expect("deflate ys");
    encoder.write_all(&zs).expect("deflate zs");
    encoder.write_all(&states).expect("deflate states");
    let packed_blocks_deflated = encoder.finish().expect("finish deflate");

    // 5. entities
    let mut entities = Vec::new();
    if let Some(entities_list) = compound.get_list("entities") {
        for tag in entities_list {
            let pumpkin_nbt::tag::NbtTag::Compound(e) = tag else {
                continue;
            };
            let Some(pos_list) = e.get_list("pos") else {
                continue;
            };
            if pos_list.len() != 3 {
                continue;
            }
            let px = pos_list[0].extract_double().unwrap_or(0.0);
            let py = pos_list[1].extract_double().unwrap_or(0.0);
            let pz = pos_list[2].extract_double().unwrap_or(0.0);

            let Some(block_pos_list) = e.get_list("blockPos") else {
                continue;
            };
            if block_pos_list.len() != 3 {
                continue;
            }
            let bx = block_pos_list[0].extract_int().unwrap_or(0);
            let by = block_pos_list[1].extract_int().unwrap_or(0);
            let bz = block_pos_list[2].extract_int().unwrap_or(0);

            let nbt = e.get_compound("nbt").cloned().unwrap_or_default();
            let nbt_bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed_canonical();

            entities.push(ParsedEntity {
                pos: [px, py, pz],
                block_pos: [bx, by, bz],
                nbt: nbt_bytes.to_vec(),
            });
        }
    }

    Some(ParsedStructureTemplate {
        resource_id,
        bare_id,
        is_default,
        size,
        author,
        palettes,
        block_count,
        packed_blocks_deflated,
        block_entities,
        entities,
    })
}

fn scan_structure_dir(
    dir: &Path,
    prefix: &str,
    namespace: &str,
    templates: &mut BTreeMap<String, (bool, String, PathBuf)>,
) {
    let mut entries = fs::read_dir(dir)
        .expect("read structure dir")
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();

        if path.is_dir() {
            let new_prefix = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            scan_structure_dir(&path, &new_prefix, namespace, templates);
            continue;
        }

        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("nbt"))
        {
            continue;
        }

        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("file stem");

        let rel_id = if prefix.is_empty() {
            stem.to_string()
        } else {
            format!("{prefix}/{stem}")
        };

        let resource_id = format!("{namespace}:{rel_id}");
        let is_default = namespace == DEFAULT_NAMESPACE;
        templates.insert(resource_id, (is_default, rel_id, path));
    }
}

pub fn build() -> TokenStream {
    let base_packs = [("vanilla", Path::new("../../assets/datapack"))];
    let container_dir = Path::new("../../assets/tests/datapacks");

    let mut packs = Vec::new();
    for (id, path) in base_packs {
        packs.push(EmbeddedPack {
            id: id.to_string(),
            path: path.to_path_buf(),
        });
    }

    if container_dir.is_dir() {
        let mut entries = fs::read_dir(container_dir)
            .expect("read container dir")
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .collect::<Vec<_>>();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let id = entry.file_name().to_string_lossy().to_string();
            packs.push(EmbeddedPack {
                id,
                path: entry.path(),
            });
        }
    }

    let mut file_map: BTreeMap<String, (bool, String, PathBuf)> = BTreeMap::new();
    let mut embedded_pack_names = Vec::new();

    for pack in &packs {
        let data_dir = pack.path.join("data");
        if !data_dir.is_dir() {
            continue;
        }

        if !embedded_pack_names.iter().any(|id| id == &pack.id) {
            embedded_pack_names.push(pack.id.clone());
        }

        let mut namespaces = fs::read_dir(&data_dir)
            .expect("read data dir")
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
            .collect::<Vec<_>>();
        namespaces.sort_by(|a, b| a.0.cmp(&b.0));

        for (namespace, ns_dir) in namespaces {
            let struct_dir = ns_dir.join("structure");
            if struct_dir.is_dir() {
                scan_structure_dir(&struct_dir, "", &namespace, &mut file_map);
            }
        }
    }

    let files: Vec<(String, (bool, String, PathBuf))> = file_map.into_iter().collect();

    let mut parsed_templates: Vec<ParsedStructureTemplate> = files
        .par_iter()
        .filter_map(|(res_id, (is_default, bare_id, path))| {
            parse_template_nbt(res_id.clone(), bare_id.clone(), *is_default, path)
        })
        .collect();

    parsed_templates.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));

    let blocks_assets: MinimalBlockAssets =
        serde_json::from_str(&fs::read_to_string("../../assets/blocks.json").unwrap())
            .expect("Failed to parse blocks.json");
    let block_map: BTreeMap<String, MinimalBlock> = blocks_assets
        .blocks
        .into_iter()
        .map(|b| (b.name.clone(), b))
        .collect();

    let generated_properties: Vec<MinimalProperty> =
        serde_json::from_str(&fs::read_to_string("../../assets/properties.json").unwrap())
            .expect("Failed to parse properties.json");
    let prop_map: BTreeMap<i32, MinimalProperty> = generated_properties
        .into_iter()
        .map(|p| (p.hash_key, p))
        .collect();

    let mut palette_interner: BTreeMap<(String, Vec<(String, String)>), u16> = BTreeMap::new();
    let mut palette_pool: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut nbt_interner: BTreeMap<Vec<u8>, u16> = BTreeMap::new();
    let mut nbt_pool: Vec<Vec<u8>> = Vec::new();
    let mut author_interner: BTreeMap<String, u16> = BTreeMap::new();
    let mut author_pool: Vec<String> = Vec::new();

    let mut palette_indices_flat: Vec<u16> = Vec::new();
    let mut palette_ranges_flat: Vec<(u32, u16)> = Vec::new();
    let mut packed_blocks_flat: Vec<u8> = Vec::new();
    let mut block_entities_flat: Vec<TokenStream> = Vec::new();
    let mut entities_flat: Vec<TokenStream> = Vec::new();
    let mut template_rows: Vec<TokenStream> = Vec::with_capacity(parsed_templates.len());

    for tmpl in &parsed_templates {
        let [sx, sy, sz] = tmpl.size;
        let author_idx = if let Some(&idx) = author_interner.get(&tmpl.author) {
            idx
        } else {
            let idx = u16::try_from(author_pool.len()).expect("AUTHORS exceeded u16::MAX");
            author_pool.push(tmpl.author.clone());
            author_interner.insert(tmpl.author.clone(), idx);
            idx
        };
        let block_count = tmpl.block_count;

        let palettes_start =
            u32::try_from(palette_ranges_flat.len()).expect("PALETTE_RANGES exceeded u32::MAX");
        let palettes_len =
            u16::try_from(tmpl.palettes.len()).expect("template palettes exceeded u16::MAX");
        for pal in &tmpl.palettes {
            let start = u32::try_from(palette_indices_flat.len())
                .expect("PALETTE_INDICES exceeded u32::MAX");
            let len = u16::try_from(pal.len()).expect("palette len exceeded u16::MAX");
            for entry in pal {
                let key = (entry.name.clone(), entry.properties.clone());
                let idx = if let Some(&idx) = palette_interner.get(&key) {
                    idx
                } else {
                    let idx = u16::try_from(palette_pool.len())
                        .expect("STATIC_PALETTE_ENTRIES exceeded u16::MAX");
                    palette_pool.push(key.clone());
                    palette_interner.insert(key, idx);
                    idx
                };
                palette_indices_flat.push(idx);
            }
            palette_ranges_flat.push((start, len));
        }

        let blocks_start =
            u32::try_from(packed_blocks_flat.len()).expect("PACKED_BLOCKS exceeded u32::MAX");
        let blocks_len = u32::try_from(tmpl.packed_blocks_deflated.len())
            .expect("packed_blocks_deflated exceeded u32::MAX");
        packed_blocks_flat.extend_from_slice(&tmpl.packed_blocks_deflated);

        let block_entities_start =
            u32::try_from(block_entities_flat.len()).expect("BLOCK_ENTITIES exceeded u32::MAX");
        let block_entities_len =
            u16::try_from(tmpl.block_entities.len()).expect("block_entities exceeded u16::MAX");
        for be in &tmpl.block_entities {
            let [x, y, z] = be.pos;
            let nbt_idx = if let Some(&idx) = nbt_interner.get(&be.nbt) {
                idx
            } else {
                let idx =
                    u16::try_from(nbt_pool.len()).expect("STATIC_NBT_BLOBS exceeded u16::MAX");
                nbt_pool.push(be.nbt.clone());
                nbt_interner.insert(be.nbt.clone(), idx);
                idx
            };
            block_entities_flat.push(quote! {
                StaticBlockEntity {
                    pos: [#x, #y, #z],
                    nbt_idx: #nbt_idx,
                }
            });
        }

        let entities_start =
            u32::try_from(entities_flat.len()).expect("ENTITIES exceeded u32::MAX");
        let entities_len = u16::try_from(tmpl.entities.len()).expect("entities exceeded u16::MAX");
        for e in &tmpl.entities {
            let [x, y, z] = e.pos;
            let [bx, by, bz] = e.block_pos;
            let nbt_idx = if let Some(&idx) = nbt_interner.get(&e.nbt) {
                idx
            } else {
                let idx =
                    u16::try_from(nbt_pool.len()).expect("STATIC_NBT_BLOBS exceeded u16::MAX");
                nbt_pool.push(e.nbt.clone());
                nbt_interner.insert(e.nbt.clone(), idx);
                idx
            };
            entities_flat.push(quote! {
                StaticEntity {
                    pos: [#x, #y, #z],
                    block_pos: [#bx, #by, #bz],
                    nbt_idx: #nbt_idx,
                }
            });
        }

        template_rows.push(quote! {
            StaticStructureTemplate {
                size: [#sx, #sy, #sz],
                block_count: #block_count,
                blocks_start: #blocks_start,
                blocks_len: #blocks_len,
                palettes_start: #palettes_start,
                block_entities_start: #block_entities_start,
                entities_start: #entities_start,
                author_idx: #author_idx,
                palettes_len: #palettes_len,
                block_entities_len: #block_entities_len,
                entities_len: #entities_len,
            }
        });
    }

    let mut palette_props_flat: Vec<TokenStream> = Vec::new();
    let palette_pool_tokens: Vec<TokenStream> = palette_pool
        .iter()
        .map(|(name, properties)| {
            let state_id = resolve_state_id(&block_map, &prop_map, name, properties);
            let props_start = u16::try_from(palette_props_flat.len())
                .expect("PALETTE_PROPERTIES exceeded u16::MAX");
            let props_len =
                u8::try_from(properties.len()).expect("palette properties len exceeded u8::MAX");
            for (k, v) in properties {
                palette_props_flat.push(crate::processor_list::prop_tokens(k, v));
            }
            quote! {
                StaticPaletteEntry {
                    name: #name,
                    state_id: crate::BlockStateId::new_or_air(#state_id),
                    props_start: #props_start,
                    props_len: #props_len,
                }
            }
        })
        .collect();
    let palette_pool_len = palette_pool_tokens.len();
    let palette_props_len = palette_props_flat.len();

    let mut nbt_blob_data = Vec::new();
    let mut nbt_blob_offsets: Vec<u32> = Vec::with_capacity(nbt_pool.len() + 1);
    nbt_blob_offsets.push(0);
    for bytes in &nbt_pool {
        nbt_blob_data.extend_from_slice(bytes);
        nbt_blob_offsets.push(u32::try_from(nbt_blob_data.len()).expect("NBT_DATA exceeded u32"));
    }
    let nbt_blob_data_lit = Literal::byte_string(&nbt_blob_data);
    let nbt_blob_offsets_len = nbt_blob_offsets.len();

    let packed_blocks_lit = Literal::byte_string(&packed_blocks_flat);
    let palette_indices_len = palette_indices_flat.len();
    let palette_ranges_tokens: Vec<TokenStream> = palette_ranges_flat
        .iter()
        .map(|&(start, len)| quote! { (#start, #len) })
        .collect();
    let palette_ranges_len = palette_ranges_tokens.len();
    let block_entities_len = block_entities_flat.len();
    let entities_len = entities_flat.len();
    let author_pool_len = author_pool.len();
    let data_len = parsed_templates.len();

    let names: Vec<&str> = parsed_templates
        .iter()
        .map(|t| t.resource_id.as_str())
        .collect();
    let mc_start = parsed_templates
        .iter()
        .position(|t| t.is_default)
        .unwrap_or(data_len);
    let mc_end = parsed_templates[mc_start..]
        .iter()
        .position(|t| !t.is_default)
        .map_or(data_len, |offset| mc_start + offset);
    let pack_names: Vec<&str> = embedded_pack_names.iter().map(String::as_str).collect();

    quote! {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct StaticPaletteEntry {
            pub name: &'static str,
            pub state_id: crate::BlockStateId,
            props_start: u16,
            props_len: u8,
        }

        impl StaticPaletteEntry {
            #[must_use]
            #[inline]
            pub fn properties(&self) -> &'static [crate::block_properties::Property] {
                let start = usize::from(self.props_start);
                &PALETTE_PROPERTIES[start..start + usize::from(self.props_len)]
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct StaticBlockEntity {
            pub pos: [u8; 3],
            pub nbt_idx: u16,
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        pub struct StaticEntity {
            pub pos: [f64; 3],
            pub block_pos: [i32; 3],
            pub nbt_idx: u16,
        }

        #[derive(Clone, Copy, Debug)]
        pub struct StaticStructureTemplate {
            pub size: [i32; 3],
            pub block_count: u32,
            blocks_start: u32,
            blocks_len: u32,
            palettes_start: u32,
            block_entities_start: u32,
            entities_start: u32,
            author_idx: u16,
            palettes_len: u16,
            block_entities_len: u16,
            entities_len: u16,
        }

        impl StaticStructureTemplate {
            #[must_use]
            #[inline]
            pub fn author(&self) -> &'static str {
                AUTHORS[usize::from(self.author_idx)]
            }

            #[must_use]
            #[inline]
            pub const fn palette_count(&self) -> usize {
                self.palettes_len as usize
            }

            #[must_use]
            #[inline]
            pub fn palette(&self, index: usize) -> &'static [u16] {
                let (start, len) = PALETTE_RANGES[self.palettes_start as usize + index];
                let start = start as usize;
                &PALETTE_INDICES[start..start + usize::from(len)]
            }

            #[must_use]
            #[inline]
            pub fn packed_blocks_deflated(&self) -> &'static [u8] {
                let start = self.blocks_start as usize;
                &PACKED_BLOCKS[start..start + self.blocks_len as usize]
            }

            #[must_use]
            #[inline]
            pub fn block_entities(&self) -> &'static [StaticBlockEntity] {
                let start = self.block_entities_start as usize;
                &BLOCK_ENTITIES[start..start + usize::from(self.block_entities_len)]
            }

            #[must_use]
            #[inline]
            pub fn entities(&self) -> &'static [StaticEntity] {
                let start = self.entities_start as usize;
                &ENTITIES[start..start + usize::from(self.entities_len)]
            }
        }

        static AUTHORS: [&str; #author_pool_len] = [#(#author_pool),*];

        static PALETTE_PROPERTIES: [crate::block_properties::Property; #palette_props_len] = [
            #(#palette_props_flat),*
        ];

        static STATIC_PALETTE_ENTRIES: [StaticPaletteEntry; #palette_pool_len] = [
            #(#palette_pool_tokens),*
        ];

        static NBT_BLOB_DATA: &[u8] = #nbt_blob_data_lit;

        static NBT_BLOB_OFFSETS: [u32; #nbt_blob_offsets_len] = [#(#nbt_blob_offsets),*];

        static PALETTE_INDICES: [u16; #palette_indices_len] = [#(#palette_indices_flat),*];

        static PALETTE_RANGES: [(u32, u16); #palette_ranges_len] = [#(#palette_ranges_tokens),*];

        static PACKED_BLOCKS: &[u8] = #packed_blocks_lit;

        static BLOCK_ENTITIES: [StaticBlockEntity; #block_entities_len] = [
            #(#block_entities_flat),*
        ];

        static ENTITIES: [StaticEntity; #entities_len] = [
            #(#entities_flat),*
        ];

        #[must_use]
        #[inline]
        pub fn palette_entry(idx: u16) -> &'static StaticPaletteEntry {
            &STATIC_PALETTE_ENTRIES[idx as usize]
        }

        #[must_use]
        #[inline]
        pub fn nbt_blob(idx: u16) -> &'static [u8] {
            let i = usize::from(idx);
            let start = NBT_BLOB_OFFSETS[i] as usize;
            let end = NBT_BLOB_OFFSETS[i + 1] as usize;
            &NBT_BLOB_DATA[start..end]
        }

        static TEMPLATES: [StaticStructureTemplate; #data_len] = [
            #(#template_rows),*
        ];

        static TEMPLATE_NAMES: [&str; #data_len] = [
            #( #names ),*
        ];

        #[must_use]
        pub fn get_structure_template(path: &str) -> Option<&'static StaticStructureTemplate> {
            if path.contains(':') {
                TEMPLATE_NAMES
                    .binary_search(&path)
                    .ok()
                    .map(|i| &TEMPLATES[i])
            } else {
                TEMPLATE_NAMES[#mc_start..#mc_end]
                    .binary_search_by_key(&path, |&name| &name["minecraft:".len()..])
                    .ok()
                    .map(|offset| &TEMPLATES[#mc_start + offset])
            }
        }

        #[must_use]
        pub const fn all_template_names() -> &'static [&'static str] {
            &TEMPLATE_NAMES
        }

        #[must_use]
        pub const fn all_embedded_datapack_names() -> &'static [&'static str] {
            &[
                #( #pack_names ),*
            ]
        }
    }
}
