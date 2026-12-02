use super::admission::mem_sig;
use super::op::RegOp;
use super::{FastFunction, InnerExit, SlowLoadKind};
use crate::{ErrorKind, IndexType, Result, Store, allocation_failed, err, range, trap};

#[inline(always)]
pub(super) fn resolve_mem0(store: &Store, inst_id: usize) -> Option<usize> {
    let h = *store.instances[inst_id].mems.first()?;
    let idx = h.0.index;
    let m = store.mems.get(idx)?;
    (m.shared.is_none()).then_some(idx)
}

#[inline(always)]
pub(super) fn try_promote_mem0_dense(store: &mut Store, mem0: Option<usize>) {
    if let Some(i) = mem0 {
        store.mems[i].bytes.try_promote_dense();
    }
}

#[inline(always)]
pub(super) fn try_promote_mem0_dense_if_written(store: &mut Store, mem0: Option<usize>) {
    if let Some(i) = mem0
        && store.mems[i].bytes.has_written_storage()
    {
        store.mems[i].bytes.try_promote_dense();
    }
}

#[inline(always)]
fn fast_read_bytes<const N: usize, const DENSE: bool>(
    at: usize,
    p0_base: usize,
    p0: &[u8],
    p1_base: usize,
    p1: &[u8],
) -> Option<[u8; N]> {
    if DENSE {
        return p0.get(at..).and_then(|s| s.first_chunk::<N>()).copied();
    }
    let r0 = at.wrapping_sub(p0_base);
    if let Some(chunk) = p0.get(r0..).and_then(|s| s.first_chunk::<N>()) {
        return Some(*chunk);
    }
    let r1 = at.wrapping_sub(p1_base);
    if let Some(chunk) = p1.get(r1..).and_then(|s| s.first_chunk::<N>()) {
        return Some(*chunk);
    }
    None
}

