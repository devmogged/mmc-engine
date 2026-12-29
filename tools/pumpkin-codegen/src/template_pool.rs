use flate2::{Compression, write::GzEncoder};
use proc_macro2::TokenStream;
use quote::quote;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::Path,
};

#[derive(Deserialize, Clone)]
pub struct RawTemplatePool {
    pub fallback: String,
    pub elements: Vec<RawWeightedPoolElement>,
}

#[derive(Deserialize, Clone)]
pub struct RawWeightedPoolElement {
    pub element: RawPoolElement,
    pub weight: u32,
}

#[derive(Deserialize, Clone)]
#[serde(tag = "element_type")]
pub enum RawPoolElement {
    #[serde(rename = "minecraft:empty_pool_element")]
    Empty,
    #[serde(rename = "minecraft:single_pool_element")]
    Single {
        location: String,
        processors: RawProcessorList,
        projection: RawProjection,
    },
    #[serde(rename = "minecraft:legacy_single_pool_element")]
    LegacySingle {
        location: String,
        processors: RawProcessorList,
        projection: RawProjection,
    },
    #[serde(rename = "minecraft:list_pool_element")]
    List {
        elements: Vec<RawPoolElement>,
        projection: RawProjection,
    },
    #[serde(rename = "minecraft:feature_pool_element")]
    Feature {
        feature: String,
        projection: RawProjection,
    },
}

#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum RawProcessorList {
    Named(String),
    Inline { processors: Vec<serde_json::Value> },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawProjection {
    Rigid,
    TerrainMatching,
}

impl RawPoolElement {
    const fn projection(&self) -> RawProjection {
        match self {
            Self::Empty => RawProjection::Rigid,
            Self::Single { projection, .. }
            | Self::LegacySingle { projection, .. }
            | Self::List { projection, .. }
            | Self::Feature { projection, .. } => *projection,
        }
    }
}

struct StringPool {
    strings: Vec<String>,
    index: HashMap<String, u16>,
}

impl StringPool {
    fn new() -> Self {
        Self {
            strings: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn intern(&mut self, s: &str) -> u16 {
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = u16::try_from(self.strings.len()).expect("template_pool string pool overflow");
        self.strings.push(s.to_owned());
        self.index.insert(s.to_owned(), id);
        id
    }
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn encode_element_kind(buf: &mut Vec<u8>, pool: &mut StringPool, element: &RawPoolElement) {
    match element {
        RawPoolElement::Empty => {
            buf.push(0);
        }
        RawPoolElement::Single {
            location,
            processors,
            projection: _,
        } => {
            buf.push(1);
            push_u16(buf, pool.intern(location));
            let proc_str = match processors {
                RawProcessorList::Named(s) => s.as_str(),
                RawProcessorList::Inline { .. } => "",
            };
            push_u16(buf, pool.intern(proc_str));
            buf.push(0);
        }
        RawPoolElement::LegacySingle {
            location,
            processors,
            projection: _,
        } => {
            buf.push(1);
            push_u16(buf, pool.intern(location));
            let proc_str = match processors {
                RawProcessorList::Named(s) => s.as_str(),
                RawProcessorList::Inline { .. } => "",
            };
            push_u16(buf, pool.intern(proc_str));
            buf.push(1);
        }
        RawPoolElement::List {
            elements,
            projection: _,
        } => {
            buf.push(2);
            let len = u16::try_from(elements.len()).expect("pool list too long");
            push_u16(buf, len);
            for child in elements {
                encode_element_kind(buf, pool, child);
            }
        }
        RawPoolElement::Feature {
            feature,
            projection: _,
        } => {
            buf.push(3);
            push_u16(buf, pool.intern(feature));
        }
    }
}

#[expect(clippy::too_many_lines)]
pub fn build() -> TokenStream {
    let pool_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/datapack/data/minecraft/worldgen/template_pool");
    let mut pools: BTreeMap<String, RawTemplatePool> = BTreeMap::new();

    fn visit_dir(dir: &Path, base: &Path, pools: &mut BTreeMap<String, RawTemplatePool>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("Failed to read template_pool directory")
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                visit_dir(&path, base, pools);
            } else if path.extension().is_some_and(|ext| ext == "json") {
                let rel = path.strip_prefix(base).unwrap();
                // Pool ids always use `/`, whatever the host path separator is.
                let stem = rel
                    .with_extension("")
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                let content = fs::read_to_string(&path).expect("Failed to read template pool JSON");
                let pool: RawTemplatePool =
                    serde_json::from_str(&content).expect("Failed to parse template pool JSON");
                pools.insert(stem, pool);
            }
        }
    }

    visit_dir(&pool_dir, &pool_dir, &mut pools);

    let mut str_pool = StringPool::new();
    let mut pools_buf = Vec::new();
    for (name, pool) in &pools {
        let id_str = format!("minecraft:{name}");
        push_u16(&mut pools_buf, str_pool.intern(&id_str));
        push_u16(&mut pools_buf, str_pool.intern(&pool.fallback));
        let elem_len = u16::try_from(pool.elements.len()).expect("too many pool elements");
        push_u16(&mut pools_buf, elem_len);
        for weighted in &pool.elements {
            push_u32(&mut pools_buf, weighted.weight);
            pools_buf.push(match weighted.element.projection() {
                RawProjection::Rigid => 0,
                RawProjection::TerrainMatching => 1,
            });
            encode_element_kind(&mut pools_buf, &mut str_pool, &weighted.element);
        }
    }

    let mut raw = Vec::new();
    push_u32(
        &mut raw,
        u32::try_from(str_pool.strings.len()).expect("string count overflow"),
    );
    let total_str_bytes: usize = str_pool.strings.iter().map(String::len).sum();
    push_u32(
        &mut raw,
        u32::try_from(total_str_bytes).expect("string blob overflow"),
    );
    for s in &str_pool.strings {
        push_u16(&mut raw, u16::try_from(s.len()).expect("string too long"));
    }
    for s in &str_pool.strings {
        raw.extend_from_slice(s.as_bytes());
    }
    push_u32(
        &mut raw,
        u32::try_from(pools.len()).expect("pool count overflow"),
    );
    raw.extend_from_slice(&pools_buf);

    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&raw).expect("gzip template_pools failed");
    let compressed = encoder.finish().expect("gzip template_pools finish failed");

