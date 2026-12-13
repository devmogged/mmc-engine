/* This file is generated. Do not edit manually. */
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
