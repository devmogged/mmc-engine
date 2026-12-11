use std::sync::Mutex;

use zrip::{CompressContext, CompressError};

/// Level 1 compresses chunk data like C zstd `-1`. Negative levels are no
/// faster on chunk data and compress worse.
const LEVEL: i32 = 1;

/// Cap pooled zstd contexts so global Rayon workers don't pin dozens of multi-megabyte
/// hash tables indefinitely after a save burst.
const MAX_POOLED_COMPRESSORS: usize = 2;

static COMPRESSOR_POOL: Mutex<Vec<CompressContext>> = Mutex::new(Vec::new());

/// Appends one zstd frame holding `input` to `out`.
pub fn compress_append(input: &[u8], out: &mut Vec<u8>) -> Result<(), CompressError> {
    let pooled = COMPRESSOR_POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop();
    let mut ctx = if let Some(ctx) = pooled {
        ctx
    } else {
        let mut ctx = CompressContext::new(LEVEL)?;
        // Both formats hash their data already, and ruzstd wrote no
        // frame checksum either.
        ctx.set_content_checksum(false);
        ctx
    };
    let result = ctx.compress(input).map(|frame| {
        out.reserve_exact(frame.len());
        out.extend_from_slice(&frame);
    });
    let mut pool = COMPRESSOR_POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pool.len() < MAX_POOLED_COMPRESSORS {
        pool.push(ctx);
    }
    result
}

/// Releases pooled zstd compression contexts when chunk I/O and generation are idle.
pub(crate) fn clear_compressor_pool() {
    let mut pool = COMPRESSOR_POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pool.clear();
    pool.shrink_to_fit();
}
