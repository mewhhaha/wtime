use super::frames::value_to_bits;
use super::memory::{
    fast_read_mem0, fast_read_u8_mem0, fast_write_mem0, fast_write_u8_mem0,
    resolve_dense_mem_access,
};
use super::op::RegOp;
use crate::{Immediate, IndexType, Result, Store, V128, ValType, Value, range, trap};

pub(super) const LOAD_V128_KIND_OPS: [u16; 12] = [
    0xfd01, 0xfd02, 0xfd03, 0xfd04, 0xfd05, 0xfd06, 0xfd07, 0xfd08, 0xfd09, 0xfd0a, 0xfd5c, 0xfd5d,
];

#[inline(always)]
pub(super) fn load_v128_kind_code(op: u16) -> Option<u8> {
    Some(match op {
        0xfd01..=0xfd0a => (op - 0xfd01) as u8,
        0xfd5c => 10,
        0xfd5d => 11,
        _ => return None,
    })
}

#[inline(always)]
fn extend_8x8_s(b: [u8; 8]) -> [u64; 2] {
    let lo = u64::from(b[0] as i8 as i16 as u16)
        | (u64::from(b[1] as i8 as i16 as u16) << 16)
        | (u64::from(b[2] as i8 as i16 as u16) << 32)
        | (u64::from(b[3] as i8 as i16 as u16) << 48);
    let hi = u64::from(b[4] as i8 as i16 as u16)
        | (u64::from(b[5] as i8 as i16 as u16) << 16)
        | (u64::from(b[6] as i8 as i16 as u16) << 32)
        | (u64::from(b[7] as i8 as i16 as u16) << 48);
    [lo, hi]
}

#[inline(always)]
fn extend_8x8_u(b: [u8; 8]) -> [u64; 2] {
    let lo = u64::from(b[0])
        | (u64::from(b[1]) << 16)
        | (u64::from(b[2]) << 32)
        | (u64::from(b[3]) << 48);
    let hi = u64::from(b[4])
        | (u64::from(b[5]) << 16)
        | (u64::from(b[6]) << 32)
        | (u64::from(b[7]) << 48);
    [lo, hi]
}

#[inline(always)]
fn extend_16x4_s(b: [u8; 8]) -> [u64; 2] {
    let w0 = u16::from_le_bytes([b[0], b[1]]) as i16 as i32 as u32 as u64;
    let w1 = u16::from_le_bytes([b[2], b[3]]) as i16 as i32 as u32 as u64;
    let w2 = u16::from_le_bytes([b[4], b[5]]) as i16 as i32 as u32 as u64;
    let w3 = u16::from_le_bytes([b[6], b[7]]) as i16 as i32 as u32 as u64;
    [w0 | (w1 << 32), w2 | (w3 << 32)]
}

#[inline(always)]
fn extend_16x4_u(b: [u8; 8]) -> [u64; 2] {
    let w0 = u64::from(u16::from_le_bytes([b[0], b[1]]));
    let w1 = u64::from(u16::from_le_bytes([b[2], b[3]]));
    let w2 = u64::from(u16::from_le_bytes([b[4], b[5]]));
    let w3 = u64::from(u16::from_le_bytes([b[6], b[7]]));
    [w0 | (w1 << 32), w2 | (w3 << 32)]
}

#[inline(always)]
fn extend_32x2_s(b: [u8; 8]) -> [u64; 2] {
    let lo = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i32 as i64 as u64;
    let hi = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as i32 as i64 as u64;
    [lo, hi]
}