#[inline(always)]
pub(super) fn fast_read_m32<const N: usize, const DENSE: bool>(
    addr: u32,
    offset: u32,
    p0_base: usize,
    p0: &[u8],
    p1_base: usize,
    p1: &[u8],
) -> Option<[u8; N]> {
    #[cfg(target_pointer_width = "64")]
    if DENSE {
        let at = (addr as usize) + (offset as usize);
        return p0.get(at..at + N).map(|s| s.try_into().unwrap());
    }
    let at = (addr as usize).checked_add(offset as usize)?;
    fast_read_bytes::<N, DENSE>(at, p0_base, p0, p1_base, p1)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_read_mem0<const N: usize, const DENSE: bool>(
    raw: u64,
    offset: u32,
    mem0_64: bool,
    p0_base: usize,
    p0: &[u8],
    p1_base: usize,
    p1: &[u8],
) -> Option<[u8; N]> {
    if DENSE {
        if !mem0_64 {
            return fast_read_m32::<N, true>(raw as u32, offset, p0_base, p0, p1_base, p1);
        }
        let eff = raw.checked_add(u64::from(offset))?;
        let at = usize::try_from(eff).ok()?;
        return p0.get(at..).and_then(|s| s.first_chunk::<N>()).copied();
    }
    let at = if !mem0_64 {
        (raw as u32 as usize).checked_add(offset as usize)?
    } else {
        raw.checked_add(offset as u64)
            .and_then(|e| usize::try_from(e).ok())?
    };
    fast_read_bytes::<N, false>(at, p0_base, p0, p1_base, p1)
}

#[inline(always)]
fn fast_read_u8<const DENSE: bool>(
    at: usize,
    p0_base: usize,
    p0: &[u8],
    p1_base: usize,
    p1: &[u8],
) -> Option<u8> {
    if DENSE {
        return p0.get(at).copied();
    }
    if let Some(&b) = p0.get(at.wrapping_sub(p0_base)) {
        return Some(b);
    }
    if let Some(&b) = p1.get(at.wrapping_sub(p1_base)) {
        return Some(b);
    }
    None
}

#[inline(always)]
pub(super) fn fast_read_u8_m32<const DENSE: bool>(
    addr: u32,
    offset: u32,
    p0_base: usize,
    p0: &[u8],
    p1_base: usize,
    p1: &[u8],
) -> Option<u8> {
    #[cfg(target_pointer_width = "64")]
    if DENSE {
        let at = (addr as usize) + (offset as usize);
        return p0.get(at).copied();
    }
    let at = (addr as usize).checked_add(offset as usize)?;
    fast_read_u8::<DENSE>(at, p0_base, p0, p1_base, p1)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_read_u8_mem0<const DENSE: bool>(
    raw: u64,
    offset: u32,
    mem0_64: bool,
    p0_base: usize,
    p0: &[u8],
    p1_base: usize,
    p1: &[u8],
) -> Option<u8> {
    if DENSE {
        if !mem0_64 {
            return fast_read_u8_m32::<true>(raw as u32, offset, p0_base, p0, p1_base, p1);
        }
        let eff = raw.checked_add(u64::from(offset))?;
        let at = usize::try_from(eff).ok()?;
        return p0.get(at).copied();
    }
    let at = if !mem0_64 {
        (raw as u32 as usize).checked_add(offset as usize)?
    } else {
        raw.checked_add(offset as u64)
            .and_then(|e| usize::try_from(e).ok())?
    };
    fast_read_u8::<false>(at, p0_base, p0, p1_base, p1)
}

#[inline(always)]
fn fast_write_bytes<const N: usize, const DENSE: bool>(
    at: usize,
    data: [u8; N],
    p0_base: usize,
    p0: &mut [u8],
    p1_base: usize,
    p1: &mut [u8],
) -> bool {
    if DENSE {
        if let Some(chunk) = p0.get_mut(at..).and_then(|s| s.first_chunk_mut::<N>()) {
            *chunk = data;
            return true;
        }
        return false;
    }
    let r0 = at.wrapping_sub(p0_base);
    if let Some(chunk) = p0.get_mut(r0..).and_then(|s| s.first_chunk_mut::<N>()) {
        *chunk = data;
        return true;
    }
    let r1 = at.wrapping_sub(p1_base);
    if let Some(chunk) = p1.get_mut(r1..).and_then(|s| s.first_chunk_mut::<N>()) {
        *chunk = data;
        return true;
    }
    false
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_write_m32<const N: usize, const DENSE: bool>(
    addr: u32,
    offset: u32,
    data: [u8; N],
    p0_base: usize,
    p0: &mut [u8],
    p1_base: usize,
    p1: &mut [u8],
) -> bool {
    #[cfg(target_pointer_width = "64")]
    if DENSE {
        let at = (addr as usize) + (offset as usize);
        if let Some(sub) = p0.get_mut(at..at + N) {
            sub.copy_from_slice(&data);
            return true;
        }
        return false;
    }
    let Some(at) = (addr as usize).checked_add(offset as usize) else {
        return false;
    };
    fast_write_bytes::<N, DENSE>(at, data, p0_base, p0, p1_base, p1)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_write_mem0<const N: usize, const DENSE: bool>(
    raw: u64,
    offset: u32,
    data: [u8; N],
    mem0_64: bool,
    p0_base: usize,
    p0: &mut [u8],
    p1_base: usize,
    p1: &mut [u8],
) -> bool {
    if DENSE {
        if !mem0_64 {
            return fast_write_m32::<N, true>(raw as u32, offset, data, p0_base, p0, p1_base, p1);
        }
        let Some(eff) = raw.checked_add(u64::from(offset)) else {
            return false;
        };
        let Ok(at) = usize::try_from(eff) else {
            return false;
        };
        if let Some(chunk) = p0.get_mut(at..).and_then(|s| s.first_chunk_mut::<N>()) {
            *chunk = data;
            return true;
        }
        return false;
    }
    let Some(at) = (if !mem0_64 {
        (raw as u32 as usize).checked_add(offset as usize)
    } else {
        raw.checked_add(offset as u64)
            .and_then(|e| usize::try_from(e).ok())
    }) else {
        return false;
    };
    fast_write_bytes::<N, false>(at, data, p0_base, p0, p1_base, p1)
}

#[inline(always)]
fn fast_write_u8<const DENSE: bool>(
    at: usize,
    val: u8,
    p0_base: usize,
    p0: &mut [u8],
    p1_base: usize,
    p1: &mut [u8],
) -> bool {
    if DENSE {
        if let Some(slot) = p0.get_mut(at) {
            *slot = val;
            return true;
        }
        return false;
    }
    if let Some(slot) = p0.get_mut(at.wrapping_sub(p0_base)) {
        *slot = val;
        return true;
    }
    if let Some(slot) = p1.get_mut(at.wrapping_sub(p1_base)) {
        *slot = val;
        return true;
    }
    false
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_write_u8_m32<const DENSE: bool>(
    addr: u32,
    offset: u32,
    val: u8,
    p0_base: usize,
    p0: &mut [u8],
    p1_base: usize,
    p1: &mut [u8],
) -> bool {
    #[cfg(target_pointer_width = "64")]
    if DENSE {
        let at = (addr as usize) + (offset as usize);
        if let Some(slot) = p0.get_mut(at) {
            *slot = val;
            return true;
        }
        return false;
    }
    let Some(at) = (addr as usize).checked_add(offset as usize) else {
        return false;
    };
    fast_write_u8::<DENSE>(at, val, p0_base, p0, p1_base, p1)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn fast_write_u8_mem0<const DENSE: bool>(
    raw: u64,
    offset: u32,
    val: u8,
    mem0_64: bool,
    p0_base: usize,
    p0: &mut [u8],
    p1_base: usize,
    p1: &mut [u8],
) -> bool {
    if DENSE {
        if !mem0_64 {
            return fast_write_u8_m32::<true>(raw as u32, offset, val, p0_base, p0, p1_base, p1);
        }
        let Some(eff) = raw.checked_add(u64::from(offset)) else {
            return false;
        };
        let Ok(at) = usize::try_from(eff) else {
            return false;
        };
        if let Some(slot) = p0.get_mut(at) {
            *slot = val;
            return true;
        }
        return false;
    }
    let Some(at) = (if !mem0_64 {
        (raw as u32 as usize).checked_add(offset as usize)
    } else {
        raw.checked_add(offset as u64)
            .and_then(|e| usize::try_from(e).ok())
    }) else {
        return false;
    };
    fast_write_u8::<false>(at, val, p0_base, p0, p1_base, p1)
}

#[inline(never)]
pub(super) fn mem_load_slow(
    store: &mut Store,
    inst_id: usize,
    mem_idx_in_inst: u32,
    op: u16,
    offset: u64,
    raw_addr: u64,
) -> Result<(u64, u64)> {
    let h = *store.instances[inst_id]
        .mems
        .get(mem_idx_in_inst as usize)
        .ok_or_else(|| trap("memory index"))?;
    let idx = store.check(h.0, &store.mems)?;
    let mem = &store.mems[idx];
    let addr = if mem.ty.index_type == IndexType::I64 {
        raw_addr
    } else {
        raw_addr as u32 as u64
    };
    let eff = addr
        .checked_add(offset)
        .ok_or_else(|| trap("address overflow"))?;
    let (_, width, _) = mem_sig(op).ok_or_else(|| trap("memory opcode"))?;
    let mut buf = [0u8; 8];
    mem.read_into(eff, &mut buf[..width])?;
    let x = u64::from_le_bytes(buf);
    let val = match op {
        0x2c => x as i8 as i32 as u32 as u64,
        0x2e => x as i16 as i32 as u32 as u64,
        0x30 => x as i8 as i64 as u64,
        0x32 => x as i16 as i64 as u64,
        0x34 => x as i32 as i64 as u64,
        _ => x,
    };
    Ok((val, eff))
}

#[inline(never)]
pub(super) fn mem_store_slow(
    store: &mut Store,
    inst_id: usize,
    mem_idx_in_inst: u32,
    op: u16,
    offset: u64,
    raw_addr: u64,
    val: u64,
) -> Result<u64> {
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
    let (_, width, _) = mem_sig(op).ok_or_else(|| trap("memory opcode"))?;
    let _ = range(eff, width, mem.len()?)?;
    mem.write(eff, &val.to_le_bytes()[..width])?;
    Ok(eff)
}

#[inline(never)]
pub(super) fn mem_copy_slow(
    store: &mut Store,
    inst_id: usize,
    dst_mem: u32,
    src_mem: u32,
    dst: u64,
    src: u64,
    len: u64,
) -> Result<()> {
    let n = usize::try_from(len).map_err(|_| trap("length overflow"))?;
    let dest = store.instances[inst_id].mems[dst_mem as usize].0.index;
    range(dst, n, store.mems[dest].len()?)?;
    let source = store.instances[inst_id].mems[src_mem as usize].0.index;
    range(src, n, store.mems[source].len()?)?;
    let same_unshared = source == dest && store.mems[dest].shared.is_none();
    let mut scratch = Vec::new();
    let mut done = 0;
    while done < n {
        if store.cancellation.is_cancelled() {
            return Err(err(ErrorKind::ResourceLimit, "execution cancelled"));
        }
        let amount = (n - done).min(65536);
        let chunk = if dst > src { n - done - amount } else { done };
        let from = src as usize + chunk;
        if same_unshared {
            store.mems[dest]
                .bytes
                .copy_within(from, dst as usize + chunk, amount, &mut scratch)
                .map_err(allocation_failed)?;
        } else if store.mems[source].shared.is_none() && store.mems[dest].shared.is_none() {
            scratch
                .try_reserve(amount.saturating_sub(scratch.len()))
                .map_err(|_| err(ErrorKind::ResourceLimit, "memory allocation failed"))?;
            scratch.resize(amount, 0);
            store.mems[source].read_into(from as u64, &mut scratch)?;
            store.mems[dest].write(dst + chunk as u64, &scratch)?;
        } else {
            let bytes = store.mems[source].read(from as u64, amount)?;
            store.mems[dest].write(dst + chunk as u64, &bytes)?;
        }
        done += amount;
    }
    Ok(())
}

#[inline(never)]
pub(super) fn mem_fill_slow(
    store: &mut Store,
    inst_id: usize,
    mem: u32,
    dst: u64,
    val: u64,
    len: u64,
) -> Result<()> {
    const FILL_CHUNK: usize = 65536;
    let n = usize::try_from(len).map_err(|_| trap("length overflow"))?;
    let dest = store.instances[inst_id].mems[mem as usize].0.index;
    range(dst, n, store.mems[dest].len()?)?;
    let unshared = store.mems[dest].shared.is_none();
    let buffer = if unshared {
        Vec::new()
    } else {
        vec![val as u8; n.min(FILL_CHUNK)]
    };
    let mut done = 0;
    while done < n {
        if store.cancellation.is_cancelled() {
            return Err(err(ErrorKind::ResourceLimit, "execution cancelled"));
        }
        let amount = (n - done).min(FILL_CHUNK);
        let at = dst as usize + done;
        if unshared {
            store.mems[dest]
                .bytes
                .fill(at, amount, val as u8)
                .map_err(allocation_failed)?;
        } else {
            store.mems[dest].write(at as u64, &buffer[..amount])?;
        }
        done += amount;
        #[cfg(test)]
        if store
            .bulk_cancel_after
            .is_some_and(|threshold| done >= threshold)
        {
            store.bulk_cancel_after = None;
            store.cancellation.cancel();
        }
    }
    Ok(())
}

#[inline(never)]
pub(super) fn mem_grow_slow(
    store: &mut Store,
    inst_id: usize,
    mem: u32,
    delta: u64,
) -> Result<u64> {
    let remaining_memory = store
        .engine
        .config
        .limits
        .max_store_memory_bytes
        .saturating_sub(store.memory_usage()?);
    let mem_idx = store.instances[inst_id].mems[mem as usize].0.index;
    let m = &mut store.mems[mem_idx];
    let old = (m.len()? as u64) >> m.ty.page_size_log2;
    let wide = m.ty.index_type == IndexType::I64;
    let delta = if wide { delta } else { delta as u32 as u64 };
    let mut result = old;
    let new = old.checked_add(delta);
    if let Some(n) = new.filter(|n| {
        *n <= m.ty.limits.max.unwrap_or(u64::MAX)
            && *n <= m.ty.addressable_pages()
            && *n <= store.engine.config.limits.max_memory_pages
    }) {
        if let Some(bytes) = n
            .checked_mul(1u64.checked_shl(m.ty.page_size_log2 as u32).unwrap_or(0))
            .filter(|n| {
                *n <= store.engine.config.limits.max_memory_bytes
                    && n.saturating_sub(old << m.ty.page_size_log2) <= remaining_memory
            })
            .and_then(|n| usize::try_from(n).ok())
        {
            if let Some(shared) = &m.shared {
                if !shared.grow(bytes)? {
                    result = u64::MAX;
                }
            } else if !m.grow_unshared(bytes) {
                result = u64::MAX;
            }
        } else {
            result = u64::MAX;
        }
    } else {
        result = u64::MAX;
    }
    if result != u64::MAX {
        m.ty.limits.min = (m.len()? as u64) >> m.ty.page_size_log2;
    }
    Ok(if wide { result } else { result as u32 as u64 })
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_cold_mem_bulk<const DENSE: bool>(
    op: RegOp,
    cur_func: &FastFunction,
    regs: &[u64],
    p0_base: usize,
    p0_slice: &mut [u8],
    p1_base: usize,
    p1_slice: &mut [u8],
    #[cfg(test)] has_bulk_cancel_hook: bool,
) -> Option<InnerExit> {
    match op {
        RegOp::MemGen {
            op: mop,
            addr,
            val,
            arg_idx,
            src_off,
        } => {
            let arg = cur_func.mem_args[arg_idx as usize];
            let raw = regs[addr as usize];
            if mop >= 0x36 {
                Some(InnerExit::SlowStore {
                    op: mop,
                    mem: arg.memory,
                    offset: arg.offset,
                    raw,
                    val: regs[val as usize],
                    src_off,
                })
            } else {
                Some(InnerExit::SlowLoad {
                    op: mop,
                    mem: arg.memory,
                    offset: arg.offset,
                    raw,
                    dst: val,
                    kind: SlowLoadKind::Assign,
                    src_off,
                })
            }
        }
        RegOp::MemSize { dst, mem } => Some(InnerExit::MemSize { dst, mem }),
        RegOp::MemGrow {
            dst,
            delta,
            mem,
            src_off: _,
        } => Some(InnerExit::MemGrow {
            dst,
            delta: regs[delta as usize],
            mem,
        }),
        RegOp::MemCopy0 {
            dst,
            src,
            len,
            src_off,
        } => {
            let d_raw = regs[dst as usize];
            let s_raw = regs[src as usize];
            let n_raw = regs[len as usize];
            let fast_done = if n_raw <= 4096
                && let (Ok(d), Ok(s), Ok(n)) = (
                    usize::try_from(d_raw),
                    usize::try_from(s_raw),
                    usize::try_from(n_raw),
                ) {
                if DENSE {
                    if d.checked_add(n).is_some_and(|e| e <= p0_slice.len())
                        && s.checked_add(n).is_some_and(|e| e <= p0_slice.len())
                    {
                        p0_slice.copy_within(s..s + n, d);
                        true
                    } else {
                        false
                    }
                } else {
                    let d0 = d.wrapping_sub(p0_base);
                    let s0 = s.wrapping_sub(p0_base);
                    if !p0_slice.is_empty()
                        && d0.checked_add(n).is_some_and(|e| e <= p0_slice.len())
                        && s0.checked_add(n).is_some_and(|e| e <= p0_slice.len())
                    {
                        p0_slice.copy_within(s0..s0 + n, d0);
                        true
                    } else {
                        let d1 = d.wrapping_sub(p1_base);
                        let s1 = s.wrapping_sub(p1_base);
                        if !p1_slice.is_empty()
                            && d1.checked_add(n).is_some_and(|e| e <= p1_slice.len())
                            && s1.checked_add(n).is_some_and(|e| e <= p1_slice.len())
                        {
                            p1_slice.copy_within(s1..s1 + n, d1);
                            true
                        } else {
                            false
                        }
                    }
                }
            } else {
                false
            };
            if fast_done {
                None
            } else {
                Some(InnerExit::MemCopy {
                    dst_mem: 0,
                    src_mem: 0,
                    dst: d_raw,
                    src: s_raw,
                    len: n_raw,
                    src_off,
                })
            }
        }
        RegOp::MemFill0 {
            dst,
            val,
            len,
            src_off,
        } => {
            let d_raw = regs[dst as usize];
            let v_raw = regs[val as usize];
            let n_raw = regs[len as usize];
            #[cfg(test)]
            let allow_fast = !has_bulk_cancel_hook && n_raw <= 4096;
            #[cfg(not(test))]
            let allow_fast = n_raw <= 4096;
            let fast_done = if allow_fast
                && let (Ok(d), Ok(n)) = (usize::try_from(d_raw), usize::try_from(n_raw))
            {
                if DENSE {
                    if let Some(sub) = d.checked_add(n).and_then(|e| p0_slice.get_mut(d..e)) {
                        sub.fill(v_raw as u8);
                        true
                    } else {
                        false
                    }
                } else {
                    let d0 = d.wrapping_sub(p0_base);
                    if !p0_slice.is_empty()
                        && let Some(sub) = d0.checked_add(n).and_then(|e| p0_slice.get_mut(d0..e))
                    {
                        sub.fill(v_raw as u8);
                        true
                    } else {
                        let d1 = d.wrapping_sub(p1_base);
                        if !p1_slice.is_empty()
                            && let Some(sub) =
                                d1.checked_add(n).and_then(|e| p1_slice.get_mut(d1..e))
                        {
                            sub.fill(v_raw as u8);
                            true
                        } else {
                            false
                        }
                    }
                }
            } else {
                false
            };
            if fast_done {
                None
            } else {
                Some(InnerExit::MemFill {
                    mem: 0,
                    dst: d_raw,
                    val: v_raw,
                    len: n_raw,
                    src_off,
                })
            }
        }
        RegOp::MemBulkGen {
            kind,
            src_off,
            dst,
            src_or_val,
            len,
            arg_idx,
        } => {
            let arg = cur_func.bulk_args[arg_idx as usize];
            Some(match kind {
                0 => InnerExit::MemCopy {
                    dst_mem: arg.dst_mem,
                    src_mem: arg.src_mem,
                    dst: regs[dst as usize],
                    src: regs[src_or_val as usize],
                    len: regs[len as usize],
                    src_off,
                },
                1 => InnerExit::MemFill {
                    mem: arg.dst_mem,
                    dst: regs[dst as usize],
                    val: regs[src_or_val as usize],
                    len: regs[len as usize],
                    src_off,
                },
                2 => InnerExit::MemInit {
                    mem: arg.dst_mem,
                    seg: arg.src_mem,
                    dst: regs[dst as usize],
                    src: regs[src_or_val as usize],
                    len: regs[len as usize],
                    src_off,
                },
                3 => InnerExit::DataDrop { seg: arg.dst_mem },
                4 => InnerExit::TableInit {
                    table: arg.dst_mem,
                    seg: arg.src_mem,
                    dst: regs[dst as usize],
                    src: regs[src_or_val as usize],
                    len: regs[len as usize],
                    src_off,
                },
                5 => InnerExit::ElemDrop { seg: arg.dst_mem },
                _ => InnerExit::TableCopy {
                    dst_table: arg.dst_mem,
                    src_table: arg.src_mem,
                    dst: regs[dst as usize],
                    src: regs[src_or_val as usize],
                    len: regs[len as usize],
                    src_off,
                },
            })
        }
        RegOp::TableSize { dst, table } => Some(InnerExit::TableSize { dst, table }),
        _ => unreachable!(),
    }
}
