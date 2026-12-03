//! AArch64 linear-scan register allocator & internal Wasm ABI layout.
//!
//! Register partition:
//! - Pinned:
//!   - `SP`: 16-byte aligned native stack pointer
//!   - `FP` (`X29`), `LR` (`X30`): frame & link registers
//!   - `X28`: `Ctx*`
//!   - `X27`: `mem_base`
//!   - `X26`: `mem_len`
//!   - `X25`: optional pinned hottest scalar global
//! - Scratch (never allocated):
//!   - `X16`: primary scratch & trap status return (`W16`: `0`=ok, `1..=22`=trap)
//!   - `X17`: secondary scratch & parallel-move cycle break
//!   - `X24`: tertiary scratch (memory-to-memory move temporary & wide offset materialization)
//!   - `V30`, `V31`: FP/V128 scratch registers
//! - Allocatable GP (21 regs!):
//!   - Caller-saved (16): `X0..X15`
//!   - Callee-saved (5): `X19..X23`
//! - Allocatable FP/V128 (30 regs!):
//!   - Caller-saved (22): `V0..V7`, `V16..V29`
//!   - Callee-saved (8): `V8..V15` (full 128-bit saved in internal Wasm convention!)

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::asm::{Reg, VReg};
use crate::x64::ir::{
    FloatBinOp, IntBinOp, IrFunc, Op, SimdLaneKind, Term, Ty, Val, ValRange, ValRefKind,
};
use crate::x64::module::GC_EXT_I31_TAG_HI;
use crate::x64::module::{
    CompileBudget, MAX_FRAME_BYTES, MAX_LIVENESS_BYTES, MAX_LIVENESS_WORK_UNITS,
};
#[derive(Debug)]
pub struct SafepointPlan {
    pub block_id: u32,
    pub inst_idx: u32,
    pub gc_slots: Vec<i32>,
    pub ext_slots: Vec<i32>,
    /// Non-walked GP registers (`X0..X15`, `X25..X27`, or any GP in non-store mode) holding
    /// live `GcRef`s at an inline bump-alloc safepoint; spilled/reloaded on the cold GC stub.
    pub gc_regs: Vec<Reg>,
    /// Non-walked GP registers holding live `ExternRef`s at an inline bump-alloc safepoint;
    /// spilled/reloaded on the cold GC stub.
    pub ext_regs: Vec<Reg>,
    pub live_callee_mask: u8,
    pub pushed_callee_mask: u8,
}

pub const CALL_GP_ARGS: [Reg; 8] = [
    Reg::X0,
    Reg::X1,
    Reg::X2,
    Reg::X3,
    Reg::X4,
    Reg::X5,
    Reg::X6,
    Reg::X7,
];
pub const CALL_FP_ARGS: [VReg; 8] = [
    VReg::V0,
    VReg::V1,
    VReg::V2,
    VReg::V3,
    VReg::V4,
    VReg::V5,
    VReg::V6,
    VReg::V7,
];

pub const GP_ALLOC: [Reg; 21] = [
    Reg::X0,
    Reg::X1,
    Reg::X2,
    Reg::X3,
    Reg::X4,
    Reg::X5,
    Reg::X6,
    Reg::X7,
    Reg::X8,
    Reg::X9,
    Reg::X10,
    Reg::X11,
    Reg::X12,
    Reg::X13,
    Reg::X14,
    Reg::X15,
    Reg::X19,
    Reg::X20,
    Reg::X21,
    Reg::X22,
    Reg::X23,
];

pub const FP_ALLOC: [VReg; 30] = [
    VReg::V0,
    VReg::V1,
    VReg::V2,
    VReg::V3,
    VReg::V4,
    VReg::V5,
    VReg::V6,
    VReg::V7,
    VReg::V16,
    VReg::V17,
    VReg::V18,
    VReg::V19,
    VReg::V20,
    VReg::V21,
    VReg::V22,
    VReg::V23,
    VReg::V24,
    VReg::V25,
    VReg::V26,
    VReg::V27,
    VReg::V28,
    VReg::V29,
    VReg::V8,
    VReg::V9,
    VReg::V10,
    VReg::V11,
    VReg::V12,
    VReg::V13,
    VReg::V14,
    VReg::V15,
];

/// Mask of caller-saved GP regs (`X0..X15`).
pub const MASK_GP_CALLER: u32 = 0x0000_ffff;
/// Mask of extra reclaimed callee-saved GP regs (`X25..X27`, not walked by `X19..X23` GC mask).
const MASK_GP_EXTRA_CALLEE: u32 = (1 << 25) | (1 << 26) | (1 << 27);
/// Mask of all GP regs that are NOT in the `StoreCdylib` stack-walked callee-saved set (`X19..X23`).
const MASK_GP_NON_WALKED: u32 = MASK_GP_CALLER | MASK_GP_EXTRA_CALLEE;
/// Mask of caller-saved FP regs (`V0..V7`, `V16..V29`).
pub const MASK_FP_CALLER: u32 = 0x3fff_00ff;