#[inline(always)]
fn extend_32x2_u(b: [u8; 8]) -> [u64; 2] {
    let lo = u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let hi = u64::from(u32::from_le_bytes([b[4], b[5], b[6], b[7]]));
    [lo, hi]
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_load_v128_kind_mem0<const DENSE: bool>(
    kind: u8,
    raw: u64,
    offset: u32,
    dst: u16,
    regs: &mut [u64],
    mem0_64: bool,
    p0_base: usize,
    p0_slice: &[u8],
    p1_base: usize,
    p1_slice: &[u8],
) -> bool {
    let words = match kind {
        0 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            extend_8x8_s(b)
        }
        1 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            extend_8x8_u(b)
        }
        2 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            extend_16x4_s(b)
        }
        3 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            extend_16x4_u(b)
        }
        4 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            extend_32x2_s(b)
        }
        5 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            extend_32x2_u(b)
        }
        6 => {
            let Some(b) = fast_read_u8_mem0::<DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let w = u64::from_le_bytes([b; 8]);
            [w, w]
        }
        7 => {
            let Some(b) = fast_read_mem0::<2, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let v = u64::from(u16::from_le_bytes(b));
            let w = v | (v << 16) | (v << 32) | (v << 48);
            [w, w]
        }
        8 => {
            let Some(b) = fast_read_mem0::<4, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let v = u64::from(u32::from_le_bytes(b));
            let w = v | (v << 32);
            [w, w]
        }
        9 => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let w = u64::from_le_bytes(b);
            [w, w]
        }
        10 => {
            let Some(b) = fast_read_mem0::<4, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            [u64::from(u32::from_le_bytes(b)), 0]
        }
        _ => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            [u64::from_le_bytes(b), 0]
        }
    };
    write_v128_words(regs, dst, words);
    true
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_load_v128_lane_mem0<const DENSE: bool>(
    kind_lane: u8,
    raw: u64,
    offset: u32,
    dst: u16,
    src_vec: u16,
    regs: &mut [u64],
    mem0_64: bool,
    p0_base: usize,
    p0_slice: &[u8],
    p1_base: usize,
    p1_slice: &[u8],
) -> bool {
    let wkind = kind_lane >> 4;
    let lane = kind_lane & 0x0f;
    let mut words = read_v128_words(regs, src_vec);
    match wkind {
        0 => {
            let Some(b) = fast_read_u8_mem0::<DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let wi = (lane >> 3) as usize;
            let sh = (lane & 7) * 8;
            words[wi] = (words[wi] & !(0xffu64 << sh)) | (u64::from(b) << sh);
        }
        1 => {
            let Some(b) = fast_read_mem0::<2, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let v = u64::from(u16::from_le_bytes(b));
            let wi = (lane >> 2) as usize;
            let sh = (lane & 3) * 16;
            words[wi] = (words[wi] & !(0xffffu64 << sh)) | (v << sh);
        }
        2 => {
            let Some(b) = fast_read_mem0::<4, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            let v = u64::from(u32::from_le_bytes(b));
            let wi = (lane >> 1) as usize;
            let sh = (lane & 1) * 32;
            words[wi] = (words[wi] & !(0xffff_ffffu64 << sh)) | (v << sh);
        }
        _ => {
            let Some(b) = fast_read_mem0::<8, DENSE>(
                raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            ) else {
                return false;
            };
            words[lane as usize] = u64::from_le_bytes(b);
        }
    }
    write_v128_words(regs, dst, words);
    true
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_store_v128_lane_mem0<const DENSE: bool>(
    kind_lane: u8,
    raw: u64,
    offset: u32,
    src_vec: u16,
    regs: &[u64],
    mem0_64: bool,
    p0_base: usize,
    p0_slice: &mut [u8],
    p1_base: usize,
    p1_slice: &mut [u8],
) -> bool {
    let wkind = kind_lane >> 4;
    let lane = kind_lane & 0x0f;
    match wkind {
        0 => {
            let word = regs[src_vec as usize + (lane >> 3) as usize];
            let b = (word >> ((lane & 7) * 8)) as u8;
            fast_write_u8_mem0::<DENSE>(
                raw, offset, b, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            )
        }
        1 => {
            let word = regs[src_vec as usize + (lane >> 2) as usize];
            let v = ((word >> ((lane & 3) * 16)) as u16).to_le_bytes();
            fast_write_mem0::<2, DENSE>(
                raw, offset, v, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            )
        }
        2 => {
            let word = regs[src_vec as usize + (lane >> 1) as usize];
            let v = ((word >> ((lane & 1) * 32)) as u32).to_le_bytes();
            fast_write_mem0::<4, DENSE>(
                raw, offset, v, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
            )
        }
        _ => {
            let word = regs[src_vec as usize + lane as usize];
            fast_write_mem0::<8, DENSE>(
                raw,
                offset,
                word.to_le_bytes(),
                mem0_64,
                p0_base,
                p0_slice,
                p1_base,
                p1_slice,
            )
        }
    }
}

/// Fast path for `RegOp::SimdMemGen` across ANY unshared memory (`mem >= 0`) directly
/// on contiguous dense slices without exiting via `InnerExit::SlowSimdMem`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_exec_simd_mem_gen<const DENSE: bool>(
    op: u16,
    mem: u32,
    offset: u64,
    raw: u64,
    val_reg: u16,
    src_vec: u16,
    lane: u8,
    regs: &mut [u64],
    mem0_64: bool,
    cur_mem0: Option<usize>,
    mem0_split_idx: usize,
    p0_slice: &mut [u8],
    mems_before: &mut [crate::arena::Slot<crate::Mem>],
    mems_after: &mut [crate::arena::Slot<crate::Mem>],
    inst_mems: &[crate::Memory],
    store_id: u64,
) -> bool {
    let sub = op & 0xff;
    let width = match sub {
        0 | 11 => 16,
        1..=6 | 10 | 0x57 | 0x5b | 0x5d => 8,
        7 | 0x54 | 0x58 => 1,
        8 | 0x55 | 0x59 => 2,
        9 | 0x56 | 0x5a | 0x5c => 4,
        _ => return false,
    };
    if (0x54..=0x5b).contains(&sub) && ((lane as usize) + 1) * width > 16 {
        return false;
    }
    let Some(bytes) = resolve_dense_mem_access::<DENSE>(
        mem,
        offset,
        raw,
        width,
        mem0_64,
        cur_mem0,
        mem0_split_idx,
        p0_slice,
        mems_before,
        mems_after,
        inst_mems,
        store_id,
    ) else {
        return false;
    };
    match sub {
        0 => {
            let lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
            let hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            write_v128_words(regs, val_reg, [lo, hi]);
        }
        1 => write_v128_words(regs, val_reg, extend_8x8_s(bytes.try_into().unwrap())),
        2 => write_v128_words(regs, val_reg, extend_8x8_u(bytes.try_into().unwrap())),
        3 => write_v128_words(regs, val_reg, extend_16x4_s(bytes.try_into().unwrap())),
        4 => write_v128_words(regs, val_reg, extend_16x4_u(bytes.try_into().unwrap())),
        5 => write_v128_words(regs, val_reg, extend_32x2_s(bytes.try_into().unwrap())),
        6 => write_v128_words(regs, val_reg, extend_32x2_u(bytes.try_into().unwrap())),
        7 => {
            let w = u64::from_le_bytes([bytes[0]; 8]);
            write_v128_words(regs, val_reg, [w, w]);
        }
        8 => {
            let v = u64::from(u16::from_le_bytes(bytes.try_into().unwrap()));
            let w = v | (v << 16) | (v << 32) | (v << 48);
            write_v128_words(regs, val_reg, [w, w]);
        }
        9 => {
            let v = u64::from(u32::from_le_bytes(bytes.try_into().unwrap()));
            let w = v | (v << 32);
            write_v128_words(regs, val_reg, [w, w]);
        }
        10 => {
            let w = u64::from_le_bytes(bytes.try_into().unwrap());
            write_v128_words(regs, val_reg, [w, w]);
        }
        11 => {
            let [lo, hi] = read_v128_words(regs, src_vec);
            bytes[0..8].copy_from_slice(&lo.to_le_bytes());
            bytes[8..16].copy_from_slice(&hi.to_le_bytes());
        }
        0x54 => {
            let mut words = read_v128_words(regs, src_vec);
            let wi = (lane >> 3) as usize;
            let sh = (lane & 7) * 8;
            words[wi] = (words[wi] & !(0xffu64 << sh)) | (u64::from(bytes[0]) << sh);
            write_v128_words(regs, val_reg, words);
        }
        0x55 => {
            let mut words = read_v128_words(regs, src_vec);
            let v = u64::from(u16::from_le_bytes(bytes.try_into().unwrap()));
            let wi = (lane >> 2) as usize;
            let sh = (lane & 3) * 16;
            words[wi] = (words[wi] & !(0xffffu64 << sh)) | (v << sh);
            write_v128_words(regs, val_reg, words);
        }
        0x56 => {
            let mut words = read_v128_words(regs, src_vec);
            let v = u64::from(u32::from_le_bytes(bytes.try_into().unwrap()));
            let wi = (lane >> 1) as usize;
            let sh = (lane & 1) * 32;
            words[wi] = (words[wi] & !(0xffff_ffffu64 << sh)) | (v << sh);
            write_v128_words(regs, val_reg, words);
        }
        0x57 => {
            let mut words = read_v128_words(regs, src_vec);
            words[lane as usize] = u64::from_le_bytes(bytes.try_into().unwrap());
            write_v128_words(regs, val_reg, words);
        }
        0x58 => {
            let word = regs[src_vec as usize + (lane >> 3) as usize];
            bytes[0] = (word >> ((lane & 7) * 8)) as u8;
        }
        0x59 => {
            let word = regs[src_vec as usize + (lane >> 2) as usize];
            bytes.copy_from_slice(&((word >> ((lane & 3) * 16)) as u16).to_le_bytes());
        }
        0x5a => {
            let word = regs[src_vec as usize + (lane >> 1) as usize];
            bytes.copy_from_slice(&((word >> ((lane & 1) * 32)) as u32).to_le_bytes());
        }
        0x5b => {
            let word = regs[src_vec as usize + lane as usize];
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        0x5c => {
            write_v128_words(
                regs,
                val_reg,
                [u64::from(u32::from_le_bytes(bytes.try_into().unwrap())), 0],
            );
        }
        0x5d => {
            write_v128_words(
                regs,
                val_reg,
                [u64::from_le_bytes(bytes.try_into().unwrap()), 0],
            );
        }
        _ => return false,
    }
    true
}

#[inline(always)]
pub(super) fn read_v128_words(regs: &[u64], slot: u16) -> [u64; 2] {
    let s = slot as usize;
    let pair = &regs[s..s + 2];
    [pair[0], pair[1]]
}

#[inline(always)]
pub(super) fn write_v128_words(regs: &mut [u64], slot: u16, words: [u64; 2]) {
    let s = slot as usize;
    let pair = &mut regs[s..s + 2];
    pair[0] = words[0];
    pair[1] = words[1];
}

#[inline(always)]
pub(super) fn read_u16x8(regs: &[u64], slot: u16) -> [u16; 8] {
    let [lo, hi] = read_v128_words(regs, slot);
    [
        lo as u16,
        (lo >> 16) as u16,
        (lo >> 32) as u16,
        (lo >> 48) as u16,
        hi as u16,
        (hi >> 16) as u16,
        (hi >> 32) as u16,
        (hi >> 48) as u16,
    ]
}

#[inline(always)]
pub(super) fn write_u16x8(regs: &mut [u64], slot: u16, v: [u16; 8]) {
    write_v128_words(
        regs,
        slot,
        [
            u64::from(v[0])
                | (u64::from(v[1]) << 16)
                | (u64::from(v[2]) << 32)
                | (u64::from(v[3]) << 48),
            u64::from(v[4])
                | (u64::from(v[5]) << 16)
                | (u64::from(v[6]) << 32)
                | (u64::from(v[7]) << 48),
        ],
    );
}

#[inline(always)]
pub(super) fn swar_add_u8x8(x: u64, y: u64) -> u64 {
    const LO7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    const HI1: u64 = 0x8080_8080_8080_8080;
    (x & LO7).wrapping_add(y & LO7) ^ ((x ^ y) & HI1)
}

#[inline(always)]
pub(super) fn swar_sub_u8x8(x: u64, y: u64) -> u64 {
    const LO7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    const HI1: u64 = 0x8080_8080_8080_8080;
    (x | HI1).wrapping_sub(y & LO7) ^ (!(x ^ y) & HI1)
}

#[inline(always)]
pub(super) fn swar_add_u16x4(x: u64, y: u64) -> u64 {
    const LO15: u64 = 0x7fff_7fff_7fff_7fff;
    const HI1: u64 = 0x8000_8000_8000_8000;
    (x & LO15).wrapping_add(y & LO15) ^ ((x ^ y) & HI1)
}

#[inline(always)]
pub(super) fn swar_sub_u16x4(x: u64, y: u64) -> u64 {
    const LO15: u64 = 0x7fff_7fff_7fff_7fff;
    const HI1: u64 = 0x8000_8000_8000_8000;
    (x | HI1).wrapping_sub(y & LO15) ^ (!(x ^ y) & HI1)
}

#[inline(always)]
pub(super) fn swar_bitmask_u8x8(w: u64) -> u64 {
    (((w & 0x8080_8080_8080_8080) >> 7).wrapping_mul(0x0102_0408_1020_4080)) >> 56
}

#[inline(always)]
pub(super) fn read_u32x4(regs: &[u64], slot: u16) -> [u32; 4] {
    let [lo, hi] = read_v128_words(regs, slot);
    [lo as u32, (lo >> 32) as u32, hi as u32, (hi >> 32) as u32]
}

#[inline(always)]
pub(super) fn write_u32x4(regs: &mut [u64], slot: u16, v: [u32; 4]) {
    write_v128_words(
        regs,
        slot,
        [
            u64::from(v[0]) | (u64::from(v[1]) << 32),
            u64::from(v[2]) | (u64::from(v[3]) << 32),
        ],
    );
}

#[inline(always)]
pub(super) fn read_f32x4(regs: &[u64], slot: u16) -> [f32; 4] {
    let u = read_u32x4(regs, slot);
    [
        f32::from_bits(u[0]),
        f32::from_bits(u[1]),
        f32::from_bits(u[2]),
        f32::from_bits(u[3]),
    ]
}

#[inline(always)]
pub(super) fn write_f32x4(regs: &mut [u64], slot: u16, v: [f32; 4]) {
    write_u32x4(
        regs,
        slot,
        [
            v[0].to_bits(),
            v[1].to_bits(),
            v[2].to_bits(),
            v[3].to_bits(),
        ],
    );
}

#[inline(always)]
pub(super) fn read_v128(regs: &[u64], slot: u16) -> [u8; 16] {
    let [lo, hi] = read_v128_words(regs, slot);
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&lo.to_le_bytes());
    out[8..16].copy_from_slice(&hi.to_le_bytes());
    out
}

