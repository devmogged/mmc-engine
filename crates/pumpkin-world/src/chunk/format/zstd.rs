use std::sync::Mutex;

use zrip::{CompressContext, CompressError};

/// Level 1 compresses chunk data like C zstd `-1`. Negative levels are no
/// faster on chunk data and compress worse.
const LEVEL: i32 = 1;

/// Highest level supported by `zrip` (`-7..=4`), used for Pump v3 columnar metadata bundles
/// (~20-100 KiB blobs where level 4 stays sub-millisecond on Rayon while cutting metadata size).
pub const PUMP_V3_ZSTD_LEVEL: i32 = 4;

/// Cap pooled level-1 zstd contexts so save bursts don't pin dozens of hash tables indefinitely.
const MAX_POOLED_COMPRESSORS: usize = 2;

static COMPRESSOR_POOL: Mutex<Vec<CompressContext>> = Mutex::new(Vec::new());

fn compress_with_pool(
    pool: &Mutex<Vec<CompressContext>>,
    max_pooled: usize,
    level: i32,
    input: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), CompressError> {
    let pooled = pool
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop();
    let mut ctx = if let Some(ctx) = pooled {
        ctx
    } else {
        let mut ctx = CompressContext::new(level)?;
        // Both formats hash their data already, and ruzstd wrote no
        // frame checksum either.
        ctx.set_content_checksum(false);
        ctx
    };
    let result = ctx.compress(input).map(|frame| {
        out.reserve_exact(frame.len());
        out.extend_from_slice(&frame);
    });
    let mut guard = pool
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() < max_pooled {
        guard.push(ctx);
    }
    result
}

/// Appends one level-1 zstd frame holding `input` to `out`.
pub fn compress_append(input: &[u8], out: &mut Vec<u8>) -> Result<(), CompressError> {
    compress_with_pool(&COMPRESSOR_POOL, MAX_POOLED_COMPRESSORS, LEVEL, input, out)
}

/// Appends one compact `DFast` zstd frame holding `input` to `out` for Pump v3 columnar bundles.
///
/// Uses level-4 `DFast` with dense probing (`search_strength = 16`, `step_incr = 65536`) so the
/// matcher never skips bytes within a block, and drops its temporary hash tables immediately after
/// encoding so multi-megabyte tables are never pinned in RSS.
pub fn compress_append_compact(input: &[u8], out: &mut Vec<u8>) -> Result<(), CompressError> {
    let mut params = zrip::encode::strategy::level_params(PUMP_V3_ZSTD_LEVEL)
        .ok_or(CompressError::InvalidLevel(PUMP_V3_ZSTD_LEVEL))?;
    params.search_strength = 16;
    let frame = zrip::compress_with_params(input, &params)?;
    out.reserve_exact(frame.len());
    out.extend_from_slice(&frame);
    Ok(())
}

/// Releases pooled zstd compression contexts when chunk I/O and generation are idle.
pub fn clear_compressor_pool() {
    let mut pool = COMPRESSOR_POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pool.clear();
    pool.shrink_to_fit();
}
