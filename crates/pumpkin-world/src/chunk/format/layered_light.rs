//! Per-Y-slice adaptive compression for 16x16x16 4-bit light sections (2048 bytes raw).
//!
//! Layout: 32-byte header of 16 little-endian `u16` descriptors (`mode << 13 | arg`),
//! followed by compact per-Y payloads:
//! - `0` (`Uniform`): `arg & 0x0F` = uniform nibble value (0 payload bytes)
//! - `1` (`Sparse`): `[bg, count, pos[count], val_nibbles[ceil(count/2)]]` (sorted `pos`, `count <= 15`)
//! - `2` (`Bit1`): `[p0 | (p1 << 4), bits[32]]` (33 bytes)
//! - `3` (`Bit2`): `[p0 | (p1 << 4), p2 | (p3 << 4), bits[64]]` (66 bytes)
//! - `4` (`Raw4`): raw 128-byte nibble slice

pub(super) const HEADER_LEN: usize = 32;
const MAX_BYTES: usize = 1920;
const MODE_UNIFORM: u16 = 0;
const MODE_SPARSE: u16 = 1;
const MODE_BIT1: u16 = 2;
const MODE_BIT2: u16 = 3;
const MODE_RAW4: u16 = 4;

#[allow(clippy::too_many_lines)]
pub(super) fn try_encode(data: &[u8]) -> Option<Box<[u8]>> {
    let mut buf = [0u8; MAX_BYTES];
    let mut len = HEADER_LEN;

    for y in 0..16 {
        let slice = &data[y * 128..(y + 1) * 128];
        let b0 = slice[0];
        let lo0 = b0 & 0x0F;
        if lo0 == (b0 >> 4) && slice.iter().all(|&b| b == b0) {
            let bytes = ((MODE_UNIFORM << 13) | u16::from(lo0)).to_le_bytes();
            buf[y * 2] = bytes[0];
            buf[y * 2 + 1] = bytes[1];
            continue;
        }

        let mut nibs = [0u8; 256];
        let mut counts = [0u16; 16];
        for (i, &b) in slice.iter().enumerate() {
            let lo = b & 0x0F;
            let hi = b >> 4;
            nibs[i * 2] = lo;
            nibs[i * 2 + 1] = hi;
            counts[usize::from(lo)] += 1;
            counts[usize::from(hi)] += 1;
        }

        let mut pal = [0u8; 16];
        let mut distinct = 0usize;
        let mut bg = 0u8;
        let mut max_count = 0u16;
        for (v, &c) in counts.iter().enumerate() {
            if c > 0 {
                pal[distinct] = v as u8;
                distinct += 1;
                if c > max_count {
                    max_count = c;
                    bg = v as u8;
                }
            }
        }

        let overrides = 256 - usize::from(max_count);
        let sparse_size = if overrides <= 15 {
            2 + overrides + overrides.div_ceil(2)
        } else {
            usize::MAX
        };
        let dense_size = match distinct {
            2 => 33,
            3 | 4 => 66,
            _ => 128,
        };
        let chosen_size = sparse_size.min(dense_size);
        if len + chosen_size > MAX_BYTES {
            return None;
        }
        let off = len as u16;
        let desc = if sparse_size <= dense_size {
            buf[len] = bg;
            buf[len + 1] = overrides as u8;
            len += 2;
            let mut vals = [0u8; 16];
            let mut k = 0usize;
            for (pos, &v) in nibs.iter().enumerate() {
                if v != bg {
                    buf[len] = pos as u8;
                    len += 1;
                    vals[k] = v;
                    k += 1;
                }
            }
            let val_bytes = overrides.div_ceil(2);
            for i in 0..val_bytes {
                let lo = vals[i * 2];
                let hi = if i * 2 + 1 < overrides {
                    vals[i * 2 + 1]
                } else {
                    0
                };
                buf[len] = lo | (hi << 4);
                len += 1;
            }
            (MODE_SPARSE << 13) | off
        } else if distinct == 2 {
            let p0 = pal[0];
            let p1 = pal[1];
            buf[len] = p0 | (p1 << 4);
            len += 1;
            for chunk in nibs.as_chunks::<8>().0 {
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
            let mut lut = [0u8; 16];
            for (code, &v) in pal[..distinct].iter().enumerate() {
                lut[usize::from(v)] = code as u8;
            }
            buf[len] = pal[0] | (pal[1] << 4);
            let p3 = if distinct == 4 { pal[3] } else { 0 };
            buf[len + 1] = pal[2] | (p3 << 4);
            len += 2;
            for chunk in nibs.as_chunks::<4>().0 {
                buf[len] = lut[usize::from(chunk[0])]
                    | (lut[usize::from(chunk[1])] << 2)
                    | (lut[usize::from(chunk[2])] << 4)
                    | (lut[usize::from(chunk[3])] << 6);
                len += 1;
            }
            (MODE_BIT2 << 13) | off
        } else {
            buf[len..len + 128].copy_from_slice(slice);
            len += 128;
            (MODE_RAW4 << 13) | off
        };
        let bytes = desc.to_le_bytes();
        buf[y * 2] = bytes[0];
        buf[y * 2 + 1] = bytes[1];
    }

    Some(Box::from(&buf[..len]))
}

#[inline]
pub(super) fn get_nibble(data: &[u8], idx: usize) -> u8 {
    let y = (idx >> 8) & 15;
    let pos = (idx & 0xFF) as u8;
    let desc = u16::from_le_bytes([data[y * 2], data[y * 2 + 1]]);
    let mode = desc >> 13;
    let arg = usize::from(desc & 0x1FFF);
    match mode {
        MODE_UNIFORM => (desc & 0x0F) as u8,
        MODE_SPARSE => {
            let bg = data[arg];
            let count = usize::from(data[arg + 1]);
            let positions = &data[arg + 2..arg + 2 + count];
            for (i, &p) in positions.iter().enumerate() {
                if p >= pos {
                    if p == pos {
                        let val_byte = data[arg + 2 + count + (i >> 1)];
                        return (val_byte >> ((i & 1) << 2)) & 0x0F;
                    }
                    break;
                }
            }
            bg
        }
        MODE_BIT1 => {
            let pal = data[arg];
            let bit = (data[arg + 1 + (usize::from(pos) >> 3)] >> (pos & 7)) & 1;
            (pal >> (bit << 2)) & 0x0F
        }
        MODE_BIT2 => {
            let code = (data[arg + 2 + (usize::from(pos) >> 2)] >> ((pos & 3) << 1)) & 3;
            let pal_byte = data[arg + usize::from(code >> 1)];
            (pal_byte >> ((code & 1) << 2)) & 0x0F
        }
        MODE_RAW4 => {
            let b = data[arg + (usize::from(pos) >> 1)];
            (b >> ((pos & 1) << 2)) & 0x0F
        }
        _ => 0,
    }
}

pub(super) fn decode(data: &[u8], out: &mut [u8; 2048]) {
    for y in 0..16 {
        let desc = u16::from_le_bytes([data[y * 2], data[y * 2 + 1]]);
        let mode = desc >> 13;
        let arg = usize::from(desc & 0x1FFF);
        let dst = &mut out[y * 128..(y + 1) * 128];
        match mode {
            MODE_UNIFORM => {
                let v = (desc & 0x0F) as u8;
                dst.fill((v << 4) | v);
            }
            MODE_SPARSE => {
                let bg = data[arg];
                let count = usize::from(data[arg + 1]);
                dst.fill((bg << 4) | bg);
                let pos_base = arg + 2;
                let val_base = pos_base + count;
                for i in 0..count {
                    let p = usize::from(data[pos_base + i]);
                    let v = (data[val_base + (i >> 1)] >> ((i & 1) << 2)) & 0x0F;
                    let shift = (p & 1) << 2;
                    dst[p >> 1] = (dst[p >> 1] & !(0x0F << shift)) | (v << shift);
                }
            }
            MODE_BIT1 => {
                let pal = data[arg];
                let p0 = pal & 0x0F;
                let p1 = pal >> 4;
                for (b, &bits) in data[arg + 1..arg + 33].iter().enumerate() {
                    for j in 0..4 {
                        let lo = if (bits >> (j * 2)) & 1 != 0 { p1 } else { p0 };
                        let hi = if (bits >> (j * 2 + 1)) & 1 != 0 {
                            p1
                        } else {
                            p0
                        };
                        dst[b * 4 + j] = lo | (hi << 4);
                    }
                }
            }
            MODE_BIT2 => {
                let p01 = data[arg];
                let p23 = data[arg + 1];
                let pal = [p01 & 0x0F, p01 >> 4, p23 & 0x0F, p23 >> 4];
                for (b, &bits) in data[arg + 2..arg + 66].iter().enumerate() {
                    dst[b * 2] =
                        pal[usize::from(bits & 3)] | (pal[usize::from((bits >> 2) & 3)] << 4);
                    dst[b * 2 + 1] = pal[usize::from((bits >> 4) & 3)]
                        | (pal[usize::from((bits >> 6) & 3)] << 4);
                }
            }
            MODE_RAW4 => dst.copy_from_slice(&data[arg..arg + 128]),
            _ => dst.fill(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::LightContainer;

    fn set_nib(buf: &mut [u8; 2048], x: usize, y: usize, z: usize, v: u8) {
        let idx = (y << 8) | (z << 4) | x;
        LightContainer::set_nibble_raw(buf, idx, v);
    }

    #[test]
    fn layered_light_roundtrips_all_five_modes_and_mutations() {
        let mut raw = [0u8; 2048];
        raw[128..256].fill(0xFF);
        raw[256..384].fill(0xFF);
        for i in 0..7 {
            set_nib(&mut raw, i * 2, 2, i, (i as u8 + 1) & 15);
        }
        for z in 0..16 {
            for x in 0..16 {
                set_nib(&mut raw, x, 3, z, if (x + z) & 1 == 0 { 3 } else { 12 });
                set_nib(&mut raw, x, 4, z, [1, 5, 9, 14][(x * 3 + z) & 3]);
                set_nib(&mut raw, x, 5, z, ((x + z * 5) & 15) as u8);
            }
        }

        let mut lc = LightContainer::from_bytes(&raw);
        assert!(matches!(lc, LightContainer::Layered(_)));
        let mut decoded = [0u8; 2048];
        lc.write_nibble_array(&mut decoded);
        assert_eq!(decoded, raw);
        for y in 0..16 {
            for z in 0..16 {
                for x in 0..16 {
                    let expected = LightContainer::get_nibble_raw(&raw, (y << 8) | (z << 4) | x);
                    assert_eq!(lc.get(x, y, z), expected);
                }
            }
        }

        lc.set(0, 1, 0, 15);
        assert!(matches!(lc, LightContainer::Layered(_)));
        lc.set(3, 2, 4, 7);
        assert_eq!(lc.get(3, 2, 4), 7);
        lc.set_column_y_range(5, 6, 1, 5, 11);
        for y in 1..5 {
            assert_eq!(lc.get(5, y, 6), 11);
        }
        lc.compact();
        assert!(matches!(lc, LightContainer::Layered(_)));
        assert_eq!(lc.get(3, 2, 4), 7);
        assert_eq!(lc.get(5, 3, 6), 11);
    }
}