#[inline(always)]
pub(super) fn write_v128(regs: &mut [u64], slot: u16, bytes: [u8; 16]) {
    write_v128_words(
        regs,
        slot,
        [
            u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        ],
    );
}

#[inline(never)]
fn simd_unary_slow(
    op: u16,
    lane: u8,
    regs: &mut [u64],
    dst: u16,
    src: u16,
    scratch: &mut Vec<Value>,
) -> Result<()> {
    scratch.clear();
    match op {
        0xfd0f..=0xfd11 => scratch.push(Value::I32(regs[src as usize] as u32 as i32)),
        0xfd12 => scratch.push(Value::I64(regs[src as usize] as i64)),
        0xfd13 => scratch.push(Value::F32(regs[src as usize] as u32)),
        0xfd14 => scratch.push(Value::F64(regs[src as usize])),
        _ => scratch.push(Value::V128(V128(read_v128(regs, src)))),
    }
    let imm = if (0xfd15..=0xfd22).contains(&op) {
        Immediate::Index(u32::from(lane))
    } else {
        Immediate::None
    };
    crate::simd::execute(op, &imm, scratch)?;
    match scratch.pop().ok_or_else(|| trap("simd result"))? {
        Value::V128(v) => write_v128(regs, dst, v.0),
        other => regs[dst as usize] = value_to_bits(other).ok_or_else(|| trap("simd scalar"))?,
    }
    Ok(())
}

