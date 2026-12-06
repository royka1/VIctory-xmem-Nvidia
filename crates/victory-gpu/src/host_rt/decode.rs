//! The console's two geometry formats the host cannot build from as they
//! are, decoded on the CPU into formats it can: packed 16-bit indices
//! (format 53) into R16_UINT, and quantised positions (format 16) into
//! R32G32B32_FLOAT. After larp's description of what the console's builder
//! reads (`rt.rs` `DECODE` and `POSITIONS`, `bvh.rs` `packed_indices`;
//! GPL-3, the same executable); the code is ours. Every read is bounded
//! by the bytes given: a buffer that names bytes past its end is refused.
//!
//! **Packed indices.** A 12-byte header: dword 0 bits 16:0 count the
//! 16-byte block records after it, dword 1 counts the triangle dwords
//! after those. Then come the 16-bit indices. A triangle's dword holds its
//! corners in bits 6:0, 13:7 and 20:14, and its block in bits 31:21. A
//! block's base, in indices, is its record's dword 0 bit 14 << 16 | dword 1
//! bits 15:0. A corner's index is the 16-bit value at base + corner. A
//! triangle past the triangle dwords is 0 0 0. With `swap`, corners 0 and 2
//! change places.
//!
//! **Quantised positions.** [`HEADER`] bytes before the vertex buffer: the
//! offset (three floats), a mode dword, then the scale (three floats). A
//! vertex is two dwords d0, d1 at the stride's step: a = d0 bits 31:8,
//! b = d1 bits 15:0 << 8 | d0 bits 7:0, c = d1 bits 31:16, as unsigned
//! integers, and p = (a, b, c) * scale + offset per component. The mode
//! orders p's components as x, y, z: 0 (p2, p1, p0), 1 (p1, p2, p0),
//! anything else (p0, p1, p2).

/// The bytes of a quantised vertex buffer's header, before it.
pub(crate) const HEADER: u64 = 32;

/// Block records read at most to find a packed index buffer's end.
const MOST_RECORDS: u64 = 4096;