    let archive_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/pumpkin-data/src/generated/template_pools.bin.gz");
    fs::write(&archive_path, &compressed).unwrap_or_else(|e| {
        panic!("failed to write {}: {e}", archive_path.display());
    });

    quote!(
        use std::io::Read;
        use std::sync::LazyLock;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum TemplatePoolProjection {
            Rigid,
            TerrainMatching,
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum StaticPoolElementKind {
            Empty,
            Single {
                location: &'static str,
                processors: &'static str,
                legacy: bool,
            },
            List(&'static [StaticPoolElementKind]),
            Feature(&'static str),
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct StaticPoolElement {
            pub weight: u32,
            pub projection: TemplatePoolProjection,
            pub kind: StaticPoolElementKind,
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct StaticTemplatePool {
            pub id: &'static str,
            pub fallback: &'static str,
            pub elements: &'static [StaticPoolElement],
        }

        static TEMPLATE_POOLS_BIN_GZ: &[u8] = include_bytes!("template_pools.bin.gz");

        struct DecodedTemplatePools {
            pools: &'static [StaticTemplatePool],
            all_names: &'static [&'static str],
        }

        struct PoolCursor<'a> {
            buf: &'a [u8],
            pos: usize,
        }

        impl<'a> PoolCursor<'a> {
            const fn new(buf: &'a [u8]) -> Self {
                Self { buf, pos: 0 }
            }

            fn read_u8(&mut self) -> u8 {
                let v = self.buf[self.pos];
                self.pos += 1;
                v
            }

            fn read_u16(&mut self) -> u16 {
                let v = u16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
                self.pos += 2;
                v
            }

            fn read_u32(&mut self) -> u32 {
                let v = u32::from_le_bytes([
                    self.buf[self.pos],
                    self.buf[self.pos + 1],
                    self.buf[self.pos + 2],
                    self.buf[self.pos + 3],
                ]);
                self.pos += 4;
                v
            }

            fn read_bytes(&mut self, len: usize) -> &'a [u8] {
                let out = &self.buf[self.pos..self.pos + len];
                self.pos += len;
                out
            }

            fn read_str(&mut self, strings: &[&'static str]) -> &'static str {
                strings[usize::from(self.read_u16())]
            }

            fn read_kind(&mut self, strings: &[&'static str]) -> StaticPoolElementKind {
                match self.read_u8() {
                    0 => StaticPoolElementKind::Empty,
                    1 => {
                        let location = self.read_str(strings);
                        let processors = self.read_str(strings);
                        let legacy = self.read_u8() != 0;
                        StaticPoolElementKind::Single {
                            location,
                            processors,
                            legacy,
                        }
                    }
                    2 => {
                        let len = usize::from(self.read_u16());
                        let mut children = Vec::with_capacity(len);
                        for _ in 0..len {
                            children.push(self.read_kind(strings));
                        }
                        StaticPoolElementKind::List(Box::leak(children.into_boxed_slice()))
                    }
                    _ => StaticPoolElementKind::Feature(self.read_str(strings)),
                }
            }
        }

        static DECODED_TEMPLATE_POOLS: LazyLock<DecodedTemplatePools> = LazyLock::new(|| {
            let mut decoder = flate2::read::GzDecoder::new(TEMPLATE_POOLS_BIN_GZ);
            let mut raw = Vec::new();
            decoder
                .read_to_end(&mut raw)
                .expect("corrupt embedded template_pools.bin.gz");

            let mut cur = PoolCursor::new(&raw);
            let str_count = cur.read_u32() as usize;
            let blob_len = cur.read_u32() as usize;
            let mut str_lens = Vec::with_capacity(str_count);
            for _ in 0..str_count {
                str_lens.push(usize::from(cur.read_u16()));
            }
            let blob_str = std::str::from_utf8(cur.read_bytes(blob_len))
                .expect("invalid UTF-8 in template_pools.bin.gz");
            let leaked_blob: &'static str = Box::leak(blob_str.to_owned().into_boxed_str());
            let mut strings = Vec::with_capacity(str_count);
            let mut offset = 0usize;
            for len in str_lens {
                strings.push(&leaked_blob[offset..offset + len]);
                offset += len;
            }

            let pool_count = cur.read_u32() as usize;
            let mut pools = Vec::with_capacity(pool_count);
            let mut all_names = Vec::with_capacity(pool_count);
            for _ in 0..pool_count {
                let id = cur.read_str(&strings);
                let fallback = cur.read_str(&strings);
                let elem_len = usize::from(cur.read_u16());
                let mut elements = Vec::with_capacity(elem_len);
                for _ in 0..elem_len {
                    let weight = cur.read_u32();
                    let projection = match cur.read_u8() {
                        0 => TemplatePoolProjection::Rigid,
                        _ => TemplatePoolProjection::TerrainMatching,
                    };
                    let kind = cur.read_kind(&strings);
                    elements.push(StaticPoolElement {
                        weight,
                        projection,
                        kind,
                    });
                }
                all_names.push(id);
                pools.push(StaticTemplatePool {
                    id,
                    fallback,
                    elements: Box::leak(elements.into_boxed_slice()),
                });
            }

            DecodedTemplatePools {
                pools: Box::leak(pools.into_boxed_slice()),
                all_names: Box::leak(all_names.into_boxed_slice()),
            }
        });

        impl StaticTemplatePool {
            #[must_use]
            pub fn get(name: &str) -> Option<&'static Self> {
                let stripped = name.strip_prefix("minecraft:").unwrap_or(name);
                let pools = DECODED_TEMPLATE_POOLS.pools;
                pools
                    .binary_search_by_key(&stripped, |pool| {
                        pool.id.strip_prefix("minecraft:").unwrap_or(pool.id)
                    })
                    .ok()
                    .map(|idx| &pools[idx])
            }

            #[must_use]
            pub fn all_names() -> &'static [&'static str] {
                DECODED_TEMPLATE_POOLS.all_names
            }
        }

        #[must_use]
        pub fn get_template_pool(name: &str) -> Option<&'static StaticTemplatePool> {
            StaticTemplatePool::get(name)
        }
    )
}
