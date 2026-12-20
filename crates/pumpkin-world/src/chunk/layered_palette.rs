//! Per-Y-slice adaptive compression for 16x16x16 `u8` palette index cubes (4096 bytes raw,
//! stored in YZX order: `idx = (y << 8) | (z << 4) | x`).
//!
//! Layout: 32-byte header of 16 little-endian `u16` descriptors (`mode << 13 | arg`),
//! followed by per-Y payloads:
//! - `0` (`Uniform`): `arg & 0xFF` = uniform `u8` index (0 payload bytes)
//! - `1` (`Sparse`): `[bg, count, sorted_pos[count], vals[count]]` (`count <= 15`, `2 + 2*count` B)
//! - `2` (`Bit1`): `[p0, p1, bits[32]]` (34 B)
//! - `3` (`Bit2`): `[p0..p3, bits[64]]` (68 B)
//! - `4` (`Bit3`): `[p0..p7, packed_24bit[96]]` (104 B)
//! - `5` (`Bit4`): `[p0..p15, nibbles[128]]` (144 B)
//! - `6` (`Raw8`): raw 256-byte slice (256 B)

const HEADER_LEN: usize = 32;
const MAX_STACK_BYTES: usize = 3840;
const MODE_UNIFORM: u16 = 0;
const MODE_SPARSE: u16 = 1;
const MODE_BIT1: u16 = 2;
const MODE_BIT2: u16 = 3;
const MODE_BIT3: u16 = 4;
const MODE_BIT4: u16 = 5;
const MODE_RAW8: u16 = 6;

#[must_use]
pub const fn max_bytes_for_palette_len(palette_len: usize) -> usize {
    if palette_len <= 2 {
        480
    } else if palette_len <= 4 {
        960
    } else if palette_len <= 16 {
        1920
    } else {
        3840
    }
}

#[allow(clippy::too_many_lines)]
#[must_use]
pub fn try_encode(flat_yzx: &[u8; 4096], max_bytes: usize) -> Option<Box<[u8]>> {
    let limit = max_bytes.min(MAX_STACK_BYTES);
    if limit <= HEADER_LEN {
        return None;
    }
    let mut buf = [0u8; MAX_STACK_BYTES];
    let mut len = HEADER_LEN;
    let mut lut = [0xFFu8; 256];

    for y in 0..16 {
        let slice = &flat_yzx[y * 256..(y + 1) * 256];
        let first = slice[0];
        if slice.iter().all(|&v| v == first) {
            let bytes = ((MODE_UNIFORM << 13) | u16::from(first)).to_le_bytes();
            buf[y * 2] = bytes[0];
            buf[y * 2 + 1] = bytes[1];
            continue;
        }

        let mut pal = [0u8; 16];
        let mut counts = [0u16; 16];
        let mut distinct = 0usize;
        let mut overflow = false;

        for &v in slice {
            let slot = lut[usize::from(v)];
            if slot != 0xFF {
                counts[usize::from(slot)] += 1;
            } else if distinct < 16 {
                lut[usize::from(v)] = distinct as u8;
                pal[distinct] = v;
                counts[distinct] = 1;
                distinct += 1;
            } else {
                overflow = true;
                break;
            }
        }

        let desc = if overflow {
            if len + 256 > limit {
                for &v in &pal[..distinct] {
                    lut[usize::from(v)] = 0xFF;
                }
                return None;
            }
            let off = len as u16;
            buf[len..len + 256].copy_from_slice(slice);
            len += 256;
            (MODE_RAW8 << 13) | off
        } else {
            let mut bg_slot = 0usize;
            for s in 1..distinct {
                if counts[s] > counts[bg_slot] {
                    bg_slot = s;
                }
            }
            let bg = pal[bg_slot];
            let overrides = 256 - usize::from(counts[bg_slot]);
            let sparse_size = if overrides <= 15 {
                2 + 2 * overrides
            } else {
                usize::MAX
            };
            let dense_size = match distinct {
                2 => 34,
                3 | 4 => 68,
                5..=8 => 104,
                _ => 144,
            };
            let chosen = sparse_size.min(dense_size);
            if len + chosen > limit {
                for &v in &pal[..distinct] {
                    lut[usize::from(v)] = 0xFF;
                }
                return None;
            }
            let off = len as u16;
            if sparse_size <= dense_size {
                buf[len] = bg;
                buf[len + 1] = overrides as u8;
                len += 2;
                let mut vals = [0u8; 16];
                let mut k = 0usize;
                for (pos, &v) in slice.iter().enumerate() {
                    if v != bg {
                        buf[len] = pos as u8;
                        len += 1;
                        vals[k] = v;
                        k += 1;
                    }
                }
                buf[len..len + overrides].copy_from_slice(&vals[..overrides]);
                len += overrides;
                (MODE_SPARSE << 13) | off
            } else if distinct == 2 {
                let p1 = pal[1];
                buf[len] = pal[0];
                buf[len + 1] = p1;
                len += 2;
                for chunk in slice.as_chunks::<8>().0 {
                    let mut bits = 0u8;
                    for (bit, &v) in chunk.iter().enumerate() {
                        if v == p1 {
                            bits |= 1 << bit;
                        }
                    }
                    buf[len] = bits;
                    len += 1;
                }
                (MODE_BIT1 << 13) | off
            } else if distinct <= 4 {
                buf[len..len + 4].copy_from_slice(&pal[..4]);
                len += 4;
                for chunk in slice.as_chunks::<4>().0 {
                    buf[len] = lut[usize::from(chunk[0])]
                        | (lut[usize::from(chunk[1])] << 2)
                        | (lut[usize::from(chunk[2])] << 4)
                        | (lut[usize::from(chunk[3])] << 6);
                    len += 1;
                }
                (MODE_BIT2 << 13) | off
            } else if distinct <= 8 {
                buf[len..len + 8].copy_from_slice(&pal[..8]);
                len += 8;
                for chunk in slice.as_chunks::<8>().0 {
                    let w: u32 = u32::from(lut[usize::from(chunk[0])])
                        | (u32::from(lut[usize::from(chunk[1])]) << 3)
                        | (u32::from(lut[usize::from(chunk[2])]) << 6)
                        | (u32::from(lut[usize::from(chunk[3])]) << 9)
                        | (u32::from(lut[usize::from(chunk[4])]) << 12)
                        | (u32::from(lut[usize::from(chunk[5])]) << 15)
                        | (u32::from(lut[usize::from(chunk[6])]) << 18)
                        | (u32::from(lut[usize::from(chunk[7])]) << 21);
                    buf[len] = w as u8;
                    buf[len + 1] = (w >> 8) as u8;
                    buf[len + 2] = (w >> 16) as u8;
                    len += 3;
                }
                (MODE_BIT3 << 13) | off
            } else {
                buf[len..len + 16].copy_from_slice(&pal[..16]);
                len += 16;
                for pair in slice.as_chunks::<2>().0 {
                    buf[len] = lut[usize::from(pair[0])] | (lut[usize::from(pair[1])] << 4);
                    len += 1;
                }
                (MODE_BIT4 << 13) | off
            }
        };

        for &v in &pal[..distinct] {
            lut[usize::from(v)] = 0xFF;
        }
        let bytes = desc.to_le_bytes();
        buf[y * 2] = bytes[0];
        buf[y * 2 + 1] = bytes[1];
    }

    Some(Box::from(&buf[..len]))
}