fn word(bytes: &[u8], at: u64) -> Option<u32> {
    let at = usize::try_from(at).ok()?;
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn half(bytes: &[u8], at: u64) -> Option<u16> {
    let at = usize::try_from(at).ok()?;
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// The bytes of a packed index buffer, from its first 12 bytes and its
/// block records (`records`: as many of them as were read, up to
/// [`MOST_RECORDS`]; past that, any base is taken as possible). `None` for
/// a header that counts more than [`MOST_RECORDS`] records with fewer
/// given.
pub(crate) fn packed_len(head: [u32; 3], records: &[u8]) -> Option<u64> {
    let blocks = u64::from(head[0] & 0x1_FFFF);
    let triangles = 12 + 16 * blocks;
    let indices = triangles + 4 * u64::from(head[1]);
    let furthest = if blocks > MOST_RECORDS {
        0x1_FFFF
    } else {
        if (records.len() as u64) < 16 * blocks {
            return None;
        }
        (0..blocks)
            .map(|b| {
                let x = word(records, 16 * b).unwrap_or(0);
                let y = word(records, 16 * b + 4).unwrap_or(0);
                u64::from(((x << 2) & 0x1_0000) | (y & 0xFFFF))
            })
            .max()
            .unwrap_or(0)
    };
    // A corner reaches 127 indices past its block's base.
    Some(indices + 2 * (furthest + 127) + 2)
}

/// The indices of `triangles` triangles of a packed index buffer (its
/// bytes from its header on), three a triangle; `None` where a triangle
/// names bytes past the end.
pub(crate) fn unpack(src: &[u8], triangles: u32, swap: bool) -> Option<Vec<u16>> {
    let blocks = u64::from(word(src, 0)? & 0x1_FFFF);
    let words = u64::from(word(src, 4)?);
    let first = 12 + 16 * blocks;
    let at = first + 4 * words;
    let mut out = Vec::with_capacity(3 * triangles as usize);
    for t in 0..u64::from(triangles) {
        if t >= words {
            out.extend([0, 0, 0]);
            continue;
        }
        let tri = word(src, first + 4 * t)?;
        let record = 12 + 16 * u64::from(tri >> 21);
        let (x, y) = (word(src, record)?, word(src, record + 4)?);
        let base = u64::from(((x >> 14) & 1) << 16 | (y & 0xFFFF));
        let mut c = [tri & 0x7F, (tri >> 7) & 0x7F, (tri >> 14) & 0x7F];
        if swap {
            c.swap(0, 2);
        }
        for corner in c {
            out.push(half(src, at + 2 * (base + u64::from(corner)))?);
        }
    }
    Some(out)
}

/// The header's offset, mode and scale.
fn header(src: &[u8]) -> Option<([f32; 3], u32, [f32; 3])> {
    let f = |at: u64| word(src, at).map(f32::from_bits);
    Some((
        [f(0)?, f(4)?, f(8)?],
        word(src, 12)?,
        [f(16)?, f(20)?, f(24)?],
    ))
}

fn ordered(p: [f32; 3], mode: u32) -> [f32; 3] {
    match mode {
        0 => [p[2], p[1], p[0]],
        1 => [p[1], p[2], p[0]],
        _ => p,
    }
}

/// The positions of `vertices` quantised vertices (`src`: the header, then
/// the vertex buffer), three floats a vertex.
pub(crate) fn unquantise(src: &[u8], vertices: u32, stride: u64) -> Option<Vec<f32>> {
    let (offset, mode, scale) = header(src)?;
    let mut out = Vec::with_capacity(3 * vertices as usize);
    for v in 0..u64::from(vertices) {
        let at = HEADER + stride * v;
        let (d0, d1) = (word(src, at)?, word(src, at + 4)?);
        let q = [d0 >> 8, ((d1 & 0xFFFF) << 8) | (d0 & 0xFF), d1 >> 16];
        let p: [f32; 3] = std::array::from_fn(|i| q[i] as f32 * scale[i] + offset[i]);
        out.extend(ordered(p, mode));
    }
    Some(out)
}

/// The box the header lets positions take: (least, most) of x, y, z.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn header_box(src: &[u8]) -> Option<([f32; 3], [f32; 3])> {
    let (offset, mode, scale) = header(src)?;
    let most = [
        ((1u32 << 24) - 1) as f32,
        ((1u32 << 24) - 1) as f32,
        65535.0,
    ];
    let ends = [
        offset,
        std::array::from_fn(|i| most[i] * scale[i] + offset[i]),
    ];
    let low: [f32; 3] = std::array::from_fn(|i| ends[0][i].min(ends[1][i]));
    let high: [f32; 3] = std::array::from_fn(|i| ends[0][i].max(ends[1][i]));
    Some((ordered(low, mode), ordered(high, mode)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packed buffer of two blocks: block 0 at base 0, block 1 at base
    /// 0x1_0002 (bit 14 of its record's dword 0, 2 in its dword 1); three
    /// triangles.
    fn packed() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(2u32.to_le_bytes());
        b.extend(3u32.to_le_bytes());
        b.extend(0u32.to_le_bytes());
        b.extend([0u8; 16]);
        let mut rec = [0u8; 16];
        rec[0..4].copy_from_slice(&(1u32 << 14).to_le_bytes());
        rec[4..8].copy_from_slice(&2u32.to_le_bytes());
        b.extend(rec);
        let tri = |c: [u32; 3], block: u32| c[0] | c[1] << 7 | c[2] << 14 | block << 21;
        for t in [tri([0, 1, 2], 0), tri([2, 1, 3], 0), tri([0, 1, 2], 1)] {
            b.extend(t.to_le_bytes());
        }
        let mut values = vec![0u16; 0x1_0002 + 3];
        values[..4].copy_from_slice(&[10, 11, 12, 13]);
        values[0x1_0002..].copy_from_slice(&[20, 21, 22]);
        for v in values {
            b.extend(v.to_le_bytes());
        }
        b
    }

    #[test]
    fn packed_indices_unpack_by_block_and_corner() {
        let b = packed();
        assert_eq!(
            unpack(&b, 3, false).unwrap(),
            vec![10, 11, 12, 12, 11, 13, 20, 21, 22]
        );
        assert_eq!(
            unpack(&b, 3, true).unwrap(),
            vec![12, 11, 10, 13, 11, 12, 22, 21, 20]
        );
        assert_eq!(unpack(&b, 4, false).unwrap()[9..], [0, 0, 0]);
        assert!(unpack(&b[..b.len() - 2], 3, false).is_none());
    }

    #[test]
    fn a_packed_buffers_end_comes_from_its_records() {
        let b = packed();
        let head = [2, 3, 0];
        let len = packed_len(head, &b[12..12 + 32]).unwrap();
        assert!(len >= b.len() as u64);
        assert_eq!(len, 12 + 32 + 12 + 2 * (0x1_0002 + 127) + 2);
        assert_eq!(packed_len(head, &b[12..20]), None);
        assert_eq!(
            packed_len([5000, 0, 0], &[]),
            Some(12 + 16 * 5000 + 2 * (0x1_FFFF + 127) + 2)
        );
    }

    #[test]
    fn quantised_positions_scale_offset_and_order() {
        let mut b = Vec::new();
        for f in [1.0f32, 2.0, 3.0] {
            b.extend(f.to_bits().to_le_bytes());
        }
        b.extend(1u32.to_le_bytes());
        for f in [0.5f32, 0.25, 2.0] {
            b.extend(f.to_bits().to_le_bytes());
        }
        b.extend([0u8; 4]);
        // a = 4, b = 0x0102 << 8 | 0x08 = 66056, c = 7; then all zero.
        let d0 = 4u32 << 8 | 0x08;
        let d1 = 7u32 << 16 | 0x0102;
        b.extend(d0.to_le_bytes());
        b.extend(d1.to_le_bytes());
        b.extend([0u8; 8]);
        b.extend([0u8; 8]);
        let p = unquantise(&b, 2, 16).unwrap();
        let raw = [4.0 * 0.5 + 1.0, 66056.0 * 0.25 + 2.0, 7.0 * 2.0 + 3.0];
        assert_eq!(p[..3], [raw[1], raw[2], raw[0]]);
        assert_eq!(p[3..], [2.0, 3.0, 1.0]);
        assert!(unquantise(&b, 3, 16).is_none());
        let (low, high) = header_box(&b).unwrap();
        assert_eq!(low, [2.0, 3.0, 1.0]);
        assert!(high[0] > p[0] && high[1] > p[1] && high[2] > p[2]);
    }
}