#[inline(never)]
fn simd_binary_slow(
    op: u16,
    lane: u8,
    regs: &mut [u64],
    dst: u16,
    a: u16,
    b: u16,
    scratch: &mut Vec<Value>,
) -> Result<()> {
    scratch.clear();
    scratch.push(Value::V128(V128(read_v128(regs, a))));
    match op {
        0xfd6b..=0xfd6d
        | 0xfd8b..=0xfd8d
        | 0xfdab..=0xfdad
        | 0xfdcb..=0xfdcd
        | 0xfd17
        | 0xfd1a
        | 0xfd1c => scratch.push(Value::I32(regs[b as usize] as u32 as i32)),
        0xfd1e => scratch.push(Value::I64(regs[b as usize] as i64)),
        0xfd20 => scratch.push(Value::F32(regs[b as usize] as u32)),
        0xfd22 => scratch.push(Value::F64(regs[b as usize])),
        _ => scratch.push(Value::V128(V128(read_v128(regs, b)))),
    }
    let imm = if (0xfd15..=0xfd22).contains(&op) {
        Immediate::Index(u32::from(lane))
    } else {
        Immediate::None
    };
    crate::simd::execute(op, &imm, scratch)?;
    let Value::V128(v) = scratch.pop().ok_or_else(|| trap("simd result"))? else {
        return Err(trap("simd v128 result"));
    };
    write_v128(regs, dst, v.0);
    Ok(())
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn simd_ternary_slow(
    op: u16,
    regs: &mut [u64],
    dst: u16,
    a: u16,
    b: u16,
    c: u16,
    scratch: &mut Vec<Value>,
) -> Result<()> {
    scratch.clear();
    scratch.push(Value::V128(V128(read_v128(regs, a))));
    scratch.push(Value::V128(V128(read_v128(regs, b))));
    scratch.push(Value::V128(V128(read_v128(regs, c))));
    crate::simd::execute(op, &Immediate::None, scratch)?;
    let Value::V128(v) = scratch.pop().ok_or_else(|| trap("simd result"))? else {
        return Err(trap("simd v128 result"));
    };
    write_v128(regs, dst, v.0);
    Ok(())
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn simd_mem_slow(
    store: &mut Store,
    inst_id: usize,
    mem_idx_in_inst: u32,
    op: u16,
    offset: u64,
    raw_addr: u64,
    in_vec: [u8; 16],
    lane: u8,
) -> Result<(Option<[u8; 16]>, u64)> {
    let h = *store.instances[inst_id]
        .mems
        .get(mem_idx_in_inst as usize)
        .ok_or_else(|| trap("memory index"))?;
    let idx = store.check(h.0, &store.mems)?;
    let mem = &mut store.mems[idx];
    let addr = if mem.ty.index_type == IndexType::I64 {
        raw_addr
    } else {
        raw_addr as u32 as u64
    };
    let eff = addr
        .checked_add(offset)
        .ok_or_else(|| trap("address overflow"))?;
    let sub = op & 0xff;
    let lane_op = (0x54..=0x5b).contains(&sub);
    let is_store = sub == 11 || (0x58..=0x5b).contains(&sub);
    let n = match sub {
        0 | 11 => 16,
        1..=6 => 8,
        7 => 1,
        8 => 2,
        9 | 0x5c => 4,
        10 | 0x5d => 8,
        0x54 | 0x58 => 1,
        0x55 | 0x59 => 2,
        0x56 | 0x5a => 4,
        0x57 | 0x5b => 8,
        _ => return Err(trap("SIMD memory opcode")),
    };
    range(eff, n, mem.len()?)?;
    if is_store {
        if lane_op {
            let start = (lane as usize) * n;
            if start + n > 16 {
                return Err(trap("invalid lane"));
            }
            mem.write(eff, &in_vec[start..start + n])?;
        } else {
            mem.write(eff, &in_vec)?;
        }
        return Ok((None, eff));
    }
    let mut raw_buf = [0u8; 16];
    mem.read_into(eff, &mut raw_buf[..n])?;
    let bytes = &raw_buf[..n];
    let mut out = if lane_op { in_vec } else { [0u8; 16] };
    if lane_op {
        let start = (lane as usize) * n;
        if start + n > 16 {
            return Err(trap("invalid lane"));
        }
        out[start..start + n].copy_from_slice(bytes);
    } else {
        match sub {
            0 => out.copy_from_slice(bytes),
            1..=6 => {
                let width = 1usize << ((sub - 1) / 2);
                let signed = sub % 2 == 1;
                for (i, chunk) in bytes.chunks(width).enumerate() {
                    let mut b = [0u8; 8];
                    b[..width].copy_from_slice(chunk);
                    let mut x = u64::from_le_bytes(b);
                    if signed {
                        x = ((x << (64 - width * 8)) as i64 >> (64 - width * 8)) as u64;
                    }
                    out[i * width * 2..(i + 1) * width * 2]
                        .copy_from_slice(&x.to_le_bytes()[..width * 2]);
                }
            }
            7..=10 => {
                for c in out.chunks_mut(n) {
                    c.copy_from_slice(bytes);
                }
            }
            0x5c | 0x5d => out[..n].copy_from_slice(bytes),
            _ => return Err(trap("SIMD load opcode")),
        }
    }
    Ok((Some(out), eff))
}

#[cold]
#[inline(never)]
pub(super) fn exec_cold_simd(
    op: RegOp,
    regs: &mut [u64],
    inst_globals: &[crate::Global],
    globals: &mut crate::arena::Arena<crate::Glob>,
    simd_scratch: &mut Vec<Value>,
) -> Result<()> {
    match op {
        RegOp::GlobalGetV128 { dst, global } => {
            let gh = inst_globals[global as usize];
            let Value::V128(v) = globals[gh.0.index].value else {
                return Err(trap("global type"));
            };
            write_v128(regs, dst, v.0);
        }
        RegOp::GlobalSetV128 { src, global } => {
            let gh = inst_globals[global as usize];
            let slot = &mut globals[gh.0.index];
            if slot.ty.value != ValType::V128 {
                return Err(trap("global type"));
            }
            slot.value = Value::V128(V128(read_v128(regs, src)));
        }
        RegOp::SimdUnary {
            op: sop,
            dst,
            src,
            lane,
        } => match sop {
            0xfd1d | 0xfd21 => {
                regs[dst as usize] = regs[src as usize + lane as usize];
            }
            _ => simd_unary_slow(sop, lane, regs, dst, src, simd_scratch)?,
        },
        RegOp::SimdBinary {
            op: sop,
            dst,
            a,
            b,
            lane,
        } => simd_binary_slow(sop, lane, regs, dst, a, b, simd_scratch)?,
        RegOp::SimdTernary {
            op: sop,
            dst,
            a,
            b,
            c,
        } => simd_ternary_slow(sop, regs, dst, a, b, c, simd_scratch)?,
        _ => unreachable!(),
    }
    Ok(())
}