#[inline]
#[must_use]
pub fn get(data: &[u8], flat_yzx_idx: usize) -> u8 {
    let y = (flat_yzx_idx >> 8) & 15;
    let pos = (flat_yzx_idx & 0xFF) as u8;
    let desc = u16::from_le_bytes([data[y * 2], data[y * 2 + 1]]);
    let mode = desc >> 13;
    let arg = usize::from(desc & 0x1FFF);
    match mode {
        MODE_UNIFORM => (desc & 0xFF) as u8,
        MODE_SPARSE => {
            let bg = data[arg];
            let count = usize::from(data[arg + 1]);
            let positions = &data[arg + 2..arg + 2 + count];
            if count > 8 {
                if let Ok(i) = positions.binary_search(&pos) {
                    return data[arg + 2 + count + i];
                }
                return bg;
            }
            for (i, &p) in positions.iter().enumerate() {
                if p >= pos {
                    if p == pos {
                        return data[arg + 2 + count + i];
                    }
                    break;
                }
            }
            bg
        }
        MODE_BIT1 => {
            let bit = (data[arg + 2 + (usize::from(pos) >> 3)] >> (pos & 7)) & 1;
            data[arg + usize::from(bit)]
        }
        MODE_BIT2 => {
            let code = (data[arg + 4 + (usize::from(pos) >> 2)] >> ((pos & 3) << 1)) & 3;
            data[arg + usize::from(code)]
        }
        MODE_BIT3 => {
            let group = usize::from(pos) >> 3;
            let lane = usize::from(pos) & 7;
            let base = arg + 8 + group * 3;
            let w = u32::from(data[base])
                | (u32::from(data[base + 1]) << 8)
                | (u32::from(data[base + 2]) << 16);
            let code = ((w >> (lane * 3)) & 7) as usize;
            data[arg + code]
        }
        MODE_BIT4 => {
            let b = data[arg + 16 + (usize::from(pos) >> 1)];
            let code = usize::from((b >> ((pos & 1) << 2)) & 0x0F);
            data[arg + code]
        }
        MODE_RAW8 => data[arg + usize::from(pos)],
        _ => 0,
    }
}