/// Constant that can be rematerialized directly into a scratch GP register without occupying
/// a register or stack spill slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum A64RematConst {
    I32(i32),
    I64(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum A64Loc {
    Gp(Reg),
    Fp(VReg),
    Spill(i32),
    Remat(A64RematConst),
    RematAddr {
        base_val: Val,
        base_reg: Reg,
        disp: i32,
        is64: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum A64AbiSlot {
    Gp(Reg),
    Fp(VReg),
    Stack(i32),
}

pub struct A64AbiLayout {
    pub slots: Vec<A64AbiSlot>,
    pub stack_bytes: i32,
}

fn align_i32(v: i32, align: i32) -> Result<i32, String> {
    let m = align - 1;
    v.checked_add(m)
        .map(|x| x & !m)
        .ok_or_else(|| "aarch64: frame offset overflow".to_string())
}

pub fn layout_args(tys: &[Ty]) -> Result<A64AbiLayout, String> {
    let mut slots = Vec::with_capacity(tys.len());
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for &ty in tys {
        if ty.is_fp() {
            if nf < CALL_FP_ARGS.len() {
                slots.push(A64AbiSlot::Fp(CALL_FP_ARGS[nf]));
                nf += 1;
            } else {
                let (sz, al) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = align_i32(off, al)?;
                slots.push(A64AbiSlot::Stack(off));
                off = off.checked_add(sz).ok_or("aarch64: arg stack overflow")?;
            }
        } else if ng < CALL_GP_ARGS.len() {
            slots.push(A64AbiSlot::Gp(CALL_GP_ARGS[ng]));
            ng += 1;
        } else {
            off = align_i32(off, 8)?;
            slots.push(A64AbiSlot::Stack(off));
            off = off.checked_add(8).ok_or("aarch64: arg stack overflow")?;
        }
    }
    Ok(A64AbiLayout {
        slots,
        stack_bytes: align_i32(off, 16)?,
    })
}

fn layout_tys_stack_bytes(tys: &[Ty]) -> Result<i32, String> {
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for &ty in tys {
        if ty.is_fp() {
            if nf < CALL_FP_ARGS.len() {
                nf += 1;
            } else {
                let (sz, al) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = align_i32(off, al)?;
                off = off.checked_add(sz).ok_or("aarch64: arg stack overflow")?;
            }
        } else if ng < CALL_GP_ARGS.len() {
            ng += 1;
        } else {
            off = align_i32(off, 8)?;
            off = off.checked_add(8).ok_or("aarch64: arg stack overflow")?;
        }
    }
    align_i32(off, 16)
}

fn layout_vals_stack_bytes(ir: &IrFunc, vals: &[Val]) -> Result<i32, String> {
    let (mut ng, mut nf, mut off) = (0usize, 0usize, 0i32);
    for &v in vals {
        let ty = ir.val_tys[v.0 as usize];
        if ty.is_fp() {
            if nf < CALL_FP_ARGS.len() {
                nf += 1;
            } else {
                let (sz, al) = if ty == Ty::V128 { (16, 16) } else { (8, 8) };
                off = align_i32(off, al)?;
                off = off.checked_add(sz).ok_or("aarch64: arg stack overflow")?;
            }
        } else if ng < CALL_GP_ARGS.len() {
            ng += 1;
        } else {
            off = align_i32(off, 8)?;
            off = off.checked_add(8).ok_or("aarch64: arg stack overflow")?;
        }
    }
    align_i32(off, 16)
}

pub fn layout_rets(tys: &[Ty]) -> Result<A64AbiLayout, String> {
    layout_args(tys)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct A64AllocConfig {
    pub host_ro_mask: u64,
    pub optimize_for_size: bool,
    pub is_store: bool,
    pub n_imports: usize,
    /// Reclaim `X25` (`PINNED_GLOB_REG`) as an extra callee-saved GP when no global is pinned.
    pub allow_x25: bool,
    /// Reclaim `X26` (`MEM_LEN_REG`) as an extra callee-saved GP when memory0 has fixed size
    /// (`x26_fixed_mem == true`) or no linear memory exists (leaf functions).
    pub allow_x26: bool,
    /// Reclaim `X27` (`MEM_BASE_REG`) as an extra callee-saved GP in leaf functions with no linear memory.
    pub allow_x27: bool,
    /// True when `allow_x26` is justified by `fixed_mem_bytes.is_some()` (non-store), making `X26`
    /// safe across calls too.
    pub x26_fixed_mem: bool,
    /// True when native `StoreCdylib` fuel metering (`STORE_OFF_FUEL`) is enabled.
    pub consume_fuel: bool,
}

pub struct A64AllocResult {
    pub cached_host_ro: Option<u32>,
    pub optimize_for_size: bool,
    pub locs: Vec<A64Loc>,
    pub block_order: Vec<u32>,
    pub used_callee_gp: Vec<Reg>,
    pub used_callee_fp: Vec<VReg>,
    pub saved_gp_base: i32,
    pub saved_fp_base: i32,
    /// Offset of saved `(FP, LR)` pair when `has_calls` (always `frame_size - 16` so caller's
    /// saved LR sits at `[sp_caller - 8]`, matching the GC stack-walker frame convention).
    pub saved_fp_lr_off: i32,
    pub ret_buf_off: i32,
    pub saved_ret_ptr_off: Option<i32>,
    /// Frame slot (`[sp + off]`) saving caller's `X28` (`Ctx*`) across cross-module/indirect calls in `StoreCdylib`.
    pub store_saved_ctx_off: Option<i32>,
    /// 16-byte aligned stack buffer offset (`[sp + cont_buf_off]`) for `HELPER_STORE_CONT_OP`
    /// payload transfers (`0` when this function contains no stack-switching ops).
    pub cont_buf_off: i32,
    /// 16-byte aligned byte size of the continuation payload buffer (`0` when unused).
    pub cont_buf_bytes: i32,
    pub frame_size: i32,
    pub has_calls: bool,
    /// Sorted by `(block_id, inst_idx)` precise GC safepoint root plans (empty when `!ir.uses_gc`).
    pub safepoints: Vec<SafepointPlan>,
}

impl A64AllocResult {
    /// Looks up the precise GC safepoint plan for `(block_id, inst_idx)` (`u32::MAX` for terminator).
    pub fn safepoint_for(&self, block_id: u32, inst_idx: u32) -> Option<&SafepointPlan> {
        self.safepoints
            .binary_search_by_key(&(block_id, inst_idx), |sp| (sp.block_id, sp.inst_idx))
            .ok()
            .map(|i| &self.safepoints[i])
    }
}

#[derive(Clone, Copy)]
struct Interval {
    seg_off: u32,
    seg_len: u32,
    traced: bool,
    val: u32,
    start: u32,
    end: u32,
    ty: Ty,
    clob_gp: u32,
    clob_fp: u32,
    score: u64,
    remat: Option<A64RematConst>,
    remat_addr: Option<(u32, i32, bool)>,
    remat_hoisted: bool,
}

#[derive(Clone, Copy)]
struct ActiveEntry {
    end: u32,
    seg_off: u32,
    seg_len: u32,
    reg_idx: usize,
    val: u32,
    start: u32,
    score: u64,
    remat: Option<A64RematConst>,
    remat_addr: Option<(u32, i32, bool)>,
    pinned_by_remat: bool,
}

#[inline]
fn segs_overlap(a: &[(u32, u32)], b: &[(u32, u32)]) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (as_, ae) = a[i];
        let (bs, be) = b[j];
        if as_ < be && bs < ae {
            return true;
        }
        if ae <= be {
            i += 1;
        } else {
            j += 1;
        }
    }
    false
}

#[inline]
fn active_overlaps_iv(a: &ActiveEntry, iv: &Interval, pool: &[(u32, u32)]) -> bool {
    if a.end <= iv.start || iv.end <= a.start {
        return false;
    }
    if a.seg_len == 0 && iv.seg_len == 0 {
        return true;
    }
    let a_single = [(a.start, a.end)];
    let b_single = [(iv.start, iv.end)];
    let sa = if a.seg_len == 0 {
        &a_single[..]
    } else {
        let off = a.seg_off as usize;
        &pool[off..off + a.seg_len as usize]
    };
    let sb = if iv.seg_len == 0 {
        &b_single[..]
    } else {
        let off = iv.seg_off as usize;
        &pool[off..off + iv.seg_len as usize]
    };
    segs_overlap(sa, sb)
}

const GP_CALLER_COUNT: usize = 16;

// During the register scans, spills are assigned values without a physical slot yet.
const PENDING_SPILL: i32 = -1;

#[derive(Default)]
struct SpillColor {
    end: u32,
    offset: i32,
    traced: bool,
    width: i32,
    // Empty for a single contiguous live range. Once a color has holes, keep a
    // disjoint set of exact segments so checking a hole never scans its history.
    occupied: BTreeMap<u32, u32>,
}

impl SpillColor {
    fn fits(&self, start: u32, ranges: &[(u32, u32)]) -> bool {
        // Of the disjoint occupied ranges, only the one starting last before
        // the candidate's end needs to be checked for overlap.
        self.end <= start
            || (!self.occupied.is_empty()
                && ranges.iter().all(|&(start, end)| {
                    self.occupied
                        .range(..end)
                        .next_back()
                        .is_none_or(|(_, &prev_end)| prev_end <= start)
                }))
    }

    fn occupy(&mut self, iv: &Interval, ranges: &[(u32, u32)]) {
        if self.end <= iv.start {
            self.occupied.clear();
        } else {
            // A long-lived color may lend the same hole to many short-lived
            // values. Retire their segments as the scan moves past them.
            while self
                .occupied
                .first_key_value()
                .is_some_and(|(_, &end)| end <= iv.start)
            {
                self.occupied.pop_first();
            }
        }
        if iv.seg_len != 0 || !self.occupied.is_empty() {
            self.occupied.extend(ranges.iter().copied());
        }
        self.end = self.end.max(iv.end);
    }
}

fn color_spills(
    spills: &mut [&Interval],
    pool: &[(u32, u32)],
    hint_peers: &[[u32; 4]],
    locs: &mut [A64Loc],
    budget: Option<&CompileBudget>,
) -> Result<i32, String> {
    spills.sort_unstable_by_key(|iv| (iv.start, iv.end, iv.val));
    let mut heaps = [BinaryHeap::new(), BinaryHeap::new(), BinaryHeap::new()];
    let mut colors: Vec<SpillColor> = Vec::new();
    let mut bytes = 0;
    for (idx, &iv) in spills.iter().enumerate() {
        if let Some(budget) = budget
            && ((idx & 4095) == 0 || iv.seg_len >= 256)
        {
            budget.check_deadline()?;
        }
        // Keep traced roots, scalars and vectors in separate color classes.
        let vector = iv.ty == Ty::V128;
        let width = if vector { 16 } else { 8 };
        let heap: &mut BinaryHeap<Reverse<(u32, usize)>> =
            &mut heaps[if iv.traced { 2 } else { usize::from(vector) }];
        let single = [(iv.start, iv.end)];
        let ranges = if iv.seg_len == 0 {
            &single[..]
        } else {
            &pool[iv.seg_off as usize..][..iv.seg_len as usize]
        };
        // A temporary color uses -2 and below, distinct from pending spills and
        // the default location of values in unreachable blocks.
        let peer = hint_peers[iv.val as usize].iter().find_map(|&peer| {
            if peer != u32::MAX
                && let A64Loc::Spill(id) = locs[peer as usize]
                && id < PENDING_SPILL
            {
                let color = (-2 - id) as usize;
                if colors[color].traced == iv.traced
                    && colors[color].width == width
                    && colors[color].fits(iv.start, ranges)
                {
                    return Some(color);
                }
            }
            None
        });
        // An update can leave old heap entries behind. Each stale entry is
        // removed at most once and the first current entry is the earliest end.
        while let Some(&Reverse((end, color))) = heap.peek() {
            if colors[color].end == end {
                break;
            }
            heap.pop();
        }
        let earliest = heap.peek().copied();
        let reuse = peer
            .or_else(|| {
                earliest
                    .filter(|&Reverse((end, _))| end <= iv.start)
                    .map(|Reverse((_, color))| color)
            })
            .or_else(|| {
                // Sample a bounded prefix of the active heap. Segment queries
                // use a predecessor lookup even for colors with many occupants.
                heap.as_slice()
                    .iter()
                    .take(16)
                    .map(|&Reverse((_, color))| color)
                    .find(|&color| colors[color].fits(iv.start, ranges))
            });
        let color = if let Some(color) = reuse {
            color
        } else {
            bytes += width;
            if bytes > MAX_FRAME_BYTES {
                return Err(format!(
                    "aarch64: spill area ({bytes} B) exceeds frame cap {MAX_FRAME_BYTES} B"
                ));
            }
            let color = colors.len();
            colors.push(SpillColor {
                width,
                traced: iv.traced,
                ..SpillColor::default()
            });
            color
        };
        let slot = &mut colors[color];
        let old_end = slot.end;
        slot.occupy(iv, ranges);
        if reuse.is_none() || slot.end != old_end {
            let entry = Reverse((slot.end, color));
            if earliest == Some(Reverse((old_end, color))) {
                *heap.peek_mut().unwrap() = entry;
            } else {
                heap.push(entry);
            }
        }
        locs[iv.val as usize] = A64Loc::Spill(-2 - color as i32);
    }

    // Assign aligned offsets before ranking slots by access frequency.
    let mut offset = 0;
    for width in [16, 8] {
        for slot in colors.iter_mut().filter(|slot| slot.width == width) {
            slot.offset = offset;
            offset += width;
        }
    }
    for iv in spills {
        let loc = &mut locs[iv.val as usize];
        if let A64Loc::Spill(id) = *loc {
            *loc = A64Loc::Spill(colors[(-2 - id) as usize].offset);
        }
    }
    Ok(bytes)
}

#[derive(Clone, Copy, Default)]
struct SpillSlot {
    first: usize,
    weight: u64,
    width: i32,
    offset: i32,
}

fn pack_spill_slots(
    spills: &[&Interval],
    locs: &mut [A64Loc],
    val_weight: &[u32],
    spill_bytes: i32,
    budget: Option<&CompileBudget>,
) -> Result<i32, String> {
    if spill_bytes == 0 {
        return Ok(0);
    }
    let mut slots = vec![SpillSlot::default(); spill_bytes as usize / 8];
    for (idx, &iv) in spills.iter().enumerate() {
        if let Some(budget) = budget
            && (idx & 4095) == 0
        {
            budget.check_deadline()?;
        }
        let vi = iv.val as usize;
        if let A64Loc::Spill(off) = locs[vi] {
            let slot = &mut slots[off as usize / 8];
            if slot.width == 0 {
                slot.first = idx;
            }
            slot.width = if iv.ty == Ty::V128 { 16 } else { 8 };
            // Count definitions and uses with their block weights. The register
            // eviction score also divides by lifetime, which is irrelevant here.
            slot.weight += u64::from(val_weight[vi]);
        }
    }
    let mut order: Vec<_> = (0..slots.len()).filter(|&i| slots[i].width != 0).collect();
    // Break ties deterministically by first occupant in scan order.
    order.sort_unstable_by_key(|&i| (Reverse(slots[i].weight), slots[i].first));
    if let Some(budget) = budget {
        budget.check_deadline()?;
    }
    // A vector can leave an 8-byte alignment gap for the next scalar. With
    // an odd scalar count, keep the coldest scalar paired with the frame tail
    // so that packing never increases the size of the spill area.
    if order.iter().filter(|&&i| slots[i].width == 8).count() % 2 == 1
        && let Some(last_scalar) = order.iter().rposition(|&i| slots[i].width == 8)
    {
        order[last_scalar..].rotate_left(1);
    }
    let mut end = 0;
    let mut gap = None;
    for i in order {
        let slot = &mut slots[i];
        if slot.width == 16 && end & 15 != 0 {
            gap = Some(end);
            end += 8;
        }
        slot.offset = if let Some(off) = gap.take_if(|_| slot.width == 8) {
            off
        } else {
            let off = end;
            end += slot.width;
            off
        };
    }
    for iv in spills {
        if let A64Loc::Spill(off) = &mut locs[iv.val as usize] {
            *off = slots[*off as usize / 8].offset;
        }
    }
    debug_assert!(end <= spill_bytes);
    Ok(end)
}

/// Reusable per-worker scratch buffers for [`allocate_with_config_and_scratch`], eliminating
/// per-function CFG, liveness, interval, and hint heap allocations across functions.
#[derive(Default)]
pub struct A64RegAllocScratch {
    succ_offs: Vec<u32>,
    succ_data: Vec<u32>,
    succ_seen: Vec<u32>,
    visited: Vec<bool>,
    post: Vec<u32>,
    dfs: Vec<(u32, usize)>,
    rpo_pos: Vec<u32>,
    is_trap_blk: Vec<bool>,
    has_call_blk: Vec<bool>,
    has_store_blk: Vec<bool>,
    has_unchecked_mem_blk: Vec<bool>,
    placed: Vec<bool>,
    ord_of: Vec<u32>,
    block_start: Vec<u32>,
    block_end: Vec<u32>,
    def_pos: Vec<u32>,
    def_block: Vec<u32>,
    cross_block: Vec<bool>,
    last_use: Vec<u32>,
    val_remat: Vec<Option<A64RematConst>>,
    val_remat_addr: Vec<Option<(u32, i32, bool)>>,
    clobbers: Vec<(u32, u32, u32)>,
    slp_bcast_avoid_v0: Vec<u32>,
    gc_safepoint_pos: Vec<u32>,
    gc_call_safepoint_pos: Vec<u32>,
    gc_safepoint_blocks: Vec<bool>,
    cb_id: Vec<u32>,
    cb_vals: Vec<u32>,
    iv_start: Vec<u32>,
    cb_segments: Vec<Vec<(u32, u32)>>,
    block_last: Vec<u32>,
    live_use: Vec<u64>,
    live_def: Vec<u64>,
    live_in: Vec<u64>,
    live_out: Vec<u64>,
    loop_depth: Vec<u8>,
    rpo_pred_counts: Vec<u32>,
    rpo_pred_offs: Vec<u32>,
    rpo_pred_data: Vec<u32>,
    backedges: Vec<(u32, u32)>,
    rpo_depth: Vec<u8>,
    loop_seen: Vec<u32>,
    loop_wl: Vec<u32>,
    val_weight: Vec<u32>,
    val_non_trap: Vec<bool>,
    max_use_loop_depth: Vec<u8>,
    hint_gp: Vec<Option<Reg>>,
    hint_fp: Vec<Option<VReg>>,
    hint_peers: Vec<[u32; 4]>,
    first_edge_arg: Vec<u32>,
    val_clob_gp: Vec<u32>,
    val_clob_fp: Vec<u32>,
    val_iv_span: Vec<(u32, u32, u32)>,
    segs_pool: Vec<(u32, u32)>,
    gp_ivs: Vec<Interval>,
    fp_ivs: Vec<Interval>,
    assigned: Vec<bool>,
    active_gp: Vec<ActiveEntry>,
    active_fp: Vec<ActiveEntry>,
    gc_live_stamp: Vec<u32>,
    gc_live_vals: Vec<u32>,
}

const SCRATCH_RECYCLE_CAP: usize = 4096;

#[inline]
fn reset_fill<T: Copy>(v: &mut Vec<T>, len: usize, fill: T) {
    v.clear();
    if v.capacity() > 16_384 && len <= SCRATCH_RECYCLE_CAP {
        v.shrink_to(SCRATCH_RECYCLE_CAP);
    }
    v.resize(len, fill);
}

#[inline]
fn reset_clear<T>(v: &mut Vec<T>) {
    v.clear();
    if v.capacity() > 16_384 {
        v.shrink_to(SCRATCH_RECYCLE_CAP);
    }
}

pub fn allocate(ir: &IrFunc, budget: Option<&CompileBudget>) -> Result<A64AllocResult, String> {
    allocate_with_config(ir, A64AllocConfig::default(), budget)
}

pub fn allocate_with_config(
    ir: &IrFunc,
    cfg: A64AllocConfig,
    budget: Option<&CompileBudget>,
) -> Result<A64AllocResult, String> {
    let mut scratch = A64RegAllocScratch::default();
    allocate_with_config_and_scratch(ir, cfg, budget, &mut scratch)
}

/// Same as [`allocate_with_config`], reusing worker-local [`A64RegAllocScratch`] buffers
/// across functions.
pub fn allocate_with_config_and_scratch(
    ir: &IrFunc,
    cfg: A64AllocConfig,
    budget: Option<&CompileBudget>,
    scratch: &mut A64RegAllocScratch,
) -> Result<A64AllocResult, String> {
    allocate_with_config_pgo_and_scratch(ir, cfg, None, budget, scratch)
}

/// Same as [`allocate_with_config_and_scratch`], additionally guiding hot/cold block placement
/// with `WTPGO2` edge weights when `pgo` is supplied.
pub fn allocate_with_config_pgo_and_scratch(
    ir: &IrFunc,
    cfg: A64AllocConfig,
    pgo: Option<&crate::pgo::PgoProfile>,
    budget: Option<&CompileBudget>,
    scratch: &mut A64RegAllocScratch,
) -> Result<A64AllocResult, String> {
    let n_blocks = ir.blocks.len();
    let n_vals = ir.val_tys.len();

    // 1. RPO over reachable blocks + 2-pass hot-fallthrough trace layout (sinking cold trap/abort
    //    blocks to the tail and linearizing single-pred triangle `if` diamonds) using flat CSR
    //    successor arrays in `scratch`.
    reset_fill(&mut scratch.succ_seen, n_blocks, u32::MAX);
    reset_clear(&mut scratch.succ_offs);
    reset_clear(&mut scratch.succ_data);
    scratch.succ_offs.reserve(n_blocks + 1);
    scratch.succ_offs.push(0);
    for (bi, bb) in ir.blocks.iter().enumerate() {
        let stamp = bi as u32;
        let mut push_succ = |sid: u32| {
            let su = sid as usize;
            if scratch.succ_seen[su] != stamp {
                scratch.succ_seen[su] = stamp;
                scratch.succ_data.push(sid);
            }
        };
        match bb.term {
            Term::Jump { target, .. } => push_succ(target.0),
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => {
                push_succ(then_bb.0);
                push_succ(else_bb.0);
            }
            Term::BrTable { table_idx, .. } => {
                for &(t, _) in &ir.br_tables[table_idx as usize].unique_edges {
                    push_succ(t.0);
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                push_succ(ok_bb.0);
                push_succ(catch_bb.0);
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
        scratch.succ_offs.push(scratch.succ_data.len() as u32);
    }
    let succ_offs = &scratch.succ_offs;
    let succ_data = &scratch.succ_data;
    let succs_of = |b: usize| -> &[u32] {
        let s = succ_offs[b] as usize;
        let e = succ_offs[b + 1] as usize;
        &succ_data[s..e]
    };

    reset_fill(&mut scratch.visited, n_blocks, false);
    reset_clear(&mut scratch.post);
    scratch.post.reserve(n_blocks);
    reset_clear(&mut scratch.dfs);
    scratch.dfs.push((0u32, 0usize));
    scratch.visited[0] = true;
    while let Some((b, si)) = scratch.dfs.last_mut() {
        let cur = *b as usize;
        let row = succs_of(cur);
        if *si < row.len() {
            let nxt = row[*si];
            *si += 1;
            if !scratch.visited[nxt as usize] {
                scratch.visited[nxt as usize] = true;
                scratch.dfs.push((nxt, 0));
            }
        } else {
            scratch.post.push(*b);
            scratch.dfs.pop();
        }
    }
    scratch.post.reverse();
    let post = &scratch.post;
    reset_fill(&mut scratch.rpo_pos, n_blocks, u32::MAX);
    let rpo_pos = &mut scratch.rpo_pos;
    for (ri, &b) in post.iter().enumerate() {
        rpo_pos[b as usize] = ri as u32;
    }

    // Cold trap/unreachable block identification + hotness metadata for trace layout.
    reset_fill(&mut scratch.is_trap_blk, n_blocks, false);
    reset_fill(&mut scratch.has_call_blk, n_blocks, false);
    reset_fill(&mut scratch.has_store_blk, n_blocks, false);
    reset_fill(&mut scratch.has_unchecked_mem_blk, n_blocks, false);
    let is_trap_blk = &mut scratch.is_trap_blk;
    let has_call_blk = &mut scratch.has_call_blk;
    let has_store_blk = &mut scratch.has_store_blk;
    let has_unchecked_mem_blk = &mut scratch.has_unchecked_mem_blk;
    for &b in post {
        let bu = b as usize;
        let bb = &ir.blocks[bu];
        let mut trap = matches!(bb.term, Term::Unreachable | Term::ThrowActive);
        if matches!(
            bb.term,
            Term::CallCatch { .. } | Term::CallIndirectCatch { .. }
        ) {
            has_call_blk[bu] = true;
        }
        for inst in &bb.insts {
            match inst.op {
                Op::Trap(_) | Op::MemGrow(_) | Op::MemGrowIdx { .. } | Op::TableGrow { .. } => {
                    trap = true;
                }
                Op::Call { .. } | Op::CallIndirect { .. } => {
                    has_call_blk[bu] = true;
                }
                op if op.is_cont_call() => {
                    has_call_blk[bu] = true;
                }
                Op::Store { checked, .. } => {
                    has_store_blk[bu] = true;
                    if !checked {
                        has_unchecked_mem_blk[bu] = true;
                    }
                }
                Op::StoreScaled { .. } => {
                    has_store_blk[bu] = true;
                }
                Op::Load { checked: false, .. } => {
                    has_unchecked_mem_blk[bu] = true;
                }
                _ => {}
            }
        }
        is_trap_blk[bu] = trap;
    }
    for &b in post.iter().rev() {
        let bu = b as usize;
        if b == 0 || is_trap_blk[bu] {
            continue;
        }
        let row = succs_of(bu);
        if !row.is_empty() && row.iter().all(|&s| is_trap_blk[s as usize]) {
            is_trap_blk[bu] = true;
        }
    }

    let func_bi = ir.func_index.saturating_sub(cfg.n_imports) as u32;
    let pgo_edges = pgo.filter(|p| p.has_func_edges(func_bi));
    let cand_score = |cand: u32, placed: &[bool]| -> i32 {
        let cu = cand as usize;
        let mut s = 0i32;
        if is_trap_blk[cu] {
            s += 1000;
        } else if pgo_edges.is_some_and(|p| p.is_cold_edge_site(func_bi, cand)) {
            s += 400;
        }
        let cbb = &ir.blocks[cu];
        let backedges_to_placed_hdr = succs_of(cu)
            .iter()
            .any(|&x| placed[x as usize] && ir.blocks[x as usize].is_loop_header);
        if cbb.is_loop_header || backedges_to_placed_hdr {
            s -= 100;
        }
        if has_call_blk[cu] {
            s += 40;
        }
        if has_store_blk[cu] {
            s += 20;
        }
        if !cbb.is_loop_header && cbb.insts.len() > 4 {
            s += 10;
        }
        let mut unchecked = has_unchecked_mem_blk[cu];
        if !unchecked
            && cbb.insts.is_empty()
            && let Term::CmpBranch { then_bb, .. } | Term::BranchIf { then_bb, .. } = cbb.term
        {
            unchecked = has_unchecked_mem_blk[then_bb.0 as usize];
        }
        if unchecked {
            s += 15;
        }
        s
    };

    let mut block_order = Vec::with_capacity(post.len());
    reset_fill(&mut scratch.placed, n_blocks, false);
    let placed = &mut scratch.placed;
    for pass in 0..2 {
        for &seed in post {
            if placed[seed as usize] {
                continue;
            }
            if pass == 0
                && seed != 0
                && (is_trap_blk[seed as usize]
                    || pgo_edges.is_some_and(|p| p.is_cold_edge_site(func_bi, seed)))
            {
                continue;
            }
            let mut cur = seed;
            loop {
                placed[cur as usize] = true;
                block_order.push(cur);
                let next = match ir.blocks[cur as usize].term {
                    Term::Jump { target, .. } => (!placed[target.0 as usize]
                        && (pass == 1 || !is_trap_blk[target.0 as usize]))
                        .then_some(target.0),
                    Term::BranchIf {
                        then_bb, else_bb, ..
                    }
                    | Term::CmpBranch {
                        then_bb, else_bb, ..
                    } => {
                        let t_ok = !placed[then_bb.0 as usize];
                        let e_ok = !placed[else_bb.0 as usize] && else_bb != then_bb;
                        match (t_ok, e_ok) {
                            (true, true) => {
                                let mut ts = cand_score(then_bb.0, placed);
                                let mut es = cand_score(else_bb.0, placed);
                                if let Some(p) = pgo_edges
                                    && let Some(prefer_then) =
                                        p.preferred_branch_succ(func_bi, cur, then_bb.0, else_bb.0)
                                {
                                    if prefer_then {
                                        ts -= 600;
                                    } else {
                                        es -= 600;
                                    }
                                }
                                let resolve_merge = |b: u32| -> u32 {
                                    let bb = &ir.blocks[b as usize];
                                    if bb.params.is_empty()
                                        && bb.insts.is_empty()
                                        && let Term::Jump { target, .. } = bb.term
                                    {
                                        target.0
                                    } else {
                                        b
                                    }
                                };
                                let is_tri = |arm: u32, merge: u32| -> bool {
                                    let eff_merge = resolve_merge(merge);
                                    !is_trap_blk[arm as usize]
                                        && !has_call_blk[arm as usize]
                                        && !ir.blocks[arm as usize].is_loop_header
                                        && ir.blocks[arm as usize].preds == 1
                                        && matches!(
                                            ir.blocks[arm as usize].term,
                                            Term::Jump { target, .. }
                                                if target.0 == merge || target.0 == eff_merge
                                        )
                                };
                                if is_tri(then_bb.0, else_bb.0) {
                                    ts -= 150;
                                } else if is_tri(else_bb.0, then_bb.0) {
                                    es -= 150;
                                }
                                let best = if (ts, rpo_pos[then_bb.0 as usize])
                                    <= (es, rpo_pos[else_bb.0 as usize])
                                {
                                    then_bb.0
                                } else {
                                    else_bb.0
                                };
                                (pass == 1 || !is_trap_blk[best as usize]).then_some(best)
                            }
                            (true, false) => {
                                (pass == 1 || !is_trap_blk[then_bb.0 as usize]).then_some(then_bb.0)
                            }
                            (false, true) => {
                                (pass == 1 || !is_trap_blk[else_bb.0 as usize]).then_some(else_bb.0)
                            }
                            (false, false) => None,
                        }
                    }
                    Term::CallCatch { ok_bb, .. } | Term::CallIndirectCatch { ok_bb, .. } => {
                        (!placed[ok_bb.0 as usize] && (pass == 1 || !is_trap_blk[ok_bb.0 as usize]))
                            .then_some(ok_bb.0)
                    }
                    Term::BrTable { .. }
                    | Term::Return { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::ThrowActive
                    | Term::Unreachable => None,
                };
                match next {
                    Some(nxt) => cur = nxt,
                    None => break,
                }
            }
        }
    }
    let n_ord = block_order.len();
    reset_fill(&mut scratch.ord_of, n_blocks, u32::MAX);
    let ord_of = &mut scratch.ord_of;
    for (oi, &b) in block_order.iter().enumerate() {
        ord_of[b as usize] = oi as u32;
    }

    // 2. Linear program points, call/helper clobbers, remat constants, and outgoing stack-arg/return-buffer sizes.
    reset_fill(&mut scratch.block_start, n_ord, 0u32);
    reset_fill(&mut scratch.block_end, n_ord, 0u32);
    reset_fill(&mut scratch.def_pos, n_vals, u32::MAX);
    reset_fill(&mut scratch.def_block, n_vals, u32::MAX);
    reset_fill(&mut scratch.cross_block, n_vals, false);
    reset_fill(&mut scratch.last_use, n_vals, 0u32);
    reset_fill(&mut scratch.val_remat, n_vals, None);
    reset_fill(&mut scratch.val_remat_addr, n_vals, None);
    reset_clear(&mut scratch.clobbers);
    reset_clear(&mut scratch.slp_bcast_avoid_v0);
    reset_clear(&mut scratch.gc_safepoint_pos);
    reset_clear(&mut scratch.gc_call_safepoint_pos);
    if ir.uses_gc {
        reset_fill(&mut scratch.gc_safepoint_blocks, n_ord, false);
    } else {
        reset_clear(&mut scratch.gc_safepoint_blocks);
    }
    let block_start = &mut scratch.block_start;
    let block_end = &mut scratch.block_end;
    let def_pos = &mut scratch.def_pos;
    let def_block = &mut scratch.def_block;
    let cross_block = &mut scratch.cross_block;
    let last_use = &mut scratch.last_use;
    let val_remat = &mut scratch.val_remat;
    let val_remat_addr = &mut scratch.val_remat_addr;
    let clobbers = &mut scratch.clobbers;
    let slp_bcast_avoid_v0 = &mut scratch.slp_bcast_avoid_v0;
    let gc_safepoint_pos = &mut scratch.gc_safepoint_pos;
    let gc_call_safepoint_pos = &mut scratch.gc_call_safepoint_pos;
    let gc_safepoint_blocks = &mut scratch.gc_safepoint_blocks;
    let mut max_out_args = 0i32;
    let mut max_ret_buf = 0i32;
    let mut max_cont_buf_words = 0usize;
    let mut has_calls = false;
    let mut has_any_call_or_tail = false;
    let mut needs_store_saved_ctx = false;
    let self_param_stack = layout_vals_stack_bytes(ir, &ir.params)?;
    let mut pos = 0u32;

    for (oi, &bid) in block_order.iter().enumerate() {
        block_start[oi] = pos;
        let bb = &ir.blocks[bid as usize];
        for &p in &bb.params {
            def_pos[p.0 as usize] = pos;
            def_block[p.0 as usize] = oi as u32;
            last_use[p.0 as usize] = last_use[p.0 as usize].max(pos + 1);
        }
        pos += 2;
        if cfg.is_store && cfg.consume_fuel && (bid == 0 || bb.is_loop_header) {
            has_calls = true;
            if ir.uses_gc {
                gc_safepoint_pos.push(pos);
                gc_safepoint_blocks[oi] = true;
            }
        }
        for inst in &bb.insts {
            let is_gc_alloc = ir.uses_gc && inst.op.is_gc_alloc();
            inst.op.for_each_use(&ir.val_pool, |v| {
                let vi = v.0 as usize;
                last_use[vi] = last_use[vi].max(pos);
                if def_block[vi] != oi as u32 {
                    cross_block[vi] = true;
                }
            });
            if is_gc_alloc {
                has_calls = true;
                gc_safepoint_pos.push(pos);
                gc_safepoint_blocks[oi] = true;
            }
            match inst.op {
                Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                    has_any_call_or_tail = true;
                    if cfg.is_store
                        && match inst.op {
                            Op::Call { func, .. } => ir.callee_may_switch_context(func),
                            Op::CallIndirect { .. } => true,
                            _ => false,
                        }
                    {
                        needs_store_saved_ctx = true;
                    }
                    if ir.uses_gc {
                        gc_safepoint_pos.push(pos);
                        gc_call_safepoint_pos.push(pos);
                        gc_safepoint_blocks[oi] = true;
                    }
                    has_calls = true;
                    clobbers.push((pos, MASK_GP_CALLER, MASK_FP_CALLER));
                    max_out_args =
                        max_out_args.max(layout_vals_stack_bytes(ir, ir.pool_slice(args))?);
                    max_ret_buf =
                        max_ret_buf.max(layout_vals_stack_bytes(ir, ir.pool_slice(rets))?);
                    for &rv in ir.pool_slice(rets) {
                        def_pos[rv.0 as usize] = pos + 1;
                        def_block[rv.0 as usize] = oi as u32;
                        last_use[rv.0 as usize] = last_use[rv.0 as usize].max(pos + 2);
                    }
                }
                op if op.is_cont_call() => {
                    has_any_call_or_tail = true;
                    has_calls = true;
                    let words = crate::x64::regalloc::cont_op_buf_words(ir, &op);
                    if words > max_cont_buf_words {
                        max_cont_buf_words = words;
                    }
                    if ir.uses_gc {
                        gc_safepoint_pos.push(pos);
                        gc_call_safepoint_pos.push(pos);
                        gc_safepoint_blocks[oi] = true;
                    }
                    clobbers.push((pos, MASK_GP_CALLER, MASK_FP_CALLER));
                }
                Op::MemGrow(_)
                | Op::MemGrowIdx { .. }
                | Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemInit { .. }
                | Op::TableInit { .. }
                | Op::TableCopy { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. } => {
                    has_calls = true;
                    clobbers.push((pos, MASK_GP_CALLER, 0));
                }
                Op::ExnAlloc { .. } if cfg.is_store => {
                    // `HELPER_STORE_EXN_ALLOC` is preserve-all, but still calls a helper and needs LR saved.
                    has_calls = true;
                }
                Op::AtomicRmw { .. } | Op::AtomicCmpxchg { .. } => {
                    // Exclusive LL/SC loop uses X0 (old) and X1 (new/replacement) alongside SGP1/SGP2/SGP3.
                    clobbers.push((pos, (1 << 0) | (1 << 1), 0));
                }
                Op::MemByteSum { .. } => {
                    // Unrolled 64B/iter NEON `uadalp` loop uses V0..V1 (+ SFP1/SFP2).
                    clobbers.push((pos, 0, 0x0003));
                }
                Op::MemByteBlur3Div { .. } => {
                    // 16B/iter NEON blur+div loop uses X0..X2 and V0..V6.
                    clobbers.push((pos, 0x0007, 0x007f));
                }
                Op::F64AxpyLoop { .. } => {
                    // 4-lane unrolled NEON AXPY loop uses V0..V4 (zero CTX scratch spills).
                    clobbers.push((pos, 0, 0x001f));
                }
                Op::VecElemLoop { .. } | Op::VecReduceLoop { .. } => {
                    clobbers.push((pos, 0x000f, 0x0007));
                }
                Op::SimdOuterLoop { .. } => {
                    // Clobbers caller-saved X0..X4 and V0..V7, V16..V23 (0 callee-saved regs).
                    clobbers.push((pos, 0x001f, 0x00ff | (0x00ff << 16)));
                }
                Op::PgoRecordCi { .. } => {
                    clobbers.push((pos, 1 << 0, 0));
                }
                Op::SlpWideChain { desc_idx, args } => {
                    clobbers.push((pos, 0, 1 << 0));
                    let n_loads = ir.wide_chains[desc_idx as usize].n_loads as usize;
                    for &bv in &ir.pool_slice(args)[1 + n_loads..] {
                        slp_bcast_avoid_v0.push(bv.0);
                    }
                }
                _ => {}
            }
            if let Some(r) = inst.res {
                def_pos[r.0 as usize] = pos + 1;
                def_block[r.0 as usize] = oi as u32;
                last_use[r.0 as usize] = last_use[r.0 as usize].max(pos + 2);
                match inst.op {
                    Op::ConstI32(c) => val_remat[r.0 as usize] = Some(A64RematConst::I32(c)),
                    Op::ConstI64(c) => val_remat[r.0 as usize] = Some(A64RematConst::I64(c)),
                    Op::GcNull | Op::ExternNull => {
                        val_remat[r.0 as usize] = Some(A64RematConst::I64(0));
                    }
                    Op::GcConstI31(enc) => {
                        val_remat[r.0 as usize] = Some(A64RematConst::I64(i64::from(enc)));
                    }
                    Op::ExternConstI31(enc) => {
                        val_remat[r.0 as usize] = Some(A64RematConst::I64(
                            (GC_EXT_I31_TAG_HI | u64::from(enc)) as i64,
                        ));
                    }
                    Op::I32BinImm(IntBinOp::Add, base, disp)
                        if disp != 0 && disp.unsigned_abs() < 4096 =>
                    {
                        val_remat_addr[r.0 as usize] = Some((base.0, disp, false));
                    }
                    Op::I64BinImm(IntBinOp::Add, base, disp)
                        if disp != 0 && disp.unsigned_abs() < 4096 =>
                    {
                        val_remat_addr[r.0 as usize] = Some((base.0, disp, true));
                    }
                    _ => {}
                }
            }
            pos += 2;
        }
        match bb.term {
            Term::CallCatch {
                func,
                args,
                ok_bb,
                catch_args,
                ..
            } => {
                if cfg.is_store && ir.callee_may_switch_context(func) {
                    needs_store_saved_ctx = true;
                }
                for &v in ir.pool_slice(args) {
                    let vi = v.0 as usize;
                    last_use[vi] = last_use[vi].max(pos);
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                }
                for &v in ir.pool_slice(catch_args) {
                    let vi = v.0 as usize;
                    last_use[vi] = last_use[vi].max(pos + 1);
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                }
                has_calls = true;
                has_any_call_or_tail = true;
                clobbers.push((pos, MASK_GP_CALLER, MASK_FP_CALLER));
                if ir.uses_gc {
                    gc_safepoint_pos.push(pos);
                    gc_call_safepoint_pos.push(pos);
                    gc_safepoint_blocks[oi] = true;
                }
                max_out_args = max_out_args.max(layout_vals_stack_bytes(ir, ir.pool_slice(args))?);
                max_ret_buf = max_ret_buf.max(layout_vals_stack_bytes(
                    ir,
                    &ir.blocks[ok_bb.0 as usize].params,
                )?);
            }
            Term::CallIndirectCatch {
                idx,
                args,
                ok_bb,
                catch_args,
                ..
            } => {
                if cfg.is_store {
                    needs_store_saved_ctx = true;
                }
                let ii = idx.0 as usize;
                last_use[ii] = last_use[ii].max(pos);
                if def_block[ii] != oi as u32 {
                    cross_block[ii] = true;
                }
                for &v in ir.pool_slice(args) {
                    let vi = v.0 as usize;
                    last_use[vi] = last_use[vi].max(pos);
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                }
                for &v in ir.pool_slice(catch_args) {
                    let vi = v.0 as usize;
                    last_use[vi] = last_use[vi].max(pos + 1);
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                }
                has_calls = true;
                has_any_call_or_tail = true;
                clobbers.push((pos, MASK_GP_CALLER, MASK_FP_CALLER));
                if ir.uses_gc {
                    gc_safepoint_pos.push(pos);
                    gc_call_safepoint_pos.push(pos);
                    gc_safepoint_blocks[oi] = true;
                }
                max_out_args = max_out_args.max(layout_vals_stack_bytes(ir, ir.pool_slice(args))?);
                max_ret_buf = max_ret_buf.max(layout_vals_stack_bytes(
                    ir,
                    &ir.blocks[ok_bb.0 as usize].params,
                )?);
            }
            Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                has_any_call_or_tail = true;
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let vi = v.0 as usize;
                    last_use[vi] = last_use[vi].max(pos);
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                });
                let arg_stack = layout_vals_stack_bytes(ir, ir.pool_slice(args))?;
                if cfg.is_store {
                    max_out_args = max_out_args.max(arg_stack);
                } else if arg_stack > self_param_stack {
                    has_calls = true;
                    clobbers.push((pos, MASK_GP_CALLER, MASK_FP_CALLER));
                    if ir.uses_gc {
                        gc_safepoint_pos.push(pos);
                        gc_call_safepoint_pos.push(pos);
                        gc_safepoint_blocks[oi] = true;
                    }
                    max_out_args = max_out_args.max(arg_stack);
                }
            }
            _ => {
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let vi = v.0 as usize;
                    last_use[vi] = last_use[vi].max(pos);
                    if def_block[vi] != oi as u32 {
                        cross_block[vi] = true;
                    }
                });
            }
        }
        pos += 2;
        block_end[oi] = pos;
    }

    // 3. Exact backward dataflow liveness over cross-block values, bounded by
    //    `MAX_LIVENESS_BYTES`, `MAX_LIVENESS_WORK_UNITS`, and `CompileBudget`.
    reset_fill(&mut scratch.cb_id, n_vals, u32::MAX);
    reset_clear(&mut scratch.cb_vals);
    let cb_id = &mut scratch.cb_id;
    let cb_vals = &mut scratch.cb_vals;
    for vi in 0..n_vals {
        if cross_block[vi] && def_pos[vi] != u32::MAX {
            cb_id[vi] = cb_vals.len() as u32;
            cb_vals.push(vi as u32);
        }
    }
    scratch.iv_start.clear();
    if scratch.iv_start.capacity() > 16_384 && n_vals <= SCRATCH_RECYCLE_CAP {
        scratch.iv_start.shrink_to(SCRATCH_RECYCLE_CAP);
    }
    scratch.iv_start.extend_from_slice(def_pos);
    let iv_start = &mut scratch.iv_start;
    let iv_end = last_use;
    let n_cb = cb_vals.len();
    if scratch.cb_segments.len() > SCRATCH_RECYCLE_CAP && n_cb <= SCRATCH_RECYCLE_CAP {
        scratch.cb_segments.truncate(SCRATCH_RECYCLE_CAP);
        scratch.cb_segments.shrink_to(SCRATCH_RECYCLE_CAP);
    }
    for segs in scratch.cb_segments.iter_mut().take(n_cb) {
        segs.clear();
        if segs.capacity() > 256 {
            segs.shrink_to(64);
        }
    }
    if scratch.cb_segments.len() < n_cb {
        scratch.cb_segments.resize_with(n_cb, Vec::new);
    }
    let cb_segments = &mut scratch.cb_segments;
    let mut retain_segments = n_cb > 0;
    let mut saved_live_out: Vec<u64> = Vec::new();
    let mut saved_live_words = 0usize;
    let mut saved_sparse_live_out: Vec<Vec<u32>> = Vec::new();
    if n_cb > 0 {
        let words = n_cb.div_ceil(64);
        let matrix_words = n_ord
            .checked_mul(words)
            .ok_or("aarch64: liveness table size overflow")?;
        let matrix_bytes = matrix_words
            .checked_mul(4 * std::mem::size_of::<u64>())
            .ok_or("aarch64: liveness table size overflow")?;
        if matrix_bytes > MAX_LIVENESS_BYTES {
            // Giant sparse functions (many blocks/SSA vals, few live per edge):
            // solve exact cross-block liveness via a sparse sorted-Vec<u32> worklist,
            // strictly bounded to `MAX_SPARSE_ELEMS` (`MAX_LIVENESS_BYTES / 4` = 16 MiB).
            const MAX_SPARSE_ELEMS: usize = MAX_LIVENESS_BYTES / std::mem::size_of::<u32>();
            let mut s_use: Vec<Vec<u32>> = (0..n_ord).map(|_| Vec::new()).collect();
            let mut s_def: Vec<Vec<u32>> = (0..n_ord).map(|_| Vec::new()).collect();
            let mut def_stamp: Vec<u32> = vec![0u32; n_cb];
            let mut use_stamp: Vec<u32> = vec![0u32; n_cb];
            let mut stamp: u32 = 0;
            let mut def_use_steps: usize = 0;
            for (oi, &bid) in block_order.iter().enumerate() {
                stamp = stamp.wrapping_add(1);
                if stamp == 0 {
                    def_stamp.fill(0);
                    use_stamp.fill(0);
                    stamp = 1;
                }
                let bb = &ir.blocks[bid as usize];
                for &p in &bb.params {
                    let c = cb_id[p.0 as usize];
                    if c != u32::MAX && def_stamp[c as usize] != stamp {
                        def_stamp[c as usize] = stamp;
                        s_def[oi].push(c);
                    }
                }
                for inst in &bb.insts {
                    def_use_steps += 1;
                    if let Some(bg) = budget
                        && (def_use_steps & 4095) == 0
                    {
                        bg.check_deadline()?;
                    }
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let c = cb_id[v.0 as usize];
                        if c != u32::MAX
                            && def_stamp[c as usize] != stamp
                            && use_stamp[c as usize] != stamp
                        {
                            use_stamp[c as usize] = stamp;
                            s_use[oi].push(c);
                        }
                    });
                    if let Some(r) = inst.res {
                        let c = cb_id[r.0 as usize];
                        if c != u32::MAX && def_stamp[c as usize] != stamp {
                            def_stamp[c as usize] = stamp;
                            s_def[oi].push(c);
                        }
                    }
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &r in ir.pool_slice(rets) {
                                let c = cb_id[r.0 as usize];
                                if c != u32::MAX && def_stamp[c as usize] != stamp {
                                    def_stamp[c as usize] = stamp;
                                    s_def[oi].push(c);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let c = cb_id[v.0 as usize];
                    if c != u32::MAX
                        && def_stamp[c as usize] != stamp
                        && use_stamp[c as usize] != stamp
                    {
                        use_stamp[c as usize] = stamp;
                        s_use[oi].push(c);
                    }
                });
                s_use[oi].sort_unstable();
                s_def[oi].sort_unstable();
            }
            let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
            for (oi, &bid) in block_order.iter().enumerate() {
                for &sid in succs_of(bid as usize) {
                    let soi = ord_of[sid as usize];
                    if soi != u32::MAX {
                        preds[soi as usize].push(oi as u32);
                    }
                }
            }
            let mut s_live_in: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
            let mut s_live_out: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
            let mut wl: std::collections::VecDeque<u32> =
                std::collections::VecDeque::with_capacity(n_ord);
            let mut in_wl = vec![false; n_ord];
            for &bid_u32 in post.iter().rev() {
                let oi = ord_of[bid_u32 as usize];
                if oi != u32::MAX && !in_wl[oi as usize] {
                    in_wl[oi as usize] = true;
                    wl.push_back(oi);
                }
            }
            let mut tmp_out: Vec<u32> = Vec::new();
            let mut tmp_in: Vec<u32> = Vec::new();
            let mut tmp_merge: Vec<u32> = Vec::new();
            let mut steps: usize = 0;
            let mut total_elems: usize = 0;
            while let Some(oi_u32) = wl.pop_front() {
                steps += 1;
                if let Some(bg) = budget
                    && (steps & 1023) == 0
                {
                    bg.check_deadline()?;
                }
                let oi = oi_u32 as usize;
                in_wl[oi] = false;
                let bid = block_order[oi] as usize;
                tmp_out.clear();
                for &sid in succs_of(bid) {
                    let soi = ord_of[sid as usize];
                    if soi == u32::MAX {
                        continue;
                    }
                    let sin = &s_live_in[soi as usize];
                    if sin.is_empty() {
                        continue;
                    }
                    if tmp_out.is_empty() {
                        tmp_out.extend_from_slice(sin);
                    } else {
                        tmp_merge.clear();
                        let (mut a, mut b) = (0usize, 0usize);
                        while a < tmp_out.len() && b < sin.len() {
                            match tmp_out[a].cmp(&sin[b]) {
                                std::cmp::Ordering::Less => {
                                    tmp_merge.push(tmp_out[a]);
                                    a += 1;
                                }
                                std::cmp::Ordering::Greater => {
                                    tmp_merge.push(sin[b]);
                                    b += 1;
                                }
                                std::cmp::Ordering::Equal => {
                                    tmp_merge.push(tmp_out[a]);
                                    a += 1;
                                    b += 1;
                                }
                            }
                        }
                        tmp_merge.extend_from_slice(&tmp_out[a..]);
                        tmp_merge.extend_from_slice(&sin[b..]);
                        std::mem::swap(&mut tmp_out, &mut tmp_merge);
                    }
                }
                tmp_in.clear();
                let u = &s_use[oi];
                let d = &s_def[oi];
                let (mut iu, mut io, mut id) = (0usize, 0usize, 0usize);
                while iu < u.len() || io < tmp_out.len() {
                    while io < tmp_out.len() {
                        while id < d.len() && d[id] < tmp_out[io] {
                            id += 1;
                        }
                        if id < d.len() && d[id] == tmp_out[io] {
                            io += 1;
                        } else {
                            break;
                        }
                    }
                    match (u.get(iu).copied(), tmp_out.get(io).copied()) {
                        (Some(uv), Some(ov)) => match uv.cmp(&ov) {
                            std::cmp::Ordering::Less => {
                                tmp_in.push(uv);
                                iu += 1;
                            }
                            std::cmp::Ordering::Greater => {
                                tmp_in.push(ov);
                                io += 1;
                            }
                            std::cmp::Ordering::Equal => {
                                tmp_in.push(uv);
                                iu += 1;
                                io += 1;
                            }
                        },
                        (Some(uv), None) => {
                            tmp_in.push(uv);
                            iu += 1;
                        }
                        (None, Some(ov)) => {
                            tmp_in.push(ov);
                            io += 1;
                        }
                        (None, None) => break,
                    }
                }
                if tmp_out != s_live_out[oi] {
                    total_elems = total_elems
                        .saturating_sub(s_live_out[oi].len())
                        .saturating_add(tmp_out.len());
                    s_live_out[oi].clear();
                    s_live_out[oi].extend_from_slice(&tmp_out);
                }
                if tmp_in != s_live_in[oi] {
                    total_elems = total_elems
                        .saturating_sub(s_live_in[oi].len())
                        .saturating_add(tmp_in.len());
                    if total_elems > MAX_SPARSE_ELEMS {
                        return Err(format!(
                            "aarch64: function {} sparse liveness matrix ({total_elems} elems) exceeds cap {MAX_SPARSE_ELEMS}",
                            ir.func_index
                        ));
                    }
                    s_live_in[oi].clear();
                    s_live_in[oi].extend_from_slice(&tmp_in);
                    for &p in &preds[oi] {
                        if !in_wl[p as usize] {
                            in_wl[p as usize] = true;
                            wl.push_back(p);
                        }
                    }
                }
            }
            retain_segments = false;
            for oi in 0..n_ord {
                let bs = block_start[oi];
                let be = block_end[oi];
                for &ci in &s_live_in[oi] {
                    let vi = cb_vals[ci as usize] as usize;
                    if bs < iv_start[vi] {
                        iv_start[vi] = bs;
                    }
                }
                for &ci in &s_live_out[oi] {
                    let vi = cb_vals[ci as usize] as usize;
                    if be > iv_end[vi] {
                        iv_end[vi] = be;
                    }
                }
            }
            if ir.uses_gc && !gc_safepoint_pos.is_empty() {
                saved_sparse_live_out = s_live_out;
            }
        } else {
            // Declare `_liveness_guard` BEFORE the four matrices so LIFO drop order guarantees all
            // liveness buffers are freed before releasing the budget reservation.
            let _liveness_guard = match budget {
                Some(b) => Some(b.reserve_liveness(matrix_bytes)?),
                None => None,
            };
            let prepare_zero_u64 = |mut v: Vec<u64>, len: usize| -> Result<Vec<u64>, String> {
                v.clear();
                if v.capacity() < len {
                    v.try_reserve_exact(len)
                        .map_err(|_| "aarch64: liveness table allocation failed".to_string())?;
                }
                v.resize(len, 0u64);
                Ok(v)
            };
            let mut live_use =
                prepare_zero_u64(std::mem::take(&mut scratch.live_use), matrix_words)?;
            let mut live_def =
                prepare_zero_u64(std::mem::take(&mut scratch.live_def), matrix_words)?;
            let mut live_in = prepare_zero_u64(std::mem::take(&mut scratch.live_in), matrix_words)?;
            let mut live_out =
                prepare_zero_u64(std::mem::take(&mut scratch.live_out), matrix_words)?;
            for (oi, &bid) in block_order.iter().enumerate() {
                let bb = &ir.blocks[bid as usize];
                let base = oi * words;
                for &p in &bb.params {
                    let ci = cb_id[p.0 as usize];
                    if ci != u32::MAX {
                        let ci = ci as usize;
                        live_def[base + (ci >> 6)] |= 1u64 << (ci & 63);
                    }
                }
                for inst in &bb.insts {
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let ci = cb_id[v.0 as usize];
                        if ci != u32::MAX {
                            let ci = ci as usize;
                            if (live_def[base + (ci >> 6)] & (1u64 << (ci & 63))) == 0 {
                                live_use[base + (ci >> 6)] |= 1u64 << (ci & 63);
                            }
                        }
                    });
                    if let Some(r) = inst.res {
                        let ci = cb_id[r.0 as usize];
                        if ci != u32::MAX {
                            let ci = ci as usize;
                            live_def[base + (ci >> 6)] |= 1u64 << (ci & 63);
                        }
                    }
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &r in ir.pool_slice(rets) {
                                let ci = cb_id[r.0 as usize];
                                if ci != u32::MAX {
                                    let ci = ci as usize;
                                    live_def[base + (ci >> 6)] |= 1u64 << (ci & 63);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let ci = cb_id[v.0 as usize];
                    if ci != u32::MAX {
                        let ci = ci as usize;
                        if (live_def[base + (ci >> 6)] & (1u64 << (ci & 63))) == 0 {
                            live_use[base + (ci >> 6)] |= 1u64 << (ci & 63);
                        }
                    }
                });
            }
            let mut work_units: usize = 0;
            let mut changed = true;
            while changed {
                if let Some(bg) = budget {
                    bg.check_deadline()?;
                }
                changed = false;
                for oi in (0..n_ord).rev() {
                    let bid = block_order[oi] as usize;
                    let base = oi * words;
                    for &sid in succs_of(bid) {
                        let soi = ord_of[sid as usize];
                        if soi == u32::MAX {
                            continue;
                        }
                        work_units = work_units.saturating_add(words);
                        if work_units > MAX_LIVENESS_WORK_UNITS {
                            return Err(format!(
                                "aarch64: function {} liveness work ({work_units}) exceeds cap {MAX_LIVENESS_WORK_UNITS}",
                                ir.func_index
                            ));
                        }
                        let sbase = (soi as usize) * words;
                        for w in 0..words {
                            let nv = live_out[base + w] | live_in[sbase + w];
                            if nv != live_out[base + w] {
                                live_out[base + w] = nv;
                                changed = true;
                            }
                        }
                    }
                    work_units = work_units.saturating_add(words);
                    if work_units > MAX_LIVENESS_WORK_UNITS {
                        return Err(format!(
                            "aarch64: function {} liveness work ({work_units}) exceeds cap {MAX_LIVENESS_WORK_UNITS}",
                            ir.func_index
                        ));
                    }
                    for w in 0..words {
                        let nv = live_use[base + w] | (live_out[base + w] & !live_def[base + w]);
                        if nv != live_in[base + w] {
                            live_in[base + w] = nv;
                            changed = true;
                        }
                    }
                }
            }
            // Preserve holes between live blocks. Bound auxiliary segment storage
            // independently of the dataflow matrices on highly fragmented CFGs.
            let mut segment_count = 0usize;
            reset_fill(&mut scratch.block_last, n_cb, 0u32);
            let block_last = &mut scratch.block_last;
            for oi in 0..n_ord {
                let base = oi * words;
                let bs = block_start[oi];
                let be = block_end[oi];
                let bb = &ir.blocks[block_order[oi] as usize];
                let mut last = |v: Val, pos| {
                    let ci = cb_id[v.0 as usize];
                    if ci != u32::MAX {
                        block_last[ci as usize] = pos;
                    }
                };
                for (i, inst) in bb.insts.iter().enumerate() {
                    inst.op
                        .for_each_use(&ir.val_pool, |v| last(v, bs + 2 + i as u32 * 2));
                }
                bb.term
                    .for_each_use(&ir.val_pool, &ir.br_tables, |v| last(v, be - 1));
                for w in 0..words {
                    let mut bits = live_in[base + w] | live_out[base + w] | live_def[base + w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ci = (w << 6) + tz;
                        if ci < n_cb {
                            let vi = cb_vals[ci] as usize;
                            if retain_segments {
                                let start = if live_in[base + w] & (1 << tz) != 0 {
                                    bs
                                } else {
                                    def_pos[vi].max(bs)
                                };
                                let end = if live_out[base + w] & (1 << tz) != 0 {
                                    be
                                } else {
                                    block_last[ci].max(start + 1)
                                };
                                let segments = &mut cb_segments[ci];
                                if let Some(prev) = segments.last_mut()
                                    && prev.1 == start
                                {
                                    prev.1 = end;
                                } else {
                                    segments.push((start, end));
                                    segment_count += 1;
                                    if segment_count >= MAX_LIVENESS_BYTES / 32 {
                                        retain_segments = false;
                                    }
                                }
                            }
                            if (live_in[base + w] & (1u64 << tz)) != 0 && bs < iv_start[vi] {
                                iv_start[vi] = bs;
                            }
                            if (live_out[base + w] & (1u64 << tz)) != 0 && be > iv_end[vi] {
                                iv_end[vi] = be;
                            }
                        }
                    }
                }
            }
            if ir.uses_gc && !gc_safepoint_pos.is_empty() {
                saved_live_out = live_out;
                saved_live_words = words;
            } else if live_out.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_out = live_out;
            }
            if live_use.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_use = live_use;
            }
            if live_def.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_def = live_def;
            }
            if live_in.capacity() <= SCRATCH_RECYCLE_CAP {
                scratch.live_in = live_in;
            }
        }
    }

    // 3b. Loop depth, spill-weight estimation, ABI register hints, and coalescing peer hints.
    reset_fill(&mut scratch.loop_depth, n_ord, 0u8);
    let loop_depth = &mut scratch.loop_depth;
    if n_ord > 1 {
        let n_rpo = post.len();
        reset_fill(&mut scratch.rpo_pred_counts, n_rpo, 0u32);
        reset_clear(&mut scratch.backedges);
        for (ri, &bid) in post.iter().enumerate() {
            for &sid in succs_of(bid as usize) {
                let sri = rpo_pos[sid as usize];
                if sri != u32::MAX {
                    scratch.rpo_pred_counts[sri as usize] += 1;
                    if sri <= ri as u32 {
                        scratch.backedges.push((ri as u32, sri));
                    }
                }
            }
        }
        if !scratch.backedges.is_empty() {
            reset_clear(&mut scratch.rpo_pred_offs);
            scratch.rpo_pred_offs.reserve(n_rpo + 1);
            let mut total_preds = 0u32;
            scratch.rpo_pred_offs.push(0);
            for &cnt in &scratch.rpo_pred_counts {
                total_preds += cnt;
                scratch.rpo_pred_offs.push(total_preds);
            }
            reset_fill(&mut scratch.rpo_pred_data, total_preds as usize, 0u32);
            scratch.rpo_pred_counts.fill(0);
            for (ri, &bid) in post.iter().enumerate() {
                for &sid in succs_of(bid as usize) {
                    let sri = rpo_pos[sid as usize];
                    if sri != u32::MAX {
                        let su = sri as usize;
                        let pos =
                            (scratch.rpo_pred_offs[su] + scratch.rpo_pred_counts[su]) as usize;
                        scratch.rpo_pred_counts[su] += 1;
                        scratch.rpo_pred_data[pos] = ri as u32;
                    }
                }
            }
            reset_fill(&mut scratch.rpo_depth, n_rpo, 0u8);
            reset_fill(&mut scratch.loop_seen, n_rpo, 0u32);
            reset_clear(&mut scratch.loop_wl);
            let mut stamp = 0u32;
            for &(latch, header) in &scratch.backedges {
                stamp = stamp.wrapping_add(1);
                scratch.loop_seen[header as usize] = stamp;
                scratch.rpo_depth[header as usize] =
                    scratch.rpo_depth[header as usize].saturating_add(1).min(4);
                if latch != header {
                    scratch.loop_seen[latch as usize] = stamp;
                    scratch.rpo_depth[latch as usize] =
                        scratch.rpo_depth[latch as usize].saturating_add(1).min(4);
                    scratch.loop_wl.push(latch);
                    while let Some(u) = scratch.loop_wl.pop() {
                        let ps = scratch.rpo_pred_offs[u as usize] as usize;
                        let pe = scratch.rpo_pred_offs[u as usize + 1] as usize;
                        for &p in &scratch.rpo_pred_data[ps..pe] {
                            if p > header && scratch.loop_seen[p as usize] != stamp {
                                scratch.loop_seen[p as usize] = stamp;
                                scratch.rpo_depth[p as usize] =
                                    scratch.rpo_depth[p as usize].saturating_add(1).min(4);
                                scratch.loop_wl.push(p);
                            }
                        }
                    }
                }
            }
            for (ri, &bid) in post.iter().enumerate() {
                let oi = ord_of[bid as usize] as usize;
                if oi < n_ord {
                    loop_depth[oi] = scratch.rpo_depth[ri];
                }
            }
        }
    }

    // Reserve registers only if there are host reads inside a loop. Cache the
    // memory with the most loop reads, weighting nested loops more heavily.
    let cached_host_ro = if cfg.host_ro_mask != 0 {
        let mut weights = [0u32; 64];
        for (&bid, &depth) in block_order.iter().zip(loop_depth.iter()) {
            if depth == 0 {
                continue;
            }
            for ins in &ir.blocks[bid as usize].insts {
                let mem = match ins.op {
                    Op::LoadMem { mem, .. } | Op::V128LoadLaneMem { mem, .. } => mem,
                    _ => continue,
                };
                if mem != 0 && (cfg.host_ro_mask & (1u64 << (mem - 1))) != 0 {
                    let w = &mut weights[mem as usize - 1];
                    *w = w.saturating_add(1 << depth.min(7));
                }
            }
        }
        weights
            .into_iter()
            .enumerate()
            .max_by_key(|&(idx, weight)| (weight, Reverse(idx)))
            .filter(|&(_, weight)| weight != 0)
            .map(|(idx, _)| idx as u32 + 1)
    } else {
        None
    };
    let reserved_gp = if cached_host_ro.is_some() {
        (1 << 22) | (1 << 23)
    } else {
        0
    };

    reset_fill(&mut scratch.val_weight, n_vals, 0u32);
    reset_fill(&mut scratch.val_non_trap, n_vals, false);
    reset_fill(&mut scratch.max_use_loop_depth, n_vals, 0u8);
    reset_fill(&mut scratch.hint_gp, n_vals, None);
    reset_fill(&mut scratch.hint_fp, n_vals, None);
    reset_fill(&mut scratch.hint_peers, n_vals, [u32::MAX; 4]);
    reset_fill(&mut scratch.first_edge_arg, n_vals, u32::MAX);
    let val_weight = &mut scratch.val_weight;
    let val_non_trap = &mut scratch.val_non_trap;
    let max_use_loop_depth = &mut scratch.max_use_loop_depth;
    let hint_gp = &mut scratch.hint_gp;
    let hint_fp = &mut scratch.hint_fp;
    let hint_peers = &mut scratch.hint_peers;
    let first_edge_arg = &mut scratch.first_edge_arg;
    let add_peer = |peers: &mut [[u32; 4]], a: u32, b: u32| {
        if a == b {
            return;
        }
        let slot = &mut peers[a as usize];
        for entry in slot.iter_mut() {
            if *entry == b {
                return;
            }
            if *entry == u32::MAX {
                *entry = b;
                return;
            }
        }
    };

    if !ir.params.is_empty() {
        let (mut ng, mut nf) = (0usize, 0usize);
        for &pv in &ir.params {
            let ty = ir.val_tys[pv.0 as usize];
            if ty.is_fp() {
                if nf < CALL_FP_ARGS.len() {
                    hint_fp[pv.0 as usize] = Some(CALL_FP_ARGS[nf]);
                    nf += 1;
                }
            } else if ng < CALL_GP_ARGS.len() {
                hint_gp[pv.0 as usize] = Some(CALL_GP_ARGS[ng]);
                ng += 1;
            }
        }
    }

    let hint_arg_slice = |slice: &[crate::x64::ir::Val],
                          hint_gp: &mut [Option<Reg>],
                          hint_fp: &mut [Option<VReg>]| {
        let (mut ng, mut nf) = (0usize, 0usize);
        for &v in slice {
            let ty = ir.val_tys[v.0 as usize];
            if ty.is_fp() {
                if nf < CALL_FP_ARGS.len() {
                    if hint_fp[v.0 as usize].is_none() {
                        hint_fp[v.0 as usize] = Some(CALL_FP_ARGS[nf]);
                    }
                    nf += 1;
                }
            } else if ng < CALL_GP_ARGS.len() {
                if hint_gp[v.0 as usize].is_none() {
                    hint_gp[v.0 as usize] = Some(CALL_GP_ARGS[ng]);
                }
                ng += 1;
            }
        }
    };
    let hint_ret_def_slice = |slice: &[crate::x64::ir::Val],
                              hint_gp: &mut [Option<Reg>],
                              hint_fp: &mut [Option<VReg>]| {
        let (mut ng, mut nf) = (0usize, 0usize);
        for &v in slice {
            let ty = ir.val_tys[v.0 as usize];
            if ty.is_fp() {
                if nf < CALL_FP_ARGS.len() {
                    hint_fp[v.0 as usize] = Some(CALL_FP_ARGS[nf]);
                    nf += 1;
                }
            } else if ng < CALL_GP_ARGS.len() {
                hint_gp[v.0 as usize] = Some(CALL_GP_ARGS[ng]);
                ng += 1;
            }
        }
    };

    for (oi, &bid) in block_order.iter().enumerate() {
        let bb = &ir.blocks[bid as usize];
        let is_cold_trap = n_blocks > 1 && is_trap_blk[bid as usize];
        let cur_ld = loop_depth[oi];
        let w = if is_cold_trap {
            1u32
        } else {
            match cur_ld {
                0 => 4u32,
                1 => 64,
                2 => 1024,
                3 => 16_384,
                _ => 131_072,
            }
        };
        for &p in &bb.params {
            val_weight[p.0 as usize] = val_weight[p.0 as usize].saturating_add(w);
            if !is_cold_trap {
                val_non_trap[p.0 as usize] = true;
            }
        }
        for inst in &bb.insts {
            inst.op.for_each_use(&ir.val_pool, |v| {
                let vu = v.0 as usize;
                val_weight[vu] = val_weight[vu].saturating_add(w);
                if !is_cold_trap {
                    val_non_trap[vu] = true;
                    if cur_ld > max_use_loop_depth[vu] {
                        max_use_loop_depth[vu] = cur_ld;
                    }
                }
            });
            if let Some(r) = inst.res {
                val_weight[r.0 as usize] = val_weight[r.0 as usize].saturating_add(w);
                if !is_cold_trap {
                    val_non_trap[r.0 as usize] = true;
                }
                match inst.op {
                    Op::Copy(a) => {
                        add_peer(hint_peers, r.0, a.0);
                        add_peer(hint_peers, a.0, r.0);
                    }
                    Op::I32Bin(bop, a, b) | Op::I64Bin(bop, a, b) => {
                        add_peer(hint_peers, r.0, a.0);
                        if matches!(
                            bop,
                            IntBinOp::Add
                                | IntBinOp::Mul
                                | IntBinOp::And
                                | IntBinOp::Or
                                | IntBinOp::Xor
                        ) {
                            add_peer(hint_peers, r.0, b.0);
                        }
                    }
                    Op::I32BinImm(_, a, _)
                    | Op::I64BinImm(_, a, _)
                    | Op::I32WrapI64(a)
                    | Op::I64ExtendI32U(a) => {
                        add_peer(hint_peers, r.0, a.0);
                    }
                    Op::V128ExtractLane {
                        kind: SimdLaneKind::F64x2 | SimdLaneKind::F32x4,
                        v,
                        lane: 0,
                    } => {
                        add_peer(hint_peers, r.0, v.0);
                    }
                    Op::F32Bin(bop, a, b) | Op::F64Bin(bop, a, b) => {
                        add_peer(hint_peers, r.0, a.0);
                        if matches!(bop, FloatBinOp::Add | FloatBinOp::Mul) {
                            add_peer(hint_peers, r.0, b.0);
                        }
                    }
                    Op::Select { a, b, .. } => {
                        add_peer(hint_peers, r.0, a.0);
                        add_peer(hint_peers, r.0, b.0);
                    }
                    Op::CmpSelect { tv, fv, .. } => {
                        add_peer(hint_peers, r.0, fv.0);
                        add_peer(hint_peers, r.0, tv.0);
                    }
                    _ => {}
                }
            }
            match inst.op {
                Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                    hint_arg_slice(ir.pool_slice(args), hint_gp, hint_fp);
                    let ret_slice = ir.pool_slice(rets);
                    for &rv in ret_slice {
                        val_weight[rv.0 as usize] = val_weight[rv.0 as usize].saturating_add(w);
                        if !is_cold_trap {
                            val_non_trap[rv.0 as usize] = true;
                        }
                    }
                    hint_ret_def_slice(ret_slice, hint_gp, hint_fp);
                }
                _ => {}
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let vu = v.0 as usize;
            val_weight[vu] = val_weight[vu].saturating_add(w);
            if !is_cold_trap {
                val_non_trap[vu] = true;
                if cur_ld > max_use_loop_depth[vu] {
                    max_use_loop_depth[vu] = cur_ld;
                }
            }
        });
        let mut wire_edge = |target_bb: u32, args: ValRange| {
            let params = &ir.blocks[target_bb as usize].params;
            let avals = ir.pool_slice(args);
            for (&p, &a) in params.iter().zip(avals) {
                add_peer(hint_peers, p.0, a.0);
                add_peer(hint_peers, a.0, p.0);
                if a != p {
                    let prev = first_edge_arg[p.0 as usize];
                    if prev == u32::MAX {
                        first_edge_arg[p.0 as usize] = a.0;
                    } else if prev != a.0 {
                        add_peer(hint_peers, a.0, prev);
                        add_peer(hint_peers, prev, a.0);
                    }
                }
            }
        };
        match bb.term {
            Term::Jump { target, args } => wire_edge(target.0, args),
            Term::BranchIf {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            }
            | Term::CmpBranch {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                wire_edge(then_bb.0, then_args);
                wire_edge(else_bb.0, else_args);
            }
            Term::BrTable { table_idx, .. } => {
                for &(t, a) in &ir.br_tables[table_idx as usize].unique_edges {
                    wire_edge(t.0, a);
                }
            }
            Term::Return { vals }
            | Term::ReturnCall { args: vals, .. }
            | Term::ReturnCallIndirect { args: vals, .. } => {
                hint_arg_slice(ir.pool_slice(vals), hint_gp, hint_fp);
            }
            Term::CallCatch {
                args,
                ok_bb,
                catch_bb,
                catch_args,
                ..
            }
            | Term::CallIndirectCatch {
                args,
                ok_bb,
                catch_bb,
                catch_args,
                ..
            } => {
                wire_edge(catch_bb.0, catch_args);
                hint_arg_slice(ir.pool_slice(args), hint_gp, hint_fp);
                hint_ret_def_slice(&ir.blocks[ok_bb.0 as usize].params, hint_gp, hint_fp);
            }
            Term::ThrowActive | Term::Unreachable => {}
        }
    }

    // 4. Build GP and FP intervals with exact clobber masks, spill weights, and remat metadata.
    reset_fill(&mut scratch.val_clob_gp, n_vals, 0u32);
    reset_fill(&mut scratch.val_clob_fp, n_vals, 0u32);
    reset_fill(&mut scratch.val_iv_span, n_vals, (u32::MAX, 0u32, 0u32));
    let val_clob_gp = &mut scratch.val_clob_gp;
    let val_clob_fp = &mut scratch.val_clob_fp;
    let val_iv_span = &mut scratch.val_iv_span;
    for &bv in slp_bcast_avoid_v0.iter() {
        val_clob_fp[bv as usize] |= 1 << 0;
    }
    let has_gc_safepoints = ir.uses_gc && !gc_safepoint_pos.is_empty();
    let has_gc_call_safepoints = ir.uses_gc && !gc_call_safepoint_pos.is_empty();
    let range_crosses_call_sp = |s: u32, e: u32| -> bool {
        let lo = gc_call_safepoint_pos.partition_point(|&p| p <= s);
        let hi = gc_call_safepoint_pos.partition_point(|&p| p < e);
        lo < hi
    };
    reset_clear(&mut scratch.segs_pool);
    reset_clear(&mut scratch.gp_ivs);
    reset_clear(&mut scratch.fp_ivs);
    let segs_pool = &mut scratch.segs_pool;
    let gp_ivs = &mut scratch.gp_ivs;
    let fp_ivs = &mut scratch.fp_ivs;
    for vi in 0..n_vals {
        let s = iv_start[vi];
        if s == u32::MAX {
            continue;
        }
        let e = iv_end[vi].max(s + 1);
        let ranges: &[(u32, u32)] = if retain_segments {
            cb_segments
                .get(cb_id[vi] as usize)
                .map(Vec::as_slice)
                .unwrap_or_default()
        } else {
            &[]
        };
        let seg_off = segs_pool.len() as u32;
        let seg_len = if ranges.len() > 1 {
            segs_pool.extend_from_slice(ranges);
            ranges.len() as u32
        } else {
            0
        };
        let mut cgp = 0u32;
        let mut cfp = val_clob_fp[vi];
        let mut accum_clobbers = |rs: u32, re: u32| {
            let lo = clobbers.partition_point(|&(cp, _, _)| cp <= rs);
            for &(cp, gm, fm) in &clobbers[lo..] {
                if cp >= re {
                    break;
                }
                cgp |= gm;
                cfp |= fm;
            }
        };
        if seg_len > 0 {
            for &(rs, re) in ranges {
                accum_clobbers(rs, re);
            }
        } else {
            accum_clobbers(s, e);
        }
        if has_gc_call_safepoints
            && val_remat[vi].is_none()
            && ir.val_ref_kind(Val(vi as u32)).is_traced()
        {
            let crosses_call = if seg_len > 0 {
                ranges.iter().any(|&(rs, re)| range_crosses_call_sp(rs, re))
            } else {
                range_crosses_call_sp(s, e)
            };
            if crosses_call {
                // Traced refs crossing a real call safepoint must live in a stack-walked
                // callee-saved GP (`X19..X23`) in `StoreCdylib` or a spill slot in standalone.
                // Traced refs crossing ONLY inline bump-alloc safepoints stay in any GP reg
                // and are spilled/reloaded strictly on the cold out-of-line GC stub!
                cgp |= if cfg.is_store {
                    MASK_GP_NON_WALKED
                } else {
                    u32::MAX
                };
            }
        }
        val_clob_gp[vi] = cgp;
        val_clob_fp[vi] = cfp;
        val_iv_span[vi] = (s, e, seg_len);
        let ty = ir.val_tys[vi];
        let len = u64::from((e - s).max(1));
        let depth_tier = u64::from(max_use_loop_depth[vi].min(7));
        let active_len = if ranges.is_empty() {
            len
        } else {
            ranges.iter().map(|&(rs, re)| u64::from(re - rs)).sum()
        };
        let dampened_len = if ty.is_fp() {
            active_len.max(1)
        } else {
            active_len.isqrt().saturating_add(16)
        };
        let remat = val_remat[vi];
        let score = if remat.is_some() {
            0
        } else if !val_non_trap[vi] {
            1
        } else {
            let density = ((u64::from(val_weight[vi].max(1)) << 12) / dampened_len)
                .clamp(2, (1u64 << 52) - 1);
            (depth_tier << 52) | density
        };
        let def_ld = if def_block[vi] != u32::MAX {
            loop_depth[def_block[vi] as usize]
        } else {
            0
        };
        let remat_hoisted = remat.is_some() && max_use_loop_depth[vi] > def_ld;
        let iv = Interval {
            seg_off,
            seg_len,
            traced: ir.val_ref_kind(Val(vi as u32)).is_traced(),
            val: vi as u32,
            start: s,
            end: e,
            ty,
            clob_gp: cgp,
            clob_fp: cfp,
            score,
            remat,
            remat_addr: val_remat_addr[vi],
            remat_hoisted,
        };
        if ty.is_fp() {
            fp_ivs.push(iv);
        } else {
            gp_ivs.push(iv);
        }
    }
    gp_ivs.sort_unstable_by_key(|iv| (iv.start, iv.end, iv.val));
    fp_ivs.sort_unstable_by_key(|iv| (iv.start, iv.end, iv.val));

    // Per-function allocatable GP register table (reclaiming unused X25/X26/X27 when safe).
    let mut gp_alloc_buf = [Reg::X0; 24];
    gp_alloc_buf[..GP_ALLOC.len()].copy_from_slice(&GP_ALLOC);
    let mut n_gp_alloc = GP_ALLOC.len();
    if cfg.allow_x25 {
        gp_alloc_buf[n_gp_alloc] = Reg::X25;
        n_gp_alloc += 1;
    }
    if cfg.allow_x26 && (cfg.x26_fixed_mem || !has_any_call_or_tail) {
        gp_alloc_buf[n_gp_alloc] = Reg::X26;
        n_gp_alloc += 1;
    }
    if cfg.allow_x27 && !has_any_call_or_tail {
        gp_alloc_buf[n_gp_alloc] = Reg::X27;
        n_gp_alloc += 1;
    }
    let gp_alloc = &gp_alloc_buf[..n_gp_alloc];

    // 5. Linear scan for GP and FP/V128 with lifetime-hole reuse, vote-counted coalescing, ABI hints, remat, and weighted eviction.
    let mut locs = vec![A64Loc::Gp(Reg::X0); n_vals];
    reset_fill(&mut scratch.assigned, n_vals, false);
    let assigned = &mut scratch.assigned;
    // 5a. GP scan
    reset_clear(&mut scratch.active_gp);
    let active_gp = &mut scratch.active_gp;
    for iv in gp_ivs.iter() {
        active_gp.retain(|a| a.end > iv.start);
        let mut used = 0u32;
        for a in active_gp.iter() {
            if active_overlaps_iv(a, iv, segs_pool) {
                used |= 1u32 << gp_alloc[a.reg_idx].0;
            }
        }
        let forbid = used | iv.clob_gp | reserved_gp;
        let max_ri = if iv.remat.is_some() && !iv.remat_hoisted {
            GP_CALLER_COUNT
        } else {
            gp_alloc.len()
        };

        // 1. Vote-counted coalescing peer already assigned a non-interfering reg.
        let mut chosen: Option<(usize, Reg)> = None;
        {
            let mut cands: [(usize, Reg, u8); 4] = [(0, Reg::X0, 0); 4];
            let mut n_cands = 0usize;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX
                    && assigned[peer as usize]
                    && let A64Loc::Gp(g) = locs[peer as usize]
                    && (forbid & (1u32 << g.0)) == 0
                    && let Some(ri) = gp_alloc[..max_ri].iter().position(|&x| x == g)
                {
                    if let Some(slot) = cands[..n_cands].iter_mut().find(|c| c.0 == ri) {
                        slot.2 += 1;
                    } else if n_cands < 4 {
                        cands[n_cands] = (ri, g, 1);
                        n_cands += 1;
                    }
                }
            }
            let mut best_votes = 0u8;
            for &(ri, g, votes) in &cands[..n_cands] {
                if votes > best_votes {
                    best_votes = votes;
                    chosen = Some((ri, g));
                }
            }
        }
        // 2. Direct ABI hint register.
        if chosen.is_none()
            && let Some(g) = hint_gp[iv.val as usize]
            && (forbid & (1u32 << g.0)) == 0
            && let Some(ri) = gp_alloc[..max_ri].iter().position(|&x| x == g)
        {
            chosen = Some((ri, g));
        }
        // 3. Forward peer ABI hint & peer clobber avoidance.
        if chosen.is_none() {
            let mut peer_avoid = 0u32;
            let mut peer_hint: Option<Reg> = None;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX && !assigned[peer as usize] {
                    peer_avoid |= val_clob_gp[peer as usize];
                    if peer_hint.is_none() {
                        peer_hint = hint_gp[peer as usize];
                    }
                }
            }
            if let Some(g) = peer_hint
                && ((forbid | peer_avoid) & (1u32 << g.0)) == 0
                && let Some(ri) = gp_alloc[..max_ri].iter().position(|&x| x == g)
            {
                chosen = Some((ri, g));
            }
            if chosen.is_none() && peer_avoid != 0 {
                let avoid_mask = forbid | peer_avoid;
                if let Some((ri, &r)) = gp_alloc[..max_ri]
                    .iter()
                    .enumerate()
                    .find(|&(_, &r)| (avoid_mask & (1u32 << r.0)) == 0)
                {
                    chosen = Some((ri, r));
                }
            }
            if chosen.is_none()
                && let Some((ri, &r)) = gp_alloc[..max_ri]
                    .iter()
                    .enumerate()
                    .find(|&(_, &r)| (forbid & (1u32 << r.0)) == 0)
            {
                chosen = Some((ri, r));
            }
        }

        if let Some((ri, r)) = chosen {
            locs[iv.val as usize] = A64Loc::Gp(r);
            assigned[iv.val as usize] = true;
            active_gp.push(ActiveEntry {
                end: iv.end,
                seg_off: iv.seg_off,
                seg_len: iv.seg_len,
                reg_idx: ri,
                val: iv.val,
                start: iv.start,
                score: iv.score,
                remat: iv.remat,
                remat_addr: iv.remat_addr,
                pinned_by_remat: false,
            });
        } else if let Some(rc) = iv.remat {
            locs[iv.val as usize] = A64Loc::Remat(rc);
            assigned[iv.val as usize] = true;
        } else {
            let try_remat_addr = |cand_start: u32,
                                  cand_end: u32,
                                  cand_clob_gp: u32,
                                  ra: Option<(u32, i32, bool)>,
                                  locs: &[A64Loc],
                                  assigned: &[bool],
                                  active: &mut [ActiveEntry]|
             -> Option<A64Loc> {
                let (base_u, disp, is64) = ra?;
                let bi = base_u as usize;
                if !assigned[bi] {
                    return None;
                }
                let A64Loc::Gp(bg) = locs[bi] else {
                    return None;
                };
                if (cand_clob_gp & (1u32 << bg.0)) != 0 {
                    return None;
                }
                let (bs, be, bseg) = val_iv_span[bi];
                if bseg != 0 || bs > cand_start || cand_end > be {
                    return None;
                }
                let entry = active.iter_mut().find(|a| a.val == base_u)?;
                entry.pinned_by_remat = true;
                Some(A64Loc::RematAddr {
                    base_val: Val(base_u),
                    base_reg: bg,
                    disp,
                    is64,
                })
            };
            // Find the lowest-cost evictable register (evicting ALL active entries on `ri` overlapping `iv`).
            let mut best_ri: Option<(usize, u64, usize, u32)> = None;
            for (ri, &r) in gp_alloc[..max_ri].iter().enumerate() {
                if ((iv.clob_gp | reserved_gp) & (1u32 << r.0)) != 0 {
                    continue;
                }
                let (mut cnt, mut max_sc, mut max_end) = (0usize, 0u64, 0u32);
                let mut ok = true;
                for a in active_gp.iter() {
                    if a.reg_idx == ri && active_overlaps_iv(a, iv, segs_pool) {
                        if a.pinned_by_remat || a.score > iv.score {
                            ok = false;
                            break;
                        }
                        cnt += 1;
                        if a.score > max_sc {
                            max_sc = a.score;
                        }
                        if a.end > max_end {
                            max_end = a.end;
                        }
                    }
                }
                if !ok || cnt == 0 {
                    continue;
                }
                if max_sc == iv.score && !(cnt == 1 && max_end > iv.end) {
                    continue;
                }
                let better = match best_ri {
                    None => true,
                    Some((_, bsc, bcnt, bend)) => {
                        (max_sc, cnt, Reverse(max_end)) < (bsc, bcnt, Reverse(bend))
                    }
                };
                if better {
                    best_ri = Some((ri, max_sc, cnt, max_end));
                }
            }
            let avoid_real_spill = best_ri.is_none_or(|(_, bsc, _, _)| bsc >= 2);
            if avoid_real_spill
                && let Some(ra_loc) = try_remat_addr(
                    iv.start,
                    iv.end,
                    iv.clob_gp,
                    iv.remat_addr,
                    &locs,
                    assigned,
                    active_gp,
                )
            {
                locs[iv.val as usize] = ra_loc;
                assigned[iv.val as usize] = true;
            } else if let Some((ri, _, _, _)) = best_ri {
                let r = gp_alloc[ri];
                let mut evicted: Vec<ActiveEntry> = Vec::new();
                let mut i = active_gp.len();
                while i > 0 {
                    i -= 1;
                    if active_gp[i].reg_idx == ri
                        && active_overlaps_iv(&active_gp[i], iv, segs_pool)
                    {
                        evicted.push(active_gp.swap_remove(i));
                    }
                }
                for ev in evicted {
                    if let Some(rc) = ev.remat {
                        locs[ev.val as usize] = A64Loc::Remat(rc);
                    } else if let Some(ra_loc) = try_remat_addr(
                        ev.start,
                        ev.end,
                        val_clob_gp[ev.val as usize],
                        ev.remat_addr,
                        &locs,
                        assigned,
                        active_gp,
                    ) {
                        locs[ev.val as usize] = ra_loc;
                    } else {
                        locs[ev.val as usize] = A64Loc::Spill(PENDING_SPILL);
                    }
                }
                locs[iv.val as usize] = A64Loc::Gp(r);
                assigned[iv.val as usize] = true;
                active_gp.push(ActiveEntry {
                    end: iv.end,
                    seg_off: iv.seg_off,
                    seg_len: iv.seg_len,
                    reg_idx: ri,
                    val: iv.val,
                    start: iv.start,
                    score: iv.score,
                    remat: None,
                    remat_addr: iv.remat_addr,
                    pinned_by_remat: false,
                });
            } else {
                locs[iv.val as usize] = A64Loc::Spill(PENDING_SPILL);
                assigned[iv.val as usize] = true;
            }
        }
    }

    // 5b. FP / V128 scan
    reset_clear(&mut scratch.active_fp);
    let active_fp = &mut scratch.active_fp;
    for iv in fp_ivs.iter() {
        active_fp.retain(|a| a.end > iv.start);
        let mut used = 0u32;
        for a in active_fp.iter() {
            if active_overlaps_iv(a, iv, segs_pool) {
                used |= 1u32 << FP_ALLOC[a.reg_idx].0;
            }
        }
        let forbid = used | iv.clob_fp;

        let mut chosen: Option<(usize, VReg)> = None;
        {
            let mut cands: [(usize, VReg, u8); 4] = [(0, VReg::V0, 0); 4];
            let mut n_cands = 0usize;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX
                    && assigned[peer as usize]
                    && let A64Loc::Fp(v) = locs[peer as usize]
                    && (forbid & (1u32 << v.0)) == 0
                    && let Some(ri) = FP_ALLOC.iter().position(|&x| x == v)
                {
                    if let Some(slot) = cands[..n_cands].iter_mut().find(|c| c.0 == ri) {
                        slot.2 += 1;
                    } else if n_cands < 4 {
                        cands[n_cands] = (ri, v, 1);
                        n_cands += 1;
                    }
                }
            }
            let mut best_votes = 0u8;
            for &(ri, v, votes) in &cands[..n_cands] {
                if votes > best_votes {
                    best_votes = votes;
                    chosen = Some((ri, v));
                }
            }
        }
        if chosen.is_none()
            && let Some(v) = hint_fp[iv.val as usize]
            && (forbid & (1u32 << v.0)) == 0
            && let Some(ri) = FP_ALLOC.iter().position(|&x| x == v)
        {
            chosen = Some((ri, v));
        }
        if chosen.is_none() {
            let mut peer_avoid = 0u32;
            let mut peer_hint: Option<VReg> = None;
            for &peer in &hint_peers[iv.val as usize] {
                if peer != u32::MAX && !assigned[peer as usize] {
                    peer_avoid |= val_clob_fp[peer as usize];
                    if peer_hint.is_none() {
                        peer_hint = hint_fp[peer as usize];
                    }
                }
            }
            if let Some(v) = peer_hint
                && ((forbid | peer_avoid) & (1u32 << v.0)) == 0
                && let Some(ri) = FP_ALLOC.iter().position(|&x| x == v)
            {
                chosen = Some((ri, v));
            }
            if chosen.is_none() && peer_avoid != 0 {
                let avoid_mask = forbid | peer_avoid;
                if let Some((ri, &v)) = FP_ALLOC
                    .iter()
                    .enumerate()
                    .find(|&(_, &v)| (avoid_mask & (1u32 << v.0)) == 0)
                {
                    chosen = Some((ri, v));
                }
            }
            if chosen.is_none()
                && let Some((ri, &v)) = FP_ALLOC
                    .iter()
                    .enumerate()
                    .find(|&(_, &v)| (forbid & (1u32 << v.0)) == 0)
            {
                chosen = Some((ri, v));
            }
        }

        if let Some((ri, v)) = chosen {
            locs[iv.val as usize] = A64Loc::Fp(v);
            assigned[iv.val as usize] = true;
            active_fp.push(ActiveEntry {
                end: iv.end,
                seg_off: iv.seg_off,
                seg_len: iv.seg_len,
                reg_idx: ri,
                val: iv.val,
                start: iv.start,
                score: iv.score,
                remat: None,
                remat_addr: None,
                pinned_by_remat: false,
            });
        } else {
            let mut best_ri: Option<(usize, u64, usize, u32)> = None;
            for (ri, &v) in FP_ALLOC.iter().enumerate() {
                if (iv.clob_fp & (1u32 << v.0)) != 0 {
                    continue;
                }
                let (mut cnt, mut max_sc, mut max_end) = (0usize, 0u64, 0u32);
                let mut ok = true;
                for a in active_fp.iter() {
                    if a.reg_idx == ri && active_overlaps_iv(a, iv, segs_pool) {
                        if a.score > iv.score {
                            ok = false;
                            break;
                        }
                        cnt += 1;
                        if a.score > max_sc {
                            max_sc = a.score;
                        }
                        if a.end > max_end {
                            max_end = a.end;
                        }
                    }
                }
                if !ok || cnt == 0 {
                    continue;
                }
                if max_sc == iv.score && !(cnt == 1 && max_end > iv.end) {
                    continue;
                }
                let better = match best_ri {
                    None => true,
                    Some((_, bsc, bcnt, bend)) => {
                        (max_sc, cnt, Reverse(max_end)) < (bsc, bcnt, Reverse(bend))
                    }
                };
                if better {
                    best_ri = Some((ri, max_sc, cnt, max_end));
                }
            }
            if let Some((ri, _, _, _)) = best_ri {
                let v = FP_ALLOC[ri];
                let mut i = active_fp.len();
                while i > 0 {
                    i -= 1;
                    if active_fp[i].reg_idx == ri
                        && active_overlaps_iv(&active_fp[i], iv, segs_pool)
                    {
                        let ev = active_fp.swap_remove(i);
                        locs[ev.val as usize] = A64Loc::Spill(PENDING_SPILL);
                    }
                }
                locs[iv.val as usize] = A64Loc::Fp(v);
                assigned[iv.val as usize] = true;
                active_fp.push(ActiveEntry {
                    end: iv.end,
                    seg_off: iv.seg_off,
                    seg_len: iv.seg_len,
                    reg_idx: ri,
                    val: iv.val,
                    start: iv.start,
                    score: iv.score,
                    remat: None,
                    remat_addr: None,
                    pinned_by_remat: false,
                });
            } else {
                locs[iv.val as usize] = A64Loc::Spill(PENDING_SPILL);
                assigned[iv.val as usize] = true;
            }
        }
    }

    let mut spills: Vec<_> = gp_ivs
        .iter()
        .chain(fp_ivs.iter())
        .filter(|iv| locs[iv.val as usize] == A64Loc::Spill(PENDING_SPILL))
        .collect();
    let bytes = color_spills(&mut spills, segs_pool, hint_peers, &mut locs, budget)?;
    let next_spill = pack_spill_slots(&spills, &mut locs, val_weight, bytes, budget)?;

    // 6. Compute exact callee-saved GP/FP sets and 16-byte aligned stack frame layout:
    //   [sp + 0 .. max_out_args]                  : outgoing stack args
    //   [sp + ret_buf_off .. + max_ret_buf]       : overflow return buffer
    //   [sp + spill_base .. + next_spill]         : SSA spills
    //   [sp + saved_ret_ptr_off]                  : optional saved caller ret_spill_ptr
    //   [sp + saved_fp_base ..]                   : saved V8..V15 (16 bytes each)
    //   [sp + saved_gp_base ..]                   : saved GP subset, highest register first
    //   [sp + saved_fp_lr_off ..]                 : FP and LR (when has_calls)
    let mut used_gp_mask = reserved_gp;
    let mut used_fp_mask = 0u32;
    for (vi, &loc) in locs.iter().enumerate() {
        if !assigned[vi] {
            continue;
        }
        match loc {
            A64Loc::Gp(r) if (19..=23).contains(&r.0) || (25..=27).contains(&r.0) => {
                used_gp_mask |= 1u32 << r.0;
            }
            A64Loc::Fp(v) if (8..=15).contains(&v.0) => used_fp_mask |= 1u32 << v.0,
            _ => {}
        }
    }
    let mut used_callee_gp = Vec::new();
    for r in [
        Reg::X19,
        Reg::X20,
        Reg::X21,
        Reg::X22,
        Reg::X23,
        Reg::X25,
        Reg::X26,
        Reg::X27,
    ] {
        if (used_gp_mask & (1u32 << r.0)) != 0 {
            used_callee_gp.push(r);
        }
    }
    let mut used_callee_fp = Vec::new();
    for v in [
        VReg::V8,
        VReg::V9,
        VReg::V10,
        VReg::V11,
        VReg::V12,
        VReg::V13,
        VReg::V14,
        VReg::V15,
    ] {
        if (used_fp_mask & (1u32 << v.0)) != 0 {
            used_callee_fp.push(v);
        }
    }

    let ret_buf_off = max_out_args;
    let spill_base = align_i32(ret_buf_off + max_ret_buf, 16)?;
    if spill_base > 0 {
        for loc in &mut locs {
            if let A64Loc::Spill(off) = loc {
                *off = off
                    .checked_add(spill_base)
                    .ok_or("aarch64: spill base overflow")?;
            }
        }
    }
    let mut cur = spill_base + next_spill;
    let self_ret_stack_bytes = layout_tys_stack_bytes(&ir.result_tys)?;
    let saved_ret_ptr_off = if self_ret_stack_bytes > 0 {
        cur = align_i32(cur, 8)?;
        let off = cur;
        cur += 8;
        Some(off)
    } else {
        None
    };
    let store_saved_ctx_off = if needs_store_saved_ctx {
        cur = align_i32(cur, 8)?;
        let off = cur;
        cur += 8;
        Some(off)
    } else {
        None
    };
    let cont_buf_bytes = if max_cont_buf_words > 0 {
        let raw = i32::try_from(max_cont_buf_words.saturating_mul(8))
            .map_err(|_| "aarch64: continuation payload buffer overflow")?;
        align_i32(raw, 16)?
    } else {
        0
    };
    let cont_buf_off = if cont_buf_bytes > 0 {
        cur = align_i32(cur, 16)?;
        let off = cur;
        cur = cur
            .checked_add(cont_buf_bytes)
            .ok_or("aarch64: continuation buffer frame overflow")?;
        off
    } else {
        0
    };

    cur = align_i32(cur, 16)?;
    let saved_fp_base = cur;
    cur += used_callee_fp.len() as i32 * 16;
    let gp_bytes = used_callee_gp.len() as i32 * 8;
    cur = align_i32(cur + gp_bytes, 16)?;
    let saved_gp_base = cur - gp_bytes;
    let saved_fp_lr_off = if has_calls {
        let off = cur;
        cur += 16;
        off
    } else {
        0
    };
    let frame_size = align_i32(cur, 16)?;
    if frame_size > MAX_FRAME_BYTES {
        return Err(format!(
            "aarch64: stack frame ({frame_size} B) exceeds {MAX_FRAME_BYTES} B"
        ));
    }

    // 6b. Build exact per-safepoint GC stack maps via reverse intra-block liveness from `saved_live_out`.
    let mut safepoints: Vec<SafepointPlan> = Vec::new();
    if has_gc_safepoints {
        reset_fill(&mut scratch.gc_live_stamp, n_vals, 0u32);
        reset_clear(&mut scratch.gc_live_vals);
        let live_stamp = &mut scratch.gc_live_stamp;
        let mut stamp = 0u32;
        let live_vals = &mut scratch.gc_live_vals;
        let insert_traced =
            |v: Val, live_stamp: &mut [u32], cur_stamp: u32, live_vals: &mut Vec<u32>| {
                let vi = v.0 as usize;
                if ir.val_ref_kind(v).is_traced()
                    && val_remat[vi].is_none()
                    && live_stamp[vi] != cur_stamp
                {
                    live_stamp[vi] = cur_stamp;
                    live_vals.push(v.0);
                }
            };
        let pushed_walked_mask = ((used_gp_mask >> 19) & 0x1f) as u8;
        let snapshot_plan = |block_id: u32,
                             inst_idx: u32,
                             allow_reg_roots: bool,
                             live_vals: &mut Vec<u32>,
                             live_stamp: &[u32],
                             cur_stamp: u32,
                             locs: &[A64Loc],
                             out: &mut Vec<SafepointPlan>|
         -> Result<(), String> {
            let mut gc_slots = Vec::new();
            let mut ext_slots = Vec::new();
            let mut gc_regs = Vec::new();
            let mut ext_regs = Vec::new();
            let mut live_callee_mask = 0u8;
            live_vals.retain(|&vi| live_stamp[vi as usize] == cur_stamp);
            for &vi in live_vals.iter() {
                let kind = ir.val_ref_kind(Val(vi));
                match locs[vi as usize] {
                    A64Loc::Spill(off) => match kind {
                        ValRefKind::GcRef => gc_slots.push(off),
                        ValRefKind::ExternRef => ext_slots.push(off),
                        ValRefKind::None => {}
                    },
                    A64Loc::Gp(r) if cfg.is_store && (19..=23).contains(&r.0) => {
                        live_callee_mask |= 1 << (r.0 - 19);
                    }
                    A64Loc::Gp(r) if allow_reg_roots => match kind {
                        ValRefKind::GcRef => gc_regs.push(r),
                        ValRefKind::ExternRef => ext_regs.push(r),
                        ValRefKind::None => {}
                    },
                    other => {
                        return Err(format!(
                            "aarch64: GC safepoint fn {} bb{block_id} inst {inst_idx}: live traced v{vi} ({kind:?}) in {other:?}",
                            ir.func_index
                        ));
                    }
                }
            }
            gc_slots.sort_unstable();
            gc_slots.dedup();
            ext_slots.sort_unstable();
            ext_slots.dedup();
            gc_regs.sort_unstable_by_key(|r| r.0);
            gc_regs.dedup();
            ext_regs.sort_unstable_by_key(|r| r.0);
            ext_regs.dedup();
            out.push(SafepointPlan {
                block_id,
                inst_idx,
                gc_slots,
                ext_slots,
                gc_regs,
                ext_regs,
                live_callee_mask,
                pushed_callee_mask: pushed_walked_mask,
            });
            Ok(())
        };

        for (oi, &bid) in block_order.iter().enumerate() {
            if !gc_safepoint_blocks[oi] {
                continue;
            }
            stamp = stamp.wrapping_add(1);
            if stamp == 0 {
                live_stamp.fill(0);
                stamp = 1;
            }
            live_vals.clear();
            if saved_live_words > 0 {
                let base = oi * saved_live_words;
                for w in 0..saved_live_words {
                    let mut bits = saved_live_out[base + w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let c = (w << 6) + tz;
                        if c < n_cb {
                            let vi = cb_vals[c];
                            insert_traced(Val(vi), live_stamp, stamp, live_vals);
                        }
                    }
                }
            } else if !saved_sparse_live_out.is_empty() {
                for &c in &saved_sparse_live_out[oi] {
                    let vi = cb_vals[c as usize];
                    insert_traced(Val(vi), live_stamp, stamp, live_vals);
                }
            }
            let bb = &ir.blocks[bid as usize];
            match bb.term {
                Term::CallCatch {
                    args, catch_args, ..
                } => {
                    for &v in ir.pool_slice(catch_args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                    snapshot_plan(
                        bid,
                        u32::MAX,
                        false,
                        live_vals,
                        live_stamp,
                        stamp,
                        &locs,
                        &mut safepoints,
                    )?;
                    for &v in ir.pool_slice(args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                }
                Term::CallIndirectCatch {
                    idx,
                    args,
                    catch_args,
                    ..
                } => {
                    for &v in ir.pool_slice(catch_args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                    snapshot_plan(
                        bid,
                        u32::MAX,
                        false,
                        live_vals,
                        live_stamp,
                        stamp,
                        &locs,
                        &mut safepoints,
                    )?;
                    insert_traced(idx, live_stamp, stamp, live_vals);
                    for &v in ir.pool_slice(args) {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    }
                }
                Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                    let arg_stack_bytes = layout_vals_stack_bytes(ir, ir.pool_slice(args))?;
                    if !cfg.is_store && arg_stack_bytes > self_param_stack {
                        safepoints.push(SafepointPlan {
                            block_id: bid,
                            inst_idx: u32::MAX,
                            gc_slots: Vec::new(),
                            ext_slots: Vec::new(),
                            gc_regs: Vec::new(),
                            ext_regs: Vec::new(),
                            live_callee_mask: 0,
                            pushed_callee_mask: pushed_walked_mask,
                        });
                    }
                    bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    });
                }
                _ => {
                    bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        insert_traced(v, live_stamp, stamp, live_vals);
                    });
                }
            }
            for (ii, inst) in bb.insts.iter().enumerate().rev() {
                if let Some(r) = inst.res {
                    live_stamp[r.0 as usize] = 0;
                }
                match inst.op {
                    Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                        for &rv in ir.pool_slice(rets) {
                            live_stamp[rv.0 as usize] = 0;
                        }
                        snapshot_plan(
                            bid,
                            ii as u32,
                            false,
                            live_vals,
                            live_stamp,
                            stamp,
                            &locs,
                            &mut safepoints,
                        )?;
                    }
                    op if op.is_cont_call() => {
                        snapshot_plan(
                            bid,
                            ii as u32,
                            false,
                            live_vals,
                            live_stamp,
                            stamp,
                            &locs,
                            &mut safepoints,
                        )?;
                    }
                    _ => {}
                }
                inst.op.for_each_use(&ir.val_pool, |v| {
                    insert_traced(v, live_stamp, stamp, live_vals);
                });
                if inst.op.is_gc_alloc() {
                    snapshot_plan(
                        bid,
                        ii as u32,
                        true,
                        live_vals,
                        live_stamp,
                        stamp,
                        &locs,
                        &mut safepoints,
                    )?;
                }
            }
            if cfg.is_store && cfg.consume_fuel && (bid == 0 || bb.is_loop_header) {
                snapshot_plan(
                    bid,
                    crate::x64::regalloc::SAFEPOINT_BLOCK_ENTRY,
                    true,
                    live_vals,
                    live_stamp,
                    stamp,
                    &locs,
                    &mut safepoints,
                )?;
            }
        }
        safepoints.sort_unstable_by_key(|sp| (sp.block_id, sp.inst_idx));
        if saved_live_out.capacity() <= SCRATCH_RECYCLE_CAP {
            scratch.live_out = saved_live_out;
        }
    }

    Ok(A64AllocResult {
        cached_host_ro,
        optimize_for_size: cfg.optimize_for_size,
        locs,
        block_order,
        used_callee_gp,
        used_callee_fp,
        saved_gp_base,
        saved_fp_base,
        saved_fp_lr_off,
        ret_buf_off,
        saved_ret_ptr_off,
        store_saved_ctx_off,
        cont_buf_off,
        cont_buf_bytes,
        frame_size,
        has_calls,
        safepoints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spill_colors_follow_liveness_order_and_prefer_peers() {
        let interval = |val, start, end, ty| Interval {
            val,
            start,
            end,
            traced: false,
            seg_off: 0,
            seg_len: 0,
            ty,
            clob_gp: 0,
            clob_fp: 0,
            score: 0,
            remat: None,
            remat_addr: None,
            remat_hoisted: false,
        };
        // v1 was evicted after v2 spilled, but expires before v0 starts.
        // v2 fits v0's hole. v3 conflicts with both occupants of that color.
        // v6 picks its peer v0 even though v3's color expired first.
        let mut intervals = [
            interval(0, 10, 50, Ty::I64),
            interval(2, 22, 39, Ty::I32),
            interval(1, 0, 10, Ty::F64),
            interval(3, 30, 41, Ty::F32),
            interval(4, 20, 48, Ty::V128),
            interval(5, 22, 40, Ty::V128),
            interval(6, 50, 54, Ty::I64),
            interval(7, 54, 60, Ty::I64),
        ];
        intervals[7].traced = true;
        intervals[0].seg_len = 2;
        intervals[4].seg_off = 2;
        intervals[4].seg_len = 2;
        let pool = [(10, 22), (40, 50), (20, 22), (40, 48)];
        let mut peers = [[u32::MAX; 4]; 8];
        peers[2][0] = 0;
        peers[3][0] = 0;
        peers[6][0] = 0;

        let mut locs = [A64Loc::Spill(PENDING_SPILL); 8];
        let mut spills = intervals.each_ref();
        let bytes = color_spills(&mut spills, &pool, &peers, &mut locs, None).unwrap();
        assert_eq!(bytes, 40);
        assert_ne!(locs[6], locs[7]);
        assert_eq!(locs[0], locs[1]);
        assert_eq!(locs[0], locs[2]);
        assert_ne!(locs[0], locs[3]);
        assert_eq!(locs[0], locs[6]);
        assert_eq!(locs[4], locs[5]);
        assert_ne!(locs[0], locs[4]);

        let weights = [10, 10, 10, 1, 10, 10, 10, 1];
        let packed = pack_spill_slots(&spills, &mut locs, &weights, bytes, None).unwrap();
        assert_eq!(packed, bytes);
        assert_eq!(locs[0], A64Loc::Spill(0));
        assert_eq!(locs[4], A64Loc::Spill(16));
        assert_eq!(locs[3], A64Loc::Spill(8)); // Fill the alignment gap before v4.
    }
}
