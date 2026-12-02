use super::frames::value_to_bits;
use super::op::RegOp;
use super::{FastFunction, InnerExit};
use crate::{Immediate, IndexType, Result, Store, V128, ValType, Value, range, trap};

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
    cur_func: &FastFunction,
    regs: &mut [u64],
    inst_globals: &[crate::Global],
    globals: &mut crate::arena::Arena<crate::Glob>,
    simd_scratch: &mut Vec<Value>,
) -> Result<Option<InnerExit>> {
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
        RegOp::SimdMemGen {
            op: mop,
            addr,
            val,
            arg_idx,
            src_off,
        } => {
            let arg = cur_func.simd_mem_args[arg_idx as usize];
            let raw = regs[addr as usize];
            let sub = mop & 0xff;
            let in_vec = if sub == 11 || (0x54..=0x5b).contains(&sub) {
                read_v128(regs, arg.src_vec)
            } else {
                [0u8; 16]
            };
            return Ok(Some(InnerExit::SlowSimdMem {
                op: mop,
                mem: arg.memory,
                offset: arg.offset,
                raw,
                dst: val,
                in_vec,
                lane: arg.lane,
                src_off,
            }));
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
    Ok(None)
}