pub fn decode_slice(data: &[u8], y: usize, dst: &mut [u8; 256]) {
    let desc = u16::from_le_bytes([data[y * 2], data[y * 2 + 1]]);
    let mode = desc >> 13;
    let arg = usize::from(desc & 0x1FFF);
    match mode {
        MODE_UNIFORM => dst.fill((desc & 0xFF) as u8),
        MODE_SPARSE => {
            let bg = data[arg];
            let count = usize::from(data[arg + 1]);
            dst.fill(bg);
            let pos_base = arg + 2;
            let val_base = pos_base + count;
            for i in 0..count {
                dst[usize::from(data[pos_base + i])] = data[val_base + i];
            }
        }
        MODE_BIT1 => {
            let p0 = data[arg];
            let p1 = data[arg + 1];
            for (b, &bits) in data[arg + 2..arg + 34].iter().enumerate() {
                for bit in 0..8 {
                    dst[b * 8 + bit] = if (bits >> bit) & 1 != 0 { p1 } else { p0 };
                }
            }
        }
        MODE_BIT2 => {
            let pal = &data[arg..arg + 4];
            for (b, &bits) in data[arg + 4..arg + 68].iter().enumerate() {
                dst[b * 4] = pal[usize::from(bits & 3)];
                dst[b * 4 + 1] = pal[usize::from((bits >> 2) & 3)];
                dst[b * 4 + 2] = pal[usize::from((bits >> 4) & 3)];
                dst[b * 4 + 3] = pal[usize::from((bits >> 6) & 3)];
            }
        }
        MODE_BIT3 => {
            let pal = &data[arg..arg + 8];
            let payload = &data[arg + 8..arg + 104];
            for g in 0..32 {
                let w = u32::from(payload[g * 3])
                    | (u32::from(payload[g * 3 + 1]) << 8)
                    | (u32::from(payload[g * 3 + 2]) << 16);
                for lane in 0..8 {
                    dst[g * 8 + lane] = pal[((w >> (lane * 3)) & 7) as usize];
                }
            }
        }
        MODE_BIT4 => {
            let pal = &data[arg..arg + 16];
            for (b, &byte) in data[arg + 16..arg + 144].iter().enumerate() {
                dst[b * 2] = pal[usize::from(byte & 0x0F)];
                dst[b * 2 + 1] = pal[usize::from(byte >> 4)];
            }
        }
        MODE_RAW8 => dst.copy_from_slice(&data[arg..arg + 256]),
        _ => dst.fill(0),
    }
}

pub fn decode(data: &[u8], out: &mut [u8; 4096]) {
    for (y, dst) in out.as_chunks_mut::<256>().0.iter_mut().enumerate() {
        decode_slice(data, y, dst);
    }
}

pub fn for_each_matching(
    data: &[u8],
    matches_idx: &[bool],
    mut on_match: impl FnMut(usize, usize, usize, u8),
) {
    let mut slice_buf = [0u8; 256];
    for y in 0..16 {
        let desc = u16::from_le_bytes([data[y * 2], data[y * 2 + 1]]);
        let mode = desc >> 13;
        if mode == MODE_UNIFORM {
            let idx = (desc & 0xFF) as u8;
            if matches_idx.get(usize::from(idx)).copied().unwrap_or(false) {
                for z in 0..16 {
                    for x in 0..16 {
                        on_match(x, y, z, idx);
                    }
                }
            }
            continue;
        }
        decode_slice(data, y, &mut slice_buf);
        for (pos, &idx) in slice_buf.iter().enumerate() {
            if matches_idx.get(usize::from(idx)).copied().unwrap_or(false) {
                on_match(pos & 15, y, pos >> 4, idx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layered_palette_roundtrips_all_seven_modes() {
        let mut flat = [0u8; 4096];
        flat[256..512].fill(3);
        flat[512..768].fill(1);
        for i in 0..9 {
            flat[512 + i * 17] = (i as u8) + 2;
        }
        for p in 0..256 {
            flat[768 + p] = if (p + (p >> 4)) & 1 == 0 { 2 } else { 7 };
            flat[1024 + p] = [1, 4, 8, 12][p & 3];
            flat[1280 + p] = [0, 2, 5, 9, 11, 13, 15, 19][p & 7];
            flat[1536 + p] = (p & 15) as u8;
            flat[1792 + p] = (p % 23) as u8;
        }

        let encoded = try_encode(&flat, max_bytes_for_palette_len(24))
            .expect("mixed 7-mode section must compress under budget");
        assert!(encoded.len() < 1024);

        let mut decoded = [0u8; 4096];
        decode(&encoded, &mut decoded);
        assert_eq!(decoded, flat);
        for (i, &expected) in flat.iter().enumerate() {
            assert_eq!(get(&encoded, i), expected);
        }
    }
}
