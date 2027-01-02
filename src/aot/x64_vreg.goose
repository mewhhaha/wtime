namespace waot;

import std;
import aot.native_guards;
import binary;
import types.types;
import decode.module;
import validate.subtype;
import aot.x64_asm;
import aot.x64_dce;
import aot.x64_reuse;
import aot.x64_numeric;
import aot.x64_simd;
import aot.host_range;

// Fast virtual operand stack and hot-local register allocator for x86-64 AOT.
//
// Invariants:
// - Runtime fixed registers: R12 (mem0 base), R13 (mem0 len), R14 (globals), R15 (ctx), RBP, RSP.
// - Pinned hot locals use up to 5 callee-saved GP regs from [RBX, R8, R9, R10, RSI].
//   * Each function saves/restores ONLY the subset it assigns, in prologue/epilogue/tail-calls.
//   * Direct calls preserve pinned locals when the whole module uses this convention.
//   * Imports, indirect calls, and clobbering helpers spill/reload [R8, R9, R10, RSI].
// - Scratch pool uses [RAX, RCX, RDX, RDI, R11] (disjoint from pinned local regs!).
// - vstack holds ONLY unspilled virtual operands sitting logically above [RSP].
//   Operands below vstack[0] live on [RSP] in exact Wasm stack order.

const VK_REG: u8 = 0;
const VK_IMM: u8 = 1;
const VK_LOCAL: u8 = 2;
const VK_XMM: u8 = 3;
const VK_VLOCAL: u8 = 4;
const VK_F32: u8 = 5;
const VK_F64: u8 = 6;
// An address in memory 0 that only the load or store that takes it computes:
// reg * (1 << ubound) + imm. zext32 tells whether the entry owns the register.
const VK_ADDRESS: u8 = 7;

const VS_PIN_REGS: u8[5] = [3, 8, 9, 10, 6]; // RBX, R8, R9, R10, RSI (all callee-saved!)
const VS_SCRATCH_REGS: u8[5] = [0, 1, 2, 7, 11]; // RAX, RCX, RDX, RDI, R11
const VS_XMM_SCRATCH: u8[4] = [0, 1, 2, 3]; // XMM0..XMM3
const VS_XMM_PIN: u8[12] = [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]; // XMM4..XMM15

struct VVal {
    kind: u8 = 0,
    reg: u8 = 0,
    is64: bool = false,
    zext32: bool = false,
    local_idx: u32 = 0,
    imm: u64 = 0,
    base_loc: i32 = -1,
    base_off: u32 = 0,
    ubound: u32 = 0, // 0 = unknown; 1..0x7FFFFFFF = proven 0 <= (full 64-bit reg) <= ubound
}

struct GuardChainStep {
    add_off: u64 = 0,
    arg1_imm: u64 = 0,
}

struct ColdTrapStub {
    cold_lbl: i64 = 0,
    func_lbl: i64 = 0,
    arg0: u32 = 0,
    has_arg: bool = false,
}

struct ColdCallArg {
    wide_param: bool = true, // false for i32, whose upper half is unspecified
    mode: u8 = 0, // 0=pinned_reg, 1=imm, 2=[rbp+disp], 3=reg+disp
    is64: bool = true,
    reg: u8 = 0,
    disp: i32 = 0,
    imm: u64 = 0,
}

struct ColdCallStub {
    cold_lbl: i64 = 0,
    resume_lbl: i64 = 0,
    fast_lbl: i64 = 0,
    args_start: i32 = 0,
    args_len: u8 = 0,
    ret_lo: i8 = -1, // GP register receiving result lane 0
    ret_hi: i8 = -1, // GP register receiving result lane 1
    ret_xmm: i8 = 0, // 0=XMM0, 4..15=move XMM0 -> ret_xmm on cold stub
    live_below: u32 = 0,
    vcache_mask: u16 = 0,
}

// Out-of-line slow-path stub emitted at the end of .text when global[g] != 0.
// arg1 is resolved at recording time so stubs can be emitted after all bodies.
struct ColdGuardStub {
    cold_lbl: i64 = 0,
    resume_lbl: i64 = 0,
    func_lbl: i64 = 0,
    dst: u8 = 0,
    is_void: bool = false,
    arg0_mode: u8 = 0, // 0=reg, 1=imm, 2=[rbp+disp]
    arg0_reg: u8 = 0,
    arg0_disp: i32 = 0,
    arg0_imm: u64 = 0,
    arg1_mode: u8 = 0, // 0=reg, 1=imm, 2=[rbp+disp]
    arg1_reg: u8 = 0,
    arg1_disp: i32 = 0,
    arg1_imm: u64 = 0,
    live_below: u32 = 0,
    vcache_mask: u16 = 0,
    chain_start: i32 = 0,
    chain_len: u16 = 0,
}

root struct ColdStubPool {
    allow_traps: bool = false,
    traps_unreachable: i64 = -1,
    memcpy_lbl: i64 = -1,
    memcpy_used: bool = false,
    memset_lbl: i64 = -1,
    memset_used: bool = false,
    memmove_lbl: i64 = -1,
    memmove_used: bool = false,
    mem_grow_lbl: i64 = -1,
    mem_grow_used: bool = false,
    use_fast_dispatch: bool = false,
    fast_dispatch: i64[>..] = [],
    guards: ColdGuardStub[>..] = [],
    chain: GuardChainStep[>..] = [],
    traps: ColdTrapStub[>..] = [],
    calls: ColdCallStub[>..] = [],
    call_args: ColdCallArg[>..] = [],
}

const IL_DEAD_DEF: u8 = 1;
const IL_BB_ONLY: u8 = 2;
const IL_LAST_USE: u8 = 4;
const IL_NOOP_GLOBAL: u8 = 8;
const IL_BLOCK_RES: u8 = 16;

struct VsScopeMark {
    bound: i32 = 0,
    gslack: i32 = 0,
    bound_mod: i32 = 0,
    boff: i32 = 0,
    min_len: i32 = 0,
    cmp: i32 = 0,
    cmp_kill: i32 = 0,
}

root struct X64VState {
    reuse: X64CheckReuse = X64CheckReuse {},
    inline_budget: i64 = 384,
    checked_inline_reserve: i32 = 0,
    // End of a packed field sequence and its available copy source in XMM8..9.
    packed_store_end: i64 = -1,
    packed_base: u32 = 0,
    packed_bytes: u64 = 0,
    active: bool = false,
    allow_cold_calls: bool = false,
    // Compressed output: the two branches of an out-of-line call cost more than the inline code.
    inline_views: bool = false,
    save_heights: bool = false,
    has_stack_restore: bool = false,
    saved_blocks: u8[>..] = [],
    stack: VVal[>..] = [],
    live_mask: u32 = 0,
    pinned_mask: u32 = 0,
    vol_pinned_mask: u32 = 0,
    xmm_live_mask: u32 = 0,
    xmm_pinned_mask: u32 = 0,
    // Per-local mapping: -1 = stack slot [RBP - offsets[i+1]], >=0 = GP reg number
    local_reg: i8[>..] = [],
    local_is_32: bool[>..] = [],
    local_is_const: bool[>..] = [],
    local_const_val: u64[>..] = [],
    local_const_64: bool[>..] = [],
    local_used: bool[>..] = [],
    reg_is_i32: bool[16] = [false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false],
    frameless: bool = false,
    push_frame: bool = false,
    local_ro: bool[>..] = [],
    local_forward: bool[>..] = [],
    local_two_use: bool[>..] = [],
    local_needs_zero: bool[>..] = [],
    // Per-local mapping for v128 locals: -1 = stack slot, >=0 = XMM reg number (4..15)
    vlocal_reg: i8[>..] = [],
    // Per-local mapping for scalar f32/f64 locals pinned in XMM4..XMM15
    flocal_reg: i8[>..] = [],
    flocal_is64: bool[>..] = [],
    flocal_pinned_mask: u32 = 0,
    // List of pinned local indices (all callee-saved across defined Wasm calls!)
    pinned_locals: u32[>..] = [],
    pinned_vlocals: u32[>..] = [],
    vpin_first: i64[>..] = [],
    vpin_last: i64[>..] = [],
    pinned_flocals: u32[>..] = [],
    fpin_first: i64[>..] = [],
    fpin_last: i64[>..] = [],
    // Exact list of GP regs saved/restored in prologue/epilogue/tail-calls
    saved_regs: u8[>..] = [],
    local_disp: i32[>..] = [],
    save_base_disp: i32 = 0,
    has_clobbers: bool = false,
    has_shared_regs: bool = false,
    callee_saved_calls: bool = true,
    indirect_safe: bool = false,
    store_mode: bool = false,
    min_mem0_bytes: u64 = 0,
    // Fast internal register ABI: 0=stack ABI, 1=fast void, 2=fast scalar(RAX), 3=fast v128(XMM0)
    fast_ret_kind: u8 = 0,
    fast_ret_i32: bool = false,
    fast_epilogue_lbl: i64 = -1,
    in_hr: bool = false,
    no_bounds: bool = false,
    // Scoped proven memory-0 headroom bounds: local[idx] + bound_val[idx] <= R13
    single_def_ip: i64[>..] = [],
    copy_root: u32[>..] = [],
    cmp_facts: X64CmpFact[>..] = [],
    cmp_kill_log: i64[>..] = [],
    bound_val: u64[>..] = [],
    bound_active: u32[>..] = [],
    active_seen: i64[>..] = [], // per local, the last walk of an active list that met it
    active_walk: i64 = 0,
    bound_alias: i32[>..] = [],
    bound_alias_list: u32[>..] = [],
    bound_log_idx: u32[>..] = [],
    bound_log_old: u64[>..] = [],
    bound_mods: u32[>..] = [],
    bound_mod_prev: i32[>..] = [],
    bound_mod_mark: i32[>..] = [],
    bound_nonzero: i64 = 0,
    gslack_nonzero: i64 = 0,
    min_len_nonzero: i64 = 0,
    // Scoped guard-page slack for standalone memory64: gslack[idx] >= 0 means local[idx] < R13 + gslack[idx].
    gslack: i32[>..] = [],
    gslack_active: u32[>..] = [],
    gslack_log_idx: u32[>..] = [],
    gslack_log_old: i32[>..] = [],
    // Scoped proven headroom for `(immutable_base + C)` expressions (preserves exact u64 wrap semantics!)
    boff_base: u32[>..] = [],
    boff_add: u64[>..] = [],
    boff_val: u64[>..] = [],
    // Scoped proven unsigned lower bounds (`local[idx] >= min_len[idx]`) from dominating cold traps.
    min_len: u64[>..] = [],
    min_len_active: u32[>..] = [],
    min_len_log_idx: u32[>..] = [],
    min_len_log_old: u64[>..] = [],
    scope_marks: VsScopeMark[>..] = [],
    // Basic-block write-back v128 cache in unused XMM4..XMM15 (zero call spills; preserved by ColdCallStub!)
    vcache_regs: i8[4] = [-1, -1, -1, -1],
    vcache_locals: i32[4] = [-1, -1, -1, -1],
    vcache_dirty: bool[4] = [false, false, false, false],
    vcache_bb_only: bool[4] = [false, false, false, false],
    vcache_count: i32 = 0,
    vcache_next: i32 = 0,
    vcache_active: bool = false,
    v_bb_only: bool[>..] = [],
    // Basic-block deferred i64x2 scalar-pair local: vpair_lo/hi are always owned VK_REG (in live_mask) or VK_IMM.
    vpair_loc: i32 = -1,
    vpair_bb_only: bool = false,
    vpair_lo: VVal = VVal {},
    vpair_hi: VVal = VVal {},
    // Basic-block write-back GP scratch-reg local cache: gp_cache[r] = unpinned scalar local idx, or -1
    gp_cache: i32[16] = [-1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1],
    gp_dirty: bool[16] = [false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false],
    gp_zext32: bool[16] = [false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false],
    gp_cache_dirty: bool = false,
    // Basic-block constant cache for IL_BB_ONLY scalar immediate writes (0 registers used!)
    gp_const_loc: i32[4] = [-1, -1, -1, -1],
    gp_const_val: u64[4] = [0, 0, 0, 0],
    gp_const_64: bool[4] = [false, false, false, false],
    gp_const_next: i32 = 0,
    gp_const_dirty: bool = false,
    param_used: bool[>..] = [],
    param_bb_only: bool[>..] = [],
    param_needs_home: bool[>..] = [],
    body_start: i64 = 0,
    straight_ip: i64 = 0x7FFFFFFFFFFFFFFF, // the next long run of arithmetic
    insn_liveness: u8[>..] = [],
    block_loop_ips: i64[>..] = [],
    sw_cand_ips: i64[>..] = [],
}

inline fn vs_is_sw_cand(cands: const i64[:], ip: i64) -> bool {
    for c in cands { if c == ip { return true; } }
    return false;
}

// Reset all fields of a reusable worker `X64VState` while retaining vector capacities.
fn vs_reset(vs: X64VState&) {
    vs.reuse = X64CheckReuse {};
    vs.inline_budget = 384;
    vs.checked_inline_reserve = 0;
    vs.packed_store_end = -1;
    vs.packed_base = 0;
    vs.packed_bytes = 0;
    vs.active = false;
    vs.allow_cold_calls = false;
    vs.save_heights = false;
    vs.has_stack_restore = false;
    vs.saved_blocks.clear();
    vs.stack.clear();
    vs.live_mask = 0;
    vs.pinned_mask = 0;
    vs.vol_pinned_mask = 0;
    vs.xmm_live_mask = 0;
    vs.xmm_pinned_mask = 0;
    vs.local_reg.clear();
    vs.local_is_32.clear();
    vs.local_is_const.clear();
    vs.local_const_val.clear();
    vs.local_const_64.clear();
    vs.local_used.clear();
    for i in 0..16 { vs.reg_is_i32[i] = false; }
    vs.frameless = false;
    vs.push_frame = false;
    vs.local_ro.clear();
    vs.local_forward.clear();
    vs.local_two_use.clear();
    vs.local_needs_zero.clear();
    vs.vlocal_reg.clear();
    vs.flocal_reg.clear();
    vs.flocal_is64.clear();
    vs.flocal_pinned_mask = 0;
    vs.pinned_locals.clear();
    vs.pinned_vlocals.clear();
    vs.vpin_first.clear();
    vs.vpin_last.clear();
    vs.pinned_flocals.clear();
    vs.fpin_first.clear();
    vs.fpin_last.clear();
    vs.saved_regs.clear();
    vs.local_disp.clear();
    vs.save_base_disp = 0;
    vs.has_clobbers = false;
    vs.has_shared_regs = false;
    vs.callee_saved_calls = true;
    vs.indirect_safe = false;
    vs.store_mode = false;
    vs.min_mem0_bytes = 0;
    vs.fast_ret_kind = 0;
    vs.fast_ret_i32 = false;
    vs.fast_epilogue_lbl = -1;
    vs.in_hr = false;
    vs.no_bounds = false;
    vs.single_def_ip.clear();
    vs.copy_root.clear();
    vs.cmp_facts.clear();
    vs.cmp_kill_log.clear();
    vs.bound_val.clear();
    vs.bound_active.clear();
    vs.bound_alias.clear();
    vs.bound_alias_list.clear();
    vs.bound_log_idx.clear();
    vs.bound_log_old.clear();
    vs.bound_mods.clear();
    vs.bound_mod_prev.clear();
    vs.bound_mod_mark.clear();
    vs.bound_nonzero = 0;
    vs.gslack_nonzero = 0;
    vs.min_len_nonzero = 0;
    vs.gslack.clear();
    vs.gslack_active.clear();
    vs.gslack_log_idx.clear();
    vs.gslack_log_old.clear();
    vs.boff_base.clear();
    vs.boff_add.clear();
    vs.boff_val.clear();
    vs.min_len.clear();
    vs.min_len_active.clear();
    vs.min_len_log_idx.clear();
    vs.min_len_log_old.clear();
    vs.scope_marks.clear();
    for i in 0..4 {
        vs.vcache_regs[i] = -1;
        vs.vcache_locals[i] = -1;
        vs.vcache_dirty[i] = false;
        vs.vcache_bb_only[i] = false;
        vs.gp_const_loc[i] = -1;
        vs.gp_const_val[i] = 0;
        vs.gp_const_64[i] = false;
    }
    vs.vcache_count = 0;
    vs.vcache_next = 0;
    vs.vcache_active = false;
    vs.v_bb_only.clear();
    vs.vpair_loc = -1;
    vs.vpair_bb_only = false;
    vs.vpair_lo = VVal {};
    vs.vpair_hi = VVal {};
    for i in 0..16 {
        vs.gp_cache[i] = -1;
        vs.gp_dirty[i] = false;
        vs.gp_zext32[i] = false;
    }
    vs.gp_cache_dirty = false;
    vs.gp_const_next = 0;
    vs.gp_const_dirty = false;
    vs.param_used.clear();
    vs.param_bb_only.clear();
    vs.param_needs_home.clear();
    vs.body_start = 0;
    vs.straight_ip = 0x7FFFFFFFFFFFFFFF;
    vs.insn_liveness.clear();
    vs.block_loop_ips.clear();
    vs.sw_cand_ips.clear();
}

inline fn vs_insn_live(vs: const X64VState&, ip: i64) -> u8 {
    let rel = ip - vs.body_start;
    if rel >= 0 && rel < vs.insn_liveness.len { return vs.insn_liveness[rel]; }
    return 0;
}

fn vs_block_saves_height(vs: const X64VState&, ip: i64) -> bool {
    if !vs.save_heights { return false; }
    if vs.saved_blocks.len == 0 { return true; }
    let rel = ip - vs.body_start;
    return rel < 0 || rel >= vs.saved_blocks.len || vs.saved_blocks[rel] != 0;
}

fn vs_gpconst_clear(vs: X64VState&) {
    if !vs.gp_const_dirty { return; }
    for i in 0..4 { vs.gp_const_loc[i] = -1; }
    vs.gp_const_dirty = false;
}

fn vs_gpconst_kill(vs: X64VState&, idx: u32) {
    if !vs.gp_const_dirty { return; }
    let t = idx as i32;
    for i in 0..4 {
        if vs.gp_const_loc[i] == t { vs.gp_const_loc[i] = -1; }
    }
}

fn vs_gpconst_find(vs: const X64VState&, idx: u32) -> i32 {
    if !vs.gp_const_dirty { return -1; }
    let t = idx as i32;
    for i in 0..4 {
        if vs.gp_const_loc[i] == t { return i as i32; }
    }
    return -1;
}

fn vs_scalar_local_vval(vs: const X64VState&, idx: u32) -> VVal {
    if vs.gp_const_dirty && vs.local_reg[idx] < 0 {
        let cs_idx = vs_gpconst_find(vs, idx);
        if cs_idx >= 0 {
            return VVal { kind: VK_IMM, is64: vs.gp_const_64[cs_idx], imm: vs.gp_const_val[cs_idx], .. };
        }
    }
    return VVal { kind: VK_LOCAL, local_idx: idx, .. };
}

fn vs_gpconst_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    if !vs.gp_const_dirty { return; }
    if !at_cf {
        for i in 0..4 {
            let lid = vs.gp_const_loc[i];
            if lid >= 0 {
                x64_mov_mi32(a, true, RBP, vs_ldisp(vs, offsets, lid as u32), vs.gp_const_val[i] as! i32);
            }
        }
    }
    for i in 0..4 { vs.gp_const_loc[i] = -1; }
    vs.gp_const_dirty = false;
}

fn vs_gpconst_flush_local(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32) {
    if !vs.gp_const_dirty { return; }
    let t = idx as i32;
    for i in 0..4 {
        if vs.gp_const_loc[i] == t {
            x64_mov_mi32(a, true, RBP, vs_ldisp(vs, offsets, idx), vs.gp_const_val[i] as! i32);
            vs.gp_const_loc[i] = -1;
            return;
        }
    }
}

fn vs_gpconst_set(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32, imm: u64, is64: bool) {
    let t = idx as i32;
    var slot: i32 = -1;
    for i in 0..4 {
        if vs.gp_const_loc[i] == t { slot = i as i32; break; }
    }
    if slot < 0 {
        for i in 0..4 {
            if vs.gp_const_loc[i] < 0 { slot = i as i32; break; }
        }
    }
    if slot < 0 {
        slot = vs.gp_const_next;
        vs.gp_const_next = (slot + 1) & 3;
        let old = vs.gp_const_loc[slot];
        if old >= 0 {
            x64_mov_mi32(a, true, RBP, vs_ldisp(vs, offsets, old as u32), vs.gp_const_val[slot] as! i32);
        }
    }
    vs.gp_const_loc[slot] = t;
    vs.gp_const_val[slot] = imm;
    vs.gp_const_64[slot] = is64;
    vs.gp_const_dirty = true;
}

fn vs_gpcache_clear(vs: X64VState&) {
    if vs.gp_const_dirty { vs_gpconst_clear(vs); }
    if !vs.gp_cache_dirty { return; }
    vs.gp_cache[RAX] = -1; vs.gp_dirty[RAX] = false; vs.gp_zext32[RAX] = false;
    vs.gp_cache[RCX] = -1; vs.gp_dirty[RCX] = false; vs.gp_zext32[RCX] = false;
    vs.gp_cache[RDX] = -1; vs.gp_dirty[RDX] = false; vs.gp_zext32[RDX] = false;
    vs.gp_cache[RDI] = -1; vs.gp_dirty[RDI] = false; vs.gp_zext32[RDI] = false;
    vs.gp_cache[R11] = -1; vs.gp_dirty[R11] = false; vs.gp_zext32[R11] = false;
    vs.gp_cache_dirty = false;
}

fn vs_gpcache_evict_reg(a: X64Asm&, vs: X64VState&, offsets: const i32[:], r: u8) {
    if !vs.gp_cache_dirty { return; }
    if vs.gp_dirty[r] && vs.gp_cache[r] >= 0 {
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, vs.gp_cache[r] as u32), r);
        vs.gp_dirty[r] = false;
    }
    vs.gp_cache[r] = -1;
    vs.gp_zext32[r] = false;
}

fn vs_gpcache_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    if vs.gp_const_dirty { vs_gpconst_flush(a, vs, offsets, at_cf); }
    if !vs.gp_cache_dirty { return; }
    for r in VS_SCRATCH_REGS {
        if vs.gp_dirty[r] && vs.gp_cache[r] >= 0 {
            if at_cf {
                // Only IL_BB_ONLY writes ever set gp_dirty, so they are guaranteed dead at control flow.
                vs.gp_dirty[r] = false;
                vs.gp_cache[r] = -1;
            } else {
                x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, vs.gp_cache[r] as u32), r);
                vs.gp_dirty[r] = false;
            }
        }
    }
}

fn vs_gpcache_flush_local(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32) {
    if vs.gp_const_dirty { vs_gpconst_flush_local(a, vs, offsets, idx); }
    if !vs.gp_cache_dirty { return; }
    let t = idx as i32;
    for r in VS_SCRATCH_REGS {
        if vs.gp_cache[r] == t && vs.gp_dirty[r] {
            x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, idx), r);
            vs.gp_dirty[r] = false;
            return;
        }
    }
}

fn vs_gpcache_kill_local(vs: X64VState&, idx: u32) {
    if vs.gp_const_dirty { vs_gpconst_kill(vs, idx); }
    if !vs.gp_cache_dirty { return; }
    let t = idx as i32;
    if vs.gp_cache[RAX] == t { vs.gp_cache[RAX] = -1; vs.gp_dirty[RAX] = false; vs.gp_zext32[RAX] = false; }
    if vs.gp_cache[RCX] == t { vs.gp_cache[RCX] = -1; vs.gp_dirty[RCX] = false; vs.gp_zext32[RCX] = false; }
    if vs.gp_cache[RDX] == t { vs.gp_cache[RDX] = -1; vs.gp_dirty[RDX] = false; vs.gp_zext32[RDX] = false; }
    if vs.gp_cache[RDI] == t { vs.gp_cache[RDI] = -1; vs.gp_dirty[RDI] = false; vs.gp_zext32[RDI] = false; }
    if vs.gp_cache[R11] == t { vs.gp_cache[R11] = -1; vs.gp_dirty[R11] = false; vs.gp_zext32[R11] = false; }
}

fn vs_gpcache_set(a: X64Asm&, vs: X64VState&, offsets: const i32[:], r: u8, idx: u32, dirty: bool = false, zext32: bool = false) {
    if (vs.pinned_mask & vs_reg_bit(r)) != 0 || vs.local_reg[idx] >= 0 { return; }
    if vs.gp_dirty[r] && vs.gp_cache[r] >= 0 && vs.gp_cache[r] != (idx as i32) {
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, vs.gp_cache[r] as u32), r);
        vs.gp_dirty[r] = false;
    }
    vs_gpcache_kill_local(vs, idx);
    vs.gp_cache[r] = idx as i32;
    vs.gp_dirty[r] = dirty;
    vs.gp_zext32[r] = zext32;
    vs.gp_cache_dirty = true;
}

fn vs_gpcache_find(vs: const X64VState&, idx: u32, avoid_mask: u32 = 0) -> i32 {
    if !vs.gp_cache_dirty { return -1; }
    let t = idx as i32;
    if vs.gp_cache[RAX] == t && (avoid_mask & 1) == 0 { return RAX as i32; }
    if vs.gp_cache[RCX] == t && (avoid_mask & 2) == 0 { return RCX as i32; }
    if vs.gp_cache[RDX] == t && (avoid_mask & 4) == 0 { return RDX as i32; }
    if vs.gp_cache[RDI] == t && (avoid_mask & 128) == 0 { return RDI as i32; }
    if vs.gp_cache[R11] == t && (avoid_mask & 2048) == 0 { return R11 as i32; }
    return -1;
}

fn vs_vpair_kill(vs: X64VState&) {
    if vs.vpair_loc < 0 { return; }
    if vs.vpair_lo.kind == VK_REG { vs_free_reg(vs, vs.vpair_lo.reg); }
    if vs.vpair_hi.kind == VK_REG { vs_free_reg(vs, vs.vpair_hi.reg); }
    vs.vpair_loc = -1;
    vs.vpair_bb_only = false;
}

inline fn vs_vpair_kill_if(vs: X64VState&, idx: u32) {
    if vs.vpair_loc == (idx as i32) { vs_vpair_kill(vs); }
}

// Materialize deferred i64x2 scalar pair into its true home (vlocal_reg, vcache, or [RBP+disp]).
// Infallible: never allocates a GP reg, never spills vs.stack, never modifies EFLAGS.
fn vs_vpair_materialize(a: X64Asm&, vs: X64VState&, offsets: const i32[:]) {
    if vs.vpair_loc < 0 { return; }
    let vid = vs.vpair_loc as u32;
    let lo = vs.vpair_lo;
    let hi = vs.vpair_hi;
    let bbo = vs.vpair_bb_only;
    vs.vpair_loc = -1;
    vs.vpair_bb_only = false;
    let xr = vs.vlocal_reg[vid];
    if xr < 0 && vs.vcache_count == 0 {
        let disp = vs_ldisp(vs, offsets, vid);
        if lo.kind == VK_REG {
            x64_mov_mr(a, true, RBP, disp, lo.reg);
            vs_free_reg(vs, lo.reg);
        } else if vs_fits_i32(lo.imm) {
            x64_mov_mi32(a, true, RBP, disp, lo.imm as! i32);
        } else {
            x64_mov_mi32(a, false, RBP, disp, lo.imm as! i32);
            x64_mov_mi32(a, false, RBP, disp + 4, (lo.imm >> 32) as! i32);
        }
        if hi.kind == VK_REG {
            x64_mov_mr(a, true, RBP, disp + 8, hi.reg);
            vs_free_reg(vs, hi.reg);
        } else if vs_fits_i32(hi.imm) {
            x64_mov_mi32(a, true, RBP, disp + 8, hi.imm as! i32);
        } else {
            x64_mov_mi32(a, false, RBP, disp + 8, hi.imm as! i32);
            x64_mov_mi32(a, false, RBP, disp + 12, (hi.imm >> 32) as! i32);
        }
        return;
    }
    let dx: u8 = if xr >= 0 { xr as! u8 } else { vs_vcache_alloc(a, vs, offsets, vid, bbo) };
    if lo.kind == VK_IMM && hi.kind == VK_IMM {
        if lo.imm == 0 && hi.imm == 0 {
            x64_sse_op(a, 0x66, 0xEF, dx, dx);
        } else {
            let ro = vs_add_v128_rodata(a, lo.imm, hi.imm);
            x64_movdqu_rip(a, dx, ro);
        }
        return;
    }
    if lo.kind == VK_REG && hi.kind == VK_IMM && hi.imm == 0 {
        x64_movq_xmm_gpr(a, dx, lo.reg); // clears the high lane
        vs_free_reg(vs, lo.reg);
        return;
    }
    let tx = vs_find_free_xmm(vs, vs_reg_bit(dx));
    if tx < 0 {
        let disp = vs_ldisp(vs, offsets, vid);
        if lo.kind == VK_REG {
            x64_mov_mr(a, true, RBP, disp, lo.reg);
            vs_free_reg(vs, lo.reg);
        } else if vs_fits_i32(lo.imm) {
            x64_mov_mi32(a, true, RBP, disp, lo.imm as! i32);
        } else {
            x64_mov_mi32(a, false, RBP, disp, lo.imm as! i32);
            x64_mov_mi32(a, false, RBP, disp + 4, (lo.imm >> 32) as! i32);
        }
        if hi.kind == VK_REG {
            x64_mov_mr(a, true, RBP, disp + 8, hi.reg);
            vs_free_reg(vs, hi.reg);
        } else if vs_fits_i32(hi.imm) {
            x64_mov_mi32(a, true, RBP, disp + 8, hi.imm as! i32);
        } else {
            x64_mov_mi32(a, false, RBP, disp + 8, hi.imm as! i32);
            x64_mov_mi32(a, false, RBP, disp + 12, (hi.imm >> 32) as! i32);
        }
        x64_movdqu_rm(a, dx, RBP, disp);
        return;
    }
    if lo.kind == VK_REG {
        x64_movq_xmm_gpr(a, dx, lo.reg);
        vs_free_reg(vs, lo.reg);
    } else if lo.imm == 0 {
        x64_sse_op(a, 0x66, 0xEF, dx, dx);
    } else {
        x64_movsd_rip(a, dx, x64_add_u64_rodata(a, lo.imm));
    }
    let tmp_x = tx as! u8;
    if hi.kind == VK_REG {
        x64_movq_xmm_gpr(a, tmp_x, hi.reg);
        vs_free_reg(vs, hi.reg);
    } else if hi.imm == 0 {
        x64_sse_op(a, 0x66, 0xEF, tmp_x, tmp_x);
    } else {
        x64_movsd_rip(a, tmp_x, x64_add_u64_rodata(a, hi.imm));
    }
    x64_sse_op(a, 0x66, 0x6C, dx, tmp_x); // punpcklqdq dx, tmp_x
}

fn vs_vpair_materialize_if(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32) {
    if vs.vpair_loc == (idx as i32) { vs_vpair_materialize(a, vs, offsets); }
}

// Check if `if` at `if_ip` is a pure cold terminating trap (no else, no nested CF, no v128 locals, ends with `unreachable`)
// that `vs_start_if` will outline to the cold section, allowing deferred `vpair` to stay live across the fallthrough!
fn vs_can_defer_vpair_across_if(
    a: const X64Asm&,
    vs: const X64VState&,
    m: const wdec::Module&,
    offsets: const i32[:],
    if_ip: i64,
    ins_end: i64,
) -> bool {
    if vs.vpair_loc < 0 || vs.stack.len != 0 || vs.in_hr || vs.save_heights || a.recording_layout { return false; }
    if !a.cold_outlining || a.cold_depth != 0 { return false; }
    // Ensure at least 2 free GP scratch regs remain so vs_emit_cmp_vvals cannot exhaust scratch regs while vpair is deferred.
    var free_gp: i32 = 0;
    let busy_gp = vs.live_mask | vs.pinned_mask;
    for r in VS_SCRATCH_REGS {
        if (busy_gp & vs_reg_bit(r)) == 0 { free_gp += 1; }
    }
    if free_gp < 2 { return false; }
    if if_ip >= ins_end { return false; }
    let i0 = m.insns[if_ip];
    if i0.opcode != 0x04 || i0.imm_kind != wdec::IMM_BLOCK || (i0.u64_val as! i64) != -64 { return false; }
    if vs_if_res_mode(vs, m, if_ip, ins_end, vs.in_hr) != 0 { return false; }
    let lim = if if_ip + 64 < ins_end { if_ip + 64 } else { ins_end };
    var p = if_ip + 1;
    while p < lim {
        let ins = m.insns[p];
        let op = ins.opcode;
        if op == 0x0B {
            return p > if_ip + 1 && m.insns[p - 1].opcode == 0x00;
        }
        if op == 0x41 || op == 0x42 || op == 0x10 || op == 0x00 {
            p += 1;
            continue;
        }
        if (op == 0x20 || op == 0x21 || op == 0x22) && vs_is_scalar_local(offsets, ins.a) {
            if op == 0x20 && vs.gp_const_dirty && vs_gpconst_find(vs, ins.a) >= 0 { return false; }
            p += 1;
            continue;
        }
        return false;
    }
    return false;
}

fn vs_restore_cold_vpair(vs: X64VState&, blk: const X64Block&) {
    if !blk.cold_keep_vpair || blk.cold_vp_loc < 0 { return; }
    vs.vpair_loc = blk.cold_vp_loc;
    vs.vpair_bb_only = blk.cold_vp_bbo;
    vs.vpair_lo = VVal { kind: blk.cold_vp_lo_kind, reg: blk.cold_vp_lo_reg, is64: true, imm: blk.cold_vp_lo_imm, .. };
    vs.vpair_hi = VVal { kind: blk.cold_vp_hi_kind, reg: blk.cold_vp_hi_reg, is64: true, imm: blk.cold_vp_hi_imm, .. };
    if vs.vpair_lo.kind == VK_REG { vs.live_mask |= vs_reg_bit(vs.vpair_lo.reg); }
    if vs.vpair_hi.kind == VK_REG { vs.live_mask |= vs_reg_bit(vs.vpair_hi.reg); }
}

fn vs_emit_vpair_read_lane(a: X64Asm&, vs: X64VState&, offsets: const i32[:], vid: u32, lane: i32, dr: u8) {
    if vs.vpair_loc == (vid as i32) {
        let pr = if lane == 0 { vs.vpair_lo.reg } else { vs.vpair_hi.reg };
        x64_mov_rr(a, true, dr, pr);
        return;
    }
    let xr = vs.vlocal_reg[vid];
    if xr >= 0 {
        if lane == 0 { x64_movq_gpr_xmm(a, dr, xr as! u8); }
        else { x64_pextrq(a, dr, xr as! u8, lane as! u8); }
    } else {
        let cx = vs_vcache_find(vs, vid);
        if cx >= 0 {
            if lane == 0 { x64_movq_gpr_xmm(a, dr, cx as! u8); }
            else { x64_pextrq(a, dr, cx as! u8, lane as! u8); }
        } else {
            x64_mov_rm(a, true, dr, RBP, vs_ldisp(vs, offsets, vid) + lane * 8);
        }
    }
}

// Every later read of v128 local `vid` takes the other lane, up to its last use nearby.
fn vs_vpair_lane_done(vs: const X64VState&, m: const wdec::Module&, from: i64, vid: u32, lane: i32) -> bool {
    let end = if from + 48 < m.insns.len - 1 { from + 48 } else { m.insns.len - 1 };
    var depth: i32 = 0;
    for i in from..end {
        let op = m.insns[i].opcode;
        if op == 0x20 && m.insns[i].a == vid {
            if depth != 0 || m.insns[i + 1].opcode != 0xFD1D || (m.insns[i + 1].a as! i32) == lane { return false; }
            if (vs_insn_live(vs, i) & IL_LAST_USE) != 0 { return true; }
        } else if op == 0x04 {
            depth += 1; // usually an index check that ends in a trap
        } else if op == 0x0B {
            depth -= 1;
            if depth < 0 { return false; }
        } else if op == 0x03 || (op >= 0x05 && op <= 0x0F) || op == 0x02
            || ((op == 0x21 || op == 0x22) && m.insns[i].a == vid) {
            return false;
        }
    }
    return false;
}

// Push one lane; `next_ip` follows the extract.
fn vs_emit_vpair_extract(
    a: X64Asm&, vs: X64VState&, m: const wdec::Module&, next_ip: i64,
    offsets: const i32[:], vid: u32, lane: i32, is_last: bool,
) {
    let picked = if lane == 0 { vs.vpair_lo } else { vs.vpair_hi };
    let other = if lane == 0 { vs.vpair_hi } else { vs.vpair_lo };
    if is_last {
        if other.kind == VK_REG { vs_free_reg(vs, other.reg); }
        vs.vpair_loc = -1;
        vs.vpair_bb_only = false;
        vs.stack.push(picked);
        return;
    }
    if picked.kind == VK_IMM {
        vs.stack.push(picked);
        return;
    }
    if lane == 1 && vs_vpair_lane_done(vs, m, next_ip, vid, lane) {
        // The high lane is finished: hand over its register instead of copying it.
        vs.vpair_hi = VVal { kind: VK_IMM, is64: true, .. };
        vs.stack.push(picked);
        return;
    }
    let dst = vs_alloc_reg(a, vs, offsets);
    vs_emit_vpair_read_lane(a, vs, offsets, vid, lane, dst);
    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
}

fn vs_emit_vpair_splat_def(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    offsets: const i32[:],
    vid: u32,
    is_tee_ext: bool,
) -> i64 {
    let p1 = m.insns[ip + 1];
    let il3 = vs_insn_live(vs, ip + 3);
    let src0 = vs_pop_raw(a, vs, offsets);
    let src1 = if p1.opcode == 0x42 {
        VVal { kind: VK_IMM, is64: true, imm: p1.u64_val, .. }
    } else {
        vs_scalar_local_vval(vs, p1.a)
    };
    if (il3 & IL_DEAD_DEF) != 0 {
        vs_vpair_kill_if(vs, vid);
        if is_tee_ext {
            let ext_lane = m.insns[ip + 4].a as i32;
            if ext_lane == 0 {
                vs.stack.push(src0);
            } else {
                if src0.kind == VK_REG { vs_free_reg(vs, src0.reg); }
                else if src0.kind == VK_F32 || src0.kind == VK_F64 { vs_free_xmm(vs, src0.reg); }
                vs.stack.push(src1);
            }
            return ip + 5;
        }
        if src0.kind == VK_REG { vs_free_reg(vs, src0.reg); }
        else if src0.kind == VK_F32 || src0.kind == VK_F64 { vs_free_xmm(vs, src0.reg); }
        return ip + 4;
    }
    if vs.stack.len > 0 { vs_detach_vlocal(a, vs, offsets, vid); }
    if vs.vpair_loc >= 0 {
        if vs.vpair_loc == (vid as i32) { vs_vpair_kill(vs); }
        else { vs_vpair_materialize(a, vs, offsets); }
    }
    var lo = VVal {};
    if src0.kind == VK_IMM {
        lo = VVal { kind: VK_IMM, is64: true, imm: src0.imm, .. };
    } else if src0.kind == VK_REG {
        vs_gpcache_evict_reg(a, vs, offsets, src0.reg);
        lo = src0;
    } else {
        let lr0 = vs_vval_to_writable(a, vs, offsets, src0, true);
        lo = VVal { kind: VK_REG, reg: lr0, .. };
    }
    let lo_mask = if lo.kind == VK_REG { vs_reg_bit(lo.reg) } else { 0 };
    var hi = VVal {};
    if src1.kind == VK_IMM {
        hi = VVal { kind: VK_IMM, is64: true, imm: src1.imm, .. };
    } else {
        var stole_hi = false;
        if p1.opcode == 0x20 && vs.local_reg[p1.a] < 0
            && (vs_insn_live(vs, ip + 1) & IL_LAST_USE) != 0
            && (p1.a as i64) < vs.bound_val.len && vs.bound_val[p1.a] == 0
            && vs.single_def_ip[p1.a] < 0 && !vs_local_below(vs, p1.a, vs.stack.len) {
            let cr = vs_gpcache_find(vs, p1.a, lo_mask);
            if cr >= 0 {
                let ur = cr as! u8;
                if vs.gp_dirty[ur] && (vs.live_mask & vs_reg_bit(ur)) == 0 {
                    vs.gp_cache[ur] = -1;
                    vs.gp_dirty[ur] = false;
                    vs.gp_zext32[ur] = false;
                    vs.live_mask |= vs_reg_bit(ur);
                    hi = VVal { kind: VK_REG, reg: ur, .. };
                    stole_hi = true;
                }
            }
        }
        if !stole_hi {
            let lr1 = vs_vval_to_writable(a, vs, offsets, src1, true, lo_mask);
            hi = VVal { kind: VK_REG, reg: lr1, .. };
        }
    }
    vs_vcache_kill(vs, vid);
    vs.vpair_loc = vid as i32;
    vs.vpair_bb_only = (il3 & IL_BB_ONLY) != 0;
    vs.vpair_lo = lo;
    vs.vpair_hi = hi;
    if is_tee_ext {
        let ext_lane = m.insns[ip + 4].a as i32;
        let picked = if ext_lane == 0 { lo } else { hi };
        if picked.kind == VK_IMM {
            vs.stack.push(picked);
        } else {
            let dr = vs_alloc_reg(a, vs, offsets);
            vs_emit_vpair_read_lane(a, vs, offsets, vid, ext_lane, dr);
            vs.stack.push(VVal { kind: VK_REG, reg: dr, .. });
        }
        return ip + 5;
    }
    return ip + 4;
}

fn vs_try_fast_and_imm(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ins_end: i64,
    offsets: const i32[:],
    w64: bool,
    src_v: VVal,
    mask: u64,
) -> bool, i64 {
    // 1. If 0 <= src <= ubound <= vs_bit_cover(ubound) and mask covers every bit of vs_bit_cover(ubound), AND is a no-op!
    if src_v.kind == VK_REG && src_v.ubound > 0
        && ((vs_bit_cover(src_v.ubound) as u64) & ~mask) == 0 {
        vs.stack.push(src_v);
        return true, ip + 1;
    }
    // 2. `x & 0xFF` or `x & 0xFFFF` -> single `movzx dst32, r8/r16/m8/m16` (zero-extends to full 64 bits!).
    if (mask == 0xFF || mask == 0xFFFF) && (src_v.kind == VK_REG || src_v.kind == VK_LOCAL) {
        let is16 = mask == 0xFFFF;
        let ub_m: u32 = mask as! u32;
        let pr_z, plid_z, ptee_z = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
        if pr_z >= 0 {
            let dr = pr_z as! u8;
            if src_v.kind == VK_REG {
                if is16 { x64_movzx_r16(a, dr, src_v.reg); } else { x64_movzx_r8(a, dr, src_v.reg); }
                vs_free_reg(vs, src_v.reg);
            } else {
                let sr = vs.local_reg[src_v.local_idx];
                if sr >= 0 {
                    if is16 { x64_movzx_r16(a, dr, sr as! u8); } else { x64_movzx_r8(a, dr, sr as! u8); }
                } else {
                    let cr = vs_gpcache_find(vs, src_v.local_idx, 0);
                    if cr >= 0 {
                        if is16 { x64_movzx_r16(a, dr, cr as! u8); } else { x64_movzx_r8(a, dr, cr as! u8); }
                    } else {
                        let disp = vs_ldisp(vs, offsets, src_v.local_idx);
                        if is16 { x64_load_disp16_zx(a, dr, RBP, disp); } else { x64_load_disp8_zx(a, dr, RBP, disp); }
                    }
                }
            }
            vs_bound_kill(vs, plid_z);
            if ptee_z { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_z, .. }); }
            return true, ip + 2;
        }
        if src_v.kind == VK_REG {
            vs_gpcache_evict_reg(a, vs, offsets, src_v.reg);
            if is16 { x64_movzx_r16(a, src_v.reg, src_v.reg); } else { x64_movzx_r8(a, src_v.reg, src_v.reg); }
            vs.stack.push(VVal { kind: VK_REG, reg: src_v.reg, zext32: true, ubound: ub_m, .. });
            return true, ip + 1;
        }
        let sr = vs.local_reg[src_v.local_idx];
        if sr >= 0 {
            let dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr as! u8));
            if is16 { x64_movzx_r16(a, dst, sr as! u8); } else { x64_movzx_r8(a, dst, sr as! u8); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, ubound: ub_m, .. });
            return true, ip + 1;
        }
        let cr = vs_gpcache_find(vs, src_v.local_idx, 0);
        if cr >= 0 {
            let dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(cr as! u8));
            if is16 { x64_movzx_r16(a, dst, cr as! u8); } else { x64_movzx_r8(a, dst, cr as! u8); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, ubound: ub_m, .. });
            return true, ip + 1;
        }
        let dst = vs_alloc_reg(a, vs, offsets);
        let disp = vs_ldisp(vs, offsets, src_v.local_idx);
        if is16 { x64_load_disp16_zx(a, dst, RBP, disp); } else { x64_load_disp8_zx(a, dst, RBP, disp); }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, ubound: ub_m, .. });
        return true, ip + 1;
    }
    return false, ip;
}

fn vs_vcache_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
    if !vs.vcache_active { return; }
    for i in 0..vs.vcache_count {
        if vs.vcache_dirty[i] && vs.vcache_locals[i] >= 0 {
            let lid = vs.vcache_locals[i];
            if at_cf && (vs.vcache_bb_only[i] || (lid < vs.v_bb_only.len && vs.v_bb_only[lid])) {
                vs.vcache_dirty[i] = false;
                vs.vcache_bb_only[i] = false;
                vs.vcache_locals[i] = -1;
            } else {
                x64_movdqu_mr(a, RBP, vs_ldisp(vs, offsets, lid as u32), vs.vcache_regs[i] as! u8);
                vs.vcache_dirty[i] = false;
            }
        }
    }
}

fn vs_vcache_clear(vs: X64VState&) {
    if vs.vpair_loc >= 0 { vs_vpair_kill(vs); }
    if !vs.vcache_active { return; }
    for i in 0..vs.vcache_count {
        vs.vcache_locals[i] = -1;
        vs.vcache_dirty[i] = false;
        vs.vcache_bb_only[i] = false;
    }
    vs.vcache_active = false;
}

fn vs_vcache_flush_clear(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    vs_vcache_flush(a, vs, offsets, at_cf);
    vs_vcache_clear(vs);
}

fn vs_vcache_flush_local(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32) {
    if !vs.vcache_active { return; }
    let target = idx as i32;
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] == target && vs.vcache_dirty[i] {
            x64_movdqu_mr(a, RBP, vs_ldisp(vs, offsets, idx), vs.vcache_regs[i] as! u8);
            vs.vcache_dirty[i] = false;
            return;
        }
    }
}

fn vs_vcache_find(vs: const X64VState&, idx: u32) -> i32 {
    if !vs.vcache_active { return -1; }
    let target = idx as i32;
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] == target { return vs.vcache_regs[i] as i32; }
    }
    return -1;
}

fn vs_vcache_kill(vs: X64VState&, idx: u32) {
    if !vs.vcache_active { return; }
    let target = idx as i32;
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] == target {
            vs.vcache_locals[i] = -1;
            vs.vcache_dirty[i] = false;
            vs.vcache_bb_only[i] = false;
        }
    }
}

fn vs_vcache_alloc(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32, bb_only: bool = false) -> u8 {
    let target = idx as i32;
    var slot: i32 = -1;
    if vs.vcache_active {
        for i in 0..vs.vcache_count {
            if vs.vcache_locals[i] == target { slot = i; break; }
        }
        if slot < 0 {
            for i in 0..vs.vcache_count {
                if vs.vcache_locals[i] < 0 { slot = i; break; }
            }
        }
    } else {
        slot = 0;
    }
    if slot < 0 {
        slot = vs.vcache_next;
        vs.vcache_next = (slot + 1) % vs.vcache_count;
        if vs.vcache_dirty[slot] && vs.vcache_locals[slot] >= 0 {
            x64_movdqu_mr(a, RBP, vs_ldisp(vs, offsets, vs.vcache_locals[slot] as u32), vs.vcache_regs[slot] as! u8);
            vs.vcache_dirty[slot] = false;
        }
    }
    vs.vcache_locals[slot] = target;
    vs.vcache_dirty[slot] = true;
    vs.vcache_bb_only[slot] = bb_only || ((idx as i64) < vs.v_bb_only.len && vs.v_bb_only[idx]);
    vs.vcache_active = true;
    return vs.vcache_regs[slot] as! u8;
}

fn vs_vcache_put(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32, src_xmm: u8, dirty: bool, bb_only: bool = false) {
    if vs.vcache_count == 0 { return; }
    let dx = vs_vcache_alloc(a, vs, offsets, idx, bb_only);
    if src_xmm != dx { x64_sse_op(a, 0x66, 0x6F, dx, src_xmm); }
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] == (idx as i32) {
            vs.vcache_dirty[i] = dirty;
            break;
        }
    }
}

// Whether a dominating check of `base + c`, c <= add_c, puts `base + add_c + reach`
// inside memory or its guard tail. Kills cover every offset of a base, so the
// newest zero entry hides all earlier proofs.
fn vs_boff_guarded(vs: const X64VState&, base: u32, add_c: u64, reach: u64) -> bool {
    if reach > MEM64_GUARD_TAIL || add_c > 0x7FFFFFFF { return false; }
    var i = vs.boff_base.len - 1;
    while i >= 0 {
        if vs.boff_base[i] == base {
            if vs.boff_val[i] == 0 { return false; }
            let c = vs.boff_add[i];
            if c <= add_c && add_c - c + reach <= MEM64_GUARD_TAIL { return true; }
        }
        i -= 1;
    }
    return false;
}

fn vs_boff_find(vs: const X64VState&, base: u32, add_c: u64) -> u64 {
    var i = vs.boff_base.len - 1;
    while i >= 0 {
        if vs.boff_base[i] == base && vs.boff_add[i] == add_c { return vs.boff_val[i]; }
        i -= 1;
    }
    return 0;
}

fn vs_boff_record(vs: X64VState&, base: u32, add_c: u64, sum: u64) {
    if vs.in_hr || vs.boff_base.len >= 128 { return; }
    if sum <= vs_boff_find(vs, base, add_c) { return; }
    vs.boff_base.push(base);
    vs.boff_add.push(add_c);
    vs.boff_val.push(sum);
}

fn vs_boff_kill(vs: X64VState&, base: u32) {
    let bn = vs.boff_base.len;
    if bn == 0 { return; }
    for bi in 0..bn {
        if vs.boff_base[bi] == base && vs.boff_val[bi] != 0 {
            let ac = vs.boff_add[bi];
            if vs_boff_find(vs, base, ac) != 0 {
                vs.boff_base.push(base);
                vs.boff_add.push(ac);
                vs.boff_val.push(0);
            }
        }
    }
}

fn vs_bound_clear_aliases(vs: X64VState&) {
    for k in vs.bound_alias_list { vs.bound_alias[k] = -1; }
    vs.bound_alias_list.clear();
}

fn vs_copy_root_of(vs: const X64VState&, idx: u32) -> u32 {
    if (idx as i64) < vs.copy_root.len { return vs.copy_root[idx]; }
    return idx;
}

fn vs_swap_cc(cc: u8) -> u8 {
    if cc == CC_B { return CC_A; }
    if cc == CC_A { return CC_B; }
    if cc == CC_BE { return CC_AE; }
    if cc == CC_AE { return CC_BE; }
    if cc == CC_L { return CC_G; }
    if cc == CC_G { return CC_L; }
    if cc == CC_LE { return CC_GE; }
    if cc == CC_GE { return CC_LE; }
    return cc;
}

fn vs_cc_implies(known: u8, query: u8) -> i32 {
    if query == known { return 1; }
    if query == (known ^ 1) { return -1; }
    if known == CC_B {
        if query == CC_BE || query == CC_NE { return 1; }
        if query == CC_A || query == CC_E { return -1; }
    } else if known == CC_A {
        if query == CC_AE || query == CC_NE { return 1; }
        if query == CC_B || query == CC_E { return -1; }
    } else if known == CC_E {
        if query == CC_BE || query == CC_AE || query == CC_LE || query == CC_GE { return 1; }
        if query == CC_B || query == CC_A || query == CC_L || query == CC_G { return -1; }
    } else if known == CC_L {
        if query == CC_LE || query == CC_NE { return 1; }
        if query == CC_G || query == CC_E { return -1; }
    } else if known == CC_G {
        if query == CC_GE || query == CC_NE { return 1; }
        if query == CC_L || query == CC_E { return -1; }
    }
    return 0;
}

fn vs_norm_imm0_cc(cc: u8) -> u8 {
    if cc == CC_BE { return CC_E; }
    if cc == CC_A { return CC_NE; }
    return cc;
}

fn vs_cmp_make(vs: const X64VState&, w64: bool, cc: u8, lhs: VVal, rhs: VVal) -> X64CmpFact, bool {
    if lhs.kind == VK_LOCAL && rhs.kind == VK_LOCAL {
        return X64CmpFact {
            lhs: vs_copy_root_of(vs, lhs.local_idx),
            rhs: vs_copy_root_of(vs, rhs.local_idx),
            cc: cc,
            w64: w64,
            rhs_imm: false,
            active: true,
            ..
        }, true;
    }
    if lhs.kind == VK_LOCAL && rhs.kind == VK_IMM {
        let imm = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
        let ncc = if imm == 0 { vs_norm_imm0_cc(cc) } else { cc };
        return X64CmpFact {
            lhs: vs_copy_root_of(vs, lhs.local_idx),
            imm: imm,
            cc: ncc,
            w64: w64,
            rhs_imm: true,
            active: true,
            ..
        }, true;
    }
    if lhs.kind == VK_IMM && rhs.kind == VK_LOCAL {
        let imm = if w64 { lhs.imm } else { lhs.imm & 0xFFFFFFFF };
        let scc = vs_swap_cc(cc);
        let ncc = if imm == 0 { vs_norm_imm0_cc(scc) } else { scc };
        return X64CmpFact {
            lhs: vs_copy_root_of(vs, rhs.local_idx),
            imm: imm,
            cc: ncc,
            w64: w64,
            rhs_imm: true,
            active: true,
            ..
        }, true;
    }
    return X64CmpFact {}, false;
}

fn vs_cmp_negate(f: X64CmpFact) -> X64CmpFact {
    var r = f;
    r.cc = f.cc ^ 1;
    r.active = true;
    return r;
}

fn vs_cmp_record(vs: X64VState&, f: X64CmpFact) {
    if vs.in_hr || vs.no_bounds || vs.cmp_facts.len >= 64 { return; }
    var rec = f;
    rec.active = true;
    vs.cmp_facts.push(rec);
}

fn vs_cmp_query(vs: const X64VState&, q: X64CmpFact) -> i32 {
    if vs.in_hr || vs.no_bounds { return 0; }
    if !q.rhs_imm && q.lhs == q.rhs {
        return vs_cc_implies(CC_E, q.cc);
    }
    if q.rhs_imm && q.imm == 0 {
        if q.cc == CC_B { return -1; }
        if q.cc == CC_AE { return 1; }
    }
    var i = vs.cmp_facts.len - 1;
    while i >= 0 {
        let f = vs.cmp_facts[i];
        if f.active && f.w64 == q.w64 && f.rhs_imm == q.rhs_imm {
            if f.rhs_imm {
                if f.lhs == q.lhs && f.imm == q.imm {
                    let r = vs_cc_implies(f.cc, q.cc);
                    if r != 0 { return r; }
                }
            } else {
                if f.lhs == q.lhs && f.rhs == q.rhs {
                    let r = vs_cc_implies(f.cc, q.cc);
                    if r != 0 { return r; }
                } else if f.lhs == q.rhs && f.rhs == q.lhs {
                    let r = vs_cc_implies(f.cc, vs_swap_cc(q.cc));
                    if r != 0 { return r; }
                }
            }
        }
        i -= 1;
    }
    return 0;
}

fn vs_cmp_kill_local(vs: X64VState&, idx: u32) {
    if vs.in_hr || vs.cmp_facts.len == 0 { return; }
    let root = vs_copy_root_of(vs, idx);
    for i in 0..vs.cmp_facts.len {
        let f = vs.cmp_facts[i];
        if !f.active { continue; }
        if f.lhs == idx || f.lhs == root || (!f.rhs_imm && (f.rhs == idx || f.rhs == root)) {
            vs.cmp_facts[i].active = false;
            vs.cmp_kill_log.push(i);
        }
    }
}

fn vs_cmp_clear_active(vs: X64VState&) {
    if vs.in_hr || vs.cmp_facts.len == 0 { return; }
    for i in 0..vs.cmp_facts.len {
        if vs.cmp_facts[i].active {
            vs.cmp_facts[i].active = false;
            vs.cmp_kill_log.push(i);
        }
    }
}

fn vs_bound_reset_all(vs: X64VState&) {
    vs_gpcache_clear(vs);
    for k in vs.bound_active { vs.bound_val[k] = 0; }
    vs.bound_active.clear();
    for k in vs.gslack_active { vs.gslack[k] = -1; }
    vs.gslack_active.clear();
    vs.gslack_log_idx.clear();
    vs.gslack_log_old.clear();
    if vs.bound_alias_list.len > 0 { vs_bound_clear_aliases(vs); }
    vs.bound_log_idx.clear();
    vs.bound_log_old.clear();
    for idx in vs.bound_mods { vs.bound_mod_mark[idx] = -1; }
    vs.bound_mods.clear();
    vs.bound_mod_prev.clear();
    vs.bound_nonzero = 0;
    vs.gslack_nonzero = 0;
    vs.min_len_nonzero = 0;
    vs.boff_base.clear();
    vs.boff_add.clear();
    vs.boff_val.clear();
    for k in vs.min_len_active { vs.min_len[k] = 0; }
    vs.min_len_active.clear();
    vs.min_len_log_idx.clear();
    vs.min_len_log_old.clear();
    vs.cmp_facts.clear();
    vs.cmp_kill_log.clear();
    vs.scope_marks.clear();
}

fn vs_min_len_set(vs: X64VState&, idx: u32, val: u64) {
    if vs.in_hr || vs.no_bounds || (idx as i64) >= vs.bound_val.len { return; }
    if vs.min_len.len == 0 {
        if val == 0 { return; }
        vs.min_len.resize(vs.bound_val.len, 0);
    }
    let old = vs.min_len[idx];
    if old == val { return; }
    if old == 0 && val != 0 { vs.min_len_active.push(idx); vs.min_len_nonzero += 1; }
    else if old != 0 && val == 0 { vs.min_len_nonzero -= 1; }
    vs.min_len_log_idx.push(idx);
    vs.min_len_log_old.push(old);
    vs.min_len[idx] = val;
}

fn vs_min_len_get(vs: const X64VState&, idx: u32) -> u64 {
    if vs.in_hr || vs.no_bounds || (idx as i64) >= vs.min_len.len { return 0; }
    return vs.min_len[idx];
}

fn vs_min_len_record(vs: X64VState&, idx: u32, val: u64) {
    if vs.in_hr || vs.no_bounds || val == 0 || (idx as i64) >= vs.bound_val.len { return; }
    if val > vs_min_len_get(vs, idx) { vs_min_len_set(vs, idx, val); }
}

fn vs_gslack_set(vs: X64VState&, idx: u32, val: i32) {
    if vs.in_hr || vs.no_bounds || (idx as i64) >= vs.gslack.len { return; }
    let old = vs.gslack[idx];
    if old == val { return; }
    if old < 0 && val >= 0 { vs.gslack_active.push(idx); vs.gslack_nonzero += 1; }
    else if old >= 0 && val < 0 { vs.gslack_nonzero -= 1; }
    vs.gslack_log_idx.push(idx);
    vs.gslack_log_old.push(old);
    vs.gslack[idx] = val;
}

fn vs_gslack_get(vs: const X64VState&, idx: u32) -> i32 {
    if (idx as i64) >= vs.bound_val.len { return -1; }
    if vs.bound_val[idx] >= 1 { return 0; }
    if (idx as i64) < vs.gslack.len { return vs.gslack[idx]; }
    return -1;
}

fn vs_bound_set_val(vs: X64VState&, idx: u32, val: u64) {
    let old = vs.bound_val[idx];
    if old == val { return; }
    if old == 0 && val != 0 { vs.bound_active.push(idx); vs.bound_nonzero += 1; }
    else if old != 0 && val == 0 { vs.bound_nonzero -= 1; }
    vs.bound_log_idx.push(idx);
    vs.bound_log_old.push(old);
    vs.bound_val[idx] = val;
}

fn vs_bound_record(vs: X64VState&, idx: u32, sum: u64) {
    if vs.in_hr || vs.no_bounds || (idx as i64) >= vs.bound_val.len { return; }
    if sum > vs.bound_val[idx] { vs_bound_set_val(vs, idx, sum); }
    if sum >= 1 && (idx as i64) < vs.gslack.len && vs.gslack[idx] != 0 { vs_gslack_set(vs, idx, 0); }
    let al = vs.bound_alias[idx];
    if al >= 0 && sum > vs.bound_val[al] { vs_bound_set_val(vs, al as u32, sum); }
}

fn vs_bound_kill(vs: X64VState&, idx: u32) {
    if vs.no_bounds { return; }
    if vs.stack.len > 0 {
        let tid_k = idx as i32;
        for si in 0..vs.stack.len {
            if vs.stack[si].base_loc == tid_k { vs.stack[si].base_loc = -1; }
        }
    }
    if vs.in_hr || (idx as i64) >= vs.bound_val.len { return; }
    if vs.cmp_facts.len > 0 { vs_cmp_kill_local(vs, idx); }
    if vs.bound_nonzero > 0 && vs.bound_val[idx] != 0 { vs_bound_set_val(vs, idx, 0); }
    if vs.gslack_nonzero > 0 && (idx as i64) < vs.gslack.len && vs.gslack[idx] >= 0 { vs_gslack_set(vs, idx, -1); }
    if vs.min_len_nonzero > 0 && (idx as i64) < vs.min_len.len && vs.min_len[idx] != 0 { vs_min_len_set(vs, idx, 0); }
    if vs.boff_base.len > 0 { vs_boff_kill(vs, idx); }
    if vs.bound_alias_list.len > 0 {
        let tid = idx as i32;
        for k in vs.bound_alias_list {
            if k == idx || vs.bound_alias[k] == tid { vs.bound_alias[k] = -1; }
        }
    }
    if vs.scope_marks.len > 0 {
        let cur_mark = vs.scope_marks[vs.scope_marks.len - 1].bound_mod;
        let prev = vs.bound_mod_mark[idx];
        if prev < cur_mark {
            vs.bound_mod_mark[idx] = vs.bound_mods.len as! i32;
            vs.bound_mod_prev.push(prev);
            vs.bound_mods.push(idx);
        }
    }
}

fn vs_bound_copy(vs: X64VState&, dst: u32, src: u32) {
    if vs.in_hr || vs.no_bounds || dst == src || (dst as i64) >= vs.bound_val.len || (src as i64) >= vs.bound_val.len { return; }
    let ss = vs_gslack_get(vs, src);
    vs_bound_kill(vs, dst);
    let sb = vs.bound_val[src];
    if sb > 0 { vs_bound_set_val(vs, dst, sb); }
    if ss >= 0 { vs_gslack_set(vs, dst, ss); }
    vs.bound_alias[dst] = src as i32;
    vs.bound_alias_list.push(dst);
}

fn vs_bound_add(vs: X64VState&, dst: u32, src: u32, add_c: u64) {
    if vs.in_hr || vs.no_bounds || (dst as i64) >= vs.bound_val.len || (src as i64) >= vs.bound_val.len {
        vs_bound_kill(vs, dst);
        return;
    }
    let ss = vs_gslack_get(vs, src);
    vs_bound_kill(vs, dst);
    if ss >= 0 && add_c <= MEM64_GUARD_TAIL && (ss as u64) + add_c <= MEM64_GUARD_TAIL {
        vs_gslack_set(vs, dst, ss + (add_c as i32));
    }
}

// Locals with facts are in the active lists, at times more than once and with some that lost theirs. A walk keeps
// one entry for each that still has its fact: in a large function walking all of them at every loop took a quarter
// of the time.
fn vs_active_walk(vs: X64VState&) -> i64 {
    if vs.active_seen.len < vs.bound_val.len { vs.active_seen.resize(vs.bound_val.len, 0); }
    vs.active_walk += 1;
    return vs.active_walk;
}

fn vs_enter_block(vs: X64VState&, is_loop: bool, loop_ip: i64 = -1) {
    vs.checked_inline_reserve = 0;
    if vs.in_hr || vs.no_bounds {
        if is_loop {
            vs_vcache_clear(vs);
            vs_gpcache_clear(vs);
        }
        return;
    }
    if vs.bound_alias_list.len > 0 { vs_bound_clear_aliases(vs); }
    vs.scope_marks.push(VsScopeMark {
        bound: vs.bound_log_idx.len as! i32,
        gslack: vs.gslack_log_idx.len as! i32,
        bound_mod: vs.bound_mods.len as! i32,
        boff: vs.boff_base.len as! i32,
        min_len: vs.min_len_log_idx.len as! i32,
        cmp: vs.cmp_facts.len as! i32,
        cmp_kill: vs.cmp_kill_log.len as! i32,
    });
    if is_loop {
        vs_vcache_clear(vs);
        vs_gpcache_clear(vs);
        for ci in 0..vs.cmp_facts.len {
            let cf = vs.cmp_facts[ci];
            if !cf.active { continue; }
            let sdl = vs.single_def_ip[cf.lhs];
            var kill_cf = sdl < 0 || (loop_ip >= 0 && sdl >= loop_ip) || (loop_ip < 0 && sdl != 0);
            if !kill_cf && !cf.rhs_imm {
                let sdr = vs.single_def_ip[cf.rhs];
                kill_cf = sdr < 0 || (loop_ip >= 0 && sdr >= loop_ip) || (loop_ip < 0 && sdr != 0);
            }
            if kill_cf {
                vs.cmp_facts[ci].active = false;
                vs.cmp_kill_log.push(ci);
            }
        }
        if vs.bound_nonzero > 0 {
            var kept: i64 = 0;
            let walk = vs_active_walk(vs);
            for k in 0..vs.bound_active.len {
                let idx = vs.bound_active[k];
                if vs.bound_val[idx] == 0 || vs.active_seen[idx] == walk { continue; }
                vs.active_seen[idx] = walk;
                let sd = vs.single_def_ip[idx];
                if sd < 0 || (loop_ip >= 0 && sd >= loop_ip) || (loop_ip < 0 && sd != 0) {
                    vs_bound_set_val(vs, idx, 0);
                } else {
                    vs.bound_active[kept] = idx;
                    kept += 1;
                }
            }
            vs.bound_active.resize(kept, 0);
        }
        if vs.min_len_nonzero > 0 {
            var kept: i64 = 0;
            let walk = vs_active_walk(vs);
            for k in 0..vs.min_len_active.len {
                let idx = vs.min_len_active[k];
                if vs.min_len[idx] == 0 || vs.active_seen[idx] == walk { continue; }
                vs.active_seen[idx] = walk;
                let sd = vs.single_def_ip[idx];
                if sd < 0 || (loop_ip >= 0 && sd >= loop_ip) || (loop_ip < 0 && sd != 0) {
                    vs_min_len_set(vs, idx, 0);
                } else {
                    vs.min_len_active[kept] = idx;
                    kept += 1;
                }
            }
            vs.min_len_active.resize(kept, 0);
        }
        if vs.gslack_nonzero > 0 {
            var kept: i64 = 0;
            let walk = vs_active_walk(vs);
            for k in 0..vs.gslack_active.len {
                let idx = vs.gslack_active[k];
                if vs.gslack[idx] < 0 || vs.active_seen[idx] == walk { continue; }
                vs.active_seen[idx] = walk;
                let sd = vs.single_def_ip[idx];
                if sd < 0 || (loop_ip >= 0 && sd >= loop_ip) || (loop_ip < 0 && sd != 0) {
                    vs_gslack_set(vs, idx, -1);
                } else {
                    vs.gslack_active[kept] = idx;
                    kept += 1;
                }
            }
            vs.gslack_active.resize(kept, 0);
        }
        let bn = vs.boff_base.len;
        for bi in 0..bn {
            if vs.boff_val[bi] == 0 { continue; }
            let bidx = vs.boff_base[bi];
            let sd = vs.single_def_ip[bidx];
            if sd < 0 || (loop_ip >= 0 && sd >= loop_ip) || (loop_ip < 0 && sd != 0) {
                vs.boff_base.push(bidx);
                vs.boff_add.push(vs.boff_add[bi]);
                vs.boff_val.push(0);
            }
        }
    }
}

fn vs_restore_block_cache(vs: X64VState&, blk: const X64Block&) {
    if vs.in_hr || !blk.has_else_cache { return; }
    for i in 0..5 {
        let lid = blk.else_gpc[i];
        if lid >= 0 {
            let r = VS_SCRATCH_REGS[i];
            if (vs.live_mask & vs_reg_bit(r)) != 0 { continue; }
            vs.gp_cache[r] = lid;
            vs.gp_dirty[r] = false;
            vs.gp_zext32[r] = false;
            vs.gp_cache_dirty = true;
        }
    }
    for i in 0..vs.vcache_count {
        let vl = blk.else_vc[i];
        if vl >= 0 {
            vs.vcache_locals[i] = vl;
            vs.vcache_dirty[i] = false;
            vs.vcache_bb_only[i] = false;
            vs.vcache_active = true;
        }
    }
}

fn vs_on_else(vs: X64VState&, blk: const X64Block& = X64Block {}) {
    vs.checked_inline_reserve = 0;
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);
    vs_restore_block_cache(vs, blk);
    if vs.in_hr || vs.no_bounds || vs.scope_marks.len == 0 { return; }
    if vs.bound_alias_list.len > 0 { vs_bound_clear_aliases(vs); }
    let mk = vs.scope_marks[vs.scope_marks.len - 1];
    let mark = mk.bound as i64;
    while vs.bound_log_idx.len > mark {
        let idx = vs.bound_log_idx.pop();
        let old = vs.bound_log_old.pop();
        if vs.bound_val[idx] != 0 && old == 0 { vs.bound_nonzero -= 1; }
        else if vs.bound_val[idx] == 0 && old != 0 { vs.bound_nonzero += 1; vs.bound_active.push(idx); }
        vs.bound_val[idx] = old;
    }
    let gmark = mk.gslack as i64;
    while vs.gslack_log_idx.len > gmark {
        let idx = vs.gslack_log_idx.pop();
        let old = vs.gslack_log_old.pop();
        if vs.gslack[idx] >= 0 && old < 0 { vs.gslack_nonzero -= 1; }
        else if vs.gslack[idx] < 0 && old >= 0 { vs.gslack_nonzero += 1; vs.gslack_active.push(idx); }
        vs.gslack[idx] = old;
    }
    let bm = mk.boff as i64;
    if vs.boff_base.len > bm {
        vs.boff_base.resize(bm, 0);
        vs.boff_add.resize(bm, 0);
        vs.boff_val.resize(bm, 0);
    }
    let mlm = mk.min_len as i64;
    while vs.min_len_log_idx.len > mlm {
        let idx = vs.min_len_log_idx.pop();
        let old = vs.min_len_log_old.pop();
        if vs.min_len[idx] != 0 && old == 0 { vs.min_len_nonzero -= 1; }
        else if vs.min_len[idx] == 0 && old != 0 { vs.min_len_nonzero += 1; vs.min_len_active.push(idx); }
        vs.min_len[idx] = old;
    }
    let cm = mk.cmp as i64;
    if vs.cmp_facts.len > cm {
        vs.cmp_facts.resize(cm, X64CmpFact {});
    }
    let km = mk.cmp_kill as i64;
    while vs.cmp_kill_log.len > km {
        let ki = vs.cmp_kill_log.pop();
        if ki < vs.cmp_facts.len { vs.cmp_facts[ki].active = true; }
    }
    if blk.has_if_cmp {
        vs_cmp_record(vs, blk.if_cmp);
    }
}

fn vs_seal_block_dom(vs: X64VState&, blocks: X64Block[>..<]&) {
    if blocks.len == 0 || !blocks[blocks.len - 1].dom_active { return; }
    blocks[blocks.len - 1].dom_active = false;
    if vs.in_hr || vs.no_bounds || vs.scope_marks.len == 0 { return; }
    let top = vs.scope_marks.len - 1;
    vs.scope_marks[top].bound = vs.bound_log_idx.len as! i32;
    vs.scope_marks[top].gslack = vs.gslack_log_idx.len as! i32;
    vs.scope_marks[top].boff = vs.boff_base.len as! i32;
    vs.scope_marks[top].min_len = vs.min_len_log_idx.len as! i32;
    vs.scope_marks[top].cmp = vs.cmp_facts.len as! i32;
    vs.scope_marks[top].cmp_kill = vs.cmp_kill_log.len as! i32;
}

fn vs_is_trivial_void_block(m: const wdec::Module&, ip: i64, ins_end: i64) -> i64 {
    if ip >= ins_end { return -1; }
    let ins = m.insns[ip];
    if ins.opcode != 0x02 || ins.imm_kind != wdec::IMM_BLOCK || (ins.u64_val as! i64) != -64 { return -1; }
    let lim = if ip + 128 < ins_end { ip + 128 } else { ins_end };
    var depth: i64 = 0;
    for p in (ip + 1)..lim {
        let op = m.insns[p].opcode;
        if op >= 0x20 && (op < 0xD5 || op >= 0xFC00) { continue; }
        if op == 0x02 || op == 0x03 || op == 0x04 {
            depth += 1;
        } else if op == 0x1F || op == 0x0E {
            return -1;
        } else if op == 0x0B {
            if depth == 0 { return p; }
            depth -= 1;
        } else if op == 0x0C {
            if (m.insns[p].a as i64) == depth {
                if !(depth == 0 && p + 1 < lim && m.insns[p + 1].opcode == 0x0B) { return -1; }
            }
        } else if op == 0x0D || op == 0xD5 || op == 0xD6
            || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
            if (m.insns[p].a as i64) == depth { return -1; }
        }
    }
    return -1;
}

fn vs_on_end(vs: X64VState&) {
    vs.checked_inline_reserve = 0;
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);
    if vs.in_hr || vs.no_bounds || vs.scope_marks.len == 0 { return; }
    if vs.bound_alias_list.len > 0 { vs_bound_clear_aliases(vs); }
    let mk = vs.scope_marks.pop();
    let mark = mk.bound as i64;
    while vs.bound_log_idx.len > mark {
        let idx = vs.bound_log_idx.pop();
        let old = vs.bound_log_old.pop();
        if vs.bound_val[idx] != 0 && old == 0 { vs.bound_nonzero -= 1; }
        else if vs.bound_val[idx] == 0 && old != 0 { vs.bound_nonzero += 1; vs.bound_active.push(idx); }
        vs.bound_val[idx] = old;
    }
    let gmark = mk.gslack as i64;
    while vs.gslack_log_idx.len > gmark {
        let idx = vs.gslack_log_idx.pop();
        let old = vs.gslack_log_old.pop();
        if vs.gslack[idx] >= 0 && old < 0 { vs.gslack_nonzero -= 1; }
        else if vs.gslack[idx] < 0 && old >= 0 { vs.gslack_nonzero += 1; vs.gslack_active.push(idx); }
        vs.gslack[idx] = old;
    }
    let bm = mk.boff as i64;
    if vs.boff_base.len > bm {
        vs.boff_base.resize(bm, 0);
        vs.boff_add.resize(bm, 0);
        vs.boff_val.resize(bm, 0);
    }
    let mlm = mk.min_len as i64;
    while vs.min_len_log_idx.len > mlm {
        let idx = vs.min_len_log_idx.pop();
        let old = vs.min_len_log_old.pop();
        if vs.min_len[idx] != 0 && old == 0 { vs.min_len_nonzero -= 1; }
        else if vs.min_len[idx] == 0 && old != 0 { vs.min_len_nonzero += 1; vs.min_len_active.push(idx); }
        vs.min_len[idx] = old;
    }
    let cm = mk.cmp as i64;
    if vs.cmp_facts.len > cm {
        vs.cmp_facts.resize(cm, X64CmpFact {});
    }
    let km = mk.cmp_kill as i64;
    while vs.cmp_kill_log.len > km {
        let ki = vs.cmp_kill_log.pop();
        if ki < vs.cmp_facts.len { vs.cmp_facts[ki].active = true; }
    }
    let mmark = mk.bound_mod as i64;
    let n_mods = vs.bound_mods.len;
    if mmark < n_mods {
        let has_b = vs.bound_nonzero > 0;
        let has_g = vs.gslack_nonzero > 0;
        let has_ml = vs.min_len_nonzero > 0;
        let has_bo = vs.boff_base.len > 0;
        let has_c = vs.cmp_facts.len > 0;
        if has_b || has_g || has_ml || has_bo || has_c {
            for i in mmark..n_mods {
                let idx = vs.bound_mods[i];
                if has_b && vs.bound_val[idx] != 0 { vs_bound_set_val(vs, idx, 0); }
                if has_g && (idx as i64) < vs.gslack.len && vs.gslack[idx] >= 0 { vs_gslack_set(vs, idx, -1); }
                if has_ml && (idx as i64) < vs.min_len.len && vs.min_len[idx] != 0 { vs_min_len_set(vs, idx, 0); }
                if has_bo { vs_boff_kill(vs, idx); }
                if has_c { vs_cmp_kill_local(vs, idx); }
            }
        }
    }
    if vs.scope_marks.len == 0 {
        for i in 0..n_mods { vs.bound_mod_mark[vs.bound_mods[i]] = -1; }
        vs.bound_mods.clear();
        vs.bound_mod_prev.clear();
    } else if mmark < n_mods {
        let pmark = vs.scope_marks[vs.scope_marks.len - 1].bound_mod;
        var write = mmark;
        for i in mmark..n_mods {
            let idx = vs.bound_mods[i];
            let prev = vs.bound_mod_prev[i];
            if prev >= pmark {
                vs.bound_mod_mark[idx] = prev;
            } else {
                vs.bound_mods[write] = idx;
                vs.bound_mod_prev[write] = prev;
                vs.bound_mod_mark[idx] = write as! i32;
                write += 1;
            }
        }
        vs.bound_mods.resize(write, 0);
        vs.bound_mod_prev.resize(write, 0);
    }
}

fn vs_on_sc_merge(vs: X64VState&) {
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);
    if vs.in_hr || vs.no_bounds || vs.scope_marks.len == 0 { return; }
    if vs.bound_alias_list.len > 0 { vs_bound_clear_aliases(vs); }
    let mk = vs.scope_marks[vs.scope_marks.len - 1];
    let mark = mk.bound as i64;
    while vs.bound_log_idx.len > mark {
        let idx = vs.bound_log_idx.pop();
        let old = vs.bound_log_old.pop();
        if vs.bound_val[idx] != 0 && old == 0 { vs.bound_nonzero -= 1; }
        else if vs.bound_val[idx] == 0 && old != 0 { vs.bound_nonzero += 1; vs.bound_active.push(idx); }
        vs.bound_val[idx] = old;
    }
    let gmark = mk.gslack as i64;
    while vs.gslack_log_idx.len > gmark {
        let idx = vs.gslack_log_idx.pop();
        let old = vs.gslack_log_old.pop();
        if vs.gslack[idx] >= 0 && old < 0 { vs.gslack_nonzero -= 1; }
        else if vs.gslack[idx] < 0 && old >= 0 { vs.gslack_nonzero += 1; vs.gslack_active.push(idx); }
        vs.gslack[idx] = old;
    }
    let bm = mk.boff as i64;
    if vs.boff_base.len > bm {
        vs.boff_base.resize(bm, 0);
        vs.boff_add.resize(bm, 0);
        vs.boff_val.resize(bm, 0);
    }
    let mlm = mk.min_len as i64;
    while vs.min_len_log_idx.len > mlm {
        let idx = vs.min_len_log_idx.pop();
        let old = vs.min_len_log_old.pop();
        if vs.min_len[idx] != 0 && old == 0 { vs.min_len_nonzero -= 1; }
        else if vs.min_len[idx] == 0 && old != 0 { vs.min_len_nonzero += 1; vs.min_len_active.push(idx); }
        vs.min_len[idx] = old;
    }
    let cm = mk.cmp as i64;
    if vs.cmp_facts.len > cm {
        vs.cmp_facts.resize(cm, X64CmpFact {});
    }
    let km = mk.cmp_kill as i64;
    while vs.cmp_kill_log.len > km {
        let ki = vs.cmp_kill_log.pop();
        if ki < vs.cmp_facts.len { vs.cmp_facts[ki].active = true; }
    }
    let mmark = mk.bound_mod as i64;
    if mmark < vs.bound_mods.len {
        let has_b = vs.bound_nonzero > 0;
        let has_g = vs.gslack_nonzero > 0;
        let has_ml = vs.min_len_nonzero > 0;
        let has_bo = vs.boff_base.len > 0;
        let has_c = vs.cmp_facts.len > 0;
        if has_b || has_g || has_ml || has_bo || has_c {
            for i in mmark..vs.bound_mods.len {
                let idx = vs.bound_mods[i];
                if has_b && vs.bound_val[idx] != 0 { vs_bound_set_val(vs, idx, 0); }
                if has_g && (idx as i64) < vs.gslack.len && vs.gslack[idx] >= 0 { vs_gslack_set(vs, idx, -1); }
                if has_ml && (idx as i64) < vs.min_len.len && vs.min_len[idx] != 0 { vs_min_len_set(vs, idx, 0); }
                if has_bo { vs_boff_kill(vs, idx); }
                if has_c { vs_cmp_kill_local(vs, idx); }
            }
        }
    }
}

// push imm32 sign-extends. This repairs the upper half for wide constants and
// for i32 values whose bit 31 is set.
fn x64_push_const(a: X64Asm&, bits: u64) {
    x64_push_imm32(a, bits as! i32);
    if !vs_fits_i32(bits) { x64_mov_mi32(a, false, RSP, 4, (bits >> 32) as! i32); }
}

fn vs_emit_cold_push_arg(a: X64Asm&, mode: u8, reg: u8, disp: i32, imm: u64, tmp: u8) {
    if mode == 0 {
        x64_push(a, reg);
    } else if mode == 1 {
        if vs_fits_i32(imm) {
            x64_push_imm32(a, imm as! i32);
        } else {
            x64_mov_ri64(a, tmp, imm);
            x64_push(a, tmp);
        }
    } else {
        x64_mov_rm(a, true, tmp, RBP, disp);
        x64_push(a, tmp);
    }
}

// The normal path falls through a single conditional branch. Only the
// cold edge pays for calling a shared save/call/restore sequence. Match
// the complete calling convention, including live registers and spills.
fn vs_share_guards(a: X64Asm&, guards: const ColdGuardStub[:], shared: i64[>..]&) {
    var cache: i64[>..] = [];
    cache.resize(4096, -1);
    shared.resize(guards.len, -1);
    for i in guards.len {
        let stub = guards[i];
        if stub.chain_len != 0 { continue; }
        let h = stub.arg1_imm ^ (stub.arg0_imm << 3) ^ ((stub.dst as u64) << 6) ^
            ((stub.arg0_reg as u64) << 5) ^ ((stub.arg1_reg as u64) << 9) ^
            ((stub.live_below as u64) << 2) ^ (stub.vcache_mask as u64) ^ (stub.func_lbl as u64);
        let slot = ((h ^ (h >> 8) ^ (h >> 13)) & 4095) as i64;
        let found = cache[slot];
        if found >= 0 {
            var candidate = guards[found];
            candidate.cold_lbl = stub.cold_lbl;
            candidate.resume_lbl = stub.resume_lbl;
            candidate.chain_start = stub.chain_start; // neither uses the chain
            if candidate == stub {
                if shared[found] < 0 { shared[found] = x64_new_label(a); }
                shared[i] = shared[found];
                continue;
            }
        }
        cache[slot] = i;
    }
}

const COLD_CALL_REGS: u8[7] = [RAX, RCX, RDX, RDI, R11, R10, RSI];

// One out-of-line sequence shared by every cold call with the same callee and
// result handling. Sites push their arguments, call it and jump back.
struct ColdCallThunk {
    label: i64 = -1,
    fast_lbl: i64 = 0,
    sites: i64 = 0,
    wide_args: u32 = 0, // bit k: parameter k is 64-bit
    live: u32 = 0,      // union of registers live at any site
    vcache_mask: u32 = 0,
    args_len: u8 = 0,
    packed: bool = false, // see vs_cold_call_packed
    ret_lo: i8 = -1,
    ret_hi: i8 = -1,
    ret_xmm: i8 = 0,
}

// `(base + disp, site)` fits one more push: base, then site << 16 | disp.
fn vs_cold_call_packed(pool: const ColdStubPool&, c: const ColdCallStub&) -> bool {
    if c.args_len != 2 { return false; }
    let p = pool.call_args[c.args_start as i64];
    let site = pool.call_args[(c.args_start as i64) + 1];
    return p.mode == 3 && p.wide_param && p.disp >= 0 && p.disp <= 0xFFFF
        && site.mode == 1 && !site.wide_param && (site.imm & 0xFFFFFFFF) <= 0x7FFF;
}

// Arguments travel through one 8-byte push each. Exclude the constants
// a sign-extended 32-bit push cannot represent.
fn vs_cold_call_pushable(pool: const ColdStubPool&, c: const ColdCallStub&) -> bool {
    for k in 0..(c.args_len as i64) {
        let arg = pool.call_args[(c.args_start as i64) + k];
        if arg.mode == 1 && arg.wide_param && !vs_fits_i32(if arg.is64 { arg.imm } else { arg.imm & 0xFFFFFFFF }) {
            return false;
        }
    }
    return true;
}

fn vs_group_cold_calls(pool: const ColdStubPool&, group: i32[>..]&, thunks: ColdCallThunk[>..]&) {
    group.resize(pool.calls.len, -1);
    var table: i32[>..] = [];
    table.resize(1024, -1);
    for i in pool.calls.len {
        let c = pool.calls[i];
        if !vs_cold_call_pushable(pool, c) { continue; }
        var wide_args: u32 = 0;
        for k in 0..(c.args_len as i64) {
            if pool.call_args[(c.args_start as i64) + k].wide_param { wide_args |= (1 as u32) << (k as u32); }
        }
        let packed = vs_cold_call_packed(pool, c);
        var slot = (c.fast_lbl * 13 + (if packed { 7 } else { 0 }) + (c.ret_lo as i64) * 5 + (c.ret_hi as i64) * 37 + (c.ret_xmm as i64)) & 1023;
        var found: i64 = -1;
        for _ in 0..32 {
            found = table[slot] as i64;
            if found < 0 { break; }
            let t = thunks[found];
            if t.fast_lbl == c.fast_lbl && t.args_len == c.args_len && t.wide_args == wide_args && t.packed == packed
                && t.ret_lo == c.ret_lo && t.ret_hi == c.ret_hi && t.ret_xmm == c.ret_xmm { break; }
            found = -2;
            slot = (slot + 1) & 1023;
        }
        if found == -2 { continue; }
        if found < 0 {
            found = thunks.len;
            table[slot] = found as! i32;
            thunks.push(ColdCallThunk {
                fast_lbl: c.fast_lbl, wide_args: wide_args, args_len: c.args_len, packed: packed,
                ret_lo: c.ret_lo, ret_hi: c.ret_hi, ret_xmm: c.ret_xmm, ..
            });
        }
        thunks[found].sites += 1;
        thunks[found].live |= c.live_below;
        thunks[found].vcache_mask |= c.vcache_mask as u32;
        group[i] = found as! i32;
    }
}

fn vs_emit_cold_result(a: X64Asm&, lo: i8, hi: i8, ret_xmm: i8) {
    if lo >= 0 { x64_movq_gpr_xmm(a, lo as! u8, 0); }
    if hi >= 0 { x64_pextrq(a, hi as! u8, 0, 1); }
    if ret_xmm > 0 { x64_sse_op(a, 0x66, 0x6F, ret_xmm as! u8, 0); }
}

fn vs_emit_cold_thunk(a: X64Asm&, t: const ColdCallThunk&) {
    x64_bind(a, t.label);
    var saved: i32 = 8; // return address
    for r in COLD_CALL_REGS {
        if (t.live & vs_reg_bit(r)) != 0 { x64_push(a, r); saved += 8; }
    }
    var vectors: i32 = 0;
    for x in 4..16 { if (t.vcache_mask & vs_reg_bit(x as! u8)) != 0 { vectors += 16; } }
    if vectors > 0 {
        x64_sub_ri(a, true, RSP, vectors);
        var at: i32 = 0;
        for x in 4..16 {
            if (t.vcache_mask & vs_reg_bit(x as! u8)) != 0 { x64_movdqu_mr(a, RSP, at, x as! u8); at += 16; }
        }
    }
    let n = t.args_len as i32;
    for k in 0..n {
        x64_mov_rm(a, (t.wide_args & ((1 as u32) << (k as u32))) != 0, VS_FAST_ARGS[k], RSP, vectors + saved + 8 * (n - 1 - k));
    }
    if t.packed {
        x64_movzx_r16(a, RAX, VS_FAST_ARGS[1]);
        x64_add_rr(a, true, VS_FAST_ARGS[0], RAX);
        x64_shift_imm(a, false, 5, VS_FAST_ARGS[1], 16);
    }
    x64_call(a, t.fast_lbl);
    vs_emit_cold_result(a, t.ret_lo, t.ret_hi, t.ret_xmm);
    if vectors > 0 {
        var at: i32 = 0;
        for x in 4..16 {
            if (t.vcache_mask & vs_reg_bit(x as! u8)) != 0 { x64_movdqu_rm(a, x as! u8, RSP, at); at += 16; }
        }
        x64_add_ri(a, true, RSP, vectors);
    }
    var idx: i64 = 6;
    while idx >= 0 {
        let r = COLD_CALL_REGS[idx];
        if (t.live & vs_reg_bit(r)) != 0 { x64_pop(a, r); }
        idx -= 1;
    }
    if n == 0 { x64_ret(a); }
    else { a.code.push(0xC2); a.code.push((8 * n) as! u8); a.code.push(0); }
}

// Each site pushes its argument and jumps to one tail per callee.
fn vs_emit_cold_traps(a: X64Asm&, pool: const ColdStubPool&) {
    var tails: ColdTrapStub[>..] = [];
    for t in pool.traps {
        x64_bind(a, t.cold_lbl);
        if t.has_arg { x64_push_imm32(a, t.arg0 as! i32); }
        var k: i64 = 0;
        while k < tails.len && (tails[k].func_lbl != t.func_lbl || tails[k].has_arg != t.has_arg) { k += 1; }
        if k == tails.len {
            tails.push(ColdTrapStub { cold_lbl: x64_new_label(a), func_lbl: t.func_lbl, arg0: 0, has_arg: t.has_arg });
        }
        x64_jmp(a, tails[k].cold_lbl);
    }
    for t in tails {
        x64_bind(a, t.cold_lbl);
        if !a.free_r13_r14 && !a.free_r14 {
            x64_reset_r14(a, if a.native_program { CTX_BYTES } else { 128 });
        }
        x64_call(a, t.func_lbl);
        x64_jmp(a, pool.traps_unreachable);
    }
}

fn vs_emit_cold_stubs(a: X64Asm&, pool: const ColdStubPool&) {
    var shared: i64[>..] = [];
    if pool.allow_traps && pool.guards.len >= 16 { vs_share_guards(a, pool.guards, shared); }
    for i in pool.guards.len {
        let stub = pool.guards[i];
        x64_bind(a, stub.cold_lbl);
        let common = if shared.len > 0 { shared[i] } else { -1 };
        if common >= 0 {
            x64_call(a, common);
            x64_jmp(a, stub.resume_lbl);
            if a.labels[common] >= 0 { continue; }
            x64_bind(a, common);
        }
        // Save any live scratch or volatile-pinned regs below args at the call site
        let cold_save_regs: u8[7] = [RAX, RCX, RDX, RDI, R11, R10, RSI];
        for r in cold_save_regs {
            if (stub.live_below & vs_reg_bit(r)) != 0 { x64_push(a, r); }
        }
        if stub.vcache_mask != 0 {
            for x in 4..16 {
                if ((stub.vcache_mask as u32) & vs_reg_bit(x as! u8)) != 0 {
                    x64_sub_ri(a, true, RSP, 16);
                    x64_movdqu_mr(a, RSP, 0, x as! u8);
                }
            }
        }
        if stub.is_void {
            let tmp0: u8 = if stub.arg1_mode == 0 && stub.arg1_reg == RAX { RCX } else { RAX };
            vs_emit_cold_push_arg(a, stub.arg0_mode, stub.arg0_reg, stub.arg0_disp, stub.arg0_imm, tmp0);
            vs_emit_cold_push_arg(a, stub.arg1_mode, stub.arg1_reg, stub.arg1_disp, stub.arg1_imm, RAX);
            x64_call(a, stub.func_lbl);
        } else {
            x64_push(a, stub.dst);
            vs_emit_cold_push_arg(a, stub.arg1_mode, stub.arg1_reg, stub.arg1_disp, stub.arg1_imm, RAX);
            x64_call(a, stub.func_lbl);
            x64_pop(a, stub.dst);
            for k in 0..(stub.chain_len as i64) {
                let st = pool.chain[(stub.chain_start as i64) + k];
                if st.add_off != 0 {
                    x64_add_ri(a, true, stub.dst, st.add_off as! i32);
                }
                x64_push(a, stub.dst);
                vs_emit_cold_push_arg(a, 1, 0, 0, st.arg1_imm, RAX);
                x64_call(a, stub.func_lbl);
                x64_pop(a, stub.dst);
            }
        }
        if stub.vcache_mask != 0 {
            var x: i64 = 15;
            while x >= 4 {
                if ((stub.vcache_mask as u32) & vs_reg_bit(x as! u8)) != 0 {
                    x64_movdqu_rm(a, x as! u8, RSP, 0);
                    x64_add_ri(a, true, RSP, 16);
                }
                x -= 1;
            }
        }
        // Restore live scratch and volatile-pinned regs in reverse order
        var idx: i64 = 6;
        while idx >= 0 {
            let r = cold_save_regs[idx];
            if (stub.live_below & vs_reg_bit(r)) != 0 { x64_pop(a, r); }
            idx -= 1;
        }
        if common >= 0 { x64_ret(a); } else { x64_jmp(a, stub.resume_lbl); }
    }
    vs_emit_cold_traps(a, pool);
    var group: i32[>..] = [];
    var thunks: ColdCallThunk[>..] = [];
    vs_group_cold_calls(pool, group, thunks);
    for c, ci in pool.calls {
        x64_bind(a, c.cold_lbl);
        let gi = group[ci] as i64;
        if gi >= 0 && thunks[gi].sites > 1 {
            if thunks[gi].packed {
                let p = pool.call_args[c.args_start as i64];
                x64_push(a, p.reg);
                x64_push_imm32(a, ((pool.call_args[(c.args_start as i64) + 1].imm << 16) | (p.disp as! u64)) as! i32);
            } else {
                for k in 0..(c.args_len as i64) {
                    let arg = pool.call_args[(c.args_start as i64) + k];
                    if arg.mode == 0 { x64_push(a, arg.reg); }
                    else if arg.mode == 3 {
                        x64_push(a, arg.reg);
                        x64_alu_mi(a, true, 0, RSP, 0, arg.disp);
                    }
                    else if arg.mode == 1 { x64_push_const(a, if arg.is64 { arg.imm } else { arg.imm & 0xFFFFFFFF }); }
                    else { x64_push_m(a, RBP, arg.disp); }
                }
            }
            if thunks[gi].label < 0 { thunks[gi].label = x64_new_label(a); }
            x64_call(a, thunks[gi].label);
            x64_jmp(a, c.resume_lbl);
            continue;
        }
        for r in COLD_CALL_REGS {
            if (c.live_below & vs_reg_bit(r)) != 0 { x64_push(a, r); }
        }
        if c.vcache_mask != 0 {
            for x in 4..16 {
                if ((c.vcache_mask as u32) & vs_reg_bit(x as! u8)) != 0 {
                    x64_sub_ri(a, true, RSP, 16);
                    x64_movdqu_mr(a, RSP, 0, x as! u8);
                }
            }
        }
        let n = c.args_len as i64;
        let start = c.args_start as i64;
        var src_reg: i8[5] = [-1, -1, -1, -1, -1];
        var zext_m: u32 = 0;
        for k in 0..n {
            let arg = pool.call_args[start + k];
            if arg.mode == 0 || arg.mode == 3 {
                src_reg[k] = arg.reg as! i8;
                if !arg.is64 { zext_m |= (1 as u32) << (k as u32); }
            }
        }
        let did_z = vs_move_arg_regs(a, src_reg[..n], zext_m);
        for k in 0..n {
            let arg = pool.call_args[start + k];
            let dst = VS_FAST_ARGS[k];
            if arg.mode == 0 || arg.mode == 3 {
                let bit = (1 as u32) << (k as u32);
                if (zext_m & bit) != 0 && (did_z & bit) == 0 {
                    x64_mov_rr(a, false, dst, dst);
                }
                if arg.mode == 3 { x64_lea_disp(a, dst, dst, arg.disp); }
                continue;
            }
            if arg.mode == 1 {
                x64_mov_ri_opt(a, arg.is64, dst, if arg.is64 { arg.imm } else { arg.imm & 0xFFFFFFFF });
            } else {
                x64_mov_rm(a, arg.is64, dst, RBP, arg.disp);
            }
        }
        x64_call(a, c.fast_lbl);
        vs_emit_cold_result(a, c.ret_lo, c.ret_hi, c.ret_xmm);
        if c.vcache_mask != 0 {
            var x: i64 = 15;
            while x >= 4 {
                if ((c.vcache_mask as u32) & vs_reg_bit(x as! u8)) != 0 {
                    x64_movdqu_rm(a, x as! u8, RSP, 0);
                    x64_add_ri(a, true, RSP, 16);
                }
                x -= 1;
            }
        }
        var idx: i64 = 6;
        while idx >= 0 {
            let r = COLD_CALL_REGS[idx];
            if (c.live_below & vs_reg_bit(r)) != 0 { x64_pop(a, r); }
            idx -= 1;
        }
        x64_jmp(a, c.resume_lbl);
    }
    for t in thunks { if t.label >= 0 { vs_emit_cold_thunk(a, t); } }
}

// Shared module-level fast memory.fill helper for current memory (R12=base, R13/[R15+a.mem0_len_slot]=len).
// ABI: RDI = dst (zext if mem32), RAX = val (al), RCX = len (zext if mem32).
// Preserves all callee-saved GP regs [RBX, R8, R9, R10, RSI, R13, R14] and XMM4..XMM15.
fn vs_emit_fast_memset_helper(a: X64Asm&, lbl: i64, trap_lbl: i64, memory64: bool = true) {
    x64_bind(a, lbl);
    if !memory64 {
        x64_lea_sib_w(a, true, R11, RDI, RCX);
    } else {
        x64_mov_rr(a, true, R11, RDI);
        x64_add_rr(a, true, R11, RCX);
        x64_jcc(a, CC_B, trap_lbl);
    }
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, R11, R15, a.mem0_len_slot); }
    else { x64_cmp_rr(a, true, R11, R13); }
    x64_jcc(a, CC_A, trap_lbl);
    x64_add_rr(a, true, RDI, R12);
    if a.isa >= 3 || (a.has_hw_caps && !a.small) {
        let fill_small = x64_new_label(a);
        let fill_vec = x64_new_label(a);
        let fill_sse = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 64);
        x64_jcc(a, CC_B, if a.isa >= 3 { fill_small } else { fill_sse });
        if a.isa < 3 {
            a.code.append([0x41, 0xf6, 0x87]);
            binary::write_i32le(a.code, HW_CAPS_SLOT);
            a.code.push(2);
            x64_jcc(a, CC_E, fill_sse);
        }
        let fill_wide = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 2048);
        x64_jcc(a, CC_B, fill_wide);
        a.code.append([0xf3, 0xaa]); // rep stosb writes whole lines without reading them first
        x64_ret(a);
        x64_bind(a, fill_wide);
        x64_movd_xmm_gpr(a, 0, RAX);
        a.code.append([0xc4, 0xe2, 0x7d, 0x78, 0xc0]); // vpbroadcastb ymm0, xmm0
        x64_bind(a, fill_vec);
        a.code.append([0xc5, 0xfe, 0x7f, 0x07]);       // vmovdqu [rdi], ymm0
        a.code.append([0xc5, 0xfe, 0x7f, 0x47, 0x20]); // vmovdqu [rdi+32], ymm0
        x64_add_ri(a, true, RDI, 64);
        x64_sub_ri(a, true, RCX, 64);
        x64_cmp_ri(a, true, RCX, 64);
        x64_jcc(a, CC_AE, fill_vec);
        let fill_avx_tail = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 32);
        x64_jcc(a, CC_B, fill_avx_tail);
        a.code.append([0xc5, 0xfe, 0x7f, 0x07]);       // vmovdqu [rdi], ymm0
        x64_add_ri(a, true, RDI, 32);
        x64_sub_ri(a, true, RCX, 32);
        x64_bind(a, fill_avx_tail);
        // Overlapping final 32 bytes (orig_len >= 64 guarantees rdi + rcx - 32 >= orig_rdi).
        a.code.append([0xc5, 0xfe, 0x7f, 0x44, 0x0f, 0xe0]); // vmovdqu [rdi+rcx-32], ymm0
        a.code.append([0xc5, 0xf8, 0x77]);                   // vzeroupper
        x64_ret(a);
        if a.isa < 3 {
            x64_bind(a, fill_sse);
            let fill_vec2 = x64_new_label(a);
            let fill_tail = x64_new_label(a);
            x64_cmp_ri(a, true, RCX, 16);
            x64_jcc(a, CC_B, fill_small);
            a.code.append([0x0f, 0xb6, 0xc0]); // movzx eax, al
            x64_mov_ri64(a, R11, 0x0101010101010101);
            a.code.append([0x49, 0x0f, 0xaf, 0xc3]); // imul rax, r11
            x64_movq_xmm_gpr(a, 0, RAX);
            a.code.append([0x66, 0x0f, 0x6c, 0xc0]); // punpcklqdq xmm0, xmm0
            x64_cmp_ri(a, true, RCX, 64);
            x64_jcc(a, CC_B, fill_tail);
            x64_bind(a, fill_vec2);
            a.code.append([0xf3, 0x0f, 0x7f, 0x07]);       // movdqu [rdi], xmm0
            a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x10]); // movdqu [rdi+16], xmm0
            a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x20]); // movdqu [rdi+32], xmm0
            a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x30]); // movdqu [rdi+48], xmm0
            x64_add_ri(a, true, RDI, 64);
            x64_sub_ri(a, true, RCX, 64);
            x64_cmp_ri(a, true, RCX, 64);
            x64_jcc(a, CC_AE, fill_vec2);
            x64_bind(a, fill_tail);
            x64_cmp_ri(a, true, RCX, 16);
            x64_jcc(a, CC_B, fill_small);
            a.code.append([0xf3, 0x0f, 0x7f, 0x07]); // movdqu [rdi], xmm0
            x64_add_ri(a, true, RDI, 16);
            x64_sub_ri(a, true, RCX, 16);
            x64_jmp(a, fill_tail);
        }
        x64_bind(a, fill_small);
    } else {
        let fill_small = x64_new_label(a);
        let fill_vec = x64_new_label(a);
        let fill_tail = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 16);
        x64_jcc(a, CC_B, fill_small);
        a.code.append([0x0f, 0xb6, 0xc0]); // movzx eax, al
        x64_mov_ri64(a, R11, 0x0101010101010101);
        a.code.append([0x49, 0x0f, 0xaf, 0xc3]); // imul rax, r11
        x64_movq_xmm_gpr(a, 0, RAX);
        a.code.append([0x66, 0x0f, 0x6c, 0xc0]); // punpcklqdq xmm0, xmm0
        x64_cmp_ri(a, true, RCX, 64);
        x64_jcc(a, CC_B, fill_tail);
        x64_bind(a, fill_vec);
        a.code.append([0xf3, 0x0f, 0x7f, 0x07]);       // movdqu [rdi], xmm0
        a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x10]); // movdqu [rdi+16], xmm0
        a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x20]); // movdqu [rdi+32], xmm0
        a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x30]); // movdqu [rdi+48], xmm0
        x64_add_ri(a, true, RDI, 64);
        x64_sub_ri(a, true, RCX, 64);
        x64_cmp_ri(a, true, RCX, 64);
        x64_jcc(a, CC_AE, fill_vec);
        x64_bind(a, fill_tail);
        x64_cmp_ri(a, true, RCX, 16);
        x64_jcc(a, CC_B, fill_small);
        a.code.append([0xf3, 0x0f, 0x7f, 0x07]); // movdqu [rdi], xmm0
        x64_add_ri(a, true, RDI, 16);
        x64_sub_ri(a, true, RCX, 16);
        x64_jmp(a, fill_tail);
        x64_bind(a, fill_small);
    }
    a.code.append("\xf3\xaa"); // rep stosb
    x64_ret(a);
}

// Shared module-level raw host memmove helper for cross-memory copies.
// ABI: RDI = host dst, RSI = host src, RCX = len.
fn vs_emit_memmove_raw_helper(a: X64Asm&, lbl: i64) {
    x64_bind(a, lbl);
    x64_memmove(a);
    x64_ret(a);
}

const VS_SMALL_CHK_REGS: u8[10] = [0, 1, 2, 7, 11, 3, 8, 9, 10, 6];
const VS_SMALL_CHK_SUMS: u64[16] = [1, 2, 3, 4, 5, 7, 8, 9, 11, 12, 16, 17, 19, 24, 27, 48];
const VS_SMALL_CHK_COUNT: i64 = 160;

fn vs_small_chk_idx(reg: u8, sum: u64) -> i64 {
    var si: i64 = -1;
    for i in 0..16 {
        if VS_SMALL_CHK_SUMS[i] == sum { si = i; break; }
    }
    if si < 0 { return -1; }
    for ri in 0..10 {
        if VS_SMALL_CHK_REGS[ri] == reg { return ri * 16 + si; }
    }
    return -1;
}

// Emit compact shared bounds-check helpers referenced by --opt-size calls.
// Preserves ALL registers (including the checked address register).
fn vs_emit_small_chk_helpers(a: X64Asm&, base_lbl: i64, used: const u64[3]&, trap_lbl: i64) {
    if base_lbl < 0 || (used[0] == 0 && used[1] == 0 && used[2] == 0) { return; }
    for idx in 0..VS_SMALL_CHK_COUNT {
        let w = idx >> 6;
        let bit = (idx & 63) as u64;
        if ((used[w] >> bit) & 1) == 0 { continue; }
        x64_bind(a, base_lbl + idx);
        let reg = VS_SMALL_CHK_REGS[idx / 16];
        let sum = VS_SMALL_CHK_SUMS[idx % 16];
        if sum == 1 {
            if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, reg, R15, a.mem0_len_slot); }
            else { x64_cmp_rr(a, true, reg, R13); }
            x64_jcc(a, CC_AE, trap_lbl);
            x64_ret(a);
        } else {
            x64_add_ri(a, true, reg, sum as! i32);
            x64_jcc(a, CC_B, trap_lbl);
            if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, reg, R15, a.mem0_len_slot); }
            else { x64_cmp_rr(a, true, reg, R13); }
            x64_jcc(a, CC_A, trap_lbl);
            x64_sub_ri(a, true, reg, sum as! i32);
            x64_ret(a);
        }
    }
}

// Shared module-level fast memory.copy helper for memory 0.
// ABI: RDI = dst (zext if mem32), R11 = src (zext if mem32), RCX = len (zext if mem32).
// Preserves all callee-saved GP regs [RBX, R8, R9, R10, RSI, R13, R14] and XMM4..XMM15.
fn vs_emit_fast_memcpy_helper(a: X64Asm&, lbl: i64, trap_lbl: i64, memory64: bool = true) {
    x64_bind(a, lbl);
    let l_zero = x64_new_label(a);
    x64_test_rr(a, true, RCX, RCX);
    x64_jcc(a, CC_E, l_zero);
    if !memory64 {
        // 32-bit zext R11 + zext RCX <= 0x1FFFFFFFE never overflows 64 bits.
        if a.free_r13_r14 || a.free_r13 {
            x64_mov_rm(a, true, RDX, R15, a.mem0_len_slot);
            x64_lea_sib_w(a, true, RAX, R11, RCX);
            x64_cmp_rr(a, true, RAX, RDX);
            x64_jcc(a, CC_A, trap_lbl);
            x64_lea_sib_w(a, true, RAX, RDI, RCX);
            x64_cmp_rr(a, true, RAX, RDX);
            x64_jcc(a, CC_A, trap_lbl);
        } else {
            x64_lea_sib_w(a, true, RAX, R11, RCX);
            x64_cmp_rr(a, true, RAX, R13);
            x64_jcc(a, CC_A, trap_lbl);
            x64_lea_sib_w(a, true, RAX, RDI, RCX);
            x64_cmp_rr(a, true, RAX, R13);
            x64_jcc(a, CC_A, trap_lbl);
        }
    } else {
        x64_mov_rr(a, true, RAX, R11);
        x64_add_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, trap_lbl);
        if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
        else { x64_cmp_rr(a, true, RAX, R13); }
        x64_jcc(a, CC_A, trap_lbl);
        x64_mov_rr(a, true, RAX, RDI);
        x64_add_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, trap_lbl);
        if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
        else { x64_cmp_rr(a, true, RAX, R13); }
        x64_jcc(a, CC_A, trap_lbl);
    }
    x64_add_rr(a, true, RDI, R12);
    x64_add_rr(a, true, R11, R12);
    let l_dispatch = x64_new_label(a);
    let l_gt16 = x64_new_label(a);
    let l_lt8 = x64_new_label(a);
    let l_lt4 = x64_new_label(a);
    let l_lt2 = x64_new_label(a);
    let l_done = x64_new_label(a);
    let l_gt32 = x64_new_label(a);
    let l_gt64 = x64_new_label(a);
    x64_bind(a, l_dispatch);
    x64_cmp_ri(a, true, RCX, 16);
    x64_jcc(a, CC_A, l_gt16);
    x64_cmp_ri(a, true, RCX, 8);
    x64_jcc(a, CC_B, l_lt8);
    // 8..16 bytes (overlap-safe: load both before storing either)
    x64_mov_rm(a, true, RAX, R11, 0);
    x64_load_idx64_d(a, RDX, R11, RCX, -8);
    x64_mov_mr(a, true, RDI, 0, RAX);
    x64_store_idx64_d(a, RDI, RCX, RDX, -8);
    x64_ret(a);
    x64_bind(a, l_lt8);
    x64_cmp_ri(a, true, RCX, 4);
    x64_jcc(a, CC_B, l_lt4);
    // 4..7 bytes
    x64_mov_rm(a, false, RAX, R11, 0);
    x64_load_idx32_d(a, RDX, R11, RCX, -4);
    x64_mov_mr(a, false, RDI, 0, RAX);
    x64_store_idx32_d(a, RDI, RCX, RDX, -4);
    x64_ret(a);
    x64_bind(a, l_lt4);
    x64_cmp_ri(a, true, RCX, 2);
    x64_jcc(a, CC_B, l_lt2);
    // 2..3 bytes
    x64_load_disp16_zx(a, RAX, R11, 0);
    x64_load_idx16_zx_d(a, RDX, R11, RCX, -2);
    x64_store_disp16(a, RDI, 0, RAX);
    x64_store_idx16_d(a, RDI, RCX, RDX, -2);
    x64_ret(a);
    x64_bind(a, l_lt2);
    x64_test_rr(a, true, RCX, RCX);
    x64_jcc(a, CC_E, l_done);
    x64_load_disp8_zx(a, RAX, R11, 0);
    x64_store_disp8(a, RDI, 0, RAX);
    x64_bind(a, l_done);
    x64_ret(a);
    x64_bind(a, l_zero);
    if a.free_r13_r14 || a.free_r13 {
        x64_mov_rm(a, true, RDX, R15, a.mem0_len_slot);
        x64_cmp_rr(a, true, R11, RDX);
        x64_jcc(a, CC_A, trap_lbl);
        x64_cmp_rr(a, true, RDI, RDX);
        x64_jcc(a, CC_A, trap_lbl);
    } else {
        x64_cmp_rr(a, true, R11, R13);
        x64_jcc(a, CC_A, trap_lbl);
        x64_cmp_rr(a, true, RDI, R13);
        x64_jcc(a, CC_A, trap_lbl);
    }
    x64_ret(a);
    x64_bind(a, l_gt16);
    x64_cmp_ri(a, true, RCX, 64);
    x64_jcc(a, CC_A, l_gt64);
    x64_cmp_ri(a, true, RCX, 32);
    x64_jcc(a, CC_A, l_gt32);
    // 17..32 bytes
    x64_movdqu_rm(a, 0, R11, 0);
    x64_movdqu_idx_d(a, 1, R11, RCX, -16);
    x64_movdqu_mr(a, RDI, 0, 0);
    x64_movdqu_store_idx_d(a, RDI, RCX, 1, -16);
    x64_ret(a);
    x64_bind(a, l_gt32);
    // 33..64 bytes
    x64_movdqu_rm(a, 0, R11, 0);
    x64_movdqu_rm(a, 1, R11, 16);
    x64_movdqu_idx_d(a, 2, R11, RCX, -32);
    x64_movdqu_idx_d(a, 3, R11, RCX, -16);
    x64_movdqu_mr(a, RDI, 0, 0);
    x64_movdqu_mr(a, RDI, 16, 1);
    x64_movdqu_store_idx_d(a, RDI, RCX, 2, -32);
    x64_movdqu_store_idx_d(a, RDI, RCX, 3, -16);
    x64_ret(a);
    x64_bind(a, l_gt64);
    let l_loop64 = x64_new_label(a);
    let l_bwd = x64_new_label(a);
    x64_mov_rr(a, true, RAX, RDI);
    x64_sub_rr(a, true, RAX, R11);
    x64_jcc(a, CC_E, l_done);
    x64_cmp_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_B, l_bwd);
    // Non-overlapping or forward-overlapping (dst < src):
    // 128-byte AVX2 loop when available + 64-byte XMM loop + tail dispatch.
    if !a.small && (a.isa >= 3 || a.has_hw_caps) {
        let l_loop128 = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 128);
        x64_jcc(a, CC_B, l_loop64);
        if a.isa < 3 {
            a.code.append([0x41, 0xf6, 0x87]);
            binary::write_i32le(a.code, HW_CAPS_SLOT);
            a.code.push(2);
            x64_jcc(a, CC_E, l_loop64);
        }
        x64_sub_ri(a, true, RCX, 128);
        x64_bind(a, l_loop128);
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x03]);       // vmovdqu ymm0, [r11]
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x4b, 0x20]); // vmovdqu ymm1, [r11+32]
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x53, 0x40]); // vmovdqu ymm2, [r11+64]
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x5b, 0x60]); // vmovdqu ymm3, [r11+96]
        a.code.append([0xc5, 0xfe, 0x7f, 0x07]);             // vmovdqu [rdi], ymm0
        a.code.append([0xc5, 0xfe, 0x7f, 0x4f, 0x20]);       // vmovdqu [rdi+32], ymm1
        a.code.append([0xc5, 0xfe, 0x7f, 0x57, 0x40]);       // vmovdqu [rdi+64], ymm2
        a.code.append([0xc5, 0xfe, 0x7f, 0x5f, 0x60]);       // vmovdqu [rdi+96], ymm3
        x64_add_ri(a, true, R11, 128);
        x64_add_ri(a, true, RDI, 128);
        x64_sub_ri(a, true, RCX, 128);
        x64_jcc(a, CC_AE, l_loop128);
        x64_add_ri(a, true, RCX, 128);
        let l_avx_lt64 = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 64);
        x64_jcc(a, CC_B, l_avx_lt64);
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x03]);       // vmovdqu ymm0, [r11]
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x4b, 0x20]); // vmovdqu ymm1, [r11+32]
        a.code.append([0xc5, 0xfe, 0x7f, 0x07]);             // vmovdqu [rdi], ymm0
        a.code.append([0xc5, 0xfe, 0x7f, 0x4f, 0x20]);       // vmovdqu [rdi+32], ymm1
        x64_add_ri(a, true, R11, 64);
        x64_add_ri(a, true, RDI, 64);
        x64_sub_ri(a, true, RCX, 64);
        x64_bind(a, l_avx_lt64);
        let l_avx_done = x64_new_label(a);
        x64_cmp_ri(a, true, RCX, 32);
        x64_jcc(a, CC_B, l_avx_done);
        a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x03]);       // vmovdqu ymm0, [r11]
        a.code.append([0xc5, 0xfe, 0x7f, 0x07]);             // vmovdqu [rdi], ymm0
        x64_add_ri(a, true, R11, 32);
        x64_add_ri(a, true, RDI, 32);
        x64_sub_ri(a, true, RCX, 32);
        x64_bind(a, l_avx_done);
        a.code.append([0xc5, 0xf8, 0x77]); // vzeroupper
        x64_test_rr(a, true, RCX, RCX);
        x64_jcc(a, CC_E, l_done);
        x64_jmp(a, l_dispatch);
    }
    x64_bind(a, l_loop64);
    x64_movdqu_rm(a, 0, R11, 0);
    x64_movdqu_rm(a, 1, R11, 16);
    x64_movdqu_rm(a, 2, R11, 32);
    x64_movdqu_rm(a, 3, R11, 48);
    x64_movdqu_mr(a, RDI, 0, 0);
    x64_movdqu_mr(a, RDI, 16, 1);
    x64_movdqu_mr(a, RDI, 32, 2);
    x64_movdqu_mr(a, RDI, 48, 3);
    x64_add_ri(a, true, R11, 64);
    x64_add_ri(a, true, RDI, 64);
    x64_sub_ri(a, true, RCX, 64);
    x64_cmp_ri(a, true, RCX, 64);
    x64_jcc(a, CC_A, l_loop64);
    x64_jmp(a, l_dispatch);
    // Rare backward overlap (dst > src && dst - src < len)
    x64_bind(a, l_bwd);
    x64_backward_blocks(a,R11);
    x64_jmp(a,l_dispatch);
}

// Emit memory.grow for memory 0, inline when there is no shared helper.
// Input: RCX = delta pages. Output: RAX = old pages or -1 on failure.
// Preserves RSI, R8, R9, R10 (and callee-saved registers).
fn vs_emit_mem0_grow_helper(a: X64Asm&, lbl: i64, memory64: bool, guards: bool,
    page_size_log2: u8, update_extra0: bool, extra0_off: i32) {
    if lbl >= 0 {
        x64_align16(a);
        x64_bind(a, lbl);
    }
    if !memory64 { x64_mov_rr(a, false, RCX, RCX); }
    x64_mov_rm(a, true, RAX, R15, 0); // old pages
    x64_mov_rr(a, true, RDX, RAX);
    x64_add_rr(a, true, RDX, RCX); // new pages
    let l_fail = x64_new_label(a);
    x64_jcc(a, CC_B, l_fail);
    x64_mov_rm(a, true, R11, R15, 8); // max pages
    x64_cmp_rr(a, true, RDX, R11);
    x64_jcc(a, CC_A, l_fail);
    if guards {
        // Commit only the new pages. Leave the old size intact on failure.
        let l_mfail = x64_new_label(a);
        let l_mdone = x64_new_label(a);
        x64_push(a, RSI);
        x64_push(a, RDX);
        x64_push(a, RAX);
        x64_mov_rr(a, true, RDI, R12);
        if page_size_log2 == 0 {
            x64_mov_rr(a, true, RSI, RDX);
        } else {
            if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x03, RDI, R15, a.mem0_len_slot); }
            else { x64_add_rr(a, true, RDI, R13); }
            x64_mov_rr(a, true, RSI, RCX);
            x64_shift_imm(a, true, 4, RSI, 16);
        }
        x64_mprotect_rw(a, l_mfail);
        x64_pop(a, RAX);
        x64_pop(a, RDX);
        x64_pop(a, RSI);
        x64_jmp(a, l_mdone);
        x64_bind(a, l_mfail);
        x64_pop(a, RAX);
        x64_pop(a, RDX);
        x64_pop(a, RSI);
        x64_jmp(a, l_fail);
        x64_bind(a, l_mdone);
    }
    x64_mov_mr(a, true, R15, 0, RDX);
    if page_size_log2 != 0 { x64_shift_imm(a, true, 4, RDX, 16); }
    if a.free_r13_r14 || a.free_r13 { x64_mov_mr(a, true, R15, a.mem0_len_slot, RDX); }
    else { x64_mov_rr(a, true, R13, RDX); }
    if update_extra0 {
        x64_mov_mr(a, true, R15, extra0_off, RDX);
    }
    let done = x64_new_label(a);
    if lbl >= 0 { x64_ret(a); } else { x64_jmp(a, done); }
    x64_bind(a, l_fail);
    x64_mov_ri64(a, RAX, 0xFFFFFFFFFFFFFFFF);
    x64_bind(a, done);
    if lbl >= 0 { x64_ret(a); }
}

// Standalone code may also move a call into the trap stub. For libraries
// only fold a bare unreachable, keeping calls and their stack checks intact.
fn vs_can_fold_trap(cs: const ColdStubPool&, vs: const X64VState&, spectre: bool) -> bool {
    // No branch leaves an `if` that only traps, so it never holds a height,
    // even where other blocks of the function do.
    return cs.allow_traps || (cs.traps_unreachable >= 0 && !spectre &&
        (!vs.save_heights || vs.saved_blocks.len > 0));
}

inline fn vs_may_cold_trap(m: const wdec::Module&, ip: i64, ins_end: i64) -> bool {
    if ip + 2 >= ins_end { return false; }
    let i0 = m.insns[ip];
    if i0.opcode != 0x04 || i0.imm_kind != wdec::IMM_BLOCK || (i0.u64_val as! i64) != -64 { return false; }
    let op1 = m.insns[ip + 1].opcode;
    return op1 == 0x00 || op1 == 0x10 || op1 == 0x41;
}

inline fn vs_may_cold_call(m: const wdec::Module&, fast_lbls: const i64[:], ip: i64, ins_end: i64) -> bool {
    if ip + 2 >= ins_end || fast_lbls.len == 0 { return false; }
    let i0 = m.insns[ip];
    if i0.opcode != 0x04 || i0.imm_kind != wdec::IMM_BLOCK { return false; }
    let bt = i0.u64_val as! i64;
    if bt != -64 && bt != -5 && bt != -2 { return false; }
    let op1 = m.insns[ip + 1].opcode;
    return op1 == 0x20 || op1 == 0x41 || op1 == 0x42 || op1 == 0x10;
}

inline fn vs_may_cold_br_call(m: const wdec::Module&, fast_lbls: const i64[:], blocks: const X64Block[:], ip: i64, ins_end: i64) -> bool {
    if ip + 2 >= ins_end || fast_lbls.len == 0 || blocks.len == 0 { return false; }
    if m.insns[ip].a != 0 || blocks[blocks.len - 1].opcode != 0x02 { return false; }
    let op1 = m.insns[ip + 1].opcode;
    return op1 == 0x20 || op1 == 0x41 || op1 == 0x42 || op1 == 0x10;
}

inline fn vs_may_or_cold_trap(m: const wdec::Module&, ip: i64, ins_end: i64) -> bool {
    if ip >= ins_end { return false; }
    let op0 = m.insns[ip].opcode;
    return op0 == 0x20 || op0 == 0x23 || op0 == 0x41 || op0 == 0x42;
}

inline fn vs_can_peek_pinned(vs: const X64VState&, m: const wdec::Module&, next_ip: i64, ins_end: i64) -> bool {
    if vs.pinned_mask == 0 || next_ip >= ins_end { return false; }
    let nop = m.insns[next_ip].opcode;
    return nop == 0x21 || nop == 0x22;
}

// Match `if(void) { [i32.const imm; call f | call f]; unreachable } end`.
// Returns (consumed_insns, func_idx_or_neg1, arg0, has_arg).
fn vs_match_cold_trap(m: const wdec::Module&, ip: i64, ins_end: i64, calls: bool = true) -> i64, i64, u32, bool {
    let insns = m.insns[..];
    if ip >= ins_end { return 0, -1, 0, false; }
    if insns[ip].opcode != 0x04 || insns[ip].imm_kind != wdec::IMM_BLOCK || (insns[ip].u64_val as! i64) != -64 {
        return 0, -1, 0, false;
    }
    if ip + 2 < ins_end && insns[ip + 1].opcode == 0x00 && insns[ip + 2].opcode == 0x0B {
        return 3, -1, 0, false;
    }
    if !calls { return 0, -1, 0, false; }
    if ip + 3 < ins_end && insns[ip + 1].opcode == 0x10 && insns[ip + 2].opcode == 0x00 && insns[ip + 3].opcode == 0x0B {
        let fi = insns[ip + 1].a;
        let tidx, ok = wdec::mod_func_type_idx(m, fi);
        if ok && m.subtypes[tidx].len1 == 0 && m.subtypes[tidx].len2 == 0 {
            return 4, fi as i64, 0, false;
        }
    }
    if ip + 4 < ins_end && insns[ip + 1].opcode == 0x41 && insns[ip + 2].opcode == 0x10
        && insns[ip + 3].opcode == 0x00 && insns[ip + 4].opcode == 0x0B {
        let fi = insns[ip + 2].a;
        let tidx, ok = wdec::mod_func_type_idx(m, fi);
        if ok && m.subtypes[tidx].len1 == 1 && m.subtypes[tidx].len2 == 0
            && m.val_types[m.subtypes[tidx].start1].kind != wtype::ValKind.V128 {
            return 5, fi as i64, insns[ip + 1].a, true;
        }
    }
    return 0, -1, 0, false;
}

// Match `[cmp_result] <non-trapping ops, or a tee> 0x72(i32.or) [<pure ops> 0x72]* <cold_trap>`.
// Returns (matched, tfi, targ, thas).
fn vs_match_or_cold_trap(vs: const X64VState&, m: const wdec::Module&,
                         start_ip: i64, ins_end: i64, calls: bool) -> bool, i64, u32, bool {
    let lim = if start_ip + 48 < ins_end { start_ip + 48 } else { ins_end };
    var h: i64 = 1;
    var or_count: i64 = 0;
    var teed = false;
    var p = start_ip;
    while p < lim {
        let op = m.insns[p].opcode;
        if op == 0x20 || op == 0x23 || op == 0x41 || op == 0x42 {
            h += 1;
        } else if op >= 0x28 && op <= 0x35 && p > start_ip && m.insns[p-1].opcode == 0x20 {
            // Only skip a non-shared read already covered by a dominating
            // memory-0 check. Otherwise its trap must precede unreachable.
            // A tee on the way may have replaced the address that was checked.
            let idx = m.insns[p-1].a;
            let load = m.insns[p];
            let width = vs_scalar_load_width(op);
            if teed || calls || vs.in_hr || load.b != 0 || m.memories.len == 0 || m.memories[0].shared || idx >= vs.bound_val.len ||
                load.u64_val > 0x7FFFFFFF - width || vs.bound_val[idx] < load.u64_val + width {
                return false, -1, 0, false;
            }
        } else if op == 0x45 || op == 0x50 || op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xC0 && op <= 0xC4) ||
            op == 0x22 || op == 0xFD15 || op == 0xFD16 || op == 0xFD18 || op == 0xFD19 || op == 0xFD1B || op == 0xFD1D {
            // A tee or a lane read keeps the height. Nothing reads the
            // locals of a frame that has trapped.
            if h < 2 { return false, -1, 0, false; }
            if op == 0x22 { teed = true; }
        } else if op == 0x6A || op == 0x6B || op == 0x6C || (op >= 0x71 && op <= 0x76)
            || op == 0x7C || op == 0x7D || op == 0x7E || (op >= 0x83 && op <= 0x88)
            || (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A)
            || (op >= 0xFDAB && op <= 0xFDAE) || op == 0xFDB1 {
            if h >= 3 {
                h -= 1;
            } else if h == 2 && op == 0x72 {
                h = 1;
                or_count += 1;
            } else {
                return false, -1, 0, false;
            }
        } else if op == 0x04 && h == 1 && or_count >= 1 {
            let tn, tfi, targ, thas = vs_match_cold_trap(m, p, ins_end, calls);
            if tn > 0 { return true, tfi, targ, thas; }
            return false, -1, 0, false;
        } else {
            return false, -1, 0, false;
        }
        p += 1;
    }
    return false, -1, 0, false;
}

fn vs_alloc_cold_trap(a: X64Asm&, cs: ColdStubPool&, func_lbls: const i64[:], fi: i64, arg0: u32, has_arg: bool) -> i64 {
    if fi < 0 { return cs.traps_unreachable; }
    let fl = func_lbls[fi];
    let n = cs.traps.len;
    let start = if n > 16 { n - 16 } else { 0 };
    var i = n - 1;
    while i >= start {
        let t = cs.traps[i];
        if t.func_lbl == fl && t.has_arg == has_arg && (!has_arg || t.arg0 == arg0) {
            return t.cold_lbl;
        }
        i -= 1;
    }
    let lbl = x64_new_label(a);
    cs.traps.push(ColdTrapStub { cold_lbl: lbl, func_lbl: fl, arg0: arg0, has_arg: has_arg });
    return lbl;
}

// Place 3 scalar operands into arbitrary distinct scratch target regs [d0, d1, d2],
// zero-extending 32-bit values when `w64[i]` is false!
fn vs_place_3_args(a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    v0: VVal, v1: VVal, v2: VVal, d0: u8, d1: u8, d2: u8, w0: bool, w1: bool, w2: bool) {
    var vals: VVal[3] = [v0, v1, v2];
    var dsts: u8[3] = [d0, d1, d2];
    var w64s: bool[3] = [w0, w1, w2];
    var src_reg: i8[3] = [-1, -1, -1];
    var need_zext: bool[3] = [false, false, false];
    for i in 0..3 {
        if vals[i].kind == VK_REG {
            src_reg[i] = vals[i].reg as! i8;
            if !w64s[i] && !vals[i].zext32 { need_zext[i] = true; }
        } else if vals[i].kind == VK_LOCAL {
            let lr = vs.local_reg[vals[i].local_idx];
            if lr >= 0 && ((lr as! u8) == d0 || (lr as! u8) == d1 || (lr as! u8) == d2) {
                src_reg[i] = lr;
                if !w64s[i] && !vs.local_is_32[vals[i].local_idx] { need_zext[i] = true; }
            }
        }
    }
    var progress = true;
    while progress {
        progress = false;
        var need_cycle = false;
        for i in 0..3 {
            if src_reg[i] < 0 || src_reg[i] == (dsts[i] as! i8) { continue; }
            need_cycle = true;
            let dst = dsts[i] as! i8;
            var blocked = false;
            for j in 0..3 {
                if j != i && src_reg[j] == dst { blocked = true; break; }
            }
            if !blocked {
                x64_mov_rr(a, w64s[i], dsts[i], src_reg[i] as! u8);
                src_reg[i] = dst;
                need_zext[i] = false;
                progress = true;
            }
        }
        if !progress && need_cycle {
            for i in 0..3 {
                if src_reg[i] < 0 || src_reg[i] == (dsts[i] as! i8) { continue; }
                let u = src_reg[i];
                let v = dsts[i] as! i8;
                x64_xchg_rr(a, u as! u8, v as! u8);
                for j in 0..3 {
                    if src_reg[j] == u { src_reg[j] = v; }
                    else if src_reg[j] == v { src_reg[j] = u; }
                }
                progress = true;
                break;
            }
        }
    }
    for i in 0..3 {
        let av = vals[i];
        let dst = dsts[i];
        let w = w64s[i];
        if src_reg[i] >= 0 {
            if need_zext[i] { x64_mov_rr(a, false, dst, dst); }
        } else if av.kind == VK_LOCAL {
            let lr = vs.local_reg[av.local_idx];
            if lr >= 0 { x64_mov_rr(a, w, dst, lr as! u8); }
            else { x64_mov_rm(a, w && !vs.local_is_32[av.local_idx], dst, RBP, vs_ldisp(vs, offsets, av.local_idx)); }
        } else if av.kind == VK_IMM {
            x64_mov_ri_opt(a, w, dst, if w { av.imm } else { av.imm & 0xFFFFFFFF });
        }
    }
}

// Copy register arguments before writing constants or stack arguments.
// A later argument may still need the old value of an earlier destination.
// If bit `i` is set in `zext_mask`, zero-extend destination `VS_FAST_ARGS[i]` to 32 bits
// when moved via `mov`; returns bitmask of slots already zero-extended by a 32-bit `mov`.
fn vs_move_arg_regs(a: X64Asm&, src_reg: i8[:], zext_mask: u32 = 0) -> u32 {
    let n = src_reg.len;
    var did_zext: u32 = 0;
    var progress = true;
    while progress {
        progress = false;
        var need_cycle = false;
        for i in 0..n {
            if src_reg[i] < 0 || src_reg[i] == (VS_FAST_ARGS[i] as! i8) { continue; }
            need_cycle = true;
            let dst = VS_FAST_ARGS[i] as! i8;
            var blocked = false;
            for j in 0..n {
                if j != i && src_reg[j] == dst { blocked = true; break; }
            }
            if !blocked {
                let bit = (1 as u32) << (i as u32);
                let is_z = (zext_mask & bit) != 0;
                x64_mov_rr(a, !is_z, VS_FAST_ARGS[i], src_reg[i] as! u8);
                if is_z { did_zext |= bit; }
                src_reg[i] = dst;
                progress = true;
            }
        }
        if !progress && need_cycle {
            // Remaining unplaced VK_REG args form pure permutation cycles; swap one edge with xchg.
            for i in 0..n {
                if src_reg[i] < 0 || src_reg[i] == (VS_FAST_ARGS[i] as! i8) { continue; }
                let u = src_reg[i];
                let v = VS_FAST_ARGS[i] as! i8;
                x64_xchg_rr(a, u as! u8, v as! u8);
                for j in 0..n {
                    if src_reg[j] == u { src_reg[j] = v; }
                    else if src_reg[j] == v { src_reg[j] = u; }
                }
                progress = true;
                break;
            }
        }
    }
    return did_zext;
}

// Move 0..5 scalar call arguments from `args` into VS_FAST_ARGS[0..n-1] using parallel mov/xchg.
// Any slot with its bit set in `i32_mask` is guaranteed to arrive zero-extended to 64 bits.
fn vs_place_fast_args(a: X64Asm&, vs: X64VState&, offsets: const i32[:], args: const VVal[:], n: i64, i32_mask: u32 = 0) {
    var src_reg: i8[5] = [-1, -1, -1, -1, -1];
    var need_zext: u32 = 0;
    for i in 0..n {
        let bit = (1 as u32) << (i as u32);
        let is_i32 = (i32_mask & bit) != 0;
        if args[i].kind == VK_REG {
            src_reg[i] = args[i].reg as! i8;
            if is_i32 && !args[i].zext32 { need_zext |= bit; }
        } else if args[i].kind == VK_LOCAL {
            let lr = vs.local_reg[args[i].local_idx];
            if lr >= 0 && ((lr as! u8) == RDI || (lr as! u8) == R11) {
                src_reg[i] = lr;
                if is_i32 && !vs.local_is_32[args[i].local_idx] { need_zext |= bit; }
            }
        }
    }
    let did_z = vs_move_arg_regs(a, src_reg[..n], i32_mask);
    for i in 0..n {
        let bit = (1 as u32) << (i as u32);
        let is_i32 = (i32_mask & bit) != 0;
        if src_reg[i] >= 0 {
            if (need_zext & bit) != 0 && (did_z & bit) == 0 {
                x64_mov_rr(a, false, VS_FAST_ARGS[i], VS_FAST_ARGS[i]);
            }
            continue;
        }
        let av = args[i];
        let dst = VS_FAST_ARGS[i];
        if av.kind == VK_F32 {
            x64_movd_gpr_xmm(a, dst, av.reg);
        } else if av.kind == VK_F64 {
            x64_movq_gpr_xmm(a, dst, av.reg);
        } else if av.kind == VK_LOCAL {
            let flr = if (av.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[av.local_idx] } else { -1 };
            if flr >= 0 {
                if vs.flocal_is64[av.local_idx] { x64_movq_gpr_xmm(a, dst, flr as! u8); }
                else { x64_movd_gpr_xmm(a, dst, flr as! u8); }
            } else {
                let lr = vs.local_reg[av.local_idx];
                if lr >= 0 { x64_mov_rr(a, !is_i32 && !vs.local_is_32[av.local_idx], dst, lr as! u8); }
                else { x64_mov_rm(a, !is_i32 && !vs.local_is_32[av.local_idx], dst, RBP, vs_ldisp(vs, offsets, av.local_idx)); }
            }
        } else if av.kind == VK_IMM {
            x64_mov_ri_opt(a, !is_i32 && av.is64, dst, if is_i32 { av.imm & 0xFFFFFFFF } else { av.imm });
        }
    }
}

fn vs_place_fast_vargs(a: X64Asm&, vs: X64VState&, offsets: const i32[:], vargs: const VVal[:], nv: i64) {
    var src_reg: i8[4] = [-1, -1, -1, -1];
    for i in 0..nv {
        if vargs[i].kind == VK_XMM {
            src_reg[i] = vargs[i].reg as! i8;
        }
    }
    // Phase 1: Place all VK_XMM args (in XMM0..XMM3) into target XMM0..XMM(nv-1).
    var progress = true;
    while progress {
        progress = false;
        var need_cycle = false;
        for i in 0..nv {
            if src_reg[i] < 0 || src_reg[i] == (i as! i8) { continue; }
            need_cycle = true;
            let dst = i as! i8;
            var blocked = false;
            for j in 0..nv {
                if j != i && src_reg[j] == dst { blocked = true; break; }
            }
            if !blocked {
                x64_sse_op(a, 0x66, 0x6F, i as! u8, src_reg[i] as! u8);
                src_reg[i] = dst;
                progress = true;
            }
        }
        if !progress && need_cycle {
            // Find a free XMM4..15 cycle-breaker (not pinned and not holding live vcache); fall back to [RSP].
            var tmp_x: i32 = -1;
            for x in 4..16 {
                if (vs.xmm_pinned_mask & vs_reg_bit(x as! u8)) != 0 { continue; }
                var in_vc = false;
                for ci in 0..vs.vcache_count {
                    if vs.vcache_locals[ci] >= 0 && vs.vcache_regs[ci] == (x as! i8) { in_vc = true; break; }
                }
                if !in_vc { tmp_x = x as i32; break; }
            }
            for i in 0..nv {
                if src_reg[i] < 0 || src_reg[i] == (i as! i8) { continue; }
                let u = src_reg[i];
                let v = i as! i8;
                if tmp_x >= 0 {
                    let tx = tmp_x as! u8;
                    x64_sse_op(a, 0x66, 0x6F, tx, u as! u8);
                    x64_sse_op(a, 0x66, 0x6F, u as! u8, v as! u8);
                    x64_sse_op(a, 0x66, 0x6F, v as! u8, tx);
                } else {
                    x64_sub_ri(a, true, RSP, 16);
                    x64_movdqu_mr(a, RSP, 0, u as! u8);
                    x64_sse_op(a, 0x66, 0x6F, u as! u8, v as! u8);
                    x64_movdqu_rm(a, v as! u8, RSP, 0);
                    x64_add_ri(a, true, RSP, 16);
                }
                for j in 0..nv {
                    if src_reg[j] == u { src_reg[j] = v; }
                    else if src_reg[j] == v { src_reg[j] = u; }
                }
                progress = true;
                break;
            }
        }
    }
    // Phase 2: Materialize VK_VLOCAL args from vlocal_reg, clean vcache, or [RBP] into XMM0..XMM(nv-1).
    for i in 0..nv {
        let av = vargs[i];
        if av.kind == VK_VLOCAL {
            let dst = i as! u8;
            let xr = vs.vlocal_reg[av.local_idx];
            if xr >= 0 {
                x64_sse_op(a, 0x66, 0x6F, dst, xr as! u8);
            } else {
                let cx = vs_vcache_find(vs, av.local_idx);
                if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, dst, cx as! u8); }
                else { x64_movdqu_rm(a, dst, RBP, vs_ldisp(vs, offsets, av.local_idx)); }
            }
        }
    }
}

fn vs_has_v128_params(m: const wdec::Module&, ty: wtype::SubTypeRec) -> bool {
    for i in 0..ty.len1 {
        if m.val_types[ty.start1 + i].kind == wtype::ValKind.V128 { return true; }
    }
    return false;
}

fn vs_is_fast_sig(m: const wdec::Module&, ty: wtype::SubTypeRec) -> bool {
    if ty.len1 > 16 || ty.len2 > 2 { return false; }
    if ty.len2 == 2 {
        if m.val_types[ty.start2].kind == wtype::ValKind.V128
            || m.val_types[ty.start2 + 1].kind == wtype::ValKind.V128 { return false; }
    }
    var ns: i64 = 0;
    var nv: i64 = 0;
    for i in 0..ty.len1 {
        if m.val_types[ty.start1 + i].kind == wtype::ValKind.V128 { nv += 1; }
        else { ns += 1; }
    }
    return ns <= 12 && nv <= 4;
}

fn vs_emit_load_ret_scalar(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], dst: u8, v: VVal) {
    if v.kind == VK_REG {
        if v.reg != dst { x64_mov_rr(a, true, dst, v.reg); }
    } else if v.kind == VK_F32 {
        x64_movd_gpr_xmm(a, dst, v.reg);
    } else if v.kind == VK_F64 {
        x64_movq_gpr_xmm(a, dst, v.reg);
    } else if v.kind == VK_IMM {
        x64_mov_ri_opt(a, v.is64, dst, v.imm);
    } else if v.kind == VK_LOCAL {
        let flr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
        if flr >= 0 {
            if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, dst, flr as! u8); }
            else { x64_movd_gpr_xmm(a, dst, flr as! u8); }
        } else {
            let lr = vs.local_reg[v.local_idx];
            if lr >= 0 { x64_mov_rr(a, true, dst, lr as! u8); }
            else { x64_mov_rm(a, !vs.local_is_32[v.local_idx], dst, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        }
    }
}

// Load fast-ABI return value into RAX (kind==2), XMM0 (kind==3), or RAX+RDX (kind==4) and clear vstack.
// When `zext32` is true (kind==2 returning i32), guarantees upper 32 bits of RAX are zero.
fn vs_emit_fast_ret_val(a: X64Asm&, vs: X64VState&, offsets: const i32[:], kind: u8, zext32: bool = false) {
    if kind == 2 {
        if vs.stack.len > 0 {
            let v = vs.stack.pop();
            if v.kind == VK_REG {
                if v.reg != RAX { x64_mov_rr(a, !zext32, RAX, v.reg); }
                else if zext32 && !v.zext32 { x64_mov_rr(a, false, RAX, RAX); }
            } else if v.kind == VK_F32 {
                x64_movd_gpr_xmm(a, RAX, v.reg);
            } else if v.kind == VK_F64 {
                x64_movq_gpr_xmm(a, RAX, v.reg);
            } else if v.kind == VK_IMM {
                x64_mov_ri_opt(a, !zext32 && v.is64, RAX, if zext32 { v.imm & 0xFFFFFFFF } else { v.imm });
            } else if v.kind == VK_LOCAL {
                let flr = if (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
                if flr >= 0 {
                    if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, RAX, flr as! u8); }
                    else { x64_movd_gpr_xmm(a, RAX, flr as! u8); }
                } else {
                    let lr = vs.local_reg[v.local_idx];
                    if lr >= 0 {
                        let is_z = zext32 || vs.local_is_32[v.local_idx];
                        if (lr as! u8) != RAX || (zext32 && !vs.local_is_32[v.local_idx]) {
                            x64_mov_rr(a, !is_z, RAX, lr as! u8);
                        }
                    } else {
                        let cr = vs_gpcache_find(vs, v.local_idx);
                        if cr >= 0 {
                            if (cr as! u8) != RAX || (zext32 && !vs.gp_zext32[RAX]) {
                                x64_mov_rr(a, !zext32, RAX, cr as! u8);
                            }
                        } else {
                            x64_mov_rm(a, !zext32 && !vs.local_is_32[v.local_idx], RAX, RBP, vs_ldisp(vs, offsets, v.local_idx));
                        }
                    }
                }
            }
        } else {
            x64_pop(a, RAX);
            if zext32 { x64_mov_rr(a, false, RAX, RAX); }
        }
    } else if kind == 3 {
        if vs.stack.len > 0 {
            let v = vs.stack.pop();
            if v.kind == VK_XMM {
                if v.reg != 0 { x64_sse_op(a, 0x66, 0x6F, 0, v.reg); }
            } else if v.kind == VK_VLOCAL {
                let xr = vs.vlocal_reg[v.local_idx];
                if xr >= 0 {
                    if (xr as! u8) != 0 { x64_sse_op(a, 0x66, 0x6F, 0, xr as! u8); }
                } else {
                    let cx = vs_vcache_find(vs, v.local_idx);
                    if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, 0, cx as! u8); }
                    else { x64_movdqu_rm(a, 0, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                }
            }
        } else {
            x64_movdqu_rm(a, 0, RSP, 0);
            x64_add_ri(a, true, RSP, 16);
        }
    } else if kind == 4 {
        if vs.stack.len >= 2 {
            let v1 = vs.stack.pop();
            let v0 = vs.stack.pop();
            if v0.kind == VK_LOCAL && vs.local_reg[v0.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, v0.local_idx); }
            if v1.kind == VK_LOCAL && vs.local_reg[v1.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, v1.local_idx); }
            if v0.kind == VK_REG && v1.kind == VK_REG {
                if v0.reg == RDX && v1.reg == RAX {
                    x64_xchg_rr(a, RAX, RDX);
                } else if v1.reg == RAX {
                    x64_mov_rr(a, true, RDX, RAX);
                    if v0.reg != RAX { x64_mov_rr(a, true, RAX, v0.reg); }
                } else {
                    if v0.reg != RAX { x64_mov_rr(a, true, RAX, v0.reg); }
                    if v1.reg != RDX { x64_mov_rr(a, true, RDX, v1.reg); }
                }
            } else if v1.kind == VK_REG && v1.reg == RAX {
                x64_mov_rr(a, true, RDX, RAX);
                vs_emit_load_ret_scalar(a, vs, offsets, RAX, v0);
            } else if v0.kind == VK_REG && v0.reg == RDX {
                x64_mov_rr(a, true, RAX, RDX);
                vs_emit_load_ret_scalar(a, vs, offsets, RDX, v1);
            } else {
                vs_emit_load_ret_scalar(a, vs, offsets, RAX, v0);
                vs_emit_load_ret_scalar(a, vs, offsets, RDX, v1);
            }
        } else if vs.stack.len == 1 {
            let v1 = vs.stack.pop();
            if v1.kind == VK_LOCAL && vs.local_reg[v1.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, v1.local_idx); }
            vs_emit_load_ret_scalar(a, vs, offsets, RDX, v1);
            x64_pop(a, RAX);
        } else {
            x64_pop(a, RDX);
            x64_pop(a, RAX);
        }
    }
    vs.stack.clear();
    vs.live_mask = 0;
    vs.xmm_live_mask = 0;
}

// The checked entry uses RAX for its stack-floor check, leaving the
// first three scalar argument registers (RDI, RDX, RCX) available.
fn vs_library_signature(m: const wdec::Module&, ty: wtype::SubTypeRec) -> bool {
    if ty.len1 < 1 || ty.len1 > 3 || ty.len2 != 1 || !wtype::vt_is_numeric(m.val_types[ty.start2]) { return false; }
    for i in ty.len1 {
        if !wtype::vt_is_numeric(m.val_types[ty.start1+i]) { return false; }
    }
    return true;
}

fn vs_numeric_leaf(code: const wdec::Instruction[:]) -> bool {
    if code.len < 2 || code.len > 32 || code[code.len-1].opcode != 0x0B { return false; }
    for i in 0..code.len-1 {
        let op = code[i].opcode;
        if op != 0x1B && !(op >= 0x20 && op <= 0x22) && !(op >= 0x41 && op <= 0xC4) { return false; }
    }
    return true;
}

fn vs_fast_scalar_params(m: const wdec::Module&, ty: wtype::SubTypeRec) -> i64 {
    var ns: i64 = 0;
    for i in 0..ty.len1 {
        if m.val_types[ty.start1 + i].kind != wtype::ValKind.V128 { ns += 1; }
    }
    return ns;
}

// Direct calls can use register entries when the function has no incompatible tail calls.
// When `allow_fast_tail` is true (standalone native without host tail), functions with <= 5
// scalar params whose tail calls target <= 5 scalar-param fast functions also use register entries!
fn vs_prepare_fast_abi(a: X64Asm&, m: const wdec::Module&, fast_lbls: i64[>..]&, library: bool = false, allow_fast_tail: bool = false, canon: const i32[:] = []) {
    fast_lbls.clear();
    let total = wdec::mod_total_funcs(m);
    fast_lbls.resize(total, -1);
    // A checked library needs a stack entry for exported and indirect
    // calls. Only pay for a second entry where there is a direct caller or table target.
    var direct: bool[>..] = [];
    if library {
        direct.resize(total, false);
        for ins in m.insns {
            if ins.opcode == 0x10 && (ins.a as i64) < total { direct[ins.a] = true; }
        }
        for el in m.elements {
            for k in el.items_start..el.items_start + el.items_len {
                if k >= 0 && k < m.elem_exprs.len {
                    let sp = m.elem_exprs[k];
                    for p in sp.start..sp.start + sp.len {
                        if m.insns[p].opcode == 0xD2 && (m.insns[p].a as i64) < total {
                            direct[m.insns[p].a] = true;
                        }
                    }
                }
            }
        }
        // Identical bodies share the code of one of them, so that one needs the second entry if any of them does.
        for same, bi in canon {
            if same >= 0 && direct[(m.imported_funcs as i64) + bi] { direct[(m.imported_funcs as i64) + (same as i64)] = true; }
        }
    }
    var elig: bool[>..] = [];
    elig.resize(m.bodies.len, false);
    for bi in 0..m.bodies.len {
        let fidx = (m.imported_funcs as i64) + bi;
        let ty = m.subtypes[m.functions[bi]];
        if !vs_is_fast_sig(m, ty) { continue; }
        let body = m.bodies[bi];
        if library {
            if !direct[fidx] { continue; }
            if ty.len1 == 0 && ty.len2 == 2 {
                vs_note_provider(a,m,fidx,ty,m.insns[body.insns_start..body.insns_start+body.insns_len]);
            }
            if vs_library_signature(m, ty) {
                let code = m.insns[body.insns_start..body.insns_start+body.insns_len];
                if vs_numeric_leaf(code) || vs_guarded_leaf(code) {
                    vs_note_checked(a,m,fidx,ty,code);
                    if body.locals_len == 0 { numeric_plan(a, m, fidx, ty, code); }
                }
            }
            // In cdylib, R11 is used by the stack-floor check, so allow <= 4 scalar + <= 4 v128 params.
            if vs_fast_scalar_params(m, ty) > 4 { continue; }
            var lib_ok = true;
            for ip in body.insns_start..(body.insns_start + body.insns_len) {
                let op = m.insns[ip].opcode;
                if op == 0x12 || op == 0x13 || op == 0x15 { lib_ok = false; break; }
            }
            if lib_ok { fast_lbls[fidx] = x64_new_label(a); }
            continue;
        }
        if a.static_table0 && !a.small && !a.exceptions && body.locals_len == 0 && vs_library_signature(m, ty) {
            var in_t0 = false;
            for sf in a.static_table0_slots {
                if (sf as i64) == fidx { in_t0 = true; break; }
            }
            if in_t0 {
                let code = m.insns[body.insns_start..body.insns_start+body.insns_len];
                if vs_numeric_leaf(code) { numeric_plan(a, m, fidx, ty, code); }
            }
        }
        let caller_ns = vs_fast_scalar_params(m, ty);
        var ok = true;
        for ip in body.insns_start..(body.insns_start + body.insns_len) {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x15 { ok = false; break; }
            if op == 0x12 {
                if !allow_fast_tail || caller_ns > 5 || ins.a < m.imported_funcs { ok = false; break; }
                let ctid = m.functions[(ins.a - m.imported_funcs) as i64];
                let cty = m.subtypes[ctid];
                if !vs_is_fast_sig(m, cty) || vs_fast_scalar_params(m, cty) > 5 { ok = false; break; }
            } else if op == 0x13 {
                if !allow_fast_tail || caller_ns > 5 || ins.b != 0 || m.tables.len == 0 { ok = false; break; }
                let cty = m.subtypes[ins.a];
                if !vs_is_fast_sig(m, cty) || vs_fast_scalar_params(m, cty) > 5 { ok = false; break; }
            }
        }
        if ok { elig[bi] = true; }
    }
    if library { return; }
    if allow_fast_tail {
        var changed = true;
        while changed {
            changed = false;
            for bi in 0..m.bodies.len {
                if !elig[bi] { continue; }
                let body = m.bodies[bi];
                for ip in body.insns_start..(body.insns_start + body.insns_len) {
                    let ins = m.insns[ip];
                    if ins.opcode == 0x12 {
                        let cbi = (ins.a - m.imported_funcs) as i64;
                        if cbi < 0 || cbi >= m.bodies.len || !elig[cbi] {
                            elig[bi] = false;
                            changed = true;
                            break;
                        }
                    }
                }
            }
        }
    }
    for bi in 0..m.bodies.len {
        if elig[bi] { fast_lbls[(m.imported_funcs as i64) + bi] = x64_new_label(a); }
    }
}

inline fn vs_fits_i32(v: u64) -> bool {
    return ((v as! i32) as i64 as! u64) == v;
}

inline fn vs_reg_bit(r: u8) -> u32 {
    return (1 as u32) << (r as u32);
}

inline fn vs_is_scalar_local(offsets: const i32[:], idx: u32) -> bool {
    let i = idx as i64;
    return i >= 0 && i + 1 < offsets.len && offsets[i + 1] - offsets[i] == 8;
}

inline fn vs_is_v128_local(offsets: const i32[:], idx: u32) -> bool {
    let i = idx as i64;
    return i >= 0 && i + 1 < offsets.len && offsets[i + 1] - offsets[i] == 16;
}

fn vs_clobbers_xmm(ins: const wdec::Instruction&, isa: i32 = 0) -> bool {
    let op = ins.opcode;
    if op == 0xFC0B { return false; }
    if op == 0xFC0A && ins.a == ins.b { return false; }
    if isa >= 2 && ((op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E)) { return false; }
    return op == 0x10 || op == 0x11 || op == 0x14 || op == 0x40 || op == 0x25 || op == 0x26
        || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFE00 && op <= 0xFE4E)
        || (op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E);
}

// Whether a pinned local, read before the instruction at ip and used after it, is still in
// its register then. Calls save a register only while its local is live, but a value that
// waits on the virtual stack can be older than the local's last read or its next write.
fn vs_kept_survives(vs: const X64VState&, m: const wdec::Module&, loc: u32, ip: i64, isa: i32) -> bool {
    let ins = m.insns[ip];
    if (loc as i64) < vs.flocal_reg.len && vs.flocal_reg[loc] >= 0 {
        if !vs_clobbers_xmm(ins, isa) { return true; }
        for idx, k in vs.pinned_flocals { if idx == loc { return ip > vs.fpin_first[k] && ip < vs.fpin_last[k]; } }
        return false;
    }
    let reg = vs.local_reg[loc];
    if reg < 0 || reg == (RBX as! i8) || !vs_clobbers(ins, m.imported_funcs, vs.callee_saved_calls, false, vs.indirect_safe, isa) { return true; }
    for idx in vs.pinned_locals { if vs.local_reg[idx] == reg { return true; } }
    return false;
}

inline fn vs_ldisp(vs: const X64VState&, offsets: const i32[:], idx: u32) -> i32 {
    if vs.local_disp.len != 0 { return vs.local_disp[idx]; }
    return 0 - offsets[(idx as i64) + 1];
}

// Check whether any imported function can appear in a table or funcref.
fn vs_has_import_ref(m: const wdec::Module&) -> bool {
    if m.imported_funcs == 0 { return false; }
    if m.imported_tables > 0 || x64_host_gives_imports(m) { return true; }
    for el in m.elements {
        for k in el.items_start..el.items_start + el.items_len {
            if k < 0 || k >= m.elem_exprs.len { return true; }
            let sp = m.elem_exprs[k];
            if sp.start < 0 || sp.start + sp.len > m.insns.len { return true; }
            for p in sp.start..sp.start + sp.len {
                if m.insns[p].opcode == 0xD2 && m.insns[p].a < m.imported_funcs { return true; }
            }
        }
    }
    for t in m.tables {
        if t.has_init {
            if t.init.start < 0 || t.init.start + t.init.len > m.insns.len { return true; }
            for p in t.init.start..t.init.start + t.init.len {
                if m.insns[p].opcode == 0xD2 && m.insns[p].a < m.imported_funcs { return true; }
            }
        }
    }
    for g in m.globals {
        if g.init.start < 0 || g.init.start + g.init.len > m.insns.len { return true; }
        for p in g.init.start..g.init.start + g.init.len {
            if m.insns[p].opcode == 0xD2 && m.insns[p].a < m.imported_funcs { return true; }
        }
    }
    for ins in m.insns {
        if ins.opcode == 0xD2 && ins.a < m.imported_funcs { return true; }
    }
    return false;
}

fn vs_cached_has_import_ref(a: X64Asm&, m: const wdec::Module&) -> bool {
    if a.import_ref_state != 0 { return a.import_ref_state == 2; }
    let r = vs_has_import_ref(m);
    a.import_ref_state = if r { 2 } else { 1 };
    return r;
}

// A tail jump to a host wrapper skips the caller's epilogue on return.
// Its volatile registers can therefore change across any chain of direct
// calls ending there. Use caller saves only when a host import can actually be tail-called.
fn vs_has_host_tail(m: const wdec::Module&) -> bool {
    if m.imported_funcs == 0 || !m.saw_host_tail { return false; }
    var has_indirect_tail = false;
    for ins in m.insns {
        let op = ins.opcode;
        if op == 0x12 && ins.a < m.imported_funcs { return true; }
        if op == 0x13 || op == 0x15 { has_indirect_tail = true; }
    }
    if !has_indirect_tail { return false; }
    return vs_has_import_ref(m);
}

// Use the same rule for prologue saves and per-instruction reloads.
// Otherwise a reload can read a parameter slot that was never initialized.
fn vs_clobbers(ins: const wdec::Instruction&, imports: u32, callee_saved: bool, no_store: bool = false, indirect_safe: bool = false, isa: i32 = 0) -> bool {
    let op = ins.opcode;
    if op == 0x10 { return !callee_saved || ins.a < imports; }
    if (op == 0x11 || op == 0x14) && indirect_safe { return false; }
    if op == 0xFC0B { return false; }
    if op == 0xFC0A && ins.a == ins.b { return false; }
    if no_store && ((op == 0x40 && ins.a == 0) || op == 0x25 || op == 0x26) { return false; }
    if isa >= 2 && ((op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E)) { return false; }
    return op == 0x11 || op == 0x14 || op == 0x40 || op == 0x25 || op == 0x26
        || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFE00 && op <= 0xFE4E)
        || (op >= 0xFB00 && op <= 0xFBFF)
        || (op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E);
}

// The dataflow over at most this many locals needs one word per block.
const BLOCK_LOCALS_ABOVE: i64 = 64;
const FLOW_LOCALS: i64 = 4096;

// What the backward scan of vs_live_blocks knows about one local.
struct BlockLocal {
    run: i32 = 0,        // the straight run of code with every access so far, or -1
    vol: i32 = 0,        // volatile clobbers counted at the last access seen
    r10: i32 = 0,
    live: bool = false,  // read before the next write
}

root struct VsInitScratch {
    is_float_loc: bool[>..] = [],
    weights: i64[>..] = [],
    def_count: i64[>..] = [],
    use_count: i64[>..] = [],
    def_ip: i64[>..] = [],
    def_loop_depth: i64[>..] = [],
    def_copy_src: i32[>..] = [],
    use_ip: i64[>..] = [],
    must_def: bool[>..] = [],
    def_log: u32[>..] = [],
    def_scope_marks: i64[>..] = [],
    first_ip: i64[>..] = [],
    last_ip: i64[>..] = [],
    loop_parent: i64[>..] = [],
    loop_start_by_id: i64[>..] = [],
    loop_end_by_id: i64[>..] = [],
    gp_clobber_ips: i64[>..] = [],
    f_kind: u8[>..] = [],
    f_lid: i64[>..] = [],
    end_kinds: u8[>..] = [],
    end_lids: i64[>..] = [],
    sw_loc_stk: i32[>..] = [],
    sw_ip_stk: i64[>..] = [],
    block_kind: u8[>..] = [],
    glob_save_g: i32[>..] = [],
    glob_restored: bool[>..] = [],
    vp_start: i64[>..] = [],
    vp_ok: bool[>..] = [],
    br_defs: i64[>..] = [],
    v_crosses: bool[>..] = [],
    gp_vol_crosses: bool[>..] = [],
    gp_r10_crosses: bool[>..] = [],
    u_slot: i32[>..] = [],
    u_list: u32[>..] = [],
    block_locals: BlockLocal[>..] = [],
    loop_live_u: u64[>..] = [],
    loop_live1: u64[>..] = [],
    tc_u: u64[>..] = [],
    tc1: u64[>..] = [],
    b_exit_u: u64[>..] = [],
    b_ex1: u64[>..] = [],
    b_cf_exit_u: u64[>..] = [],
    b_cf1: u64[>..] = [],
    b_else_u: u64[>..] = [],
    b_el1: u64[>..] = [],
    b_has_else: bool[>..] = [],
    b_kind: u8[>..] = [],
    b_lid: i64[>..] = [],
    local_lc: i64[>..] = [],
    gp_cands: u32[>..] = [],
    vol_cands: u32[>..] = [],
    xmm_cands: u32[>..] = [],
    slot_starts: i64[>..] = [],
    slot_ends: i64[>..] = [],
    slot_locs: u32[>..] = [],
    disp_order: u32[>..] = [],
    dweights: i64[>..] = [],
    is_spill: u8[>..] = [],
}

fn vs_scratch_clear(sc: VsInitScratch&) {
    sc.is_float_loc.clear();
    sc.weights.clear();
    sc.def_count.clear();
    sc.use_count.clear();
    sc.def_ip.clear();
    sc.def_loop_depth.clear();
    sc.def_copy_src.clear();
    sc.use_ip.clear();
    sc.must_def.clear();
    sc.def_log.clear();
    sc.def_scope_marks.clear();
    sc.first_ip.clear();
    sc.last_ip.clear();
    sc.loop_parent.clear();
    sc.loop_start_by_id.clear();
    sc.loop_end_by_id.clear();
    sc.gp_clobber_ips.clear();
    sc.f_kind.clear();
    sc.f_lid.clear();
    sc.end_kinds.clear();
    sc.end_lids.clear();
    sc.sw_loc_stk.clear();
    sc.sw_ip_stk.clear();
    sc.block_kind.clear();
    sc.glob_save_g.clear();
    sc.glob_restored.clear();
    sc.vp_start.clear();
    sc.vp_ok.clear();
    sc.br_defs.clear();
    sc.v_crosses.clear();
    sc.gp_vol_crosses.clear();
    sc.gp_r10_crosses.clear();
    sc.u_slot.clear();
    sc.u_list.clear();
    sc.block_locals.clear();
    sc.loop_live_u.clear();
    sc.loop_live1.clear();
    sc.tc_u.clear();
    sc.tc1.clear();
    sc.b_exit_u.clear();
    sc.b_ex1.clear();
    sc.b_cf_exit_u.clear();
    sc.b_cf1.clear();
    sc.b_else_u.clear();
    sc.b_el1.clear();
    sc.b_has_else.clear();
    sc.b_kind.clear();
    sc.b_lid.clear();
    sc.local_lc.clear();
    sc.gp_cands.clear();
    sc.vol_cands.clear();
    sc.xmm_cands.clear();
    sc.slot_starts.clear();
    sc.slot_ends.clear();
    sc.slot_locs.clear();
    sc.disp_order.clear();
    sc.dweights.clear();
    sc.is_spill.clear();
}

// How often the code here runs. A loop counts for 8 passes. An `if` inside the
// innermost loop makes it run in some of them only, one around an inner loop
// makes that loop start less often. `outer_ifs` counts the ifs outside loops.
fn vs_weight(kinds: const u8[:], loops: i64, outer_ifs: i64) -> i64 {
    let once: i64 = if outer_ifs == 0 { 4 } else if outer_ifs == 1 { 2 } else { 1 };
    if loops == 0 { return once; }
    var shift = loops * 3;
    var inside = true;
    var k = kinds.len;
    while k > 0 {
        k -= 1;
        if kinds[k] == 1 { inside = false; }
        if kinds[k] == 2 { shift -= if inside { 3 } else { 2 }; }
    }
    shift = clamp(shift, 3, 12);
    if outer_ifs >= 3 { shift = shift / 3; }
    else if outer_ifs == 2 { shift = shift * 2 / 3; }
    return once << (shift as u32);
}

fn vs_sort_sc_cands(sc: VsInitScratch&, which: i32) {
    let n = if which == 0 { sc.u_list.len }
        else if which == 1 { sc.gp_cands.len }
        else if which == 2 { sc.vol_cands.len }
        else if which == 3 { sc.xmm_cands.len }
        else { sc.disp_order.len };
    var gap = n >> 1;
    while gap > 0 {
        for i in gap..n {
            let v = if which == 0 { sc.u_list[i] }
                else if which == 1 { sc.gp_cands[i] }
                else if which == 2 { sc.vol_cands[i] }
                else if which == 3 { sc.xmm_cands[i] }
                else { sc.disp_order[i] };
            let wv = if which == 4 { sc.dweights[v] } else { sc.weights[v] };
            var j = i;
            while j >= gap {
                let prev = if which == 0 { sc.u_list[j - gap] }
                    else if which == 1 { sc.gp_cands[j - gap] }
                    else if which == 2 { sc.vol_cands[j - gap] }
                    else if which == 3 { sc.xmm_cands[j - gap] }
                    else { sc.disp_order[j - gap] };
                let wp = if which == 4 { sc.dweights[prev] } else { sc.weights[prev] };
                if wp > wv || (wp == wv && prev > v) { break; }
                if which == 0 { sc.u_list[j] = prev; }
                else if which == 1 { sc.gp_cands[j] = prev; }
                else if which == 2 { sc.vol_cands[j] = prev; }
                else if which == 3 { sc.xmm_cands[j] = prev; }
                else { sc.disp_order[j] = prev; }
                j -= gap;
            }
            if which == 0 { sc.u_list[j] = v; }
            else if which == 1 { sc.gp_cands[j] = v; }
            else if which == 2 { sc.vol_cands[j] = v; }
            else if which == 3 { sc.xmm_cands[j] = v; }
            else { sc.disp_order[j] = v; }
        }
        gap >>= 1;
    }
}

fn vs_sort_by_weight(cands: u32[>..]&, weights: const i64[:]) {
    let n = cands.len;
    var gap = n >> 1;
    while gap > 0 {
        for i in gap..n {
            let v = cands[i];
            let wv = weights[v];
            var j = i;
            while j >= gap {
                let prev = cands[j - gap];
                let wp = weights[prev];
                if wp > wv || (wp == wv && prev > v) { break; }
                cands[j] = prev;
                j -= gap;
            }
            cands[j] = v;
        }
        gap >>= 1;
    }
}

fn vs_clobbers_vol(ins: const wdec::Instruction&, isa: i32) -> bool {
    let op = ins.opcode;
    if op == 0x10 || op == 0x11 || op == 0x12 || op == 0x13 || op == 0x14 || op == 0x15
        || op == 0x08 || op == 0x0A || op == 0x1F || op == 0x0E
        || op == 0x3F || op == 0x40 || op == 0x25 || op == 0x26
        || op == 0xB5 || op == 0xBA
        || op == 0x96 || op == 0x97 || op == 0xA4 || op == 0xA5
        || op == 0xAF || op == 0xB1
        || (isa < 2 && ((op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E)))
        || ((ins.imm_kind == wdec::IMM_MEMARG || ins.imm_kind == wdec::IMM_MEMLANE) && ins.b != 0) {
        return true;
    }
    if op >= 0xFA00 {
        if op >= 0xFC00 && op <= 0xFC06 && op != 0xFC05 { return false; }
        return true;
    }
    return false;
}

// Fast opcode-only prefilter: returns false immediately for ~90% of Wasm ops
// (locals, globals, constants, comparisons, integer ALU, mem0 loads/stores)
// without loading the full 39-byte Instruction struct.
inline fn vs_op_may_clobber_vol(op: u16, has_multi_mem: bool) -> bool {
    if op >= 0x20 && op <= 0x8C {
        if has_multi_mem && op >= 0x28 && op <= 0x3E { return true; }
        return op == 0x25 || op == 0x26 || op == 0x3F || op == 0x40;
    }
    if op <= 0x07 || op == 0x09 || (op >= 0x0B && op <= 0x0D) || op == 0x0F || (op >= 0x16 && op <= 0x1E) {
        return false;
    }
    return op <= 0x1F || op >= 0x8D;
}

inline fn vs_op_may_clobber_xmm(op: u16, isa: i32) -> bool {
    if op >= 0x20 && op <= 0x8C {
        return op == 0x25 || op == 0x26 || op == 0x40;
    }
    if op == 0x10 || op == 0x11 || op == 0x14 { return true; }
    if op >= 0xFC08 { return true; }
    if isa < 2 && ((op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E)) { return true; }
    return false;
}

fn vs_clobbers_r10_rsi(ins: const wdec::Instruction&, isa: i32) -> bool {
    let op = ins.opcode;
    if op == 0xFC0A && ins.a == 0 && ins.b == 0 { return false; }
    if op == 0xFC0B && ins.a == 0 { return false; }
    return vs_clobbers_vol(ins, isa);
}

// Give locals that live inside one straight run of code their exact liveness.
// They need no bit in the dataflow below, whose cost grows with the number of
// locals and whose size is limited. Traps that never return do not end a run
// unless their arm reads or writes a local.
fn vs_live_blocks(vs: X64VState&, sc: VsInitScratch&, m: const wdec::Module&, body: wdec::FunctionBodyRec,
    total_locs: i64, nparams: i64, offsets: const i32[:], need_gp_vol: bool, has_multi_mem: bool, isa: i32) {
    let insns = m.insns[..];
    let first = body.insns_start;
    let body_end = first + body.insns_len;
    let last = if body.insns_len > 0 && insns[body_end - 1].opcode == 0x0B { body_end - 2 } else { body_end - 1 };
    sc.block_locals.resize(total_locs, BlockLocal { run: -1, .. });
    for l in sc.u_list {
        if (l as i64) >= nparams { sc.block_locals[l].run = 0; }
    }
    let has_pre_flags = vs.insn_liveness.len > 0;
    vs.insn_liveness.resize(body.insns_len, 0);
    // The first scan finds the locals, the second writes their flags.
    for pass in 0..2 {
        var run: i32 = 1;
        var vol: i32 = 0;
        var r10: i32 = 0;
        var ec = sc.end_kinds.len;
        var ip = last;
        while ip >= first {
            let op = insns[ip].opcode;
            if op >= 0x20 && op <= 0x22 {
                let rel = ip - first;
                let idx = insns[ip].a as i64;
                if idx < total_locs && sc.block_locals[idx].run >= 0
                    && (!has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0) {
                    let l = &sc.block_locals[idx];
                    if pass == 0 {
                        if l.run == 0 {
                            l.run = run;
                            l.vol = vol;
                            l.r10 = r10;
                        } else if l.run != run {
                            l.run = -1;
                        } else {
                            if l.vol != vol { sc.gp_vol_crosses[idx] = need_gp_vol; }
                            if l.r10 != r10 { sc.gp_r10_crosses[idx] = need_gp_vol; }
                        }
                    } else if op == 0x20 {
                        vs.insn_liveness[rel] = if l.live { 0 } else { IL_LAST_USE };
                    } else {
                        vs.insn_liveness[rel] = if l.live { IL_BB_ONLY } else { IL_DEAD_DEF | IL_BB_ONLY };
                    }
                    l.live = op == 0x20;
                }
            } else if op < 0x20 {
                let kind: u8 = if op == 0x0B && ec > 0 { sc.end_kinds[ec - 1] } else { 0 };
                if op == 0x0B && ec > 0 { ec -= 1; }
                if kind == 5 {
                    var start = ip - 1;
                    var plain = true;
                    while insns[start].opcode != 0x04 {
                        let inner = insns[start].opcode;
                        if inner >= 0x20 && inner <= 0x22 || inner == 0x0B || inner == 0x05 { plain = false; }
                        start -= 1;
                    }
                    if plain { ip = start - 1; continue; }
                }
                if op != 0x01 && op != 0x1A && op != 0x1B && op != 0x1C && (op != 0x02 || vs.save_heights) { run += 1; }
            } else if op == 0xD5 || op == 0xD6 || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26
                || (vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa)) {
                run += 1;
            } else if vs_op_may_clobber_vol(op, has_multi_mem) && vs_clobbers_vol(insns[ip], isa) {
                vol += 1;
                if vs_clobbers_r10_rsi(insns[ip], isa) { r10 += 1; }
            }
            ip -= 1;
        }
        if pass == 1 { break; }
        var left: i64 = 0;
        for k in 0..sc.u_list.len {
            let i = sc.u_list[k];
            let l = &sc.block_locals[i];
            if l.run > 0 && !l.live {
                vs.local_needs_zero[i] = false;
                if vs_is_v128_local(offsets, i) { vs.v_bb_only[i] = true; }
            } else {
                if (i as i64) >= nparams {
                    sc.gp_vol_crosses[i] = false;
                    sc.gp_r10_crosses[i] = false;
                }
                l.run = -1;
                sc.u_list[left] = i;
                left += 1;
            }
            l.live = false;
        }
        sc.u_list.resize(left, 0);
    }
}

// Specialized 2-word (65..128 locals) scalar-register backward liveness pass.
// Kept out-of-line from `vs_init` to avoid bloating `vs_init`'s local/CFG size.
fn vs_live_128(
    vs: X64VState&,
    sc: VsInitScratch&,
    m: const wdec::Module&,
    body: wdec::FunctionBodyRec,
    total_locs: i64,
    nparams: i64,
    offsets: const i32[:],
    nloops: i64,
    guard_funcs: const GuardFuncInfo[:],
    has_xmm_clob: bool,
    need_gp_vol: bool,
    use_cold_guards: bool,
    has_multi_mem: bool,
    isa: i32,
) {
    let insns = m.insns[..];
    let nu = sc.u_list.len;
    let bstart = body.insns_start;
    let body_end = bstart + body.insns_len;
    sc.loop_live_u.resize(nloops, 0);
    sc.loop_live1.resize(nloops, 0);
    var vc0: u64 = 0; var vc1: u64 = 0;
    var gv0: u64 = 0; var gv1: u64 = 0;
    var gr0: u64 = 0; var gr1: u64 = 0;
    var vcfl0: u64 = 0; var vcfl1: u64 = 0;
    var l0: u64 = 0; var l1: u64 = 0;
    var cf0: u64 = 0; var cf1: u64 = 0;
    let has_pre_flags = vs.insn_liveness.len > 0;
    vs.insn_liveness.resize(body.insns_len, 0);
    let last_body_ip = if body_end > bstart && insns[body_end - 1].opcode == 0x0B {
        body_end - 2
    } else { body_end - 1 };
    var any_unconverged = false;
    var ec = sc.end_kinds.len;
    var bd: i64 = 0;
    var tc_depth: i64 = 0;
    var active_loops: i64 = 0;
    var ol_ip: i64 = -1;
    var ol_ec: i64 = 0;
    var ol_bd: i64 = 0;
    var ol_tc: i64 = 0;
    var ol_iter: i64 = 0;
    var ol_changed = false;
    var ol_l0: u64 = 0; var ol_l1: u64 = 0;
    var ol_cf0: u64 = 0; var ol_cf1: u64 = 0;
    var ol_vc0: u64 = 0; var ol_vc1: u64 = 0;
    var ol_gv0: u64 = 0; var ol_gv1: u64 = 0;
    var ol_gr0: u64 = 0; var ol_gr1: u64 = 0;
    var ol_vcfl0: u64 = 0; var ol_vcfl1: u64 = 0;
    var ip = last_body_ip;
    while ip >= bstart {
        let op = insns[ip].opcode;
        if op == 0x20 {
            let rel = ip - bstart;
            if !has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0 {
                let idx = insns[ip].a as i64;
                if idx < total_locs {
                    let s = sc.u_slot[idx] as i64;
                    if s >= 0 {
                        if s < 64 {
                            let bit = (1 as u64) << (s as u32);
                            vs.insn_liveness[rel] = if (l0 & bit) == 0 { IL_LAST_USE } else { 0 };
                            l0 |= bit;
                        } else {
                            let bit = (1 as u64) << ((s - 64) as u32);
                            vs.insn_liveness[rel] = if (l1 & bit) == 0 { IL_LAST_USE } else { 0 };
                            l1 |= bit;
                        }
                    }
                }
            }
            ip -= 1; continue;
        }
        if op == 0x21 || op == 0x22 {
            let rel = ip - bstart;
            if !has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0 {
                let idx = insns[ip].a as i64;
                if idx < total_locs {
                    let s = sc.u_slot[idx] as i64;
                    if s >= 0 {
                        if s < 64 {
                            let bit = (1 as u64) << (s as u32);
                            if (l0 & bit) == 0 { vs.insn_liveness[rel] = IL_DEAD_DEF | IL_BB_ONLY; }
                            else if (cf0 & bit) == 0 { vs.insn_liveness[rel] = IL_BB_ONLY; }
                            else { vs.insn_liveness[rel] = 0; }
                            l0 &= ~bit;
                            cf0 &= ~bit;
                        } else {
                            let bit = (1 as u64) << ((s - 64) as u32);
                            if (l1 & bit) == 0 { vs.insn_liveness[rel] = IL_DEAD_DEF | IL_BB_ONLY; }
                            else if (cf1 & bit) == 0 { vs.insn_liveness[rel] = IL_BB_ONLY; }
                            else { vs.insn_liveness[rel] = 0; }
                            l1 &= ~bit;
                            cf1 &= ~bit;
                        }
                    }
                }
            }
            ip -= 1; continue;
        }
        if (op >= 0x41 && op <= 0x8C) || (!has_multi_mem && op >= 0x28 && op <= 0x3E)
            || op == 0x23 || op == 0x24 || op == 0x01 || op == 0x1A || op == 0x1B
            || op == 0xA7 || (op >= 0xC0 && op <= 0xC4) {
            ip -= 1; continue;
        }
        if op == 0x0B {
            let ek_peek: u8 = if ec > 0 { sc.end_kinds[ec - 1] } else { 0 };
            if ek_peek == 1 && active_loops == 0 && ol_ip != ip {
                ol_ip = ip; ol_ec = ec; ol_bd = bd; ol_tc = tc_depth;
                ol_iter = 0; ol_changed = false;
                ol_l0 = l0; ol_l1 = l1; ol_cf0 = cf0; ol_cf1 = cf1;
                ol_vc0 = vc0; ol_vc1 = vc1; ol_gv0 = gv0; ol_gv1 = gv1;
                ol_gr0 = gr0; ol_gr1 = gr1; ol_vcfl0 = vcfl0; ol_vcfl1 = vcfl1;
            }
            if ek_peek != 4 && ek_peek != 5 {
                vcfl0 |= l0; vcfl1 |= l1;
                cf0 = l0; cf1 = l1;
            }
            if ec > 0 {
                ec -= 1;
                let ek = ek_peek;
                let elid = sc.end_lids[ec];
                if bd >= sc.b_exit_u.len {
                    sc.b_exit_u.push(l0); sc.b_ex1.push(l1);
                    sc.b_cf_exit_u.push(cf0); sc.b_cf1.push(cf1);
                    sc.b_else_u.push(0); sc.b_el1.push(0);
                } else {
                    sc.b_exit_u[bd] = l0; sc.b_ex1[bd] = l1;
                    sc.b_cf_exit_u[bd] = cf0; sc.b_cf1[bd] = cf1;
                    sc.b_else_u[bd] = 0; sc.b_el1[bd] = 0;
                }
                if ek == 3 && elid >= 0 {
                    var tv0: u64 = if tc_depth > 0 { sc.tc_u[tc_depth - 1] } else { 0 };
                    var tv1: u64 = if tc_depth > 0 { sc.tc1[tc_depth - 1] } else { 0 };
                    let tins = insns[elid];
                    for ci in wdec::pool_start(tins)..wdec::pool_start(tins) + wdec::pool_len(tins) {
                        let d = m.catches[ci].label as i64;
                        if d < bd {
                            let t = bd - 1 - d;
                            if sc.b_kind[t] == 1 { let tl = sc.b_lid[t]; tv0 |= sc.loop_live_u[tl]; tv1 |= sc.loop_live1[tl]; }
                            else { tv0 |= sc.b_exit_u[t]; tv1 |= sc.b_ex1[t]; }
                        }
                    }
                    if tc_depth >= sc.tc_u.len { sc.tc_u.push(tv0); sc.tc1.push(tv1); }
                    else { sc.tc_u[tc_depth] = tv0; sc.tc1[tc_depth] = tv1; }
                    tc_depth += 1;
                }
                sc.b_has_else.push(false);
                sc.b_kind.push(ek);
                sc.b_lid.push(elid);
                bd += 1;
                if ek == 1 { active_loops += 1; }
            }
            ip -= 1; continue;
        }
        if op == 0x05 {
            if bd > 0 {
                let top = bd - 1;
                let in_cold_call = sc.b_kind[top] == 4;
                sc.b_else_u[top] = l0; sc.b_el1[top] = l1;
                l0 = sc.b_exit_u[top]; l1 = sc.b_ex1[top];
                if !in_cold_call {
                    vcfl0 |= sc.b_else_u[top] | l0; vcfl1 |= sc.b_el1[top] | l1;
                    cf0 = l0; cf1 = l1;
                }
                sc.b_has_else[top] = true;
            }
            ip -= 1; continue;
        }
        if op == 0x04 {
            if bd > 0 {
                bd -= 1;
                let he = sc.b_has_else.pop();
                let bk = sc.b_kind.pop();
                let _ = sc.b_lid.pop();
                if bk == 4 {
                    l0 |= if he { sc.b_else_u[bd] } else { sc.b_exit_u[bd] };
                    l1 |= if he { sc.b_el1[bd] } else { sc.b_ex1[bd] };
                    cf0 = sc.b_cf_exit_u[bd]; cf1 = sc.b_cf1[bd];
                } else if he {
                    l0 |= sc.b_else_u[bd]; l1 |= sc.b_el1[bd];
                    cf0 = l0; cf1 = l1;
                    vcfl0 |= l0; vcfl1 |= l1;
                } else if bk == 5 && (l0 | l1) == 0 {
                    l0 |= sc.b_exit_u[bd]; l1 |= sc.b_ex1[bd];
                    cf0 |= sc.b_cf_exit_u[bd]; cf1 |= sc.b_cf1[bd];
                } else {
                    l0 |= sc.b_exit_u[bd]; l1 |= sc.b_ex1[bd];
                    cf0 = l0; cf1 = l1;
                    vcfl0 |= l0; vcfl1 |= l1;
                }
            }
            ip -= 1; continue;
        }
        if op == 0x02 || op == 0x1F {
            if bd > 0 {
                bd -= 1;
                let _ = sc.b_has_else.pop();
                let _ = sc.b_kind.pop();
                let _ = sc.b_lid.pop();
            }
            if op == 0x02 {
                if vs.save_heights {
                    cf0 = l0; cf1 = l1;
                    vcfl0 |= l0; vcfl1 |= l1;
                }
                ip -= 1; continue;
            }
            if tc_depth > 0 { tc_depth -= 1; }
            cf0 = l0; cf1 = l1;
            vcfl0 |= l0; vcfl1 |= l1;
        } else if op == 0x03 {
            cf0 = l0; cf1 = l1;
            vcfl0 |= l0; vcfl1 |= l1;
            if bd > 0 {
                bd -= 1;
                let _ = sc.b_has_else.pop();
                let _ = sc.b_kind.pop();
                let lid = sc.b_lid.pop();
                if lid >= 0 {
                    let n0 = sc.loop_live_u[lid] | l0;
                    let n1 = sc.loop_live1[lid] | l1;
                    if n0 != sc.loop_live_u[lid] || n1 != sc.loop_live1[lid] {
                        sc.loop_live_u[lid] = n0;
                        sc.loop_live1[lid] = n1;
                        ol_changed = true;
                    }
                }
            }
            if active_loops > 0 { active_loops -= 1; }
            if active_loops == 0 && ol_ip >= 0 {
                if ol_changed {
                    ol_iter += 1;
                    if ol_iter < 8 {
                        ol_changed = false;
                        ip = ol_ip; ec = ol_ec; bd = ol_bd; tc_depth = ol_tc;
                        sc.b_has_else.resize(bd, false);
                        sc.b_kind.resize(bd, 0);
                        sc.b_lid.resize(bd, 0);
                        l0 = ol_l0; l1 = ol_l1; cf0 = ol_cf0; cf1 = ol_cf1;
                        vc0 = ol_vc0; vc1 = ol_vc1; gv0 = ol_gv0; gv1 = ol_gv1;
                        gr0 = ol_gr0; gr1 = ol_gr1; vcfl0 = ol_vcfl0; vcfl1 = ol_vcfl1;
                        continue;
                    }
                    any_unconverged = true;
                    break;
                }
                ol_ip = -1;
            }
            ip -= 1; continue;
        } else if op == 0x0C {
            let d = insns[ip].a as i64;
            if d >= bd { l0 = 0; l1 = 0; }
            else {
                let t = bd - 1 - d;
                if sc.b_kind[t] == 1 { let tl = sc.b_lid[t]; l0 = sc.loop_live_u[tl]; l1 = sc.loop_live1[tl]; }
                else { l0 = sc.b_exit_u[t]; l1 = sc.b_ex1[t]; }
            }
            cf0 = l0; cf1 = l1;
            vcfl0 |= l0; vcfl1 |= l1;
            ip -= 1; continue;
        } else if op == 0x0D || op == 0xD5 || op == 0xD6
            || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
            let d = insns[ip].a as i64;
            if d < bd {
                let t = bd - 1 - d;
                if sc.b_kind[t] == 1 { let tl = sc.b_lid[t]; l0 |= sc.loop_live_u[tl]; l1 |= sc.loop_live1[tl]; }
                else { l0 |= sc.b_exit_u[t]; l1 |= sc.b_ex1[t]; }
            }
            cf0 = l0; cf1 = l1;
            vcfl0 |= l0; vcfl1 |= l1;
            if op == 0x0D { ip -= 1; continue; }
        } else if op == 0x0E {
            var t0: u64 = 0; var t1: u64 = 0;
            let dd = insns[ip].b as i64;
            if dd < bd {
                let t = bd - 1 - dd;
                if sc.b_kind[t] == 1 { let tl = sc.b_lid[t]; t0 |= sc.loop_live_u[tl]; t1 |= sc.loop_live1[tl]; }
                else { t0 |= sc.b_exit_u[t]; t1 |= sc.b_ex1[t]; }
            }
            let npl = wdec::pool_len(insns[ip]);
            let pstart = wdec::pool_start(insns[ip]);
            for k in 0..npl {
                let d = m.u32_pool[pstart + k] as i64;
                if d < bd {
                    let t = bd - 1 - d;
                    if sc.b_kind[t] == 1 { let tl = sc.b_lid[t]; t0 |= sc.loop_live_u[tl]; t1 |= sc.loop_live1[tl]; }
                    else { t0 |= sc.b_exit_u[t]; t1 |= sc.b_ex1[t]; }
                }
            }
            l0 = t0; l1 = t1; cf0 = t0; cf1 = t1;
            vcfl0 |= t0; vcfl1 |= t1;
        } else if op == 0x00 || op == 0x0F || op == 0x12 || op == 0x13 || op == 0x15 {
            l0 = 0; l1 = 0; cf0 = 0; cf1 = 0;
            ip -= 1; continue;
        } else if op == 0x08 || op == 0x0A {
            if tc_depth > 0 {
                l0 = sc.tc_u[tc_depth - 1]; l1 = sc.tc1[tc_depth - 1];
                cf0 = l0; cf1 = l1;
                vcfl0 |= l0; vcfl1 |= l1;
            } else {
                l0 = 0; l1 = 0; cf0 = 0; cf1 = 0;
                ip -= 1; continue;
            }
        } else if op == 0x10 || op == 0x11 || op == 0x14
            || (has_xmm_clob && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa)) {
            if tc_depth > 0 && (op == 0x10 || op == 0x11 || op == 0x14) {
                l0 |= sc.tc_u[tc_depth - 1]; l1 |= sc.tc1[tc_depth - 1];
            }
            let xc = has_xmm_clob && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa);
            let is_cold_call_op = op == 0x10 && bd > 0 && sc.b_kind[bd - 1] == 4;
            let is_cold_guard_op = op == 0x10 && use_cold_guards
                && (insns[ip].a as i64) < guard_funcs.len && guard_funcs[insns[ip].a].global_idx >= 0;
            let transparent = is_cold_call_op || is_cold_guard_op;
            if !transparent { cf0 = l0; cf1 = l1; }
            if xc {
                vc0 |= l0; vc1 |= l1;
                if !transparent { vcfl0 |= l0; vcfl1 |= l1; }
            }
        }
        if need_gp_vol && (l0 | l1) != 0 && vs_op_may_clobber_vol(op, has_multi_mem) && vs_clobbers_vol(insns[ip], isa) {
            gv0 |= l0; gv1 |= l1;
            if vs_clobbers_r10_rsi(insns[ip], isa) { gr0 |= l0; gr1 |= l1; }
        }
        ip -= 1;
    }
    if !any_unconverged {
        for k in 0..nu {
            let i = sc.u_list[k] as i64;
            let bit = (1 as u64) << ((k & 63) as u32);
            let lv = if k < 64 { l0 } else { l1 };
            let cfv = if k < 64 { cf0 } else { cf1 };
            let vcv = if k < 64 { vc0 } else { vc1 };
            let vcflv = if k < 64 { vcfl0 } else { vcfl1 };
            let gvv = if k < 64 { gv0 } else { gv1 };
            let grv = if k < 64 { gr0 } else { gr1 };
            if i < nparams && (cfv & bit) == 0 { vs.param_bb_only[i] = true; }
            if i >= nparams && vs.local_needs_zero[i] && (lv & bit) == 0 { vs.local_needs_zero[i] = false; }
            if (vcv & bit) != 0 { sc.v_crosses[i] = true; }
            if vs_is_v128_local(offsets, i as u32) {
                if (vcflv & bit) == 0 { vs.v_bb_only[i] = true; }
            } else if vs_is_scalar_local(offsets, i as u32) {
                if (gvv & bit) != 0 { sc.gp_vol_crosses[i] = true; }
                if (grv & bit) != 0 { sc.gp_r10_crosses[i] = true; }
            }
        }
    } else {
        for kl in 0..vs.insn_liveness.len { vs.insn_liveness[kl] &= (IL_NOOP_GLOBAL | IL_BLOCK_RES); }
        for k in 0..nu {
            let i = sc.u_list[k] as i64;
            if has_xmm_clob && (vs_is_v128_local(offsets, i as u32) || sc.is_float_loc[i]) {
                sc.v_crosses[i] = true;
            }
            if vs_is_scalar_local(offsets, i as u32) {
                sc.gp_vol_crosses[i] = true;
                sc.gp_r10_crosses[i] = true;
            }
        }
    }
}

// Pre-scan body to pick hottest scalar & v128 locals (loop-weighted) into pinned regs.
fn vs_init<ReserveXmm>(
    vs: X64VState&,
    sc: VsInitScratch&,
    m: const wdec::Module&,
    body_idx: i64,
    total_locs: i64,
    nparams: i64,
    offsets: const i32[:],
    min_mem0: u64,
    callee_saved_calls: bool,
    roles: const u8[:] = [],
    allow_cold_traps: bool = false,
    guard_funcs: const GuardFuncInfo[:] = [],
    fast_lbls: const i64[:] = [],
    no_store: bool = false,
    pre_hr_words: const u64[:] = [],
    allow_pack: bool = false,
    indirect_safe: bool = false,
    can_pin_r13: bool = false,
    can_pin_r14: bool = false,
    fast_ret_kind: u8 = 0,
    isa: i32 = 2,
    vol_r10_rsi: bool = false,
    baseline: bool = false,
    allow_vol_rdi_r11: bool = false,
    free_r13_r14: bool = false,
    free_r14: bool = false,
    vol_rsi: bool = false,
) {
    // One view for the whole analysis: each `m.insns[ip]` would reload it.
    let insns = m.insns[..];
    vs_scratch_clear(sc);
    vs.active = true;
    vs.allow_cold_calls = allow_cold_traps;
    vs.store_mode = !no_store;
    vs.save_heights = m.bodies[body_idx].needs_stack_restore;
    vs.has_stack_restore = m.bodies[body_idx].needs_stack_restore;
    vs.min_mem0_bytes = min_mem0;
    vs.callee_saved_calls = callee_saved_calls;
    vs.indirect_safe = indirect_safe;
    vs.local_reg.resize(total_locs, -1);
    vs.local_is_32.resize(total_locs, false);
    vs.local_used.resize(total_locs, false);
    vs.local_ro.resize(total_locs, true);
    vs.local_forward.resize(total_locs, false);
    vs.local_two_use.resize(total_locs, false);
    vs.local_needs_zero.resize(total_locs, false);
    vs.param_used.resize(nparams, false);
    vs.param_needs_home.resize(nparams, false);
    vs.vlocal_reg.resize(total_locs, -1);
    vs.flocal_pinned_mask = 0;
    vs.single_def_ip.resize(total_locs, -1);
    vs.copy_root.resize(total_locs, 0);
    vs.no_bounds = baseline;
    if !baseline {
        vs.bound_val.resize(total_locs, 0);
        vs.gslack.resize(total_locs, -1);
        vs.bound_alias.resize(total_locs, -1);
        vs.bound_mod_mark.resize(total_locs, -1);
        vs.param_bb_only.resize(nparams, false);
        vs.flocal_reg.resize(total_locs, -1);
        vs.flocal_is64.resize(total_locs, false);
        vs.v_bb_only.resize(total_locs, false);
        sc.is_float_loc.resize(total_locs, false);
    }
    let init_ty = m.subtypes[m.functions[body_idx]];
    let init_body = m.bodies[body_idx];
    for i in 0..total_locs {
        let vk = if i < nparams { m.val_types[init_ty.start1 + i].kind }
            else { m.local_types[init_body.locals_start + i - nparams].kind };
        vs.local_is_32[i] = vk == wtype::ValKind.I32 || vk == wtype::ValKind.F32;
        vs.copy_root[i] = i as u32;
        if !baseline {
            if vk == wtype::ValKind.F32 {
                sc.is_float_loc[i] = true;
            } else if vk == wtype::ValKind.F64 {
                sc.is_float_loc[i] = true;
                vs.flocal_is64[i] = true;
            }
        }
    }

    let body = m.bodies[body_idx];
    let body_end = body.insns_start + body.insns_len;
    sc.weights.resize(total_locs, 0);
    sc.def_count.resize(total_locs, 0);
    sc.use_count.resize(total_locs, 0);
    sc.def_ip.resize(total_locs, -1);
    sc.def_loop_depth.resize(total_locs, -1);
    sc.def_copy_src.resize(total_locs, -1);
    sc.use_ip.resize(total_locs, -1);
    sc.must_def.resize(total_locs, false);
    for i in 0..nparams { sc.must_def[i] = true; }
    sc.first_ip.resize(total_locs, -1);
    sc.last_ip.resize(total_locs, -1);
    var nloops: i64 = 0;
    var current_loop: i64 = -1;
    var n_void_blocks: i64 = 0;
    var has_try = false;
    var loop_depth: i64 = 0;
    var if_in_loop: i64 = 0;
    var outer_if_depth: i64 = 0;
    var clobber_count: i64 = 0;
    var xmm_clobber_weight: i64 = 0;
    var has_any_call = false;
    var uses_r14 = false;
    var uses_r15 = false;
    var cold_trap_end: i64 = -1;
    let use_cold_calls = allow_cold_traps && !vs.save_heights && callee_saved_calls && fast_lbls.len > 0 && roles.len <= 1;
    let use_cold_guards = allow_cold_traps && !vs.save_heights && guard_funcs.len > 0 && roles.len <= 1;
    let has_multi_mem = m.memories.len > 1;
    let track_noop_g = !baseline && !vs.store_mode && !vs.save_heights && m.globals.len > 0 && body.insns_len > 0 && body.insns_len <= 8192;
    var any_glob_restore = false;
    if track_noop_g {
        sc.glob_save_g.resize(total_locs, -1);
        sc.glob_restored.resize(total_locs, false);
    }

    var cur_w: i64 = 4;

    for ip in body.insns_start..body_end {
        let op = insns[ip].opcode;
        if op >= 0x20 && op <= 0x22 {
            let idx = insns[ip].a as i64;
            if idx < total_locs {
                if sc.first_ip[idx] < 0 { sc.first_ip[idx] = ip; }
                sc.last_ip[idx] = ip;
                sc.weights[idx] += cur_w;
                // Favor integer recurrences over equally frequent temporaries.
                // Spilling a loop-carried result delays the next iteration.
                if op == 0x21 && current_loop >= 0 && sc.use_count[idx] > 0 &&
                    sc.use_ip[idx] >= sc.loop_start_by_id[current_loop] {
                    let prev = insns[ip-1].opcode;
                    if (prev >= 0x6A && prev <= 0x78) || (prev >= 0x7C && prev <= 0x8A) {
                        sc.weights[idx] += cur_w;
                    }
                }
                if op == 0x20 {
                    sc.use_count[idx] += 1;
                    sc.use_ip[idx] = ip;
                    if !sc.must_def[idx] { vs.local_needs_zero[idx] = true; }
                } else {
                    sc.def_count[idx] += 1;
                    sc.def_ip[idx] = ip;
                    sc.def_loop_depth[idx] = loop_depth;
                    if ip > body.insns_start && insns[ip - 1].opcode == 0x20
                        && (insns[ip - 1].a as i64) < total_locs && (insns[ip - 1].a as i64) != idx {
                        sc.def_copy_src[idx] = insns[ip - 1].a as i32;
                    } else {
                        sc.def_copy_src[idx] = -1;
                    }
                    if track_noop_g && op == 0x21 && idx >= nparams && sc.glob_save_g[idx] < 0
                        && ip > body.insns_start && insns[ip - 1].opcode == 0x23 {
                        sc.glob_save_g[idx] = insns[ip - 1].a as! i32;
                    }
                    vs.local_ro[idx] = false;
                    if !sc.must_def[idx] {
                        sc.must_def[idx] = true;
                        sc.def_log.push(idx as u32);
                    }
                }
            }
            continue;
        }
        if (op >= 0x41 && op <= 0x8C) || op == 0x0C || op == 0x0D || op == 0x00 || op == 0x01 || op == 0x0F
            || op == 0x1A || op == 0x1B || op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xC0 && op <= 0xC4) {
            // Pure constants, branches, comparisons, integer ALU, conversions: never clobber or touch mem/globals/R14/R15.
            continue;
        }
        if !has_multi_mem && !free_r13_r14 && op >= 0x28 && op <= 0x3E {
            // Single-memory load/store with normal R13/R14: never clobbers vol/XMM/R15.
            continue;
        }
        if op == 0x23 || op == 0x24 {
            uses_r14 = true;
            if free_r13_r14 || free_r14 { uses_r15 = true; }
            if track_noop_g && op == 0x24 && ip > body.insns_start && insns[ip - 1].opcode == 0x20 {
                let li = insns[ip - 1].a as i64;
                if li >= nparams && li < total_locs && sc.glob_save_g[li] == (insns[ip].a as! i32) {
                    sc.glob_restored[li] = true;
                    any_glob_restore = true;
                }
            }
            continue;
        }
        if op == 0x02 || op == 0x1F {
            sc.block_kind.push(0);
            sc.def_scope_marks.push(sc.def_log.len);
            if !baseline { sc.sw_loc_stk.push(-1); sc.sw_ip_stk.push(-1); }
            if op == 0x1F { has_try = true; has_any_call = true; if !baseline { sc.f_kind.push(3); sc.f_lid.push(ip); } }
            else {
                if !baseline {
                    sc.f_kind.push(0); sc.f_lid.push(-1);
                    if insns[ip].imm_kind == wdec::IMM_BLOCK && (insns[ip].u64_val as! i64) == -64 {
                        n_void_blocks += 1;
                    }
                }
            }
        } else if op == 0x04 {
            var is_cold_trap_if = false;
            let bt_if_ok = insns[ip].imm_kind == wdec::IMM_BLOCK;
            let bt_if = if bt_if_ok { insns[ip].u64_val as! i64 } else { 0 };
            if !baseline {
                if bt_if_ok && bt_if == -64 && ip >= body.insns_start + 3
                    && insns[ip - 3].opcode == 0x20 && insns[ip - 2].opcode == 0x41 && insns[ip - 1].opcode == 0x46 {
                    sc.sw_loc_stk.push(insns[ip - 3].a as! i32);
                    sc.sw_ip_stk.push(ip - 3);
                } else {
                    sc.sw_loc_stk.push(-1);
                    sc.sw_ip_stk.push(-1);
                }
            }
            if ip >= cold_trap_end && allow_cold_traps && !vs.save_heights && bt_if_ok && bt_if == -64 && ip + 2 < body_end {
                let n1op = insns[ip + 1].opcode;
                if n1op == 0x00 || n1op == 0x10 || n1op == 0x41 {
                    let tn_ct, tfi_ct, _, _ = vs_match_cold_trap(m, ip, body_end, true);
                    if tn_ct > 0 {
                        cold_trap_end = ip + tn_ct;
                        is_cold_trap_if = true;
                        if tfi_ct >= 0 { uses_r15 = true; }
                    }
                }
            }
            if loop_depth > 0 {
                sc.block_kind.push(2);
                if_in_loop += 1;
            } else {
                sc.block_kind.push(3);
                outer_if_depth += 1;
            }
            cur_w = vs_weight(sc.block_kind[..], loop_depth, outer_if_depth);
            sc.def_scope_marks.push(sc.def_log.len);
            if !baseline {
                var fk: u8 = 2;
                if use_cold_calls && bt_if_ok && (bt_if == -64 || bt_if == -5 || bt_if == -2) && ip + 2 < body_end {
                    let cc1 = insns[ip + 1].opcode;
                    if cc1 == 0x20 || cc1 == 0x41 || cc1 == 0x42 || cc1 == 0x10 {
                        let ck, _, _, _, _, _ = vs_match_cold_call(m, offsets, fast_lbls, ip, body_end);
                        if ck != 0 { fk = 4; }
                    }
                }
                if fk == 2 && is_cold_trap_if { fk = 5; }
                sc.f_kind.push(fk);
                sc.f_lid.push(-1);
            }
        } else if op == 0x03 {
            if ip > body.insns_start && insns[ip - 1].opcode == 0x02 {
                vs.block_loop_ips.push(ip - 1);
            }
            sc.block_kind.push(1);
            loop_depth += 1;
            cur_w = vs_weight(sc.block_kind[..], loop_depth, outer_if_depth);
            sc.loop_parent.push(current_loop);
            current_loop = nloops;
            sc.loop_start_by_id.push(ip);
            sc.loop_end_by_id.push(ip);
            if !baseline {
                sc.sw_loc_stk.push(-1);
                sc.sw_ip_stk.push(-1);
                sc.f_kind.push(1);
                sc.f_lid.push(nloops);
            }
            sc.def_scope_marks.push(sc.def_log.len);
            nloops += 1;
        } else if op == 0x05 {
            if !baseline && sc.sw_loc_stk.len > 0 { sc.sw_loc_stk[sc.sw_loc_stk.len - 1] = -1; }
            if sc.def_scope_marks.len > 0 {
                let mark = sc.def_scope_marks[sc.def_scope_marks.len - 1];
                while sc.def_log.len > mark {
                    sc.must_def[sc.def_log.pop()] = false;
                }
            }
        } else if op == 0x0B {
            if !baseline && sc.sw_loc_stk.len > 0 {
                let sl = sc.sw_loc_stk.pop();
                let ss = sc.sw_ip_stk.pop();
                if sl >= 0 && ip + 4 < body_end
                    && insns[ip + 1].opcode == 0x20 && (insns[ip + 1].a as! i32) == sl
                    && insns[ip + 2].opcode == 0x41 && insns[ip + 3].opcode == 0x46
                    && insns[ip + 4].opcode == 0x04 {
                    vs.sw_cand_ips.push(ss);
                }
            }
            if !baseline && sc.f_kind.len > 0 {
                sc.end_kinds.push(sc.f_kind.pop());
                sc.end_lids.push(sc.f_lid.pop());
            }
            if sc.block_kind.len > 0 {
                let k = sc.block_kind.pop();
                if k != 0 {
                    if k == 1 {
                        loop_depth -= 1;
                        if current_loop >= 0 {
                            sc.loop_end_by_id[current_loop] = ip;
                            current_loop = sc.loop_parent[current_loop];
                        }
                    } else if k == 2 { if_in_loop -= 1; }
                    else if k == 3 { outer_if_depth -= 1; }
                    cur_w = vs_weight(sc.block_kind[..], loop_depth, outer_if_depth);
                }
            }
            if sc.def_scope_marks.len > 0 {
                let mark = sc.def_scope_marks.pop();
                while sc.def_log.len > mark {
                    sc.must_def[sc.def_log.pop()] = false;
                }
            }
        } else {
            let in_cold_trap = ip < cold_trap_end && op == 0x10;
            let ik = insns[ip].imm_kind;
            let is_mem_op = ik == wdec::IMM_MEMARG || ik == wdec::IMM_MEMLANE;
            let is_extra_mem = is_mem_op && insns[ip].b != 0;
            if !in_cold_trap && (op == 0x10 || op == 0x11 || op == 0x12 || op == 0x13 || op == 0x14 || op == 0x15
                || op == 0x08 || op == 0x0A) {
                has_any_call = true;
            }
            if free_r13_r14 && is_mem_op {
                uses_r15 = true;
            }
            if op == 0x3F || op == 0x40 || op == 0x25 || op == 0x26
                || is_extra_mem
                || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFB00 && op <= 0xFBFF)
                || (op >= 0xFE00 && op <= 0xFEFF) {
                uses_r15 = true;
            }
            if !in_cold_trap && (op == 0x10 || op == 0x11 || op == 0x14 || op == 0x40 || op == 0x25 || op == 0x26
                || op >= 0x8D) && vs_clobbers(insns[ip], m.imported_funcs, callee_saved_calls, no_store, indirect_safe, isa) {
                clobber_count += 1;
                sc.gp_clobber_ips.push(ip);
            }
            if !baseline && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa) {
                let eff = if if_in_loop > 0 {
                    if loop_depth > if_in_loop { loop_depth - if_in_loop } else { 1 }
                } else { loop_depth };
                let sh: u32 = if eff > 4 { 12 } else { (eff * 3) as u32 };
                xmm_clobber_weight += (1 as i64) << sh;
            }
        }
    }
    vs.has_clobbers = clobber_count > 0;
    vs.body_start = body.insns_start;

    // Detect per-region no-op global save/restore ops (`global.get G; local.set L` ... `local.get L; global.set G`)
    // via a bit-parallel 3-state structured-CFG backward + forward lattice (up to 8 sc.xmm_cands simultaneously in
    // two u8 bitmasks: 0=(0,0) dead/unreach, 1=(1,0) noop-only, 2=(1,1) real/modified; max = bitwise OR).
    if track_noop_g && any_glob_restore && !has_try && uses_r14 {
        let last_b_ip = if body_end > body.insns_start && insns[body_end - 1].opcode == 0x0B {
            body_end - 2
        } else { body_end - 1 };
        var cand_loc: i64[>..] = [];
        var cand_glob: u32[>..] = [];
        for i in nparams..total_locs {
            if cand_loc.len >= 8 { break; }
            if !sc.glob_restored[i] || sc.def_count[i] < 1 || sc.use_count[i] < 1 || !vs_is_scalar_local(offsets, i as u32) { continue; }
            let fip = sc.first_ip[i];
            let lip = sc.last_ip[i];
            if fip < body.insns_start || lip <= fip || lip + 1 >= body_end { continue; }
            var found_g: i64 = -1;
            var cur_clean = false;
            var any_clean_pair = false;
            for p in fip..lip + 1 {
                let pop = insns[p].opcode;
                if pop == 0x21 && insns[p].a == (i as u32) && p > body.insns_start && insns[p - 1].opcode == 0x23 {
                    let g = insns[p - 1].a;
                    if found_g < 0 {
                        let gt, gok = wdec::mod_global_type(m, g);
                        if gok && gt.value.kind != wtype::ValKind.V128 { found_g = g as i64; }
                    }
                    if found_g >= 0 && g == (found_g as u32) { cur_clean = true; }
                    else { cur_clean = false; }
                } else if pop == 0x20 && insns[p].a == (i as u32) {
                    if cur_clean && found_g >= 0 && p + 1 < body_end
                        && insns[p + 1].opcode == 0x24 && insns[p + 1].a == (found_g as u32) {
                        any_clean_pair = true;
                        break;
                    }
                } else if cur_clean && (pop == 0x10 || pop == 0x11 || pop == 0x12 || pop == 0x13
                    || pop == 0x14 || pop == 0x15
                    || (pop == 0x24 && found_g >= 0 && insns[p].a == (found_g as u32)
                        && !(p > body.insns_start && insns[p - 1].opcode == 0x20 && insns[p - 1].a == (i as u32)))) {
                    cur_clean = false;
                }
            }
            if found_g >= 0 && any_clean_pair {
                cand_loc.push(i);
                cand_glob.push(found_g as u32);
            }
        }
        let nc = cand_loc.len;
        if nc > 0 {
            let blen = body.insns_len;
            let all_mask: u8 = if nc == 8 { 0xFF } else { ((1 as u32) << (nc as u32)) as! u8 - 1 };
            var loc_to_cand: i8[>..] = [];
            loc_to_cand.resize(total_locs, -1);
            for ci in 0..nc { loc_to_cand[cand_loc[ci]] = ci as! i8; }

            var def_ok: u8[>..] = []; def_ok.resize(blen, 0);
            var use_ok: u8[>..] = []; use_ok.resize(blen, 0);
            var loop_st1: u8[>..] = []; loop_st1.resize(nloops, 0);
            var loop_st2: u8[>..] = []; loop_st2.resize(nloops, 0);
            var b_ex1: u8[>..] = []; var b_ex2: u8[>..] = [];
            var b_el1: u8[>..] = []; var b_el2: u8[>..] = [];
            var b_he_s: bool[>..] = [];
            var b_k_s: u8[>..] = [];
            var b_lid_s: i64[>..] = [];

            // Pass 1 (bit-parallel): Backward 3-state across all nc sc.xmm_cands simultaneously.
            var ch_b_mask: u8 = all_mask;
            var it_b: i64 = 0;
            while ch_b_mask != 0 && it_b < 6 {
                ch_b_mask = 0;
                it_b += 1;
                var s1: u8 = 0;
                var s2: u8 = 0;
                var ec = sc.end_kinds.len;
                b_ex1.clear(); b_ex2.clear(); b_el1.clear(); b_el2.clear();
                b_he_s.clear(); b_k_s.clear(); b_lid_s.clear();
                var ip = last_b_ip;
                while ip >= body.insns_start {
                    let op = insns[ip].opcode;
                    if op >= 0x25 {
                        // Fast skip for all memory, constant, comparison, arithmetic, and SIMD ops.
                    } else if op == 0x20 {
                        let a_idx = insns[ip].a as i64;
                        if a_idx < total_locs {
                            let ci = loc_to_cand[a_idx] as i64;
                            if ci >= 0 {
                                let bit = (1 as u8) << (ci as u32);
                                let rel = ip - body.insns_start;
                                if ip + 1 < body_end && insns[ip + 1].opcode == 0x24 && insns[ip + 1].a == cand_glob[ci] {
                                    if (s2 & bit) == 0 { s1 |= bit; use_ok[rel] = 1; }
                                    else { use_ok[rel] = 0; }
                                } else {
                                    s1 |= bit; s2 |= bit;
                                    use_ok[rel] = 0;
                                }
                            }
                        }
                    } else if op == 0x21 {
                        let a_idx = insns[ip].a as i64;
                        if a_idx < total_locs {
                            let ci = loc_to_cand[a_idx] as i64;
                            if ci >= 0 {
                                let bit = (1 as u8) << (ci as u32);
                                let rel = ip - body.insns_start;
                                if ((s1 & ~s2) & bit) != 0 && ip > body.insns_start
                                    && insns[ip - 1].opcode == 0x23 && insns[ip - 1].a == cand_glob[ci] {
                                    def_ok[rel] = 1;
                                } else {
                                    def_ok[rel] = 0;
                                }
                                s1 &= ~bit; s2 &= ~bit;
                            }
                        }
                    } else if op == 0x22 {
                        let a_idx = insns[ip].a as i64;
                        if a_idx < total_locs {
                            let ci = loc_to_cand[a_idx] as i64;
                            if ci >= 0 {
                                let bit = (1 as u8) << (ci as u32);
                                def_ok[ip - body.insns_start] = 0;
                                s1 |= bit; s2 |= bit;
                            }
                        }
                    } else if op == 0x24 {
                        let ga = insns[ip].a;
                        let prev_get = ip > body.insns_start && insns[ip - 1].opcode == 0x20;
                        let prev_a = if prev_get { insns[ip - 1].a as i64 } else { -1 };
                        for ci in 0..nc {
                            if cand_glob[ci] == ga && prev_a != cand_loc[ci] {
                                let bit = (1 as u8) << (ci as u32);
                                s2 |= (s1 & bit);
                            }
                        }
                    } else if op == 0x0B {
                        if ec > 0 {
                            ec -= 1;
                            b_ex1.push(s1); b_ex2.push(s2);
                            b_el1.push(0); b_el2.push(0);
                            b_he_s.push(false);
                            b_k_s.push(sc.end_kinds[ec]);
                            b_lid_s.push(sc.end_lids[ec]);
                        }
                    } else if op == 0x05 {
                        if b_ex1.len > 0 {
                            let top = b_ex1.len - 1;
                            b_el1[top] = s1; b_el2[top] = s2;
                            s1 = b_ex1[top]; s2 = b_ex2[top];
                            b_he_s[top] = true;
                        }
                    } else if op == 0x04 {
                        if b_ex1.len > 0 {
                            let ex1 = b_ex1.pop(); let ex2 = b_ex2.pop();
                            let el1 = b_el1.pop(); let el2 = b_el2.pop();
                            let he = b_he_s.pop();
                            let _ = b_k_s.pop();
                            let _ = b_lid_s.pop();
                            if he { s1 |= el1; s2 |= el2; } else { s1 |= ex1; s2 |= ex2; }
                        }
                    } else if op == 0x02 {
                        if b_ex1.len > 0 {
                            let _ = b_ex1.pop(); let _ = b_ex2.pop();
                            let _ = b_el1.pop(); let _ = b_el2.pop();
                            let _ = b_he_s.pop(); let _ = b_k_s.pop(); let _ = b_lid_s.pop();
                        }
                    } else if op == 0x03 {
                        if b_ex1.len > 0 {
                            let _ = b_ex1.pop(); let _ = b_ex2.pop();
                            let _ = b_el1.pop(); let _ = b_el2.pop();
                            let _ = b_he_s.pop(); let _ = b_k_s.pop();
                            let lid = b_lid_s.pop();
                            if lid >= 0 {
                                let o1 = loop_st1[lid]; let o2 = loop_st2[lid];
                                let n1 = o1 | s1; let n2 = o2 | s2;
                                let diff = (n1 ^ o1) | (n2 ^ o2);
                                if diff != 0 {
                                    loop_st1[lid] = n1; loop_st2[lid] = n2;
                                    ch_b_mask |= diff;
                                }
                            }
                        }
                    } else if op == 0x0C {
                        let d = insns[ip].a as i64;
                        if d >= b_ex1.len { s1 = 0; s2 = 0; }
                        else {
                            let t = b_ex1.len - 1 - d;
                            if b_k_s[t] == 1 { let l = b_lid_s[t]; s1 = loop_st1[l]; s2 = loop_st2[l]; }
                            else { s1 = b_ex1[t]; s2 = b_ex2[t]; }
                        }
                    } else if op == 0x0D {
                        let d = insns[ip].a as i64;
                        if d < b_ex1.len {
                            let t = b_ex1.len - 1 - d;
                            if b_k_s[t] == 1 { let l = b_lid_s[t]; s1 |= loop_st1[l]; s2 |= loop_st2[l]; }
                            else { s1 |= b_ex1[t]; s2 |= b_ex2[t]; }
                        }
                    } else if op == 0x0E {
                        var m1: u8 = 0; var m2: u8 = 0;
                        let dd = insns[ip].b as i64;
                        if dd < b_ex1.len {
                            let t = b_ex1.len - 1 - dd;
                            if b_k_s[t] == 1 { let l = b_lid_s[t]; m1 |= loop_st1[l]; m2 |= loop_st2[l]; }
                            else { m1 |= b_ex1[t]; m2 |= b_ex2[t]; }
                        }
                        let npl = wdec::pool_len(insns[ip]);
                        let pstart = wdec::pool_start(insns[ip]);
                        for k in 0..npl {
                            let d = m.u32_pool[pstart + k] as i64;
                            if d < b_ex1.len {
                                let t = b_ex1.len - 1 - d;
                                if b_k_s[t] == 1 { let l = b_lid_s[t]; m1 |= loop_st1[l]; m2 |= loop_st2[l]; }
                                else { m1 |= b_ex1[t]; m2 |= b_ex2[t]; }
                            }
                        }
                        s1 = m1; s2 = m2;
                    } else if op == 0x00 || op == 0x0F || op == 0x12 || op == 0x13
                        || op == 0x15 || op == 0x08 || op == 0x0A {
                        s1 = 0; s2 = 0;
                    } else if op == 0x10 || op == 0x11 || op == 0x14 {
                        if !(op == 0x10 && ip + 1 < body_end && insns[ip + 1].opcode == 0x00) {
                            s2 |= s1;
                        }
                    }
                    // Handle br_on_null / br_on_cast opcodes (>= 0xD5) safely (rare)
                    if op == 0xD5 || op == 0xD6 || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                        let d = insns[ip].a as i64;
                        if d < b_ex1.len {
                            let t = b_ex1.len - 1 - d;
                            if b_k_s[t] == 1 { let l = b_lid_s[t]; s1 |= loop_st1[l]; s2 |= loop_st2[l]; }
                            else { s1 |= b_ex1[t]; s2 |= b_ex2[t]; }
                        }
                    }
                    ip -= 1;
                }
            }
            var active_mask: u8 = all_mask & ~ch_b_mask;
            var has_def_mask: u8 = 0;
            if active_mask != 0 {
                for rel in 0..blen {
                    if def_ok[rel] == 1 {
                        let ci = loc_to_cand[insns[body.insns_start + rel].a] as i64;
                        if ci >= 0 { has_def_mask |= (1 as u8) << (ci as u32); }
                    }
                }
                active_mask &= has_def_mask;
            }

            // Pass 2 (bit-parallel): Forward 3-state reachability across all active_mask sc.xmm_cands simultaneously.
            if active_mask != 0 {
                var u_clean: u8[>..] = []; u_clean.resize(blen, 0);
                var loop_f1: u8[>..] = []; loop_f1.resize(nloops, 0);
                var loop_f2: u8[>..] = []; loop_f2.resize(nloops, 0);
                var f_end1: u8[>..] = []; var f_end2: u8[>..] = [];
                var f_ent1: u8[>..] = []; var f_ent2: u8[>..] = [];
                var f_he_s: bool[>..] = [];
                var f_k_s: u8[>..] = [];
                var f_lid_s: i64[>..] = [];
                var ch_f_mask: u8 = active_mask;
                var mixed_mask: u8 = 0;
                var it_f: i64 = 0;
                while ch_f_mask != 0 && it_f < 6 {
                    ch_f_mask = 0;
                    mixed_mask = 0;
                    it_f += 1;
                    var f1: u8 = active_mask;
                    var f2: u8 = active_mask; // entry holds 0 (state 2), NOT a noop def
                    var lid_f: i64 = 0;
                    f_end1.clear(); f_end2.clear(); f_ent1.clear(); f_ent2.clear();
                    f_he_s.clear(); f_k_s.clear(); f_lid_s.clear();
                    for ip in body.insns_start..last_b_ip + 1 {
                        let op = insns[ip].opcode;
                        if op >= 0x23 {
                            if op == 0xD5 || op == 0xD6 || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                                let d = insns[ip].a as i64;
                                if d < f_end1.len {
                                    let t = f_end1.len - 1 - d;
                                    if f_k_s[t] == 1 {
                                        let tl = f_lid_s[t];
                                        let o1 = loop_f1[tl]; let o2 = loop_f2[tl];
                                        let n1 = o1 | f1; let n2 = o2 | f2;
                                        let diff = (n1 ^ o1) | (n2 ^ o2);
                                        if diff != 0 { loop_f1[tl] = n1; loop_f2[tl] = n2; ch_f_mask |= diff; }
                                    } else { f_end1[t] |= f1; f_end2[t] |= f2; }
                                }
                            }
                            continue;
                        }
                        if op == 0x21 {
                            let a_idx = insns[ip].a as i64;
                            if a_idx < total_locs {
                                let ci = loc_to_cand[a_idx] as i64;
                                if ci >= 0 {
                                    let bit = (1 as u8) << (ci as u32);
                                    if (f1 & bit) != 0 {
                                        if def_ok[ip - body.insns_start] == 1 { f2 &= ~bit; }
                                        else { f2 |= bit; }
                                    }
                                }
                            }
                        } else if op == 0x22 {
                            let a_idx = insns[ip].a as i64;
                            if a_idx < total_locs {
                                let ci = loc_to_cand[a_idx] as i64;
                                if ci >= 0 {
                                    let bit = (1 as u8) << (ci as u32);
                                    if (f1 & bit) != 0 { f2 |= bit; }
                                }
                            }
                        } else if op == 0x20 {
                            let rel = ip - body.insns_start;
                            if use_ok[rel] == 1 {
                                let a_idx = insns[ip].a as i64;
                                if a_idx < total_locs {
                                    let ci = loc_to_cand[a_idx] as i64;
                                    if ci >= 0 {
                                        let bit = (1 as u8) << (ci as u32);
                                        if (active_mask & bit) != 0 {
                                            if (f2 & bit) != 0 { u_clean[rel] = 0; mixed_mask |= bit; }
                                            else if (f1 & bit) != 0 { u_clean[rel] = 1; }
                                        }
                                    }
                                }
                            }
                        } else if op == 0x02 || op == 0x04 {
                            f_end1.push(0); f_end2.push(0);
                            f_ent1.push(f1); f_ent2.push(f2);
                            f_he_s.push(false);
                            f_k_s.push(if op == 0x04 { 2 } else { 0 });
                            f_lid_s.push(-1);
                        } else if op == 0x03 {
                            let cur_lid = lid_f;
                            lid_f += 1;
                            let o1 = loop_f1[cur_lid]; let o2 = loop_f2[cur_lid];
                            let n1 = o1 | f1; let n2 = o2 | f2;
                            let diff = (n1 ^ o1) | (n2 ^ o2);
                            if diff != 0 { loop_f1[cur_lid] = n1; loop_f2[cur_lid] = n2; ch_f_mask |= diff; }
                            f1 = n1; f2 = n2;
                            f_end1.push(0); f_end2.push(0);
                            f_ent1.push(f1); f_ent2.push(f2);
                            f_he_s.push(false);
                            f_k_s.push(1);
                            f_lid_s.push(cur_lid);
                        } else if op == 0x05 {
                            if f_end1.len > 0 {
                                let top = f_end1.len - 1;
                                f_end1[top] |= f1; f_end2[top] |= f2;
                                f1 = f_ent1[top]; f2 = f_ent2[top];
                                f_he_s[top] = true;
                            }
                        } else if op == 0x0B {
                            if f_end1.len > 0 {
                                var es1 = f_end1.pop(); var es2 = f_end2.pop();
                                let ens1 = f_ent1.pop(); let ens2 = f_ent2.pop();
                                let he = f_he_s.pop();
                                let fk = f_k_s.pop();
                                let _ = f_lid_s.pop();
                                if fk == 2 && !he { es1 |= ens1; es2 |= ens2; }
                                if fk != 1 { f1 |= es1; f2 |= es2; }
                            }
                        } else if op == 0x0C || op == 0x0D {
                            let d = insns[ip].a as i64;
                            if d < f_end1.len {
                                let t = f_end1.len - 1 - d;
                                if f_k_s[t] == 1 {
                                    let tl = f_lid_s[t];
                                    let o1 = loop_f1[tl]; let o2 = loop_f2[tl];
                                    let n1 = o1 | f1; let n2 = o2 | f2;
                                    let diff = (n1 ^ o1) | (n2 ^ o2);
                                    if diff != 0 { loop_f1[tl] = n1; loop_f2[tl] = n2; ch_f_mask |= diff; }
                                } else { f_end1[t] |= f1; f_end2[t] |= f2; }
                            }
                            if op == 0x0C { f1 = 0; f2 = 0; }
                        } else if op == 0x0E {
                            let dd = insns[ip].b as i64;
                            if dd < f_end1.len {
                                let t = f_end1.len - 1 - dd;
                                if f_k_s[t] == 1 {
                                    let tl = f_lid_s[t];
                                    let o1 = loop_f1[tl]; let o2 = loop_f2[tl];
                                    let n1 = o1 | f1; let n2 = o2 | f2;
                                    let diff = (n1 ^ o1) | (n2 ^ o2);
                                    if diff != 0 { loop_f1[tl] = n1; loop_f2[tl] = n2; ch_f_mask |= diff; }
                                } else { f_end1[t] |= f1; f_end2[t] |= f2; }
                            }
                            let npl = wdec::pool_len(insns[ip]);
                            let pstart = wdec::pool_start(insns[ip]);
                            for k in 0..npl {
                                let d = m.u32_pool[pstart + k] as i64;
                                if d < f_end1.len {
                                    let t = f_end1.len - 1 - d;
                                    if f_k_s[t] == 1 {
                                        let tl = f_lid_s[t];
                                        let o1 = loop_f1[tl]; let o2 = loop_f2[tl];
                                        let n1 = o1 | f1; let n2 = o2 | f2;
                                        let diff = (n1 ^ o1) | (n2 ^ o2);
                                        if diff != 0 { loop_f1[tl] = n1; loop_f2[tl] = n2; ch_f_mask |= diff; }
                                    } else { f_end1[t] |= f1; f_end2[t] |= f2; }
                                }
                            }
                            f1 = 0; f2 = 0;
                        } else if op == 0x00 || op == 0x0F || op == 0x12 || op == 0x13
                            || op == 0x15 || op == 0x08 || op == 0x0A {
                            f1 = 0; f2 = 0;
                        }
                    }
                }
                let final_ok: u8 = active_mask & ~ch_f_mask & ~mixed_mask;
                if final_ok != 0 {
                    if vs.insn_liveness.len == 0 { vs.insn_liveness.resize(blen, 0); }
                    for rel in 0..blen {
                        if def_ok[rel] == 1 {
                            let ci = loc_to_cand[insns[body.insns_start + rel].a] as i64;
                            if ci >= 0 && (final_ok & ((1 as u8) << (ci as u32))) != 0 {
                                vs.insn_liveness[rel - 1] |= IL_NOOP_GLOBAL;
                                vs.insn_liveness[rel] |= IL_NOOP_GLOBAL;
                            }
                        }
                        if u_clean[rel] == 1 {
                            let ci = loc_to_cand[insns[body.insns_start + rel].a] as i64;
                            if ci >= 0 && (final_ok & ((1 as u8) << (ci as u32))) != 0 {
                                vs.insn_liveness[rel] |= IL_NOOP_GLOBAL;
                            }
                        }
                    }
                    // Recompute sc.weights & live ranges for ALL eliminated sc.xmm_cands in ONE pass!
                    for ci in 0..nc {
                        if (final_ok & ((1 as u8) << (ci as u32))) != 0 {
                            let loc_i = cand_loc[ci];
                            sc.weights[loc_i] = 0;
                            sc.first_ip[loc_i] = -1;
                            sc.last_ip[loc_i] = -1;
                            sc.def_count[loc_i] = 0;
                            sc.use_count[loc_i] = 0;
                            sc.def_ip[loc_i] = -1;
                            sc.use_ip[loc_i] = -1;
                        }
                    }
                    var ld_r: i64 = 0;
                    var iil_r: i64 = 0;
                    var oid_r: i64 = 0;
                    var bk_r: u8[>..] = [];
                    for ip in body.insns_start..body_end {
                        let op = insns[ip].opcode;
                        if op >= 0x23 { continue; }
                        if op == 0x02 || op == 0x1F { bk_r.push(0); }
                        else if op == 0x04 {
                            if ld_r > 0 { bk_r.push(2); iil_r += 1; } else { bk_r.push(3); oid_r += 1; }
                        } else if op == 0x03 { bk_r.push(1); ld_r += 1; }
                        else if op == 0x0B {
                            if bk_r.len > 0 {
                                let k = bk_r.pop();
                                if k == 1 { ld_r -= 1; } else if k == 2 { iil_r -= 1; } else if k == 3 { oid_r -= 1; }
                            }
                        } else if op >= 0x20 && op <= 0x22 {
                            let loc_i = insns[ip].a as i64;
                            if loc_i < total_locs {
                                let ci = loc_to_cand[loc_i] as i64;
                                if ci >= 0 && (final_ok & ((1 as u8) << (ci as u32))) != 0 {
                                    if (vs.insn_liveness[ip - body.insns_start] & IL_NOOP_GLOBAL) != 0 { continue; }
                                    if sc.first_ip[loc_i] < 0 { sc.first_ip[loc_i] = ip; }
                                    sc.last_ip[loc_i] = ip;
                                    let base_w: i64 = if oid_r == 0 { 4 } else if oid_r == 1 { 2 } else { 1 };
                                    let eff = if iil_r > 0 { if ld_r > iil_r { ld_r - iil_r } else { 1 } } else { ld_r };
                                    let w_add: i64 = if eff == 0 { base_w }
                                        else if oid_r >= 3 { (1 as i64) << (if eff > 4 { 4 } else { eff as u32 }) }
                                        else if oid_r == 2 { (1 as i64) << (if eff > 4 { 8 } else { (eff * 2) as u32 }) }
                                        else { base_w << (if eff > 4 { 12 } else { (eff * 3) as u32 }) };
                                    sc.weights[loc_i] += w_add;
                                    if op == 0x20 { sc.use_count[loc_i] += 1; sc.use_ip[loc_i] = ip; }
                                    else { sc.def_count[loc_i] += 1; sc.def_ip[loc_i] = ip; }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Promote void-block result locals (`block { ... local.set L; [noop_global]; br block ... } end; local.get L`)
    // via a single O(N) block-stack pass instead of scanning 256 instructions ahead at every 0x02.
    if n_void_blocks > 0 && !baseline && !vs.store_mode && !vs.save_heights && !has_try && body.insns_len > 0 && body.insns_len <= 8192 {
        for p in body.insns_start..body_end {
            let op = insns[p].opcode;
            if op > 0x0E && op != 0x1F && op < 0xD5 { continue; }
            if op >= 0xD5 && op != 0xD5 && op != 0xD6 && op != 0xFB18 && op != 0xFB19 && op != 0xFB25 && op != 0xFB26 { continue; }
            if op == 0x02 {
                let is_void = insns[p].imm_kind == wdec::IMM_BLOCK && (insns[p].u64_val as! i64) == -64;
                sc.vp_start.push(if is_void { p } else { -1 });
                sc.vp_ok.push(is_void);
            } else if op == 0x03 || op == 0x04 {
                sc.vp_start.push(-1);
                sc.vp_ok.push(false);
            } else if op == 0x1F || op == 0x0E {
                for si in 0..sc.vp_ok.len { sc.vp_ok[si] = false; }
                if op == 0x1F {
                    sc.vp_start.push(-1);
                    sc.vp_ok.push(false);
                }
            } else if op == 0x0D || op == 0xD5 || op == 0xD6
                || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                let d = insns[p].a as i64;
                if d < sc.vp_ok.len { sc.vp_ok[sc.vp_ok.len - 1 - d] = false; }
            } else if op == 0x0B {
                if sc.vp_start.len == 0 { continue; }
                let b_ip = sc.vp_start.pop();
                let ok_b = sc.vp_ok.pop();
                if !ok_b || b_ip < 0 || p >= b_ip + 256 || p + 1 >= body_end { continue; }
                let e_ip = p;
                if insns[e_ip + 1].opcode != 0x20 { continue; }
                let rl = insns[e_ip + 1].a as i64;
                if rl < nparams || rl >= total_locs || sc.use_count[rl] != 1 || sc.use_ip[rl] != e_ip + 1
                    || sc.def_count[rl] < 1
                    || !vs_is_scalar_local(offsets, rl as u32) || sc.is_float_loc[rl] { continue; }
                sc.br_defs.clear();
                var ok_res = true;
                var depth: i64 = 0;
                for q0 in (b_ip + 1)..e_ip {
                    let qop = insns[q0].opcode;
                    if qop == 0x02 || qop == 0x03 || qop == 0x04 { depth += 1; }
                    else if qop == 0x0B { depth -= 1; }
                    else if qop == 0x0C && (insns[q0].a as i64) == depth {
                        var q = q0 - 1;
                        while q >= b_ip + 2 && insns[q].opcode == 0x24 && insns[q - 1].opcode == 0x20
                            && (vs_insn_live(vs, q - 1) & IL_NOOP_GLOBAL) != 0 {
                            q -= 2;
                        }
                        if q > b_ip && insns[q].opcode == 0x21 && insns[q].a == (rl as u32) {
                            sc.br_defs.push(q);
                        } else { ok_res = false; break; }
                    }
                }
                if !ok_res { continue; }
                let prev_end_op = if e_ip > b_ip + 1 { insns[e_ip - 1].opcode } else { 0x01 };
                let dead_fall = prev_end_op == 0x00 || prev_end_op == 0x0C || prev_end_op == 0x0E
                    || prev_end_op == 0x0F || prev_end_op == 0x12 || prev_end_op == 0x13 || prev_end_op == 0x15;
                if !dead_fall {
                    var q = e_ip - 1;
                    while q >= b_ip + 2 && insns[q].opcode == 0x24 && insns[q - 1].opcode == 0x20
                        && (vs_insn_live(vs, q - 1) & IL_NOOP_GLOBAL) != 0 {
                        q -= 2;
                    }
                    if q > b_ip && insns[q].opcode == 0x21 && insns[q].a == (rl as u32) {
                        sc.br_defs.push(q);
                    } else { ok_res = false; }
                }
                if !ok_res || sc.br_defs.len != sc.def_count[rl] { continue; }
                if vs_is_trivial_void_block(m, b_ip, body_end) >= 0 {
                    sc.weights[rl] = 0;
                    continue;
                }
                if vs.insn_liveness.len == 0 { vs.insn_liveness.resize(body.insns_len, 0); }
                vs.insn_liveness[b_ip - body.insns_start] |= IL_BLOCK_RES;
                for dp in sc.br_defs { vs.insn_liveness[dp - body.insns_start] |= IL_BLOCK_RES; }
                vs.insn_liveness[(e_ip + 1) - body.insns_start] |= IL_BLOCK_RES;
                vs.local_needs_zero[rl] = false;
                sc.weights[rl] = 0;
                sc.first_ip[rl] = -1;
                sc.last_ip[rl] = -1;
                sc.def_count[rl] = 0;
                sc.use_count[rl] = 0;
                sc.def_ip[rl] = -1;
                sc.use_ip[rl] = -1;
            }
        }
    }

    for i in 0..total_locs {
        vs.local_used[i] = sc.last_ip[i] >= 0;
    }
    for i in 0..nparams {
        vs.param_used[i] = sc.last_ip[i] >= 0;
    }

    var spare_idx: i64 = -1;
    // Identify single-use temporaries that can be forwarded directly on the virtual stack.
    for i in nparams..total_locs {
        vs.local_ro[i] = false;
        if sc.last_ip[i] < 0 && spare_idx < 0 { spare_idx = i; }
        if sc.def_count[i] == 1 && sc.use_count[i] == 1 && sc.def_ip[i] >= 0 && insns[sc.def_ip[i]].opcode == 0x21 {
            let dip = sc.def_ip[i];
            let uip = sc.use_ip[i];
            if uip == dip + 1 {
                vs.local_forward[i] = true;
            } else if uip == dip + 2 {
                let ins1 = insns[dip + 1];
                let op1 = ins1.opcode;
                if (op1 == 0x20 && ins1.a != (i as u32)) || (op1 >= 0x41 && op1 <= 0x44) {
                    vs.local_forward[i] = true;
                }
            }
        } else if sc.def_count[i] == 1 && sc.use_count[i] == 2 && sc.def_ip[i] >= 0 && insns[sc.def_ip[i]].opcode == 0x21 {
            vs.local_two_use[i] = true;
        }
    }

    if !baseline {
        sc.gp_vol_crosses.resize(total_locs, false);
        sc.gp_r10_crosses.resize(total_locs, false);
    }
    if has_try {
        vs.save_heights = true;
    }
    // Unified structured-CFG backward liveness over all non-forward locals (including try_table catches!):
    //   1. Exact entry_live -> eliminates spurious prologue zero-stores (`local_needs_zero`)
    //   2. Exact `sc.v_crosses` + `v_bb_only` -> for all v128 locals
    //   3. Exact `sc.gp_vol_crosses` + `sc.gp_r10_crosses` -> exact volatile GP pinning across calls/bulk ops
    //   4. Per-instruction `insn_liveness` (`IL_DEAD_DEF`, `IL_BB_ONLY`, `IL_LAST_USE`) ->
    //      eliminates dead & BB-only scalar/v128 stores to [RBP] via write-back caching!
    if !baseline {
        let need_gp_vol = !vs.store_mode && roles.len <= 1 && (vol_r10_rsi || vol_rsi || allow_vol_rdi_r11);
        sc.v_crosses.resize(total_locs, false);
        sc.u_slot.resize(total_locs, -1);
        for i in 0..total_locs {
            if sc.last_ip[i] >= 0 && !vs.local_forward[i] {
                sc.u_list.push(i as u32);
            }
        }
        if sc.u_list.len > BLOCK_LOCALS_ABOVE {
            vs_live_blocks(vs, sc, m, body, total_locs, nparams, offsets, need_gp_vol, has_multi_mem, isa);
        }
        // Cap the tracked locals of giant functions; omitted cold locals keep
        // conservative defaults (needs_zero unchanged, crosses=true, insn_liveness=0).
        let has_xmm_clob = xmm_clobber_weight > 0;
        if sc.u_list.len > FLOW_LOCALS {
            vs_sort_sc_cands(sc, 0);
            for k in FLOW_LOCALS..sc.u_list.len {
                let ci = sc.u_list[k] as i64;
                if has_xmm_clob { sc.v_crosses[ci] = true; }
                if need_gp_vol {
                    sc.gp_vol_crosses[ci] = true;
                    sc.gp_r10_crosses[ci] = true;
                }
            }
            sc.u_list.resize(FLOW_LOCALS, 0);
        }
        for k in 0..sc.u_list.len {
            sc.u_slot[sc.u_list[k]] = k as! i32;
        }
        let nu = sc.u_list.len;
        if nu > 0 && nu <= 64 {
            // Fast scalar-u64 liveness path with per-outermost-loop local fixpoint convergence
            // (every non-loop instruction is visited once; each outermost loop iterates locally).
            sc.loop_live_u.resize(nloops, 0);
            var v_crosses_u: u64 = 0;
            var gp_vol_u: u64 = 0;
            var gp_r10_u: u64 = 0;
            var v_cf_live_u: u64 = 0;
            var live_u: u64 = 0;
            var cf_live_u: u64 = 0;
            let has_pre_flags = vs.insn_liveness.len > 0;
            vs.insn_liveness.resize(body.insns_len, 0);
            let bstart = body.insns_start;
            let last_body_ip = if body_end > bstart && insns[body_end - 1].opcode == 0x0B {
                body_end - 2
            } else { body_end - 1 };
            var any_unconverged = false;
            var ec = sc.end_kinds.len;
            var bd: i64 = 0;
            var tc_depth: i64 = 0;
            var active_loops: i64 = 0;
            var ol_ip: i64 = -1;
            var ol_ec: i64 = 0;
            var ol_bd: i64 = 0;
            var ol_tc: i64 = 0;
            var ol_iter: i64 = 0;
            var ol_changed = false;
            var ol_live: u64 = 0;
            var ol_cf_live: u64 = 0;
            var ol_vcross: u64 = 0;
            var ol_gvol: u64 = 0;
            var ol_gr10: u64 = 0;
            var ol_vcfl: u64 = 0;
            var ip = last_body_ip;
            while ip >= bstart {
                let op = insns[ip].opcode;
                if op == 0x20 {
                    let rel = ip - bstart;
                    if !has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0 {
                        let idx = insns[ip].a as i64;
                        if idx < total_locs {
                            let s = sc.u_slot[idx] as i64;
                            if s >= 0 {
                                let bit = (1 as u64) << (s as u32);
                                vs.insn_liveness[rel] = if (live_u & bit) == 0 { IL_LAST_USE } else { 0 };
                                live_u |= bit;
                            }
                        }
                    }
                    ip -= 1; continue;
                }
                if op == 0x21 || op == 0x22 {
                    let rel = ip - bstart;
                    if !has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0 {
                        let idx = insns[ip].a as i64;
                        if idx < total_locs {
                            let s = sc.u_slot[idx] as i64;
                            if s >= 0 {
                                let bit = (1 as u64) << (s as u32);
                                if (live_u & bit) == 0 {
                                    vs.insn_liveness[rel] = IL_DEAD_DEF | IL_BB_ONLY;
                                } else if (cf_live_u & bit) == 0 {
                                    vs.insn_liveness[rel] = IL_BB_ONLY;
                                } else {
                                    vs.insn_liveness[rel] = 0;
                                }
                                live_u &= ~bit;
                                cf_live_u &= ~bit;
                            }
                        }
                    }
                    ip -= 1; continue;
                }
                if (op >= 0x41 && op <= 0x8C) || (!has_multi_mem && op >= 0x28 && op <= 0x3E)
                    || op == 0x23 || op == 0x24 || op == 0x01 || op == 0x1A || op == 0x1B
                    || op == 0xA7 || (op >= 0xC0 && op <= 0xC4) {
                    ip -= 1; continue;
                }
                if op == 0x0B {
                    let ek_peek: u8 = if ec > 0 { sc.end_kinds[ec - 1] } else { 0 };
                    if ek_peek == 1 && active_loops == 0 && ol_ip != ip {
                        ol_ip = ip;
                        ol_ec = ec;
                        ol_bd = bd;
                        ol_tc = tc_depth;
                        ol_iter = 0;
                        ol_changed = false;
                        ol_live = live_u;
                        ol_cf_live = cf_live_u;
                        ol_vcross = v_crosses_u;
                        ol_gvol = gp_vol_u;
                        ol_gr10 = gp_r10_u;
                        ol_vcfl = v_cf_live_u;
                    }
                    if ek_peek != 4 && ek_peek != 5 {
                        v_cf_live_u |= live_u;
                        cf_live_u = live_u;
                    }
                    if ec > 0 {
                        ec -= 1;
                        let ek = ek_peek;
                        let elid = sc.end_lids[ec];
                        if bd >= sc.b_exit_u.len {
                            sc.b_exit_u.push(live_u);
                            sc.b_cf_exit_u.push(cf_live_u);
                            sc.b_else_u.push(0);
                        } else {
                            sc.b_exit_u[bd] = live_u;
                            sc.b_cf_exit_u[bd] = cf_live_u;
                            sc.b_else_u[bd] = 0;
                        }
                        if ek == 3 && elid >= 0 {
                            var tv: u64 = if tc_depth > 0 { sc.tc_u[tc_depth - 1] } else { 0 };
                            let tins = insns[elid];
                            for ci in wdec::pool_start(tins)..wdec::pool_start(tins) + wdec::pool_len(tins) {
                                let d = m.catches[ci].label as i64;
                                if d < bd {
                                    let t = bd - 1 - d;
                                    tv |= if sc.b_kind[t] == 1 { sc.loop_live_u[sc.b_lid[t]] } else { sc.b_exit_u[t] };
                                }
                            }
                            if tc_depth >= sc.tc_u.len { sc.tc_u.push(tv); } else { sc.tc_u[tc_depth] = tv; }
                            tc_depth += 1;
                        }
                        sc.b_has_else.push(false);
                        sc.b_kind.push(ek);
                        sc.b_lid.push(elid);
                        bd += 1;
                        if ek == 1 { active_loops += 1; }
                    }
                    ip -= 1; continue;
                }
                if op == 0x05 {
                    if bd > 0 {
                        let top = bd - 1;
                        let in_cold_call = sc.b_kind[top] == 4;
                        sc.b_else_u[top] = live_u;
                        live_u = sc.b_exit_u[top];
                        if !in_cold_call {
                            v_cf_live_u |= sc.b_else_u[top] | live_u;
                            cf_live_u = live_u;
                        }
                        sc.b_has_else[top] = true;
                    }
                    ip -= 1; continue;
                }
                if op == 0x04 {
                    if bd > 0 {
                        bd -= 1;
                        let he = sc.b_has_else.pop();
                        let bk = sc.b_kind.pop();
                        let _ = sc.b_lid.pop();
                        if bk == 4 {
                            live_u |= if he { sc.b_else_u[bd] } else { sc.b_exit_u[bd] };
                            cf_live_u = sc.b_cf_exit_u[bd];
                        } else if he {
                            live_u |= sc.b_else_u[bd];
                            cf_live_u = live_u;
                            v_cf_live_u |= live_u;
                        } else if bk == 5 && live_u == 0 {
                            live_u |= sc.b_exit_u[bd];
                            cf_live_u |= sc.b_cf_exit_u[bd];
                        } else {
                            live_u |= sc.b_exit_u[bd];
                            cf_live_u = live_u;
                            v_cf_live_u |= live_u;
                        }
                    }
                    ip -= 1; continue;
                }
                if op == 0x02 || op == 0x1F {
                    if bd > 0 {
                        bd -= 1;
                        let _ = sc.b_has_else.pop();
                        let _ = sc.b_kind.pop();
                        let _ = sc.b_lid.pop();
                    }
                    if op == 0x02 {
                        if vs.save_heights {
                            cf_live_u = live_u;
                            v_cf_live_u |= live_u;
                        }
                        ip -= 1; continue;
                    }
                    if tc_depth > 0 { tc_depth -= 1; }
                    cf_live_u = live_u;
                    v_cf_live_u |= live_u;
                } else if op == 0x03 {
                    cf_live_u = live_u;
                    v_cf_live_u |= live_u;
                    if bd > 0 {
                        bd -= 1;
                        let _ = sc.b_has_else.pop();
                        let _ = sc.b_kind.pop();
                        let lid = sc.b_lid.pop();
                        if lid >= 0 {
                            let nl = sc.loop_live_u[lid] | live_u;
                            if nl != sc.loop_live_u[lid] {
                                sc.loop_live_u[lid] = nl;
                                ol_changed = true;
                            }
                        }
                    }
                    if active_loops > 0 { active_loops -= 1; }
                    if active_loops == 0 && ol_ip >= 0 {
                        if ol_changed {
                            ol_iter += 1;
                            if ol_iter < 8 {
                                ol_changed = false;
                                ip = ol_ip;
                                ec = ol_ec;
                                bd = ol_bd;
                                tc_depth = ol_tc;
                                sc.b_has_else.resize(bd, false);
                                sc.b_kind.resize(bd, 0);
                                sc.b_lid.resize(bd, 0);
                                live_u = ol_live;
                                cf_live_u = ol_cf_live;
                                v_crosses_u = ol_vcross;
                                gp_vol_u = ol_gvol;
                                gp_r10_u = ol_gr10;
                                v_cf_live_u = ol_vcfl;
                                continue;
                            }
                            any_unconverged = true;
                            break;
                        }
                        ol_ip = -1;
                    }
                    ip -= 1; continue;
                } else if op == 0x0C {
                    let d = insns[ip].a as i64;
                    if d >= bd {
                        live_u = 0;
                    } else {
                        let t = bd - 1 - d;
                        live_u = if sc.b_kind[t] == 1 { sc.loop_live_u[sc.b_lid[t]] } else { sc.b_exit_u[t] };
                    }
                    cf_live_u = live_u;
                    v_cf_live_u |= live_u;
                    ip -= 1; continue;
                } else if op == 0x0D || op == 0xD5 || op == 0xD6
                    || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                    let d = insns[ip].a as i64;
                    if d < bd {
                        let t = bd - 1 - d;
                        live_u |= if sc.b_kind[t] == 1 { sc.loop_live_u[sc.b_lid[t]] } else { sc.b_exit_u[t] };
                    }
                    cf_live_u = live_u;
                    v_cf_live_u |= live_u;
                    if op == 0x0D { ip -= 1; continue; }
                } else if op == 0x0E {
                    var tu: u64 = 0;
                    let dd = insns[ip].b as i64;
                    if dd < bd {
                        let t = bd - 1 - dd;
                        tu |= if sc.b_kind[t] == 1 { sc.loop_live_u[sc.b_lid[t]] } else { sc.b_exit_u[t] };
                    }
                    let npl = wdec::pool_len(insns[ip]);
                    let pstart = wdec::pool_start(insns[ip]);
                    for k in 0..npl {
                        let d = m.u32_pool[pstart + k] as i64;
                        if d < bd {
                            let t = bd - 1 - d;
                            tu |= if sc.b_kind[t] == 1 { sc.loop_live_u[sc.b_lid[t]] } else { sc.b_exit_u[t] };
                        }
                    }
                    live_u = tu;
                    cf_live_u = tu;
                    v_cf_live_u |= tu;
                } else if op == 0x00 || op == 0x0F || op == 0x12 || op == 0x13 || op == 0x15 {
                    live_u = 0;
                    cf_live_u = 0;
                    ip -= 1; continue;
                } else if op == 0x08 || op == 0x0A {
                    if tc_depth > 0 {
                        live_u = sc.tc_u[tc_depth - 1];
                        cf_live_u = live_u;
                        v_cf_live_u |= live_u;
                    } else {
                        live_u = 0;
                        cf_live_u = 0;
                        ip -= 1; continue;
                    }
                } else if op == 0x10 || op == 0x11 || op == 0x14
                    || (has_xmm_clob && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa)) {
                    if tc_depth > 0 && (op == 0x10 || op == 0x11 || op == 0x14) {
                        live_u |= sc.tc_u[tc_depth - 1];
                    }
                    let xc = has_xmm_clob && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa);
                    let is_cold_call_op = op == 0x10 && bd > 0 && sc.b_kind[bd - 1] == 4;
                    let is_cold_guard_op = op == 0x10 && use_cold_guards
                        && (insns[ip].a as i64) < guard_funcs.len && guard_funcs[insns[ip].a].global_idx >= 0;
                    let transparent = is_cold_call_op || is_cold_guard_op;
                    if !transparent { cf_live_u = live_u; }
                    if xc {
                        v_crosses_u |= live_u;
                        if !transparent { v_cf_live_u |= live_u; }
                    }
                }
                if need_gp_vol && live_u != 0 && vs_op_may_clobber_vol(op, has_multi_mem) && vs_clobbers_vol(insns[ip], isa) {
                    gp_vol_u |= live_u;
                    if vs_clobbers_r10_rsi(insns[ip], isa) { gp_r10_u |= live_u; }
                }
                ip -= 1;
            }
            if !any_unconverged {
                for k in 0..nu {
                    let i = sc.u_list[k] as i64;
                    let bit = (1 as u64) << (k as u32);
                    if i < nparams && (cf_live_u & bit) == 0 {
                        vs.param_bb_only[i] = true;
                    }
                    if i >= nparams && vs.local_needs_zero[i] && (live_u & bit) == 0 {
                        vs.local_needs_zero[i] = false;
                    }
                    if (v_crosses_u & bit) != 0 { sc.v_crosses[i] = true; }
                    if vs_is_v128_local(offsets, i as u32) {
                        if (v_cf_live_u & bit) == 0 { vs.v_bb_only[i] = true; }
                    } else if need_gp_vol && vs_is_scalar_local(offsets, i as u32) {
                        if (gp_vol_u & bit) != 0 { sc.gp_vol_crosses[i] = true; }
                        if (gp_r10_u & bit) != 0 { sc.gp_r10_crosses[i] = true; }
                    }
                }
            } else {
                for kl in 0..vs.insn_liveness.len { vs.insn_liveness[kl] &= (IL_NOOP_GLOBAL | IL_BLOCK_RES); }
                for k in 0..nu {
                    let i = sc.u_list[k] as i64;
                    if has_xmm_clob { sc.v_crosses[i] = true; }
                    if need_gp_vol {
                        sc.gp_vol_crosses[i] = true;
                        sc.gp_r10_crosses[i] = true;
                    }
                }
            }
        } else if nu > 64 && nu <= 128 {
            vs_live_128(vs, sc, m, body, total_locs, nparams, offsets, nloops, guard_funcs,
                has_xmm_clob, need_gp_vol, use_cold_guards, has_multi_mem, isa);
        } else if nu > 128 {
            let nw = (nu + 63) >> 6;
            var loop_live_in: u64[>..] = [];
            loop_live_in.resize(nloops * nw, 0);
            var v_crosses_w: u64[>..] = []; v_crosses_w.resize(nw, 0);
            var gp_vol_crosses_w: u64[>..] = []; gp_vol_crosses_w.resize(nw, 0);
            var gp_r10_crosses_w: u64[>..] = []; gp_r10_crosses_w.resize(nw, 0);
            var v_cf_live_w: u64[>..] = []; v_cf_live_w.resize(nw, 0);
            var live_w: u64[>..] = []; live_w.resize(nw, 0);
            var cf_live_w: u64[>..] = []; cf_live_w.resize(nw, 0);
            var tmp_w: u64[>..] = []; tmp_w.resize(nw, 0);
            var ol_live_w: u64[>..] = []; ol_live_w.resize(nw, 0);
            var ol_cf_live_w: u64[>..] = []; ol_cf_live_w.resize(nw, 0);
            var ol_vcross_w: u64[>..] = []; ol_vcross_w.resize(nw, 0);
            var ol_gvol_w: u64[>..] = []; ol_gvol_w.resize(nw, 0);
            var ol_gr10_w: u64[>..] = []; ol_gr10_w.resize(nw, 0);
            var ol_vcfl_w: u64[>..] = []; ol_vcfl_w.resize(nw, 0);
            var tc_w: u64[>..] = [];
            var b_exit: u64[>..] = [];
            var b_cf_exit: u64[>..] = [];
            var b_else_in: u64[>..] = [];
            let has_pre_flags = vs.insn_liveness.len > 0;
            vs.insn_liveness.resize(body.insns_len, 0);
            let bstart = body.insns_start;
            let last_body_ip = if body_end > bstart && insns[body_end - 1].opcode == 0x0B {
                body_end - 2
            } else { body_end - 1 };
            var any_unconverged = false;
            var ec = sc.end_kinds.len;
            var bd: i64 = 0;
            var tc_depth: i64 = 0;
            var active_loops: i64 = 0;
            var ol_ip: i64 = -1;
            var ol_ec: i64 = 0;
            var ol_bd: i64 = 0;
            var ol_tc: i64 = 0;
            var ol_iter: i64 = 0;
            var ol_changed = false;
            var ip = last_body_ip;
            while ip >= bstart {
                let op = insns[ip].opcode;
                if op == 0x20 {
                    let rel = ip - bstart;
                    if !has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0 {
                        let idx = insns[ip].a as i64;
                        if idx < total_locs {
                            let s = sc.u_slot[idx] as i64;
                            if s >= 0 {
                                let w = s >> 6;
                                let bit = (1 as u64) << ((s & 63) as u32);
                                vs.insn_liveness[rel] = if (live_w[w] & bit) == 0 { IL_LAST_USE } else { 0 };
                                live_w[w] |= bit;
                            }
                        }
                    }
                    ip -= 1; continue;
                }
                if op == 0x21 || op == 0x22 {
                    let rel = ip - bstart;
                    if !has_pre_flags || (vs.insn_liveness[rel] & (IL_NOOP_GLOBAL | IL_BLOCK_RES)) == 0 {
                        let idx = insns[ip].a as i64;
                        if idx < total_locs {
                            let s = sc.u_slot[idx] as i64;
                            if s >= 0 {
                                let w = s >> 6;
                                let bit = (1 as u64) << ((s & 63) as u32);
                                if (live_w[w] & bit) == 0 {
                                    vs.insn_liveness[rel] = IL_DEAD_DEF | IL_BB_ONLY;
                                } else if (cf_live_w[w] & bit) == 0 {
                                    vs.insn_liveness[rel] = IL_BB_ONLY;
                                } else {
                                    vs.insn_liveness[rel] = 0;
                                }
                                live_w[w] &= ~bit;
                                cf_live_w[w] &= ~bit;
                            }
                        }
                    }
                    ip -= 1; continue;
                }
                if (op >= 0x41 && op <= 0x8C) || (!has_multi_mem && op >= 0x28 && op <= 0x3E)
                    || op == 0x23 || op == 0x24 || op == 0x01 || op == 0x1A || op == 0x1B
                    || op == 0xA7 || (op >= 0xC0 && op <= 0xC4) {
                    ip -= 1; continue;
                }
                if op == 0x0B {
                    let ek_peek: u8 = if ec > 0 { sc.end_kinds[ec - 1] } else { 0 };
                    if ek_peek == 1 && active_loops == 0 && ol_ip != ip {
                        ol_ip = ip;
                        ol_ec = ec;
                        ol_bd = bd;
                        ol_tc = tc_depth;
                        ol_iter = 0;
                        ol_changed = false;
                        for w in 0..nw {
                            ol_live_w[w] = live_w[w];
                            ol_cf_live_w[w] = cf_live_w[w];
                            ol_vcross_w[w] = v_crosses_w[w];
                            ol_gvol_w[w] = gp_vol_crosses_w[w];
                            ol_gr10_w[w] = gp_r10_crosses_w[w];
                            ol_vcfl_w[w] = v_cf_live_w[w];
                        }
                    }
                    if ek_peek != 4 && ek_peek != 5 {
                        for w in 0..nw {
                            v_cf_live_w[w] |= live_w[w];
                            cf_live_w[w] = live_w[w];
                        }
                    }
                    if ec > 0 {
                        ec -= 1;
                        let ek = ek_peek;
                        let elid = sc.end_lids[ec];
                        let base = bd * nw;
                        if base + nw > b_exit.len {
                            b_exit.resize(base + nw, 0);
                            b_cf_exit.resize(base + nw, 0);
                            b_else_in.resize(base + nw, 0);
                        }
                        for w in 0..nw {
                            b_exit[base + w] = live_w[w];
                            b_cf_exit[base + w] = cf_live_w[w];
                            b_else_in[base + w] = 0;
                        }
                        if ek == 3 && elid >= 0 {
                            let tbase = tc_depth * nw;
                            if tbase + nw > tc_w.len { tc_w.resize(tbase + nw, 0); }
                            if tc_depth > 0 {
                                let pbase = (tc_depth - 1) * nw;
                                for w in 0..nw { tc_w[tbase + w] = tc_w[pbase + w]; }
                            } else {
                                for w in 0..nw { tc_w[tbase + w] = 0; }
                            }
                            let tins = insns[elid];
                            for ci in wdec::pool_start(tins)..wdec::pool_start(tins) + wdec::pool_len(tins) {
                                let d = m.catches[ci].label as i64;
                                if d < bd {
                                    let t = bd - 1 - d;
                                    if sc.b_kind[t] == 1 {
                                        let lbase = sc.b_lid[t] * nw;
                                        for w in 0..nw { tc_w[tbase + w] |= loop_live_in[lbase + w]; }
                                    } else {
                                        let cbase = t * nw;
                                        for w in 0..nw { tc_w[tbase + w] |= b_exit[cbase + w]; }
                                    }
                                }
                            }
                            tc_depth += 1;
                        }
                        sc.b_has_else.push(false);
                        sc.b_kind.push(ek);
                        sc.b_lid.push(elid);
                        bd += 1;
                        if ek == 1 { active_loops += 1; }
                    }
                    ip -= 1; continue;
                }
                if op == 0x05 {
                    if bd > 0 {
                        let top = bd - 1;
                        let base = top * nw;
                        let in_cold_call = sc.b_kind[top] == 4;
                        for w in 0..nw {
                            b_else_in[base + w] = live_w[w];
                            live_w[w] = b_exit[base + w];
                            if !in_cold_call {
                                v_cf_live_w[w] |= b_else_in[base + w] | b_exit[base + w];
                                cf_live_w[w] = live_w[w];
                            }
                        }
                        sc.b_has_else[top] = true;
                    }
                    ip -= 1; continue;
                }
                if op == 0x04 {
                    if bd > 0 {
                        bd -= 1;
                        let base = bd * nw;
                        let he = sc.b_has_else.pop();
                        let bk = sc.b_kind.pop();
                        let _ = sc.b_lid.pop();
                        if bk == 4 {
                            for w in 0..nw {
                                live_w[w] |= if he { b_else_in[base + w] } else { b_exit[base + w] };
                                cf_live_w[w] = b_cf_exit[base + w];
                            }
                        } else if he {
                            for w in 0..nw {
                                live_w[w] |= b_else_in[base + w];
                                cf_live_w[w] = live_w[w];
                                v_cf_live_w[w] |= live_w[w];
                            }
                        } else {
                            var is_trap_if = false;
                            if bk == 5 {
                                is_trap_if = true;
                                for w in 0..nw {
                                    if live_w[w] != 0 { is_trap_if = false; break; }
                                }
                            }
                            if is_trap_if {
                                for w in 0..nw {
                                    live_w[w] |= b_exit[base + w];
                                    cf_live_w[w] |= b_cf_exit[base + w];
                                }
                            } else {
                                for w in 0..nw {
                                    live_w[w] |= b_exit[base + w];
                                    cf_live_w[w] = live_w[w];
                                    v_cf_live_w[w] |= live_w[w];
                                }
                            }
                        }
                    }
                    ip -= 1; continue;
                }
                if op == 0x02 || op == 0x1F {
                    if bd > 0 {
                        bd -= 1;
                        let _ = sc.b_has_else.pop();
                        let _ = sc.b_kind.pop();
                        let _ = sc.b_lid.pop();
                    }
                    if op == 0x02 {
                        if vs.save_heights {
                            for w in 0..nw {
                                cf_live_w[w] = live_w[w];
                                v_cf_live_w[w] |= live_w[w];
                            }
                        }
                        ip -= 1; continue;
                    }
                    if tc_depth > 0 { tc_depth -= 1; }
                    for w in 0..nw {
                        cf_live_w[w] = live_w[w];
                        v_cf_live_w[w] |= live_w[w];
                    }
                } else if op == 0x03 {
                    for w in 0..nw {
                        cf_live_w[w] = live_w[w];
                        v_cf_live_w[w] |= live_w[w];
                    }
                    if bd > 0 {
                        bd -= 1;
                        let _ = sc.b_has_else.pop();
                        let _ = sc.b_kind.pop();
                        let lid = sc.b_lid.pop();
                        if lid >= 0 {
                            let lbase = lid * nw;
                            for w in 0..nw {
                                let nl = loop_live_in[lbase + w] | live_w[w];
                                if nl != loop_live_in[lbase + w] {
                                    loop_live_in[lbase + w] = nl;
                                    ol_changed = true;
                                }
                            }
                        }
                    }
                    if active_loops > 0 { active_loops -= 1; }
                    if active_loops == 0 && ol_ip >= 0 {
                        if ol_changed {
                            ol_iter += 1;
                            if ol_iter < 8 {
                                ol_changed = false;
                                ip = ol_ip;
                                ec = ol_ec;
                                bd = ol_bd;
                                tc_depth = ol_tc;
                                sc.b_has_else.resize(bd, false);
                                sc.b_kind.resize(bd, 0);
                                sc.b_lid.resize(bd, 0);
                                for w in 0..nw {
                                    live_w[w] = ol_live_w[w];
                                    cf_live_w[w] = ol_cf_live_w[w];
                                    v_crosses_w[w] = ol_vcross_w[w];
                                    gp_vol_crosses_w[w] = ol_gvol_w[w];
                                    gp_r10_crosses_w[w] = ol_gr10_w[w];
                                    v_cf_live_w[w] = ol_vcfl_w[w];
                                }
                                continue;
                            }
                            any_unconverged = true;
                            break;
                        }
                        ol_ip = -1;
                    }
                    ip -= 1; continue;
                } else if op == 0x0C {
                    let d = insns[ip].a as i64;
                    if d >= bd {
                        for w in 0..nw { live_w[w] = 0; }
                    } else {
                        let t = bd - 1 - d;
                        if sc.b_kind[t] == 1 {
                            let lbase = sc.b_lid[t] * nw;
                            for w in 0..nw { live_w[w] = loop_live_in[lbase + w]; }
                        } else {
                            let tbase = t * nw;
                            for w in 0..nw { live_w[w] = b_exit[tbase + w]; }
                        }
                    }
                    for w in 0..nw {
                        cf_live_w[w] = live_w[w];
                        v_cf_live_w[w] |= live_w[w];
                    }
                    ip -= 1; continue;
                } else if op == 0x0D || op == 0xD5 || op == 0xD6
                    || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                    let d = insns[ip].a as i64;
                    if d < bd {
                        let t = bd - 1 - d;
                        if sc.b_kind[t] == 1 {
                            let lbase = sc.b_lid[t] * nw;
                            for w in 0..nw { live_w[w] |= loop_live_in[lbase + w]; }
                        } else {
                            let tbase = t * nw;
                            for w in 0..nw { live_w[w] |= b_exit[tbase + w]; }
                        }
                    }
                    for w in 0..nw {
                        cf_live_w[w] = live_w[w];
                        v_cf_live_w[w] |= live_w[w];
                    }
                    if op == 0x0D { ip -= 1; continue; }
                } else if op == 0x0E {
                    for w in 0..nw { tmp_w[w] = 0; }
                    let dd = insns[ip].b as i64;
                    if dd < bd {
                        let t = bd - 1 - dd;
                        if sc.b_kind[t] == 1 {
                            let lbase = sc.b_lid[t] * nw;
                            for w in 0..nw { tmp_w[w] |= loop_live_in[lbase + w]; }
                        } else {
                            let tbase = t * nw;
                            for w in 0..nw { tmp_w[w] |= b_exit[tbase + w]; }
                        }
                    }
                    let npl = wdec::pool_len(insns[ip]);
                    let pstart = wdec::pool_start(insns[ip]);
                    for k in 0..npl {
                        let d = m.u32_pool[pstart + k] as i64;
                        if d < bd {
                            let t = bd - 1 - d;
                            if sc.b_kind[t] == 1 {
                                let lbase = sc.b_lid[t] * nw;
                                for w in 0..nw { tmp_w[w] |= loop_live_in[lbase + w]; }
                            } else {
                                let tbase = t * nw;
                                for w in 0..nw { tmp_w[w] |= b_exit[tbase + w]; }
                            }
                        }
                    }
                    for w in 0..nw {
                        live_w[w] = tmp_w[w];
                        cf_live_w[w] = live_w[w];
                        v_cf_live_w[w] |= live_w[w];
                    }
                } else if op == 0x00 || op == 0x0F || op == 0x12 || op == 0x13 || op == 0x15 {
                    for w in 0..nw {
                        live_w[w] = 0;
                        cf_live_w[w] = 0;
                    }
                    ip -= 1; continue;
                } else if op == 0x08 || op == 0x0A {
                    if tc_depth > 0 {
                        let tbase = (tc_depth - 1) * nw;
                        for w in 0..nw {
                            live_w[w] = tc_w[tbase + w];
                            cf_live_w[w] = live_w[w];
                            v_cf_live_w[w] |= live_w[w];
                        }
                    } else {
                        for w in 0..nw {
                            live_w[w] = 0;
                            cf_live_w[w] = 0;
                        }
                        ip -= 1; continue;
                    }
                } else if op == 0x10 || op == 0x11 || op == 0x14
                    || (has_xmm_clob && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa)) {
                    if tc_depth > 0 && (op == 0x10 || op == 0x11 || op == 0x14) {
                        let tbase = (tc_depth - 1) * nw;
                        for w in 0..nw { live_w[w] |= tc_w[tbase + w]; }
                    }
                    let xc = has_xmm_clob && vs_op_may_clobber_xmm(op, isa) && vs_clobbers_xmm(insns[ip], isa);
                    let is_cold_call_op = op == 0x10 && bd > 0 && sc.b_kind[bd - 1] == 4;
                    let is_cold_guard_op = op == 0x10 && use_cold_guards
                        && (insns[ip].a as i64) < guard_funcs.len && guard_funcs[insns[ip].a].global_idx >= 0;
                    let transparent = is_cold_call_op || is_cold_guard_op;
                    for w in 0..nw {
                        if !transparent { cf_live_w[w] = live_w[w]; }
                        if xc {
                            v_crosses_w[w] |= live_w[w];
                            if !transparent { v_cf_live_w[w] |= live_w[w]; }
                        }
                    }
                }
                if need_gp_vol && vs_op_may_clobber_vol(op, has_multi_mem) && vs_clobbers_vol(insns[ip], isa) {
                    let c_r10 = vs_clobbers_r10_rsi(insns[ip], isa);
                    for w in 0..nw {
                        gp_vol_crosses_w[w] |= live_w[w];
                        if c_r10 { gp_r10_crosses_w[w] |= live_w[w]; }
                    }
                }
                ip -= 1;
            }
            if !any_unconverged {
                for k in 0..nu {
                    let i = sc.u_list[k] as i64;
                    let w = k >> 6;
                    let bit = (1 as u64) << ((k & 63) as u32);
                    if i < nparams && (cf_live_w[w] & bit) == 0 {
                        vs.param_bb_only[i] = true;
                    }
                    if i >= nparams && vs.local_needs_zero[i] && (live_w[w] & bit) == 0 {
                        vs.local_needs_zero[i] = false;
                    }
                    if (v_crosses_w[w] & bit) != 0 { sc.v_crosses[i] = true; }
                    if vs_is_v128_local(offsets, i as u32) {
                        if (v_cf_live_w[w] & bit) == 0 { vs.v_bb_only[i] = true; }
                    } else if vs_is_scalar_local(offsets, i as u32) {
                        if (gp_vol_crosses_w[w] & bit) != 0 { sc.gp_vol_crosses[i] = true; }
                        if (gp_r10_crosses_w[w] & bit) != 0 { sc.gp_r10_crosses[i] = true; }
                    }
                }
            } else {
                for kl in 0..vs.insn_liveness.len { vs.insn_liveness[kl] &= (IL_NOOP_GLOBAL | IL_BLOCK_RES); }
                for k in 0..nu {
                    let i = sc.u_list[k] as i64;
                    if has_xmm_clob && (vs_is_v128_local(offsets, i as u32) || sc.is_float_loc[i]) {
                        sc.v_crosses[i] = true;
                    }
                    if vs_is_scalar_local(offsets, i as u32) {
                        sc.gp_vol_crosses[i] = true;
                        sc.gp_r10_crosses[i] = true;
                    }
                }
            }
        }
    }

    // Extend live ranges for params/zero-initialized locals from function entry and across loops.
    for i in 0..total_locs {
        if sc.last_ip[i] < 0 { continue; }
        if i < nparams || vs.local_needs_zero[i] {
            sc.first_ip[i] = body.insns_start - 1;
        }
        // Loop IDs are in opening order. The last loop opened by the
        // final use may already be closed, but every loop containing
        // that use is either this loop or one of its parents.
        let last = sc.last_ip[i];
        var lo: i64 = 0;
        var hi = sc.loop_start_by_id.len;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if sc.loop_start_by_id[mid] <= last { lo = mid + 1; }
            else { hi = mid; }
        }
        var lid = lo - 1;
        while lid >= 0 && sc.loop_start_by_id[lid] > sc.first_ip[i] {
            if sc.loop_end_by_id[lid] > sc.last_ip[i] {
                sc.last_ip[i] = sc.loop_end_by_id[lid];
            }
            lid = sc.loop_parent[lid];
        }
    }

    // Record immutable / single-def locals and transitive copy roots so proven bounds
    // and comparisons see through inlined local copy chains.
    for i in 0..nparams {
        if vs.local_ro[i] { vs.single_def_ip[i] = 0; }
    }
    for i in nparams..total_locs {
        if sc.def_count[i] == 1 && !vs.local_needs_zero[i] && sc.def_ip[i] >= 0 {
            vs.single_def_ip[i] = sc.def_ip[i];
        }
    }
    for i in nparams..total_locs {
        if vs.single_def_ip[i] < 0 || vs.local_forward[i] || !vs_is_scalar_local(offsets, i as u32) { continue; }
        if sc.def_copy_src[i] < 0 { continue; }
        var cur = i;
        for _ in 0..32 {
            let nxt = sc.def_copy_src[cur] as i64;
            if nxt < 0 || nxt == cur || vs.local_forward[nxt] || !vs_is_scalar_local(offsets, nxt as u32) { break; }
            if nxt < nparams {
                if !vs.local_ro[nxt] { break; }
                cur = nxt;
                break;
            }
            if vs.single_def_ip[nxt] < 0 || sc.def_loop_depth[nxt] != 0 || sc.def_ip[nxt] >= sc.def_ip[cur] { break; }
            cur = nxt;
            if sc.def_copy_src[cur] < 0 { break; }
        }
        if cur != i { vs.copy_root[i] = cur as u32; }
    }

    // Boost locals accessed on the hot top-level path of host-range SIMD scan loops so rare
    // nested hit-verification loops cannot evict scan cursors, cutoffs, or vector splats.
    if !baseline && roles.len > 1 {
        var ip = body.insns_start;
        while ip < body_end {
            if insns[ip].opcode == 0x03 {
                var hr = HrPlan {};
                if hr_load_pre_plan(pre_hr_words, body_idx, ip, hr) {
                    if (hr.cursor as i64) < total_locs { sc.weights[hr.cursor] += 4096; }
                    if (hr.cutoff as i64) < total_locs { sc.weights[hr.cutoff] += 4096; }
                    if hr.is_counted && (hr.counter as i64) < total_locs { sc.weights[hr.counter] += 4096; }
                    for rd in hr.reads {
                        for j in 0..rd.address.n_locals {
                            let lid = hr_sum_get(rd.address, j) as i64;
                            if lid < total_locs { sc.weights[lid] += 4096; }
                        }
                    }
                    var off: i64 = 1;
                    var rdepth: i64 = 0;
                    while off < hr.end {
                        if rdepth == 0 {
                            let gidx = hr_find_guard(hr, off);
                            if gidx >= 0 {
                                off = hr.guards[gidx].end + 1;
                                continue;
                            }
                        }
                        let ins = insns[ip + off];
                        let op = ins.opcode;
                        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
                            if op == 0x03 && rdepth <= 1 && off + 4 < hr.end {
                                // Boost the loop-guard local of a direct inner loop (e.g. `while mask != 0`).
                                let n1 = insns[ip + off + 1];
                                if n1.opcode == 0x20 && (n1.a as i64) < total_locs
                                    && !vs.local_forward[n1.a] && !vs.local_two_use[n1.a] {
                                    sc.weights[n1.a] += 2048;
                                }
                            }
                            rdepth += 1;
                        } else if op == 0x0B {
                            if rdepth > 0 { rdepth -= 1; }
                        } else if rdepth == 0 && op >= 0x20 && op <= 0x22 {
                            let lid = ins.a as i64;
                            if lid < total_locs && !vs.local_forward[lid] && !vs.local_two_use[lid] {
                                sc.weights[lid] += 2048;
                            }
                        }
                        off += 1;
                    }
                    ip += hr.end + 1;
                    continue;
                }
            }
            ip += 1;
        }
    }

    // Precompute per-local GP clobber counts ONCE (O(total_locs * log(clobbers))).
    sc.local_lc.resize(total_locs, 0);
    if sc.gp_clobber_ips.len > 0 {
        for i in 0..total_locs {
            if sc.last_ip[i] < 0 || vs.local_forward[i] || !vs_is_scalar_local(offsets, i as u32) { continue; }
            let fi = sc.first_ip[i];
            let li = sc.last_ip[i];
            var lo: i64 = 0;
            var hi: i64 = sc.gp_clobber_ips.len;
            while lo < hi {
                let mid = (lo + hi) >> 1;
                if sc.gp_clobber_ips[mid] < fi { lo = mid + 1; } else { hi = mid; }
            }
            var lo2 = lo;
            var hi2: i64 = sc.gp_clobber_ips.len;
            while lo2 < hi2 {
                let mid = (lo2 + hi2) >> 1;
                if sc.gp_clobber_ips[mid] < li { lo2 = mid + 1; } else { hi2 = mid; }
            }
            sc.local_lc[i] = lo2 - lo;
        }
    }
    // Consult the emitters' matchers before assigning registers to scalar floats.
    let has_special_xmm_loop = !baseline && allow_pack && nloops > 0 && !vs.store_mode
        && ReserveXmm(vs, sc.loop_start_by_id[..]);
    let allow_flocal = !baseline && !has_special_xmm_loop && !vs.store_mode;

    // Single-def i32-fitting constant local propagation (keeps home store intact for slow/template paths,
    // folds all vs_step local.get reads to VK_IMM and suppresses register pinning).
    if !baseline && !vs.store_mode && !has_try && !vs.save_heights && total_locs > nparams {
        var any_const = false;
        for i in nparams..total_locs {
            if vs.local_needs_zero[i] || sc.def_count[i] != 1 || sc.use_count[i] < 1
                || vs.local_forward[i] || sc.is_float_loc[i] || !vs_is_scalar_local(offsets, i as u32) {
                continue;
            }
            let dip = sc.def_ip[i];
            if dip <= body.insns_start || insns[dip].opcode != 0x21 { continue; }
            let prev = insns[dip - 1];
            if prev.opcode != 0x41 && !(prev.opcode == 0x42 && vs_fits_i32(prev.u64_val)) { continue; }
            if !any_const {
                vs.local_is_const.resize(total_locs, false);
                vs.local_const_val.resize(total_locs, 0);
                vs.local_const_64.resize(total_locs, false);
                any_const = true;
            }
            vs.local_is_const[i] = true;
            vs.local_const_64[i] = prev.opcode == 0x42;
            vs.local_const_val[i] = if prev.opcode == 0x41 { prev.a as u64 } else { prev.u64_val };
            sc.weights[i] = 0;
        }
    }

    // Greedy weighted interval coloring of scalar locals into [RBX, R8, R9, R10, RSI].
    // Direct Wasm calls preserve all 5; per-local GP clobber counts let clobber-free locals
    // pack all 5 registers with zero extra spills even in large functions!
    for i in 0..total_locs {
        if !vs.local_forward[i] && sc.last_ip[i] >= 0 && sc.use_count[i] > 0 && (sc.def_count[i] + sc.use_count[i] >= 2 || sc.weights[i] >= 8)
            && !((allow_flocal || has_special_xmm_loop) && sc.is_float_loc[i])
            && vs_is_scalar_local(offsets, i as u32) {
            sc.gp_cands.push(i as u32);
        }
    }
    vs_sort_sc_cands(sc, 1);
    // Volatile register pinning FIRST (zero callee-save push/pop!):
    // - When `vol_r10_rsi` is enabled (free_r13_r14), R10 and RSI are module-wide volatile
    //   registers (surviving mem0 memory.copy/fill!), leaving 5 callee-saved [RBX, R8, R9, R13, R14].
    // - RDI and R11 are additionally volatile-pinned for non-crossing locals in fast-ABI functions
    //   without GP clobbers, giving up to 4 zero-save volatile registers [RDI, R10, RSI, R11]!
    let can_vol_r10_rsi = !baseline && vol_r10_rsi && !vs.store_mode && roles.len <= 1;
    let can_vol_rsi = !baseline && vol_rsi && !vs.store_mode && roles.len <= 1;
    let can_vol_rdi_r11 = !baseline && allow_vol_rdi_r11 && !vs.store_mode && roles.len <= 1 && !has_special_xmm_loop;
    if can_vol_r10_rsi || can_vol_rsi || can_vol_rdi_r11 {
        var first_scalar_param: i64 = -1;
        var fifth_scalar_param: i64 = -1;
        var n_sp: i64 = 0;
        for i in 0..nparams {
            if vs_is_scalar_local(offsets, i as u32) {
                if n_sp == 0 { first_scalar_param = i; }
                else if n_sp == 4 { fifth_scalar_param = i; }
                n_sp += 1;
            }
        }
        for i in 0..total_locs {
            if !vs.local_forward[i] && sc.last_ip[i] >= 0 && sc.use_count[i] > 0 && !((allow_flocal || has_special_xmm_loop) && sc.is_float_loc[i]) && vs_is_scalar_local(offsets, i as u32) {
                if (!sc.gp_r10_crosses[i] && (can_vol_r10_rsi || can_vol_rsi)) || (!sc.gp_vol_crosses[i] && can_vol_rdi_r11) {
                    sc.vol_cands.push(i as u32);
                }
            }
        }
        vs_sort_sc_cands(sc, 2);
        // Order: RDI first if p0 stays in RDI with zero entry mov, then R10/RSI (keep full scratch pool
        // and survive mem0 memory.copy/fill!), then RDI (if unused) and R11.
        var vorder: u8[4] = [0, 0, 0, 0];
        var nv: i64 = 0;
        let p0_in_rdi = can_vol_rdi_r11 && fast_ret_kind != 0 && first_scalar_param >= 0 && !vs.local_forward[first_scalar_param]
            && sc.use_count[first_scalar_param] > 0
            && !((allow_flocal || has_special_xmm_loop) && sc.is_float_loc[first_scalar_param])
            && sc.last_ip[first_scalar_param] >= 0 && !sc.gp_vol_crosses[first_scalar_param];
        if p0_in_rdi { vorder[nv] = RDI; nv += 1; }
        if can_vol_r10_rsi { vorder[nv] = R10; nv += 1; vorder[nv] = RSI; nv += 1; }
        else if can_vol_rsi { vorder[nv] = RSI; nv += 1; }
        if can_vol_rdi_r11 {
            if !p0_in_rdi { vorder[nv] = RDI; nv += 1; }
            vorder[nv] = R11; nv += 1;
        }
        for vslot in 0..nv {
            let reg = vorder[vslot];
            let is_r10_rsi = reg == R10 || reg == RSI;
            sc.slot_starts.clear();
            sc.slot_ends.clear();
            sc.slot_locs.clear();
            var primary: i64 = -1;
            var slot_w: i64 = 0;
            if reg == RDI && p0_in_rdi && vs.local_reg[first_scalar_param] < 0 {
                sc.slot_starts.push(sc.first_ip[first_scalar_param]);
                sc.slot_ends.push(sc.last_ip[first_scalar_param]);
                sc.slot_locs.push(first_scalar_param as u32);
                slot_w += sc.weights[first_scalar_param];
                primary = first_scalar_param;
            } else if reg == R11 && fast_ret_kind != 0 && vol_r10_rsi && fifth_scalar_param >= 0 && !vs.local_forward[fifth_scalar_param]
                && sc.use_count[fifth_scalar_param] > 0
                && !((allow_flocal || has_special_xmm_loop) && sc.is_float_loc[fifth_scalar_param])
                && sc.last_ip[fifth_scalar_param] >= 0 && !sc.gp_vol_crosses[fifth_scalar_param]
                && vs.local_reg[fifth_scalar_param] < 0 {
                sc.slot_starts.push(sc.first_ip[fifth_scalar_param]);
                sc.slot_ends.push(sc.last_ip[fifth_scalar_param]);
                sc.slot_locs.push(fifth_scalar_param as u32);
                slot_w += sc.weights[fifth_scalar_param];
                primary = fifth_scalar_param;
            }
            for ci in 0..sc.vol_cands.len {
                let i = sc.vol_cands[ci] as i64;
                if vs.local_reg[i] >= 0 || i == primary { continue; }
                if is_r10_rsi { if sc.gp_r10_crosses[i] { continue; } }
                else { if sc.gp_vol_crosses[i] { continue; } }
                let fi = sc.first_ip[i];
                let li = sc.last_ip[i];
                var overlap = false;
                for k in 0..sc.slot_starts.len {
                    if fi <= sc.slot_ends[k] && sc.slot_starts[k] <= li { overlap = true; break; }
                }
                if overlap { continue; }
                sc.slot_starts.push(fi);
                sc.slot_ends.push(li);
                sc.slot_locs.push(i as u32);
                slot_w += sc.weights[i];
                if primary < 0 { primary = i; }
            }
            if primary < 0 { continue; }
            if !is_r10_rsi && has_any_call && slot_w < 4 { continue; }
            for k in 0..sc.slot_locs.len {
                let li_idx = sc.slot_locs[k] as i64;
                vs.local_reg[li_idx] = reg as! i8;
                if k == 0 {
                    vs.pinned_mask |= vs_reg_bit(reg);
                    vs.vol_pinned_mask |= vs_reg_bit(reg);
                } else {
                    vs.local_ro[primary] = false;
                    vs.has_shared_regs = true;
                }
            }
        }
    }
    for slot in 0..5 {
        let reg = VS_PIN_REGS[slot];
        if vs.store_mode && reg == RBX { continue; }
        if vol_r10_rsi && (reg == R10 || reg == RSI) { continue; }
        if vol_rsi && reg == RSI { continue; }
        sc.slot_starts.clear();
        sc.slot_ends.clear();
        sc.slot_locs.clear();
        var primary: i64 = -1;
        var slot_needs_spill = false;
        var slot_weight: i64 = 0;
        for ci in 0..sc.gp_cands.len {
            let i = sc.gp_cands[ci] as i64;
            if vs.local_reg[i] >= 0 { continue; }
            let lc = if slot > 0 || vs.store_mode { sc.local_lc[i] } else { 0 };
            if lc > 0 {
                let req = if lc * 8 > 96 { 96 } else if lc * 8 < 12 { 12 } else { lc * 8 };
                if sc.weights[i] < req { continue; }
            }
            let fi = sc.first_ip[i];
            let li = sc.last_ip[i];
            var overlap = false;
            for k in 0..sc.slot_starts.len {
                if fi <= sc.slot_ends[k] && sc.slot_starts[k] <= li { overlap = true; break; }
            }
            if overlap { continue; }
            sc.slot_starts.push(fi);
            sc.slot_ends.push(li);
            sc.slot_locs.push(i as u32);
            slot_weight += sc.weights[i] + (if i < nparams { 4 } else { 0 });
            if (slot > 0 || vs.store_mode) && lc > 0 { slot_needs_spill = true; }
            if primary < 0 { primary = i; }
        }
        if primary < 0 { break; }
        if !vs.has_clobbers && slot_weight < 10 { break; }
        for k in 0..sc.slot_locs.len {
            let li_idx = sc.slot_locs[k] as i64;
            vs.local_reg[li_idx] = reg as! i8;
            if k == 0 {
                vs.pinned_mask |= vs_reg_bit(reg);
            } else {
                // Canonical primary local slot holds the physical reg during clobber spills.
                vs.local_ro[primary] = false;
                vs.has_shared_regs = true;
            }
        }
        if slot_needs_spill { vs.pinned_locals.push(primary as u32); }
    }
    // Interprocedural R13/R14 pinning: when neither this body nor any transitive callee
    // touches R13 (implicit guards) or R14 (no globals/imports/indirect), pin them as extra
    // callee-saved GP registers (6th & 7th pinned regs!).
    if callee_saved_calls && !vs.store_mode && roles.len <= 1 && (can_pin_r13 || can_pin_r14) {
        var ip_extra: u8[2] = [0, 0];
        var n_ip_extra: i64 = 0;
        if can_pin_r13 { ip_extra[n_ip_extra] = R13; n_ip_extra += 1; }
        if can_pin_r14 { ip_extra[n_ip_extra] = R14; n_ip_extra += 1; }
        for es in 0..n_ip_extra {
            let reg = ip_extra[es];
            if (vs.pinned_mask & vs_reg_bit(reg)) != 0 { continue; }
            sc.slot_starts.clear();
            sc.slot_ends.clear();
            sc.slot_locs.clear();
            var primary: i64 = -1;
            var slot_weight: i64 = 0;
            for ci in 0..sc.gp_cands.len {
                let i = sc.gp_cands[ci] as i64;
                if vs.local_reg[i] >= 0 { continue; }
                let fi = sc.first_ip[i];
                let li = sc.last_ip[i];
                var overlap = false;
                for k in 0..sc.slot_starts.len {
                    if fi <= sc.slot_ends[k] && sc.slot_starts[k] <= li { overlap = true; break; }
                }
                if overlap { continue; }
                sc.slot_starts.push(fi);
                sc.slot_ends.push(li);
                sc.slot_locs.push(i as u32);
                slot_weight += sc.weights[i] + (if i < nparams { 4 } else { 0 });
                if primary < 0 { primary = i; }
            }
            if primary < 0 { break; }
            if !vs.has_clobbers && slot_weight < 10 { break; }
            for k in 0..sc.slot_locs.len {
                let li_idx = sc.slot_locs[k] as i64;
                vs.local_reg[li_idx] = reg as! i8;
                if k == 0 {
                    vs.pinned_mask |= vs_reg_bit(reg);
                } else {
                    vs.local_ro[primary] = false;
                    vs.has_shared_regs = true;
                }
            }
        }
    }
    // Pure leaf functions without globals/ctx ops can also pin R14 and R15 (saved/restored in prologue/epilogue).
    if !has_any_call && !vs.has_clobbers && !vs.save_heights && !vs.store_mode {
        var extra_regs: u8[2] = [0, 0];
        var n_extra: i64 = 0;
        if !uses_r14 && (vs.pinned_mask & vs_reg_bit(R14)) == 0 { extra_regs[n_extra] = R14; n_extra += 1; }
        if allow_cold_traps && !uses_r15 && roles.len <= 1 { extra_regs[n_extra] = R15; n_extra += 1; }
        for es in 0..n_extra {
            let reg = extra_regs[es];
            sc.slot_starts.clear();
            sc.slot_ends.clear();
            var primary: i64 = -1;
            for ci in 0..sc.gp_cands.len {
                let i = sc.gp_cands[ci] as i64;
                if vs.local_reg[i] >= 0 { continue; }
                let fi = sc.first_ip[i];
                let li = sc.last_ip[i];
                var overlap = false;
                for k in 0..sc.slot_starts.len {
                    if fi <= sc.slot_ends[k] && sc.slot_starts[k] <= li { overlap = true; break; }
                }
                if overlap { continue; }
                vs.local_reg[i] = reg as! i8;
                sc.slot_starts.push(fi);
                sc.slot_ends.push(li);
                if primary < 0 {
                    primary = i;
                    vs.pinned_mask |= vs_reg_bit(reg);
                } else {
                    vs.local_ro[primary] = false;
                    vs.has_shared_regs = true;
                }
            }
            if primary < 0 { break; }
        }
    }

    // Scalar floats and vectors compete for the same twelve registers.
    // Share a register only within one class: deferred local.get snapshots
    // are detached separately for VK_LOCAL and VK_VLOCAL. A value live over
    // a call needs its own register and spill home.
    if !baseline {
        for i in 0..total_locs {
            if vs.local_forward[i] || sc.last_ip[i] < 0 || sc.weights[i] < 2 { continue; }
            if sc.v_crosses[i] && sc.weights[i] < xmm_clobber_weight * 4 { continue; }
            if vs_is_v128_local(offsets,i as u32) || (allow_flocal && sc.is_float_loc[i]) {
                sc.xmm_cands.push(i as u32);
            }
        }
        vs_sort_sc_cands(sc, 3);
        for xreg in VS_XMM_PIN {
            sc.slot_starts.clear();
            sc.slot_ends.clear();
            var scalar = false;
            for idx in sc.xmm_cands {
                if vs.vlocal_reg[idx] >= 0 || vs.flocal_reg[idx] >= 0 { continue; }
                if sc.slot_starts.len > 0 && (sc.v_crosses[idx] || scalar != sc.is_float_loc[idx]) { continue; }
                let fi = sc.first_ip[idx];
                let li = sc.last_ip[idx];
                var overlap = false;
                for k in 0..sc.slot_starts.len {
                    if fi <= sc.slot_ends[k] && sc.slot_starts[k] <= li { overlap = true; break; }
                }
                if overlap { continue; }
                sc.slot_starts.push(fi);
                sc.slot_ends.push(li);
                scalar = sc.is_float_loc[idx];
                vs.xmm_pinned_mask |= vs_reg_bit(xreg);
                if scalar {
                    vs.flocal_reg[idx] = xreg as! i8;
                    vs.flocal_pinned_mask |= vs_reg_bit(xreg);
                    if sc.v_crosses[idx] {
                        vs.pinned_flocals.push(idx);
                        vs.fpin_first.push(fi);
                        vs.fpin_last.push(li);
                    }
                } else {
                    vs.vlocal_reg[idx] = xreg as! i8;
                    if sc.v_crosses[idx] {
                        vs.pinned_vlocals.push(idx);
                        vs.vpin_first.push(fi);
                        vs.vpin_last.push(li);
                    }
                }
                if sc.v_crosses[idx] { break; }
            }
            if sc.slot_starts.len == 0 { break; }
        }
    }

    // Reserve up to 4 unused XMM4..XMM15 registers for basic-block v128 read-through caching.
    var vc: i32 = 0;
    var rx: i64 = 11;
    while rx >= 0 && vc < 4 {
        let xreg = VS_XMM_PIN[rx];
        if (vs.xmm_pinned_mask & vs_reg_bit(xreg)) == 0 {
            vs.vcache_regs[vc] = xreg as! i8;
            vs.vcache_locals[vc] = -1;
            vc += 1;
        }
        rx -= 1;
    }
    vs.vcache_count = vc;
    vs.vpair_loc = -1;
    vs.vpair_bb_only = false;

    if vs.has_clobbers {
        for idx in vs.pinned_locals {
            if (idx as i64) < nparams && vs.local_ro[idx] && vs.local_reg[idx] >= 0
                && (vs.local_reg[idx] as! u8) != RBX {
                vs.param_needs_home[idx] = true;
            }
        }
    }
    // Track pinned registers that exclusively hold narrow locals. Keeping 32-bit
    // writes into these registers keeps their upper 32 bits zero for direct mem32 addressing.
    var reg_has_loc: bool[16] = [false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false];
    var reg_all_i32: bool[16] = [true, true, true, true, true, true, true, true, true, true, true, true, true, true, true, true];
    for i in 0..total_locs {
        let lr = vs.local_reg[i];
        if lr >= 0 {
            reg_has_loc[lr] = true;
            if !vs.local_is_32[i] { reg_all_i32[lr] = false; }
        }
    }
    for r in 0..16 {
        vs.reg_is_i32[r] = reg_has_loc[r] && reg_all_i32[r];
    }

    // Build the exact callee-saved register list to preserve for callers:
    // - Always preserve any callee-saved pinned reg (excluding volatile-pinned regs!)
    // - If has_clobbers (imports, indirect calls, memory.copy/fill/grow, SIMD, float, etc.),
    //   also preserve [R8, R9] (and [R10, RSI] when not vol_r10_rsi) so callers stay intact!
    var save_mask: u32 = vs.pinned_mask & ~vs.vol_pinned_mask;
    // - A Store tail call that is not in tail position of its Store entry runs
    //   its target through the Store ABI, which may change the same registers.
    var store_tail = false;
    if callee_saved_calls && vs.store_mode && !vs.has_clobbers {
        for ip in body.insns_start..body.insns_start + body.insns_len {
            let op = insns[ip].opcode;
            if op == 0x13 || op == 0x15 || (op == 0x12 && insns[ip].a < m.imported_funcs) { store_tail = true; break; }
        }
    }
    if callee_saved_calls && (vs.has_clobbers || store_tail) {
        if vol_r10_rsi { save_mask |= vs_reg_bit(R8) | vs_reg_bit(R9); }
        else if vol_rsi { save_mask |= vs_reg_bit(R8) | vs_reg_bit(R9) | vs_reg_bit(R10); }
        else { save_mask |= vs_reg_bit(R8) | vs_reg_bit(R9) | vs_reg_bit(R10) | vs_reg_bit(RSI); }
    }
    for r in VS_PIN_REGS {
        if (save_mask & vs_reg_bit(r)) != 0 { vs.saved_regs.push(r); }
    }
    if (save_mask & vs_reg_bit(R13)) != 0 { vs.saved_regs.push(R13); }
    if (save_mask & vs_reg_bit(R14)) != 0 { vs.saved_regs.push(R14); }
    if (save_mask & vs_reg_bit(R15)) != 0 { vs.saved_regs.push(R15); }
    // When frame exceeds the 128-byte disp8 window, pack the most used
    // stack-resident locals first and saved_regs behind them: those slots
    // then use a 4-byte disp8 access instead of a 7-byte disp32 one.
    if !baseline && allow_pack && total_locs > 0 && offsets[total_locs] > 128 {
        sc.disp_order.resize(total_locs, 0);
        sc.dweights.resize(total_locs, 0);
        sc.is_spill.resize(total_locs, 0);
        for p in vs.pinned_locals { sc.is_spill[p] = 1; }
        for p in vs.pinned_vlocals { sc.is_spill[p] = 1; }
        for p in vs.pinned_flocals { sc.is_spill[p] = 1; }
        for i in 0..total_locs {
            sc.disp_order[i] = i as u32;
            let pinned_only = (vs.local_reg[i] >= 0 || vs.vlocal_reg[i] >= 0 || vs.flocal_reg[i] >= 0)
                && sc.is_spill[i] == 0
                && !(i < nparams && vs.param_needs_home[i]);
            // A displacement only changes code size, so rank by accesses in the code, not by loop depth.
            var n = sc.use_count[i] + sc.def_count[i];
            // A pinned local reaches memory once, or around every call when callees do not preserve it.
            if sc.is_spill[i] != 0 { n = if callee_saved_calls { 1 } else { 1 << 20 }; }
            else if offsets[i + 1] - offsets[i] > 8 { n = (n + 1) / 2; }
            sc.dweights[i] = if pinned_only || sc.use_count[i] == 0 || vs.local_forward[i] { 0 } else { n * 2 };
        }
        vs_sort_sc_cands(sc, 4);
        vs.local_disp.resize(total_locs, 0);
        // Saved registers are touched only on entry and exit: they follow the locals that fill the window.
        let save_bytes = (vs.saved_regs.len * 8) as! i32;
        var pos: i32 = 0;
        for idx in sc.disp_order {
            let w = offsets[(idx as i64) + 1] - offsets[idx as i64];
            if vs.save_base_disp == 0 && (pos + w > 128 || sc.dweights[idx] <= 4) {
                vs.save_base_disp = -8 - pos;
                pos += save_bytes;
            }
            pos += w;
            vs.local_disp[idx] = 0 - pos;
        }
        if vs.save_base_disp == 0 { vs.save_base_disp = -8 - pos; }
    }
    if spare_idx >= 0 { vs.reuse.spare_disp = vs_ldisp(vs, offsets, spare_idx as u32); }
}

// Borrow idle pins across a structured loop. The frame has a slot even
// for a pinned local. Save the physical register once (several disjoint
// locals may own it), and keep the function's register masks unchanged.
root struct LoopPins {
    end: i64 = -1,
    at_label: bool = false, // end is the block around the loop, after its label
    written: bool[>..] = [], // whether the loop writes each borrowed local
    homes: u32[>..] = [],
    locals: u32[>..] = [],
}

// `kernels`: the vector loop kernels may still claim this loop, and they need
// it unpinned. They all read memory.
fn vs_pin_loop(a: X64Asm&, vs: X64VState&, pins: LoopPins&, m: const wdec::Module&,
               bi: i64, ip: i64, end: i64, offsets: const i32[:], kernels: bool) {
    let n = vs.local_reg.len;
    if n < 8 || n > 256 || vs.pinned_mask == 0 || vs.frameless || vs.push_frame || vs.save_heights { return; }
    var score: i32[256] = [0; 256];
    var wide: bool[256] = [false; 256];
    var writes: bool[256] = [false; 256];
    var loop_depth: i64[4] = [0; 4];
    var nested: i64 = 0;
    var depth: i64 = 0;
    var taken = vs_reg_bit(RDI) | vs_reg_bit(R11) | vs_reg_bit(R15);
    var latch = false;
    var stop: i64 = -1;
    // A loop that leaves through the block right around it, as in `block loop br_if 1`.
    let wrapped = ip > m.bodies[bi].insns_start && m.insns[ip - 1].opcode == 0x02
        && m.insns[ip - 1].imm_kind == wdec::IMM_BLOCK && (m.insns[ip - 1].u64_val as! i64) == -64;
    var leaves = false;
    var loads = false;
    let limit = if end-ip > 1024 { ip+1024 } else { end };
    for p in (ip+1)..limit {
        let ins = m.insns[p];
        let op = ins.opcode;
        if op == 0x0B {
            if depth == 0 { stop = p; break; }
            if nested > 0 && loop_depth[nested-1] == depth { nested -= 1; }
            depth -= 1;
        } else if op >= 2 && op <= 4 {
            depth += 1;
            if op == 3 && nested < 4 {
                loop_depth[nested] = depth;
                nested += 1;
            }
        } else if op == 0x0C || op == 0x0D {
            if (ins.a as i64) == depth + 1 && wrapped { leaves = true; }
            else if (ins.a as i64) > depth { return; }
            if (ins.a as i64) == depth { latch = true; }
        } else if op >= 0x20 && op <= 0x22 {
            let r = vs.local_reg[ins.a];
            if r >= 0 { taken |= vs_reg_bit(r as u8); }
            // A read costs a load every pass; a write that nothing reads in
            // the loop is worth less.
            else { let w: i32 = if op == 0x20 { 4 } else { 1 }; score[ins.a] += w << (nested as u32); if op != 0x20 { writes[ins.a] = true; } }
        } else if (op >= 6 && op < 0x1A) || op == 0x1F || (op >= 0xD0 && op < 0xFC00)
            || (op >= 0xFC08 && op < 0xFD00) || op >= 0xFE00 || vs_clobbers(ins, m.imported_funcs, false, false, false, a.isa) {
            // Calls, br_table, returns, exceptions and other nonlocal exits.
            return;
        } else if vs_clobbers_vol(ins, a.isa) {
            taken |= vs.vol_pinned_mask;
        }
        if ins.imm_kind == wdec::IMM_MEMARG && op >= 0x28 && op <= 0x35 || op >= 0xFD00 { loads = true; }
    }
    if !latch || stop < 0 { return; }
    if leaves && (kernels && loads || !(stop + 1 < end && m.insns[stop + 1].opcode == 0x0B)) { return; }
    let ty = m.subtypes[m.functions[bi]];
    let body = m.bodies[bi];
    for i in 0..n {
        if score[i] == 0 { continue; }
        let kind = if i < ty.len1 { m.val_types[ty.start1+i].kind }
            else { m.local_types[body.locals_start+i-ty.len1].kind };
        wide[i] = kind == wtype::ValKind.I64;
        if kind != wtype::ValKind.I32 && kind != wtype::ValKind.I64 || vs.local_forward[i] ||
            (vs.local_is_const.len > 0 && vs.local_is_const[i]) { score[i] = 0; }
    }
    for i in 0..n {
        let reg = vs.local_reg[i];
        if reg < 0 || (taken & vs_reg_bit(reg as u8)) != 0 { continue; }
        var best: i64 = -1;
        var weight: i32 = 3; // even one read a pass costs a load each time
        for j in 0..n {
            if score[j] > weight && (!vs.reg_is_i32[reg] || !wide[j]) { best = j; weight = score[j]; }
        }
        if best < 0 { break; }
        let r = reg as u8;
        taken |= vs_reg_bit(r);
        score[best] = 0;
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, i as u32), r);
        x64_mov_rm(a, wide[best], r, RBP, vs_ldisp(vs, offsets, best as u32));
        vs.local_reg[best] = reg;
        pins.locals.push(best as u32);
        pins.homes.push(i as u32);
        pins.written.push(writes[best]);
        pins.end = if leaves { stop + 1 } else { stop };
        pins.at_label = leaves;
    }
}

fn vs_unpin_loop(a: X64Asm&, vs: X64VState&, pins: LoopPins&, offsets: const i32[:]) {
    for k in 0..pins.locals.len {
        let idx = pins.locals[k];
        let r = vs.local_reg[idx] as u8;
        if pins.written[k] { x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, idx), r); }
        x64_mov_rm(a, true, r, RBP, vs_ldisp(vs, offsets, pins.homes[k]));
        vs.local_reg[idx] = -1;
    }
    pins.locals.clear();
    pins.homes.clear();
    pins.written.clear();
    pins.end = -1;
    pins.at_label = false;
}

fn vs_emit_save_callee(a: X64Asm&, vs: const X64VState&) {
    for i in 0..vs.saved_regs.len {
        x64_mov_mr(a, true, RBP, vs.save_base_disp - ((i * 8) as! i32), vs.saved_regs[i]);
    }
}

fn vs_emit_restore_callee(a: X64Asm&, vs: const X64VState&) {
    for i in 0..vs.saved_regs.len {
        x64_mov_rm(a, true, vs.saved_regs[i], RBP, vs.save_base_disp - ((i * 8) as! i32));
    }
}

inline fn vs_free_reg(vs: X64VState&, r: u8) {
    vs.live_mask &= ~vs_reg_bit(r);
}

fn vs_find_free_reg(vs: const X64VState&, avoid_mask: u32 = 0) -> i32 {
    let busy = vs.live_mask | vs.pinned_mask | avoid_mask;
    let free_m = (~busy) & 0x0887;
    if free_m == 0 { return -1; }
    if vs.gp_cache_dirty {
        if (free_m & 1) != 0 && vs.gp_cache[RAX] < 0 { return RAX as i32; }
        if (free_m & 2) != 0 && vs.gp_cache[RCX] < 0 { return RCX as i32; }
        if (free_m & 4) != 0 && vs.gp_cache[RDX] < 0 { return RDX as i32; }
        if (free_m & 128) != 0 && vs.gp_cache[RDI] < 0 { return RDI as i32; }
        if (free_m & 2048) != 0 && vs.gp_cache[R11] < 0 { return R11 as i32; }
        if (free_m & 1) != 0 && !vs.gp_dirty[RAX] { return RAX as i32; }
        if (free_m & 2) != 0 && !vs.gp_dirty[RCX] { return RCX as i32; }
        if (free_m & 4) != 0 && !vs.gp_dirty[RDX] { return RDX as i32; }
        if (free_m & 128) != 0 && !vs.gp_dirty[RDI] { return RDI as i32; }
        if (free_m & 2048) != 0 && !vs.gp_dirty[R11] { return R11 as i32; }
    }
    if (free_m & 1) != 0 { return RAX as i32; }
    if (free_m & 2) != 0 { return RCX as i32; }
    if (free_m & 4) != 0 { return RDX as i32; }
    if (free_m & 128) != 0 { return RDI as i32; }
    return R11 as i32;
}

inline fn vs_free_xmm(vs: X64VState&, x: u8) {
    vs.xmm_live_mask &= ~vs_reg_bit(x);
}

fn vs_find_free_xmm(vs: const X64VState&, avoid_mask: u32 = 0) -> i32 {
    let busy = vs.xmm_live_mask | vs.xmm_pinned_mask | avoid_mask;
    for x in VS_XMM_SCRATCH {
        if (busy & vs_reg_bit(x)) == 0 { return x as i32; }
    }
    return -1;
}

// Push without borrowing a scratch register. All five may hold live operands.
fn vs_push_vval(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], v: VVal) {
    if v.kind == VK_REG {
        x64_push(a, v.reg);
    } else if v.kind == VK_ADDRESS {
        x64_push(a, v.reg);
        a.code.append([0x48, 0xc1, 0x24, 0x24, v.ubound as! u8]); // shl qword [rsp], scale
        a.code.append([0x48, 0x81, 0x04, 0x24]); // add qword [rsp], disp
        for k in 0..4 { a.code.push(((v.imm >> ((k * 8) as u32)) & 0xff) as! u8); }
    } else if v.kind == VK_F32 || v.kind == VK_F64 {
        x64_sub_ri(a, true, RSP, 8);
        if v.kind == VK_F64 {
            x64_movsd_mr(a, RSP, 0, v.reg);
        } else {
            x64_mov_mi32(a, false, RSP, 4, 0);
            x64_movss_mr(a, RSP, 0, v.reg);
        }
    } else if v.kind == VK_LOCAL {
        let flr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
        if flr >= 0 {
            x64_sub_ri(a, true, RSP, 8);
            if vs.flocal_is64[v.local_idx] {
                x64_movsd_mr(a, RSP, 0, flr as! u8);
            } else {
                x64_mov_mi32(a, false, RSP, 4, 0);
                x64_movss_mr(a, RSP, 0, flr as! u8);
            }
        } else {
            let lr = vs.local_reg[v.local_idx];
            if lr >= 0 {
                x64_push(a, lr as! u8);
            } else {
                let cr = vs_gpcache_find(vs, v.local_idx);
                if cr >= 0 { x64_push(a, cr as! u8); }
                else { x64_stack_slot(a, RBP, vs_ldisp(vs, offsets, v.local_idx), true); }
            }
        }
    } else if v.kind == VK_XMM {
        x64_sub_ri(a, true, RSP, 16);
        x64_movdqu_mr(a, RSP, 0, v.reg);
    } else if v.kind == VK_VLOCAL {
        let xr = vs.vlocal_reg[v.local_idx];
        if xr >= 0 {
            x64_sub_ri(a, true, RSP, 16);
            x64_movdqu_mr(a, RSP, 0, xr as! u8);
        } else {
            let cx = vs_vcache_find(vs, v.local_idx);
            if cx >= 0 {
                x64_sub_ri(a, true, RSP, 16);
                x64_movdqu_mr(a, RSP, 0, cx as! u8);
            } else {
                let disp = vs_ldisp(vs, offsets, v.local_idx);
                x64_stack_slot(a, RBP, disp + 8, true);
                x64_stack_slot(a, RBP, disp, true);
            }
        }
    } else {
        x64_push_const(a, if v.is64 { v.imm } else { v.imm & 0xFFFFFFFF });
    }
}

// Spill vstack[0..count] onto [RSP] in order and remove them from vstack.
fn vs_owns_reg(v: const VVal&) -> bool { return v.kind == VK_REG || (v.kind == VK_ADDRESS && v.zext32); }

fn vs_spill_prefix(a: X64Asm&, vs: X64VState&, offsets: const i32[:], count: i64) {
    if count <= 0 { return; }
    vs.checked_inline_reserve = 0; // Physical RSP moves below the previously checked floor.
    let n = if count > vs.stack.len { vs.stack.len } else { count };
    for i in 0..n {
        let v = vs.stack[i];
        vs_push_vval(a, vs, offsets, v);
        if vs_owns_reg(v) { vs_free_reg(vs, v.reg); }
        else if v.kind == VK_XMM || v.kind == VK_F32 || v.kind == VK_F64 { vs_free_xmm(vs, v.reg); }
    }
    let rem = vs.stack.len - n;
    for i in 0..rem { vs.stack[i] = vs.stack[i + n]; }
    vs.stack.resize(rem, VVal {});
}

// Flush entire virtual stack onto [RSP] and sync any dirty write-back vcache/gp_cache slots.
// Spill vstack BEFORE flushing caches so VK_VLOCAL/VK_LOCAL items read live caches before bb-only slots drop.
fn vs_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
    if vs.vpair_loc >= 0 || vs.vcache_active { vs_vcache_flush(a, vs, offsets, at_cf); }
    if vs.gp_const_dirty || vs.gp_cache_dirty { vs_gpcache_flush(a, vs, offsets, at_cf); }
}

// Allocate a free scratch register (avoiding avoid_mask), spilling bottom of vstack if needed.
fn vs_alloc_reg(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> u8 {
    let f = vs_find_free_reg(vs, avoid_mask);
    if f >= 0 {
        let r = f as! u8;
        vs_gpcache_evict_reg(a, vs, offsets, r);
        vs.live_mask |= vs_reg_bit(r);
        return r;
    }
    if vs.vpair_loc >= 0
        && ((vs.vpair_lo.kind == VK_REG && (avoid_mask & vs_reg_bit(vs.vpair_lo.reg)) == 0)
            || (vs.vpair_hi.kind == VK_REG && (avoid_mask & vs_reg_bit(vs.vpair_hi.reg)) == 0)) {
        vs_vpair_materialize(a, vs, offsets);
        let f_vp = vs_find_free_reg(vs, avoid_mask);
        if f_vp >= 0 {
            let r = f_vp as! u8;
            vs_gpcache_evict_reg(a, vs, offsets, r);
            vs.live_mask |= vs_reg_bit(r);
            return r;
        }
    }
    // Spill up to and including the bottom-most VK_REG not in avoid_mask
    var spill_idx: i64 = -1;
    for i in 0..vs.stack.len {
        if vs_owns_reg(vs.stack[i]) && (avoid_mask & vs_reg_bit(vs.stack[i].reg)) == 0 {
            spill_idx = i;
            break;
        }
    }
    if spill_idx < 0 { spill_idx = vs.stack.len - 1; }
    vs_spill_prefix(a, vs, offsets, spill_idx + 1);
    let f2 = vs_find_free_reg(vs, avoid_mask);
    let r = (if f2 >= 0 { f2 } else { 0 }) as! u8;
    vs_gpcache_evict_reg(a, vs, offsets, r);
    vs.live_mask |= vs_reg_bit(r);
    return r;
}

// Allocate destination reg, reusing `areg` when owned unless `areg` caches a local and another scratch reg is free.
fn vs_alloc_dst_or_reuse(a: X64Asm&, vs: X64VState&, offsets: const i32[:], areg: u8, aown: bool, extra_avoid: u32 = 0) -> u8 {
    if aown && vs.gp_cache[areg] < 0 {
        return areg;
    }
    if aown && vs_find_free_reg(vs, extra_avoid | vs_reg_bit(areg)) < 0 {
        vs_gpcache_evict_reg(a, vs, offsets, areg);
        return areg;
    }
    return vs_alloc_reg(a, vs, offsets, extra_avoid | vs_reg_bit(areg));
}

// Ensure register `r` is NOT held by any entry in vs.stack (by moving or spilling it).
fn vs_evict_reg(a: X64Asm&, vs: X64VState&, offsets: const i32[:], r: u8, avoid_mask: u32 = 0) {
    let bit = vs_reg_bit(r);
    if (vs.live_mask & bit) == 0 { return; }
    if vs.vpair_loc >= 0
        && ((vs.vpair_lo.kind == VK_REG && vs.vpair_lo.reg == r)
            || (vs.vpair_hi.kind == VK_REG && vs.vpair_hi.reg == r)) {
        let alt = vs_find_free_reg(vs, avoid_mask | bit);
        if alt >= 0 {
            let nr = alt as! u8;
            vs_gpcache_evict_reg(a, vs, offsets, nr);
            x64_mov_rr(a, true, nr, r);
            if vs.vpair_lo.kind == VK_REG && vs.vpair_lo.reg == r { vs.vpair_lo.reg = nr; }
            if vs.vpair_hi.kind == VK_REG && vs.vpair_hi.reg == r { vs.vpair_hi.reg = nr; }
            vs.live_mask = (vs.live_mask & ~bit) | vs_reg_bit(nr);
        } else {
            vs_vpair_materialize(a, vs, offsets);
        }
        return;
    }
    for i in 0..vs.stack.len {
        if vs_owns_reg(vs.stack[i]) && vs.stack[i].reg == r {
            let alt = vs_find_free_reg(vs, avoid_mask | bit);
            if alt >= 0 {
                let nr = alt as! u8;
                vs_gpcache_evict_reg(a, vs, offsets, nr);
                x64_mov_rr(a, true, nr, r);
                vs.stack[i].reg = nr;
                vs.live_mask = (vs.live_mask & ~bit) | vs_reg_bit(nr);
                vs.gp_cache[nr] = vs.gp_cache[r];
                vs.gp_dirty[nr] = vs.gp_dirty[r];
                vs.gp_zext32[nr] = vs.gp_zext32[r];
                vs.gp_cache[r] = -1;
                vs.gp_dirty[r] = false;
                vs.gp_zext32[r] = false;
            } else {
                vs_spill_prefix(a, vs, offsets, i + 1);
            }
            return;
        }
    }
}

// Materialize any VK_LOCAL aliasing `idx` (or its shared physical register) before overwrite.
fn vs_detach_local(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32, limit: i64 = -1) {
    let target_r = vs.local_reg[idx];
    let has_floc = vs.flocal_pinned_mask != 0;
    let target_fx = if has_floc && (idx as i64) < vs.flocal_reg.len { vs.flocal_reg[idx] } else { -1 };
    let n = if limit < 0 || limit > vs.stack.len { vs.stack.len } else { limit };
    var i: i64 = 0;
    while i < n && i < vs.stack.len {
        let si_lid = vs.stack[i].local_idx;
        let si_fx = if has_floc && vs.stack[i].kind == VK_LOCAL && (si_lid as i64) < vs.flocal_reg.len { vs.flocal_reg[si_lid] } else { -1 };
        let match_i = vs.stack[i].kind == VK_LOCAL
            && (si_lid == idx
                || (target_r >= 0 && vs.local_reg[si_lid] == target_r)
                || (target_fx >= 0 && si_fx == target_fx));
        if match_i {
            if si_fx >= 0 {
                let x = vs_alloc_xmm(a, vs, offsets);
                var found: i64 = -1;
                let lim = if limit < 0 || limit > vs.stack.len { vs.stack.len } else { limit };
                for j in 0..lim {
                    if vs.stack[j].kind == VK_LOCAL {
                        let jl = vs.stack[j].local_idx;
                        let jfx = if (jl as i64) < vs.flocal_reg.len { vs.flocal_reg[jl] } else { -1 };
                        if jl == idx || (target_fx >= 0 && jfx == target_fx) { found = j; break; }
                    }
                }
                if found < 0 { vs_free_xmm(vs, x); return; }
                let flid = vs.stack[found].local_idx;
                let fx = vs.flocal_reg[flid] as! u8;
                let is64 = vs.flocal_is64[flid];
                x64_sse_op(a, 0, 0x28, x, fx);
                vs.stack[found] = VVal { kind: if is64 { VK_F64 } else { VK_F32 }, reg: x, is64: is64, .. };
                i = found + 1;
                continue;
            }
            let r = vs_alloc_reg(a, vs, offsets);
            // Re-scan in case vs_alloc_reg spilled prefix and shifted indices
            var found: i64 = -1;
            let lim = if limit < 0 || limit > vs.stack.len { vs.stack.len } else { limit };
            for j in 0..lim {
                if vs.stack[j].kind == VK_LOCAL
                    && (vs.stack[j].local_idx == idx || (target_r >= 0 && vs.local_reg[vs.stack[j].local_idx] == target_r)) {
                    found = j; break;
                }
            }
            if found < 0 { vs_free_reg(vs, r); return; }
            let flid = vs.stack[found].local_idx;
            let lr = vs.local_reg[flid];
            if lr >= 0 { x64_mov_rr(a, true, r, lr as! u8); }
            else {
                let cr = vs_gpcache_find(vs, flid, 0);
                if cr >= 0 { x64_mov_rr(a, true, r, cr as! u8); }
                else { x64_mov_rm(a, !vs.local_is_32[flid], r, RBP, vs_ldisp(vs, offsets, flid)); }
            }
            vs.stack[found] = VVal { kind: VK_REG, reg: r, .. };
            i = found + 1;
        } else {
            i += 1;
        }
    }
}

fn vs_local_below(vs: const X64VState&, idx: u32, below: i64) -> bool {
    if below <= 0 { return false; }
    let target_r = vs.local_reg[idx];
    let target_fx = if vs.flocal_pinned_mask != 0 && (idx as i64) < vs.flocal_reg.len { vs.flocal_reg[idx] } else { -1 };
    for i in 0..below {
        if vs.stack[i].kind == VK_LOCAL {
            let sl = vs.stack[i].local_idx;
            if sl == idx || (target_r >= 0 && vs.local_reg[sl] == target_r)
                || (target_fx >= 0 && (sl as i64) < vs.flocal_reg.len && vs.flocal_reg[sl] == target_fx) {
                return true;
            }
        }
    }
    return false;
}

// Spill caller-saved pinned locals (all pinned locals except RBX) before a call or clobbering helper.
fn vs_spill_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], include_rbx: bool = false) {
    if include_rbx {
        for i in 0..vs.local_reg.len {
            let r = vs.local_reg[i];
            if r >= 0 { x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, i as u32), r as! u8); }
        }
        return;
    }
    for idx in vs.pinned_locals {
        let r = vs.local_reg[idx] as! u8;
        if r == RBX { continue; }
        if vs.local_ro[idx] { continue; }
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, idx), r);
    }
}

fn vs_alloc_xmm(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> u8 {
    let f = vs_find_free_xmm(vs, avoid_mask);
    if f >= 0 {
        let x = f as! u8;
        vs.xmm_live_mask |= vs_reg_bit(x);
        return x;
    }
    var spill_idx: i64 = -1;
    for i in 0..vs.stack.len {
        let vk = vs.stack[i].kind;
        if (vk == VK_XMM || vk == VK_F32 || vk == VK_F64) && (avoid_mask & vs_reg_bit(vs.stack[i].reg)) == 0 {
            spill_idx = i;
            break;
        }
    }
    if spill_idx < 0 { spill_idx = vs.stack.len - 1; }
    vs_spill_prefix(a, vs, offsets, spill_idx + 1);
    let f2 = vs_find_free_xmm(vs, avoid_mask);
    var x = (if f2 >= 0 { f2 } else { 0 }) as! u8;
    if f2 < 0 {
        // Call arguments can hold every scratch register without being on the
        // virtual stack. Take a register that no local is pinned to.
        let busy = vs.xmm_live_mask | vs.xmm_pinned_mask | avoid_mask;
        for r in VS_XMM_PIN {
            if (busy & vs_reg_bit(r)) == 0 { x = r; break; }
        }
    }
    vs.xmm_live_mask |= vs_reg_bit(x);
    return x;
}

fn vs_detach_vlocal(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32) {
    let target_x = vs.vlocal_reg[idx];
    var i: i64 = 0;
    while i < vs.stack.len {
        let match_i = vs.stack[i].kind == VK_VLOCAL
            && (vs.stack[i].local_idx == idx || (target_x >= 0 && vs.vlocal_reg[vs.stack[i].local_idx] == target_x));
        if match_i {
            let x = vs_alloc_xmm(a, vs, offsets);
            var found: i64 = -1;
            for j in 0..vs.stack.len {
                if vs.stack[j].kind == VK_VLOCAL
                    && (vs.stack[j].local_idx == idx || (target_x >= 0 && vs.vlocal_reg[vs.stack[j].local_idx] == target_x)) {
                    found = j; break;
                }
            }
            if found < 0 { vs_free_xmm(vs, x); return; }
            let flid = vs.stack[found].local_idx;
            let xr = vs.vlocal_reg[flid];
            if xr >= 0 { x64_sse_op(a, 0x66, 0x6F, x, xr as! u8); }
            else {
                let cx = vs_vcache_find(vs, flid);
                if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, x, cx as! u8); }
                else { x64_movdqu_rm(a, x, RBP, vs_ldisp(vs, offsets, flid)); }
            }
            vs.stack[found] = VVal { kind: VK_XMM, reg: x, .. };
            i = found + 1;
        } else {
            i += 1;
        }
    }
}

fn vs_vlocal_below(vs: const X64VState&, idx: u32, below: i64) -> bool {
    let target_x = vs.vlocal_reg[idx];
    for i in 0..below {
        if vs.stack[i].kind == VK_VLOCAL
            && (vs.stack[i].local_idx == idx || (target_x >= 0 && vs.vlocal_reg[vs.stack[i].local_idx] == target_x)) {
            return true;
        }
    }
    return false;
}

fn vs_spill_xmm_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], at_ip: i64 = -1) {
    for k in 0..vs.pinned_vlocals.len {
        if at_ip >= 0 && (at_ip <= vs.vpin_first[k] || at_ip >= vs.vpin_last[k]) { continue; }
        let idx = vs.pinned_vlocals[k];
        let xr = vs.vlocal_reg[idx] as! u8;
        x64_movdqu_mr(a, RBP, vs_ldisp(vs, offsets, idx), xr);
    }
    for k in 0..vs.pinned_flocals.len {
        if at_ip >= 0 && (at_ip <= vs.fpin_first[k] || at_ip >= vs.fpin_last[k]) { continue; }
        let idx = vs.pinned_flocals[k];
        let fxr = vs.flocal_reg[idx] as! u8;
        x64_sse_op_rm(a, if vs.flocal_is64[idx] { 0xF2 } else { 0xF3 }, 0x11, fxr, RBP, vs_ldisp(vs, offsets, idx));
    }
}

fn vs_reload_xmm_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], at_ip: i64 = -1) {
    for k in 0..vs.pinned_vlocals.len {
        if at_ip >= 0 && (at_ip <= vs.vpin_first[k] || at_ip >= vs.vpin_last[k]) { continue; }
        let idx = vs.pinned_vlocals[k];
        let xr = vs.vlocal_reg[idx] as! u8;
        x64_movdqu_rm(a, xr, RBP, vs_ldisp(vs, offsets, idx));
    }
    for k in 0..vs.pinned_flocals.len {
        if at_ip >= 0 && (at_ip <= vs.fpin_first[k] || at_ip >= vs.fpin_last[k]) { continue; }
        let idx = vs.pinned_flocals[k];
        let fxr = vs.flocal_reg[idx] as! u8;
        x64_sse_op_rm(a, if vs.flocal_is64[idx] { 0xF2 } else { 0xF3 }, 0x10, fxr, RBP, vs_ldisp(vs, offsets, idx));
    }
}

fn vs_pop_vec_raw(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> VVal {
    if vs.stack.len > 0 { return vs.stack.pop(); }
    let x = vs_alloc_xmm(a, vs, offsets, avoid_mask);
    x64_movdqu_rm(a, x, RSP, 0);
    x64_add_ri(a, true, RSP, 16);
    return VVal { kind: VK_XMM, reg: x, .. };
}

fn vs_vec_to_writable(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, avoid_mask: u32 = 0) -> u8 {
    if v.kind == VK_XMM {
        if (avoid_mask & vs_reg_bit(v.reg)) == 0 { return v.reg; }
        let x = vs_alloc_xmm(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_sse_op(a, 0x66, 0x6F, x, v.reg);
        vs_free_xmm(vs, v.reg);
        return x;
    }
    let x = vs_alloc_xmm(a, vs, offsets, avoid_mask);
    let xr = vs.vlocal_reg[v.local_idx];
    if xr >= 0 { x64_sse_op(a, 0x66, 0x6F, x, xr as! u8); }
    else {
        let cx = vs_vcache_find(vs, v.local_idx);
        if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, x, cx as! u8); }
        else { x64_movdqu_rm(a, x, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
    }
    return x;
}

fn vs_vec_to_readonly(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, avoid_mask: u32 = 0) -> u8, bool {
    if v.kind == VK_XMM {
        if (avoid_mask & vs_reg_bit(v.reg)) == 0 { return v.reg, true; }
        let x = vs_alloc_xmm(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_sse_op(a, 0x66, 0x6F, x, v.reg);
        vs_free_xmm(vs, v.reg);
        return x, true;
    }
    let xr = vs.vlocal_reg[v.local_idx];
    if xr >= 0 && (avoid_mask & vs_reg_bit(xr as! u8)) == 0 {
        return xr as! u8, false;
    }
    let cx = if xr < 0 { vs_vcache_find(vs, v.local_idx) } else { -1 };
    if cx >= 0 && (avoid_mask & vs_reg_bit(cx as! u8)) == 0 {
        return cx as! u8, false;
    }
    let x = vs_alloc_xmm(a, vs, offsets, avoid_mask);
    if xr >= 0 { x64_sse_op(a, 0x66, 0x6F, x, xr as! u8); }
    else if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, x, cx as! u8); }
    else { x64_movdqu_rm(a, x, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
    return x, true;
}

fn vs_emit_sse_bin_vval(a: X64Asm&, vs: X64VState&, offsets: const i32[:], sse_op: u8, dst: u8, rhs: VVal, is38: bool = false) {
    let rx, own = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
    if is38 { x64_sse38_op(a, sse_op, dst, rx); }
    else { x64_sse_op(a, 0x66, sse_op, dst, rx); }
    if own { vs_free_xmm(vs, rx); }
}

fn vs_add_v128_rodata(a: X64Asm&, lo: u64, hi: u64) -> i64 {
    return x64_add_v128_rodata(a, lo, hi);
}

fn vs_free_vec_vval(vs: X64VState&, v: VVal) {
    if v.kind == VK_XMM { vs_free_xmm(vs, v.reg); }
}

fn vs_invert_xmm(a: X64Asm&, vs: X64VState&, offsets: const i32[:], dst: u8) {
    let ones = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
    x64_sse_op(a, 0x66, 0x76, ones, ones); // pcmpeqd ones, ones
    x64_sse_op(a, 0x66, 0xEF, dst, ones);  // pxor dst, ones
    vs_free_xmm(vs, ones);
}

fn vs_emit_vec_unpck(a: X64Asm&, vs: X64VState&, offsets: const i32[:], lhs: VVal, rhs: VVal, swap: bool, op: u8) -> u8 {
    if !swap {
        let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
        let dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
        let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
        x64_sse_op(a, 0x66, op, dst, rx);
        if rown { vs_free_xmm(vs, rx); }
        return dst;
    }
    let lm = if lhs.kind == VK_XMM { vs_reg_bit(lhs.reg) } else { 0 };
    let dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
    let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
    x64_sse_op(a, 0x66, op, dst, lx);
    if lown { vs_free_xmm(vs, lx); }
    return dst;
}

fn vs_vec_aliases_xmm(vs: const X64VState&, v: VVal, x: u8) -> bool {
    return v.kind == VK_VLOCAL && vs.vlocal_reg[v.local_idx] == (x as i8);
}

fn vs_load_vec_into(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, dx: u8) {
    if v.kind == VK_XMM {
        if v.reg != dx { x64_sse_op(a, 0x66, 0x6F, dx, v.reg); }
        vs_free_xmm(vs, v.reg);
        return;
    }
    let xr = vs.vlocal_reg[v.local_idx];
    if xr >= 0 {
        if (xr as! u8) != dx { x64_sse_op(a, 0x66, 0x6F, dx, xr as! u8); }
    } else {
        let cx = vs_vcache_find(vs, v.local_idx);
        if cx >= 0 {
            if (cx as! u8) != dx { x64_sse_op(a, 0x66, 0x6F, dx, cx as! u8); }
        } else {
            x64_movdqu_rm(a, dx, RBP, vs_ldisp(vs, offsets, v.local_idx));
        }
    }
}

fn vs_pinned_set_target(vs: const X64VState&, m: const wdec::Module&, next_ip: i64, ins_end: i64, offsets: const i32[:]) -> i8 {
    if next_ip >= ins_end || m.insns[next_ip].opcode != 0x21 { return -1; }
    let lid = m.insns[next_ip].a;
    if (lid as i32) == vs.vpair_loc { return -1; }
    if !vs_is_v128_local(offsets, lid) || vs.vlocal_reg[lid] < 0 { return -1; }
    if vs_vlocal_below(vs, lid, vs.stack.len) { return -1; }
    return vs.vlocal_reg[lid];
}

fn vs_emit_shuffle(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    lo: u64,
    hi: u64,
    rhs_implicit_zero: bool = false,
    m_opt: const wdec::Module&? = null,
    next_ip: i64 = 0,
    ins_end: i64 = 0,
) -> bool {
    var rhs = VVal { kind: VK_XMM, reg: 0, is64: true, .. };
    var rm0: u32 = 0;
    if !rhs_implicit_zero {
        rhs = vs_pop_vec_raw(a, vs, offsets);
        if rhs.kind == VK_XMM { rm0 = vs_reg_bit(rhs.reg); }
    }
    let lhs = vs_pop_vec_raw(a, vs, offsets, rm0);
    var pin_dst: i8 = -1;
    let mp = m_opt;
    if mp { pin_dst = vs_pinned_set_target(vs, mp, next_ip, ins_end, offsets); }
    var lanes: u8[16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    for j in 0..16 {
        let word = if j < 8 { lo } else { hi };
        lanes[j] = ((word >> (8 * (j & 7))) & 31) as! u8;
    }
    // Same-local shuffle(x, x, lanes) normalizes into a single-source shuffle.
    if !rhs_implicit_zero && lhs.kind == VK_VLOCAL && rhs.kind == VK_VLOCAL && lhs.local_idx == rhs.local_idx {
        for j in 0..16 { lanes[j] &= 15; }
    }
    let lhs_zero = lhs.kind == VK_XMM && lhs.is64;
    let rhs_zero = rhs_implicit_zero || (rhs.kind == VK_XMM && rhs.is64);
    var uses_a = false;
    var uses_b = false;
    for j in 0..16 {
        if lanes[j] < 16 { uses_a = true; } else { uses_b = true; }
    }
    let eff_a = uses_a && !lhs_zero;
    let eff_b = uses_b && !rhs_zero;
    if !eff_a && !eff_b {
        vs_free_vec_vval(vs, lhs);
        if !rhs_implicit_zero { vs_free_vec_vval(vs, rhs); }
        if pin_dst >= 0 {
            let dx = pin_dst as! u8;
            x64_sse_op(a, 0x66, 0xEF, dx, dx);
            return true;
        }
        let dst = vs_alloc_xmm(a, vs, offsets);
        x64_sse_op(a, 0x66, 0xEF, dst, dst);
        vs.stack.push(VVal { kind: VK_XMM, reg: dst, is64: true, .. });
        return false;
    }

    // 0. Identity moves
    var id_a = true;
    var id_b = !rhs_implicit_zero;
    for j in 0..16 {
        if lanes[j] != (j as! u8) { id_a = false; }
        if lanes[j] != ((j + 16) as! u8) { id_b = false; }
    }
    if id_a {
        if !rhs_implicit_zero { vs_free_vec_vval(vs, rhs); }
        if pin_dst >= 0 { vs_load_vec_into(a, vs, offsets, lhs, pin_dst as! u8); return true; }
        vs.stack.push(lhs);
        return false;
    }
    if id_b {
        vs_free_vec_vval(vs, lhs);
        if pin_dst >= 0 { vs_load_vec_into(a, vs, offsets, rhs, pin_dst as! u8); return true; }
        vs.stack.push(rhs);
        return false;
    }

    // 1. Byte shifts (psrldq / pslldq) and zero-extensions (pmovzx*) when one operand is known-zero
    if (rhs_zero && eff_a) || (lhs_zero && eff_b) {
        let live = if eff_a { lhs } else { rhs };
        let dead = if eff_a { rhs } else { lhs };
        let dead_real = if eff_a { !rhs_implicit_zero } else { true };
        let base: u8 = if eff_a { 0 } else { 16 };
        let z_lo: u8 = if eff_a { 16 } else { 0 };
        let z_hi: u8 = if eff_a { 32 } else { 16 };
        if lanes[0] > base && lanes[0] < base + 16 {
            let k = lanes[0] - base;
            var ok_shr = true;
            for j in 0..16 {
                if j < 16 - (k as i64) {
                    if lanes[j] != base + k + (j as! u8) { ok_shr = false; break; }
                } else if lanes[j] < z_lo || lanes[j] >= z_hi {
                    ok_shr = false; break;
                }
            }
            if ok_shr {
                if dead_real { vs_free_vec_vval(vs, dead); }
                if pin_dst >= 0 {
                    let dx = pin_dst as! u8;
                    vs_load_vec_into(a, vs, offsets, live, dx);
                    x64_sse_shift_imm(a, 0x73, 3, dx, k);
                    return true;
                }
                let dst = vs_vec_to_writable(a, vs, offsets, live);
                x64_sse_shift_imm(a, 0x73, 3, dst, k); // psrldq
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return false;
            }
        }
        var lead_z: i64 = 0;
        while lead_z < 16 && lanes[lead_z] >= z_lo && lanes[lead_z] < z_hi { lead_z += 1; }
        if lead_z >= 1 && lead_z <= 15 {
            var ok_shl = true;
            for j in lead_z..16 {
                if lanes[j] != base + ((j - lead_z) as! u8) { ok_shl = false; break; }
            }
            if ok_shl {
                if dead_real { vs_free_vec_vval(vs, dead); }
                if pin_dst >= 0 {
                    let dx = pin_dst as! u8;
                    vs_load_vec_into(a, vs, offsets, live, dx);
                    x64_sse_shift_imm(a, 0x73, 7, dx, lead_z as! u8);
                    return true;
                }
                let dst = vs_vec_to_writable(a, vs, offsets, live);
                x64_sse_shift_imm(a, 0x73, 7, dst, lead_z as! u8); // pslldq
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return false;
            }
        }
        var ok_bw = true;
        for k in 0..8 {
            if lanes[2 * k] != base + (k as! u8) || lanes[2 * k + 1] < z_lo || lanes[2 * k + 1] >= z_hi {
                ok_bw = false; break;
            }
        }
        var ok_wd = !ok_bw;
        if ok_wd {
            for k in 0..4 {
                if lanes[4 * k] != base + ((2 * k) as! u8) || lanes[4 * k + 1] != base + ((2 * k + 1) as! u8)
                    || lanes[4 * k + 2] < z_lo || lanes[4 * k + 2] >= z_hi
                    || lanes[4 * k + 3] < z_lo || lanes[4 * k + 3] >= z_hi {
                    ok_wd = false; break;
                }
            }
        }
        var ok_dq = !ok_bw && !ok_wd;
        if ok_dq {
            for k in 0..2 {
                for b in 0..4 {
                    if lanes[8 * k + b] != base + ((4 * k + b) as! u8) { ok_dq = false; break; }
                    if lanes[8 * k + 4 + b] < z_lo || lanes[8 * k + 4 + b] >= z_hi { ok_dq = false; break; }
                }
            }
        }
        if ok_bw || ok_wd || ok_dq {
            let zop: u8 = if ok_bw { 0x30 } else if ok_wd { 0x33 } else { 0x35 };
            if dead_real { vs_free_vec_vval(vs, dead); }
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, live);
            if pin_dst >= 0 {
                x64_sse38_op(a, zop, pin_dst as! u8, sx);
                if sown { vs_free_xmm(vs, sx); }
                return true;
            }
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_sse38_op(a, zop, dst, sx);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
    }

    // 2. 32-bit lane-aligned patterns (pshufd, punpck*dq, shufps)
    var is_u32 = true;
    for k in 0..4 {
        let b0 = lanes[4 * k];
        if (b0 & 3) != 0 || lanes[4 * k + 1] != b0 + 1 || lanes[4 * k + 2] != b0 + 2 || lanes[4 * k + 3] != b0 + 3 {
            is_u32 = false; break;
        }
    }
    if is_u32 {
        let d0 = lanes[0] >> 2;
        let d1 = lanes[4] >> 2;
        let d2 = lanes[8] >> 2;
        let d3 = lanes[12] >> 2;
        if d0 < 4 && d1 < 4 && d2 < 4 && d3 < 4 {
            let imm = d0 | (d1 << 2) | (d2 << 4) | (d3 << 6);
            if !rhs_implicit_zero { vs_free_vec_vval(vs, rhs); }
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, lhs);
            if pin_dst >= 0 {
                x64_pshufd(a, pin_dst as! u8, sx, imm);
                if sown { vs_free_xmm(vs, sx); }
                return true;
            }
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_pshufd(a, dst, sx, imm);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
        if !rhs_implicit_zero && d0 >= 4 && d1 >= 4 && d2 >= 4 && d3 >= 4 {
            let imm = (d0 - 4) | ((d1 - 4) << 2) | ((d2 - 4) << 4) | ((d3 - 4) << 6);
            vs_free_vec_vval(vs, lhs);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, rhs);
            if pin_dst >= 0 {
                x64_pshufd(a, pin_dst as! u8, sx, imm);
                if sown { vs_free_xmm(vs, sx); }
                return true;
            }
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_pshufd(a, dst, sx, imm);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
        if !rhs_implicit_zero {
            var uop: u8 = 0;
            var uswap = false;
            if d0 == 0 && d1 == 4 && d2 == 1 && d3 == 5 { uop = 0x62; }
            else if d0 == 4 && d1 == 0 && d2 == 5 && d3 == 1 { uop = 0x62; uswap = true; }
            else if d0 == 2 && d1 == 6 && d2 == 3 && d3 == 7 { uop = 0x6A; }
            else if d0 == 6 && d1 == 2 && d2 == 7 && d3 == 3 { uop = 0x6A; uswap = true; }
            else if d0 == 0 && d1 == 1 && d2 == 4 && d3 == 5 { uop = 0x6C; }
            else if d0 == 4 && d1 == 5 && d2 == 0 && d3 == 1 { uop = 0x6C; uswap = true; }
            else if d0 == 2 && d1 == 3 && d2 == 6 && d3 == 7 { uop = 0x6D; }
            else if d0 == 6 && d1 == 7 && d2 == 2 && d3 == 3 { uop = 0x6D; uswap = true; }
            if uop != 0 {
                let op1 = if uswap { rhs } else { lhs };
                let op2 = if uswap { lhs } else { rhs };
                if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, op2, pin_dst as! u8) {
                    let dx = pin_dst as! u8;
                    vs_load_vec_into(a, vs, offsets, op1, dx);
                    let r2, own2 = vs_vec_to_readonly(a, vs, offsets, op2);
                    x64_sse_op(a, 0x66, uop, dx, r2);
                    if own2 { vs_free_xmm(vs, r2); }
                    return true;
                }
                let dst = vs_emit_vec_unpck(a, vs, offsets, lhs, rhs, uswap, uop);
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return false;
            }
            if d0 < 4 && d1 < 4 && d2 >= 4 && d3 >= 4 {
                let imm = d0 | (d1 << 2) | ((d2 - 4) << 4) | ((d3 - 4) << 6);
                if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, rhs, pin_dst as! u8) {
                    let dx = pin_dst as! u8;
                    vs_load_vec_into(a, vs, offsets, lhs, dx);
                    let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs);
                    x64_shufps(a, dx, rx, imm);
                    if rown { vs_free_xmm(vs, rx); }
                    return true;
                }
                let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
                let dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
                x64_shufps(a, dst, rx, imm);
                if rown { vs_free_xmm(vs, rx); }
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return false;
            }
            if d0 >= 4 && d1 >= 4 && d2 < 4 && d3 < 4 {
                let imm = (d0 - 4) | ((d1 - 4) << 2) | (d2 << 4) | (d3 << 6);
                if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, lhs, pin_dst as! u8) {
                    let dx = pin_dst as! u8;
                    vs_load_vec_into(a, vs, offsets, rhs, dx);
                    let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs);
                    x64_shufps(a, dx, lx, imm);
                    if lown { vs_free_xmm(vs, lx); }
                    return true;
                }
                let lm = if lhs.kind == VK_XMM { vs_reg_bit(lhs.reg) } else { 0 };
                let dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
                let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
                x64_shufps(a, dst, lx, imm);
                if lown { vs_free_xmm(vs, lx); }
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return false;
            }
        }
    }

    // 3. Contiguous 16-byte slide / rotate (palignr)
    let start = lanes[0];
    if start > 0 && start < 16 {
        var slide_ab = !rhs_implicit_zero;
        var rot_a = true;
        for j in 0..16 {
            if lanes[j] != start + (j as! u8) { slide_ab = false; }
            if lanes[j] != ((start + (j as! u8)) & 15) { rot_a = false; }
        }
        if slide_ab {
            if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, lhs, pin_dst as! u8) {
                let dx = pin_dst as! u8;
                vs_load_vec_into(a, vs, offsets, rhs, dx);
                let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs);
                x64_sse3a_op_imm(a, 0x0F, dx, lx, start);
                if lown { vs_free_xmm(vs, lx); }
                return true;
            }
            let lm = if lhs.kind == VK_XMM { vs_reg_bit(lhs.reg) } else { 0 };
            let dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
            let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
            x64_sse3a_op_imm(a, 0x0F, dst, lx, start);
            if lown { vs_free_xmm(vs, lx); }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
        if rot_a {
            if !rhs_implicit_zero { vs_free_vec_vval(vs, rhs); }
            if pin_dst >= 0 {
                let dx = pin_dst as! u8;
                vs_load_vec_into(a, vs, offsets, lhs, dx);
                x64_sse3a_op_imm(a, 0x0F, dx, dx, start);
                return true;
            }
            let dst = vs_vec_to_writable(a, vs, offsets, lhs);
            x64_sse3a_op_imm(a, 0x0F, dst, dst, start);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
    } else if !rhs_implicit_zero && start > 16 {
        let imm = start - 16;
        var slide_ba = true;
        var rot_b = true;
        for j in 0..16 {
            if lanes[j] != ((start + (j as! u8)) & 31) { slide_ba = false; }
            if lanes[j] != (16 + ((imm + (j as! u8)) & 15)) { rot_b = false; }
        }
        if slide_ba {
            if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, rhs, pin_dst as! u8) {
                let dx = pin_dst as! u8;
                vs_load_vec_into(a, vs, offsets, lhs, dx);
                let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs);
                x64_sse3a_op_imm(a, 0x0F, dx, rx, imm);
                if rown { vs_free_xmm(vs, rx); }
                return true;
            }
            let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
            let dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
            let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
            x64_sse3a_op_imm(a, 0x0F, dst, rx, imm);
            if rown { vs_free_xmm(vs, rx); }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
        if rot_b {
            vs_free_vec_vval(vs, lhs);
            if pin_dst >= 0 {
                let dx = pin_dst as! u8;
                vs_load_vec_into(a, vs, offsets, rhs, dx);
                x64_sse3a_op_imm(a, 0x0F, dx, dx, imm);
                return true;
            }
            let dst = vs_vec_to_writable(a, vs, offsets, rhs);
            x64_sse3a_op_imm(a, 0x0F, dst, dst, imm);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return false;
        }
    }

    // 4. Exact byte / word interleaves (punpcklbw / hbw / lwd / hwd)
    if !rhs_implicit_zero {
        for half in 0..2 {
            let lo_off: u8 = (half * 8) as! u8;
            for sw in 0..2 {
                let swap = sw == 1;
                var ok_b = true;
                for k in 0..8 {
                    let x = lo_off + (k as! u8);
                    let e0 = if swap { x + 16 } else { x };
                    let e1 = if swap { x } else { x + 16 };
                    if lanes[2 * k] != e0 || lanes[2 * k + 1] != e1 { ok_b = false; break; }
                }
                if ok_b {
                    let uop: u8 = if half == 0 { 0x60 } else { 0x68 };
                    let op1 = if swap { rhs } else { lhs };
                    let op2 = if swap { lhs } else { rhs };
                    if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, op2, pin_dst as! u8) {
                        let dx = pin_dst as! u8;
                        vs_load_vec_into(a, vs, offsets, op1, dx);
                        let r2, own2 = vs_vec_to_readonly(a, vs, offsets, op2);
                        x64_sse_op(a, 0x66, uop, dx, r2);
                        if own2 { vs_free_xmm(vs, r2); }
                        return true;
                    }
                    let dst = vs_emit_vec_unpck(a, vs, offsets, lhs, rhs, swap, uop);
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                    return false;
                }
                var ok_w = true;
                for k in 0..4 {
                    let x = lo_off + ((2 * k) as! u8);
                    let e0 = if swap { x + 16 } else { x };
                    let e1 = if swap { x } else { x + 16 };
                    if lanes[4 * k] != e0 || lanes[4 * k + 1] != e0 + 1
                        || lanes[4 * k + 2] != e1 || lanes[4 * k + 3] != e1 + 1 { ok_w = false; break; }
                }
                if ok_w {
                    let uop: u8 = if half == 0 { 0x61 } else { 0x69 };
                    let op1 = if swap { rhs } else { lhs };
                    let op2 = if swap { lhs } else { rhs };
                    if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, op2, pin_dst as! u8) {
                        let dx = pin_dst as! u8;
                        vs_load_vec_into(a, vs, offsets, op1, dx);
                        let r2, own2 = vs_vec_to_readonly(a, vs, offsets, op2);
                        x64_sse_op(a, 0x66, uop, dx, r2);
                        if own2 { vs_free_xmm(vs, r2); }
                        return true;
                    }
                    let dst = vs_emit_vec_unpck(a, vs, offsets, lhs, rhs, swap, uop);
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                    return false;
                }
            }
        }
    }

    // 5. General byte shuffle (micro-fused 16-byte aligned pshufb dst, [rip + mask])
    var ma_lo: u64 = 0x8080808080808080;
    var ma_hi: u64 = 0x8080808080808080;
    var mb_lo: u64 = 0x8080808080808080;
    var mb_hi: u64 = 0x8080808080808080;
    for j in 0..16 {
        let idx = lanes[j] as u64;
        let shift = 8 * (j & 7);
        let clr: u64 = ~((0xFF as u64) << shift);
        if idx < 16 {
            if j < 8 { ma_lo = (ma_lo & clr) | (idx << shift); }
            else { ma_hi = (ma_hi & clr) | (idx << shift); }
        } else {
            let bi = idx - 16;
            if j < 8 { mb_lo = (mb_lo & clr) | (bi << shift); }
            else { mb_hi = (mb_hi & clr) | (bi << shift); }
        }
    }
    if !eff_b {
        if !rhs_implicit_zero { vs_free_vec_vval(vs, rhs); }
        let ro_a = x64_add_v128_rodata(a, ma_lo, ma_hi);
        if pin_dst >= 0 {
            let dx = pin_dst as! u8;
            vs_load_vec_into(a, vs, offsets, lhs, dx);
            x64_sse38_rip(a, 0x00, dx, ro_a);
            return true;
        }
        let dst = vs_vec_to_writable(a, vs, offsets, lhs);
        x64_sse38_rip(a, 0x00, dst, ro_a);
        vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
        return false;
    }
    if !eff_a {
        vs_free_vec_vval(vs, lhs);
        let ro_b = x64_add_v128_rodata(a, mb_lo, mb_hi);
        if pin_dst >= 0 {
            let dx = pin_dst as! u8;
            vs_load_vec_into(a, vs, offsets, rhs, dx);
            x64_sse38_rip(a, 0x00, dx, ro_b);
            return true;
        }
        let dst = vs_vec_to_writable(a, vs, offsets, rhs);
        x64_sse38_rip(a, 0x00, dst, ro_b);
        vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
        return false;
    }
    let ro_a = x64_add_v128_rodata(a, ma_lo, ma_hi);
    let ro_b = x64_add_v128_rodata(a, mb_lo, mb_hi);
    if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, rhs, pin_dst as! u8) {
        let dx = pin_dst as! u8;
        vs_load_vec_into(a, vs, offsets, lhs, dx);
        x64_sse38_rip(a, 0x00, dx, ro_a);
        let db = vs_vec_to_writable(a, vs, offsets, rhs);
        x64_sse38_rip(a, 0x00, db, ro_b);
        x64_sse_op(a, 0x66, 0xEB, dx, db);
        vs_free_xmm(vs, db);
        return true;
    }
    if pin_dst >= 0 && !vs_vec_aliases_xmm(vs, lhs, pin_dst as! u8) {
        let dx = pin_dst as! u8;
        vs_load_vec_into(a, vs, offsets, rhs, dx);
        x64_sse38_rip(a, 0x00, dx, ro_b);
        let da = vs_vec_to_writable(a, vs, offsets, lhs);
        x64_sse38_rip(a, 0x00, da, ro_a);
        x64_sse_op(a, 0x66, 0xEB, dx, da);
        vs_free_xmm(vs, da);
        return true;
    }
    let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
    let da = vs_vec_to_writable(a, vs, offsets, lhs, rm);
    let db = vs_vec_to_writable(a, vs, offsets, rhs, vs_reg_bit(da));
    x64_sse38_rip(a, 0x00, da, ro_a);
    x64_sse38_rip(a, 0x00, db, ro_b);
    x64_sse_op(a, 0x66, 0xEB, da, db); // por da, db
    vs_free_xmm(vs, db);
    vs.stack.push(VVal { kind: VK_XMM, reg: da, .. });
    return false;
}

fn vs_emit_swizzle(a: X64Asm&, vs: X64VState&, offsets: const i32[:]) {
    let idx = vs_pop_vec_raw(a, vs, offsets);
    let im = if idx.kind == VK_XMM { vs_reg_bit(idx.reg) } else { 0 };
    let tbl = vs_pop_vec_raw(a, vs, offsets, im);
    let dst = vs_vec_to_writable(a, vs, offsets, tbl, im);
    let ix = vs_vec_to_writable(a, vs, offsets, idx, vs_reg_bit(dst));
    x64_sse_rip(a, 0xDC, ix, x64_add_v128_rodata(a, 0x7070707070707070, 0x7070707070707070)); // paddusb ix, [rip+0x70]
    x64_sse38_op(a, 0x00, dst, ix); // pshufb dst, ix
    vs_free_xmm(vs, ix);
    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
}

fn vs_emit_bitselect(a: X64Asm&, vs: X64VState&, offsets: const i32[:]) {
    let c = vs_pop_vec_raw(a, vs, offsets);
    let cm = if c.kind == VK_XMM { vs_reg_bit(c.reg) } else { 0 };
    let b = vs_pop_vec_raw(a, vs, offsets, cm);
    let bm = if b.kind == VK_XMM { vs_reg_bit(b.reg) } else { 0 };
    let va = vs_pop_vec_raw(a, vs, offsets, cm | bm);
    // ((a ^ b) & c) ^ b
    let dst = vs_vec_to_writable(a, vs, offsets, va, cm | bm);
    let bx, bown = vs_vec_to_readonly(a, vs, offsets, b, cm | vs_reg_bit(dst));
    let cx, cown = vs_vec_to_readonly(a, vs, offsets, c, vs_reg_bit(dst) | vs_reg_bit(bx));
    x64_bitselect(a,dst,bx,cx);
    if cown { vs_free_xmm(vs, cx); }
    if bown { vs_free_xmm(vs, bx); }
    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
}

fn vs_emit_vec_cmp(a: X64Asm&, vs: X64VState&, offsets: const i32[:], sub: u16) {
    let rhs = vs_pop_vec_raw(a, vs, offsets);
    let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
    let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
    let lm = if lhs.kind == VK_XMM { vs_reg_bit(lhs.reg) } else { 0 };
    var dst: u8 = 0;
    if sub <= 64 {
        let size = ((sub - 35) / 10) as u8;
        let pred = (sub - 35) % 10;
        if pred <= 1 {
            if rhs.kind == VK_XMM && lhs.kind != VK_XMM {
                dst = rhs.reg;
                vs_emit_sse_bin_vval(a, vs, offsets, 0x74 + size, dst, lhs);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x74 + size, dst, rhs);
            }
            if pred == 1 { vs_invert_xmm(a, vs, offsets, dst); }
        } else if (pred & 1) == 0 {
            let swap = pred == 2 || pred == 8;
            if swap {
                dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x64 + size, dst, lhs);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x64 + size, dst, rhs);
            }
            if pred >= 6 { vs_invert_xmm(a, vs, offsets, dst); }
        } else {
            let use_max = pred == 3 || pred == 9;
            dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
            let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
            if size == 0 { x64_sse_op(a, 0x66, if use_max { 0xDE } else { 0xDA }, dst, lx); }
            else if size == 1 { x64_sse38_op(a, if use_max { 0x3E } else { 0x3A }, dst, lx); }
            else { x64_sse38_op(a, if use_max { 0x3F } else { 0x3B }, dst, lx); }
            x64_sse_op(a, 0x66, 0x74 + size, dst, lx);
            if lown { vs_free_xmm(vs, lx); }
            if pred == 3 || pred == 5 { vs_invert_xmm(a, vs, offsets, dst); }
        }
    } else if sub <= 76 {
        let prefix: u8 = if sub >= 71 { 0x66 } else { 0 };
        let pred = (sub - 65) % 6;
        let imms: u8[6] = [0, 4, 1, 1, 2, 2];
        if pred == 3 || pred == 5 {
            dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
            let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
            x64_sse_op(a, prefix, 0xC2, dst, lx);
            a.code.push(imms[pred]);
            if lown { vs_free_xmm(vs, lx); }
        } else {
            dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
            let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
            x64_sse_op(a, prefix, 0xC2, dst, rx);
            a.code.push(imms[pred]);
            if rown { vs_free_xmm(vs, rx); }
        }
    } else {
        // i64x2 comparisons (214..219): pcmpeqq (0x29) / pcmpgtq (0x37)
        let pred = sub - 214;
        if pred <= 1 {
            if rhs.kind == VK_XMM && lhs.kind != VK_XMM {
                dst = rhs.reg;
                vs_emit_sse_bin_vval(a, vs, offsets, 0x29, dst, lhs, true);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x29, dst, rhs, true);
            }
            if pred == 1 { vs_invert_xmm(a, vs, offsets, dst); }
        } else {
            let swap = pred == 2 || pred == 5;
            if swap {
                dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x37, dst, lhs, true);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x37, dst, rhs, true);
            }
            if pred >= 4 { vs_invert_xmm(a, vs, offsets, dst); }
        }
    }
    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
}

fn vs_emit_vec_shift(a: X64Asm&, vs: X64VState&, offsets: const i32[:], sub: u16) {
    let amt = vs_pop_raw(a, vs, offsets);
    let vec = vs_pop_vec_raw(a, vs, offsets);
    if sub <= 109 {
        let k = (amt.imm & 7) as! u8;
        if k == 0 {
            vs.stack.push(vec);
            return;
        }
        var dst = vs_vec_to_writable(a, vs, offsets, vec);
        if sub == 107 || sub == 109 {
            x64_sse_shift_imm(a, 0x71, if sub == 107 { 6 } else { 2 }, dst, k);
            let mb: u64 = if sub == 107 { ((0xFF << k) & 0xFF) as u64 } else { (0xFF >> k) as u64 };
            let m = mb * 0x0101010101010101;
            x64_sse_rip(a, 0xDB, dst, x64_add_v128_rodata(a, m, m));
        } else {
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
            x64_sse_op(a, 0x66, 0x6F, tmp, dst);
            x64_sse_op(a, 0x66, 0x60, tmp, dst);
            x64_sse_shift_imm(a, 0x71, 4, tmp, (8 + k) as! u8);
            x64_sse_op(a, 0x66, 0x68, dst, dst);
            x64_sse_shift_imm(a, 0x71, 4, dst, (8 + k) as! u8);
            x64_sse_op(a, 0x66, 0x63, tmp, dst);
            vs_free_xmm(vs, dst);
            dst = tmp;
        }
        vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
        return;
    }
    let is16 = sub <= 141;
    let is32 = sub >= 171 && sub <= 173;
    let mask_c: i32 = if is16 { 15 } else if is32 { 31 } else { 63 };
    let kind = ((sub - 96) % 32) - 11; // 0=shl, 1=shr_s, 2=shr_u
    if amt.kind == VK_IMM {
        let k = (amt.imm & (mask_c as u64)) as! u8;
        if k == 0 {
            vs.stack.push(vec);
            return;
        }
        let sh_op: u8 = if is16 { 0x71 } else if is32 { 0x72 } else { 0x73 };
        let ext: u8 = if kind == 0 { 6 } else if kind == 1 { 4 } else { 2 };
        if a.isa >= 3 && vs.flocal_pinned_mask == 0 && vec.kind == VK_VLOCAL {
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, vec);
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_vex_shift_imm(a, sh_op, ext, dst, sx, k);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return;
        }
        let dst = vs_vec_to_writable(a, vs, offsets, vec);
        x64_sse_shift_imm(a, sh_op, ext, dst, k);
        vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
        return;
    }
    let cr = vs_vval_to_writable(a, vs, offsets, amt, false);
    x64_alu_ri(a, false, 4, cr, mask_c);
    let dst = vs_vec_to_writable(a, vs, offsets, vec);
    let cnt_x = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
    x64_movd_xmm_gpr(a, cnt_x, cr);
    vs_free_reg(vs, cr);
    let base_op: u8 = if kind == 0 { 0xF0 } else if kind == 1 { 0xE0 } else { 0xD0 };
    let reg_op: u8 = base_op + (if is16 { 1 } else if is32 { 2 } else { 3 });
    x64_sse_op(a, 0x66, reg_op, dst, cnt_x);
    vs_free_xmm(vs, cnt_x);
    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
}

fn vs_emit_extra_bounds(a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    memory64: bool, offset: u64, width: u64, areg: u8, extra_off: i32, avoid_mask: u32, trap_lbl: i64) {
    let sum = offset + width;
    if offset == 0 && width == 1 {
        x64_alu_rm(a, true, 0x3B, areg, R15, extra_off + 8);
        x64_jcc(a, CC_AE, trap_lbl);
        return;
    }
    let tmp = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(areg));
    if !memory64 {
        x64_lea_disp(a, tmp, areg, sum as! i32);
        x64_alu_rm(a, true, 0x3B, tmp, R15, extra_off + 8);
        x64_jcc(a, CC_A, trap_lbl);
    } else {
        x64_mov_rm(a, true, tmp, R15, extra_off + 8);
        x64_sub_ri(a, true, tmp, sum as! i32);
        x64_jcc(a, CC_B, trap_lbl);
        x64_cmp_rr(a, true, areg, tmp);
        x64_jcc(a, CC_A, trap_lbl);
    }
    vs_free_reg(vs, tmp);
}

// Reload caller-saved pinned locals after a call or clobbering helper.
fn vs_reload_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], include_rbx: bool = false) {
    if include_rbx {
        for i in 0..vs.local_reg.len {
            let r = vs.local_reg[i];
            if r >= 0 { x64_mov_rm(a, !vs.reg_is_i32[r], r as! u8, RBP, vs_ldisp(vs, offsets, i as u32)); }
        }
        return;
    }
    for idx in vs.pinned_locals {
        let r = vs.local_reg[idx] as! u8;
        if r == RBX { continue; }
        x64_mov_rm(a, !vs.reg_is_i32[r], r, RBP, vs_ldisp(vs, offsets, idx));
    }
}

// Obtain a zero-extended 32-bit memory address in a register (zero-copy for zext32 regs, i32 pinned locals, and zext32 gp_cache!).
fn vs_addr32_to_reg(a: X64Asm&, vs: X64VState&, offsets: const i32[:], addr: VVal, avoid_mask: u32 = 0) -> u8, bool {
    if addr.kind == VK_REG && addr.zext32 && (avoid_mask & vs_reg_bit(addr.reg)) == 0 {
        return addr.reg, true;
    }
    if addr.kind == VK_LOCAL {
        let lr = vs.local_reg[addr.local_idx];
        if lr >= 0 && vs.local_is_32[addr.local_idx] && (avoid_mask & vs_reg_bit(lr as! u8)) == 0 {
            return lr as! u8, false;
        }
        if lr < 0 {
            let cr = vs_gpcache_find(vs, addr.local_idx, avoid_mask);
            if cr >= 0 && vs.gp_zext32[cr] {
                let ur = cr as! u8;
                if (vs.live_mask & vs_reg_bit(ur)) == 0 {
                    vs.live_mask |= vs_reg_bit(ur);
                    return ur, true;
                }
                return ur, false;
            }
        }
    }
    let r = vs_vval_to_writable(a, vs, offsets, addr, false, avoid_mask);
    if addr.kind == VK_REG && !addr.zext32 && r == addr.reg {
        x64_mov_rr(a, false, r, r);
    }
    return r, true;
}

// Check if m.insns[next_ip] is a live local.set/local.tee to a pinned scalar local not aliased below on vs.stack.
fn vs_peek_pinned_dest(vs: const X64VState&, m: const wdec::Module&, next_ip: i64, ins_end: i64, offsets: const i32[:]) -> i8, u32, bool {
    if next_ip >= ins_end { return -1, 0, false; }
    let nins = m.insns[next_ip];
    if nins.opcode != 0x21 && nins.opcode != 0x22 { return -1, 0, false; }
    let lid = nins.a;
    if !vs_is_scalar_local(offsets, lid) || vs.local_forward[lid] { return -1, 0, false; }
    let lr = vs.local_reg[lid];
    if lr < 0 { return -1, 0, false; }
    if (vs_insn_live(vs, next_ip) & (IL_DEAD_DEF | IL_BLOCK_RES)) != 0 { return -1, 0, false; }
    if next_ip + 1 < ins_end && m.insns[next_ip + 1].opcode == 0x20 && m.insns[next_ip + 1].a == lid
        && (vs_insn_live(vs, next_ip + 1) & IL_LAST_USE) != 0 {
        return -1, 0, false;
    }
    if nins.opcode == 0x21 && next_ip + 3 < ins_end
        && m.insns[next_ip + 1].opcode == 0x0C && m.insns[next_ip + 1].a == 0
        && m.insns[next_ip + 2].opcode == 0x0B
        && m.insns[next_ip + 3].opcode == 0x20 && m.insns[next_ip + 3].a == lid
        && (vs_insn_live(vs, next_ip + 3) & IL_LAST_USE) != 0 {
        return -1, 0, false;
    }
    if vs_local_below(vs, lid, vs.stack.len) { return -1, 0, false; }
    return lr, lid, nins.opcode == 0x22;
}

// Pop top VVal into a WRITABLE scratch register (caller owns its bit in live_mask and must free or push it).
fn vs_pop_writable(a: X64Asm&, vs: X64VState&, offsets: const i32[:], w64: bool, avoid_mask: u32 = 0) -> u8 {
    if vs.stack.len == 0 {
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        x64_pop(a, r);
        return r;
    }
    let v = vs.stack.pop();
    if v.kind == VK_REG {
        if (avoid_mask & vs_reg_bit(v.reg)) == 0 {
            vs_gpcache_evict_reg(a, vs, offsets, v.reg);
            return v.reg;
        }
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_mov_rr(a, w64, r, v.reg);
        vs_free_reg(vs, v.reg);
        return r;
    }
    if v.kind == VK_F32 || v.kind == VK_F64 {
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        if v.kind == VK_F64 { x64_movq_gpr_xmm(a, r, v.reg); }
        else { x64_movd_gpr_xmm(a, r, v.reg); }
        vs_free_xmm(vs, v.reg);
        return r;
    }
    let flr = if vs.flocal_pinned_mask != 0 && v.kind == VK_LOCAL && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
    if flr >= 0 {
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, r, flr as! u8); }
        else { x64_movd_gpr_xmm(a, r, flr as! u8); }
        return r;
    }
    let cr = if vs.gp_cache_dirty && v.kind == VK_LOCAL && vs.local_reg[v.local_idx] < 0 { vs_gpcache_find(vs, v.local_idx, 0) } else { -1 };
    let cr_mask: u32 = if cr >= 0 && ((avoid_mask | vs.pinned_mask | vs_reg_bit(cr as! u8)) & 0x0887) != 0x0887 { vs_reg_bit(cr as! u8) } else { 0 };
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask | cr_mask);
    if v.kind == VK_IMM {
        x64_mov_ri_opt(a, w64, r, v.imm);
    } else {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else if cr >= 0 {
            let cr2 = vs_gpcache_find(vs, v.local_idx, 0);
            if cr2 >= 0 { x64_mov_rr(a, w64, r, cr2 as! u8); }
            else { x64_mov_rm(a, w64 && !vs.local_is_32[v.local_idx], r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        }
        else { x64_mov_rm(a, w64 && !vs.local_is_32[v.local_idx], r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
    }
    return r;
}

// Pop raw VVal (if stack empty, pops from [RSP] into an owned scratch reg).
fn vs_address_disp(v: const VVal&) -> i32 { return (v.imm as! u32) as! i32; }

// The address operand of a load or store, which can use a VK_ADDRESS as it is.
fn vs_pop_address(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> VVal {
    if vs.stack.len > 0 && vs.stack[vs.stack.len - 1].kind == VK_ADDRESS { return vs.stack.pop(); }
    return vs_pop_raw(a, vs, offsets, avoid_mask);
}

fn vs_pop_raw(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> VVal {
    if vs.stack.len > 0 {
        let v = vs.stack.pop();
        if v.kind != VK_ADDRESS { return v; }
        let dst = vs_alloc_dst_or_reuse(a, vs, offsets, v.reg, v.zext32, avoid_mask);
        x64_lea_scaled(a, dst, v.reg, v.ubound as! u8, vs_address_disp(v));
        if v.zext32 && dst != v.reg { vs_free_reg(vs, v.reg); }
        return VVal { kind: VK_REG, reg: dst, .. };
    }
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
    x64_pop(a, r);
    return VVal { kind: VK_REG, reg: r, .. };
}

fn vs_vval_to_writable(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, w64: bool, avoid_mask: u32 = 0) -> u8 {
    if v.kind == VK_REG {
        if (avoid_mask & vs_reg_bit(v.reg)) == 0 {
            vs_gpcache_evict_reg(a, vs, offsets, v.reg);
            return v.reg;
        }
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_mov_rr(a, w64, r, v.reg);
        vs_free_reg(vs, v.reg);
        return r;
    }
    if v.kind == VK_F32 || v.kind == VK_F64 {
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        if v.kind == VK_F64 { x64_movq_gpr_xmm(a, r, v.reg); }
        else { x64_movd_gpr_xmm(a, r, v.reg); }
        vs_free_xmm(vs, v.reg);
        return r;
    }
    let flr = if vs.flocal_pinned_mask != 0 && v.kind == VK_LOCAL && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
    if flr >= 0 {
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, r, flr as! u8); }
        else { x64_movd_gpr_xmm(a, r, flr as! u8); }
        return r;
    }
    let cr = if vs.gp_cache_dirty && v.kind == VK_LOCAL && vs.local_reg[v.local_idx] < 0 { vs_gpcache_find(vs, v.local_idx, 0) } else { -1 };
    let cr_mask: u32 = if cr >= 0 && ((avoid_mask | vs.pinned_mask | vs_reg_bit(cr as! u8)) & 0x0887) != 0x0887 { vs_reg_bit(cr as! u8) } else { 0 };
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask | cr_mask);
    if v.kind == VK_IMM {
        x64_mov_ri_opt(a, w64, r, v.imm);
    } else {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else if cr >= 0 {
            let cr2 = vs_gpcache_find(vs, v.local_idx, 0);
            if cr2 >= 0 { x64_mov_rr(a, w64, r, cr2 as! u8); }
            else { x64_mov_rm(a, w64 && !vs.local_is_32[v.local_idx], r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        }
        else { x64_mov_rm(a, w64 && !vs.local_is_32[v.local_idx], r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
    }
    return r;
}

fn vs_vval_to_readonly(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, w64: bool, avoid_mask: u32 = 0) -> u8, bool {
    if v.kind == VK_REG {
        if (avoid_mask & vs_reg_bit(v.reg)) == 0 { return v.reg, true; }
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_mov_rr(a, w64, r, v.reg);
        vs_free_reg(vs, v.reg);
        return r, true;
    }
    if v.kind == VK_F32 || v.kind == VK_F64 {
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        if v.kind == VK_F64 { x64_movq_gpr_xmm(a, r, v.reg); }
        else { x64_movd_gpr_xmm(a, r, v.reg); }
        vs_free_xmm(vs, v.reg);
        return r, true;
    }
    if v.kind == VK_LOCAL {
        if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len {
            let flr = vs.flocal_reg[v.local_idx];
            if flr >= 0 {
                let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
                if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, r, flr as! u8); }
                else { x64_movd_gpr_xmm(a, r, flr as! u8); }
                return r, true;
            }
        }
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 && (avoid_mask & vs_reg_bit(lr as! u8)) == 0 {
            return lr as! u8, false;
        }
        if lr < 0 && vs.gp_const_dirty {
            let cs_idx = vs_gpconst_find(vs, v.local_idx);
            if cs_idx >= 0 {
                let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
                x64_mov_ri_opt(a, w64, r, vs.gp_const_val[cs_idx]);
                return r, true;
            }
        }
        var cr_any: i32 = -1;
        if lr < 0 && vs.gp_cache_dirty {
            cr_any = vs_gpcache_find(vs, v.local_idx, 0);
            if cr_any >= 0 && (avoid_mask & vs_reg_bit(cr_any as! u8)) == 0 {
                let ur = cr_any as! u8;
                if (vs.live_mask & vs_reg_bit(ur)) == 0 {
                    vs.live_mask |= vs_reg_bit(ur);
                    return ur, true;
                }
                return ur, false;
            }
        }
        let cr_mask: u32 = if cr_any >= 0 && ((avoid_mask | vs.pinned_mask | vs_reg_bit(cr_any as! u8)) & 0x0887) != 0x0887 { vs_reg_bit(cr_any as! u8) } else { 0 };
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | cr_mask);
        if lr >= 0 {
            x64_mov_rr(a, w64, r, lr as! u8);
        } else if cr_any >= 0 {
            let cr2 = vs_gpcache_find(vs, v.local_idx, 0);
            if cr2 >= 0 { x64_mov_rr(a, w64, r, cr2 as! u8); }
            else { x64_mov_rm(a, !vs.local_is_32[v.local_idx], r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        } else {
            let is32 = vs.local_is_32[v.local_idx];
            x64_mov_rm(a, !is32, r, RBP, vs_ldisp(vs, offsets, v.local_idx));
            vs_gpcache_set(a, vs, offsets, r, v.local_idx, false, is32);
        }
        return r, true;
    }
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
    x64_mov_ri_opt(a, w64, r, v.imm);
    return r, true;
}

// Emit `op dst, rhs` for add(0), sub(1), and(7), or(8), xor(9) where rhs is a VVal.
fn vs_emit_alu_vval(a: X64Asm&, vs: X64VState&, offsets: const i32[:], w64: bool, k: u16, dst: u8, rhs: VVal) {
    if rhs.kind == VK_IMM {
        let imm = rhs.imm;
        if (!w64 || vs_fits_i32(imm)) {
            let im = imm as! i32;
            if k == 0 { if im != 0 { x64_add_ri(a, w64, dst, im); } return; }
            if k == 1 { if im != 0 { x64_sub_ri(a, w64, dst, im); } return; }
            if k == 7 { x64_alu_ri(a, w64, 4, dst, im); return; }
            if k == 8 { if im != 0 { x64_alu_ri(a, w64, 1, dst, im); } return; }
            if k == 9 { if im != 0 { x64_alu_ri(a, w64, 6, dst, im); } return; }
        }
        let tr = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
        x64_mov_ri_opt(a, w64, tr, imm);
        if k == 0 { x64_add_rr(a, w64, dst, tr); }
        else if k == 1 { x64_sub_rr(a, w64, dst, tr); }
        else if k == 7 { x64_and_rr(a, w64, dst, tr); }
        else if k == 8 { x64_or_rr(a, w64, dst, tr); }
        else { x64_xor_rr(a, w64, dst, tr); }
        vs_free_reg(vs, tr);
        return;
    }
    if rhs.kind == VK_LOCAL {
        let lr = vs.local_reg[rhs.local_idx];
        let rr_i: i32 = if lr >= 0 { lr as i32 } else { vs_gpcache_find(vs, rhs.local_idx, 0) };
        if rr_i >= 0 {
            let r = rr_i as! u8;
            if k == 0 { x64_add_rr(a, w64, dst, r); }
            else if k == 1 { x64_sub_rr(a, w64, dst, r); }
            else if k == 7 { x64_and_rr(a, w64, dst, r); }
            else if k == 8 { x64_or_rr(a, w64, dst, r); }
            else { x64_xor_rr(a, w64, dst, r); }
        } else {
            let disp = vs_ldisp(vs, offsets, rhs.local_idx);
            let rm_op: u8 = if k == 0 { 0x03 } else if k == 1 { 0x2B } else if k == 7 { 0x23 } else if k == 8 { 0x0B } else { 0x33 };
            x64_alu_rm(a, w64, rm_op, dst, RBP, disp);
        }
        return;
    }
    let r = rhs.reg;
    if k == 0 { x64_add_rr(a, w64, dst, r); }
    else if k == 1 { x64_sub_rr(a, w64, dst, r); }
    else if k == 7 { x64_and_rr(a, w64, dst, r); }
    else if k == 8 { x64_or_rr(a, w64, dst, r); }
    else { x64_xor_rr(a, w64, dst, r); }
    vs_free_reg(vs, r);
}

// Emit `cmp lhs, rhs` where lhs and rhs are VVals (already popped). Frees any owned regs in lhs/rhs.
fn vs_emit_cmp_vvals(a: X64Asm&, vs: X64VState&, offsets: const i32[:], w64: bool, lhs: VVal, rhs: VVal) {
    let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
    let lmask = vs_reg_bit(lr);
    if rhs.kind == VK_IMM && ((w64 && rhs.imm == 0) || (!w64 && (rhs.imm & 0xFFFFFFFF) == 0)) {
        x64_test_rr(a, w64, lr, lr);
    } else if rhs.kind == VK_IMM && (!w64 || vs_fits_i32(rhs.imm)) {
        x64_cmp_ri(a, w64, lr, rhs.imm as! i32);
    } else if rhs.kind == VK_LOCAL && vs.local_reg[rhs.local_idx] < 0 {
        let cr = vs_gpcache_find(vs, rhs.local_idx, 0);
        if cr >= 0 { x64_cmp_rr(a, w64, lr, cr as! u8); }
        else { x64_alu_rm(a, w64, 0x3B, lr, RBP, vs_ldisp(vs, offsets, rhs.local_idx)); }
    } else {
        let rr, rown = vs_vval_to_readonly(a, vs, offsets, rhs, w64, lmask);
        x64_cmp_rr(a, w64, lr, rr);
        if rown { vs_free_reg(vs, rr); }
    }
    if lown { vs_free_reg(vs, lr); }
}

// Emit fast 1-branch bounds check on `areg` (already zero-extended if !memory64).
// Leaves `areg` unmodified so `[R12 + areg + offset]` can be emitted directly.
fn vs_emit_fast_bounds(a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    memory64: bool, offset: u64, width: u64, areg: u8, avoid_mask: u32, trap_lbl: i64, can_fault: bool = true) {
    if a.trusted64 && memory64 { return; }
    let g64 = a.implicit_guards64 && can_fault && memory64 && offset <= MEM64_GUARD_TAIL && width <= MEM64_GUARD_TAIL - offset;
    let sum = if g64 { 1 as u64 } else { offset + width };
    if a.small && a.small_chk_base >= 0 && !vs.store_mode && !a.windows_abi && !a.exceptions && !a.native_gc {
        let idx = vs_small_chk_idx(areg, sum);
        if idx >= 0 {
            a.small_chk_used[idx >> 6] |= (1 as u64) << ((idx & 63) as u64);
            x64_call(a, a.small_chk_base + idx);
            return;
        }
    }
    if g64 || (offset == 0 && width == 1) {
        if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, areg, R15, a.mem0_len_slot); }
        else { x64_cmp_rr(a, true, areg, R13); }
        x64_jcc(a, CC_AE, trap_lbl);
        return;
    }
    let tmp = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(areg));
    if (a.free_r13_r14 || a.free_r13) && !memory64 {
        x64_lea_disp(a, tmp, areg, sum as! i32);
        x64_alu_rm(a, true, 0x3B, tmp, R15, a.mem0_len_slot);
        x64_jcc(a, CC_A, trap_lbl);
    } else if vs.min_mem0_bytes >= sum {
        if a.free_r13_r14 || a.free_r13 {
            x64_mov_rm(a, true, tmp, R15, a.mem0_len_slot);
            x64_sub_ri(a, true, tmp, sum as! i32);
        } else {
            x64_lea_disp(a, tmp, R13, (0 - (sum as i64)) as! i32);
        }
        x64_cmp_rr(a, true, areg, tmp);
        x64_jcc(a, CC_A, trap_lbl);
    } else if !memory64 {
        x64_lea_disp(a, tmp, areg, sum as! i32);
        x64_cmp_rr(a, true, tmp, R13);
        x64_jcc(a, CC_A, trap_lbl);
    } else {
        if a.free_r13_r14 || a.free_r13 { x64_mov_rm(a, true, tmp, R15, a.mem0_len_slot); }
        else { x64_mov_rr(a, true, tmp, R13); }
        x64_sub_ri(a, true, tmp, sum as! i32);
        x64_jcc(a, CC_B, trap_lbl);
        x64_cmp_rr(a, true, areg, tmp);
        x64_jcc(a, CC_A, trap_lbl);
    }
    vs_free_reg(vs, tmp);
}

fn vs_scalar_load_width(op: u16) -> u64 {
    if op == 0x29 || op == 0x2B { return 8; }
    if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 { return 1; }
    if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 { return 2; }
    return 4;
}

// A failed check may move ahead of pure operations and local assignments,
// but never ahead of a different trap, a write to memory, or control flow.
fn vs_field_span(m: const wdec::Module&, ip: i64, end: i64, base: u32, first: u64, memory64: bool = false) -> u64 {
    if m.memories.len == 0 || m.memories[0].shared { return first; }
    var span = first;
    var next = ip + 1;
    while next + 1 < end && next - ip <= 48 {
        let ins = m.insns[next];
        let op = ins.opcode;
        if op == 0x21 || op == 0x22 {
            if ins.a == base { break; }
            next += 1;
            continue;
        }
        // Constants, comparisons, integer arithmetic (except div/rem),
        // shifts, lane extracts and non-trapping conversions cannot interrupt the reads.
        if op == 0x1A || op == 0x1B || (op >= 0x41 && op <= 0x6C) ||
           (op >= 0x71 && op <= 0x7E) || (op >= 0x83 && op <= 0x8A) ||
           op == 0xA7 || op == 0xAC || op == 0xAD || op == 0xFD1B || op == 0xFD1D {
            next += 1;
            continue;
        }
        if op != 0x20 { break; }
        if ins.a != base { next += 1; continue; }
        let n1 = m.insns[next + 1];
        if n1.opcode >= 0x28 && n1.opcode <= 0x35 && n1.b == 0 {
            let width = vs_scalar_load_width(n1.opcode);
            if n1.u64_val > 0x7FFFFFFF - width { break; }
            let size = n1.u64_val + width;
            if size > span { span = size; }
            next += 2;
            continue;
        }
        if n1.opcode == 0xFD00 && n1.b == 0 {
            if n1.u64_val > 0x7FFFFFFF - 16 { break; }
            let size = n1.u64_val + 16;
            if size > span { span = size; }
            next += 2;
            continue;
        }
        if memory64 && next + 3 < end && n1.opcode == 0x42 && n1.u64_val <= 0x7FFFFFFF
            && m.insns[next + 2].opcode == 0x7C {
            let load = m.insns[next + 3];
            if load.opcode >= 0x28 && load.opcode <= 0x35 && load.b == 0 {
                let width = vs_scalar_load_width(load.opcode);
                if n1.u64_val + load.u64_val <= 0x7FFFFFFF - width {
                    let size = n1.u64_val + load.u64_val + width;
                    if size > span { span = size; }
                    next += 4;
                    continue;
                }
            } else if load.opcode == 0xFD00 && load.b == 0 {
                if n1.u64_val + load.u64_val <= 0x7FFFFFFF - 16 {
                    let size = n1.u64_val + load.u64_val + 16;
                    if size > span { span = size; }
                    next += 4;
                    continue;
                }
            }
        }
        break;
    }
    return span;
}

fn vs_bit_cover(x: u32) -> u32 {
    var v = x;
    v |= v >> 1;
    v |= v >> 2;
    v |= v >> 4;
    v |= v >> 8;
    v |= v >> 16;
    return v;
}

fn vs_vval_ub(v: VVal, w64: bool) -> bool, u32 {
    if v.kind == VK_IMM {
        let iv = if w64 { v.imm } else { v.imm & 0xFFFFFFFF };
        if iv <= 0x7FFFFFFF { return true, iv as! u32; }
        return false, 0;
    }
    if v.kind == VK_REG && v.ubound > 0 {
        return true, v.ubound;
    }
    return false, 0;
}

fn vs_load_ubound(op: u16) -> u32 {
    if op == 0x2D || op == 0x31 { return 255; }
    if op == 0x2F || op == 0x33 { return 65535; }
    return 0;
}

fn vs_is_gp_load(op: u16) -> bool {
    return op == 0x28 || op == 0x29 || (op >= 0x2C && op <= 0x35);
}

fn vs_emit_gp_load_idx_d(a: X64Asm&, op: u16, fuse_sx: bool, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    if fuse_sx { x64_load_idx32_sx64_d(a, dst, base, idx, disp, scale); }
    else if op == 0x28 || op == 0x35 { x64_load_idx32_d(a, dst, base, idx, disp, scale); }
    else if op == 0x29 { x64_load_idx64_d(a, dst, base, idx, disp, scale); }
    else if op == 0x2C { x64_load_idx8_sx_d(a, false, dst, base, idx, disp, scale); }
    else if op == 0x2D || op == 0x31 { x64_load_idx8_zx_d(a, dst, base, idx, disp, scale); }
    else if op == 0x2E { x64_load_idx16_sx_d(a, false, dst, base, idx, disp, scale); }
    else if op == 0x2F || op == 0x33 { x64_load_idx16_zx_d(a, dst, base, idx, disp, scale); }
    else if op == 0x30 { x64_load_idx8_sx_d(a, true, dst, base, idx, disp, scale); }
    else if op == 0x32 { x64_load_idx16_sx_d(a, true, dst, base, idx, disp, scale); }
    else { x64_load_idx32_sx64_d(a, dst, base, idx, disp, scale); }
}

fn vs_alu_ubound(k: u16, w64: bool, lhs: VVal, rhs: VVal, alu_noop: bool) -> u32 {
    if alu_noop {
        if lhs.kind == VK_REG && lhs.ubound > 0 { return lhs.ubound; }
        if rhs.kind == VK_REG && rhs.ubound > 0 { return rhs.ubound; }
        return 0;
    }
    let lok, lu = vs_vval_ub(lhs, w64);
    let rok, ru = vs_vval_ub(rhs, w64);
    if k == 7 {
        // Bitwise AND: bounded by min of any known upper bound (result is non-negative & <= bound).
        if lok && rok { return if lu < ru { lu } else { ru }; }
        if lok { return lu; }
        if rok { return ru; }
        return 0;
    }
    if k == 8 || k == 9 {
        // Bitwise OR / XOR: if both operands are bounded <= 0x7FFFFFFF, result <= bit_cover(lu | ru).
        if lok && rok { return vs_bit_cover(lu | ru); }
        return 0;
    }
    if k == 0 {
        if lok && rok {
            let s: u64 = (lu as u64) + (ru as u64);
            if s <= 0x7FFFFFFF { return s as! u32; }
        }
        return 0;
    }
    return 0;
}

fn vs_shift_ubound(k: u16, w64: bool, lhs: VVal, sh: u8) -> u32 {
    let lok, lu = vs_vval_ub(lhs, w64);
    if k == 12 {
        // Logical right shift (shr_u).
        if !w64 {
            if sh >= 1 {
                let top: u32 = if lok { lu } else { 0xFFFFFFFF };
                return top >> (sh as u32);
            }
            return if lok && lhs.kind == VK_REG && lhs.zext32 { lu } else { 0 };
        }
        if lok {
            return if sh < 32 { lu >> (sh as u32) } else { 0 };
        }
        if sh >= 33 {
            return (0xFFFFFFFFFFFFFFFF >> (sh as u64)) as! u32;
        }
        return 0;
    }
    if k == 10 && lok && sh <= 30 {
        if !w64 && sh == 0 && !(lhs.kind == VK_REG && lhs.zext32) { return 0; }
        let s: u64 = (lu as u64) << (sh as u64);
        if s <= 0x7FFFFFFF { return s as! u32; }
    }
    return 0;
}

// Subsuming memory-0 bounds check: skips check if implicit guard pages cover the access
// or if a dominating check already proved headroom >= offset + width.
fn vs_check_mem0_bounds(a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    memory64: bool, offset: u64, width: u64, areg: u8, addr: VVal, avoid_mask: u32, trap_lbl: i64, can_fault: bool = true) {
    if a.trusted64 && memory64 { return; }
    let sum = offset + width;
    if a.implicit_guards && can_fault && !memory64 && offset <= 0x7FFFFFFF && sum <= 0x7FFFFFFF { return; }
    let g64 = a.implicit_guards64 && can_fault && memory64 && offset <= MEM64_GUARD_TAIL && width <= MEM64_GUARD_TAIL - offset;
    if memory64 && addr.kind == VK_REG && addr.ubound > 0 {
        let max_end: u64 = (addr.ubound as u64) + sum;
        if max_end >= sum && (max_end <= vs.min_mem0_bytes || (g64 && max_end <= MEM64_GUARD_TAIL)) { return; }
    }
    if !vs.in_hr {
        if memory64 && addr.kind == VK_REG && addr.base_loc >= 0 {
            let b = addr.base_loc as u32;
            let c = addr.base_off as u64;
            if (b as i64) < vs.bound_val.len {
                let bs = if g64 { vs_gslack_get(vs, b) } else { -1 };
                if (g64 && bs >= 0 && (bs as u64) + c + sum <= MEM64_GUARD_TAIL)
                    || (c + sum <= 0x7FFFFFFF && vs.bound_val[b] >= c + sum) {
                    if g64 && bs == 0 && c + sum <= 0x7FFFFFFF { vs_bound_record(vs, b, c + sum); }
                    return;
                }
                if (g64 && vs_boff_guarded(vs, b, c, sum)) || vs_boff_find(vs, b, c) >= (if g64 { 1 } else { sum }) {
                    if g64 { vs_boff_record(vs, b, c, sum); }
                    return;
                }
                vs_emit_fast_bounds(a, vs, offsets, true, offset, width, areg, avoid_mask, trap_lbl, can_fault);
                vs_boff_record(vs, b, c, sum);
                if vs.bound_val[b] > 0 && c + sum <= 0x7FFFFFFF {
                    vs_bound_record(vs, b, c + sum);
                }
                return;
            }
        }
        var idx: i64 = -1;
        if addr.kind == VK_LOCAL { idx = addr.local_idx as i64; }
        else if addr.kind == VK_REG && vs.gp_cache[addr.reg] >= 0 { idx = vs.gp_cache[addr.reg] as i64; }
        if idx >= 0 && idx < vs.bound_val.len {
            let sl = if g64 { vs_gslack_get(vs, idx as u32) } else { -1 };
            if (g64 && sl >= 0 && (sl as u64) + sum <= MEM64_GUARD_TAIL)
                || vs.bound_val[idx] >= sum {
                if g64 { vs_bound_record(vs, idx as u32, sum); }
                return;
            }
            vs_emit_fast_bounds(a, vs, offsets, memory64, offset, width, areg, avoid_mask, trap_lbl, can_fault);
            vs_bound_record(vs, idx as u32, sum);
            return;
        }
    }
    vs_emit_fast_bounds(a, vs, offsets, memory64, offset, width, areg, avoid_mask, trap_lbl, can_fault);
}

fn vs_power_of_two(v: u64) -> i32 {
    if v == 0 || (v & (v - 1)) != 0 { return -1; }
    var n: i32 = 0;
    var x = v;
    while x > 1 { x >>= 1; n += 1; }
    return n;
}

// Return 1 (RAX) or 2 (XMM0) when `block (result T)` at `ip` only exits via fallthrough or `br` (0x0C),
// with no br_if/br_table/catch targeting it and no stack-restore drops.
fn vs_block_res_mode(vs: const X64VState&, m: const wdec::Module&, ip: i64, ins_end: i64) -> u8 {
    if vs.has_stack_restore || ip >= ins_end { return 0; }
    let ins = m.insns[ip];
    if ins.opcode != 0x02 || ins.imm_kind != wdec::IMM_BLOCK { return 0; }
    let bt = ins.u64_val as! i64;
    let mode: u8 = if bt == -1 || bt == -2 || bt == -3 || bt == -4 { 1 }
        else if bt == -5 { 2 }
        else { 0 };
    if mode == 0 { return 0; }
    let lim = if ip + 512 < ins_end { ip + 512 } else { ins_end };
    var depth: i64 = 0;
    for p in (ip + 1)..lim {
        let op = m.insns[p].opcode;
        if op >= 0x20 && (op < 0xD5 || op >= 0xFC00) { continue; }
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
            if op == 0x1F {
                let ti = m.insns[p];
                for ci in wdec::pool_start(ti)..wdec::pool_start(ti) + wdec::pool_len(ti) {
                    if (m.catches[ci].label as i64) == depth { return 0; }
                }
            }
            depth += 1;
        } else if op == 0x0B {
            if depth == 0 { return mode; }
            depth -= 1;
        } else if op == 0x0D || op == 0xD5 || op == 0xD6
            || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
            if (m.insns[p].a as i64) == depth { return 0; }
        } else if op == 0x0E {
            if (m.insns[p].b as i64) == depth { return 0; }
            let pi = m.insns[p];
            for k in 0..wdec::pool_len(pi) {
                if (m.u32_pool[wdec::pool_start(pi) + k] as i64) == depth { return 0; }
            }
        }
    }
    return 0;
}

// Return 1 (RAX), 2 (XMM0), 3 (short-circuit `&&` into following `if`), or 4 (short-circuit `||` into following `if`)
// when `if` at `ip` is a small single-result `if .. else .. end` with no branch targeting its `end`.
fn vs_if_res_mode(vs: const X64VState&, m: const wdec::Module&, ip: i64, ins_end: i64, in_hr: bool = false) -> u8 {
    let insns = m.insns[..];
    if ip >= ins_end { return 0; }
    let ins = insns[ip];
    if ins.opcode != 0x04 || ins.imm_kind != wdec::IMM_BLOCK { return 0; }
    let bt = ins.u64_val as! i64;
    let mode: u8 = if bt == -1 || bt == -2 || bt == -3 || bt == -4 { 1 }
        else if bt == -5 { 2 }
        else { 0 };
    if mode == 0 { return 0; }
    let lim = if ip + 512 < ins_end { ip + 512 } else { ins_end };
    var depth: i64 = 0;
    var else_ip: i64 = -1;
    for p in (ip + 1)..lim {
        let op = insns[p].opcode;
        if op >= 0x20 { continue; }
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
            if op == 0x1F {
                let ti = insns[p];
                for ci in wdec::pool_start(ti)..wdec::pool_start(ti) + wdec::pool_len(ti) {
                    if (m.catches[ci].label as i64) == depth { return 0; }
                }
            }
            depth += 1;
        } else if op == 0x05 {
            if depth == 0 { else_ip = p; }
        } else if op == 0x0B {
            if depth == 0 {
                if else_ip < 0 { return 0; }
                if !in_hr && bt == -1 && p + 1 < ins_end
                    && insns[p + 1].opcode == 0x04 && insns[p + 1].imm_kind == wdec::IMM_BLOCK
                    && !vs_block_saves_height(vs, p + 1) {
                    if p == else_ip + 2 && insns[else_ip + 1].opcode == 0x41 && insns[else_ip + 1].a == 0 {
                        return 3;
                    }
                    if else_ip == ip + 2 && insns[ip + 1].opcode == 0x41 && insns[ip + 1].a == 1 {
                        return 4;
                    }
                }
                return mode;
            }
            depth -= 1;
        } else if op == 0x0C || op == 0x0D {
            if (insns[p].a as i64) == depth { return 0; }
        } else if op == 0x0E {
            if (insns[p].b as i64) == depth { return 0; }
            let pi = insns[p];
            for k in 0..wdec::pool_len(pi) {
                if (m.u32_pool[wdec::pool_start(pi) + k] as i64) == depth { return 0; }
            }
        }
    }
    return 0;
}

// Match out-of-line cold call `if` shapes at `if_ip`:
//   kind 1: `if (void) { <0..5 local.get/const>; call fast_f } [else {}] end`
//   kind 2: `if (result v128) { local.get base; v128.load off } else { <0..5 local.get/const>; call fast_f } end`
//   kind 3: `if (result v128) { <0..5 local.get/const>; call fast_f } else { local.get base; v128.load off } end`
//   kind 4: `if (result i64) { local.get base; i64.load off } else { <0..5 args>; call fast_v128_f; extract_lane 0|1 } end`
//   kind 5: `if (result i64) { <0..5 args>; call fast_v128_f; extract_lane 0|1 } else { local.get base; i64.load off } end`
// Returns (kind, end_ip, call_ip, args_start_ip, base_local, load_off).
fn vs_match_cold_call(
    m: const wdec::Module&,
    offsets: const i32[:],
    fast_lbls: const i64[:],
    if_ip: i64,
    ins_end: i64,
) -> u8, i64, i64, i64, u32, u64 {
    let insns = m.insns[..];
    if if_ip + 2 >= ins_end || fast_lbls.len == 0 { return 0, 0, 0, 0, 0, 0; }
    let i0 = insns[if_ip];
    if i0.opcode != 0x04 || i0.imm_kind != wdec::IMM_BLOCK { return 0, 0, 0, 0, 0, 0; }
    let bt = i0.u64_val as! i64;
    if bt == -64 {
        // Scan up to 5 pure scalar args + call + [else] + end
        let lim = if if_ip + 8 < ins_end { if_ip + 8 } else { ins_end };
        var p = if_ip + 1;
        while p < lim {
            let op = insns[p].opcode;
            if (op == 0x20 && vs_is_scalar_local(offsets, insns[p].a)) || op == 0x41 || op == 0x42 {
                p += 1;
            } else { break; }
        }
        let nargs = p - (if_ip + 1);
        if nargs <= 5 && p + 1 < ins_end && insns[p].opcode == 0x10 {
            var end_ip: i64 = -1;
            if insns[p + 1].opcode == 0x0B {
                end_ip = p + 1;
            } else if p + 2 < ins_end && insns[p + 1].opcode == 0x05 && insns[p + 2].opcode == 0x0B {
                end_ip = p + 2;
            }
            if end_ip >= 0 {
                let fi = insns[p].a as i64;
                if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                    let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                    if fty.len1 == nargs && fty.len2 == 0 && !vs_has_v128_params(m, fty) {
                        return 1, end_ip, p, if_ip + 1, 0, 0;
                    }
                }
            }
        }
        return 0, 0, 0, 0, 0, 0;
    }
    if bt == -5 && if_ip + 6 < ins_end {
        // Kind 2: then = `local.get base; v128.load off`, else = `<0..5 args>; call fast_f`
        if insns[if_ip + 1].opcode == 0x20 && vs_is_scalar_local(offsets, insns[if_ip + 1].a)
            && insns[if_ip + 2].opcode == 0xFD00 && insns[if_ip + 2].b == 0
            && insns[if_ip + 2].u64_val <= 0x7FFFFFFF && insns[if_ip + 2].u64_val + 16 <= 0x7FFFFFFF
            && insns[if_ip + 3].opcode == 0x05 {
            let a_start = if_ip + 4;
            let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
            var p = a_start;
            while p < lim {
                let op = insns[p].opcode;
                if (op == 0x20 && vs_is_scalar_local(offsets, insns[p].a)) || op == 0x41 || op == 0x42 {
                    p += 1;
                } else { break; }
            }
            let nargs = p - a_start;
            if nargs <= 5 && p + 1 < ins_end && insns[p].opcode == 0x10 && insns[p + 1].opcode == 0x0B {
                let fi = insns[p].a as i64;
                if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                    let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                    if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                        && !vs_has_v128_params(m, fty) {
                        if p + 2 < ins_end && insns[p + 2].opcode == 0xFD1D {
                            return 6, p + 2, p, a_start, insns[if_ip + 1].a, insns[if_ip + 2].u64_val;
                        }
                        return 2, p + 1, p, a_start, insns[if_ip + 1].a, insns[if_ip + 2].u64_val;
                    }
                }
            }
        }
        // Kind 3: then = `<0..5 args>; call fast_f`, else = `local.get base; v128.load off`
        let a_start = if_ip + 1;
        let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
        var p = a_start;
        while p < lim {
            let op = insns[p].opcode;
            if (op == 0x20 && vs_is_scalar_local(offsets, insns[p].a)) || op == 0x41 || op == 0x42 {
                p += 1;
            } else { break; }
        }
        let nargs = p - a_start;
        if nargs <= 5 && p + 4 < ins_end && insns[p].opcode == 0x10 && insns[p + 1].opcode == 0x05
            && insns[p + 2].opcode == 0x20 && vs_is_scalar_local(offsets, insns[p + 2].a)
            && insns[p + 3].opcode == 0xFD00 && insns[p + 3].b == 0
            && insns[p + 3].u64_val <= 0x7FFFFFFF && insns[p + 3].u64_val + 16 <= 0x7FFFFFFF
            && insns[p + 4].opcode == 0x0B {
            let fi = insns[p].a as i64;
            if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                    && !vs_has_v128_params(m, fty) {
                    if p + 5 < ins_end && insns[p + 5].opcode == 0xFD1D {
                        return 7, p + 5, p, a_start, insns[p + 2].a, insns[p + 3].u64_val;
                    }
                    return 3, p + 4, p, a_start, insns[p + 2].a, insns[p + 3].u64_val;
                }
            }
        }
    }
    if bt == -2 && if_ip + 7 < ins_end {
        // Kind 4: then = `local.get base; i64.load off`, else = `<0..5 args>; call fast_v128_f; i64x2.extract_lane 0|1`
        if insns[if_ip + 1].opcode == 0x20 && vs_is_scalar_local(offsets, insns[if_ip + 1].a)
            && insns[if_ip + 2].opcode == 0x29 && insns[if_ip + 2].b == 0
            && insns[if_ip + 2].u64_val <= 0x7FFFFFFF && insns[if_ip + 2].u64_val + 8 <= 0x7FFFFFFF
            && insns[if_ip + 3].opcode == 0x05 {
            let a_start = if_ip + 4;
            let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
            var p = a_start;
            while p < lim {
                let op = insns[p].opcode;
                if (op == 0x20 && vs_is_scalar_local(offsets, insns[p].a)) || op == 0x41 || op == 0x42 {
                    p += 1;
                } else { break; }
            }
            let nargs = p - a_start;
            if nargs <= 5 && p + 2 < ins_end && insns[p].opcode == 0x10
                && insns[p + 1].opcode == 0xFD1D && insns[p + 2].opcode == 0x0B {
                let fi = insns[p].a as i64;
                if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                    let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                    if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                        && !vs_has_v128_params(m, fty) {
                        return 4, p + 2, p, a_start, insns[if_ip + 1].a, insns[if_ip + 2].u64_val;
                    }
                }
            }
        }
        // Kind 5: then = `<0..5 args>; call fast_v128_f; i64x2.extract_lane 0|1`, else = `local.get base; i64.load off`
        let a_start = if_ip + 1;
        let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
        var p = a_start;
        while p < lim {
            let op = insns[p].opcode;
            if (op == 0x20 && vs_is_scalar_local(offsets, insns[p].a)) || op == 0x41 || op == 0x42 {
                p += 1;
            } else { break; }
        }
        let nargs = p - a_start;
        if nargs <= 5 && p + 5 < ins_end && insns[p].opcode == 0x10 && insns[p + 1].opcode == 0xFD1D
            && insns[p + 2].opcode == 0x05
            && insns[p + 3].opcode == 0x20 && vs_is_scalar_local(offsets, insns[p + 3].a)
            && insns[p + 4].opcode == 0x29 && insns[p + 4].b == 0
            && insns[p + 4].u64_val <= 0x7FFFFFFF && insns[p + 4].u64_val + 8 <= 0x7FFFFFFF
            && insns[p + 5].opcode == 0x0B {
            let fi = insns[p].a as i64;
            if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                    && !vs_has_v128_params(m, fty) {
                    return 5, p + 5, p, a_start, insns[p + 3].a, insns[p + 4].u64_val;
                }
            }
        }
    }
    return 0, 0, 0, 0, 0, 0;
}

fn vs_cold_call_stack_safe(vs: const X64VState&, kind: u8) -> bool {
    if !vs.allow_cold_calls || !vs.callee_saved_calls || vs.xmm_live_mask != 0 || vs.flocal_pinned_mask != 0 || vs.in_hr || vs.save_heights {
        return false;
    }
    if vs.inline_views && (vs.vol_pinned_mask & (vs_reg_bit(RDI) | vs_reg_bit(R11))) != 0 { return false; }
    for v in vs.stack {
        if v.kind == VK_XMM || v.kind == VK_F32 || v.kind == VK_F64 { return false; }
        if v.kind == VK_LOCAL {
            let lr = vs.local_reg[v.local_idx];
            if lr >= 0 && (vs.vol_pinned_mask & vs_reg_bit(lr as! u8)) != 0 { return false; }
        }
    }
    if kind >= 2 {
        for v in vs.stack {
            if v.kind == VK_REG { return false; }
        }
    }
    return true;
}

// Match `br_if 0; <0..5 pure scalar args>; call fast_void_f; end` targeting a non-loop block.
// Returns (matched, call_ip, args_start_ip).
fn vs_match_cold_br_call(
    m: const wdec::Module&,
    offsets: const i32[:],
    fast_lbls: const i64[:],
    blocks: const X64Block[:],
    br_ip: i64,
    ins_end: i64,
) -> bool, i64, i64 {
    if br_ip + 2 >= ins_end || fast_lbls.len == 0 || blocks.len == 0 { return false, 0, 0; }
    let bi = m.insns[br_ip];
    if bi.opcode != 0x0D || bi.a != 0 { return false, 0, 0; }
    let top = blocks[blocks.len - 1];
    if top.is_loop || top.opcode != 0x02 { return false, 0, 0; }
    let a_start = br_ip + 1;
    let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
    var p = a_start;
    while p < lim {
        let op = m.insns[p].opcode;
        if (op == 0x20 && vs_is_scalar_local(offsets, m.insns[p].a)) || op == 0x41 || op == 0x42 {
            p += 1;
        } else { break; }
    }
    let nargs = p - a_start;
    if nargs <= 5 && p + 1 < ins_end && m.insns[p].opcode == 0x10 && m.insns[p + 1].opcode == 0x0B {
        let fi = m.insns[p].a as i64;
        if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
            let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
            if fty.len1 == nargs && fty.len2 == 0 && !vs_has_v128_params(m, fty) {
                return true, p, a_start;
            }
        }
    }
    return false, 0, 0;
}

fn vs_emit_cold_call(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    offsets: const i32[:],
    cs: ColdStubPool&,
    fast_lbls: const i64[:],
    traps: const X64Traps&,
    memory64: bool,
    true_cc: u8,
    kind: u8,
    end_ip: i64,
    call_ip: i64,
    args_start_ip: i64,
    base_local: u32,
    load_off: u64,
    ins_end: i64 = 0,
) -> i64 {
    if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
    let cold_lbl = x64_new_label(a);
    let resume_lbl = x64_new_label(a);
    let astart = cs.call_args.len as i32;
    let nargs = (call_ip - args_start_ip) as u8;
    let c_fidx = m.insns[call_ip].a as i64;
    let c_fty = m.subtypes[m.functions[c_fidx - (m.imported_funcs as i64)]];
    var written_args_mask: u32 = 0;
    for p in args_start_ip..call_ip {
        let k = p - args_start_ip;
        let arg_is64 = m.val_types[c_fty.start1 + k].kind != wtype::ValKind.I32;
        let ai = m.insns[p];
        if ai.opcode == 0x20 {
            let lr = vs.local_reg[ai.a];
            if lr >= 0 {
                cs.call_args.push(ColdCallArg { wide_param: arg_is64, mode: 0, is64: arg_is64, reg: lr as! u8, .. });
            } else {
                let ci = vs_gpconst_find(vs, ai.a);
                if ci >= 0 {
                    cs.call_args.push(ColdCallArg { wide_param: arg_is64, mode: 1, is64: arg_is64 && vs.gp_const_64[ci], imm: vs.gp_const_val[ci], .. });
                } else {
                    let cr = vs_gpcache_find(vs, ai.a, written_args_mask);
                    if cr >= 0 {
                        cs.call_args.push(ColdCallArg { wide_param: arg_is64, mode: 0, is64: arg_is64, reg: cr as! u8, .. });
                    } else {
                        vs_gpcache_flush_local(a, vs, offsets, ai.a);
                        cs.call_args.push(ColdCallArg { wide_param: arg_is64, mode: 2, is64: arg_is64, disp: vs_ldisp(vs, offsets, ai.a), .. });
                    }
                }
            }
        } else if ai.opcode == 0x41 {
            cs.call_args.push(ColdCallArg { wide_param: arg_is64, mode: 1, is64: false, imm: ai.a as u64, .. });
        } else {
            cs.call_args.push(ColdCallArg { wide_param: arg_is64, mode: 1, is64: arg_is64, imm: ai.u64_val, .. });
        }
        written_args_mask |= vs_reg_bit(VS_FAST_ARGS[k]);
    }
    var fused_vloc: i32 = -1;
    var fused_tee = false;
    var target_xmm: u8 = 0;
    if (kind == 2 || kind == 3) && end_ip + 1 < ins_end {
        let n1 = m.insns[end_ip + 1];
        if (n1.opcode == 0x21 || n1.opcode == 0x22)
            && vs_is_v128_local(offsets, n1.a) && !vs.local_forward[n1.a]
            && !vs_vlocal_below(vs, n1.a, vs.stack.len) {
            vs_vpair_kill_if(vs, n1.a);
            let il_f = vs_insn_live(vs, end_ip + 1);
            let txr = vs.vlocal_reg[n1.a];
            if txr >= 0 {
                fused_vloc = n1.a as i32;
                fused_tee = n1.opcode == 0x22;
                target_xmm = txr as! u8;
            } else if vs.vcache_count > 0 {
                fused_vloc = n1.a as i32;
                fused_tee = n1.opcode == 0x22;
                target_xmm = vs_vcache_alloc(a, vs, offsets, n1.a, (il_f & IL_BB_ONLY) != 0);
            }
        }
    }
    if kind >= 4 { vs_gpcache_evict_reg(a, vs, offsets, RAX); }
    var vc_mask: u16 = (vs.xmm_pinned_mask & ~(if fused_vloc >= 0 { vs_reg_bit(target_xmm) } else { 0 })) as! u16;
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] >= 0 {
            let vr = vs.vcache_regs[i] as! u8;
            if fused_vloc < 0 || vr != target_xmm {
                vc_mask |= vs_reg_bit(vr) as! u16;
            }
        }
    }
    var gpc_mask: u32 = 0;
    if vs.gp_cache_dirty {
        for r in VS_SCRATCH_REGS {
            if vs.gp_cache[r] >= 0 && (kind < 4 || r != RAX) {
                gpc_mask |= vs_reg_bit(r);
            }
        }
    }
    let elane: i8 = if kind == 4 || kind == 5 { m.insns[call_ip + 1].a as! i8 }
        else if kind == 6 || kind == 7 { m.insns[end_ip].a as! i8 }
        else { -1 };
    cs.calls.push(ColdCallStub {
        cold_lbl: cold_lbl,
        resume_lbl: resume_lbl,
        fast_lbl: fast_lbls[m.insns[call_ip].a],
        args_start: astart,
        args_len: nargs,
        ret_lo: if elane == 0 { RAX as! i8 } else { -1 },
        ret_hi: if elane == 1 { RAX as! i8 } else { -1 },
        ret_xmm: if fused_vloc >= 0 { target_xmm as! i8 } else { 0 },
        live_below: vs.live_mask | gpc_mask | vs.vol_pinned_mask,
        vcache_mask: vc_mask,
    });
    if kind == 1 {
        x64_jcc(a, true_cc, cold_lbl);
        x64_bind(a, resume_lbl);
        return end_ip + 1;
    }
    x64_jcc(a, if kind == 2 || kind == 4 || kind == 6 { true_cc ^ 1 } else { true_cc }, cold_lbl);
    let had_base = vs.local_reg[base_local] >= 0 || vs_gpcache_find(vs, base_local, 0) >= 0;
    let addr = vs_scalar_local_vval(vs, base_local);
    var areg: u8 = 0;
    var aown = false;
    if memory64 {
        let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
        areg = r; aown = own;
    } else {
        let r, own = vs_addr32_to_reg(a, vs, offsets, addr);
        areg = r; aown = own;
    }
    let width: u64 = if kind == 4 || kind == 5 { 8 } else { 16 };
    let sum = load_off + width;
    let cf_cold = !(kind >= 6 && elane == 0);
    let g64_cold = a.implicit_guards64 && cf_cold && memory64 && load_off <= MEM64_GUARD_TAIL && width <= MEM64_GUARD_TAIL - load_off;
    if (base_local as i64) >= vs.bound_val.len || vs.bound_val[base_local] < (if g64_cold { 1 } else { sum }) {
        if !(a.implicit_guards && cf_cold && !memory64 && load_off <= 0x7FFFFFFF && load_off + width <= 0x7FFFFFFF) {
            vs_emit_fast_bounds(a, vs, offsets, memory64, load_off, width, areg, 0, traps.bounds, cf_cold);
        }
    }
    if kind >= 4 {
        let read_off = if kind >= 6 { load_off + (elane as u64) * 8 } else { load_off };
        x64_load_idx64_d(a, RAX, R12, areg, read_off as! i32);
        if aown {
            if !had_base { vs_gpcache_evict_reg(a, vs, offsets, areg); }
            vs_free_reg(vs, areg);
        }
        x64_bind(a, resume_lbl);
        vs_gpcache_evict_reg(a, vs, offsets, RAX);
        vs.live_mask |= vs_reg_bit(RAX);
        vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
        return end_ip + 1;
    }
    x64_movdqu_idx_d(a, target_xmm, R12, areg, load_off as! i32);
    if aown {
        if !had_base { vs_gpcache_evict_reg(a, vs, offsets, areg); }
        vs_free_reg(vs, areg);
    }
    x64_bind(a, resume_lbl);
    if fused_vloc >= 0 {
        if fused_tee { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: fused_vloc as u32, .. }); }
        return end_ip + 2;
    }
    vs.xmm_live_mask |= vs_reg_bit(0);
    vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
    return end_ip + 1;
}

// Emit branch for `if` at `if_ip` using `true_cc` (flags already set, vs already flushed).
fn vs_start_if(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, blocks: X64Block[>..<]&, if_ip: i64, ins_end: i64, in_hr: bool, true_cc: u8, has_cmp: bool = false, if_cmp: X64CmpFact = X64CmpFact {}) -> i64 {
    vs_seal_block_dom(vs, blocks);
    let rmode = vs_if_res_mode(vs, m, if_ip, ins_end, in_hr);
    let el = x64_new_label(a);
    let els = x64_new_label(a);
    vs_enter_block(vs, false);
    if rmode == 4 {
        let then_lbl = x64_new_label(a);
        x64_jcc(a, true_cc, then_lbl);
        blocks.push(X64Block { opcode: 0x04, start_lbl: then_lbl, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, save_height: false, res_mode: 4, .. });
        return if_ip + 3;
    }
    // Check whether a void no-else `if` is a provably cold error/throw/unreachable guard.
    // Outlining its body into the module-wide cold section keeps hot L1I lines dense and fallthrough linear!
    var do_outline = false;
    var out_terminates = false;
    var scan_terminates = false;
    var scan_ok_no_else = false;
    if rmode == 0 && !in_hr {
        let scan_end = if if_ip + 256 < ins_end { if_ip + 256 } else { ins_end };
        var depth: i64 = 0;
        var ok_ne = true;
        var has_br0 = false;
        var has_cold_op = false;
        var p = if_ip + 1;
        while p < scan_end {
            let sop = m.insns[p].opcode;
            if sop >= 0x20 && (sop < 0xD5 || sop >= 0xFC00) { p += 1; continue; }
            if sop == 0x02 || sop == 0x03 || sop == 0x04 {
                depth += 1;
            } else if sop == 0x1F || sop == 0x0E || sop == 0x06 {
                ok_ne = false;
                break;
            } else if sop == 0x05 {
                if depth == 0 { ok_ne = false; break; }
            } else if sop == 0x0C || sop == 0x0D || sop == 0xD5 || sop == 0xD6
                || sop == 0xFB18 || sop == 0xFB19 || sop == 0xFB25 || sop == 0xFB26 {
                if (m.insns[p].a as i64) == depth { has_br0 = true; }
            } else if sop == 0x00 || sop == 0x08 || sop == 0x0A {
                has_cold_op = true;
            } else if sop == 0x10 {
                let cfi = m.insns[p].a as i64;
                if cfi < a.always_throws.len && a.always_throws[cfi] { has_cold_op = true; }
            } else if sop == 0x0B {
                if depth == 0 {
                    scan_ok_no_else = ok_ne;
                    if ok_ne && !has_br0 && p > if_ip + 1 {
                        let prev = m.insns[p - 1];
                        let pop = prev.opcode;
                        if pop == 0x0F || pop == 0x00 || pop == 0x12 || pop == 0x13
                            || pop == 0x15 || pop == 0x08 || pop == 0x0A
                            || (pop == 0x0C && prev.a > 0)
                            || (pop == 0x10 && (prev.a as i64) < a.always_throws.len && a.always_throws[prev.a]) {
                            scan_terminates = true;
                        }
                    }
                    if ok_ne && has_cold_op && a.cold_outlining && a.cold_depth == 0 && p <= if_ip + 128 {
                        do_outline = true;
                        out_terminates = scan_terminates;
                    }
                    break;
                }
                depth -= 1;
            }
            p += 1;
        }
    }
    var blk = X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, save_height: false, res_mode: rmode, .. };
    if rmode <= 2 && !in_hr {
        var any_c = false;
        if vs.gp_cache_dirty {
            for i in 0..5 {
                let r = VS_SCRATCH_REGS[i];
                if vs.gp_cache[r] >= 0 && !vs.gp_dirty[r] {
                    blk.else_gpc[i] = vs.gp_cache[r];
                    any_c = true;
                }
            }
        }
        if vs.vcache_active {
            for i in 0..vs.vcache_count {
                if vs.vcache_locals[i] >= 0 && !vs.vcache_dirty[i] {
                    blk.else_vc[i] = vs.vcache_locals[i];
                    any_c = true;
                }
            }
        }
        blk.has_else_cache = any_c;
        if has_cmp {
            vs_cmp_record(vs, if_cmp);
            blk.has_if_cmp = true;
            blk.if_cmp = vs_cmp_negate(if_cmp);
        }
        if rmode == 0 && scan_ok_no_else && scan_terminates {
            if any_c { blk.restore_end_cache = true; }
            if m.insns[if_ip].imm_kind == wdec::IMM_BLOCK && (m.insns[if_ip].u64_val as! i64) == -64 {
                blk.if_exits_always = true;
            }
        }
    }
    if do_outline {
        let clbl = x64_new_label(a);
        x64_jcc(a, true_cc, clbl);
        blk.else_lbl = -1;
        blk.is_cold_outlined = true;
        blk.cold_terminates = out_terminates;
        blk.cold_saved_relax = a.relax_branches;
        blk.cold_saved_first_lbl = a.first_local_label;
        blk.cold_lbl = clbl;
        blk.cold_code_start = a.code.len;
        blk.cold_fx_start = a.fixups.len;
        blk.cold_lbl_start = a.labels.len;
        a.relax_branches = false;
        a.first_local_label = a.labels.len;
        a.cold_depth += 1;
        blocks.push(blk);
        return if_ip + 1;
    }
    x64_jcc(a, true_cc ^ 1, els);
    blocks.push(blk);
    return if_ip + 1;
}

// Complete a short-circuit `&&` (at `else_ip`, res_mode==3) or `||` (at `end_ip`, res_mode==4)
// branch into the immediately following consumer `if` (flags already set, vs already flushed).
fn vs_finish_sc_branch(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, blocks: X64Block[>..<]&, term_ip: i64, ins_end: i64, in_hr: bool, true_cc: u8) -> i64 {
    let bidx = blocks.len - 1;
    if blocks[bidx].res_mode == 3 {
        let rm2 = vs_if_res_mode(vs, m, term_ip + 3, ins_end, in_hr);
        if rm2 == 4 {
            let then_lbl = x64_new_label(a);
            let outer_els = x64_new_label(a);
            x64_jcc(a, true_cc, then_lbl);
            x64_bind(a, blocks[bidx].else_lbl);
            vs_on_sc_merge(vs);
            blocks[bidx].start_lbl = then_lbl;
            blocks[bidx].else_lbl = outer_els;
            blocks[bidx].res_mode = 4;
            return term_ip + 6;
        }
        x64_jcc(a, true_cc ^ 1, blocks[bidx].else_lbl);
        blocks[bidx].res_mode = rm2;
        return term_ip + 4;
    }
    let rm2 = vs_if_res_mode(vs, m, term_ip + 1, ins_end, in_hr);
    if rm2 == 4 {
        x64_jcc(a, true_cc, blocks[bidx].start_lbl);
        return term_ip + 4;
    }
    x64_jcc(a, true_cc ^ 1, blocks[bidx].else_lbl);
    x64_bind(a, blocks[bidx].start_lbl);
    vs_on_sc_merge(vs);
    blocks[bidx].start_lbl = -1;
    blocks[bidx].res_mode = rm2;
    return term_ip + 2;
}

// Emit comparison + fused [eqz / dead set-get] + br_if / cold-trap / cold-call / if / sc / setcc.
struct VsStepCtx {
    ins_end: i64,
    offsets: const i32[:],
    traps: X64Traps,
    memory: u32,
    memory64: bool,
    extra_off: i32,
    spectre: bool,
    vector_globals: const u32[:],
    cc_table: const u8[:],
    guard_funcs: const GuardFuncInfo[:],
    func_lbls: const i64[:],
    fast_lbls: const i64[:],
    library_stack_trap: i64,
    handler: i64,
    fast_ctrl: bool = false,
}

fn vs_finish_cmp(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    cmp_ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cs: ColdStubPool&?,
    w64: bool,
    cc0: u8,
    lhs: VVal,
    rhs: VVal,
) -> i64 {
    let insns = m.insns[..];
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let memory64 = ctx.memory64;
    let spectre = ctx.spectre;
    var cc = cc0;
    let lm = if lhs.kind == VK_REG { vs_reg_bit(lhs.reg) } else { 0 };
    let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
    var nip = cmp_ip + 1;
    while nip < ins_end {
        if nip + 1 < ins_end && insns[nip].opcode == 0x21 && vs.local_forward[insns[nip].a]
            && insns[nip + 1].opcode == 0x20 && insns[nip + 1].a == insns[nip].a {
            nip += 2;
            continue;
        }
        if insns[nip].opcode == 0x45 {
            cc ^= 1;
            nip += 1;
            continue;
        }
        break;
    }
    var qfact = X64CmpFact {};
    var has_qfact = false;
    if (lhs.kind == VK_LOCAL || lhs.kind == VK_IMM) && (rhs.kind == VK_LOCAL || rhs.kind == VK_IMM)
        && !(lhs.kind == VK_IMM && rhs.kind == VK_IMM) {
        let qf, hqf = vs_cmp_make(vs, w64, cc, lhs, rhs);
        qfact = qf; has_qfact = hqf;
    }
    let known: i32 = if has_qfact && !vs.in_hr && !a.recording_layout { vs_cmp_query(vs, qfact) } else { 0 };
    if nip < ins_end {
        let next = insns[nip];
        if next.opcode == 0x0D {
            if known < 0 { return nip + 1; }
            if cs && !spectre && vs_may_cold_br_call(m, ctx.fast_lbls, blocks, nip, ins_end) {
                let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, ctx.fast_lbls, blocks, nip, ins_end);
                if bok && vs_cold_call_stack_safe(vs, 1) {
                    vs_seal_block_dom(vs, blocks);
                    vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                    return vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, memory64, cc ^ 1, 1, bcall, bcall, bargs, 0, 0);
                }
            }
            let top_idx = blocks.len - 1;
            let target = blocks[top_idx - (next.a as i64)];
            // Invert `block { ... <cmp>; br_if 0; <short_loop_exit>; } end` so the hot
            // continuation falls straight through and the short exit is spliced to the
            // enclosing loop's tail (deduplicated across unrolled copies).
            if next.a == 0 && blocks.len >= 2 && !vs.store_mode && !a.baseline && !spectre
                && !a.recording_layout && !a.splitting && !a.outlining && a.cold_depth == 0
                && vs.stack.len == 0 && vs.vpair_loc < 0 {
                let btop = blocks[top_idx];
                if btop.opcode == 0x02 && !btop.is_loop && !btop.is_noop_block && !btop.save_height
                    && btop.res_mode == 0 && btop.kept_len == 0 && !btop.is_cold_outlined {
                    var li: i64 = top_idx - 1;
                    while li >= 0 && !blocks[li].is_loop { li -= 1; }
                    if li >= 0 && (a.ltail_owner < 0 || a.ltail_owner == li) {
                        let elim = if nip + 24 < ins_end { nip + 24 } else { ins_end };
                        var e_end: i64 = -1;
                        var e_ok = true;
                        for p in (nip + 1)..elim {
                            let sop = insns[p].opcode;
                            if sop >= 0x20 && (sop < 0xD5 || sop >= 0xFC00) { continue; }
                            if sop == 0x0B { e_end = p; break; }
                            if sop == 0x02 || sop == 0x03 || sop == 0x04 || sop == 0x05 || sop == 0x0E
                                || sop == 0x1F || sop == 0x08 || sop == 0x0A || sop == 0x10 || sop == 0x11
                                || sop == 0x12 || sop == 0x13 || sop == 0x15 || (sop >= 0xE0 && sop <= 0xE6)
                                || sop == 0x0D || sop == 0xD5 || sop == 0xD6
                                || sop == 0xFB18 || sop == 0xFB19 || sop == 0xFB25 || sop == 0xFB26 {
                                e_ok = false; break;
                            }
                            if sop == 0x0C {
                                let bd = insns[p].a as i64;
                                if bd < 1 || bd == (top_idx - li)
                                    || !(p + 1 < elim && insns[p + 1].opcode == 0x0B) {
                                    e_ok = false; break;
                                }
                            }
                        }
                        if e_ok && e_end > nip + 1
                            && !(vs.reuse.clear_ip > nip && vs.reuse.clear_ip <= e_end) {
                            let lins = insns[e_end - 1];
                            let lop = lins.opcode;
                            let is_loop_exit = lop == 0x0F || lop == 0x00
                                || (lop == 0x0C && (lins.a as i64) > (top_idx - li));
                            let is_cold_early = !is_loop_exit && a.cold_outlining
                                && lop == 0x0C && (lins.a as i64) >= 1 && (lins.a as i64) < (top_idx - li);
                            if is_loop_exit || is_cold_early {
                                let was_dom = blocks[top_idx].dom_active;
                                vs_seal_block_dom(vs, blocks);
                                vs_vcache_flush(a, vs, offsets, true);
                                vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                                vs_gpcache_flush(a, vs, offsets, true);
                                if was_dom && !vs.in_hr {
                                    var any_c = false;
                                    if vs.gp_cache_dirty {
                                        for ci in 0..5 {
                                            let r = VS_SCRATCH_REGS[ci];
                                            if vs.gp_cache[r] >= 0 && !vs.gp_dirty[r] {
                                                blocks[top_idx].else_gpc[ci] = vs.gp_cache[r];
                                                any_c = true;
                                            }
                                        }
                                    }
                                    for ci in 0..vs.vcache_count {
                                        if vs.vcache_locals[ci] >= 0 && !vs.vcache_dirty[ci] {
                                            blocks[top_idx].else_vc[ci] = vs.vcache_locals[ci];
                                            any_c = true;
                                        }
                                    }
                                    if any_c {
                                        blocks[top_idx].has_else_cache = true;
                                        blocks[top_idx].restore_end_cache = true;
                                    }
                                    if has_qfact {
                                        blocks[top_idx].if_exits_always = true;
                                        blocks[top_idx].has_if_cmp = true;
                                        blocks[top_idx].if_cmp = qfact;
                                    }
                                }
                                let exit_lbl = x64_new_label(a);
                                x64_jcc(a, cc ^ 1, exit_lbl);
                                if is_loop_exit { a.ltail_owner = li; }
                                blocks[top_idx].is_cold_outlined = true;
                                blocks[top_idx].is_loop_tail = is_loop_exit;
                                blocks[top_idx].cold_terminates = true;
                                blocks[top_idx].cold_saved_relax = a.relax_branches;
                                blocks[top_idx].cold_saved_first_lbl = a.first_local_label;
                                blocks[top_idx].cold_lbl = exit_lbl;
                                blocks[top_idx].cold_code_start = a.code.len;
                                blocks[top_idx].cold_fx_start = a.fixups.len;
                                blocks[top_idx].cold_lbl_start = a.labels.len;
                                a.relax_branches = false;
                                a.first_local_label = a.labels.len;
                                a.cold_depth += 1;
                                return nip + 1;
                            }
                        }
                    }
                }
            }
            vs_seal_block_dom(vs, blocks);
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, true);
            vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
            vs_gpcache_flush(a, vs, offsets, true);
            x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
            if has_qfact && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
            return nip + 1;
        }
        if next.opcode == 0x04 && known < 0 && vs_may_cold_trap(m, nip, ins_end) {
            let tn, _, _, _ = vs_match_cold_trap(m, nip, ins_end, cs && cs.allow_traps);
            if tn > 0 { return nip + tn; }
        }
        if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) && vs_may_cold_trap(m, nip, ins_end) {
            let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
            if tn > 0 {
                // Eliminate dominated unsigned slice-bounds ctx.traps (`C >= len`, `len <= C`, `len < N`)
                // and record newly proven lower bounds on `len` when continuing past the trap.
                if w64 && !vs.in_hr {
                    if lhs.kind == VK_IMM && rhs.kind == VK_LOCAL && cc == CC_AE {
                        if lhs.imm < vs_min_len_get(vs, rhs.local_idx) { return nip + tn; }
                        let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        x64_jcc(a, cc, tlbl);
                        if lhs.imm < 0xFFFFFFFFFFFFFFFF { vs_min_len_record(vs, rhs.local_idx, lhs.imm + 1); }
                        if has_qfact { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                        return nip + tn;
                    }
                    if lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && cc == CC_BE {
                        if rhs.imm < vs_min_len_get(vs, lhs.local_idx) { return nip + tn; }
                        let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        x64_jcc(a, cc, tlbl);
                        if rhs.imm < 0xFFFFFFFFFFFFFFFF { vs_min_len_record(vs, lhs.local_idx, rhs.imm + 1); }
                        if has_qfact { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                        return nip + tn;
                    }
                    if lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && cc == CC_B {
                        if rhs.imm <= vs_min_len_get(vs, lhs.local_idx) { return nip + tn; }
                        let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        x64_jcc(a, cc, tlbl);
                        vs_min_len_record(vs, lhs.local_idx, rhs.imm);
                        if has_qfact { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                        return nip + tn;
                    }
                }
                let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                x64_jcc(a, cc, tlbl);
                if has_qfact && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                return nip + tn;
            }
        }
        if cs && vs_can_fold_trap(cs, vs, spectre) {
            if next.opcode == 0x72 && vs.stack.len >= 1
                && vs.stack[vs.stack.len - 1].kind == VK_IMM && vs.stack[vs.stack.len - 1].imm == 0 {
                if vs_may_cold_trap(m, nip + 1, ins_end) {
                    let tn, tfi, targ, thas = vs_match_cold_trap(m, nip + 1, ins_end, cs.allow_traps);
                    if tn > 0 {
                        let _ = vs.stack.pop();
                        if known < 0 { return nip + 1 + tn; }
                        let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        x64_jcc(a, cc, tlbl);
                        if has_qfact && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                        return nip + 1 + tn;
                    }
                }
                if vs_may_or_cold_trap(m, nip + 1, ins_end) {
                    let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip + 1, ins_end, cs.allow_traps);
                    if or_ok {
                        if known < 0 { return nip + 1; }
                        let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        x64_jcc(a, cc, tlbl);
                        if has_qfact && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                        return nip + 1;
                    }
                }
            }
            if next.opcode == 0x20 || next.opcode == 0x23 || next.opcode == 0x41 || next.opcode == 0x42 {
                let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip, ins_end, cs.allow_traps);
                if or_ok {
                    if known < 0 {
                        vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: 0, .. });
                        return nip;
                    }
                    let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                    vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                    x64_jcc(a, cc, tlbl);
                    if has_qfact && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(qfact)); }
                    vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: 0, .. });
                    return nip;
                }
            }
        }
        if next.opcode == 0x04 && !vs_block_saves_height(vs, nip) {
            vs_seal_block_dom(vs, blocks);
            var was_cold_if = false;
            if cs && !spectre && vs_may_cold_call(m, ctx.fast_lbls, nip, ins_end) {
                let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, ctx.fast_lbls, nip, ins_end);
                if ck != 0 {
                    if vs_cold_call_stack_safe(vs, ck) {
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        return vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, memory64, cc, ck, cend, ccall, cargs, cbase, coff, ins_end);
                    }
                    was_cold_if = true;
                }
            }
            let defer_vp = !was_cold_if && vs_can_defer_vpair_across_if(a, vs, m, offsets, nip, ins_end);
            var sv_loc: i32 = -1;
            var sv_bbo = false;
            var sv_lo = VVal {};
            var sv_hi = VVal {};
            if defer_vp {
                sv_loc = vs.vpair_loc;
                sv_bbo = vs.vpair_bb_only;
                sv_lo = vs.vpair_lo;
                sv_hi = vs.vpair_hi;
                vs.vpair_loc = -1;
                vs.vpair_bb_only = false;
            }
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, !was_cold_if);
            vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
            vs_gpcache_flush(a, vs, offsets, !was_cold_if);
            let res_ip = vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc, has_qfact, qfact);
            if defer_vp {
                if sv_lo.kind == VK_REG { vs_free_reg(vs, sv_lo.reg); }
                if sv_hi.kind == VK_REG { vs_free_reg(vs, sv_hi.reg); }
                let bidx = blocks.len - 1;
                blocks[bidx].cold_keep_vpair = true;
                blocks[bidx].cold_vp_loc = sv_loc;
                blocks[bidx].cold_vp_bbo = sv_bbo;
                blocks[bidx].cold_vp_lo_kind = sv_lo.kind;
                blocks[bidx].cold_vp_lo_reg = sv_lo.reg;
                blocks[bidx].cold_vp_lo_imm = sv_lo.imm;
                blocks[bidx].cold_vp_hi_kind = sv_hi.kind;
                blocks[bidx].cold_vp_hi_reg = sv_hi.reg;
                blocks[bidx].cold_vp_hi_imm = sv_hi.imm;
            }
            return res_ip;
        }
        if blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
            || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, true);
            vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
            vs_gpcache_flush(a, vs, offsets, true);
            return vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
        }
    }
    if known != 0 {
        vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: if known > 0 { 1 } else { 0 }, .. });
        return nip;
    }
    // Guarantee a free register BEFORE cmp so spilling cannot clobber EFLAGS
    if lm == 0 && rm == 0 {
        while vs_find_free_reg(vs) < 0 && vs.stack.len > 0 {
            vs_spill_prefix(a, vs, offsets, 1);
        }
    }
    vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
    let dst = vs_alloc_reg(a, vs, offsets);
    x64_setcc(a, cc, dst);
    x64_movzx_r8(a, dst, dst);
    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
    return nip;
}

// Compare high 16 bits (`sh == 48`) or high 32 bits (`sh == 32`) of `lhs` against `c`.
// Uses single-insn `cmp word/dword [rbp+disp+6|4], imm` for unpinned stack locals,
// or non-destructive BMI2 `rorx dst, sr, sh; cmp dst16/32, imm` on registers (ISA >= 3).
fn vs_emit_shift_cmp_hi(a: X64Asm&, vs: X64VState&, offsets: const i32[:], lhs: VVal, sh: u8, c: u64) {
    if lhs.kind == VK_LOCAL && vs.local_reg[lhs.local_idx] < 0
        && vs_gpcache_find(vs, lhs.local_idx) < 0 && vs_gpconst_find(vs, lhs.local_idx) < 0 {
        let disp = vs_ldisp(vs, offsets, lhs.local_idx);
        if sh == 48 { x64_cmp_m16_i16(a, RBP, disp + 6, (c as! i16) as i32); }
        else { x64_alu_mi(a, false, 7, RBP, disp + 4, c as! i32); }
        return;
    }
    let sr, sown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
    var dst: u8 = 0;
    if sown && vs.gp_cache[sr] < 0 {
        dst = sr;
    } else {
        dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr));
    }
    x64_vex_rrr(a, 3, 3, true, 0xf0, dst, 0, sr);
    a.code.push(sh);
    if sh == 48 { x64_cmp_r16_i16(a, dst, (c as! i16) as i32); }
    else { x64_cmp_ri(a, false, dst, c as! i32); }
    vs_free_reg(vs, dst);
    if sown && sr != dst { vs_free_reg(vs, sr); }
}

fn vs_finish_shift_cmp(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    cmp_ip: i64,
    ins_end: i64,
    offsets: const i32[:],
    blocks: X64Block[>..<]&,
    traps: const X64Traps&,
    memory64: bool,
    spectre: bool,
    func_lbls: const i64[:],
    cs: ColdStubPool&?,
    fast_lbls: const i64[:],
    cc0: u8,
    lhs: VVal,
    sh: u8,
    c: u64,
    is_mem_lhs: bool,
) -> i64 {
    var cc = cc0;
    var nip = cmp_ip + 1;
    while nip < ins_end {
        if nip + 1 < ins_end && m.insns[nip].opcode == 0x21 && vs.local_forward[m.insns[nip].a]
            && m.insns[nip + 1].opcode == 0x20 && m.insns[nip + 1].a == m.insns[nip].a {
            nip += 2;
            continue;
        }
        if m.insns[nip].opcode == 0x45 {
            cc ^= 1;
            nip += 1;
            continue;
        }
        break;
    }
    let no_spill_needed = is_mem_lhs || lhs.kind == VK_REG || vs_find_free_reg(vs) >= 0;
    if nip < ins_end {
        let next = m.insns[nip];
        if next.opcode == 0x0D {
            if cs && !spectre && no_spill_needed {
                let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, fast_lbls, blocks, nip, ins_end);
                if bok && vs_cold_call_stack_safe(vs, 1) {
                    vs_seal_block_dom(vs, blocks);
                    vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
                    return vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, cc ^ 1, 1, bcall, bcall, bargs, 0, 0);
                }
            }
            let target = blocks[blocks.len - 1 - (next.a as i64)];
            vs_seal_block_dom(vs, blocks);
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, true);
            vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
            vs_gpcache_flush(a, vs, offsets, true);
            x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
            return nip + 1;
        }
        if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) && no_spill_needed {
            let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
            if tn > 0 {
                let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
                x64_jcc(a, cc, tlbl);
                return nip + tn;
            }
        }
        if next.opcode == 0x04 && !vs_block_saves_height(vs, nip) {
            vs_seal_block_dom(vs, blocks);
            var was_cold_if = false;
            if cs && !spectre && no_spill_needed {
                let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, fast_lbls, nip, ins_end);
                if ck != 0 {
                    if vs_cold_call_stack_safe(vs, ck) {
                        vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
                        return vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, cc, ck, cend, ccall, cargs, cbase, coff, ins_end);
                    }
                    was_cold_if = true;
                }
            }
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, !was_cold_if);
            vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
            vs_gpcache_flush(a, vs, offsets, !was_cold_if);
            return vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
        }
        if blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
            || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, true);
            vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
            vs_gpcache_flush(a, vs, offsets, true);
            return vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
        }
    }
    if lhs.kind != VK_REG {
        while vs_find_free_reg(vs) < 0 && vs.stack.len > 0 {
            vs_spill_prefix(a, vs, offsets, 1);
        }
    }
    vs_emit_shift_cmp_hi(a, vs, offsets, lhs, sh, c);
    let dst = vs_alloc_reg(a, vs, offsets);
    x64_setcc(a, cc, dst);
    x64_movzx_r8(a, dst, dst);
    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
    return nip;
}

// Native XMM float operand helpers: keep f32/f64 values in XMM registers without GP bounces.
fn vs_pop_float_raw(a: X64Asm&, vs: X64VState&, offsets: const i32[:], wide: bool, avoid_xmm: u32 = 0) -> VVal {
    if vs.stack.len > 0 { return vs.stack.pop(); }
    let x = vs_alloc_xmm(a, vs, offsets, avoid_xmm);
    if wide { x64_movsd_rm(a, x, RSP, 0); } else { x64_movss_rm(a, x, RSP, 0); }
    x64_add_ri(a, true, RSP, 8);
    return VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: x, is64: wide, .. };
}

fn vs_fval_to_xmm_ro(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, wide: bool, avoid_xmm: u32 = 0) -> u8, bool {
    if v.kind == VK_F32 || v.kind == VK_F64 {
        if (avoid_xmm & vs_reg_bit(v.reg)) == 0 { return v.reg, true; }
        let x = vs_alloc_xmm(a, vs, offsets, avoid_xmm | vs_reg_bit(v.reg));
        x64_sse_op(a, 0, 0x28, x, v.reg);
        vs_free_xmm(vs, v.reg);
        return x, true;
    }
    if v.kind == VK_LOCAL {
        let flr = if (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
        if flr >= 0 && (avoid_xmm & vs_reg_bit(flr as! u8)) == 0 {
            return flr as! u8, false;
        }
        let x = vs_alloc_xmm(a, vs, offsets, avoid_xmm);
        if flr >= 0 {
            x64_sse_op(a, 0, 0x28, x, flr as! u8);
        } else {
            let lr = vs.local_reg[v.local_idx];
            if lr >= 0 {
                if wide { x64_movq_xmm_gpr(a, x, lr as! u8); } else { x64_movd_xmm_gpr(a, x, lr as! u8); }
            } else {
                let cr = vs_gpcache_find(vs, v.local_idx, 0);
                if cr >= 0 {
                    if wide { x64_movq_xmm_gpr(a, x, cr as! u8); } else { x64_movd_xmm_gpr(a, x, cr as! u8); }
                } else {
                    let ci = if vs.gp_const_dirty { vs_gpconst_find(vs, v.local_idx) } else { -1 };
                    if ci >= 0 {
                        let bits = if wide { vs.gp_const_val[ci] } else { vs.gp_const_val[ci] & 0xFFFFFFFF };
                        if bits == 0 { x64_sse_op(a, 0x66, 0xEF, x, x); }
                        else if wide { x64_movsd_rip(a, x, x64_add_u64_rodata(a, bits)); }
                        else { x64_movss_rip(a, x, x64_add_u32_rodata(a, bits as! u32)); }
                    } else if wide {
                        x64_movsd_rm(a, x, RBP, vs_ldisp(vs, offsets, v.local_idx));
                    } else {
                        x64_movss_rm(a, x, RBP, vs_ldisp(vs, offsets, v.local_idx));
                    }
                }
            }
        }
        return x, true;
    }
    let x = vs_alloc_xmm(a, vs, offsets, avoid_xmm);
    if v.kind == VK_IMM {
        let bits = if wide { v.imm } else { v.imm & 0xFFFFFFFF };
        if bits == 0 {
            x64_sse_op(a, 0x66, 0xEF, x, x);
        } else if wide {
            x64_movsd_rip(a, x, x64_add_u64_rodata(a, bits));
        } else {
            x64_movss_rip(a, x, x64_add_u32_rodata(a, bits as! u32));
        }
        return x, true;
    }
    if wide { x64_movq_xmm_gpr(a, x, v.reg); } else { x64_movd_xmm_gpr(a, x, v.reg); }
    vs_free_reg(vs, v.reg);
    return x, true;
}

fn vs_fval_to_xmm_rw(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, wide: bool, avoid_xmm: u32 = 0) -> u8 {
    if (v.kind == VK_F32 || v.kind == VK_F64) && (avoid_xmm & vs_reg_bit(v.reg)) == 0 {
        return v.reg;
    }
    let x = vs_alloc_xmm(a, vs, offsets, avoid_xmm | (if v.kind == VK_F32 || v.kind == VK_F64 { vs_reg_bit(v.reg) } else { 0 }));
    if v.kind == VK_F32 || v.kind == VK_F64 {
        x64_sse_op(a, 0, 0x28, x, v.reg);
        vs_free_xmm(vs, v.reg);
    } else if v.kind == VK_IMM {
        let bits = if wide { v.imm } else { v.imm & 0xFFFFFFFF };
        if bits == 0 { x64_sse_op(a, 0x66, 0xEF, x, x); }
        else if wide { x64_movsd_rip(a, x, x64_add_u64_rodata(a, bits)); }
        else { x64_movss_rip(a, x, x64_add_u32_rodata(a, bits as! u32)); }
    } else if v.kind == VK_LOCAL {
        let flr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
        if flr >= 0 {
            x64_sse_op(a, 0, 0x28, x, flr as! u8);
        } else {
            let lr = vs.local_reg[v.local_idx];
            if lr >= 0 {
                if wide { x64_movq_xmm_gpr(a, x, lr as! u8); } else { x64_movd_xmm_gpr(a, x, lr as! u8); }
            } else {
                let cr = vs_gpcache_find(vs, v.local_idx, 0);
                if cr >= 0 {
                    if wide { x64_movq_xmm_gpr(a, x, cr as! u8); } else { x64_movd_xmm_gpr(a, x, cr as! u8); }
                } else {
                    let ci = if vs.gp_const_dirty { vs_gpconst_find(vs, v.local_idx) } else { -1 };
                    if ci >= 0 {
                        let bits = if wide { vs.gp_const_val[ci] } else { vs.gp_const_val[ci] & 0xFFFFFFFF };
                        if bits == 0 { x64_sse_op(a, 0x66, 0xEF, x, x); }
                        else if wide { x64_movsd_rip(a, x, x64_add_u64_rodata(a, bits)); }
                        else { x64_movss_rip(a, x, x64_add_u32_rodata(a, bits as! u32)); }
                    } else if wide {
                        x64_movsd_rm(a, x, RBP, vs_ldisp(vs, offsets, v.local_idx));
                    } else {
                        x64_movss_rm(a, x, RBP, vs_ldisp(vs, offsets, v.local_idx));
                    }
                }
            }
        }
    } else {
        if wide { x64_movq_xmm_gpr(a, x, v.reg); } else { x64_movd_xmm_gpr(a, x, v.reg); }
        vs_free_reg(vs, v.reg);
    }
    return x;
}

// Emit scalar FP binary op `dst op= rhs` directly in XMM (using RIP-relative rodata for constants & [RBP] for unpinned locals!).
const FLOAT_OPS: u8[6] = [0x58, 0x5C, 0x59, 0x5E, 0x5D, 0x5F]; // add, sub, mul, div, min, max

fn vs_emit_fbin_rhs(a: X64Asm&, vs: X64VState&, offsets: const i32[:], wide: bool, k: u16, dst_x: u8, rhs: VVal) {
    let prefix: u8 = if wide { 0xF2 } else { 0xF3 };
    let opc = FLOAT_OPS[k];
    if rhs.kind == VK_IMM {
        let bits = if wide { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
        let ro = if wide { x64_add_u64_rodata(a, bits) } else { x64_add_u32_rodata(a, bits as! u32) };
        x64_sse_scalar_rip(a, prefix, opc, dst_x, ro);
        return;
    }
    if rhs.kind == VK_LOCAL {
        let flr = if (rhs.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[rhs.local_idx] } else { -1 };
        if flr >= 0 {
            x64_sse_op(a, prefix, opc, dst_x, flr as! u8);
            return;
        }
        if vs.local_reg[rhs.local_idx] < 0 && vs_gpcache_find(vs, rhs.local_idx, 0) < 0 && vs_gpconst_find(vs, rhs.local_idx) < 0 {
            x64_sse_op_rm(a, prefix, opc, dst_x, RBP, vs_ldisp(vs, offsets, rhs.local_idx));
            return;
        }
    }
    let rx, rown = vs_fval_to_xmm_ro(a, vs, offsets, rhs, wide, vs_reg_bit(dst_x));
    x64_sse_op(a, prefix, opc, dst_x, rx);
    if rown { vs_free_xmm(vs, rx); }
}

// Scalar FP values use the same virtual slots as integers. Load directly
// from XMM/immediates/rodata/stack frames without bouncing through GP regs.
fn vs_load_float_val(a: X64Asm&, vs: X64VState&, offsets: const i32[:], v: VVal, x: u8, wide: bool) {
    if v.kind == VK_F32 || v.kind == VK_F64 {
        if v.reg != x { x64_sse_op(a, 0, 0x28, x, v.reg); }
        vs_free_xmm(vs, v.reg);
        return;
    }
    if v.kind == VK_IMM {
        let bits = if wide { v.imm } else { v.imm & 0xFFFFFFFF };
        if bits == 0 {
            x64_sse_op(a, 0x66, 0xEF, x, x); // pxor x, x (+0.0)
        } else if wide {
            let ro = x64_add_u64_rodata(a, bits);
            x64_movsd_rip(a, x, ro);
        } else {
            let ro = x64_add_u32_rodata(a, bits as! u32);
            x64_movss_rip(a, x, ro);
        }
        return;
    }
    if v.kind == VK_LOCAL {
        let flr = if (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
        if flr >= 0 {
            x64_sse_op(a, 0, 0x28, x, flr as! u8);
            return;
        }
        if vs.local_reg[v.local_idx] < 0
            && vs_gpcache_find(vs, v.local_idx) < 0 && vs_gpconst_find(vs, v.local_idx) < 0 {
            x64_sse_op_rm(a, if wide { 0xF2 } else { 0xF3 }, 0x10, x, RBP, vs_ldisp(vs, offsets, v.local_idx));
            return;
        }
    }
    let r, owned = vs_vval_to_readonly(a, vs, offsets, v, wide);
    if wide { x64_movq_xmm_gpr(a, x, r); }
    else { x64_movd_xmm_gpr(a, x, r); }
    if owned { vs_free_reg(vs, r); }
}

fn vs_pop_float(a: X64Asm&, vs: X64VState&, offsets: const i32[:], x: u8, wide: bool) {
    let v = vs_pop_float_raw(a, vs, offsets, wide);
    vs_load_float_val(a, vs, offsets, v, x, wide);
}

// Emit ucomisd/ucomiss lx, rhs using a prepared rhs mode:
// 0 = reg rx, 1 = self lx, 3 = rodata [rip+ro], 4 = stack [rbp+disp].
fn vs_emit_ucomi_prepared(a: X64Asm&, wide: bool, lx: u8, mode: u8, rx: u8, disp_or_ro: i64) {
    if mode == 1 {
        if wide { x64_ucomisd(a, lx, lx); } else { x64_ucomiss(a, lx, lx); }
    } else if mode == 3 {
        if wide { x64_sse_rip(a, 0x2E, lx, disp_or_ro); }
        else { x64_ucomiss_rip(a, lx, disp_or_ro); }
    } else if mode == 4 {
        x64_sse_op_rm(a, if wide { 0x66 } else { 0 }, 0x2E, lx, RBP, disp_or_ro as! i32);
    } else {
        if wide { x64_ucomisd(a, lx, rx); } else { x64_ucomiss(a, lx, rx); }
    }
}

// Look back through pure address arithmetic for a packed snapshot or two
// adjacent stores. Return either two GP registers or the number of packed
// chunks in XMM8..9. A shared memory can change between stores and a copy.
fn vs_copy_prefix(vs: const X64VState&, m: const wdec::Module&, ip: i64,
                  memory64: bool, n: u64, library: bool) -> i8, i8, i64 {
    // At 17..31 bytes the tail load would still overlap the prefix.
    if !library || (n > 16 && n < 32) || vs.in_hr || ip < vs.body_start+9 || m.imported_memories != 0 ||
        m.memories.len == 0 || m.memories[0].shared { return -1, -1, 0; }
    let literal: u16 = if memory64 { 0x42 } else { 0x41 };
    let add: u16 = if memory64 { 0x7C } else { 0x6A };
    let src = m.insns[ip-2];
    if src.opcode != 0x20 || m.insns[ip-1].opcode != literal { return -1, -1, 0; }
    var end = ip-2;
    while end > vs.body_start && ip-end < 8 {
        let op = m.insns[end-1].opcode;
        if op != 0x20 && op != literal && op != add && op != add+1 { break; }
        end -= 1;
    }
    // Address arithmetic leaves XMM8..9 intact. Do not fall back to GP
    // forwarding here: dead fields may never have reached their GP locals.
    if end == vs.packed_store_end {
        if src.a == vs.packed_base && n <= vs.packed_bytes { return -1, -1, (n/16) as i64; }
        return -1, -1, 0;
    }
    if end < vs.body_start+6 { return -1, -1, 0; }
    var regs: i8[2] = [-1, -1];
    for i in 0..2 {
        let pos = end-6+3*i;
        let addr = m.insns[pos];
        let val = m.insns[pos+1];
        let store = m.insns[pos+2];
        if addr.opcode != 0x20 || addr.a != src.a || val.opcode != 0x20 ||
            (store.opcode != 0x37 && store.opcode != 0x39) || store.b != 0 ||
            store.u64_val != (i as u64)*8 { return -1, -1, 0; }
        let gpr = vs.local_reg[val.a];
        if gpr >= 0 {
            regs[i] = gpr;
        } else if (val.a as i64) < vs.flocal_reg.len && vs.flocal_reg[val.a] >= 0 && vs.flocal_is64[val.a] {
            regs[i] = 16 + vs.flocal_reg[val.a];
        } else {
            return -1, -1, 0;
        }
    }
    return regs[0], regs[1], 0;
}

fn vs_emit_br_table_big(a: X64Asm&, m: const wdec::Module&, ins: const wdec::Instruction&,
                        blocks: const X64Block[:], n: i64, def_lbl: i64, spectre: bool, store_mode: bool) {
    var targets: i64[>..] = [];
    for k in 0..n {
        let lbl_d = m.u32_pool[wdec::pool_start(ins) + k];
        let target = blocks[blocks.len - 1 - (lbl_d as i64)];
        targets.push(if target.is_loop { target.start_lbl } else { target.end_lbl });
    }
    x64_emit_br_table_pic(a, targets, def_lbl, spectre, store_mode);
}

// Store a table-0 index VVal into [R15 + 960] without clobbering any reg in `live_args_mask`.
fn vs_store_disp_idx(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx_v: VVal, live_args_mask: u32) {
    if idx_v.kind == VK_REG {
        x64_mov_mr(a, true, R15, FAST_DISP_SLOT, idx_v.reg);
    } else if idx_v.kind == VK_IMM && (!idx_v.is64 || vs_fits_i32(idx_v.imm)) {
        x64_mov_mi32(a, true, R15, FAST_DISP_SLOT, idx_v.imm as! i32);
    } else if idx_v.kind == VK_LOCAL && vs.local_reg[idx_v.local_idx] >= 0 {
        x64_mov_mr(a, true, R15, FAST_DISP_SLOT, vs.local_reg[idx_v.local_idx] as! u8);
    } else {
        let fr = vs_find_free_reg(vs, live_args_mask);
        if fr >= 0 {
            let r = fr as! u8;
            if idx_v.kind == VK_IMM { x64_mov_ri64(a, r, idx_v.imm); }
            else { x64_mov_rm(a, !vs.local_is_32[idx_v.local_idx], r, RBP, vs_ldisp(vs, offsets, idx_v.local_idx)); }
            x64_mov_mr(a, true, R15, FAST_DISP_SLOT, r);
        } else {
            x64_push(a, RAX);
            if idx_v.kind == VK_IMM { x64_mov_ri64(a, RAX, idx_v.imm); }
            else { x64_mov_rm(a, !vs.local_is_32[idx_v.local_idx], RAX, RBP, vs_ldisp(vs, offsets, idx_v.local_idx)); }
            x64_mov_mr(a, true, R15, FAST_DISP_SLOT, RAX);
            x64_pop(a, RAX);
        }
    }
}


// Fast-path scalar-only direct call (0..5 scalar params, 0 v128 params): avoids
// zero-initializing args[16]/s_args[12]/v_args[4] (~1 KiB) and double-copying VVals.
fn vs_step_fast_scalar_call(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    fidx: i64,
    tidx: u32,
    n: i64,
    i32_m: u32,
) -> i64 {
    let fty = m.subtypes[tidx];
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let is_gf = fidx < ctx.guard_funcs.len && ctx.guard_funcs[fidx].global_idx >= 0;
    var s_args: VVal[5] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
    var arg_reg_mask: u32 = 0;
    var arg_xmm_mask: u32 = 0;
    let n_on_vs = if vs.stack.len < n { vs.stack.len } else { n };
    let in_loop = blocks.len > 0 && blocks[blocks.len - 1].is_loop;
    let inline_leaf = ip != vs.reuse.cached_ip && ip != vs.reuse.repeat_ip
        && numeric_can_inline(a, fidx, ctx.library_stack_trap, vs.inline_budget, in_loop);
    var combine: i8 = -1;
    let n_on_rsp = n - n_on_vs;
    var k = n - 1;
    while k >= n_on_rsp {
        let av = vs.stack.pop();
        if av.kind == VK_REG { arg_reg_mask |= vs_reg_bit(av.reg); }
        else if av.kind == VK_LOCAL {
            let alr = vs.local_reg[av.local_idx];
            if alr >= 0 && ((alr as! u8) == RDI || (alr as! u8) == R11) {
                arg_reg_mask |= vs_reg_bit(alr as! u8);
            }
        } else if av.kind == VK_F32 || av.kind == VK_F64 { arg_xmm_mask |= vs_reg_bit(av.reg); }
        s_args[k] = av;
        k -= 1;
    }
    if vs.gp_cache_dirty || vs.gp_const_dirty {
        for ki in n_on_rsp..n {
            if s_args[ki].kind == VK_LOCAL && vs.local_reg[s_args[ki].local_idx] < 0 {
                vs_gpcache_flush_local(a, vs, offsets, s_args[ki].local_idx);
            }
        }
    }
    if n_on_rsp > 0 {
        if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
        var rk = n_on_rsp - 1;
        while rk >= 0 {
            let pref = VS_FAST_ARGS[rk];
            var r: u8 = 0;
            if (arg_reg_mask & vs_reg_bit(pref)) == 0 {
                r = pref;
            } else {
                var alt: i32 = -1;
                for fsi in 0..5 {
                    let fr = VS_FAST_ARGS[fsi];
                    if (arg_reg_mask & vs_reg_bit(fr)) == 0 { alt = fr as i32; break; }
                }
                r = if alt >= 0 { alt as! u8 } else { vs_alloc_reg(a, vs, offsets, arg_reg_mask) };
            }
            vs_gpcache_evict_reg(a, vs, offsets, r);
            vs.live_mask |= vs_reg_bit(r);
            x64_pop(a, r);
            arg_reg_mask |= vs_reg_bit(r);
            s_args[rk] = VVal { kind: VK_REG, reg: r, .. };
            rk -= 1;
        }
    } else if vs.stack.len > 0 {
        var need_flush = false;
        let has_floc = vs.flocal_pinned_mask != 0;
        let has_volp = vs.vol_pinned_mask != 0;
        for j in 0..vs.stack.len {
            let vk = vs.stack[j].kind;
            if vk == VK_REG || vk == VK_XMM || vk == VK_F32 || vk == VK_F64
                || (vk == VK_VLOCAL && vs.vlocal_reg[vs.stack[j].local_idx] >= 0)
                || (has_floc && vk == VK_LOCAL && (vs.stack[j].local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[vs.stack[j].local_idx] >= 0) {
                need_flush = true;
                break;
            }
            if has_volp && vk == VK_LOCAL {
                let slr = vs.local_reg[vs.stack[j].local_idx];
                if slr >= 0 && (vs.vol_pinned_mask & vs_reg_bit(slr as! u8)) != 0 {
                    need_flush = true;
                    break;
                }
            }
        }
        if need_flush {
            if inline_leaf && in_loop && !vs.in_hr && !vs.save_heights && !vs.has_shared_regs &&
                vs.stack.len == 1 && vs.stack[0].kind == VK_REG && ip + 2 < ins_end {
                let op2 = m.insns[ip + 1].opcode;
                let dest = m.insns[ip + 2];
                if (op2 == 0x6A || op2 == 0x73) && dest.opcode == 0x21 &&
                    (vs_insn_live(vs, ip + 2) & IL_DEAD_DEF) == 0 &&
                    !vs.local_forward[dest.a] && vs.local_reg[dest.a] >= 0 {
                    combine = vs.local_reg[dest.a];
                    for j in 0..n { if s_args[j].kind != VK_REG { combine = -1; } }
                    if combine >= 0 {
                        let lhs = vs.stack.pop();
                        x64_mov_rr(a, false, combine as u8, lhs.reg);
                        vs_free_reg(vs, lhs.reg);
                        vs_bound_kill(vs, dest.a);
                        vs_gpcache_kill_local(vs, dest.a);
                    }
                }
            }
            vs_flush(a, vs, offsets);
        } else if vs.gp_cache_dirty || vs.gp_const_dirty || vs.vcache_active {
            for j in 0..vs.stack.len {
                let vj = vs.stack[j];
                if vj.kind == VK_LOCAL && vs.local_reg[vj.local_idx] < 0 {
                    vs_gpcache_flush_local(a, vs, offsets, vj.local_idx);
                } else if vj.kind == VK_VLOCAL && vs.vlocal_reg[vj.local_idx] < 0 {
                    vs_vcache_flush_local(a, vs, offsets, vj.local_idx);
                }
            }
        }
    }
    var is_sib_tail = false;
    var sib_skip: i64 = 1;
    if vs.fast_ret_kind != 0 && n_on_rsp == 0 && vs.stack.len == 0
        && !vs.in_hr && !vs.store_mode && !inline_leaf
        && ip != vs.reuse.cached_ip && ip != vs.reuse.repeat_ip
        && ip + 1 < ins_end {
        let nop_t = m.insns[ip + 1].opcode;
        if nop_t == 0x0F || (nop_t == 0x0B && blocks.len == 1) {
            let c_rk: u8 = if fty.len2 == 0 { 1 }
                else if fty.len2 == 2 { 4 }
                else if m.val_types[fty.start2].kind == wtype::ValKind.V128 { 3 }
                else { 2 };
            if c_rk == vs.fast_ret_kind {
                var in_try = false;
                for b in blocks {
                    if b.opcode == 0x1F { in_try = true; break; }
                }
                if !in_try && (!a.exceptions || (fidx < a.can_throw.len && (a.can_throw[fidx] || a.tail_target[fidx]))) {
                    is_sib_tail = true;
                    sib_skip = if nop_t == 0x0F { 2 } else { 1 };
                }
            }
        }
    }
    if is_sib_tail {
        if n > 0 { vs_place_fast_args(a, vs, offsets, s_args[..n], n, i32_m); }
        vs.stack.clear();
        vs.live_mask = 0;
        vs.xmm_live_mask = 0;
        vs_vcache_clear(vs);
        vs_gpcache_clear(vs);
        if vs.frameless || vs.push_frame {
            var ri = vs.saved_regs.len - 1;
            while ri >= 0 { x64_pop(a, vs.saved_regs[ri]); ri -= 1; }
            if vs.push_frame { x64_pop(a, RBP); }
        } else {
            if vs.saved_regs.len > 0 { vs_emit_restore_callee(a, vs); }
            a.code.push(0xc9);
        }
        x64_jmp(a, ctx.fast_lbls[fidx]);
        x64_flush_bounds_island(a);
        return ip + sib_skip;
    }
    if vs.vpair_loc >= 0 || vs.vcache_active { vs_vcache_flush(a, vs, offsets, !is_gf); }
    if is_gf || (a.exceptions && (fidx >= a.can_throw.len || a.can_throw[fidx])) {
        vs_gpcache_flush(a, vs, offsets, false);
    }
    if n > 0 {
        vs_gpcache_clear(vs);
        vs_place_fast_args(a, vs, offsets, s_args[..n], n, i32_m);
    }
    vs_vcache_clear(vs);
    vs.live_mask &= ~arg_reg_mask;
    vs.xmm_live_mask &= ~arg_xmm_mask;
    vs_gpcache_clear(vs);
    if vs.pinned_vlocals.len > 0 || vs.pinned_flocals.len > 0 { vs_spill_xmm_caller(a, vs, offsets, ip); }
    if ip == vs.reuse.cached_ip {
        let hit = x64_new_label(a);
        x64_mov_rm(a, true, RAX, RBP, vs.reuse.spare_disp);
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_NE, hit);
        x64_call(a, ctx.fast_lbls[fidx]);
        x64_mov_mr(a, false, RBP, vs.reuse.spare_disp, RAX);
        x64_mov_mi32(a, false, RBP, vs.reuse.spare_disp + 4, 1);
        x64_bind(a, hit);
        x64_mov_rr(a, false, RAX, RAX);
    } else if ip == vs.reuse.repeat_ip {
        x64_mov_rm(a, false, RAX, RBP, vs.reuse.repeat_disp);
    } else if inline_leaf {
        var leaf = a.numeric_leaves[fidx];
        if combine >= 0 { leaf.reserve += 8; }
        if (leaf.reserve as i32) > vs.checked_inline_reserve || vs.stack.len > 0 || vs.save_heights {
            numeric_stack_check(a, leaf, ctx.library_stack_trap);
            if vs.stack.len == 0 && !vs.save_heights {
                vs.checked_inline_reserve = leaf.reserve as i32;
            }
        }
        vs.inline_budget -= (leaf.len as i64) + 24;
        let start = leaf.start as i64;
        a.code.append(a.numeric_code[start..start + (leaf.len as i64)]);
    } else {
        vs.checked_inline_reserve = 0;
        if !a.free_r13_r14 && !a.free_r14 && !a.exceptions && a.native_program
            && (vs.pinned_mask & vs_reg_bit(R14)) != 0
            && ((fidx < a.always_throws.len && a.always_throws[fidx])
                || (ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x00)) {
            x64_reset_r14(a, 1024);
        }
        x64_call(a, ctx.fast_lbls[fidx]);
    }
    if ctx.library_stack_trap >= 0 && !ctx.spectre && !vs.in_hr && !vs.save_heights &&
        fidx < a.checked_leaves.len && a.checked_leaves[fidx] && ip >= vs.body_start + 2 &&
        vs.stack.len == 0 && ip >= vs.reuse.repeat_ip {
        if ip != vs.reuse.repeat_ip {
            let site = vs_pair_source(m, vs.body_start, ip);
            vs.reuse.source = -1;
            if site >= 0 {
                let fi = m.insns[site].a;
                if fi < a.stable_pairs.len && a.stable_pairs[fi] { vs.reuse.source = fi as i64; }
            }
        }
        let target = vs_repeat_target(a, m, ip, ins_end, vs.reuse.source);
        if target >= 0 {
            vs.reuse.repeat_ip = target;
            vs.reuse.repeat_disp = vs_ldisp(vs, offsets, m.insns[ip + 1].a);
            x64_mov_mr(a, true, RBP, vs.reuse.repeat_disp, RAX);
        }
    }
    if vs.pinned_vlocals.len > 0 || vs.pinned_flocals.len > 0 { vs_reload_xmm_caller(a, vs, offsets, ip); }
    if a.exceptions && ctx.handler >= 0 && (fidx >= a.can_throw.len || a.can_throw[fidx]) {
        x64_test_rr(a, false, R11, R11);
        x64_jcc(a, CC_NE, ctx.handler);
    }
    if combine >= 0 {
        if m.insns[ip + 1].opcode == 0x6A { x64_add_rr(a, false, combine as u8, RAX); }
        else { x64_xor_rr(a, false, combine as u8, RAX); }
        return ip + 3;
    }
    if fty.len2 == 1 {
        let rk = m.val_types[fty.start2].kind;
        if rk == wtype::ValKind.V128 {
            vs.xmm_live_mask |= vs_reg_bit(0);
            vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
        } else {
            vs.live_mask |= vs_reg_bit(RAX);
            vs.stack.push(VVal { kind: VK_REG, reg: RAX, zext32: rk == wtype::ValKind.I32, .. });
        }
    } else if fty.len2 == 2 {
        vs.live_mask |= vs_reg_bit(RAX) | vs_reg_bit(RDX);
        vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
        vs.stack.push(VVal { kind: VK_REG, reg: RDX, .. });
    }
    return ip + 1;
}

// Cold call / indirect-call / tail-call / guard-call path extracted out of vs_step so
// vs_step does not zero-initialize ~2.6 KiB of call-arg VVal[...] arrays on every instruction.
fn vs_step_calls(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&?,
) -> bool, i64 {
    let insns = m.insns[..];
    let ins = insns[ip];
    let op = ins.opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    // Early-exit global-zero identity or void guard call: 2-instruction fast path + out-of-line cold stub!
    let cs = cold_stubs;
    if cs && op == 0x10 && vs.callee_saved_calls && vs.xmm_live_mask == 0
        && vs.flocal_pinned_mask == 0
        && (ins.a as i64) < ctx.guard_funcs.len && ctx.guard_funcs[ins.a].global_idx >= 0 {
        if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
        let gi = ctx.guard_funcs[ins.a];
        let arg1 = vs_pop_raw(a, vs, offsets);
        let m1 = if arg1.kind == VK_REG { vs_reg_bit(arg1.reg) } else { 0 };
        let arg0 = vs_pop_raw(a, vs, offsets, m1);
        if gi.is_void {
            var a1_mode: u8 = 0;
            var a1_reg: u8 = 0;
            var a1_disp: i32 = 0;
            var a1_imm: u64 = 0;
            if arg1.kind == VK_REG {
                a1_mode = 0;
                a1_reg = arg1.reg;
            } else if arg1.kind == VK_IMM {
                a1_mode = 1;
                a1_imm = arg1.imm;
            } else {
                let lr = vs.local_reg[arg1.local_idx];
                if lr >= 0 { a1_mode = 0; a1_reg = lr as! u8; }
                else {
                    let cr = vs_gpcache_find(vs, arg1.local_idx, 0);
                    if cr >= 0 { a1_mode = 0; a1_reg = cr as! u8; }
                    else {
                        vs_gpcache_flush_local(a, vs, offsets, arg1.local_idx);
                        a1_mode = 2; a1_disp = vs_ldisp(vs, offsets, arg1.local_idx);
                    }
                }
            }
            let m0 = if arg0.kind == VK_REG { vs_reg_bit(arg0.reg) } else { 0 };
            var gpc_mask: u32 = 0;
            if vs.gp_cache_dirty {
                for r in VS_SCRATCH_REGS {
                    if vs.gp_cache[r] >= 0 { gpc_mask |= vs_reg_bit(r); }
                }
            }
            let live_below = (vs.live_mask & ~m0 & ~m1) | gpc_mask | vs.vol_pinned_mask;
            var vc_mask: u16 = vs.xmm_pinned_mask as! u16;
            for i in 0..vs.vcache_count {
                if vs.vcache_locals[i] >= 0 { vc_mask |= vs_reg_bit(vs.vcache_regs[i] as! u8) as! u16; }
            }
            var a0_mode: u8 = 0;
            var a0_reg: u8 = 0;
            var a0_disp: i32 = 0;
            var a0_imm: u64 = 0;
            if arg0.kind == VK_REG {
                a0_mode = 0;
                a0_reg = arg0.reg;
            } else if arg0.kind == VK_IMM {
                a0_mode = 1;
                a0_imm = arg0.imm;
            } else {
                let lr = vs.local_reg[arg0.local_idx];
                if lr >= 0 { a0_mode = 0; a0_reg = lr as! u8; }
                else {
                    let cr = vs_gpcache_find(vs, arg0.local_idx, 0);
                    if cr >= 0 { a0_mode = 0; a0_reg = cr as! u8; }
                    else {
                        vs_gpcache_flush_local(a, vs, offsets, arg0.local_idx);
                        a0_mode = 2; a0_disp = vs_ldisp(vs, offsets, arg0.local_idx);
                    }
                }
            }
            let cold_lbl = x64_new_label(a);
            let resume_lbl = x64_new_label(a);
            let gbase, gdisp = x64_global_address(a,gi.global_idx);
            x64_cmp_mi8(a, gi.is64, gbase, gdisp, 0);
            x64_jcc(a, CC_NE, cold_lbl);
            x64_bind(a, resume_lbl);
            if arg0.kind == VK_REG { vs_free_reg(vs, arg0.reg); }
            if arg1.kind == VK_REG { vs_free_reg(vs, arg1.reg); }
            cs.guards.push(ColdGuardStub {
                cold_lbl: cold_lbl,
                resume_lbl: resume_lbl,
                func_lbl: ctx.func_lbls[ins.a],
                is_void: true,
                arg0_mode: a0_mode,
                arg0_reg: a0_reg,
                arg0_disp: a0_disp,
                arg0_imm: a0_imm,
                arg1_mode: a1_mode,
                arg1_reg: a1_reg,
                arg1_disp: a1_disp,
                arg1_imm: a1_imm,
                live_below: live_below,
                vcache_mask: vc_mask,
                ..
            });
            return true, ip + 1;
        }
        let dst = vs_vval_to_writable(a, vs, offsets, arg0, true, m1);
        var a1_mode: u8 = 0;
        var a1_reg: u8 = 0;
        var a1_disp: i32 = 0;
        var a1_imm: u64 = 0;
        if arg1.kind == VK_REG {
            a1_mode = 0;
            a1_reg = arg1.reg;
        } else if arg1.kind == VK_IMM {
            a1_mode = 1;
            a1_imm = arg1.imm;
        } else {
            let lr = vs.local_reg[arg1.local_idx];
            if lr >= 0 { a1_mode = 0; a1_reg = lr as! u8; }
            else {
                let cr = vs_gpcache_find(vs, arg1.local_idx, 0);
                if cr >= 0 { a1_mode = 0; a1_reg = cr as! u8; }
                else {
                    vs_gpcache_flush_local(a, vs, offsets, arg1.local_idx);
                    a1_mode = 2; a1_disp = vs_ldisp(vs, offsets, arg1.local_idx);
                }
            }
        }
        var gpc_mask: u32 = 0;
        if vs.gp_cache_dirty {
            for r in VS_SCRATCH_REGS {
                if vs.gp_cache[r] >= 0 && r != dst { gpc_mask |= vs_reg_bit(r); }
            }
        }
        let live_below = (vs.live_mask & ~vs_reg_bit(dst) & ~m1) | gpc_mask | (vs.vol_pinned_mask & ~vs_reg_bit(dst));
        var vc_mask: u16 = vs.xmm_pinned_mask as! u16;
        for i in 0..vs.vcache_count {
            if vs.vcache_locals[i] >= 0 { vc_mask |= vs_reg_bit(vs.vcache_regs[i] as! u8) as! u16; }
        }
        // Coalesce immediately chained identity guard calls (optionally separated by i64.const off; i64.add).
        var cur_ip = ip + 1;
        let chain_start = cs.chain.len as i32;
        var chain_len: u16 = 0;
        var total_add: i64 = 0;
        while chain_len < 32 {
            if cur_ip + 1 < ins_end && insns[cur_ip].opcode == 0x42
                && insns[cur_ip + 1].opcode == 0x10 && insns[cur_ip + 1].a == ins.a {
                cs.chain.push(GuardChainStep { add_off: 0, arg1_imm: insns[cur_ip].u64_val });
                chain_len += 1;
                cur_ip += 2;
            } else if cur_ip + 3 < ins_end && insns[cur_ip].opcode == 0x42
                && insns[cur_ip + 1].opcode == 0x7C && insns[cur_ip + 2].opcode == 0x42
                && insns[cur_ip + 3].opcode == 0x10 && insns[cur_ip + 3].a == ins.a
                && vs_fits_i32(insns[cur_ip].u64_val) {
                let off = (insns[cur_ip].u64_val as! i32) as i64;
                let next_total = total_add + off;
                if next_total < -2147483648 || next_total > 2147483647 { break; }
                total_add = next_total;
                cs.chain.push(GuardChainStep { add_off: insns[cur_ip].u64_val, arg1_imm: insns[cur_ip + 2].u64_val });
                chain_len += 1;
                cur_ip += 4;
            } else {
                break;
            }
        }
        let cold_lbl = x64_new_label(a);
        let resume_lbl = x64_new_label(a);
        let gbase2, gdisp2 = x64_global_address(a,gi.global_idx);
        x64_cmp_mi8(a, gi.is64, gbase2, gdisp2, 0);
        x64_jcc(a, CC_NE, cold_lbl);
        if total_add != 0 {
            x64_add_ri(a, true, dst, total_add as! i32);
        }
        x64_bind(a, resume_lbl);
        if arg1.kind == VK_REG { vs_free_reg(vs, arg1.reg); }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        cs.guards.push(ColdGuardStub {
            cold_lbl: cold_lbl,
            resume_lbl: resume_lbl,
            func_lbl: ctx.func_lbls[ins.a],
            dst: dst,
            arg1_mode: a1_mode,
            arg1_reg: a1_reg,
            arg1_disp: a1_disp,
            arg1_imm: a1_imm,
            live_below: live_below,
            vcache_mask: vc_mask,
            chain_start: chain_start,
            chain_len: chain_len,
            ..
        });
        return true, cur_ip;
    }

    // Fast internal register-ABI direct call (`0x10 call`): pass first 0..5 scalar params in
    // [RDI, RDX, RCX, RAX, R11] (extras 5..11 on [RSP], caller-cleaned) and 0..4 v128 params in
    // [XMM0..XMM3], return void, scalar in RAX, v128 in XMM0, or 2 scalars in (RAX, RDX).
    if op == 0x10 && vs.callee_saved_calls
        && (ins.a as i64) < ctx.fast_lbls.len && ctx.fast_lbls[ins.a] >= 0 {
        let fidx = ins.a as i64;
        let tidx = m.functions[fidx - (m.imported_funcs as i64)];
        let fty = m.subtypes[tidx];
        let n = fty.len1;
        if n <= 5 {
            var has_v128 = false;
            var i32_m: u32 = 0;
            for i in 0..n {
                let vk = m.val_types[fty.start1 + i].kind;
                if vk == wtype::ValKind.V128 { has_v128 = true; break; }
                if vk == wtype::ValKind.I32 { i32_m |= (1 as u32) << (i as u32); }
            }
            if !has_v128 {
                return true, vs_step_fast_scalar_call(a, vs, m, ip, blocks, ctx, fidx, tidx, n, i32_m);
            }
        }
        let is_gf = fidx < ctx.guard_funcs.len && ctx.guard_funcs[fidx].global_idx >= 0;
        var slot_idx: i8[16] = [0; 16];
        var ns: i64 = 0;
        var nv: i64 = 0;
        for i in 0..n {
            if m.val_types[fty.start1 + i].kind == wtype::ValKind.V128 {
                slot_idx[i] = nv as! i8;
                nv += 1;
            } else {
                slot_idx[i] = ns as! i8;
                ns += 1;
            }
        }
        let extra_s = if ns > 5 { ns - 5 } else { 0 };
        if extra_s == 0 || vs.stack.len >= n {
        var args: VVal[16] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
        var arg_reg_mask: u32 = 0;
        var arg_xmm_mask: u32 = 0;
        let n_on_vs = if vs.stack.len < n { vs.stack.len } else { n };
        let in_loop = blocks.len > 0 && blocks[blocks.len-1].is_loop;
        let inline_leaf = ip != vs.reuse.cached_ip && ip != vs.reuse.repeat_ip &&
                          numeric_can_inline(a, fidx, ctx.library_stack_trap, vs.inline_budget, in_loop);
        var combine: i8 = -1;
        let n_on_rsp = n - n_on_vs;
        var k = n - 1;
        while k >= n_on_rsp {
            let av = vs.stack.pop();
            if av.kind == VK_REG { arg_reg_mask |= vs_reg_bit(av.reg); }
            else if av.kind == VK_LOCAL {
                let alr = vs.local_reg[av.local_idx];
                if alr >= 0 && ((alr as! u8) == RDI || (alr as! u8) == R11) {
                    arg_reg_mask |= vs_reg_bit(alr as! u8);
                }
            } else if av.kind == VK_XMM || av.kind == VK_F32 || av.kind == VK_F64 { arg_xmm_mask |= vs_reg_bit(av.reg); }
            args[k] = av;
            k -= 1;
        }
        // Flush any dirty cached locals referenced by call args BEFORE popping into arg regs!
        for k in n_on_rsp..n {
            if args[k].kind == VK_LOCAL && vs.local_reg[args[k].local_idx] < 0 {
                vs_gpcache_flush_local(a, vs, offsets, args[k].local_idx);
            } else if args[k].kind == VK_VLOCAL && vs.vlocal_reg[args[k].local_idx] < 0 {
                vs_vcache_flush_local(a, vs, offsets, args[k].local_idx);
            }
        }
        if n_on_rsp > 0 {
            if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
            // vs.stack is empty (and extra_s == 0); pop remaining args from [RSP] into target arg regs where free
            var rk = n_on_rsp - 1;
            while rk >= 0 {
                if m.val_types[fty.start1 + rk].kind == wtype::ValKind.V128 {
                    let pref_x = slot_idx[rk] as! u8;
                    var vx: u8 = 0;
                    if (arg_xmm_mask & vs_reg_bit(pref_x)) == 0 {
                        vx = pref_x;
                        vs.xmm_live_mask |= vs_reg_bit(vx);
                    } else {
                        vx = vs_alloc_xmm(a, vs, offsets, arg_xmm_mask);
                    }
                    x64_movdqu_rm(a, vx, RSP, 0);
                    x64_add_ri(a, true, RSP, 16);
                    arg_xmm_mask |= vs_reg_bit(vx);
                    args[rk] = VVal { kind: VK_XMM, reg: vx, .. };
                } else {
                    let pref = VS_FAST_ARGS[slot_idx[rk] as i64];
                    var r: u8 = 0;
                    if (arg_reg_mask & vs_reg_bit(pref)) == 0 {
                        r = pref;
                    } else {
                        var alt: i32 = -1;
                        for fsi in 0..5 {
                            let fr = VS_FAST_ARGS[fsi];
                            if (arg_reg_mask & vs_reg_bit(fr)) == 0 { alt = fr as i32; break; }
                        }
                        r = if alt >= 0 { alt as! u8 } else { vs_alloc_reg(a, vs, offsets, arg_reg_mask) };
                    }
                    vs_gpcache_evict_reg(a, vs, offsets, r);
                    vs.live_mask |= vs_reg_bit(r);
                    x64_pop(a, r);
                    arg_reg_mask |= vs_reg_bit(r);
                    args[rk] = VVal { kind: VK_REG, reg: r, .. };
                }
                rk -= 1;
            }
        } else if vs.stack.len > 0 {
            // Spill below-call vstack items ONLY if any holds a caller-saved GP, XMM scratch, volatile pinned local, or pinned v128 local.
            var need_flush = false;
            for j in 0..vs.stack.len {
                let vk = vs.stack[j].kind;
                if vk == VK_REG || vk == VK_XMM || vk == VK_F32 || vk == VK_F64
                    || (vk == VK_VLOCAL && vs.vlocal_reg[vs.stack[j].local_idx] >= 0)
                    || (vk == VK_LOCAL && (vs.stack[j].local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[vs.stack[j].local_idx] >= 0) {
                    need_flush = true;
                    break;
                }
                if vk == VK_LOCAL {
                    let slr = vs.local_reg[vs.stack[j].local_idx];
                    if slr >= 0 && (vs.vol_pinned_mask & vs_reg_bit(slr as! u8)) != 0 {
                        need_flush = true;
                        break;
                    }
                }
            }
            if need_flush {
                // For (lhs op inline_call(...)) -> local, keep lhs in the
                // destination register across the call. All arguments must
                // already be in scratch registers so no read sees the early write.
                if inline_leaf && in_loop && !vs.in_hr && !vs.save_heights && !vs.has_shared_regs &&
                    vs.stack.len == 1 && vs.stack[0].kind == VK_REG && ip+2 < ins_end {
                    let op2 = insns[ip+1].opcode;
                    let dest = insns[ip+2];
                    if (op2 == 0x6A || op2 == 0x73) && dest.opcode == 0x21 &&
                        (vs_insn_live(vs, ip+2) & IL_DEAD_DEF) == 0 &&
                        !vs.local_forward[dest.a] && vs.local_reg[dest.a] >= 0 {
                        combine = vs.local_reg[dest.a];
                        for j in n { if args[j].kind != VK_REG { combine = -1; } }
                        if combine >= 0 {
                            let lhs = vs.stack.pop();
                            x64_mov_rr(a, false, combine as u8, lhs.reg);
                            vs_free_reg(vs, lhs.reg);
                            vs_bound_kill(vs, dest.a);
                            vs_gpcache_kill_local(vs, dest.a);
                        }
                    }
                }
                vs_flush(a, vs, offsets);
            } else {
                // Lazy VK_LOCAL / VK_VLOCAL items stay on vs.stack across the call: flush if dirty in cache!
                for j in 0..vs.stack.len {
                    let vj = vs.stack[j];
                    if vj.kind == VK_LOCAL && vs.local_reg[vj.local_idx] < 0 {
                        vs_gpcache_flush_local(a, vs, offsets, vj.local_idx);
                    } else if vj.kind == VK_VLOCAL && vs.vlocal_reg[vj.local_idx] < 0 {
                        vs_vcache_flush_local(a, vs, offsets, vj.local_idx);
                    }
                }
            }
        }
        // Automatic sibling tail-call optimization: `call f; (return | func-end)` outside try_table!
        var is_sib_tail = false;
        var sib_skip: i64 = 1;
        if vs.fast_ret_kind != 0 && ns <= 5 && extra_s == 0 && n_on_rsp == 0 && vs.stack.len == 0
            && !vs.in_hr && !vs.store_mode && !inline_leaf
            && ip != vs.reuse.cached_ip && ip != vs.reuse.repeat_ip
            && ip + 1 < ins_end {
            let nop_t = insns[ip + 1].opcode;
            if nop_t == 0x0F || (nop_t == 0x0B && blocks.len == 1) {
                let c_rk: u8 = if fty.len2 == 0 { 1 }
                    else if fty.len2 == 2 { 4 }
                    else if m.val_types[fty.start2].kind == wtype::ValKind.V128 { 3 }
                    else { 2 };
                if c_rk == vs.fast_ret_kind {
                    var in_try = false;
                    for b in blocks {
                        if b.opcode == 0x1F { in_try = true; break; }
                    }
                    if !in_try && (!a.exceptions || (fidx < a.can_throw.len && (a.can_throw[fidx] || a.tail_target[fidx]))) {
                        is_sib_tail = true;
                        sib_skip = if nop_t == 0x0F { 2 } else { 1 };
                    }
                }
            }
        }
        if is_sib_tail {
            var s_t: VVal[5] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
            var v_t: VVal[4] = [VVal {}, VVal {}, VVal {}, VVal {}];
            var si_t: i64 = 0;
            var vi_t: i64 = 0;
            var i32_m_t: u32 = 0;
            for i in 0..n {
                let vk = m.val_types[fty.start1 + i].kind;
                if vk == wtype::ValKind.V128 { v_t[vi_t] = args[i]; vi_t += 1; }
                else {
                    if vk == wtype::ValKind.I32 { i32_m_t |= (1 as u32) << (si_t as u32); }
                    s_t[si_t] = args[i]; si_t += 1;
                }
            }
            if ns > 0 { vs_place_fast_args(a, vs, offsets, s_t[..ns], ns, i32_m_t); }
            if nv > 0 { vs_place_fast_vargs(a, vs, offsets, v_t[..nv], nv); }
            vs.stack.clear();
            vs.live_mask = 0;
            vs.xmm_live_mask = 0;
            vs_vcache_clear(vs);
            vs_gpcache_clear(vs);
            if vs.frameless || vs.push_frame {
                var ri = vs.saved_regs.len - 1;
                while ri >= 0 { x64_pop(a, vs.saved_regs[ri]); ri -= 1; }
                if vs.push_frame { x64_pop(a, RBP); }
            } else {
                if vs.saved_regs.len > 0 { vs_emit_restore_callee(a, vs); }
                a.code.push(0xc9); // leave
            }
            x64_jmp(a, ctx.fast_lbls[fidx]);
            x64_flush_bounds_island(a);
            return true, ip + sib_skip;
        }
        var s_args: VVal[12] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
        var v_args: VVal[4] = [VVal {}, VVal {}, VVal {}, VVal {}];
        var si: i64 = 0;
        var vi: i64 = 0;
        var i32_m: u32 = 0;
        for i in 0..n {
            let vk = m.val_types[fty.start1 + i].kind;
            if vk == wtype::ValKind.V128 {
                v_args[vi] = args[i];
                vi += 1;
            } else {
                if si < 5 && vk == wtype::ValKind.I32 { i32_m |= (1 as u32) << (si as u32); }
                s_args[si] = args[i];
                si += 1;
            }
        }
        vs_vcache_flush(a, vs, offsets, !is_gf);
        if is_gf || (a.exceptions && (fidx >= a.can_throw.len || a.can_throw[fidx])) {
            vs_gpcache_flush(a, vs, offsets, false);
            vs_gpconst_flush(a, vs, offsets, false);
        }
        for ei in 5..ns {
            let av = s_args[ei];
            if av.kind == VK_REG {
                x64_push(a, av.reg);
            } else if av.kind == VK_F32 || av.kind == VK_F64 {
                vs_push_vval(a, vs, offsets, av);
            } else if av.kind == VK_LOCAL {
                let flr = if (av.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[av.local_idx] } else { -1 };
                if flr >= 0 {
                    vs_push_vval(a, vs, offsets, av);
                } else {
                    let lr = vs.local_reg[av.local_idx];
                    if lr >= 0 { x64_push(a, lr as! u8); }
                    else { x64_push_m(a, RBP, vs_ldisp(vs, offsets, av.local_idx)); }
                }
            } else { vs_push_vval(a, vs, offsets, av); }
        }
        let n_reg_s = if ns < 5 { ns } else { 5 };
        if n_reg_s > 0 {
            vs_gpcache_clear(vs);
            vs_place_fast_args(a, vs, offsets, s_args[..n_reg_s], n_reg_s, i32_m);
        }
        if nv > 0 {
            vs_place_fast_vargs(a, vs, offsets, v_args[..nv], nv);
        }
        vs_vcache_clear(vs);
        vs.live_mask &= ~arg_reg_mask;
        vs.xmm_live_mask &= ~arg_xmm_mask;
        vs_gpcache_clear(vs);
        if vs.pinned_vlocals.len > 0 || vs.pinned_flocals.len > 0 { vs_spill_xmm_caller(a, vs, offsets, ip); }
        if ip == vs.reuse.cached_ip {
            // The high word marks success even for a zero result. A miss
            // executes the normal stack check and all traps before saving.
            let hit = x64_new_label(a);
            x64_mov_rm(a,true,RAX,RBP,vs.reuse.spare_disp);
            x64_test_rr(a,true,RAX,RAX);
            x64_jcc(a,CC_NE,hit);
            x64_call(a,ctx.fast_lbls[fidx]);
            x64_mov_mr(a,false,RBP,vs.reuse.spare_disp,RAX);
            x64_mov_mi32(a,false,RBP,vs.reuse.spare_disp+4,1);
            x64_bind(a,hit);
            x64_mov_rr(a,false,RAX,RAX);
        } else if ip == vs.reuse.repeat_ip {
            x64_mov_rm(a,false,RAX,RBP,vs.reuse.repeat_disp);
        } else if inline_leaf {
            var leaf = a.numeric_leaves[fidx];
            // Keep the original stack check even when lhs no longer spills.
            if combine >= 0 { leaf.reserve += 8; }
            if (leaf.reserve as i32) > vs.checked_inline_reserve || vs.stack.len > 0 || vs.save_heights {
                numeric_stack_check(a, leaf, ctx.library_stack_trap);
                if vs.stack.len == 0 && !vs.save_heights {
                    vs.checked_inline_reserve = leaf.reserve as i32;
                }
            }
            vs.inline_budget -= (leaf.len as i64)+24;
            let start = leaf.start as i64;
            a.code.append(a.numeric_code[start..start+(leaf.len as i64)]);
        } else {
            vs.checked_inline_reserve = 0;
            if !a.free_r13_r14 && !a.free_r14 && !a.exceptions && a.native_program
                && (vs.pinned_mask & vs_reg_bit(R14)) != 0
                && ((fidx < a.always_throws.len && a.always_throws[fidx])
                    || (ip + 1 < ins_end && insns[ip + 1].opcode == 0x00)) {
                x64_reset_r14(a, 1024);
            }
            x64_call(a, ctx.fast_lbls[fidx]);
        }
        if ctx.library_stack_trap >= 0 && !ctx.spectre && !vs.in_hr && !vs.save_heights &&
            fidx < a.checked_leaves.len && a.checked_leaves[fidx] && ip >= vs.body_start+2 &&
            vs.stack.len == 0 && ip >= vs.reuse.repeat_ip {
            if ip != vs.reuse.repeat_ip {
                let site = vs_pair_source(m,vs.body_start,ip);
                vs.reuse.source = -1;
                if site >= 0 {
                    let fi = insns[site].a;
                    if fi < a.stable_pairs.len && a.stable_pairs[fi] { vs.reuse.source = fi as i64; }
                }
            }
            let target = vs_repeat_target(a,m,ip,ins_end,vs.reuse.source);
            if target >= 0 {
                vs.reuse.repeat_ip = target;
                vs.reuse.repeat_disp = vs_ldisp(vs, offsets,insns[ip+1].a);
                // The tee may otherwise be kept entirely in a register.
                x64_mov_mr(a,true,RBP,vs.reuse.repeat_disp,RAX);
            }
        }
        if extra_s > 0 { x64_add_ri(a, true, RSP, (extra_s * 8) as! i32); }
        if vs.pinned_vlocals.len > 0 || vs.pinned_flocals.len > 0 { vs_reload_xmm_caller(a, vs, offsets, ip); }
        if a.exceptions && ctx.handler >= 0 && (fidx >= a.can_throw.len || a.can_throw[fidx]) {
            x64_test_rr(a, false, R11, R11);
            x64_jcc(a, CC_NE, ctx.handler);
        }
        if combine >= 0 {
            if insns[ip+1].opcode == 0x6A { x64_add_rr(a, false, combine as u8, RAX); }
            else { x64_xor_rr(a, false, combine as u8, RAX); }
            return true, ip+3;
        }
        if fty.len2 == 1 {
            let rk = m.val_types[fty.start2].kind;
            if rk == wtype::ValKind.V128 {
                vs.xmm_live_mask |= vs_reg_bit(0);
                vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
            } else {
                vs.live_mask |= vs_reg_bit(RAX);
                vs.stack.push(VVal { kind: VK_REG, reg: RAX, zext32: rk == wtype::ValKind.I32, .. });
            }
        } else if fty.len2 == 2 {
            vs.live_mask |= vs_reg_bit(RAX) | vs_reg_bit(RDX);
            vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
            vs.stack.push(VVal { kind: VK_REG, reg: RDX, .. });
        }
        return true, ip + 1;
        }
    }

// Fast-ABI direct tail call (`0x12 return_call`) when both caller & callee are fast-ABI (<= 5 scalar params)!
    if op == 0x12 && vs.fast_ret_kind != 0 && vs.callee_saved_calls
        && (ins.a as i64) < ctx.fast_lbls.len && ctx.fast_lbls[ins.a] >= 0 {
        let fidx = ins.a as i64;
        let tidx = m.functions[fidx - (m.imported_funcs as i64)];
        let fty = m.subtypes[tidx];
        let n = fty.len1;
        var slot_idx: i8[16] = [0; 16];
        var ns: i64 = 0;
        var nv: i64 = 0;
        for i in 0..n {
            if m.val_types[fty.start1 + i].kind == wtype::ValKind.V128 {
                slot_idx[i] = nv as! i8; nv += 1;
            } else {
                slot_idx[i] = ns as! i8; ns += 1;
            }
        }
        if ns <= 5 {
            var args: VVal[16] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
            var arg_reg_mask: u32 = 0;
            var arg_xmm_mask: u32 = 0;
            let n_on_vs = if vs.stack.len < n { vs.stack.len } else { n };
            let n_on_rsp = n - n_on_vs;
            var k = n - 1;
            while k >= n_on_rsp {
                let av = vs.stack.pop();
                if av.kind == VK_REG { arg_reg_mask |= vs_reg_bit(av.reg); }
                else if av.kind == VK_LOCAL {
                    let alr = vs.local_reg[av.local_idx];
                    if alr >= 0 && ((alr as! u8) == RDI || (alr as! u8) == R11) {
                        arg_reg_mask |= vs_reg_bit(alr as! u8);
                    }
                } else if av.kind == VK_XMM || av.kind == VK_F32 || av.kind == VK_F64 { arg_xmm_mask |= vs_reg_bit(av.reg); }
                args[k] = av;
                k -= 1;
            }
            for k in n_on_rsp..n {
                if args[k].kind == VK_LOCAL && vs.local_reg[args[k].local_idx] < 0 {
                    vs_gpcache_flush_local(a, vs, offsets, args[k].local_idx);
                } else if args[k].kind == VK_VLOCAL && vs.vlocal_reg[args[k].local_idx] < 0 {
                    vs_vcache_flush_local(a, vs, offsets, args[k].local_idx);
                }
            }
            if n_on_rsp > 0 {
                vs_vpair_kill(vs);
                var rk = n_on_rsp - 1;
                while rk >= 0 {
                    if m.val_types[fty.start1 + rk].kind == wtype::ValKind.V128 {
                        let pref_x = slot_idx[rk] as! u8;
                        var vx: u8 = 0;
                        if (arg_xmm_mask & vs_reg_bit(pref_x)) == 0 {
                            vx = pref_x; vs.xmm_live_mask |= vs_reg_bit(vx);
                        } else { vx = vs_alloc_xmm(a, vs, offsets, arg_xmm_mask); }
                        x64_movdqu_rm(a, vx, RSP, 0);
                        x64_add_ri(a, true, RSP, 16);
                        arg_xmm_mask |= vs_reg_bit(vx);
                        args[rk] = VVal { kind: VK_XMM, reg: vx, .. };
                    } else {
                        let pref = VS_FAST_ARGS[slot_idx[rk] as i64];
                        var r: u8 = 0;
                        if (arg_reg_mask & vs_reg_bit(pref)) == 0 {
                            r = pref;
                        } else {
                            var alt: i32 = -1;
                            for fsi in 0..5 {
                                let fr = VS_FAST_ARGS[fsi];
                                if (arg_reg_mask & vs_reg_bit(fr)) == 0 { alt = fr as i32; break; }
                            }
                            r = if alt >= 0 { alt as! u8 } else { vs_alloc_reg(a, vs, offsets, arg_reg_mask) };
                        }
                        vs_gpcache_evict_reg(a, vs, offsets, r);
                        vs.live_mask |= vs_reg_bit(r);
                        x64_pop(a, r);
                        arg_reg_mask |= vs_reg_bit(r);
                        args[rk] = VVal { kind: VK_REG, reg: r, .. };
                    }
                    rk -= 1;
                }
            }
            var s_args: VVal[5] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
            var v_args: VVal[4] = [VVal {}, VVal {}, VVal {}, VVal {}];
            var si: i64 = 0;
            var vi: i64 = 0;
            var i32_m: u32 = 0;
            for i in 0..n {
                let vk = m.val_types[fty.start1 + i].kind;
                if vk == wtype::ValKind.V128 { v_args[vi] = args[i]; vi += 1; }
                else {
                    if vk == wtype::ValKind.I32 { i32_m |= (1 as u32) << (si as u32); }
                    s_args[si] = args[i]; si += 1;
                }
            }
            if ns > 0 { vs_place_fast_args(a, vs, offsets, s_args[..ns], ns, i32_m); }
            if nv > 0 { vs_place_fast_vargs(a, vs, offsets, v_args[..nv], nv); }
            vs.stack.clear();
            vs.live_mask = 0;
            vs.xmm_live_mask = 0;
            vs_vcache_clear(vs);
            vs_gpcache_clear(vs);
            if vs.frameless || vs.push_frame {
                var ri = vs.saved_regs.len - 1;
                while ri >= 0 { x64_pop(a, vs.saved_regs[ri]); ri -= 1; }
                if vs.push_frame { x64_pop(a, RBP); }
            } else {
                if vs.saved_regs.len > 0 { vs_emit_restore_callee(a, vs); }
                a.code.push(0xc9); // leave
            }
            x64_jmp(a, ctx.fast_lbls[fidx]);
            x64_flush_bounds_island(a);
            return true, ip + 1;
        }
    }

    // Inline devirtualization for small immutable static table 0 of numeric leaves.
    if op == 0x11 && ins.b == 0 && a.static_table0 && a.static_table0_slots.len > 0
        && a.static_table0_slots.len <= 8 && !a.small && !a.exceptions && !ctx.spectre
        && vs.callee_saved_calls && !vs.store_mode && a.numeric_leaves.len > 0 {
        let fty = m.subtypes[ins.a];
        if vs_library_signature(m, fty) && vs.stack.len >= fty.len1 + 1 {
            let tlen = a.static_table0_slots.len;
            var slot_fidx: i32[8] = [-1; 8];
            var all_ok = true;
            var valid_cnt: i64 = 0;
            var total_bytes: i64 = 0;
            var max_res: u16 = 0;
            for k in 0..tlen {
                let fi = a.static_table0_slots[k] as i64;
                if fi < 0 { continue; }
                let tid, ok = wdec::mod_func_type_idx(m, fi as u32);
                if !ok || !wval::defined_subtype(m, 0, tid, 0, ins.a) { continue; }
                if fi >= a.numeric_leaves.len || a.numeric_leaves[fi].len == 0 {
                    all_ok = false; break;
                }
                slot_fidx[k] = fi as! i32;
                valid_cnt += 1;
                total_bytes += a.numeric_leaves[fi].len as i64;
                if a.numeric_leaves[fi].reserve > max_res { max_res = a.numeric_leaves[fi].reserve; }
            }
            if all_ok && valid_cnt >= 1 && total_bytes + valid_cnt * 16 <= vs.inline_budget {
                let n = fty.len1;
                let idx_v = vs_pop_raw(a, vs, offsets);
                var arg_reg_mask: u32 = if idx_v.kind == VK_REG { vs_reg_bit(idx_v.reg) } else { 0 };
                var s_args: VVal[5] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
                var k = n - 1;
                while k >= 0 {
                    let av = vs.stack.pop();
                    if av.kind == VK_REG { arg_reg_mask |= vs_reg_bit(av.reg); }
                    else if av.kind == VK_LOCAL {
                        let alr = vs.local_reg[av.local_idx];
                        if alr >= 0 && ((alr as! u8) == RDI || (alr as! u8) == R11) {
                            arg_reg_mask |= vs_reg_bit(alr as! u8);
                        }
                    }
                    s_args[k] = av;
                    k -= 1;
                }
                if idx_v.kind == VK_LOCAL && vs.local_reg[idx_v.local_idx] < 0 {
                    vs_gpcache_flush_local(a, vs, offsets, idx_v.local_idx);
                }
                for ai in 0..n {
                    if s_args[ai].kind == VK_LOCAL && vs.local_reg[s_args[ai].local_idx] < 0 {
                        vs_gpcache_flush_local(a, vs, offsets, s_args[ai].local_idx);
                    }
                }
                // Flush any volatile values below the arguments on vs.stack.
                if vs.stack.len > 0 {
                    var need_fl = false;
                    for j in 0..vs.stack.len {
                        let vk = vs.stack[j].kind;
                        if vk == VK_REG || vk == VK_XMM || vk == VK_F32 || vk == VK_F64
                            || (vk == VK_VLOCAL && vs.vlocal_reg[vs.stack[j].local_idx] >= 0)
                            || (vk == VK_LOCAL && (vs.stack[j].local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[vs.stack[j].local_idx] >= 0) {
                            need_fl = true; break;
                        }
                        if vk == VK_LOCAL {
                            let slr = vs.local_reg[vs.stack[j].local_idx];
                            if slr >= 0 && (vs.vol_pinned_mask & vs_reg_bit(slr as! u8)) != 0 {
                                need_fl = true; break;
                            }
                        }
                    }
                    if need_fl { vs_flush(a, vs, offsets); }
                }
                var i32_m: u32 = 0;
                for ai in 0..n {
                    if m.val_types[fty.start1 + ai].kind == wtype::ValKind.I32 {
                        i32_m |= (1 as u32) << (ai as u32);
                    }
                }
                let idx_is_const = idx_v.kind == VK_IMM;
                let idx_const = if m.tables[0].ty.index_type == wtype::IndexType.I32 { idx_v.imm & 0xFFFFFFFF } else { idx_v.imm };
                if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
                vs_gpcache_clear(vs);
                if idx_is_const {
                    vs_place_fast_args(a, vs, offsets, s_args[..n], n, i32_m);
                } else {
                    for pi in n..4 { s_args[pi] = VVal { kind: VK_REG, reg: VS_FAST_ARGS[pi], .. }; }
                    s_args[4] = idx_v;
                    let idx_z = if m.tables[0].ty.index_type == wtype::IndexType.I32 { (1 as u32) << 4 } else { 0 };
                    vs_place_fast_args(a, vs, offsets, s_args[..5], 5, i32_m | idx_z);
                }
                for ai in 0..n {
                    let av = s_args[ai];
                    if av.kind == VK_F32 || av.kind == VK_F64 { vs_free_xmm(vs, av.reg); }
                }
                vs.live_mask &= ~arg_reg_mask;
                vs_gpcache_clear(vs);
                if idx_is_const {
                    if idx_const >= (tlen as u64) {
                        x64_jmp(a, ctx.traps.table_bounds);
                    } else {
                        let fi = slot_fidx[idx_const as i64];
                        if fi < 0 {
                            x64_jmp(a, ctx.traps.bad_call);
                        } else {
                            let leaf = a.numeric_leaves[fi];
                            if ctx.library_stack_trap >= 0 && ((leaf.reserve as i32) > vs.checked_inline_reserve || vs.stack.len > 0 || vs.save_heights) {
                                numeric_stack_check(a, leaf, ctx.library_stack_trap);
                                if vs.stack.len == 0 && !vs.save_heights { vs.checked_inline_reserve = leaf.reserve as i32; }
                            }
                            let st = leaf.start as i64;
                            a.code.append(a.numeric_code[st..st + (leaf.len as i64)]);
                        }
                    }
                } else {
                    // Bounds check table index in R11.
                    let idx64 = m.tables[0].ty.index_type == wtype::IndexType.I64;
                    x64_cmp_ri(a, idx64, R11, tlen as! i32);
                    x64_jcc(a, CC_AE, ctx.traps.table_bounds);
                    // One shared stack check before dispatching (safe: max_res covers all slots;
                    // keep per-slot reserve exact if reserves differ by checking inside slots only if needed).
                    var same_res = valid_cnt == tlen;
                    for k in 0..tlen {
                        if slot_fidx[k] >= 0 && a.numeric_leaves[slot_fidx[k]].reserve != max_res {
                            same_res = false; break;
                        }
                    }
                    if ctx.library_stack_trap >= 0 && same_res {
                        if (max_res as i32) > vs.checked_inline_reserve || vs.stack.len > 0 || vs.save_heights {
                            numeric_stack_check(a, X64NumericLeaf { reserve: max_res, .. }, ctx.library_stack_trap);
                            if vs.stack.len == 0 && !vs.save_heights { vs.checked_inline_reserve = max_res as i32; }
                        }
                    }
                    let done_lbl = x64_new_label(a);
                    if tlen == 4 {
                        // Balanced 2-level binary split: 2 comparisons max for any slot 0..3.
                        let hi_lbl = x64_new_label(a);
                        let s1_lbl = x64_new_label(a);
                        let s3_lbl = x64_new_label(a);
                        x64_cmp_ri(a, false, R11, 2);
                        x64_jcc(a, CC_AE, hi_lbl);
                        x64_test_rr(a, false, R11, R11);
                        x64_jcc(a, CC_NE, s1_lbl);
                        // Slot 0
                        if slot_fidx[0] < 0 { x64_jmp(a, ctx.traps.bad_call); }
                        else {
                            let lf = a.numeric_leaves[slot_fidx[0]];
                            if ctx.library_stack_trap >= 0 && !same_res { numeric_stack_check(a, lf, ctx.library_stack_trap); }
                            let st = lf.start as i64;
                            a.code.append(a.numeric_code[st..st + (lf.len as i64)]);
                            x64_jmp(a, done_lbl);
                        }
                        x64_bind(a, s1_lbl);
                        // Slot 1
                        if slot_fidx[1] < 0 { x64_jmp(a, ctx.traps.bad_call); }
                        else {
                            let lf = a.numeric_leaves[slot_fidx[1]];
                            if ctx.library_stack_trap >= 0 && !same_res { numeric_stack_check(a, lf, ctx.library_stack_trap); }
                            let st = lf.start as i64;
                            a.code.append(a.numeric_code[st..st + (lf.len as i64)]);
                            x64_jmp(a, done_lbl);
                        }
                        x64_bind(a, hi_lbl);
                        x64_cmp_ri(a, false, R11, 2);
                        x64_jcc(a, CC_NE, s3_lbl);
                        // Slot 2
                        if slot_fidx[2] < 0 { x64_jmp(a, ctx.traps.bad_call); }
                        else {
                            let lf = a.numeric_leaves[slot_fidx[2]];
                            if ctx.library_stack_trap >= 0 && !same_res { numeric_stack_check(a, lf, ctx.library_stack_trap); }
                            let st = lf.start as i64;
                            a.code.append(a.numeric_code[st..st + (lf.len as i64)]);
                            x64_jmp(a, done_lbl);
                        }
                        x64_bind(a, s3_lbl);
                        // Slot 3
                        if slot_fidx[3] < 0 { x64_jmp(a, ctx.traps.bad_call); }
                        else {
                            let lf = a.numeric_leaves[slot_fidx[3]];
                            if ctx.library_stack_trap >= 0 && !same_res { numeric_stack_check(a, lf, ctx.library_stack_trap); }
                            let st = lf.start as i64;
                            a.code.append(a.numeric_code[st..st + (lf.len as i64)]);
                        }
                    } else {
                        for k in 0..tlen {
                            let is_last = k == tlen - 1;
                            var next_lbl: i64 = -1;
                            if !is_last {
                                next_lbl = x64_new_label(a);
                                if k == 0 { x64_test_rr(a, false, R11, R11); }
                                else { x64_cmp_ri(a, false, R11, k as! i32); }
                                x64_jcc(a, CC_NE, next_lbl);
                            }
                            if slot_fidx[k] < 0 {
                                x64_jmp(a, ctx.traps.bad_call);
                            } else {
                                let lf = a.numeric_leaves[slot_fidx[k]];
                                if ctx.library_stack_trap >= 0 && !same_res { numeric_stack_check(a, lf, ctx.library_stack_trap); }
                                let st = lf.start as i64;
                                a.code.append(a.numeric_code[st..st + (lf.len as i64)]);
                                if !is_last { x64_jmp(a, done_lbl); }
                            }
                            if !is_last { x64_bind(a, next_lbl); }
                        }
                    }
                    x64_bind(a, done_lbl);
                }
                vs.inline_budget -= total_bytes + valid_cnt * 16;
                let rk = m.val_types[fty.start2].kind;
                vs.live_mask |= vs_reg_bit(RAX);
                vs.stack.push(VVal { kind: VK_REG, reg: RAX, zext32: rk == wtype::ValKind.I32, .. });
                return true, ip + 1;
            }
        }
    }

    // Fast-ABI indirect call (`0x11`) and standalone indirect tail call (`0x13`), table 0.
    // Standalone uses [R15 + FAST_DISP_SLOT] (<= 5 scalar + <= 4 v128); cdylib uses R11 (<= 4 scalar + <= 4 v128).
    if cs && cs.use_fast_dispatch && (op == 0x11 || (op == 0x13 && a.native_program && vs.fast_ret_kind != 0))
        && ins.b == 0 && vs.callee_saved_calls && !ctx.spectre
        && ctx.fast_lbls.len > 0 && !vs.store_mode {
        let is_tail = op == 0x13;
        let use_r11_idx = !a.native_program;
        let fty = m.subtypes[ins.a];
        if vs_is_fast_sig(m, fty) {
            let n = fty.len1;
            var slot_idx: i8[16] = [0; 16];
            var ns: i64 = 0;
            var nv: i64 = 0;
            for i in 0..n {
                if m.val_types[fty.start1 + i].kind == wtype::ValKind.V128 {
                    slot_idx[i] = nv as! i8;
                    nv += 1;
                } else {
                    slot_idx[i] = ns as! i8;
                    ns += 1;
                }
            }
            if (use_r11_idx && ns <= 4 && vs.stack.len >= n + 1) || (!use_r11_idx && ns <= 5) {
                let idx_v = vs_pop_raw(a, vs, offsets);
                var arg_reg_mask: u32 = if idx_v.kind == VK_REG { vs_reg_bit(idx_v.reg) } else { 0 };
                var arg_xmm_mask: u32 = 0;
                var args: VVal[16] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
                let n_on_vs = if vs.stack.len < n { vs.stack.len } else { n };
                let n_on_rsp = n - n_on_vs;
                var k = n - 1;
                while k >= n_on_rsp {
                    let av = vs.stack.pop();
                    if av.kind == VK_REG { arg_reg_mask |= vs_reg_bit(av.reg); }
                    else if av.kind == VK_LOCAL {
                        let alr = vs.local_reg[av.local_idx];
                        if alr >= 0 && ((alr as! u8) == RDI || (alr as! u8) == R11) {
                            arg_reg_mask |= vs_reg_bit(alr as! u8);
                        }
                    } else if av.kind == VK_XMM || av.kind == VK_F32 || av.kind == VK_F64 { arg_xmm_mask |= vs_reg_bit(av.reg); }
                    args[k] = av;
                    k -= 1;
                }
                if idx_v.kind == VK_LOCAL && vs.local_reg[idx_v.local_idx] < 0 {
                    vs_gpcache_flush_local(a, vs, offsets, idx_v.local_idx);
                }
                for k in n_on_rsp..n {
                    if args[k].kind == VK_LOCAL && vs.local_reg[args[k].local_idx] < 0 {
                        vs_gpcache_flush_local(a, vs, offsets, args[k].local_idx);
                    } else if args[k].kind == VK_VLOCAL && vs.vlocal_reg[args[k].local_idx] < 0 {
                        vs_vcache_flush_local(a, vs, offsets, args[k].local_idx);
                    }
                }
                if !use_r11_idx {
                    // Store table index into [R15 + 960] early so it never occupies a register during n_on_rsp pops!
                    vs_store_disp_idx(a, vs, offsets, idx_v, arg_reg_mask);
                    if idx_v.kind == VK_REG {
                        vs_free_reg(vs, idx_v.reg);
                        arg_reg_mask &= ~vs_reg_bit(idx_v.reg);
                    }
                }
                if n_on_rsp > 0 {
                    if is_tail { vs_vpair_kill(vs); }
                    else if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
                    var rk = n_on_rsp - 1;
                    while rk >= 0 {
                        if m.val_types[fty.start1 + rk].kind == wtype::ValKind.V128 {
                            let pref_x = slot_idx[rk] as! u8;
                            var vx: u8 = 0;
                            if (arg_xmm_mask & vs_reg_bit(pref_x)) == 0 {
                                vx = pref_x;
                                vs.xmm_live_mask |= vs_reg_bit(vx);
                            } else {
                                vx = vs_alloc_xmm(a, vs, offsets, arg_xmm_mask);
                            }
                            x64_movdqu_rm(a, vx, RSP, 0);
                            x64_add_ri(a, true, RSP, 16);
                            arg_xmm_mask |= vs_reg_bit(vx);
                            args[rk] = VVal { kind: VK_XMM, reg: vx, .. };
                        } else {
                            let pref = VS_FAST_ARGS[slot_idx[rk] as i64];
                            var r: u8 = 0;
                            if (arg_reg_mask & vs_reg_bit(pref)) == 0 {
                                r = pref;
                            } else {
                                var alt: i32 = -1;
                                for fsi in 0..5 {
                                    let fr = VS_FAST_ARGS[fsi];
                                    if (arg_reg_mask & vs_reg_bit(fr)) == 0 { alt = fr as i32; break; }
                                }
                                r = if alt >= 0 { alt as! u8 } else { vs_alloc_reg(a, vs, offsets, arg_reg_mask) };
                            }
                            vs_gpcache_evict_reg(a, vs, offsets, r);
                            vs.live_mask |= vs_reg_bit(r);
                            x64_pop(a, r);
                            arg_reg_mask |= vs_reg_bit(r);
                            args[rk] = VVal { kind: VK_REG, reg: r, .. };
                        }
                        rk -= 1;
                    }
                } else if !is_tail && vs.stack.len > 0 {
                    var need_flush = false;
                    for j in 0..vs.stack.len {
                        let vk = vs.stack[j].kind;
                        if vk == VK_REG || vk == VK_XMM || vk == VK_F32 || vk == VK_F64
                    || (vk == VK_VLOCAL && vs.vlocal_reg[vs.stack[j].local_idx] >= 0)
                    || (vk == VK_LOCAL && (vs.stack[j].local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[vs.stack[j].local_idx] >= 0) {
                            need_flush = true; break;
                        }
                        if vk == VK_LOCAL {
                            let slr = vs.local_reg[vs.stack[j].local_idx];
                            if slr >= 0 && (vs.vol_pinned_mask & vs_reg_bit(slr as! u8)) != 0 {
                                need_flush = true; break;
                            }
                        }
                    }
                    if need_flush {
                        vs_flush(a, vs, offsets);
                    } else {
                        for j in 0..vs.stack.len {
                            let vj = vs.stack[j];
                            if vj.kind == VK_LOCAL && vs.local_reg[vj.local_idx] < 0 {
                                vs_gpcache_flush_local(a, vs, offsets, vj.local_idx);
                            } else if vj.kind == VK_VLOCAL && vs.vlocal_reg[vj.local_idx] < 0 {
                                vs_vcache_flush_local(a, vs, offsets, vj.local_idx);
                            }
                        }
                    }
                }
                var s_args: VVal[5] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
                var v_args: VVal[4] = [VVal {}, VVal {}, VVal {}, VVal {}];
                var si: i64 = 0;
                var vi: i64 = 0;
                var i32_m: u32 = 0;
                for i in 0..n {
                    let vk = m.val_types[fty.start1 + i].kind;
                    if vk == wtype::ValKind.V128 {
                        v_args[vi] = args[i]; vi += 1;
                    } else {
                        if vk == wtype::ValKind.I32 { i32_m |= (1 as u32) << (si as u32); }
                        s_args[si] = args[i]; si += 1;
                    }
                }
                if !is_tail { vs_vcache_flush(a, vs, offsets, true); }
                if !is_tail && a.exceptions {
                    vs_gpcache_flush(a, vs, offsets, false);
                    vs_gpconst_flush(a, vs, offsets, false);
                }
                if use_r11_idx {
                    for pi in ns..4 { s_args[pi] = VVal { kind: VK_REG, reg: VS_FAST_ARGS[pi], .. }; }
                    s_args[4] = idx_v;
                    vs_gpcache_clear(vs);
                    vs_place_fast_args(a, vs, offsets, s_args[..5], 5, i32_m);
                } else if ns > 0 {
                    vs_gpcache_clear(vs);
                    vs_place_fast_args(a, vs, offsets, s_args[..ns], ns, i32_m);
                }
                if nv > 0 { vs_place_fast_vargs(a, vs, offsets, v_args[..nv], nv); }
                vs_vcache_clear(vs);
                if cs.fast_dispatch.len == 0 { cs.fast_dispatch.resize(m.subtypes.len, -1); }
                if cs.fast_dispatch[ins.a] < 0 { cs.fast_dispatch[ins.a] = x64_new_label(a); }
                if is_tail {
                    vs.stack.clear();
                    vs.live_mask = 0;
                    vs.xmm_live_mask = 0;
                    vs_gpcache_clear(vs);
                    if vs.frameless || vs.push_frame {
                        var ri = vs.saved_regs.len - 1;
                        while ri >= 0 { x64_pop(a, vs.saved_regs[ri]); ri -= 1; }
                        if vs.push_frame { x64_pop(a, RBP); }
                    } else {
                        if vs.saved_regs.len > 0 { vs_emit_restore_callee(a, vs); }
                        a.code.push(0xc9); // leave
                    }
                    x64_jmp(a, cs.fast_dispatch[ins.a]);
                    x64_flush_bounds_island(a);
                    return true, ip + 1;
                }
                vs.live_mask &= ~arg_reg_mask;
                vs.xmm_live_mask &= ~arg_xmm_mask;
                vs_gpcache_clear(vs);
                vs.checked_inline_reserve = 0;
                if vs.pinned_vlocals.len > 0 || vs.pinned_flocals.len > 0 { vs_spill_xmm_caller(a, vs, offsets, ip); }
                x64_call(a, cs.fast_dispatch[ins.a]);
                if vs.pinned_vlocals.len > 0 || vs.pinned_flocals.len > 0 { vs_reload_xmm_caller(a, vs, offsets, ip); }
                if a.exceptions && ctx.handler >= 0 {
                    x64_test_rr(a, false, R11, R11);
                    x64_jcc(a, CC_NE, ctx.handler);
                }
                if fty.len2 == 1 {
                    let rk = m.val_types[fty.start2].kind;
                    if rk == wtype::ValKind.V128 {
                        vs.xmm_live_mask |= vs_reg_bit(0);
                        vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
                    } else {
                        vs.live_mask |= vs_reg_bit(RAX);
                        vs.stack.push(VVal { kind: VK_REG, reg: RAX, zext32: rk == wtype::ValKind.I32, .. });
                    }
                } else if fty.len2 == 2 {
                    vs.live_mask |= vs_reg_bit(RAX) | vs_reg_bit(RDX);
                    vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
                    vs.stack.push(VVal { kind: VK_REG, reg: RDX, .. });
                }
                return true, ip + 1;
            }
        }
    }

    return false, ip;
}

// Try to emit one instruction (or fused pair) via the virtual operand stack.
// Returns (handled, next_ip_after). If handled == false, caller must flush & run legacy path.
fn vs_step_ctrl(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let insns = m.insns[..];
    let ins = insns[ip];
    let op = ins.opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let cs = cold_stubs;
    // Fast-ABI early return (`0x0F return`): place result in RAX/XMM0 and jump to fast_epilogue_lbl!
    if op == 0x0F && vs.fast_ret_kind != 0 {
        vs_vpair_kill(vs);
        vs_emit_fast_ret_val(a, vs, offsets, vs.fast_ret_kind, vs.fast_ret_i32);
        vs_vcache_clear(vs);
        vs_gpcache_clear(vs);
        x64_jmp(a, vs.fast_epilogue_lbl);
        x64_flush_bounds_island(a);
        return true, ip + 1;
    }

    // Trailing `br 0` inside a trivial no-op void block right before `end`: zero-cost!
    if op == 0x0C && ins.a == 0 && blocks.len > 0 && blocks[blocks.len - 1].is_noop_block
        && ip + 1 < ins_end && insns[ip + 1].opcode == 0x0B {
        return true, ip + 1;
    }

    // `end` of a trivial no-op void block: keep vs.stack, caches, and proven bounds intact!
    if op == 0x0B && blocks.len > 0 && blocks[blocks.len - 1].is_noop_block {
        let _ = blocks.pop();
        return true, ip + 1;
    }

    // Branch (`0x0C br`) targeting a register-result block (`res_mode == 1|2`)
    if op == 0x0C && blocks.len > (ins.a as i64) {
        let target = blocks[blocks.len - 1 - (ins.a as i64)];
        if !target.is_loop && target.res_mode != 0 && target.res_mode <= 2 {
            vs_seal_block_dom(vs, blocks);
            let rm = target.res_mode;
            if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
            vs_emit_fast_ret_val(a, vs, offsets, if rm == 1 { 2 } else { 3 });
            vs_vcache_flush(a, vs, offsets, true);
            vs_gpcache_flush(a, vs, offsets, true);
            if ins.a == 0 && ip + 1 < ins_end && insns[ip + 1].opcode == 0x0B {
                let blk = blocks.pop();
                if blk.else_lbl >= 0 { x64_bind(a, blk.else_lbl); }
                x64_bind(a, blk.end_lbl);
                vs_on_end(vs);
                for ki in 0..(blk.kept_len as i64) {
                    vs.stack.push(VVal { kind: blk.kept_kind[ki], is64: blk.kept_is64[ki], local_idx: blk.kept_loc[ki], imm: blk.kept_imm[ki], .. });
                }
                if rm == 1 {
                    vs.live_mask = vs_reg_bit(RAX);
                    vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
                } else {
                    vs.xmm_live_mask = vs_reg_bit(0);
                    vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
                }
                return true, ip + 2;
            }
            vs_vcache_clear(vs);
            vs_gpcache_clear(vs);
            x64_jmp(a, target.end_lbl);
            x64_flush_bounds_island(a);
            return true, ip + 1;
        }
    }

    // Register-result and short-circuit `else` / `end` for single-result `if (result T) ... else ... end`!
    if op == 0x05 && blocks.len > 0 && blocks[blocks.len - 1].res_mode != 0 {
        let bidx = blocks.len - 1;
        let rm = blocks[bidx].res_mode;
        if rm == 3 {
            let cond = vs_pop_raw(a, vs, offsets);
            let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
            vs_flush(a, vs, offsets, true);
            x64_test_rr(a, false, cr, cr);
            if cown { vs_free_reg(vs, cr); }
            return true, vs_finish_sc_branch(a, vs, m, blocks, ip, ins_end, vs.in_hr, CC_NE);
        }
        if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
        vs_emit_fast_ret_val(a, vs, offsets, if rm == 1 { 2 } else { 3 });
        vs_vcache_flush(a, vs, offsets, true);
        x64_jmp(a, blocks[bidx].end_lbl);
        x64_flush_bounds_island(a);
        x64_bind(a, blocks[bidx].else_lbl);
        vs_on_else(vs, blocks[bidx]);
        blocks[bidx].else_lbl = -1;
        return true, ip + 1;
    }
    if op == 0x0B && blocks.len == 1 && vs.fast_ret_kind != 0 {
        vs_vpair_kill(vs);
        let _ = blocks.pop();
        return true, ip + 1;
    }
    if op == 0x0B && blocks.len > 0 && blocks[blocks.len - 1].res_mode != 0 {
        let bidx = blocks.len - 1;
        let rm = blocks[bidx].res_mode;
        if rm == 4 {
            let cond = vs_pop_raw(a, vs, offsets);
            let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
            vs_flush(a, vs, offsets, true);
            x64_test_rr(a, false, cr, cr);
            if cown { vs_free_reg(vs, cr); }
            return true, vs_finish_sc_branch(a, vs, m, blocks, ip, ins_end, vs.in_hr, CC_NE);
        }
        let blk = blocks.pop();
        var dead_fall = false;
        if ip > vs.body_start {
            let pop = insns[ip - 1].opcode;
            if pop == 0x00 || pop == 0x0C || pop == 0x0E || pop == 0x0F || pop == 0x08 || pop == 0x0A {
                dead_fall = true;
            }
        }
        if !dead_fall {
            if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
            vs_emit_fast_ret_val(a, vs, offsets, if rm == 1 { 2 } else { 3 });
            vs_vcache_flush(a, vs, offsets, true);
        } else {
            vs_vpair_kill(vs);
            vs.stack.clear();
            vs.live_mask = 0;
            vs.xmm_live_mask = 0;
        }
        if blk.else_lbl >= 0 { x64_bind(a, blk.else_lbl); }
        if a.ltail_owner == blocks.len {
            if !dead_fall { x64_jmp(a, blk.end_lbl); }
            x64_flush_loop_tail(a, blk.end_lbl);
        }
        x64_bind(a, blk.end_lbl);
        vs_on_end(vs);
        for ki in 0..(blk.kept_len as i64) {
            vs.stack.push(VVal { kind: blk.kept_kind[ki], is64: blk.kept_is64[ki], local_idx: blk.kept_loc[ki], imm: blk.kept_imm[ki], .. });
        }
        if rm == 1 {
            vs.live_mask = vs_reg_bit(RAX);
            vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
        } else {
            vs.xmm_live_mask = vs_reg_bit(0);
            vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
        }
        return true, ip + 1;
    }

    // nop
    if op == 0x01 { return true, ip + 1; }

    // block (0x02): no incoming control merge at entry, so keep gp_cache and write-back vcache alive!
    // Also skip spilling for trivial fallthrough-only void blocks, and preserve read-only lazy
    // VK_LOCAL / VK_IMM outer stack entries without pushing onto [RSP].
    if op == 0x02 && !vs_block_saves_height(vs, ip) && !a.recording_layout {
        let is_res_promoted = (vs_insn_live(vs, ip) & IL_BLOCK_RES) != 0;
        if !is_res_promoted && vs_is_trivial_void_block(m, ip, ins_end) >= 0 {
            vs_seal_block_dom(vs, blocks);
            blocks.push(X64Block { opcode: 0x02, start_lbl: -1, else_lbl: -1, end_lbl: -1, arity: 0, is_loop: false, save_height: false, is_noop_block: true, .. });
            return true, ip + 1;
        }
        if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
        let brm: u8 = if is_res_promoted { 1 } else { vs_block_res_mode(vs, m, ip, ins_end) };
        var kept_n: u8 = 0;
        var k_kind: u8[2] = [0, 0];
        var k_loc: u32[2] = [0, 0];
        var k_imm: u64[2] = [0, 0];
        var k_is64: bool[2] = [false, false];
        let bt_k = ins.u64_val as! i64;
        if vs.stack.len >= 1 && vs.stack.len <= 2 && ins.imm_kind == wdec::IMM_BLOCK
            && (bt_k == -64 || brm == 1 || brm == 2) {
            var cand_ok = true;
            for ki in 0..vs.stack.len {
                let kv = vs.stack[ki];
                if kv.kind != VK_IMM && !(kv.kind == VK_LOCAL && vs_is_scalar_local(offsets, kv.local_idx)) {
                    cand_ok = false;
                    break;
                }
            }
            if cand_ok {
                var has_vol_kept = false;
                if vs.vol_pinned_mask != 0 {
                    for ki in 0..vs.stack.len {
                        if vs.stack[ki].kind == VK_LOCAL {
                            let klr = vs.local_reg[vs.stack[ki].local_idx];
                            if klr >= 0 && (vs.vol_pinned_mask & vs_reg_bit(klr as! u8)) != 0 {
                                has_vol_kept = true;
                                break;
                            }
                        }
                    }
                }
                let has_floc_k = vs.flocal_pinned_mask != 0;
                let has_mm_k = m.memories.len > 1;
                let lim = if ip + 512 < ins_end { ip + 512 } else { ins_end };
                var depth: i64 = 0;
                var found_end = false;
                for p in (ip + 1)..lim {
                    let pop = insns[p].opcode;
                    if pop < 0x20 || pop == 0x25 || pop == 0x26 || pop == 0x40 || pop >= 0x8D {
                        for kv in vs.stack {
                            if kv.kind == VK_LOCAL && !vs_kept_survives(vs, m, kv.local_idx, p, a.isa) { cand_ok = false; break; }
                        }
                        if !cand_ok { break; }
                    }
                    if !has_vol_kept && pop >= 0x23 && (pop < 0xD5 || pop >= 0xFC00) { continue; }
                    if pop == 0x02 || pop == 0x03 || pop == 0x04 {
                        depth += 1;
                    } else if pop == 0x1F || pop == 0x0E || pop == 0x12 || pop == 0x13 || pop == 0x15 {
                        cand_ok = false;
                        break;
                    } else if pop == 0x0B {
                        if depth == 0 { found_end = true; break; }
                        depth -= 1;
                    } else if pop == 0x0C || pop == 0x0D || pop == 0xD5 || pop == 0xD6
                        || pop == 0xFB18 || pop == 0xFB19 || pop == 0xFB25 || pop == 0xFB26 {
                        if (insns[p].a as i64) > depth { cand_ok = false; break; }
                    } else if pop == 0x21 || pop == 0x22 {
                        let wl = insns[p].a;
                        let wlr = if (wl as i64) < vs.local_reg.len { vs.local_reg[wl] } else { -1 };
                        let wflr = if has_floc_k && (wl as i64) < vs.flocal_reg.len { vs.flocal_reg[wl] } else { -1 };
                        for ki in 0..vs.stack.len {
                            if vs.stack[ki].kind == VK_LOCAL {
                                let kl = vs.stack[ki].local_idx;
                                let klr = vs.local_reg[kl];
                                let kflr = if has_floc_k && (kl as i64) < vs.flocal_reg.len { vs.flocal_reg[kl] } else { -1 };
                                if kl == wl || (klr >= 0 && klr == wlr) || (kflr >= 0 && kflr == wflr) {
                                    cand_ok = false;
                                    break;
                                }
                            }
                        }
                        if !cand_ok { break; }
                    } else if has_vol_kept && vs_op_may_clobber_vol(pop, has_mm_k) && vs_clobbers_vol(insns[p], a.isa) {
                        cand_ok = false;
                        break;
                    }
                }
                if cand_ok && found_end {
                    kept_n = vs.stack.len as! u8;
                    for ki in 0..vs.stack.len {
                        let kv = vs.stack[ki];
                        if kv.kind == VK_LOCAL && vs.local_reg[kv.local_idx] < 0 {
                            vs_gpcache_flush_local(a, vs, offsets, kv.local_idx);
                            if vs.gp_const_dirty {
                                let cs_i = vs_gpconst_find(vs, kv.local_idx);
                                if cs_i >= 0 {
                                    x64_mov_mi32(a, true, RBP, vs_ldisp(vs, offsets, kv.local_idx), vs.gp_const_val[cs_i] as! i32);
                                    vs.gp_const_loc[cs_i] = -1;
                                }
                            }
                        }
                        k_kind[ki] = kv.kind;
                        k_loc[ki] = kv.local_idx;
                        k_imm[ki] = kv.imm;
                        k_is64[ki] = kv.is64;
                    }
                    vs.stack.clear();
                }
            }
        }
        if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
        let el = x64_new_label(a);
        vs_seal_block_dom(vs, blocks);
        vs_enter_block(vs, false);
        blocks.push(X64Block { opcode: 0x02, start_lbl: -1, else_lbl: -1, end_lbl: el, arity: 0, is_loop: false, save_height: false, res_mode: brm, kept_len: kept_n, kept_kind: k_kind, kept_loc: k_loc, kept_imm: k_imm, kept_is64: k_is64, dom_active: true, .. });
        return true, ip + 1;
    }

    // Out-of-line cold trap guard: `if(void) { [i32.const; call f]; unreachable } end`
    // Never returns to `end`, so the hot fallthrough keeps the virtual stack live without flushing!
    if op == 0x04 && cs && vs_can_fold_trap(cs, vs, ctx.spectre) && vs_may_cold_trap(m, ip, ins_end) {
        let tn, tfi, targ, thas = vs_match_cold_trap(m, ip, ins_end, cs.allow_traps);
        if tn > 0 {
            let cond = vs_pop_raw(a, vs, offsets);
            if cond.kind == VK_IMM {
                if (cond.imm as! u32) != 0 {
                    let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                    x64_jmp(a, tlbl);
                }
                return true, ip + tn;
            }
            let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
            let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
            x64_test_rr(a, false, cr, cr);
            if cown { vs_free_reg(vs, cr); }
            x64_jcc(a, CC_NE, tlbl);
            return true, ip + tn;
        }
    }

    // When branches discard operands the main emitter records the base
    // height of each if, including those following a comparison.
    if op == 0x04 && !vs_block_saves_height(vs, ip) {
        vs_seal_block_dom(vs, blocks);
        let cond = vs_pop_raw(a, vs, offsets);
        var was_cold_if = false;
        if cs && !ctx.spectre && vs_may_cold_call(m, ctx.fast_lbls, ip, ins_end) {
            let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, ctx.fast_lbls, ip, ins_end);
            if ck != 0 {
                if vs_cold_call_stack_safe(vs, ck) {
                    let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
                    x64_test_rr(a, false, cr, cr);
                    if cown { vs_free_reg(vs, cr); }
                    return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, CC_NE, ck, cend, ccall, cargs, cbase, coff, ins_end);
                }
                was_cold_if = true;
            }
        }
        let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
        vs_flush(a, vs, offsets, !was_cold_if);
        x64_test_rr(a, false, cr, cr);
        if cown { vs_free_reg(vs, cr); }
        return true, vs_start_if(a, vs, m, blocks, ip, ins_end, vs.in_hr, CC_NE);
    }

    // standalone br_if (0x0D) (including out-of-line cold barrier `br_if 0; <args>; call f; end`)
    if op == 0x0D {
        vs_seal_block_dom(vs, blocks);
        let cond = vs_pop_raw(a, vs, offsets);
        if cs && !ctx.spectre && vs_may_cold_br_call(m, ctx.fast_lbls, blocks, ip, ins_end) {
            let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, ctx.fast_lbls, blocks, ip, ins_end);
            if bok && vs_cold_call_stack_safe(vs, 1) {
                let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
                x64_test_rr(a, false, cr, cr);
                if cown { vs_free_reg(vs, cr); }
                return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, CC_E, 1, bcall, bcall, bargs, 0, 0);
            }
        }
        let target = blocks[blocks.len - 1 - (ins.a as i64)];
        let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
        vs_flush(a, vs, offsets, true);
        x64_test_rr(a, false, cr, cr);
        if cown { vs_free_reg(vs, cr); }
        x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
        return true, ip + 1;
    }

    // br_table (0x0E) with O(1) PIC jump table
    if op == 0x0E {
        vs_seal_block_dom(vs, blocks);
        let idx = vs_pop_raw(a, vs, offsets);
        let n = wdec::pool_len(ins);
        let def_t = blocks[blocks.len - 1 - (ins.b as i64)];
        let def_lbl = if def_t.is_loop { def_t.start_lbl } else { def_t.end_lbl };
        // Materialize index into RAX after flushing everything below
        if idx.kind == VK_REG && idx.reg == RAX {
            vs_flush(a, vs, offsets, true);
            vs_free_reg(vs, RAX);
        } else {
            let r, own = vs_vval_to_readonly(a, vs, offsets, idx, false);
            vs_flush(a, vs, offsets, true);
            if r != RAX { x64_mov_rr(a, false, RAX, r); }
            if own { vs_free_reg(vs, r); }
        }
        vs_gpcache_clear(vs);
        if n >= 6 {
            vs_emit_br_table_big(a, m, ins, blocks[..], n, def_lbl, ctx.spectre, vs.store_mode);
        } else {
            for k in 0..n {
                let lbl_d = m.u32_pool[wdec::pool_start(ins) + k];
                let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                x64_cmp_ri(a, false, RAX, k as! i32);
                x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
            }
            x64_jmp(a, def_lbl);
        }
        return true, ip + 1;
    }

    // Scalar select. Keep resident float values in XMM.
    if (op == 0x1B && ins.aux != 1) || (op == 0x1C && m.val_types[wdec::pool_start(ins)].kind != wtype::ValKind.V128) {
        let cond = vs_pop_raw(a, vs, offsets);
        let cm = if cond.kind == VK_REG { vs_reg_bit(cond.reg) } else { 0 };
        let v2 = vs_pop_raw(a, vs, offsets, cm);
        let m2 = cm | (if v2.kind == VK_REG { vs_reg_bit(v2.reg) } else { 0 });
        let v1 = vs_pop_raw(a, vs, offsets, m2);
        if cond.kind == VK_IMM {
            if (cond.imm as! u32) != 0 {
                if v2.kind == VK_REG { vs_free_reg(vs, v2.reg); }
                else if v2.kind == VK_F32 || v2.kind == VK_F64 { vs_free_xmm(vs, v2.reg); }
                vs.stack.push(v1);
            } else {
                if v1.kind == VK_REG { vs_free_reg(vs, v1.reg); }
                else if v1.kind == VK_F32 || v1.kind == VK_F64 { vs_free_xmm(vs, v1.reg); }
                vs.stack.push(v2);
            }
            return true, ip + 1;
        }
        if vs_float_reg(vs, v1) >= 0 || vs_float_reg(vs, v2) >= 0 {
            let fv = if vs_float_reg(vs, v1) >= 0 { v1 } else { v2 };
            let wide = fv.kind == VK_F64 || (fv.kind == VK_LOCAL && vs.flocal_is64[fv.local_idx]);
            let dx = vs_fval_to_xmm_rw(a, vs, offsets, v1, wide);
            let sx, own = vs_fval_to_xmm_ro(a, vs, offsets, v2, wide, vs_reg_bit(dx));
            let rc, ownc = vs_vval_to_readonly(a, vs, offsets, cond, false);
            let done = x64_new_label(a);
            x64_test_rr(a, false, rc, rc);
            x64_jcc(a, CC_NE, done);
            x64_sse_op(a, 0, 0x28, dx, sx);
            x64_bind(a, done);
            if ownc { vs_free_reg(vs, rc); }
            if own { vs_free_xmm(vs, sx); }
            vs.stack.push(VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: dx, is64: wide, .. });
            return true, ip+1;
        }
        let d1 = vs_vval_to_writable(a, vs, offsets, v1, true, m2);
        let r2, own2 = vs_vval_to_readonly(a, vs, offsets, v2, true, cm | vs_reg_bit(d1));
        let rc, ownc = vs_vval_to_readonly(a, vs, offsets, cond, false, vs_reg_bit(d1) | vs_reg_bit(r2));
        x64_test_rr(a, false, rc, rc);
        x64_cmovcc(a, true, CC_E, d1, r2);
        if ownc { vs_free_reg(vs, rc); }
        if own2 { vs_free_reg(vs, r2); }
        vs.stack.push(VVal { kind: VK_REG, reg: d1, .. });
        return true, ip + 1;
    }

    // Fast standalone control-flow handling for normal `end`, `else`, `br`, `unreachable`
    // so `vs_step_fast_run` doesn't exit ~240K times per module into the slow outer loop!
    if ctx.fast_ctrl {
        if op == 0x0B && blocks.len > 1 && !blocks[blocks.len - 1].is_switch_case && blocks[blocks.len - 1].opcode != 0x1F {
            vs_seal_block_dom(vs, blocks);
            vs_flush(a, vs, offsets, true);
            vs_gpcache_clear(vs);
            let blk = blocks.pop();
            if blk.is_cold_outlined {
                if !blk.cold_terminates { vs_flush(a, vs, offsets, true); }
                vs_on_end(vs);
                if !blk.cold_terminates {
                    x64_jmp_rel32(a, blk.end_lbl);
                }
                if blk.is_loop_tail {
                    x64_splice_to_loop_tail(a, blk.cold_lbl, blk.cold_code_start, blk.cold_fx_start, blk.cold_lbl_start, blk.cold_saved_first_lbl, blk.cold_saved_relax);
                } else {
                    x64_splice_to_cold(a, blk.cold_lbl, blk.cold_code_start, blk.cold_fx_start, blk.cold_lbl_start);
                }
                a.relax_branches = blk.cold_saved_relax;
                a.first_local_label = blk.cold_saved_first_lbl;
                a.cold_depth -= 1;
                x64_bind(a, blk.end_lbl);
                if blk.cold_keep_vpair { vs_restore_cold_vpair(vs, blk); }
                if blk.restore_end_cache && !blk.save_height { vs_restore_block_cache(vs, blk); }
                if blk.if_exits_always && blk.has_if_cmp && !blk.save_height { vs_cmp_record(vs, blk.if_cmp); }
                return true, ip + 1;
            }
            if blk.else_lbl >= 0 {
                x64_bind(a, blk.else_lbl);
            }
            if a.ltail_owner == blocks.len {
                var dead_lt = false;
                if ip > vs.body_start {
                    let pop_lt = insns[ip - 1].opcode;
                    dead_lt = pop_lt == 0x00 || pop_lt == 0x0C || pop_lt == 0x0E
                        || pop_lt == 0x0F || pop_lt == 0x08 || pop_lt == 0x0A;
                }
                let defer_to_outer = dead_lt && blocks.len >= 2
                    && blocks[blocks.len - 1].opcode == 0x02 && !blocks[blocks.len - 1].is_loop
                    && blocks[blocks.len - 1].else_lbl < 0 && !blocks[blocks.len - 1].is_noop_block
                    && ip + 2 < ins_end
                    && insns[ip + 1].opcode == 0x00 && insns[ip + 2].opcode == 0x0B;
                if defer_to_outer {
                    a.ltail_owner = blocks.len - 1;
                } else {
                    if !dead_lt { x64_jmp(a, blk.end_lbl); }
                    x64_flush_loop_tail(a, blk.end_lbl);
                }
            }
            x64_bind(a, blk.end_lbl);
            vs_on_end(vs);
            if blk.restore_end_cache && !blk.save_height { vs_restore_block_cache(vs, blk); }
            if blk.if_exits_always && blk.has_if_cmp && !blk.save_height { vs_cmp_record(vs, blk.if_cmp); }
            for ki in 0..(blk.kept_len as i64) {
                vs.stack.push(VVal { kind: blk.kept_kind[ki], is64: blk.kept_is64[ki], local_idx: blk.kept_loc[ki], imm: blk.kept_imm[ki], .. });
            }
            return true, ip + 1;
        }
        if op == 0x05 && blocks.len > 0 {
            vs_flush(a, vs, offsets, true);
            vs_gpcache_clear(vs);
            let bidx = blocks.len - 1;
            let empty_else = ip + 1 < ins_end && insns[ip + 1].opcode == 0x0B;
            if !empty_else { x64_jmp(a, blocks[bidx].end_lbl); x64_flush_bounds_island(a); }
            x64_bind(a, blocks[bidx].else_lbl);
            vs_on_else(vs, blocks[bidx]);
            blocks[bidx].else_lbl = -1;
            return true, ip + 1;
        }
        if op == 0x0C && blocks.len > (ins.a as i64) {
            vs_seal_block_dom(vs, blocks);
            vs_flush(a, vs, offsets, true);
            vs_gpcache_clear(vs);
            let target = blocks[blocks.len - 1 - (ins.a as i64)];
            if !target.is_loop && ins.a == 0 && ip + 1 < ins_end && insns[ip + 1].opcode == 0x0B {
            } else {
                x64_jmp(a, if target.is_loop { target.start_lbl } else { target.end_lbl });
                x64_flush_bounds_island(a);
            }
            return true, ip + 1;
        }
        if op == 0x00 {
            vs_flush(a, vs, offsets, false);
            vs_gpcache_clear(vs);
            x64_jmp(a, ctx.traps.unreachable);
            return true, ip + 1;
        }
    }

    return false, ip;
}

fn vs_float_reg(vs: const X64VState&, v: VVal) -> i8 {
    if v.kind == VK_F32 || v.kind == VK_F64 { return v.reg as i8; }
    if v.kind == VK_LOCAL && v.local_idx < vs.flocal_reg.len { return vs.flocal_reg[v.local_idx]; }
    return -1;
}

// A pinned left input needs a new destination. VEX.L=0 leaves the upper
// YMM half clean, and can write directly over a consumed scratch RHS.
fn vs_float_binary(a: X64Asm&, vs: X64VState&, offsets: const i32[:], wide: bool,
                   k: u16, lhs: VVal, rhs: VVal) {
    let own = rhs.kind == VK_F32 || rhs.kind == VK_F64;
    let mask = if own { vs_reg_bit(rhs.reg) } else { 0 };
    let left = vs_float_reg(vs, lhs);
    let right = vs_float_reg(vs, rhs);
    var dst: u8 = 0;
    let mem = rhs.kind == VK_LOCAL && right < 0 && vs.local_reg[rhs.local_idx] < 0 &&
        vs_gpcache_find(vs, rhs.local_idx) < 0 && vs_gpconst_find(vs, rhs.local_idx) < 0;
    if a.isa >= 3 && lhs.kind == VK_LOCAL && left >= 0 && (right >= 0 || rhs.kind == VK_IMM || mem) {
        let pp: u8 = if wide { 3 } else { 2 };
        dst = if own { rhs.reg } else { vs_alloc_xmm(a, vs, offsets) };
        if right >= 0 {
            x64_vex_rrr(a, 1, pp, false, FLOAT_OPS[k], dst, left as u8, right as u8);
        } else if mem {
            // RBP needs no B extension, so the two-byte VEX form suffices.
            a.code.push(0xC5);
            a.code.push((0x80 ^ ((dst & 8) << 4)) | (((left as u8) ^ 15) << 3) | pp);
            a.code.push(FLOAT_OPS[k]);
            x64_modrm_disp(a, dst, RBP, vs_ldisp(vs, offsets, rhs.local_idx));
        } else {
            let ro = if wide { x64_add_u64_rodata(a, rhs.imm) } else { x64_add_u32_rodata(a, rhs.imm as! u32) };
            x64_vex_rip(a, pp, FLOAT_OPS[k], dst, left as u8, ro);
        }
    } else if (k == 0 || k == 2) && own && lhs.kind != VK_F32 && lhs.kind != VK_F64 {
        dst = rhs.reg;
        vs_emit_fbin_rhs(a, vs, offsets, wide, k, dst, lhs);
    } else {
        dst = vs_fval_to_xmm_rw(a, vs, offsets, lhs, wide, mask);
        vs_emit_fbin_rhs(a, vs, offsets, wide, k, dst, rhs);
    }
    vs.stack.push(VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: dst, is64: wide, .. });
}

// MIN/MAX return the second source for ties (including opposite zero
// signs) and unordered comparisons, exactly like a strict Wasm select.
// Never commute the selected values, even when the comparison is reversed.
fn vs_strict_op(op: u16, first: u32, second: u32, x: u32, y: u32) -> u16 {
    if op != 0x5D && op != 0x5E && op != 0x63 && op != 0x64 { return 0; }
    if first == x && second == y {
        if op == 0x5D || op == 0x63 { return 4; }
        return 5;
    }
    if first == y && second == x {
        if op == 0x5D || op == 0x63 { return 5; }
        return 4;
    }
    return 0;
}

fn vs_step_float(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let ins = m.insns[ip];
    let op = ins.opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let cs = cold_stubs;
    // Native XMM scalar FP arithmetic (`f32`/`f64` add/sub/mul/div): zero GP<->XMM bounces!
    if (op >= 0x92 && op <= 0x95) || (op >= 0xA0 && op <= 0xA3) {
        let wide = op >= 0xA0;
        let k = if wide { op - 0xA0 } else { op - 0x92 };
        let comm = k == 0 || k == 2;
        let rhs = vs_pop_float_raw(a, vs, offsets, wide);
        let rm_x = if rhs.kind == VK_F32 || rhs.kind == VK_F64 { vs_reg_bit(rhs.reg) } else { 0 };
        let lhs = vs_pop_float_raw(a, vs, offsets, wide, rm_x);
        // In-place pinned float local update: `local.get X; rhs; add/sub/mul/div; local.set X`!
        if lhs.kind == VK_LOCAL && (lhs.local_idx as i64) < vs.flocal_reg.len
            && vs.flocal_reg[lhs.local_idx] >= 0 && ip + 1 < ins_end
            && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == lhs.local_idx
            && !vs_local_below(vs, lhs.local_idx, vs.stack.len) {
            let dx = vs.flocal_reg[lhs.local_idx] as! u8;
            vs_emit_fbin_rhs(a, vs, offsets, wide, k, dx, rhs);
            return true, ip + 2;
        }
        if comm && rhs.kind == VK_LOCAL && (rhs.local_idx as i64) < vs.flocal_reg.len
            && vs.flocal_reg[rhs.local_idx] >= 0 && ip + 1 < ins_end
            && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == rhs.local_idx
            && !vs_local_below(vs, rhs.local_idx, vs.stack.len) {
            let dx = vs.flocal_reg[rhs.local_idx] as! u8;
            vs_emit_fbin_rhs(a, vs, offsets, wide, k, dx, lhs);
            return true, ip + 2;
        }
        vs_float_binary(a, vs, offsets, wide, k, lhs, rhs);
        return true, ip + 1;
    }

    // Native XMM ordered float comparison followed by scalar select.
    if ((op >= 0x5D && op <= 0x60) || (op >= 0x63 && op <= 0x66))
        && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x1B && m.insns[ip + 1].aux != 1 {
        let n = vs.stack.len;
        if n >= 4 {
            let first = vs.stack[n-4];
            let second = vs.stack[n-3];
            let x = vs.stack[n-2];
            let y = vs.stack[n-1];
            if first.kind == VK_LOCAL && second.kind == VK_LOCAL && x.kind == VK_LOCAL && y.kind == VK_LOCAL {
                let code = vs_strict_op(op, first.local_idx, second.local_idx, x.local_idx, y.local_idx);
                if code != 0 {
                    let _ = vs.stack.pop();
                    let _ = vs.stack.pop();
                    let rhs = vs.stack.pop();
                    let lhs = vs.stack.pop();
                    vs_float_binary(a, vs, offsets, op >= 0x63, code, lhs, rhs);
                    return true, ip + 2;
                }
            }
        }
        // Let the ordinary comparison feed the XMM select when either
        // alternative is already resident. Otherwise fuse into CMOV.
        if n < 4 || (vs_float_reg(vs, vs.stack[n-4]) < 0 && vs_float_reg(vs, vs.stack[n-3]) < 0) {
            let wide = op >= 0x63;
            let k = if wide { op - 0x63 } else { op - 0x5D };
            let swap = k == 0 || k == 2;
            let rv = vs_pop_float_raw(a, vs, offsets, wide);
            let rm_x = if rv.kind == VK_F32 || rv.kind == VK_F64 { vs_reg_bit(rv.reg) } else { 0 };
            let lv = vs_pop_float_raw(a, vs, offsets, wide, rm_x);
            let lx, lown = vs_fval_to_xmm_ro(a, vs, offsets, lv, wide, rm_x);
            let rx, rown = vs_fval_to_xmm_ro(a, vs, offsets, rv, wide, vs_reg_bit(lx));
            let dst = vs_pop_writable(a, vs, offsets, true);
            let first = vs_pop_raw(a, vs, offsets, vs_reg_bit(dst));
            let src, owned = vs_vval_to_readonly(a, vs, offsets, first, true, vs_reg_bit(dst));
            let ax = if swap { rx } else { lx };
            let bx = if swap { lx } else { rx };
            if wide { x64_ucomisd(a, ax, bx); } else { x64_ucomiss(a, ax, bx); }
            x64_cmovcc(a, true, if k < 2 { CC_A } else { CC_AE }, dst, src);
            if owned { vs_free_reg(vs, src); }
            if rown { vs_free_xmm(vs, rx); }
            if lown { vs_free_xmm(vs, lx); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 2;
        }
    }

    // Native XMM scalar float comparisons (f32: 0x5B..0x60, f64: 0x61..0x66) with self-compare (isNaN),
    // direct XMM/memory/rodata ucomisd/ucomiss operands, and fused branches!
    if (op >= 0x5B && op <= 0x60) || (op >= 0x61 && op <= 0x66) {
        let wide = op >= 0x61;
        let k = if wide { op - 0x61 } else { op - 0x5B }; // 0=eq, 1=ne, 2=lt, 3=gt, 4=le, 5=ge
        let swap = k == 2 || k == 4;
        let raw_rhs = vs_pop_float_raw(a, vs, offsets, wide);
        let rm_f = if raw_rhs.kind == VK_F32 || raw_rhs.kind == VK_F64 { vs_reg_bit(raw_rhs.reg) } else { 0 };
        let raw_lhs = vs_pop_float_raw(a, vs, offsets, wide, rm_f);
        let op0 = if swap { raw_rhs } else { raw_lhs };
        let op1 = if swap { raw_lhs } else { raw_rhs };
        let is_self = k <= 1 && op0.kind == VK_LOCAL && op1.kind == VK_LOCAL && op0.local_idx == op1.local_idx;
        let op1_xm = if op1.kind == VK_F32 || op1.kind == VK_F64 { vs_reg_bit(op1.reg) } else { 0 };
        let lx, lown = vs_fval_to_xmm_ro(a, vs, offsets, op0, wide, op1_xm);
        var rhs_mode: u8 = 0;
        var rhs_arg: i64 = 0;
        var rx: u8 = 0;
        var rown = false;
        if is_self {
            rhs_mode = 1;
        } else if op1.kind == VK_IMM {
            let bits = if wide { op1.imm } else { op1.imm & 0xFFFFFFFF };
            let is_zero = if wide { (bits & 0x7FFFFFFFFFFFFFFF) == 0 } else { (bits & 0x7FFFFFFF) == 0 };
            if is_zero {
                rx = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(lx));
                rown = true;
                x64_sse_op(a, 0x66, 0xEF, rx, rx);
                rhs_mode = 0;
            } else {
                rhs_mode = 3;
                rhs_arg = if wide { x64_add_u64_rodata(a, bits) } else { x64_add_u32_rodata(a, bits as! u32) };
            }
        } else if op1.kind == VK_LOCAL
            && ((op1.local_idx as i64) >= vs.flocal_reg.len || vs.flocal_reg[op1.local_idx] < 0)
            && vs.local_reg[op1.local_idx] < 0
            && vs_gpcache_find(vs, op1.local_idx) < 0 && vs_gpconst_find(vs, op1.local_idx) < 0 {
            rhs_mode = 4;
            rhs_arg = vs_ldisp(vs, offsets, op1.local_idx) as i64;
        } else {
            let rx_t, rown_t = vs_fval_to_xmm_ro(a, vs, offsets, op1, wide, vs_reg_bit(lx));
            rx = rx_t; rown = rown_t;
            rhs_mode = 0;
        }
        var nip = ip + 1;
        var flip = false;
        while nip < ins_end {
            if nip + 1 < ins_end && m.insns[nip].opcode == 0x21 && vs.local_forward[m.insns[nip].a]
                && m.insns[nip + 1].opcode == 0x20 && m.insns[nip + 1].a == m.insns[nip].a {
                nip += 2; continue;
            }
            if m.insns[nip].opcode == 0x45 {
                flip = !flip; nip += 1; continue;
            }
            break;
        }
        if k >= 2 || is_self {
            var cc: u8 = if is_self {
                if ((k == 1) != flip) { CC_P } else { CC_NP }
            } else {
                let base_cc: u8 = if k <= 3 { CC_A } else { CC_AE };
                if flip { base_cc ^ 1 } else { base_cc }
            };
            if nip < ins_end {
                let next = m.insns[nip];
                if next.opcode == 0x0D {
                    vs_seal_block_dom(vs, blocks);
                    let target = blocks[blocks.len - 1 - (next.a as i64)];
                    vs_flush(a, vs, offsets, true);
                    vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
                    if rown { vs_free_xmm(vs, rx); }
                    if lown { vs_free_xmm(vs, lx); }
                    x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    return true, nip + 1;
                }
                if next.opcode == 0x04 && !vs_block_saves_height(vs, nip) {
                    vs_flush(a, vs, offsets);
                    vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
                    if rown { vs_free_xmm(vs, rx); }
                    if lown { vs_free_xmm(vs, lx); }
                    return true, vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
                }
                if blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
                    || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
                    vs_flush(a, vs, offsets, true);
                    vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
                    if rown { vs_free_xmm(vs, rx); }
                    if lown { vs_free_xmm(vs, lx); }
                    return true, vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
                }
            }
            let dst = vs_alloc_reg(a, vs, offsets);
            vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
            if rown { vs_free_xmm(vs, rx); }
            if lown { vs_free_xmm(vs, lx); }
            x64_setcc(a, cc, dst);
            x64_movzx_r8(a, dst, dst);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
            return true, nip;
        }
        let is_ne = (k == 1) != flip;
        if nip < ins_end {
            let next = m.insns[nip];
            if next.opcode == 0x0D {
                vs_seal_block_dom(vs, blocks);
                let target = blocks[blocks.len - 1 - (next.a as i64)];
                let tlbl = if target.is_loop { target.start_lbl } else { target.end_lbl };
                vs_flush(a, vs, offsets, true);
                vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
                if rown { vs_free_xmm(vs, rx); }
                if lown { vs_free_xmm(vs, lx); }
                if is_ne {
                    x64_jcc(a, CC_P, tlbl);
                    x64_jcc(a, CC_NE, tlbl);
                } else {
                    let skip = x64_new_label(a);
                    x64_jcc(a, CC_P, skip);
                    x64_jcc(a, CC_E, tlbl);
                    x64_bind(a, skip);
                }
                return true, nip + 1;
            }
            if next.opcode == 0x04 && !vs_block_saves_height(vs, nip) {
                let rmode = vs_if_res_mode(vs, m, nip, ins_end, vs.in_hr);
                if rmode <= 2 {
                    vs_seal_block_dom(vs, blocks);
                    vs_flush(a, vs, offsets);
                    let el = x64_new_label(a);
                    let els = x64_new_label(a);
                    vs_enter_block(vs, false);
                    vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
                    if rown { vs_free_xmm(vs, rx); }
                    if lown { vs_free_xmm(vs, lx); }
                    if is_ne {
                        let then_lbl = x64_new_label(a);
                        x64_jcc(a, CC_P, then_lbl);
                        x64_jcc(a, CC_E, els);
                        x64_bind(a, then_lbl);
                    } else {
                        x64_jcc(a, CC_P, els);
                        x64_jcc(a, CC_NE, els);
                    }
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, save_height: false, res_mode: rmode, .. });
                    return true, nip + 1;
                }
            }
        }
        let dst = vs_alloc_reg(a, vs, offsets);
        let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
        vs_emit_ucomi_prepared(a, wide, lx, rhs_mode, rx, rhs_arg);
        if rown { vs_free_xmm(vs, rx); }
        if lown { vs_free_xmm(vs, lx); }
        if is_ne {
            x64_setcc(a, CC_NE, dst);
            x64_setcc(a, CC_P, tmp);
            x64_or_rr(a, false, dst, tmp);
        } else {
            x64_setcc(a, CC_E, dst);
            x64_setcc(a, CC_NP, tmp);
            x64_and_rr(a, false, dst, tmp);
        }
        vs_free_reg(vs, tmp);
        x64_movzx_r8(a, dst, dst);
        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
        return true, nip;
    }

    // Native XMM scalar float unary ceil/floor/trunc/nearest via SSE4.1 roundss/roundsd (zero clobbers!)
    if a.isa >= 2 && ((op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E)) {
        let wide = op >= 0x9B;
        let mode = if wide { op - 0x9B } else { op - 0x8D };
        let imm_tbl: u8[4] = [0x0A, 0x09, 0x0B, 0x08]; // ceil, floor, trunc, nearest
        let v = vs_pop_float_raw(a, vs, offsets, wide);
        let sx, sown = vs_fval_to_xmm_ro(a, vs, offsets, v, wide);
        let dx = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
        if wide { x64_sse3a_op_imm(a, 0x0B, dx, sx, imm_tbl[mode]); }
        else { x64_sse3a_op_imm(a, 0x0A, dx, sx, imm_tbl[mode]); }
        vs.stack.push(VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: dx, is64: wide, .. });
        return true, ip + 1;
    }

    // Fast-path i32.trunc[_sat]_f32/f64_s/u directly on virtual stack (works natively with VK_F32/VK_F64!)
    if (op >= 0xA8 && op <= 0xAB) || (op >= 0xFC00 && op <= 0xFC03) {
        let sat = op >= 0xFC00;
        let kind = if sat { op - 0xFC00 } else { op - 0xA8 }; // 0=f32_s, 1=f32_u, 2=f64_s, 3=f64_u
        let is_f64 = (kind & 2) != 0;
        let is_u = (kind & 1) != 0;
        let v = vs_pop_float_raw(a, vs, offsets, is_f64);
        let fx = vs_fval_to_xmm_rw(a, vs, offsets, v, is_f64);
        let dst = vs_alloc_reg(a, vs, offsets);
        let done = x64_new_label(a);
        if !is_u {
            x64_cvttfp2si(a, false, is_f64, dst, fx);
            x64_cmp_ri(a, false, dst, -2147483648);
            x64_jcc(a, CC_NE, done);
            if !is_f64 { x64_sse_op(a, 0xF3, 0x5A, fx, fx); }
            let lo_ro = x64_add_u64_rodata(a, 0xc1e0000000200000); // -2147483649.0
            let hi_ro = x64_add_u64_rodata(a, 0x41e0000000000000); // 2147483648.0
            if !sat {
                x64_sse_rip(a, 0x2E, fx, lo_ro);
                x64_jcc(a, CC_P, ctx.traps.invalid_conversion);
                x64_jcc(a, CC_BE, ctx.traps.overflow);
                x64_sse_rip(a, 0x2E, fx, hi_ro);
                x64_jcc(a, CC_AE, ctx.traps.overflow);
            } else {
                let l_nan = x64_new_label(a);
                x64_sse_rip(a, 0x2E, fx, lo_ro);
                x64_jcc(a, CC_P, l_nan);
                x64_jcc(a, CC_BE, done);
                x64_sse_rip(a, 0x2E, fx, hi_ro);
                x64_jcc(a, CC_B, done);
                x64_mov_ri32(a, dst, 0x7FFFFFFF);
                x64_jmp(a, done);
                x64_bind(a, l_nan);
                x64_xor_rr(a, false, dst, dst);
            }
        } else {
            // Conversion to i64 covers the entire u32 range. Compare with
            // its zero-extended low word so the common path needs no shift.
            x64_cvttfp2si(a, true, is_f64, dst, fx);
            let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
            x64_mov_rr(a, false, tmp, dst);
            x64_cmp_rr(a, true, dst, tmp);
            vs_free_reg(vs, tmp);
            x64_jcc(a, CC_E, done);
            if !sat {
                if is_f64 { x64_ucomisd(a, fx, fx); }
                else { x64_ucomiss(a, fx, fx); }
                x64_jcc(a, CC_P, ctx.traps.invalid_conversion);
                x64_jmp(a, ctx.traps.overflow);
            } else {
                // CF is set for negative inputs and unordered comparisons.
                if is_f64 { x64_sse_rip(a,0x2E,fx,x64_add_u64_rodata(a,0x41f0000000000000)); }
                else { x64_ucomiss_rip(a,fx,x64_add_u64_rodata(a,0x4f800000)); }
                x64_alu_rr(a,false,0x19,dst,dst); // sbb
                x64_alu_ri(a,false,6,dst,-1); // xor
            }
        }
        x64_bind(a, done);
        vs_free_xmm(vs, fx);
        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
        return true, ip + 1;
    }

    // i64.trunc[_sat]_f32/f64_s. An invalid input converts to MIN, the only
    // result for which subtracting one overflows.
    if op == 0xAE || op == 0xB0 || op == 0xFC04 || op == 0xFC06 {
        let sat = op >= 0xFC00;
        let is_f64 = op == 0xB0 || op == 0xFC06;
        let v = vs_pop_float_raw(a, vs, offsets, is_f64);
        let fx = vs_fval_to_xmm_rw(a, vs, offsets, v, is_f64);
        let dst = vs_alloc_reg(a, vs, offsets);
        let done = x64_new_label(a);
        x64_cvttfp2si(a, true, is_f64, dst, fx);
        x64_cmp_ri(a, true, dst, 1);
        x64_jcc(a, CC_NO, done);
        if !is_f64 { x64_sse_op(a, 0xF3, 0x5A, fx, fx); }
        let limit = x64_add_u64_rodata(a, 0xc3e0000000000000); // -2^63
        x64_sse_rip(a, 0x2E, fx, limit);
        if !sat {
            x64_jcc(a, CC_P, ctx.traps.invalid_conversion);
            x64_jcc(a, CC_NE, ctx.traps.overflow);
        } else {
            let l_nan = x64_new_label(a);
            x64_jcc(a, CC_P, l_nan);
            x64_jcc(a, CC_BE, done);
            x64_mov_ri64(a, dst, 0x7fffffffffffffff);
            x64_jmp(a, done);
            x64_bind(a, l_nan);
            x64_xor_rr(a, false, dst, dst);
        }
        x64_bind(a, done);
        vs_free_xmm(vs, fx);
        vs.stack.push(VVal { kind: VK_REG, reg: dst, is64: true, .. });
        return true, ip + 1;
    }

    // Native XMM scalar float unary abs/neg (0x8B, 0x8C, 0x99, 0x9A) and sqrt (0x91, 0x9F)
    if op == 0x8B || op == 0x8C || op == 0x91 || op == 0x99 || op == 0x9A || op == 0x9F {
        let wide = op >= 0x99;
        let v = vs_pop_float_raw(a, vs, offsets, wide);
        if op == 0x91 || op == 0x9F {
            let sx, sown = vs_fval_to_xmm_ro(a, vs, offsets, v, wide);
            let dx = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_sse_op(a, if wide { 0xF2 } else { 0xF3 }, 0x51, dx, sx);
            vs.stack.push(VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: dx, is64: wide, .. });
            return true, ip + 1;
        }
        let dx = vs_fval_to_xmm_rw(a, vs, offsets, v, wide);
        let is_abs = op == 0x8B || op == 0x99;
        let mask: u64 = if wide {
            if is_abs { 0x7FFFFFFFFFFFFFFF } else { 0x8000000000000000 }
        } else {
            if is_abs { 0x7FFFFFFF } else { 0x80000000 }
        };
        let ro = x64_add_v128_rodata(a, mask, 0);
        x64_sse_rip(a, if is_abs { 0xDB } else { 0xEF }, dx, ro);
        vs.stack.push(VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: dx, is64: wide, .. });
        return true, ip + 1;
    }
    // Native XMM int -> float conversions and f32 <-> f64 promote/demote (zero GP<->XMM bounces!)
    if op == 0xB2 || op == 0xB3 || op == 0xB4 || op == 0xB6
        || op == 0xB7 || op == 0xB8 || op == 0xB9 || op == 0xBB {
        if op == 0xB6 || op == 0xBB {
            let src_wide = op == 0xB6;
            let dst_wide = !src_wide;
            let v = vs_pop_float_raw(a, vs, offsets, src_wide);
            let sx, sown = vs_fval_to_xmm_ro(a, vs, offsets, v, src_wide);
            let dx = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_sse_op(a, if src_wide { 0xF2 } else { 0xF3 }, 0x5A, dx, sx);
            vs.stack.push(VVal { kind: if dst_wide { VK_F64 } else { VK_F32 }, reg: dx, is64: dst_wide, .. });
            return true, ip + 1;
        }
        let dst_wide = op >= 0xB7;
        let v = vs_pop_raw(a, vs, offsets);
        let dx = vs_alloc_xmm(a, vs, offsets);
        if op == 0xB2 || op == 0xB7 {
            let sr, sown = vs_vval_to_readonly(a, vs, offsets, v, false);
            x64_cvtsi2fp(a, false, dst_wide, dx, sr);
            if sown { vs_free_reg(vs, sr); }
        } else if op == 0xB3 || op == 0xB8 {
            let sr, sown = vs_addr32_to_reg(a, vs, offsets, v);
            x64_cvtsi2fp(a, true, dst_wide, dx, sr);
            if sown { vs_free_reg(vs, sr); }
        } else {
            let sr, sown = vs_vval_to_readonly(a, vs, offsets, v, true);
            x64_cvtsi2fp(a, true, dst_wide, dx, sr);
            if sown { vs_free_reg(vs, sr); }
        }
        vs.stack.push(VVal { kind: if dst_wide { VK_F64 } else { VK_F32 }, reg: dx, is64: dst_wide, .. });
        return true, ip + 1;
    }

    return false, ip;
}

fn vs_step_v128_local(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ctx: const VsStepCtx&,
) -> bool, i64 {
    let insns = m.insns[..];
    let ins = insns[ip];
    let op = ins.opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    // Deferred i64x2 scalar-pair local.get + i64x2.extract_lane 0/1 (zero XMM round-trip!)
    if op == 0x20 && vs_is_v128_local(offsets, ins.a) && (ins.a as i32) == vs.vpair_loc
        && ip + 1 < ins_end && insns[ip + 1].opcode == 0xFD1D {
        vs_emit_vpair_extract(a, vs, m, ip + 2, offsets, ins.a, insns[ip + 1].a as i32, (vs_insn_live(vs, ip) & IL_LAST_USE) != 0);
        return true, ip + 2;
    }

    // Fused v128 local.get + i64x2.extract_lane 0/1 (when unpinned on stack; checks vcache first!)
    if op == 0x20 && vs_is_v128_local(offsets, ins.a) && vs.vlocal_reg[ins.a] < 0 && ip + 1 < ins_end
        && insns[ip + 1].opcode == 0xFD1D {
        let lane = insns[ip + 1].a as i32;
        let dst = vs_alloc_reg(a, vs, offsets);
        let cx = vs_vcache_find(vs, ins.a);
        if cx >= 0 {
            if lane == 0 {
                x64_movq_gpr_xmm(a, dst, cx as! u8);
            } else {
                x64_pextrq(a, dst, cx as! u8, lane as! u8);
            }
        } else {
            let disp = vs_ldisp(vs, offsets, ins.a) + lane * 8;
            x64_mov_rm(a, true, dst, RBP, disp);
        }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, ip + 2;
    }

    // v128 local.get / local.set / local.tee
    if op >= 0x20 && op <= 0x22 && vs_is_v128_local(offsets, ins.a) {
        let idx = ins.a;
        // A splat of lane 0 followed by replacement of lane 1 from
        // the same vector is the identity when the tee is dead afterwards.
        if op == 0x22 && ip+5 < ins_end && insns[ip+1].opcode == 0xFD1D && insns[ip+1].a == 0
            && insns[ip+2].opcode == 0xFD12 && insns[ip+3].opcode == 0x20 && insns[ip+3].a == idx
            && (vs_insn_live(vs,ip+3) & IL_LAST_USE) != 0
            && insns[ip+4].opcode == 0xFD1D && insns[ip+4].a == 1
            && insns[ip+5].opcode == 0xFD1E && insns[ip+5].a == 1 {
            return true, ip+6;
        }
        if op == 0x20 {
            vs_vpair_materialize_if(a, vs, offsets, idx);
            vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. });
            return true, ip + 1;
        }
        if op == 0x21 && vs.local_forward[idx] {
            if ip + 1 < ins_end && insns[ip + 1].opcode == 0x20 && insns[ip + 1].a == idx {
                return true, ip + 2;
            }
            if ip + 2 < ins_end && insns[ip + 2].opcode == 0x20 && insns[ip + 2].a == idx {
                let ins1 = insns[ip + 1];
                let op1 = ins1.opcode;
                let val = vs_pop_vec_raw(a, vs, offsets);
                if op1 == 0x20 {
                    if vs_is_v128_local(offsets, ins1.a) {
                        vs_vpair_materialize_if(a, vs, offsets, ins1.a);
                        vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: ins1.a, .. });
                    } else {
                        vs.stack.push(VVal { kind: VK_LOCAL, local_idx: ins1.a, .. });
                    }
                } else if op1 == 0x41 || op1 == 0x43 {
                    vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: ins1.a as u64, .. });
                } else {
                    vs.stack.push(VVal { kind: VK_IMM, is64: true, imm: ins1.u64_val, .. });
                }
                vs.stack.push(val);
                return true, ip + 3;
            }
        }
        let il = vs_insn_live(vs, ip);
        if (il & IL_DEAD_DEF) != 0 {
            vs_vpair_kill_if(vs, idx);
            if op == 0x21 {
                let v = vs_pop_vec_raw(a, vs, offsets);
                if v.kind == VK_XMM { vs_free_xmm(vs, v.reg); }
            }
            return true, ip + 1;
        }
        let v = vs_pop_vec_raw(a, vs, offsets);
        if vs.stack.len > 0 { vs_detach_vlocal(a, vs, offsets, idx); }
        vs_vpair_kill_if(vs, idx);
        let xr = vs.vlocal_reg[idx];
        if xr >= 0 {
            let dx = xr as! u8;
            if v.kind == VK_VLOCAL && v.local_idx == idx {
            } else if v.kind == VK_XMM {
                if v.reg != dx && !x64_vec_retarget(a, v.reg, dx) { x64_sse_op(a, 0x66, 0x6F, dx, v.reg); }
                vs_free_xmm(vs, v.reg);
            } else {
                let sx = vs.vlocal_reg[v.local_idx];
                if sx >= 0 { x64_sse_op(a, 0x66, 0x6F, dx, sx as! u8); }
                else {
                    let cx = vs_vcache_find(vs, v.local_idx);
                    if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, dx, cx as! u8); }
                    else { x64_movdqu_rm(a, dx, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                }
            }
            if op == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. }); }
        } else {
            let disp = vs_ldisp(vs, offsets, idx);
            if v.kind == VK_VLOCAL && v.local_idx == idx {
                if (il & IL_BB_ONLY) == 0 {
                    let t_idx = idx as i32;
                    for ci in 0..vs.vcache_count {
                        if vs.vcache_locals[ci] == t_idx { vs.vcache_bb_only[ci] = false; }
                    }
                }
                if op == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. }); }
            } else {
                let sx, s_own = vs_vec_to_readonly(a, vs, offsets, v);
                if vs.vcache_count > 0 {
                    vs_vcache_put(a, vs, offsets, idx, sx, true, (il & IL_BB_ONLY) != 0);
                } else {
                    x64_movdqu_mr(a, RBP, disp, sx);
                }
                if op == 0x22 {
                    if s_own { vs.stack.push(VVal { kind: VK_XMM, reg: sx, .. }); }
                    else { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. }); }
                } else if s_own {
                    vs_free_xmm(vs, sx);
                }
            }
        }
        return true, ip + 1;
    }

    return false, ip;
}

fn vs_step_bulk(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let ins = m.insns[ip];
    let op = ins.opcode;
    let offsets = ctx.offsets;
    let cs = cold_stubs;
    // Fast inline memory.fill for small constant lengths (<= 64B, memory 0, !spectre)
    if op == 0xFC0B && ctx.memory == 0 && !ctx.spectre && vs.stack.len >= 1 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
        let raw_n = vs.stack[vs.stack.len - 1].imm;
        let n = if ctx.memory64 { raw_n } else { raw_n & 0xFFFFFFFF };
        if n <= (if a.small { 8 } else { 64 }) {
            let _ = vs_pop_raw(a, vs, offsets); // len
            let val_v = vs_pop_raw(a, vs, offsets);
            let vm = if val_v.kind == VK_REG { vs_reg_bit(val_v.reg) } else { 0 };
            let dst_v = vs_pop_raw(a, vs, offsets, vm);
            var dreg: u8 = 0;
            var down = false;
            if ctx.memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, dst_v, true, vm);
                dreg = r; down = own;
            } else {
                let r, own = vs_addr32_to_reg(a, vs, offsets, dst_v, vm);
                dreg = r; down = own;
            }
            let dm = vs_reg_bit(dreg);
            if n == 0 {
                if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, dreg, R15, a.mem0_len_slot); }
                else { x64_cmp_rr(a, true, dreg, R13); }
                x64_jcc(a, CC_A, ctx.traps.bounds);
                if val_v.kind == VK_REG { vs_free_reg(vs, val_v.reg); }
                if down { vs_free_reg(vs, dreg); }
                return true, ip + 1;
            }
            vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, 0, n, dreg, dst_v, vm, ctx.traps.bounds, false);
            if n >= 16 {
                let vx = vs_alloc_xmm(a, vs, offsets);
                if val_v.kind == VK_IMM {
                    let b = val_v.imm & 0xFF;
                    if b == 0 {
                        x64_sse_op(a, 0x66, 0xEF, vx, vx); // pxor vx, vx
                    } else {
                        let q = b * 0x0101010101010101;
                        let ro = vs_add_v128_rodata(a, q, q);
                        x64_movdqu_rip(a, vx, ro);
                    }
                } else {
                    let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, false, dm);
                    x64_movq_xmm_gpr(a, vx, vr);
                    if vown { vs_free_reg(vs, vr); }
                    x64_sse_op(a, 0x66, 0x60, vx, vx);
                    x64_sse_op(a, 0x66, 0x61, vx, vx);
                    x64_sse_op(a, 0x66, 0x62, vx, vx);
                    x64_sse_op(a, 0x66, 0x6C, vx, vx);
                }
                var off: u64 = 0;
                while off + 16 <= n {
                    x64_movdqu_store_idx_d(a, R12, dreg, vx, off as! i32);
                    off += 16;
                }
                if (n & 15) != 0 {
                    x64_movdqu_store_idx_d(a, R12, dreg, vx, (n - 16) as! i32);
                }
                vs_free_xmm(vs, vx);
            } else {
                var vr: u8 = 0;
                var vown = true;
                if val_v.kind == VK_IMM {
                    vr = vs_alloc_reg(a, vs, offsets, dm);
                    let q = (val_v.imm & 0xFF) * 0x0101010101010101;
                    x64_mov_ri_opt(a, n >= 8, vr, q);
                } else if n == 1 {
                    let r, own = vs_vval_to_readonly(a, vs, offsets, val_v, false, dm);
                    vr = r; vown = own;
                } else {
                    vr = vs_vval_to_writable(a, vs, offsets, val_v, true, dm);
                    x64_movzx_r8(a, vr, vr);
                    let mul_r = vs_alloc_reg(a, vs, offsets, dm | vs_reg_bit(vr));
                    x64_mov_ri64(a, mul_r, 0x0101010101010101);
                    x64_imul_rr(a, true, vr, mul_r);
                    vs_free_reg(vs, mul_r);
                }
                if n >= 8 {
                    x64_store_idx64_d(a, R12, dreg, vr, 0);
                    if n > 8 { x64_store_idx64_d(a, R12, dreg, vr, (n - 8) as! i32); }
                } else if n >= 4 {
                    x64_store_idx32_d(a, R12, dreg, vr, 0);
                    if n > 4 { x64_store_idx32_d(a, R12, dreg, vr, (n - 4) as! i32); }
                } else if n >= 2 {
                    x64_store_idx16_d(a, R12, dreg, vr, 0);
                    if n > 2 { x64_store_idx16_d(a, R12, dreg, vr, (n - 2) as! i32); }
                } else {
                    x64_store_idx8_d(a, R12, dreg, vr, 0);
                }
                if vown { vs_free_reg(vs, vr); }
            }
            if down { vs_free_reg(vs, dreg); }
            return true, ip + 1;
        }
    }

    // Fast inline overlap-safe memory.copy for small constant lengths (<= 64B, memory 0, !spectre)
    if op == 0xFC0A && ins.a == 0 && ins.b == 0 && !ctx.spectre && vs.stack.len >= 1 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
        let raw_n = vs.stack[vs.stack.len - 1].imm;
        let n = if ctx.memory64 { raw_n } else { raw_n & 0xFFFFFFFF };
        if n <= (if a.small { 8 } else { 64 }) {
            let _ = vs_pop_raw(a, vs, offsets); // len
            let src_v = vs_pop_raw(a, vs, offsets);
            let sm0 = if src_v.kind == VK_REG { vs_reg_bit(src_v.reg) } else { 0 };
            let dst_v = vs_pop_raw(a, vs, offsets, sm0);
            let dm0 = if dst_v.kind == VK_REG { vs_reg_bit(dst_v.reg) } else { 0 };
            var sreg: u8 = 0;
            var sown = false;
            if ctx.memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, src_v, true, dm0);
                sreg = r; sown = own;
            } else {
                let r, own = vs_addr32_to_reg(a, vs, offsets, src_v, dm0);
                sreg = r; sown = own;
            }
            let sm = vs_reg_bit(sreg);
            var dreg: u8 = 0;
            var down = false;
            if ctx.memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, dst_v, true, sm);
                dreg = r; down = own;
            } else {
                let r, own = vs_addr32_to_reg(a, vs, offsets, dst_v, sm);
                dreg = r; down = own;
            }
            let both = sm | vs_reg_bit(dreg);
            if n == 0 {
                if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, sreg, R15, a.mem0_len_slot); }
                else { x64_cmp_rr(a, true, sreg, R13); }
                x64_jcc(a, CC_A, ctx.traps.bounds);
                if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, dreg, R15, a.mem0_len_slot); }
                else { x64_cmp_rr(a, true, dreg, R13); }
                x64_jcc(a, CC_A, ctx.traps.bounds);
                if down { vs_free_reg(vs, dreg); }
                if sown { vs_free_reg(vs, sreg); }
                return true, ip + 1;
            }
            // Trusted copies fault on their own when they leave the reservation.
            var need_src = !(a.trusted64 && ctx.memory64);
            var need_dst = need_src;
            var sidx: i64 = -1;
            var didx: i64 = -1;
            if !vs.in_hr {
                if src_v.kind == VK_LOCAL { sidx = src_v.local_idx as i64; }
                else if src_v.kind == VK_REG && vs.gp_cache[src_v.reg] >= 0 { sidx = vs.gp_cache[src_v.reg] as i64; }
                if dst_v.kind == VK_LOCAL { didx = dst_v.local_idx as i64; }
                else if dst_v.kind == VK_REG && vs.gp_cache[dst_v.reg] >= 0 { didx = vs.gp_cache[dst_v.reg] as i64; }
                if sidx >= 0 && sidx < vs.bound_val.len && vs.bound_val[sidx] >= n { need_src = false; }
                if didx >= 0 && didx < vs.bound_val.len && vs.bound_val[didx] >= n { need_dst = false; }
            }
            if need_src && need_dst && (vs.min_mem0_bytes >= n || ctx.memory64) {
                let btmp = vs_alloc_reg(a, vs, offsets, both);
                if vs.min_mem0_bytes >= n {
                    if a.free_r13_r14 || a.free_r13 {
                        x64_mov_rm(a, true, btmp, R15, a.mem0_len_slot);
                        x64_sub_ri(a, true, btmp, n as! i32);
                    } else {
                        x64_lea_disp(a, btmp, R13, (0 - (n as i64)) as! i32);
                    }
                } else {
                    if a.free_r13_r14 || a.free_r13 { x64_mov_rm(a, true, btmp, R15, a.mem0_len_slot); }
                    else { x64_mov_rr(a, true, btmp, R13); }
                    x64_sub_ri(a, true, btmp, n as! i32);
                    x64_jcc(a, CC_B, ctx.traps.bounds);
                }
                x64_cmp_rr(a, true, sreg, btmp);
                x64_jcc(a, CC_A, ctx.traps.bounds);
                x64_cmp_rr(a, true, dreg, btmp);
                x64_jcc(a, CC_A, ctx.traps.bounds);
                vs_free_reg(vs, btmp);
                if !vs.in_hr {
                    if sidx >= 0 && sidx < vs.bound_val.len { vs_bound_record(vs, sidx as u32, n); }
                    if didx >= 0 && didx < vs.bound_val.len { vs_bound_record(vs, didx as u32, n); }
                }
            } else {
                if need_src { vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, 0, n, sreg, src_v, both, ctx.traps.bounds, false); }
                if need_dst { vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, 0, n, dreg, dst_v, both, ctx.traps.bounds, false); }
            }
            if n >= 16 {
                let chunks: i64 = if n == 16 { 1 } else if n <= 32 { 2 } else if n <= 48 { 3 } else { 4 };
                var offs: i32[4] = [0, 0, 0, 0];
                if chunks == 1 {
                    offs[0] = 0;
                } else if chunks == 2 {
                    offs[0] = 0; offs[1] = (n - 16) as! i32;
                } else if chunks == 3 {
                    offs[0] = 0; offs[1] = 16; offs[2] = (n - 16) as! i32;
                } else {
                    offs[0] = 0; offs[1] = 16; offs[2] = 32; offs[3] = (n - 16) as! i32;
                }
                let lo, hi, packed = vs_copy_prefix(vs, m, ip, ctx.memory64, n, ctx.library_stack_trap >= 0);
                let first: i64 = if lo >= 0 { 1 } else { packed };
                var xregs: u8[4] = [0, 0, 0, 0];
                var xmask: u32 = 0;
                for k in first..chunks {
                    let xr = vs_alloc_xmm(a, vs, offsets, xmask);
                    xregs[k] = xr;
                    xmask |= vs_reg_bit(xr);
                }
                for k in first..chunks {
                    x64_movdqu_idx_d(a, xregs[k], R12, sreg, offs[k]);
                }
                // All remaining source bytes are in registers before
                // either destination store, including for overlapping copies.
                if lo >= 0 {
                    if lo >= 16 { x64_movsd_store_idx_d(a, R12, dreg, (lo - 16) as u8, 0); }
                    else { x64_store_idx64_d(a, R12, dreg, lo as u8, 0); }
                    if hi >= 16 { x64_movsd_store_idx_d(a, R12, dreg, (hi - 16) as u8, 8); }
                    else { x64_store_idx64_d(a, R12, dreg, hi as u8, 8); }
                }
                for k in packed {
                    x64_movdqu_store_idx_d(a, R12, dreg, 8+(k as u8), offs[k]);
                }
                for k in first..chunks {
                    x64_movdqu_store_idx_d(a, R12, dreg, xregs[k], offs[k]);
                }
                for k in first..chunks {
                    vs_free_xmm(vs, xregs[k]);
                }
            } else if n >= 8 {
                let t0 = vs_alloc_reg(a, vs, offsets, both);
                x64_load_idx64_d(a, t0, R12, sreg, 0);
                if n == 8 {
                    x64_store_idx64_d(a, R12, dreg, t0, 0);
                } else if ((both | vs_reg_bit(t0) | vs.pinned_mask) & 0x0887) != 0x0887 {
                    let t1 = vs_alloc_reg(a, vs, offsets, both | vs_reg_bit(t0));
                    x64_load_idx64_d(a, t1, R12, sreg, (n - 8) as! i32);
                    x64_store_idx64_d(a, R12, dreg, t0, 0);
                    x64_store_idx64_d(a, R12, dreg, t1, (n - 8) as! i32);
                    vs_free_reg(vs, t1);
                } else {
                    let x0 = vs_alloc_xmm(a, vs, offsets);
                    x64_movsd_idx_d(a, x0, R12, sreg, (n - 8) as! i32);
                    x64_store_idx64_d(a, R12, dreg, t0, 0);
                    x64_movsd_store_idx_d(a, R12, dreg, x0, (n - 8) as! i32);
                    vs_free_xmm(vs, x0);
                }
                vs_free_reg(vs, t0);
            } else if n >= 4 {
                let t0 = vs_alloc_reg(a, vs, offsets, both);
                x64_load_idx32_d(a, t0, R12, sreg, 0);
                if n == 4 {
                    x64_store_idx32_d(a, R12, dreg, t0, 0);
                } else if ((both | vs_reg_bit(t0) | vs.pinned_mask) & 0x0887) != 0x0887 {
                    let t1 = vs_alloc_reg(a, vs, offsets, both | vs_reg_bit(t0));
                    x64_load_idx32_d(a, t1, R12, sreg, (n - 4) as! i32);
                    x64_store_idx32_d(a, R12, dreg, t0, 0);
                    x64_store_idx32_d(a, R12, dreg, t1, (n - 4) as! i32);
                    vs_free_reg(vs, t1);
                } else {
                    let x0 = vs_alloc_xmm(a, vs, offsets);
                    x64_movss_idx_d(a, x0, R12, sreg, (n - 4) as! i32);
                    x64_store_idx32_d(a, R12, dreg, t0, 0);
                    x64_movss_store_idx_d(a, R12, dreg, x0, (n - 4) as! i32);
                    vs_free_xmm(vs, x0);
                }
                vs_free_reg(vs, t0);
            } else if n >= 2 {
                let t0 = vs_alloc_reg(a, vs, offsets, both);
                x64_load_idx16_zx_d(a, t0, R12, sreg, 0);
                if n == 2 {
                    x64_store_idx16_d(a, R12, dreg, t0, 0);
                } else if ((both | vs_reg_bit(t0) | vs.pinned_mask) & 0x0887) != 0x0887 {
                    let t1 = vs_alloc_reg(a, vs, offsets, both | vs_reg_bit(t0));
                    x64_load_idx16_zx_d(a, t1, R12, sreg, 1);
                    x64_store_idx16_d(a, R12, dreg, t0, 0);
                    x64_store_idx16_d(a, R12, dreg, t1, 1);
                    vs_free_reg(vs, t1);
                } else {
                    let x0 = vs_alloc_xmm(a, vs, offsets);
                    x64_movd_xmm_gpr(a, x0, t0);
                    x64_load_idx16_zx_d(a, t0, R12, sreg, 1);
                    x64_store_idx16_d(a, R12, dreg, t0, 1);
                    x64_movd_gpr_xmm(a, t0, x0);
                    x64_store_idx16_d(a, R12, dreg, t0, 0);
                    vs_free_xmm(vs, x0);
                }
                vs_free_reg(vs, t0);
            } else {
                let t0 = vs_alloc_reg(a, vs, offsets, both);
                x64_load_idx8_zx_d(a, t0, R12, sreg, 0);
                x64_store_idx8_d(a, R12, dreg, t0, 0);
                vs_free_reg(vs, t0);
            }
            if down { vs_free_reg(vs, dreg); }
            if sown { vs_free_reg(vs, sreg); }
            return true, ip + 1;
        }
    }

    // Dynamic-length memory.copy (memory 0, !spectre) directly from vs.stack via shared memcpy helper!
    if op == 0xFC0A && ins.a == 0 && ins.b == 0 && !ctx.spectre && cs && cs.memcpy_lbl >= 0
        && (!vs.store_mode || !m.memories[0].shared) {
        let len_v = vs_pop_raw(a, vs, offsets);
        let lm = if len_v.kind == VK_REG { vs_reg_bit(len_v.reg) } else { 0 };
        let src_v = vs_pop_raw(a, vs, offsets, lm);
        let sm = if src_v.kind == VK_REG { vs_reg_bit(src_v.reg) } else { 0 };
        let dst_v = vs_pop_raw(a, vs, offsets, lm | sm);
        let dm = if dst_v.kind == VK_REG { vs_reg_bit(dst_v.reg) } else { 0 };
        let arg_mask = lm | sm | dm;
        if len_v.kind == VK_LOCAL && vs.local_reg[len_v.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, len_v.local_idx); }
        if src_v.kind == VK_LOCAL && vs.local_reg[src_v.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, src_v.local_idx); }
        if dst_v.kind == VK_LOCAL && vs.local_reg[dst_v.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, dst_v.local_idx); }
        if vs.stack.len > 0 {
            var need_flush = false;
            for j in 0..vs.stack.len {
                let vk = vs.stack[j].kind;
                if vk == VK_REG || vk == VK_XMM || vk == VK_F32 || vk == VK_F64 { need_flush = true; break; }
                if vk == VK_LOCAL {
                    let slr = vs.local_reg[vs.stack[j].local_idx];
                    if slr >= 0 && ((slr as! u8) == RDI || (slr as! u8) == R11) { need_flush = true; break; }
                }
            }
            if need_flush {
                vs_spill_prefix(a, vs, offsets, vs.stack.len);
            } else {
                for j in 0..vs.stack.len {
                    let vj = vs.stack[j];
                    if vj.kind == VK_LOCAL && vs.local_reg[vj.local_idx] < 0 {
                        vs_gpcache_flush_local(a, vs, offsets, vj.local_idx);
                    }
                }
            }
        }
        if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
        vs_gpcache_flush(a, vs, offsets, false);
        vs_gpconst_flush(a, vs, offsets, false);
        vs_gpcache_clear(vs);
        vs_place_3_args(a, vs, offsets, dst_v, src_v, len_v, RDI, R11, RCX, ctx.memory64, ctx.memory64, ctx.memory64);
        vs.live_mask &= ~arg_mask;
        cs.memcpy_used = true;
        x64_call(a, cs.memcpy_lbl);
        return true, ip + 1;
    }

    // Dynamic-length memory.fill (memory 0, !spectre) directly from vs.stack (zero [RSP] push/pop!)
    if op == 0xFC0B && ctx.memory == 0 && !ctx.spectre && (!vs.store_mode || !m.memories[0].shared) {
        let len_v = vs_pop_raw(a, vs, offsets);
        let lm = if len_v.kind == VK_REG { vs_reg_bit(len_v.reg) } else { 0 };
        let val_v = vs_pop_raw(a, vs, offsets, lm);
        let vm = if val_v.kind == VK_REG { vs_reg_bit(val_v.reg) } else { 0 };
        let dst_v = vs_pop_raw(a, vs, offsets, lm | vm);
        let dm = if dst_v.kind == VK_REG { vs_reg_bit(dst_v.reg) } else { 0 };
        let arg_mask = lm | vm | dm;
        if len_v.kind == VK_LOCAL && vs.local_reg[len_v.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, len_v.local_idx); }
        if val_v.kind == VK_LOCAL && vs.local_reg[val_v.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, val_v.local_idx); }
        if dst_v.kind == VK_LOCAL && vs.local_reg[dst_v.local_idx] < 0 { vs_gpcache_flush_local(a, vs, offsets, dst_v.local_idx); }
        if vs.stack.len > 0 {
            var need_flush = false;
            for j in 0..vs.stack.len {
                let vk = vs.stack[j].kind;
                if vk == VK_REG || vk == VK_XMM || vk == VK_F32 || vk == VK_F64 { need_flush = true; break; }
                if vk == VK_LOCAL {
                    let slr = vs.local_reg[vs.stack[j].local_idx];
                    if slr >= 0 && ((slr as! u8) == RDI || (slr as! u8) == R11) { need_flush = true; break; }
                }
            }
            if need_flush {
                vs_spill_prefix(a, vs, offsets, vs.stack.len);
            } else {
                for j in 0..vs.stack.len {
                    let vj = vs.stack[j];
                    if vj.kind == VK_LOCAL && vs.local_reg[vj.local_idx] < 0 {
                        vs_gpcache_flush_local(a, vs, offsets, vj.local_idx);
                    }
                }
            }
        }
        if vs.vpair_loc >= 0 { vs_vpair_materialize(a, vs, offsets); }
        vs_gpcache_flush(a, vs, offsets, false);
        vs_gpconst_flush(a, vs, offsets, false);
        vs_gpcache_clear(vs);
        vs_place_3_args(a, vs, offsets, dst_v, val_v, len_v, RDI, RAX, RCX, ctx.memory64, false, ctx.memory64);
        vs.live_mask &= ~arg_mask;
        if cs && cs.memset_lbl >= 0 {
            cs.memset_used = true;
            x64_call(a, cs.memset_lbl);
            return true, ip + 1;
        }
        if !ctx.memory64 {
            x64_lea_sib_w(a, true, R11, RDI, RCX);
        } else {
            x64_mov_rr(a, true, R11, RDI);
            x64_add_rr(a, true, R11, RCX);
            x64_jcc(a, CC_B, ctx.traps.bounds);
        }
        if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, R11, R15, a.mem0_len_slot); }
        else { x64_cmp_rr(a, true, R11, R13); }
        x64_jcc(a, CC_A, ctx.traps.bounds);
        x64_add_rr(a, true, RDI, R12);
        if a.isa >= 3 {
            let fill_small = x64_new_label(a);
            let fill_vec = x64_new_label(a);
            x64_cmp_ri(a, true, RCX, 64);
            x64_jcc(a, CC_B, fill_small);
            x64_movd_xmm_gpr(a, 0, RAX);
            a.code.append([0xc4, 0xe2, 0x7d, 0x78, 0xc0]); // vpbroadcastb ymm0, xmm0
            x64_bind(a, fill_vec);
            a.code.append([0xc5, 0xfe, 0x7f, 0x07]);       // vmovdqu [rdi], ymm0
            a.code.append([0xc5, 0xfe, 0x7f, 0x47, 0x20]); // vmovdqu [rdi+32], ymm0
            x64_add_ri(a, true, RDI, 64);
            x64_sub_ri(a, true, RCX, 64);
            x64_cmp_ri(a, true, RCX, 64);
            x64_jcc(a, CC_AE, fill_vec);
            a.code.append([0xc5, 0xf8, 0x77]); // vzeroupper
            x64_bind(a, fill_small);
        } else {
            let fill_small = x64_new_label(a);
            let fill_vec = x64_new_label(a);
            let fill_tail = x64_new_label(a);
            x64_cmp_ri(a, true, RCX, 16);
            x64_jcc(a, CC_B, fill_small);
            a.code.append([0x0f, 0xb6, 0xc0]); // movzx eax, al
            x64_mov_ri64(a, R11, 0x0101010101010101);
            a.code.append([0x49, 0x0f, 0xaf, 0xc3]); // imul rax, r11
            x64_movq_xmm_gpr(a, 0, RAX);
            a.code.append([0x66, 0x0f, 0x6c, 0xc0]); // punpcklqdq xmm0, xmm0
            x64_cmp_ri(a, true, RCX, 64);
            x64_jcc(a, CC_B, fill_tail);
            x64_bind(a, fill_vec);
            a.code.append([0xf3, 0x0f, 0x7f, 0x07]);       // movdqu [rdi], xmm0
            a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x10]); // movdqu [rdi+16], xmm0
            a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x20]); // movdqu [rdi+32], xmm0
            a.code.append([0xf3, 0x0f, 0x7f, 0x47, 0x30]); // movdqu [rdi+48], xmm0
            x64_add_ri(a, true, RDI, 64);
            x64_sub_ri(a, true, RCX, 64);
            x64_cmp_ri(a, true, RCX, 64);
            x64_jcc(a, CC_AE, fill_vec);
            x64_bind(a, fill_tail);
            x64_cmp_ri(a, true, RCX, 16);
            x64_jcc(a, CC_B, fill_small);
            a.code.append([0xf3, 0x0f, 0x7f, 0x07]); // movdqu [rdi], xmm0
            x64_add_ri(a, true, RDI, 16);
            x64_sub_ri(a, true, RCX, 16);
            x64_jmp(a, fill_tail);
            x64_bind(a, fill_small);
        }
        a.code.append("\xf3\xaa"); // rep stosb
        return true, ip + 1;
    }

    return false, ip;
}

fn vs_simd_splat_f32(a: X64Asm&, vs: X64VState&, offsets: const i32[:], src: VVal) {
    let sx, own = vs_fval_to_xmm_ro(a, vs, offsets, src, false);
    let dx = if own { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
    x64_pshufd(a, dx, sx, 0);
    vs.stack.push(VVal { kind: VK_XMM, reg: dx, .. });
}

fn vs_simd_try_replace_lane32(
    a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    sub: u16, dst_x: u8, val: VVal, lane: u8,
) -> bool {
    if (sub == 28 || sub == 32) && val.kind == VK_LOCAL && vs.local_reg[val.local_idx] < 0
        && (val.local_idx >= vs.flocal_reg.len || vs.flocal_reg[val.local_idx] < 0)
        && vs_gpcache_find(vs, val.local_idx) < 0
        && (!vs.gp_const_dirty || vs_gpconst_find(vs, val.local_idx) < 0) {
        x64_pinsrd_mem(a, dst_x, RBP, vs_ldisp(vs, offsets, val.local_idx), lane);
        vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
        return true;
    }
    if sub == 32 && (val.kind == VK_F32 || val.kind == VK_LOCAL) {
        let sx, own = vs_fval_to_xmm_ro(a, vs, offsets, val, false, vs_reg_bit(dst_x));
        x64_sse3a_op_imm(a, 0x21, dst_x, sx, (lane << 4) as! u8); // insertps
        if own { vs_free_xmm(vs, sx); }
        vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
        return true;
    }
    return false;
}

// Unsigned min with caps below 2^31 makes the conversion's
// overflow sentinel (0x80000000) equivalent to UINT_MAX.
// MAXPS with zero as the second operand also clears NaNs.
fn vs_simd_try_trunc_sat_capped(
    a: X64Asm&, vs: X64VState&, m: const wdec::Module&,
    ip: i64, ins_end: i64, dst: u8, tmp: u8,
) -> bool {
    if ip + 2 >= ins_end || m.insns[ip + 1].opcode != 0xFD0C || m.insns[ip + 2].opcode != 0xFDB7 {
        return false;
    }
    let cap = m.insns[ip + 1];
    if ((cap.u64_val | cap.u64_val2) & 0x8000000080000000) != 0 {
        return false;
    }
    if m.insns[ip].opcode == 0xFDF8 {
        // CVTT returns INT_MIN on overflow. Like any negative integer
        // and INT_MAX, it exceeds every allowed cap in unsigned order.
        // Only NaNs need correction. Fractions in (-1,0) truncate to 0.
        x64_sse_op(a, 0, 0x28, tmp, dst);
        x64_sse_op(a, 0, 0xc2, tmp, dst);
        a.code.push(7); // cmpordps
        x64_sse_op(a, 0xf3, 0x5b, dst, dst);
        x64_sse_op(a, 0x66, 0xdb, dst, tmp);
    } else {
        x64_sse_op(a, 0, 0x57, tmp, tmp);
        x64_sse_op(a, 0, 0x5f, dst, tmp);
        x64_sse_op(a, 0xf3, 0x5b, dst, dst);
    }
    let ro = vs_add_v128_rodata(a, cap.u64_val, cap.u64_val2);
    x64_sse38_rip(a, 0x3b, dst, ro);
    vs_free_xmm(vs, tmp);
    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
    return true;
}

// select(x, constant, x == x) preserves every non-NaN bit
// pattern, including negative zero. Keep x in XMM on that path.
fn vs_try_f32_nan_select(
    a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    m: const wdec::Module&, ip: i64, ins_end: i64, idx: u32,
) -> bool {
    if ip + 5 >= ins_end || m.insns[ip + 1].opcode != 0x43
        || m.insns[ip + 2].opcode != 0x20 || m.insns[ip + 2].a != idx
        || m.insns[ip + 3].opcode != 0x20 || m.insns[ip + 3].a != idx
        || (vs_insn_live(vs, ip + 3) & IL_LAST_USE) == 0
        || m.insns[ip + 4].opcode != 0x5B || m.insns[ip + 5].opcode != 0x1B {
        return false;
    }
    let v = vs_pop_float_raw(a, vs, offsets, false);
    let x = vs_fval_to_xmm_rw(a, vs, offsets, v, false);
    let ordered = x64_new_label(a);
    x64_ucomiss(a, x, x);
    x64_jcc(a, CC_NP, ordered);
    let ro = x64_add_u32_rodata(a, m.insns[ip + 1].a);
    x64_movss_rip(a, x, ro);
    x64_bind(a, ordered);
    vs.stack.push(VVal { kind: VK_F32, reg: x, .. });
    return true;
}

// op(l, r) with three operands. Where possible, the result takes the register
// of an operand that ends here.
fn vs_emit_vec_op(a: X64Asm&, vs: X64VState&, offsets: const i32[:], map: u8, pp: u8, op: u8, l: VVal, r: VVal) -> u8 {
    let rm = if r.kind == VK_XMM { vs_reg_bit(r.reg) } else { 0 };
    let lx, lown = vs_vec_to_readonly(a, vs, offsets, l, rm);
    if l.kind == VK_VLOCAL && r.kind == VK_VLOCAL && l.local_idx == r.local_idx {
        let dst = if lown { lx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(lx)) };
        x64_vec_op(a, map, pp, op, dst, lx, lx);
        return dst;
    }
    let rx, rown = vs_vec_to_readonly(a, vs, offsets, r, vs_reg_bit(lx));
    let dst = if lown { lx } else if rown { rx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(lx) | vs_reg_bit(rx)) };
    x64_vec_op(a, map, pp, op, dst, lx, rx, rown);
    if rown && rx != dst { vs_free_xmm(vs, rx); }
    return dst;
}

// The checked address of a vector load or store, as base + index + disp.
struct VecAddress { base: u8 = 0, index: u8 = 0, base_own: bool = false, index_own: bool = false }

fn vs_vec_address(a: X64Asm&, vs: X64VState&, ctx: const VsStepCtx&, addr: VVal, off: u64, size: u64) -> VecAddress {
    let offsets = ctx.offsets;
    var at = VecAddress { base: R12 };
    if ctx.memory64 {
        let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
        at.index = r; at.index_own = own;
    } else {
        let r, own = vs_addr32_to_reg(a, vs, offsets, addr);
        at.index = r; at.index_own = own;
    }
    if ctx.memory == 0 {
        vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, off, size, at.index, addr, 0, ctx.traps.bounds);
    } else {
        vs_emit_extra_bounds(a, vs, offsets, ctx.memory64, off, size, at.index, ctx.extra_off, 0, ctx.traps.bounds);
        at.base = vs_alloc_reg(a, vs, offsets, vs_reg_bit(at.index));
        at.base_own = true;
        x64_mov_rm(a, true, at.base, R15, ctx.extra_off);
    }
    return at;
}

fn vs_free_vec_address(vs: X64VState&, at: VecAddress) {
    if at.base_own { vs_free_reg(vs, at.base); }
    if at.index_own { vs_free_reg(vs, at.index); }
}

// v128.loadN_lane and v128.storeN_lane without a detour through a general
// register.
fn vs_emit_lane_memory(a: X64Asm&, vs: X64VState&, ctx: const VsStepCtx&, ins: const wdec::Instruction&, sub: u16) {
    let offsets = ctx.offsets;
    let store = sub >= 88;
    let size = (1 as i32) << ((sub % 4) as i32);
    let lane = ins.aux;
    let disp = ins.u64_val as! i32;
    let v = vs_pop_vec_raw(a, vs, offsets);
    let addr = vs_pop_raw(a, vs, offsets);
    let at = vs_vec_address(a, vs, ctx, addr, ins.u64_val, size as u64);
    var x: u8 = 0;
    var own = true;
    if store {
        let r, o = vs_vec_to_readonly(a, vs, offsets, v);
        x = r; own = o;
    } else { x = vs_vec_to_writable(a, vs, offsets, v); }
    if size == 8 {
        if store && lane == 0 { x64_sse_idx_d(a, 0x66, 0, 0xD6, x, at.base, at.index, disp); } // movq
        else { x64_sse_idx_d(a, 0, 0, (if lane == 0 { 0x12 } else { 0x16 }) + (if store { 1 } else { 0 }), x, at.base, at.index, disp); } // movlps, movhps
    } else if size == 2 && !store {
        x64_sse_idx_d(a, 0x66, 0, 0xC4, x, at.base, at.index, disp); // pinsrw
        a.code.push(lane);
    } else if size == 4 && store && lane == 0 {
        x64_sse_idx_d(a, 0x66, 0, 0x7E, x, at.base, at.index, disp); // movd
    } else {
        let codes: u8[3] = [0x14, 0x15, 0x16]; // pextrb, pextrw, pextrd
        let op: u8 = if store { codes[sub % 4] } else if size == 1 { 0x20 } else { 0x22 }; // pinsrb, pinsrd
        x64_sse_idx_d(a, 0x66, 0x3A, op, x, at.base, at.index, disp);
        a.code.push(lane);
    }
    vs_free_vec_address(vs, at);
    if !store { vs.stack.push(VVal { kind: VK_XMM, reg: x, .. }); }
    else if own { vs_free_xmm(vs, x); }
}

fn vs_step_simd_op(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
) -> bool, i64 {
    let ins = m.insns[ip];
    let op = ins.opcode;
    let vex = a.vex;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    // Fused v128.load + i64x2.extract_lane 0/1 (memory 0, !spectre)
    if op == 0xFD00 && ctx.memory == 0 && !ctx.spectre && ip + 1 < ins_end
        && m.insns[ip + 1].opcode == 0xFD1D {
        let off = ins.u64_val;
        if off <= 0x7FFFFFFF && off + 16 <= 0x7FFFFFFF {
            let lane = (m.insns[ip + 1].a as u64) * 8;
            let addr = vs_pop_raw(a, vs, offsets);
            var areg: u8 = 0;
            var aown = false;
            if ctx.memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                areg = r; aown = own;
            } else {
                let r, own = vs_addr32_to_reg(a, vs, offsets, addr);
                areg = r; aown = own;
            }
            vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, off, 16, areg, addr, 0, ctx.traps.bounds, lane != 0);
            let dst = vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown);
            x64_load_idx64_d(a, dst, R12, areg, (off + lane) as! i32);
            if aown && areg != dst { vs_free_reg(vs, areg); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 2;
        }
    }

    // Relaxed SIMD fast paths (in-register swizzle and laneselect)
    if op == 0xFA00 {
        vs_emit_swizzle(a, vs, offsets);
        return true, ip + 1;
    }
    if op >= 0xFA09 && op <= 0xFA0C {
        vs_emit_bitselect(a, vs, offsets);
        return true, ip + 1;
    }

    // Register-allocated SIMD operations (zero [RSP] spills!)
    if op >= 0xFD00 && op <= 0xFDFF {
        let sub = op - 0xFD00;

        // v128.load* (sub 1..10, 92, 93: loadNxM, load_splat, load32/64_zero)
        if ((sub >= 1 && sub <= 10) || sub == 92 || sub == 93) && (ctx.memory == 0 || ctx.extra_off != 0) && !ctx.spectre {
            let off = ins.u64_val;
            let size: u64 = if sub <= 6 || sub == 93 { 8 } else if sub == 92 { 4 } else { (1 as u64) << (sub - 7) };
            if off <= 0x7FFFFFFF && off + size <= 0x7FFFFFFF {
                let addr = vs_pop_raw(a, vs, offsets);
                let at = vs_vec_address(a, vs, ctx, addr, off, size);
                let disp = off as! i32;
                let dst_x = vs_alloc_xmm(a, vs, offsets);
                if sub <= 6 {
                    let ext_ops: u8[6] = [0x20, 0x30, 0x23, 0x33, 0x25, 0x35];
                    x64_sse_idx_d(a, 0x66, 0x38, ext_ops[sub - 1], dst_x, at.base, at.index, disp); // pmovsx, pmovzx
                } else if size == 8 {
                    if sub == 10 { x64_sse_idx_d(a, 0xF2, 0, 0x12, dst_x, at.base, at.index, disp); } // movddup
                    else { x64_sse_idx_d(a, 0xF3, 0, 0x7E, dst_x, at.base, at.index, disp); } // movq
                } else if size == 4 {
                    x64_movss_idx_d(a, dst_x, at.base, at.index, disp);
                    if sub == 9 { x64_pshufd(a, dst_x, dst_x, 0); }
                } else {
                    let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(at.base) | vs_reg_bit(at.index));
                    if size == 1 { x64_load_idx8_zx_d(a, tmp, at.base, at.index, disp); }
                    else { x64_load_idx16_zx_d(a, tmp, at.base, at.index, disp); }
                    x64_movd_xmm_gpr(a, dst_x, tmp);
                    vs_free_reg(vs, tmp);
                    if size == 1 { x64_sse_op(a, 0x66, 0x60, dst_x, dst_x); }
                    x64_sse_op(a, 0x66, 0x61, dst_x, dst_x);
                    x64_pshufd(a, dst_x, dst_x, 0);
                }
                vs_free_vec_address(vs, at);
                vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
                return true, ip + 1;
            }
        }

        if sub >= 84 && sub <= 91 && (ctx.memory == 0 || ctx.extra_off != 0) && !ctx.spectre && ins.u64_val < 0x7FFFFFF0 {
            vs_emit_lane_memory(a, vs, ctx, ins, sub);
            return true, ip + 1;
        }

        // v128.load (memory 0 or extra_off != 0, !spectre)
        if sub == 0 && (ctx.memory == 0 || ctx.extra_off != 0) && !ctx.spectre {
            let off = ins.u64_val;
            if off <= 0x7FFFFFFF && off + 16 <= 0x7FFFFFFF {
                let addr = vs_pop_raw(a, vs, offsets);
                var areg: u8 = 0;
                var aown = false;
                if ctx.memory64 {
                    let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                    areg = r; aown = own;
                } else {
                    let r, own = vs_addr32_to_reg(a, vs, offsets, addr);
                    areg = r; aown = own;
                }
                var base_reg: u8 = R12;
                var bown = false;
                if ctx.memory == 0 {
                    let cf_vld = !(ip + 1 < ins_end && m.insns[ip + 1].opcode == 0xFD1D && m.insns[ip + 1].a == 0);
                    let g64_v = a.implicit_guards64 && ctx.memory64 && cf_vld && off <= MEM64_GUARD_TAIL && 16 <= MEM64_GUARD_TAIL - off;
                    if !g64_v && !(a.implicit_guards && !ctx.memory64) && !vs.in_hr
                        && addr.kind == VK_LOCAL && addr.local_idx < vs.bound_val.len
                        && vs.bound_val[addr.local_idx] < off + 16 {
                        let span = vs_field_span(m, ip, ins_end, addr.local_idx, off + 16, ctx.memory64);
                        vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, 0, span, areg, addr, 0, ctx.traps.bounds, cf_vld);
                    } else {
                        vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, off, 16, areg, addr, 0, ctx.traps.bounds, cf_vld);
                    }
                } else {
                    vs_emit_extra_bounds(a, vs, offsets, ctx.memory64, off, 16, areg, ctx.extra_off, 0, ctx.traps.bounds);
                    base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                    bown = true;
                    x64_mov_rm(a, true, base_reg, R15, ctx.extra_off);
                }
                if ip + 1 < ins_end {
                    let n1 = m.insns[ip + 1];
                    if n1.opcode == 0xFD1D {
                        let dst = if bown && !(aown && vs.gp_cache[areg] < 0) { base_reg }
                            else { vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown) };
                        x64_load_idx64_d(a, dst, base_reg, areg, (off as! i32) + (n1.a as! i32) * 8);
                        if bown && base_reg != dst { vs_free_reg(vs, base_reg); }
                        if aown && areg != dst { vs_free_reg(vs, areg); }
                        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                        return true, ip + 2;
                    }
                    if (n1.opcode == 0x21 || n1.opcode == 0x22)
                        && vs_is_v128_local(offsets, n1.a) && !vs.local_forward[n1.a] {
                        let il1 = vs_insn_live(vs, ip + 1);
                        let tidx = n1.a;
                        if (il1 & IL_DEAD_DEF) == 0 {
                            if vs.stack.len > 0 { vs_detach_vlocal(a, vs, offsets, tidx); }
                            vs_vpair_kill_if(vs, tidx);
                            let txr = vs.vlocal_reg[tidx];
                            if txr >= 0 {
                                x64_movdqu_idx_d(a, txr as! u8, base_reg, areg, off as! i32);
                                if bown { vs_free_reg(vs, base_reg); }
                                if aown { vs_free_reg(vs, areg); }
                                if n1.opcode == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: tidx, .. }); }
                                return true, ip + 2;
                            } else if vs.vcache_count > 0 {
                                let cx = vs_vcache_alloc(a, vs, offsets, tidx, (il1 & IL_BB_ONLY) != 0);
                                x64_movdqu_idx_d(a, cx, base_reg, areg, off as! i32);
                                if bown { vs_free_reg(vs, base_reg); }
                                if aown { vs_free_reg(vs, areg); }
                                if n1.opcode == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: tidx, .. }); }
                                return true, ip + 2;
                            }
                        }
                    }
                }
                let dst_x = vs_alloc_xmm(a, vs, offsets);
                x64_movdqu_idx_d(a, dst_x, base_reg, areg, off as! i32);
                if bown { vs_free_reg(vs, base_reg); }
                if aown { vs_free_reg(vs, areg); }
                vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
                return true, ip + 1;
            }
        }

        // v128.store (memory 0 or extra_off != 0, !spectre)
        if sub == 11 && (ctx.memory == 0 || ctx.extra_off != 0) && !ctx.spectre {
            let off = ins.u64_val;
            if off <= 0x7FFFFFFF && off + 16 <= 0x7FFFFFFF {
                let val = vs_pop_vec_raw(a, vs, offsets);
                let addr = vs_pop_raw(a, vs, offsets);
                var areg: u8 = 0;
                var aown = false;
                if ctx.memory64 {
                    let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                    areg = r; aown = own;
                } else {
                    let r, own = vs_addr32_to_reg(a, vs, offsets, addr);
                    areg = r; aown = own;
                }
                var base_reg: u8 = R12;
                var bown = false;
                if ctx.memory == 0 {
                    vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, off, 16, areg, addr, 0, ctx.traps.bounds);
                } else {
                    vs_emit_extra_bounds(a, vs, offsets, ctx.memory64, off, 16, areg, ctx.extra_off, 0, ctx.traps.bounds);
                    base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                    bown = true;
                    x64_mov_rm(a, true, base_reg, R15, ctx.extra_off);
                }
                let vx, vown = vs_vec_to_readonly(a, vs, offsets, val);
                x64_movdqu_store_idx_d(a, base_reg, areg, vx, off as! i32);
                if vown { vs_free_xmm(vs, vx); }
                if bown { vs_free_reg(vs, base_reg); }
                if aown { vs_free_reg(vs, areg); }
                return true, ip + 1;
            }
        }

        // v128.const (with zero-rhs fusion into immediately following i8x16.shuffle!)
        if sub == 12 {
            let is_zero = ins.u64_val == 0 && ins.u64_val2 == 0;
            if is_zero && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0xFD0D {
                let sh = m.insns[ip + 1];
                let fused = vs_emit_shuffle(a, vs, offsets, sh.u64_val, sh.u64_val2, true, m, ip + 2, ins_end);
                return true, ip + (if fused { 3 } else { 2 });
            }
            if is_zero && ip+2 < ins_end && m.insns[ip+1].opcode == 0x20 && m.insns[ip+2].opcode == 0xFD0D {
                // Swap shuffle inputs by toggling the source bit in every lane.
                let idx = m.insns[ip+1].a;
                let sh = m.insns[ip+2];
                let bit: u64 = 0x1010101010101010;
                vs_vpair_materialize_if(a, vs, offsets, idx);
                vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. });
                let fused = vs_emit_shuffle(a, vs, offsets, sh.u64_val ^ bit, sh.u64_val2 ^ bit, true, m, ip+3, ins_end);
                return true, ip + (if fused { 4 } else { 3 });
            }
            if ip+1 < ins_end {
                let next = m.insns[ip+1].opcode;
                if next == 0xFDE4 || next == 0xFDE6 || next == 0xFDB7 {
                    let v = vs_pop_vec_raw(a, vs, offsets);
                    let dst = vs_vec_to_writable(a, vs, offsets, v);
                    let ro = vs_add_v128_rodata(a, ins.u64_val, ins.u64_val2);
                    if next == 0xFDB7 { x64_sse38_rip(a, 0x3B, dst, ro); }
                    else { x64_sse_scalar_rip(a, 0, if next == 0xFDE4 { 0x58 } else { 0x59 }, dst, ro); }
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                    return true, ip+2;
                }
            }
            let dst_x = vs_alloc_xmm(a, vs, offsets);
            if is_zero {
                x64_sse_op(a, 0x66, 0xEF, dst_x, dst_x); // pxor
            } else {
                let ro = vs_add_v128_rodata(a, ins.u64_val, ins.u64_val2);
                x64_movdqu_rip(a, dst_x, ro);
            }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, is64: is_zero, .. });
            return true, ip + 1;
        }

        // i8x16.shuffle (13) / i8x16.swizzle (14) directly in XMM via pshufd / palignr / punpck / pshufb
        if sub == 13 {
            let fused = vs_emit_shuffle(a, vs, offsets, ins.u64_val, ins.u64_val2, false, m, ip + 1, ins_end);
            return true, ip + (if fused { 2 } else { 1 });
        }
        if sub == 14 {
            vs_emit_swizzle(a, vs, offsets);
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4/i64x2/f32x4/f64x2.splat (with fused i64x2.splat + push + i64x2.replace_lane 1!)
        if sub >= 15 && sub <= 20 {
            if sub == 18 && ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xFD1E && m.insns[ip + 2].a == 1 {
                let p1 = m.insns[ip + 1];
                if (p1.opcode == 0x20 && vs_is_scalar_local(offsets, p1.a)) || p1.opcode == 0x42 {
                    // Deferred i64x2 scalar-pair fusion for slice creation (`local.tee + extract_lane` or `local.set`)!
                    if ip + 3 < ins_end {
                        let p3 = m.insns[ip + 3];
                        let is_tee_ext = p3.opcode == 0x22 && vs_is_v128_local(offsets, p3.a) && !vs.local_forward[p3.a]
                            && ip + 4 < ins_end && m.insns[ip + 4].opcode == 0xFD1D;
                        let is_set_pair = p3.opcode == 0x21 && vs_is_v128_local(offsets, p3.a) && !vs.local_forward[p3.a]
                            && ip + 4 < ins_end && m.insns[ip + 4].opcode >= 0x20 && (m.insns[ip + 4].opcode >> 8) != 0xFD;
                        if is_tee_ext || is_set_pair {
                            return true, vs_emit_vpair_splat_def(a, vs, m, ip, offsets, p3.a, is_tee_ext);
                        }
                    }
                    let src0 = vs_pop_raw(a, vs, offsets);
                    let dst_x = vs_alloc_xmm(a, vs, offsets);
                    if src0.kind == VK_IMM && src0.imm == 0 {
                        x64_sse_op(a, 0x66, 0xEF, dst_x, dst_x);
                    } else {
                        let sr0, own0 = vs_vval_to_readonly(a, vs, offsets, src0, true);
                        x64_movq_xmm_gpr(a, dst_x, sr0);
                        if own0 { vs_free_reg(vs, sr0); }
                    }
                    let tmp_x = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst_x));
                    if p1.opcode == 0x42 && p1.u64_val == 0 {
                        x64_sse_op(a, 0x66, 0xEF, tmp_x, tmp_x);
                    } else {
                        let src1 = if p1.opcode == 0x42 {
                            VVal { kind: VK_IMM, is64: true, imm: p1.u64_val, .. }
                        } else {
                            vs_scalar_local_vval(vs, p1.a)
                        };
                        let sr1, own1 = vs_vval_to_readonly(a, vs, offsets, src1, true);
                        x64_movq_xmm_gpr(a, tmp_x, sr1);
                        if own1 { vs_free_reg(vs, sr1); }
                    }
                    x64_sse_op(a, 0x66, 0x6C, dst_x, tmp_x); // punpcklqdq dst_x, tmp_x
                    vs_free_xmm(vs, tmp_x);
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
                    return true, ip + 3;
                }
            }
            let widths: i32[6] = [1, 2, 4, 8, 4, 8];
            let w = widths[sub - 15];
            let src = vs_pop_raw(a, vs, offsets);
            if sub == 19 && src.kind != VK_IMM {
                vs_simd_splat_f32(a, vs, offsets, src);
                return true, ip + 1;
            }
            let dst_x = vs_alloc_xmm(a, vs, offsets);
            var is_zero = false;
            if src.kind == VK_IMM {
                var lane: u64 = src.imm;
                if w == 1 { lane = (lane & 0xFF) * 0x0101010101010101; }
                else if w == 2 { lane = (lane & 0xFFFF) * 0x0001000100010001; }
                else if w == 4 { lane = (lane & 0xFFFFFFFF) | ((lane & 0xFFFFFFFF) << 32); }
                if lane == 0 {
                    x64_sse_op(a, 0x66, 0xEF, dst_x, dst_x);
                    is_zero = true;
                } else {
                    let ro = vs_add_v128_rodata(a, lane, lane);
                    x64_movdqu_rip(a, dst_x, ro);
                }
            } else {
                let sr, sown = vs_vval_to_readonly(a, vs, offsets, src, w == 8);
                if w == 8 { x64_movq_xmm_gpr(a, dst_x, sr); }
                else { x64_movd_xmm_gpr(a, dst_x, sr); }
                if sown { vs_free_reg(vs, sr); }
                if w == 1 { x64_sse_op(a, 0x66, 0x60, dst_x, dst_x); }
                if w <= 2 { x64_sse_op(a, 0x66, 0x61, dst_x, dst_x); }
                if w <= 4 { x64_pshufd(a, dst_x, dst_x, 0); }
                else { x64_sse_op(a, 0x66, 0x6C, dst_x, dst_x); }
            }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, is64: is_zero, .. });
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4/f32x4.replace_lane (23, 26, 28, 32) directly in XMM via pinsrb / pinsrw / pinsrd
        if sub == 23 || sub == 26 || sub == 28 || sub == 32 {
            let val = vs_pop_raw(a, vs, offsets);
            let vec = vs_pop_vec_raw(a, vs, offsets);
            let dst_x = vs_vec_to_writable(a, vs, offsets, vec);
            if vs_simd_try_replace_lane32(a, vs, offsets, sub, dst_x, val, ins.a as! u8) {
                return true, ip + 1;
            }
            let vr, vown = vs_vval_to_readonly(a, vs, offsets, val, false);
            if sub == 23 { x64_sse3a_op_imm(a, 0x20, dst_x, vr, ins.a as! u8); }
            else if sub == 26 { x64_pinsrw(a, dst_x, vr, ins.a as! u8); }
            else { x64_sse3a_op_imm(a, 0x22, dst_x, vr, ins.a as! u8); }
            if vown { vs_free_reg(vs, vr); }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
            return true, ip + 1;
        }

        // i64x2.replace_lane (30) / f64x2.replace_lane (34) directly in XMM (zero [RSP] store-forwarding stalls!)
        if sub == 30 || sub == 34 {
            let lane = ins.a as i32;
            let val = vs_pop_raw(a, vs, offsets);
            let vec = vs_pop_vec_raw(a, vs, offsets);
            let dst_x = vs_vec_to_writable(a, vs, offsets, vec);
            let tmp_x = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst_x));
            if val.kind == VK_IMM && val.imm == 0 {
                x64_sse_op(a, 0x66, 0xEF, tmp_x, tmp_x);
            } else {
                let vr, vown = vs_vval_to_readonly(a, vs, offsets, val, true);
                x64_movq_xmm_gpr(a, tmp_x, vr);
                if vown { vs_free_reg(vs, vr); }
            }
            if lane == 1 {
                x64_sse_op(a, 0x66, 0x6C, dst_x, tmp_x); // punpcklqdq dst_x, tmp_x
            } else {
                x64_sse_op(a, 0xF2, 0x10, dst_x, tmp_x); // movsd dst_x, tmp_x
            }
            vs_free_xmm(vs, tmp_x);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
            return true, ip + 1;
        }

        // extract_lane (i8x16/i16x8/i32x4/i64x2/f32x4/f64x2)
        if sub == 31 || sub == 33 {
            // Keep f32x4.extract_lane / f64x2.extract_lane natively in XMM (VK_F32 / VK_F64)!
            let is64 = sub == 33;
            let lane = ins.a as u8;
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let dst_x = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            if is64 {
                if lane == 0 {
                    if dst_x != sx { x64_sse_op(a, 0x00, 0x28, dst_x, sx); }
                } else {
                    x64_pshufd(a, dst_x, sx, 0xEE);
                }
            } else {
                if lane == 0 {
                    if dst_x != sx { x64_sse_op(a, 0x00, 0x28, dst_x, sx); }
                } else {
                    x64_pshufd(a, dst_x, sx, lane);
                }
            }
            vs.stack.push(VVal { kind: if is64 { VK_F64 } else { VK_F32 }, reg: dst_x, is64: is64, .. });
            return true, ip + 1;
        }
        if sub == 21 || sub == 22 || sub == 24 || sub == 25 || sub == 27 || sub == 29 {
            let size: i32 = if sub <= 22 { 1 } else if sub <= 25 { 2 } else if sub == 27 || sub == 31 { 4 } else { 8 };
            let signed = sub == 21 || sub == 24;
            let lane = ins.a as i32;
            let byte_off = lane * size;
            if vs.stack.len == 0 {
                let dst = vs_alloc_reg(a, vs, offsets);
                if size == 8 { x64_mov_rm(a, true, dst, RSP, byte_off); }
                else if size == 4 { x64_mov_rm(a, false, dst, RSP, byte_off); }
                else if size == 2 {
                    if signed { x64_load_disp16_sx(a, false, dst, RSP, byte_off); }
                    else { x64_load_disp16_zx(a, dst, RSP, byte_off); }
                } else {
                    if signed { x64_load_disp8_sx(a, false, dst, RSP, byte_off); }
                    else { x64_load_disp8_zx(a, dst, RSP, byte_off); }
                }
                x64_add_ri(a, true, RSP, 16);
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                return true, ip + 1;
            }
            let v = vs.stack.pop();
            if v.kind == VK_VLOCAL && vs.vlocal_reg[v.local_idx] < 0 {
                let cx = vs_vcache_find(vs, v.local_idx);
                if cx >= 0 && (size == 8 || size == 4) {
                    let dst = vs_alloc_reg(a, vs, offsets);
                    if size == 8 {
                        if byte_off == 0 { x64_movq_gpr_xmm(a, dst, cx as! u8); }
                        else { x64_pextrq(a, dst, cx as! u8, lane as! u8); }
                    } else {
                        if byte_off == 0 { x64_movd_gpr_xmm(a, dst, cx as! u8); }
                        else { x64_pextrd(a, dst, cx as! u8, lane as! u8); }
                    }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
                if cx < 0 {
                    let disp = vs_ldisp(vs, offsets, v.local_idx) + byte_off;
                    let dst = vs_alloc_reg(a, vs, offsets);
                    if size == 8 { x64_mov_rm(a, true, dst, RBP, disp); }
                    else if size == 4 { x64_mov_rm(a, false, dst, RBP, disp); }
                    else if size == 2 {
                        if signed { x64_load_disp16_sx(a, false, dst, RBP, disp); }
                        else { x64_load_disp16_zx(a, dst, RBP, disp); }
                    } else {
                        if signed { x64_load_disp8_sx(a, false, dst, RBP, disp); }
                        else { x64_load_disp8_zx(a, dst, RBP, disp); }
                    }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
            }
            let dst = vs_alloc_reg(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            if size == 8 {
                if byte_off == 0 { x64_movq_gpr_xmm(a, dst, sx); }
                else { x64_pextrq(a, dst, sx, lane as! u8); }
            } else if size == 4 {
                if byte_off == 0 { x64_movd_gpr_xmm(a, dst, sx); }
                else { x64_pextrd(a, dst, sx, lane as! u8); }
            } else if size == 2 {
                x64_pextrw(a, dst, sx, lane as! u8);
                if signed { x64_movsx_r16(a, false, dst, dst); }
            } else {
                x64_pextrb(a, dst, sx, lane as! u8);
                if signed { x64_movsx_r8(a, false, dst, dst); }
            }
            if sown { vs_free_xmm(vs, sx); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // All vector comparisons: i8x16/i16x8/i32x4 (35..64), f32x4/f64x2 (65..76), i64x2 (214..219)
        if (sub >= 35 && sub <= 76) || (sub >= 214 && sub <= 219) {
            vs_emit_vec_cmp(a, vs, offsets, sub);
            return true, ip + 1;
        }

        // v128.not (77)
        if sub == 77 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let dst = vs_vec_to_writable(a, vs, offsets, v);
            vs_invert_xmm(a, vs, offsets, dst);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // v128.andnot (79): a & ~b == pandn b, a
        if sub == 79 {
            let rhs = vs_pop_vec_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
            let lm = if lhs.kind == VK_XMM { vs_reg_bit(lhs.reg) } else { 0 };
            let dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
            vs_emit_sse_bin_vval(a, vs, offsets, 0xDF, dst, lhs);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // v128.bitselect (82)
        if sub == 82 {
            vs_emit_bitselect(a, vs, offsets);
            return true, ip + 1;
        }

        // v128.any_true (83) via SSE4.1 ptest + fused br_if / if
        if sub == 83 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            if ip + 1 < ins_end {
                let next = m.insns[ip + 1];
                if next.opcode == 0x0D {
                    vs_seal_block_dom(vs, blocks);
                    let target = blocks[blocks.len - 1 - (next.a as i64)];
                    vs_flush(a, vs, offsets);
                    x64_sse38_op(a, 0x17, sx, sx); // ptest sx, sx
                    if sown { vs_free_xmm(vs, sx); }
                    x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    return true, ip + 2;
                }
                if next.opcode == 0x04 && !vs_block_saves_height(vs, ip + 1) {
                    vs_seal_block_dom(vs, blocks);
                    let el = x64_new_label(a);
                    let els = x64_new_label(a);
                    vs_flush(a, vs, offsets);
                    vs_enter_block(vs, false);
                    x64_sse38_op(a, 0x17, sx, sx); // ptest sx, sx
                    if sown { vs_free_xmm(vs, sx); }
                    x64_jcc(a, CC_E, els);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, save_height: false });
                    return true, ip + 2;
                }
            }
            let dst = vs_alloc_reg(a, vs, offsets);
            x64_sse38_op(a, 0x17, sx, sx); // ptest sx, sx
            if sown { vs_free_xmm(vs, sx); }
            x64_setcc(a, CC_NE, dst);
            x64_movzx_r8(a, dst, dst);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // f32x4.demote_f64x2_zero (94) / f64x2.promote_low_f32x4 (95)
        if sub == 94 || sub == 95 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_sse_op(a, if sub == 94 { 0x66 } else { 0 }, 0x5A, dst, sx);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4.abs (96, 128, 160) via SSSE3 pabsb/w/d
        if sub == 96 || sub == 128 || sub == 160 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            let abs_op: u8 = if sub == 96 { 0x1C } else if sub == 128 { 0x1D } else { 0x1E };
            x64_sse38_op(a, abs_op, dst, sx);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4/i64x2.neg (97, 129, 161, 193)
        if sub == 97 || sub == 129 || sub == 161 || sub == 193 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let dst = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx));
            let sub_op: u8 = if sub == 97 { 0xF8 } else if sub == 129 { 0xF9 } else if sub == 161 { 0xFA } else { 0xFB };
            x64_sse_op(a, 0x66, 0xEF, dst, dst);
            x64_sse_op(a, 0x66, sub_op, dst, sx);
            if sown { vs_free_xmm(vs, sx); }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // Integer vector shifts: i8x16 const (107..109), i16x8 (139..141), i32x4 (171..173), i64x2 shl/shr_u (203, 205)
        if ((sub >= 107 && sub <= 109) && vs.stack.len > 0 && vs.stack[vs.stack.len - 1].kind == VK_IMM)
            || (sub >= 139 && sub <= 141) || (sub >= 171 && sub <= 173) || sub == 203 || sub == 205 {
            vs_emit_vec_shift(a, vs, offsets, sub);
            return true, ip + 1;
        }

        // SSE4.1 extend_low / extend_high (135..138, 167..170, 199..202)
        if (sub >= 135 && sub <= 138) || (sub >= 167 && sub <= 170) || (sub >= 199 && sub <= 202) {
            let group = (sub - 96) / 32; // 1=i16x8, 2=i32x4, 3=i64x2
            let lane_op = sub % 32;      // 7=low_s, 8=high_s, 9=low_u, 10=high_u
            let high = (lane_op & 1) == 0;
            let signed = lane_op < 9;
            let pmov_op: u8 = (if signed { 0x20 } else { 0x30 })
                + (if group == 1 { 0 } else if group == 2 { 3 } else { 5 });
            let v = vs_pop_vec_raw(a, vs, offsets);
            if !high {
                let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
                let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
                x64_sse38_op(a, pmov_op, dst, sx);
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            } else {
                let dst = vs_vec_to_writable(a, vs, offsets, v);
                x64_sse_shift_imm(a, 0x73, 3, dst, 8); // psrldq dst, 8
                x64_sse38_op(a, pmov_op, dst, dst);
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            }
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4/i64x2.bitmask (100, 132, 164, 196) + fused br_if / if
        if sub == 100 || sub == 132 || sub == 164 || sub == 196 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let dst = vs_alloc_reg(a, vs, offsets);
            if sub == 100 {
                let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
                x64_pmovmskb(a, dst, sx);
                if sown { vs_free_xmm(vs, sx); }
            } else if sub == 132 {
                let wx = vs_vec_to_writable(a, vs, offsets, v);
                x64_sse_op(a, 0x66, 0x63, wx, wx);
                x64_pmovmskb(a, dst, wx);
                x64_alu_ri(a, false, 4, dst, 0xFF);
                vs_free_xmm(vs, wx);
            } else if sub == 164 {
                let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
                x64_movmskps(a, dst, sx);
                if sown { vs_free_xmm(vs, sx); }
            } else {
                let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
                x64_movmskpd(a, dst, sx);
                if sown { vs_free_xmm(vs, sx); }
            }
            if ip + 1 < ins_end {
                let next = m.insns[ip + 1];
                if next.opcode == 0x0D {
                    vs_seal_block_dom(vs, blocks);
                    let target = blocks[blocks.len - 1 - (next.a as i64)];
                    vs_flush(a, vs, offsets);
                    x64_test_rr(a, false, dst, dst);
                    vs_free_reg(vs, dst);
                    x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    return true, ip + 2;
                }
                if next.opcode == 0x04 && !vs_block_saves_height(vs, ip + 1) {
                    vs_seal_block_dom(vs, blocks);
                    let el = x64_new_label(a);
                    let els = x64_new_label(a);
                    vs_flush(a, vs, offsets);
                    vs_enter_block(vs, false);
                    x64_test_rr(a, false, dst, dst);
                    vs_free_reg(vs, dst);
                    x64_jcc(a, CC_E, els);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, save_height: false });
                    return true, ip + 2;
                }
            }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // i8x16.popcnt (98) in XMM via SSSE3 pshufb nibble lookup
        if sub == 98 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let lo = vs_vec_to_writable(a, vs, offsets, v);
            let hi = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(lo));
            let tbl = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(lo) | vs_reg_bit(hi));
            let ro_mask = vs_add_v128_rodata(a, 0x0F0F0F0F0F0F0F0F, 0x0F0F0F0F0F0F0F0F);
            let ro_pop = vs_add_v128_rodata(a, 0x0302020102010100, 0x0403030203020201);
            x64_sse_op(a, 0x66, 0x6F, hi, lo);
            x64_sse_shift_imm(a, 0x71, 2, hi, 4); // psrlw hi, 4
            x64_sse_rip(a, 0xDB, lo, ro_mask);    // pand lo, 0x0F..
            x64_sse_rip(a, 0xDB, hi, ro_mask);    // pand hi, 0x0F..
            x64_movdqu_rip(a, tbl, ro_pop);
            x64_sse38_op(a, 0x00, tbl, lo);       // pshufb tbl, lo
            x64_movdqu_rip(a, lo, ro_pop);
            x64_sse38_op(a, 0x00, lo, hi);        // pshufb lo, hi
            x64_sse_op(a, 0x66, 0xFC, lo, tbl);   // paddb lo, tbl
            vs_free_xmm(vs, tbl);
            vs_free_xmm(vs, hi);
            vs.stack.push(VVal { kind: VK_XMM, reg: lo, .. });
            return true, ip + 1;
        }

        // i32x4.trunc_sat_f32x4_s/u
        if sub == 248 || sub == 249 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let dst = vs_vec_to_writable(a, vs, offsets, v);
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
            if vs_simd_try_trunc_sat_capped(a, vs, m, ip, ins_end, dst, tmp) {
                return true, ip + 3;
            }
            let limit = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst) | vs_reg_bit(tmp));
            x64_vec_trunc_sat_f32(a, sub == 249, dst, tmp, limit);
            vs_free_xmm(vs, limit);
            vs_free_xmm(vs, tmp);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // f32x4/f64x2 ceil/floor/trunc/nearest (103..106, 116, 117, 122, 148) via SSE4.1 roundps/roundpd
        if (sub >= 103 && sub <= 106) || sub == 116 || sub == 117 || sub == 122 || sub == 148 {
            let wide = sub >= 116;
            let mode = if !wide { sub - 103 } else if sub == 122 { 2 } else if sub == 148 { 3 } else { sub - 116 };
            let r_imm: u8[4] = [0x0A, 0x09, 0x0B, 0x08];
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            x64_sse3a_op_imm(a, if wide { 0x09 } else { 0x08 }, dst, sx, r_imm[mode]);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // i64x2.abs (192) in XMM
        if sub == 192 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let dst = vs_vec_to_writable(a, vs, offsets, v);
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
            x64_pshufd(a, tmp, dst, 0xF5);
            x64_sse_shift_imm(a, 0x72, 4, tmp, 31); // psrad tmp, 31
            x64_sse_op(a, 0x66, 0xEF, dst, tmp);    // pxor dst, tmp
            x64_sse_op(a, 0x66, 0xFB, dst, tmp);    // psubq dst, tmp
            vs_free_xmm(vs, tmp);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // i64x2.all_true (195) via SSE4.1 pcmpeqq + movmskpd
        if sub == 195 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx));
            let dst = vs_alloc_reg(a, vs, offsets);
            x64_sse_op(a, 0x66, 0xEF, tmp, tmp);
            x64_sse38_op(a, 0x29, tmp, sx); // pcmpeqq
            x64_movmskpd(a, dst, tmp);
            vs_free_xmm(vs, tmp);
            if sown { vs_free_xmm(vs, sx); }
            x64_test_rr(a, false, dst, dst);
            x64_setcc(a, CC_E, dst);
            x64_movzx_r8(a, dst, dst);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // i64x2.mul (213) in XMM via SSE2 pmuludq
        if sub == 213 {
            let rhs = vs_pop_vec_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
            let ax, aown = vs_vec_to_readonly(a, vs, offsets, lhs, rm);
            let am = vs_reg_bit(ax);
            let bx, bown = vs_vec_to_readonly(a, vs, offsets, rhs, am);
            let abm = am | vs_reg_bit(bx);
            let t1 = vs_alloc_xmm(a, vs, offsets, abm);
            let t2 = vs_alloc_xmm(a, vs, offsets, abm | vs_reg_bit(t1));
            x64_sse_op(a, 0x66, 0x6F, t1, ax);
            x64_sse_shift_imm(a, 0x73, 2, t1, 32); // psrlq t1, 32 (a_hi)
            x64_sse_op(a, 0x66, 0xF4, t1, bx);     // pmuludq t1, b (a_hi * b_lo)
            x64_sse_op(a, 0x66, 0x6F, t2, bx);
            x64_sse_shift_imm(a, 0x73, 2, t2, 32); // psrlq t2, 32 (b_hi)
            x64_sse_op(a, 0x66, 0xF4, t2, ax);     // pmuludq t2, a (b_hi * a_lo)
            x64_sse_op(a, 0x66, 0xD4, t1, t2);     // paddq t1, t2
            x64_sse_shift_imm(a, 0x73, 6, t1, 32); // psllq t1, 32
            let dst = if aown { ax } else if bown { bx } else { t2 };
            if dst == ax {
                x64_sse_op(a, 0x66, 0xF4, dst, bx);
                if bown { vs_free_xmm(vs, bx); }
                vs_free_xmm(vs, t2);
            } else if dst == bx {
                x64_sse_op(a, 0x66, 0xF4, dst, ax);
                vs_free_xmm(vs, t2);
            } else {
                x64_sse_op(a, 0x66, 0x6F, dst, ax);
                x64_sse_op(a, 0x66, 0xF4, dst, bx);
            }
            x64_sse_op(a, 0x66, 0xD4, dst, t1);
            vs_free_xmm(vs, t1);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // f32x4.convert_i32x4_s (250), f64x2.convert_low_i32x4_s (254), f64x2.convert_low_i32x4_u (255)
        if sub == 250 || sub == 254 || sub == 255 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            if sub == 255 {
                let dst = vs_vec_to_writable(a, vs, offsets, v);
                let ro_tag = vs_add_v128_rodata(a, 0x4330000043300000, 0x4330000043300000);
                let ro_bias = vs_add_v128_rodata(a, 0x4330000000000000, 0x4330000000000000);
                x64_sse_rip(a, 0x62, dst, ro_tag);  // punpckldq dst, [0x43300000...]
                x64_sse_rip(a, 0x5C, dst, ro_bias); // subpd dst, [2^52, 2^52]
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return true, ip + 1;
            }
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
            if sub == 250 { x64_sse_op(a, 0x00, 0x5B, dst, sx); } // cvtdq2ps
            else { x64_sse_op(a, 0xF3, 0xE6, dst, sx); }          // cvtdq2pd
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4.all_true (99, 131, 163)
        if sub == 99 || sub == 131 || sub == 163 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx));
            let dst = vs_alloc_reg(a, vs, offsets);
            let cmp_op: u8 = if sub == 99 { 0x74 } else if sub == 131 { 0x75 } else { 0x76 };
            x64_sse_op(a, 0x66, 0xEF, tmp, tmp);
            x64_sse_op(a, 0x66, cmp_op, tmp, sx);
            x64_pmovmskb(a, dst, tmp);
            vs_free_xmm(vs, tmp);
            if sown { vs_free_xmm(vs, sx); }
            x64_test_rr(a, false, dst, dst);
            x64_setcc(a, CC_E, dst);
            x64_movzx_r8(a, dst, dst);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // extadd_pairwise (124..127)
        if sub >= 124 && sub <= 127 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let dst = vs_vec_to_writable(a, vs, offsets, v);
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
            let is_byte = sub < 126;
            let signed = (sub & 1) == 0;
            let sh_op: u8 = if is_byte { 0x71 } else { 0x72 };
            let sh_amt: u8 = if is_byte { 8 } else { 16 };
            let r_ext: u8 = if signed { 4 } else { 2 };
            x64_sse_op(a, 0x66, 0x6F, tmp, dst);
            x64_sse_shift_imm(a, sh_op, r_ext, tmp, sh_amt);
            x64_sse_shift_imm(a, sh_op, 6, dst, sh_amt);
            x64_sse_shift_imm(a, sh_op, r_ext, dst, sh_amt);
            x64_sse_op(a, 0x66, if is_byte { 0xFD } else { 0xFE }, dst, tmp);
            vs_free_xmm(vs, tmp);
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // f32x4 / f64x2 arithmetic (abs, neg, sqrt, add, sub, mul, div, pmin, pmax)
        if sub >= 224 && sub <= 247 && sub != 226 && sub != 238 {
            let fop = (sub - 224) % 12;
            if fop != 8 && fop != 9 {
                let wide = sub >= 236;
                let prefix: u8 = if wide { 0x66 } else { 0 };
                if fop <= 1 {
                    let v = vs_pop_vec_raw(a, vs, offsets);
                    let dst = vs_vec_to_writable(a, vs, offsets, v);
                    let sign: u64 = if wide { 0x8000000000000000 } else { 0x8000000080000000 };
                    let pat = if fop == 0 { ~sign } else { sign };
                    x64_sse_rip(a, if fop == 0 { 0xDB } else { 0xEF }, dst, x64_add_v128_rodata(a, pat, pat));
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                    return true, ip + 1;
                }
                if fop == 3 {
                    let v = vs_pop_vec_raw(a, vs, offsets);
                    let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
                    let dst = if sown { sx } else { vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx)) };
                    x64_sse_op(a, prefix, 0x51, dst, sx);
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                    return true, ip + 1;
                }
                let rhs = vs_pop_vec_raw(a, vs, offsets);
                let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
                let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
                let lm = if lhs.kind == VK_XMM { vs_reg_bit(lhs.reg) } else { 0 };
                let codes: u8[4] = [0x58, 0x5C, 0x59, 0x5E];
                let comm = fop == 4 || fop == 6;
                // In-place pinned v128 local update: local.get X; rhs; fadd/fsub/fmul/fdiv; local.set X
                if !vex && fop >= 4 && fop <= 7 && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x21 {
                    let dlid = m.insns[ip + 1].a;
                    if vs_is_v128_local(offsets, dlid) && vs.vlocal_reg[dlid] >= 0
                        && !vs_vlocal_below(vs, dlid, vs.stack.len) {
                        vs_vpair_kill_if(vs, dlid);
                        let dx = vs.vlocal_reg[dlid] as! u8;
                        if lhs.kind == VK_VLOCAL && lhs.local_idx == dlid {
                            let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dx));
                            x64_sse_op(a, prefix, codes[fop - 4], dx, rx);
                            if rown { vs_free_xmm(vs, rx); }
                            return true, ip + 2;
                        }
                        if comm && rhs.kind == VK_VLOCAL && rhs.local_idx == dlid {
                            let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dx));
                            x64_sse_op(a, prefix, codes[fop - 4], dx, lx);
                            if lown { vs_free_xmm(vs, lx); }
                            return true, ip + 2;
                        }
                    }
                }
                var dst: u8 = 0;
                if vex {
                    // minps and maxps keep the second operand on equal or unordered, so swap.
                    let op_code: u8 = if fop == 10 { 0x5D } else if fop == 11 { 0x5F } else { codes[fop - 4] };
                    let pp: u8 = if wide { 1 } else { 0 };
                    dst = if fop >= 10 { vs_emit_vec_op(a, vs, offsets, 1, pp, op_code, rhs, lhs) }
                        else { vs_emit_vec_op(a, vs, offsets, 1, pp, op_code, lhs, rhs) };
                } else if fop >= 10 {
                    // SSE minps/maxps keep the second operand on equal/unordered; pass (rhs, lhs).
                    dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
                    let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
                    x64_sse_op(a, prefix, if fop == 10 { 0x5D } else { 0x5F }, dst, lx);
                    if lown { vs_free_xmm(vs, lx); }
                } else if comm && rhs.kind == VK_XMM && lhs.kind != VK_XMM {
                    dst = rhs.reg;
                    let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
                    x64_sse_op(a, prefix, codes[fop - 4], dst, lx);
                    if lown { vs_free_xmm(vs, lx); }
                } else {
                    dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                    let rx, rown = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
                    x64_sse_op(a, prefix, codes[fop - 4], dst, rx);
                    if rown { vs_free_xmm(vs, rx); }
                }
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return true, ip + 1;
            }
        }

        // General SSE2 & SSE4.1 binary vector ops (pand, por, pxor, padd*, psub*, pmull*, pmin*, pmax*, pmaddwd, pack*)
        let bin_op = x64_vec_binary(sub);
        let op38 = if bin_op == 0 { x64_vec_sse38_binary(sub) } else { 0 };
        if bin_op != 0 || op38 != 0 {
            let is38 = bin_op == 0;
            let op_code = if is38 { op38 } else { bin_op };
            let is_comm = sub == 78 || sub == 80 || sub == 81 || sub == 110 || sub == 111 || sub == 112
                || (sub >= 118 && sub <= 121) || sub == 123 || sub == 142 || sub == 143 || sub == 144
                || sub == 149 || (sub >= 150 && sub <= 153) || sub == 155 || sub == 174
                || (sub >= 181 && sub <= 186) || sub == 206;
            let rhs = vs_pop_vec_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
            if vex {
                let dst = vs_emit_vec_op(a, vs, offsets, if is38 { 2 } else { 1 }, 1, op_code, lhs, rhs);
                vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
                return true, ip + 1;
            }
            // In-place pinned v128 local update: local.get X; rhs; op; local.set X
            if lhs.kind == VK_VLOCAL && vs.vlocal_reg[lhs.local_idx] >= 0 && ip + 1 < ins_end
                && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == lhs.local_idx
                && !vs_vlocal_below(vs, lhs.local_idx, vs.stack.len) {
                let dx = vs.vlocal_reg[lhs.local_idx] as! u8;
                vs_emit_sse_bin_vval(a, vs, offsets, op_code, dx, rhs, is38);
                return true, ip + 2;
            }
            if is_comm && rhs.kind == VK_VLOCAL && vs.vlocal_reg[rhs.local_idx] >= 0 && ip + 1 < ins_end
                && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == rhs.local_idx
                && !vs_vlocal_below(vs, rhs.local_idx, vs.stack.len) {
                let dx = vs.vlocal_reg[rhs.local_idx] as! u8;
                vs_emit_sse_bin_vval(a, vs, offsets, op_code, dx, lhs, is38);
                return true, ip + 2;
            }
            // Direct pinned destination fusion: A op B; local.set C (C pinned)
            if ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x21 {
                let dst_lid = m.insns[ip + 1].a;
                if vs_is_v128_local(offsets, dst_lid) && vs.vlocal_reg[dst_lid] >= 0
                    && !vs_vlocal_below(vs, dst_lid, vs.stack.len) {
                    vs_vpair_kill_if(vs, dst_lid);
                    let dx = vs.vlocal_reg[dst_lid] as! u8;
                    if lhs.kind == VK_VLOCAL && !vs_vec_aliases_xmm(vs, rhs, dx) {
                        let sx = vs.vlocal_reg[lhs.local_idx];
                        if sx >= 0 {
                            if (sx as! u8) != dx { x64_sse_op(a, 0x66, 0x6F, dx, sx as! u8); }
                        } else {
                            let cx = vs_vcache_find(vs, lhs.local_idx);
                            if cx >= 0 { x64_sse_op(a, 0x66, 0x6F, dx, cx as! u8); }
                            else { x64_movdqu_rm(a, dx, RBP, vs_ldisp(vs, offsets, lhs.local_idx)); }
                        }
                        vs_emit_sse_bin_vval(a, vs, offsets, op_code, dx, rhs, is38);
                        return true, ip + 2;
                    }
                }
            }
            var dst: u8 = 0;
            if is_comm && rhs.kind == VK_XMM && lhs.kind != VK_XMM {
                dst = rhs.reg;
                vs_emit_sse_bin_vval(a, vs, offsets, op_code, dst, lhs, is38);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, op_code, dst, rhs, is38);
            }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }
    }

    return false, ip;
}

fn vs_step_simd(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
) -> bool, i64 {
    a.vex = a.isa >= 3;
    let done, next = vs_step_simd_op(a, vs, m, ip, blocks, ctx);
    a.vex = false;
    return done, next;
}

fn vs_step_local(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
) -> bool, i64 {
    let insns = m.insns[..];
    let op = insns[ip].opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    // scalar local.get / local.set / local.tee
    if op >= 0x20 && op <= 0x22 && vs_is_scalar_local(offsets, insns[ip].a) {
        let idx = insns[ip].a;
        let il = vs_insn_live(vs, ip);
        // A tee consumed only by this comparison needs no home or reload.
        if op == 0x22 && ip+4 < ins_end && vs.stack.len >= 2 &&
            insns[ip+1].opcode == 0x20 && insns[ip+2].opcode == 0x20 && insns[ip+4].opcode == 0x1B {
            let first = vs.stack[vs.stack.len-2];
            let x = insns[ip+1].a;
            let y = insns[ip+2].a;
            let cmp_op = insns[ip+3].opcode;
            let code = vs_strict_op(cmp_op, first.local_idx, idx, x, y);
            let use_ip = if x == idx { ip+1 } else { ip+2 };
            if code != 0 && first.kind == VK_LOCAL && first.local_idx != idx &&
                (vs_insn_live(vs, use_ip) & IL_LAST_USE) != 0 {
                let rhs = vs.stack.pop();
                let lhs = vs.stack.pop();
                vs_float_binary(a, vs, offsets, cmp_op >= 0x63, code, lhs, rhs);
                return true, ip+5;
            }
        }
        if op == 0x22 && vs_try_f32_nan_select(a, vs, offsets, m, ip, ins_end, idx) {
            return true, ip + 6;
        }
        if op == 0x20 {
            if (il & IL_BLOCK_RES) != 0 {
                return true, ip + 1;
            }
            if (il & IL_NOOP_GLOBAL) != 0 && ip + 1 < ins_end && insns[ip + 1].opcode == 0x24 {
                return true, ip + 2;
            }
            if (idx as i64) < vs.local_is_const.len && vs.local_is_const[idx] {
                vs.stack.push(VVal { kind: VK_IMM, is64: vs.local_const_64[idx], imm: vs.local_const_val[idx], .. });
                return true, ip + 1;
            }
            if vs.gp_const_dirty && vs.local_reg[idx] < 0 {
                let cs_idx = vs_gpconst_find(vs, idx);
                if cs_idx >= 0 {
                    vs.stack.push(VVal { kind: VK_IMM, is64: vs.gp_const_64[cs_idx], imm: vs.gp_const_val[cs_idx], .. });
                    return true, ip + 1;
                }
            }
            if (il & IL_LAST_USE) != 0 && vs.local_reg[idx] < 0
                && (idx as i64) < vs.bound_val.len && vs.bound_val[idx] == 0
                && vs.single_def_ip[idx] < 0 && !vs_local_below(vs, idx, vs.stack.len) {
                let cr = vs_gpcache_find(vs, idx, 0);
                if cr >= 0 {
                    let ur = cr as! u8;
                    if vs.gp_dirty[ur] && (vs.live_mask & vs_reg_bit(ur)) == 0 {
                        let uz = vs.gp_zext32[ur];
                        vs.gp_cache[ur] = -1;
                        vs.gp_dirty[ur] = false;
                        vs.gp_zext32[ur] = false;
                        vs.live_mask |= vs_reg_bit(ur);
                        vs.stack.push(VVal { kind: VK_REG, reg: ur, zext32: uz, .. });
                        return true, ip + 1;
                    }
                }
            }
            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
            return true, ip + 1;
        }
        if op == 0x21 {
            if vs.local_forward[idx] {
                if ip + 1 < ins_end && insns[ip + 1].opcode == 0x20 && insns[ip + 1].a == idx {
                    return true, ip + 2;
                }
                if ip + 2 < ins_end && insns[ip + 2].opcode == 0x20 && insns[ip + 2].a == idx {
                    let ins1 = insns[ip + 1];
                    let op1 = ins1.opcode;
                    let val = vs_pop_raw(a, vs, offsets);
                    if op1 == 0x20 {
                        if vs_is_v128_local(offsets, ins1.a) {
                            vs_vpair_materialize_if(a, vs, offsets, ins1.a);
                            vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: ins1.a, .. });
                        } else {
                            vs.stack.push(vs_scalar_local_vval(vs, ins1.a));
                        }
                    } else if op1 == 0x41 || op1 == 0x43 {
                        vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: ins1.a as u64, .. });
                    } else {
                        vs.stack.push(VVal { kind: VK_IMM, is64: true, imm: ins1.u64_val, .. });
                    }
                    vs.stack.push(val);
                    return true, ip + 3;
                }
            }
            if (il & IL_BLOCK_RES) != 0 {
                return true, ip + 1;
            }
            if (il & IL_DEAD_DEF) != 0 {
                let v = vs_pop_raw(a, vs, offsets);
                if v.kind == VK_REG { vs_free_reg(vs, v.reg); }
                else if v.kind == VK_F32 || v.kind == VK_F64 { vs_free_xmm(vs, v.reg); }
                return true, ip + 1;
            }
            let nop1: u16 = if ip + 1 < ins_end { insns[ip + 1].opcode } else { 0 };
            if nop1 == 0x20 {
                // Forward `local.set X; local.get X` whenever the immediate get is the last use of X!
                if insns[ip + 1].a == idx {
                    if (vs_insn_live(vs, ip + 1) & IL_LAST_USE) != 0
                        && (vs.stack.len == 0 || !vs_local_below(vs, idx, vs.stack.len - 1)) {
                        return true, ip + 2;
                    }
                    // Forward `local.set X; local.get X; local.get X (IL_LAST_USE)`!
                    if ip + 2 < ins_end && insns[ip + 2].opcode == 0x20 && insns[ip + 2].a == idx
                        && (vs_insn_live(vs, ip + 2) & IL_LAST_USE) != 0
                        && vs.stack.len > 0 && !vs_local_below(vs, idx, vs.stack.len - 1) {
                        let tv = vs.stack[vs.stack.len - 1];
                        if tv.kind == VK_IMM || tv.kind == VK_LOCAL {
                            vs.stack.push(tv);
                            return true, ip + 3;
                        }
                        if tv.kind == VK_REG && vs_find_free_reg(vs, vs_reg_bit(tv.reg)) >= 0 {
                            let r2 = vs_alloc_reg(a, vs, offsets, vs_reg_bit(tv.reg));
                            x64_mov_rr(a, !vs.local_is_32[idx], r2, tv.reg);
                            vs.stack.push(VVal { kind: VK_REG, reg: r2, zext32: tv.zext32 || vs.local_is_32[idx], ubound: tv.ubound, .. });
                            return true, ip + 3;
                        }
                    }
                }
            } else if nop1 == 0x0C {
                // Forward `local.set X; br 0; end (noop block); local.get X (IL_LAST_USE)`!
                if ip + 3 < ins_end && blocks.len > 0 && blocks[blocks.len - 1].is_noop_block
                    && insns[ip + 1].a == 0 && insns[ip + 2].opcode == 0x0B
                    && insns[ip + 3].opcode == 0x20 && insns[ip + 3].a == idx
                    && (vs_insn_live(vs, ip + 3) & IL_LAST_USE) != 0
                    && (vs.stack.len == 0 || !vs_local_below(vs, idx, vs.stack.len - 1)) {
                    let _ = blocks.pop();
                    return true, ip + 4;
                }
            } else if nop1 == 0x0B {
                // Forward `local.set X; end (noop block); local.get X (IL_LAST_USE)`!
                if ip + 2 < ins_end && blocks.len > 0 && blocks[blocks.len - 1].is_noop_block
                    && insns[ip + 2].opcode == 0x20 && insns[ip + 2].a == idx
                    && (vs_insn_live(vs, ip + 2) & IL_LAST_USE) != 0
                    && (vs.stack.len == 0 || !vs_local_below(vs, idx, vs.stack.len - 1)) {
                    let _ = blocks.pop();
                    return true, ip + 3;
                }
            } else if nop1 == 0x02 {
                // Forward `local.set X; trivial void block; local.get X; local.get X (IL_LAST_USE)`!
                if ip + 3 < ins_end
                    && insns[ip + 2].opcode == 0x20 && insns[ip + 2].a == idx
                    && insns[ip + 3].opcode == 0x20 && insns[ip + 3].a == idx
                    && (vs_insn_live(vs, ip + 3) & IL_LAST_USE) != 0
                    && vs.stack.len > 0 && !vs_local_below(vs, idx, vs.stack.len - 1)
                    && !vs_block_saves_height(vs, ip + 1) && !a.recording_layout
                    && (vs_insn_live(vs, ip + 1) & IL_BLOCK_RES) == 0
                    && vs_is_trivial_void_block(m, ip + 1, ins_end) >= 0 {
                    let tv = vs.stack[vs.stack.len - 1];
                    if tv.kind == VK_IMM || tv.kind == VK_LOCAL {
                        blocks.push(X64Block { opcode: 0x02, start_lbl: -1, else_lbl: -1, end_lbl: -1, arity: 0, is_loop: false, save_height: false, is_noop_block: true, .. });
                        vs.stack.push(tv);
                        return true, ip + 4;
                    }
                    if tv.kind == VK_REG && vs_find_free_reg(vs, vs_reg_bit(tv.reg)) >= 0 {
                        blocks.push(X64Block { opcode: 0x02, start_lbl: -1, else_lbl: -1, end_lbl: -1, arity: 0, is_loop: false, save_height: false, is_noop_block: true, .. });
                        let r2 = vs_alloc_reg(a, vs, offsets, vs_reg_bit(tv.reg));
                        x64_mov_rr(a, !vs.local_is_32[idx], r2, tv.reg);
                        vs.stack.push(VVal { kind: VK_REG, reg: r2, zext32: tv.zext32 || vs.local_is_32[idx], ubound: tv.ubound, .. });
                        return true, ip + 4;
                    }
                }
            }
            let flr = if vs.flocal_pinned_mask != 0 && (idx as i64) < vs.flocal_reg.len { vs.flocal_reg[idx] } else { -1 };
            if flr >= 0 {
                let is64 = vs.flocal_is64[idx];
                let v = vs_pop_float_raw(a, vs, offsets, is64);
                if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
                let dx = flr as! u8;
                if v.kind == VK_LOCAL && v.local_idx == idx {
                } else if v.kind == VK_F32 || v.kind == VK_F64 {
                    if v.reg != dx { x64_sse_op(a, 0, 0x28, dx, v.reg); }
                    vs_free_xmm(vs, v.reg);
                } else if v.kind == VK_IMM {
                    let bits = if is64 { v.imm } else { v.imm & 0xFFFFFFFF };
                    if bits == 0 { x64_sse_op(a, 0x66, 0xEF, dx, dx); }
                    else if is64 { x64_movsd_rip(a, dx, x64_add_u64_rodata(a, bits)); }
                    else { x64_movss_rip(a, dx, x64_add_u32_rodata(a, bits as! u32)); }
                } else if v.kind == VK_LOCAL {
                    let sflr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
                    if sflr >= 0 {
                        x64_sse_op(a, 0, 0x28, dx, sflr as! u8);
                    } else {
                        let slr = vs.local_reg[v.local_idx];
                        if slr >= 0 {
                            if is64 { x64_movq_xmm_gpr(a, dx, slr as! u8); } else { x64_movd_xmm_gpr(a, dx, slr as! u8); }
                        } else {
                            let scr = vs_gpcache_find(vs, v.local_idx, 0);
                            if scr >= 0 {
                                if is64 { x64_movq_xmm_gpr(a, dx, scr as! u8); } else { x64_movd_xmm_gpr(a, dx, scr as! u8); }
                            } else {
                                if is64 { x64_movsd_rm(a, dx, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                                else { x64_movss_rm(a, dx, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                            }
                        }
                    }
                } else {
                    if is64 { x64_movq_xmm_gpr(a, dx, v.reg); } else { x64_movd_xmm_gpr(a, dx, v.reg); }
                    vs_free_reg(vs, v.reg);
                }
                return true, ip + 1;
            }
            // Pop top value first, detach any OLDER alias of idx, then write idx
            let v = vs_pop_raw(a, vs, offsets);
            if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
            let self_set = v.kind == VK_LOCAL && v.local_idx == idx;
            if !self_set {
                vs_gpcache_kill_local(vs, idx);
                if v.kind == VK_LOCAL { vs_bound_copy(vs, idx, v.local_idx); }
                else if v.kind == VK_REG && v.base_loc >= 0 { vs_bound_add(vs, idx, v.base_loc as u32, v.base_off as u64); }
                else { vs_bound_kill(vs, idx); }
            }
            let lr = vs.local_reg[idx];
            if lr >= 0 {
                let dr = lr as! u8;
                let w64_d = !vs.local_is_32[idx];
                if self_set {
                    // self-assign no-op
                } else if v.kind == VK_IMM {
                    x64_mov_ri_opt(a, w64_d && v.is64, dr, v.imm);
                } else if v.kind == VK_REG {
                    if v.reg != dr || (!w64_d && !v.zext32) { x64_mov_rr(a, w64_d, dr, v.reg); }
                    vs_free_reg(vs, v.reg);
                } else if v.kind == VK_F32 || v.kind == VK_F64 {
                    if v.kind == VK_F64 { x64_movq_gpr_xmm(a, dr, v.reg); }
                    else { x64_movd_gpr_xmm(a, dr, v.reg); }
                    vs_free_xmm(vs, v.reg);
                } else {
                    let sflr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
                    if sflr >= 0 {
                        if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, dr, sflr as! u8); }
                        else { x64_movd_gpr_xmm(a, dr, sflr as! u8); }
                    } else {
                        let sr = vs.local_reg[v.local_idx];
                        if sr >= 0 {
                            if (sr as! u8) != dr { x64_mov_rr(a, w64_d, dr, sr as! u8); }
                        } else {
                            let cr = vs_gpcache_find(vs, v.local_idx);
                            if cr >= 0 { x64_mov_rr(a, w64_d, dr, cr as! u8); }
                            else { x64_mov_rm(a, w64_d && !vs.local_is_32[v.local_idx], dr, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                        }
                    }
                }
            } else {
                let disp = vs_ldisp(vs, offsets, idx);
                let bb_only = (il & IL_BB_ONLY) != 0;
                if self_set {
                    // Promote a dirty BB-only cache entry when this self-assign is live past control flow.
                    if !bb_only { vs_gpcache_flush_local(a, vs, offsets, idx); }
                } else if v.kind == VK_F32 || v.kind == VK_F64 {
                    if v.kind == VK_F64 { x64_movsd_mr(a, RBP, disp, v.reg); }
                    else { x64_movss_mr(a, RBP, disp, v.reg); }
                    vs_free_xmm(vs, v.reg);
                } else if bb_only && v.kind == VK_REG {
                    vs_gpcache_set(a, vs, offsets, v.reg, idx, true, v.zext32);
                    vs_free_reg(vs, v.reg);
                } else if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                    if bb_only {
                        vs_gpconst_set(a, vs, offsets, idx, v.imm, v.is64);
                    } else {
                        x64_mov_mi32(a, true, RBP, disp, v.imm as! i32);
                    }
                } else {
                    let sr, s_own = vs_vval_to_readonly(a, vs, offsets, v, true);
                    let sz = (v.kind == VK_REG && v.zext32) || (v.kind == VK_LOCAL && vs.local_reg[v.local_idx] >= 0 && vs.local_is_32[v.local_idx]);
                    if bb_only && s_own {
                        vs_gpcache_set(a, vs, offsets, sr, idx, true, sz);
                        vs_free_reg(vs, sr);
                    } else {
                        x64_mov_mr(a, true, RBP, disp, sr);
                        vs_gpcache_set(a, vs, offsets, sr, idx, false, sz);
                        if s_own { vs_free_reg(vs, sr); }
                        // Forward `local.set unpinned; local.get unpinned` when source is a pinned reg!
                        if v.kind == VK_LOCAL && vs.local_reg[v.local_idx] >= 0
                            && ip + 1 < ins_end && insns[ip + 1].opcode == 0x20 && insns[ip + 1].a == idx {
                            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: v.local_idx, .. });
                            return true, ip + 2;
                        }
                    }
                }
            }
            return true, ip + 1;
        }
        // local.tee
        if (il & IL_DEAD_DEF) != 0 {
            return true, ip + 1;
        }
        // Forward `local.tee X; local.get X` when the immediate get is the last use of X!
        if ip + 1 < ins_end && insns[ip + 1].opcode == 0x20 && insns[ip + 1].a == idx
            && (vs_insn_live(vs, ip + 1) & IL_LAST_USE) != 0
            && vs.stack.len > 0 && !vs_local_below(vs, idx, vs.stack.len - 1) {
            let tv = vs.stack[vs.stack.len - 1];
            if tv.kind == VK_IMM || tv.kind == VK_LOCAL {
                vs.stack.push(tv);
                return true, ip + 2;
            }
            if tv.kind == VK_REG && vs_find_free_reg(vs, vs_reg_bit(tv.reg)) >= 0 {
                let r2 = vs_alloc_reg(a, vs, offsets, vs_reg_bit(tv.reg));
                x64_mov_rr(a, !vs.local_is_32[idx], r2, tv.reg);
                vs.stack.push(VVal { kind: VK_REG, reg: r2, zext32: tv.zext32 || vs.local_is_32[idx], ubound: tv.ubound, .. });
                return true, ip + 2;
            }
        }
        let flr_t = if vs.flocal_pinned_mask != 0 && (idx as i64) < vs.flocal_reg.len { vs.flocal_reg[idx] } else { -1 };
        if flr_t >= 0 {
            let is64 = vs.flocal_is64[idx];
            let v = vs_pop_float_raw(a, vs, offsets, is64);
            if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
            let dx = flr_t as! u8;
            if v.kind == VK_LOCAL && v.local_idx == idx {
            } else if v.kind == VK_F32 || v.kind == VK_F64 {
                if v.reg != dx { x64_sse_op(a, 0, 0x28, dx, v.reg); }
                vs_free_xmm(vs, v.reg);
            } else if v.kind == VK_IMM {
                let bits = if is64 { v.imm } else { v.imm & 0xFFFFFFFF };
                if bits == 0 { x64_sse_op(a, 0x66, 0xEF, dx, dx); }
                else if is64 { x64_movsd_rip(a, dx, x64_add_u64_rodata(a, bits)); }
                else { x64_movss_rip(a, dx, x64_add_u32_rodata(a, bits as! u32)); }
            } else if v.kind == VK_LOCAL {
                let sflr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
                if sflr >= 0 { x64_sse_op(a, 0, 0x28, dx, sflr as! u8); }
                else {
                    let slr = vs.local_reg[v.local_idx];
                    if slr >= 0 {
                        if is64 { x64_movq_xmm_gpr(a, dx, slr as! u8); } else { x64_movd_xmm_gpr(a, dx, slr as! u8); }
                    } else {
                        let scr = vs_gpcache_find(vs, v.local_idx, 0);
                        if scr >= 0 {
                            if is64 { x64_movq_xmm_gpr(a, dx, scr as! u8); } else { x64_movd_xmm_gpr(a, dx, scr as! u8); }
                        } else {
                            if is64 { x64_movsd_rm(a, dx, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                            else { x64_movss_rm(a, dx, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                        }
                    }
                }
            } else {
                if is64 { x64_movq_xmm_gpr(a, dx, v.reg); } else { x64_movd_xmm_gpr(a, dx, v.reg); }
                vs_free_reg(vs, v.reg);
            }
            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
            return true, ip + 1;
        }
        let v = vs_pop_raw(a, vs, offsets);
        if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
        let self_tee = v.kind == VK_LOCAL && v.local_idx == idx;
        if !self_tee {
            vs_gpcache_kill_local(vs, idx);
            if v.kind == VK_LOCAL { vs_bound_copy(vs, idx, v.local_idx); }
            else if v.kind == VK_REG && v.base_loc >= 0 { vs_bound_add(vs, idx, v.base_loc as u32, v.base_off as u64); }
            else { vs_bound_kill(vs, idx); }
        }
        let lr = vs.local_reg[idx];
        if lr >= 0 {
            let dr = lr as! u8;
            let w64_d = !vs.local_is_32[idx];
            if self_tee {
            } else if v.kind == VK_IMM {
                x64_mov_ri_opt(a, w64_d && v.is64, dr, v.imm);
            } else if v.kind == VK_REG {
                if v.reg != dr || (!w64_d && !v.zext32) { x64_mov_rr(a, w64_d, dr, v.reg); }
                vs_free_reg(vs, v.reg);
            } else if v.kind == VK_F32 || v.kind == VK_F64 {
                if v.kind == VK_F64 { x64_movq_gpr_xmm(a, dr, v.reg); }
                else { x64_movd_gpr_xmm(a, dr, v.reg); }
                vs_free_xmm(vs, v.reg);
            } else {
                let sflr = if vs.flocal_pinned_mask != 0 && (v.local_idx as i64) < vs.flocal_reg.len { vs.flocal_reg[v.local_idx] } else { -1 };
                if sflr >= 0 {
                    if vs.flocal_is64[v.local_idx] { x64_movq_gpr_xmm(a, dr, sflr as! u8); }
                    else { x64_movd_gpr_xmm(a, dr, sflr as! u8); }
                } else {
                    let sr = vs.local_reg[v.local_idx];
                    if sr >= 0 {
                        if (sr as! u8) != dr { x64_mov_rr(a, w64_d, dr, sr as! u8); }
                    } else {
                        let cr = vs_gpcache_find(vs, v.local_idx);
                        if cr >= 0 { x64_mov_rr(a, w64_d, dr, cr as! u8); }
                        else { x64_mov_rm(a, w64_d && !vs.local_is_32[v.local_idx], dr, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                    }
                }
            }
            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
        } else {
            let disp = vs_ldisp(vs, offsets, idx);
            let bb_only = (il & IL_BB_ONLY) != 0;
            if self_tee {
                if !bb_only { vs_gpcache_flush_local(a, vs, offsets, idx); }
                vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
            } else if v.kind == VK_F32 || v.kind == VK_F64 {
                if v.kind == VK_F64 { x64_movsd_mr(a, RBP, disp, v.reg); }
                else { x64_movss_mr(a, RBP, disp, v.reg); }
                vs.stack.push(v);
            } else if bb_only && v.kind == VK_REG {
                vs_gpcache_set(a, vs, offsets, v.reg, idx, true, v.zext32);
                vs_free_reg(vs, v.reg);
                vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
            } else if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                if bb_only {
                    vs_gpconst_set(a, vs, offsets, idx, v.imm, v.is64);
                } else {
                    x64_mov_mi32(a, true, RBP, disp, v.imm as! i32);
                }
                vs.stack.push(v);
            } else {
                let sr, s_own = vs_vval_to_readonly(a, vs, offsets, v, true);
                let sz = (v.kind == VK_REG && v.zext32)
                    || (v.kind == VK_LOCAL && vs.local_reg[v.local_idx] >= 0 && vs.local_is_32[v.local_idx])
                    || (v.kind == VK_LOCAL && vs.local_reg[v.local_idx] < 0 && vs.local_is_32[v.local_idx] && vs.gp_zext32[sr]);
                if bb_only && s_own {
                    vs_gpcache_set(a, vs, offsets, sr, idx, true, sz);
                    vs_free_reg(vs, sr);
                    vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
                } else {
                    x64_mov_mr(a, true, RBP, disp, sr);
                    vs_gpcache_set(a, vs, offsets, sr, idx, false, sz);
                    if s_own {
                        vs.stack.push(VVal { kind: VK_REG, reg: sr, zext32: sz, .. });
                    } else {
                        vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
                    }
                }
            }
        }
        return true, ip + 1;
    }

        return vs_step_v128_local(a, vs, m, ip, ctx);
}

fn vs_step_mem(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ctx: const VsStepCtx&,
) -> bool, i64 {
    let op = m.insns[ip].opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    // Scalar memory loads (memory 0 or extra memory with extra_off != 0, !spectre)
    if op >= 0x28 && op <= 0x35 && (ctx.memory == 0 || ctx.extra_off != 0) && !ctx.spectre {
        let w = vs_scalar_load_width(op);
        let off = m.insns[ip].u64_val;
        if off <= 0x7FFFFFFF && off + w <= 0x7FFFFFFF {
            let addr = vs_pop_address(a, vs, offsets);
            let is_zext32 = op == 0x28 || op == 0x2A || op == 0x2C || op == 0x2D || op == 0x2E || op == 0x2F || op == 0x31 || op == 0x33 || op == 0x35;
            // Constant address statically within min_mem0_bytes -> zero bounds checks!
            if ctx.memory == 0 && addr.kind == VK_IMM {
                let base_a = if ctx.memory64 { addr.imm } else { addr.imm & 0xFFFFFFFF };
                let eff = base_a + off;
                if eff >= base_a && eff + w >= eff && eff <= 0x7FFFFFFF && (eff + w <= vs.min_mem0_bytes || (a.implicit_guards && !ctx.memory64 && eff + w <= 0x7FFFFFFF) || (a.implicit_guards64 && ctx.memory64 && eff + w <= MEM64_GUARD_TAIL)) {
                    let d = eff as! i32;
                    if op == 0x2A || op == 0x2B {
                        let dx = vs_alloc_xmm(a, vs, offsets);
                        if op == 0x2B { x64_movsd_rm(a, dx, R12, d); } else { x64_movss_rm(a, dx, R12, d); }
                        vs.stack.push(VVal { kind: if op == 0x2B { VK_F64 } else { VK_F32 }, reg: dx, is64: op == 0x2B, .. });
                        return true, ip + 1;
                    }
                    var pr_c: i8 = -1; var plid_c: u32 = 0; var ptee_c = false;
                    if vs_can_peek_pinned(vs, m, ip + 1, ins_end) {
                        let p0, p1, p2 = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
                        pr_c = p0; plid_c = p1; ptee_c = p2;
                    }
                    let dst = if pr_c >= 0 { pr_c as! u8 } else { vs_alloc_reg(a, vs, offsets) };
                    if op == 0x28 || op == 0x35 { x64_mov_rm(a, false, dst, R12, d); }
                    else if op == 0x29 { x64_mov_rm(a, true, dst, R12, d); }
                    else if op == 0x2C { x64_load_disp8_sx(a, false, dst, R12, d); }
                    else if op == 0x2D || op == 0x31 { x64_load_disp8_zx(a, dst, R12, d); }
                    else if op == 0x2E { x64_load_disp16_sx(a, false, dst, R12, d); }
                    else if op == 0x2F || op == 0x33 { x64_load_disp16_zx(a, dst, R12, d); }
                    else if op == 0x30 { x64_load_disp8_sx(a, true, dst, R12, d); }
                    else if op == 0x32 { x64_load_disp16_sx(a, true, dst, R12, d); }
                    else { x64_load_disp32_sx64(a, dst, R12, d); }
                    if pr_c >= 0 {
                        vs_bound_kill(vs, plid_c);
                        if ptee_c { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_c, .. }); }
                        return true, ip + 2;
                    }
                    let lub = vs_load_ubound(op);
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: is_zext32 || lub > 0, ubound: lub, .. });
                    return true, ip + 1;
                }
            }
            var areg: u8 = 0;
            var aown = false;
            var scale: u8 = 0;
            if addr.kind == VK_ADDRESS {
                areg = addr.reg; aown = addr.zext32; scale = addr.ubound as! u8;
            } else if ctx.memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                areg = r; aown = own;
            } else {
                let r, own = vs_addr32_to_reg(a, vs, offsets, addr);
                areg = r; aown = own;
            }
            var base_reg: u8 = R12;
            var bown = false;
            if ctx.memory == 0 {
                if !(a.implicit_guards && !ctx.memory64) {
                    var span = off + w;
                    let g64_s = a.implicit_guards64 && ctx.memory64 && off <= MEM64_GUARD_TAIL && w <= MEM64_GUARD_TAIL - off;
                    if !g64_s && !vs.in_hr && addr.kind == VK_LOCAL && addr.local_idx < vs.bound_val.len
                        && vs.bound_val[addr.local_idx] < span {
                        span = vs_field_span(m, ip, ins_end, addr.local_idx, span, ctx.memory64);
                    }
                    vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, 0, span, areg, addr, 0, ctx.traps.bounds);
                }
            } else {
                vs_emit_extra_bounds(a, vs, offsets, ctx.memory64, off, w, areg, ctx.extra_off, 0, ctx.traps.bounds);
                base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                bown = true;
                x64_mov_rm(a, true, base_reg, R15, ctx.extra_off);
            }
            let d = (off as! i32) + (if addr.kind == VK_ADDRESS { vs_address_disp(addr) } else { 0 });
            if op == 0x2A || op == 0x2B {
                let dx = vs_alloc_xmm(a, vs, offsets);
                if op == 0x2B { x64_movsd_idx_d(a, dx, base_reg, areg, d, scale); }
                else { x64_movss_idx_d(a, dx, base_reg, areg, d, scale); }
                if bown { vs_free_reg(vs, base_reg); }
                if aown { vs_free_reg(vs, areg); }
                vs.stack.push(VVal { kind: if op == 0x2B { VK_F64 } else { VK_F32 }, reg: dx, is64: op == 0x2B, .. });
                return true, ip + 1;
            }
            let fuse_sx = op == 0x28 && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0xAC;
            let fuse_u8_mask = !fuse_sx && op == 0x2D && ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x41
                && m.insns[ip + 1].a == 255 && m.insns[ip + 2].opcode == 0x71;
            let after_ip = if fuse_sx { ip + 2 } else if fuse_u8_mask { ip + 3 } else { ip + 1 };
            var pr_l: i8 = -1; var plid_l: u32 = 0; var ptee_l = false;
            if vs_can_peek_pinned(vs, m, after_ip, ins_end) {
                let p0, p1, p2 = vs_peek_pinned_dest(vs, m, after_ip, ins_end, offsets);
                pr_l = p0; plid_l = p1; ptee_l = p2;
            }
            let dst = if pr_l >= 0 { pr_l as! u8 }
                else if bown && !(aown && vs.gp_cache[areg] < 0) { base_reg }
                else { vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown) };
            if fuse_sx { x64_load_idx32_sx64_d(a, dst, base_reg, areg, d, scale); }
            else if op == 0x28 || op == 0x35 { x64_load_idx32_d(a, dst, base_reg, areg, d, scale); }
            else if op == 0x29 { x64_load_idx64_d(a, dst, base_reg, areg, d, scale); }
            else if op == 0x2C { x64_load_idx8_sx_d(a, false, dst, base_reg, areg, d, scale); }
            else if op == 0x2D || op == 0x31 { x64_load_idx8_zx_d(a, dst, base_reg, areg, d, scale); }
            else if op == 0x2E { x64_load_idx16_sx_d(a, false, dst, base_reg, areg, d, scale); }
            else if op == 0x2F || op == 0x33 { x64_load_idx16_zx_d(a, dst, base_reg, areg, d, scale); }
            else if op == 0x30 { x64_load_idx8_sx_d(a, true, dst, base_reg, areg, d, scale); }
            else if op == 0x32 { x64_load_idx16_sx_d(a, true, dst, base_reg, areg, d, scale); }
            else { x64_load_idx32_sx64_d(a, dst, base_reg, areg, d, scale); }
            if bown && base_reg != dst { vs_free_reg(vs, base_reg); }
            if aown && areg != dst { vs_free_reg(vs, areg); }
            if pr_l >= 0 {
                vs_bound_kill(vs, plid_l);
                if ptee_l { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_l, .. }); }
                return true, after_ip + 1;
            }
            let lub = if fuse_sx { 0 } else { vs_load_ubound(op) };
            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: (is_zext32 && !fuse_sx) || lub > 0, ubound: lub, .. });
            return true, after_ip;
        }
    }

    // Scalar memory stores (memory 0 or extra memory with extra_off != 0, !spectre)
    if op >= 0x36 && op <= 0x3E && (ctx.memory == 0 || ctx.extra_off != 0) && !ctx.spectre {
        var w: u64 = 4;
        if op == 0x37 || op == 0x39 { w = 8; }
        else if op == 0x3A || op == 0x3C { w = 1; }
        else if op == 0x3B || op == 0x3D { w = 2; }
        let off = m.insns[ip].u64_val;
        if off <= 0x7FFFFFFF && off + w <= 0x7FFFFFFF {
            let val = vs_pop_raw(a, vs, offsets);
            let vm = if val.kind == VK_REG { vs_reg_bit(val.reg) } else { 0 };
            let addr = vs_pop_address(a, vs, offsets, vm);
            if ctx.memory == 0 && addr.kind == VK_IMM {
                let base_a = if ctx.memory64 { addr.imm } else { addr.imm & 0xFFFFFFFF };
                let eff = base_a + off;
                if eff >= base_a && eff + w >= eff && eff <= 0x7FFFFFFF && (eff + w <= vs.min_mem0_bytes || (a.implicit_guards && !ctx.memory64 && eff + w <= 0x7FFFFFFF) || (a.implicit_guards64 && ctx.memory64 && eff + w <= MEM64_GUARD_TAIL)) {
                    let d = eff as! i32;
                    if (op == 0x38 || op == 0x39) && (val.kind == VK_F32 || val.kind == VK_F64
                        || (val.kind == VK_LOCAL && (val.local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[val.local_idx] >= 0)) {
                        let vx, vown = vs_fval_to_xmm_ro(a, vs, offsets, val, op == 0x39);
                        if op == 0x39 { x64_movsd_mr(a, R12, d, vx); }
                        else { x64_movss_mr(a, R12, d, vx); }
                        if vown { vs_free_xmm(vs, vx); }
                    } else if val.kind == VK_IMM && (op == 0x3A || op == 0x3C) {
                        x64_mov_mi8(a, R12, d, (val.imm & 0xFF) as! u8);
                    } else if val.kind == VK_IMM && (op == 0x3B || op == 0x3D) && (val.imm & 0xFFFF) != 0 {
                        x64_mov_mi16(a, R12, d, (val.imm & 0xFFFF) as! u16);
                    } else if val.kind == VK_IMM && (op == 0x36 || op == 0x38 || op == 0x3E) && (val.imm as! u32) != 0 {
                        x64_mov_mi32(a, false, R12, d, val.imm as! i32);
                    } else if val.kind == VK_IMM && (op == 0x37 || op == 0x39) && val.imm != 0 && vs_fits_i32(val.imm) {
                        x64_mov_mi32(a, true, R12, d, val.imm as! i32);
                    } else {
                        let vreg, vown = vs_vval_to_readonly(a, vs, offsets, val, w == 8);
                        if op == 0x36 || op == 0x38 || op == 0x3E { x64_mov_mr(a, false, R12, d, vreg); }
                        else if op == 0x37 || op == 0x39 { x64_mov_mr(a, true, R12, d, vreg); }
                        else if op == 0x3A || op == 0x3C { x64_store_disp8(a, R12, d, vreg); }
                        else { x64_store_disp16(a, R12, d, vreg); }
                        if vown { vs_free_reg(vs, vreg); }
                    }
                    return true, ip + 1;
                }
            }
            var areg: u8 = 0;
            var aown = false;
            var scale: u8 = 0;
            if addr.kind == VK_ADDRESS {
                areg = addr.reg; aown = addr.zext32; scale = addr.ubound as! u8;
            } else if ctx.memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true, vm);
                areg = r; aown = own;
            } else {
                let r, own = vs_addr32_to_reg(a, vs, offsets, addr, vm);
                areg = r; aown = own;
            }
            let am = vs_reg_bit(areg);
            var base_reg: u8 = R12;
            var bown = false;
            if ctx.memory == 0 {
                vs_check_mem0_bounds(a, vs, offsets, ctx.memory64, off, w, areg, addr, vm, ctx.traps.bounds);
            } else {
                vs_emit_extra_bounds(a, vs, offsets, ctx.memory64, off, w, areg, ctx.extra_off, vm, ctx.traps.bounds);
                base_reg = vs_alloc_reg(a, vs, offsets, vm | am);
                bown = true;
                x64_mov_rm(a, true, base_reg, R15, ctx.extra_off);
            }
            let bm = if bown { vs_reg_bit(base_reg) } else { 0 };
            let d = (off as! i32) + (if addr.kind == VK_ADDRESS { vs_address_disp(addr) } else { 0 });
            if (op == 0x38 || op == 0x39) && (val.kind == VK_F32 || val.kind == VK_F64
                || (val.kind == VK_LOCAL && (val.local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[val.local_idx] >= 0)) {
                let vx, vown = vs_fval_to_xmm_ro(a, vs, offsets, val, op == 0x39);
                if op == 0x39 { x64_movsd_store_idx_d(a, base_reg, areg, vx, d, scale); }
                else { x64_movss_store_idx_d(a, base_reg, areg, vx, d, scale); }
                if vown { vs_free_xmm(vs, vx); }
            } else if val.kind == VK_IMM && (op == 0x3A || op == 0x3C) {
                x64_store_idx8_imm8_d(a, base_reg, areg, (val.imm & 0xFF) as! u8, d, scale);
            } else if val.kind == VK_IMM && (op == 0x3B || op == 0x3D) && (val.imm & 0xFFFF) != 0 {
                x64_store_idx16_imm16_d(a, base_reg, areg, (val.imm & 0xFFFF) as! u16, d, scale);
            } else if val.kind == VK_IMM && (op == 0x36 || op == 0x38 || op == 0x3E) && (val.imm as! u32) != 0 {
                x64_store_idx32_imm32_d(a, base_reg, areg, val.imm as! i32, d, scale);
            } else if val.kind == VK_IMM && (op == 0x37 || op == 0x39) && val.imm != 0 && vs_fits_i32(val.imm) {
                x64_store_idx64_imm32_d(a, base_reg, areg, val.imm as! i32, d, scale);
            } else {
                let vreg, vown = vs_vval_to_readonly(a, vs, offsets, val, w == 8, am | bm);
                if op == 0x36 || op == 0x38 || op == 0x3E { x64_store_idx32_d(a, base_reg, areg, vreg, d, scale); }
                else if op == 0x37 || op == 0x39 { x64_store_idx64_d(a, base_reg, areg, vreg, d, scale); }
                else if op == 0x3A || op == 0x3C { x64_store_idx8_d(a, base_reg, areg, vreg, d, scale); }
                else { x64_store_idx16_d(a, base_reg, areg, vreg, d, scale); }
                if vown { vs_free_reg(vs, vreg); }
            }
            if bown { vs_free_reg(vs, base_reg); }
            if aown { vs_free_reg(vs, areg); }
            return true, ip + 1;
        }
    }

        return false, ip;
}

fn vs_step_alu_bit_branch(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cs: ColdStubPool&?,
    w64: bool,
    k: u16,
    lhs: const VVal&,
    rhs: const VVal&,
) -> bool, i64 {
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
        // Fuse `(x & imm) == 0` / `!= 0` + branch/if into single `test $imm32, %r; jcc`!
        if k == 7 && ((rhs.kind == VK_IMM && lhs.kind != VK_IMM) || (lhs.kind == VK_IMM && rhs.kind != VK_IMM))
            && ip + 1 < ins_end {
            let imm_v = if rhs.kind == VK_IMM { rhs.imm } else { lhs.imm };
            let val_v = if rhs.kind == VK_IMM { lhs } else { rhs };
            if !w64 || imm_v <= 0x7FFFFFFF || vs_fits_i32(imm_v) {
                var nip = ip + 1;
                var cc: u8 = CC_NE;
                var ready = !w64;
                if w64 {
                    if m.insns[nip].opcode == 0x50 {
                        cc = CC_E;
                        nip += 1;
                        ready = true;
                    } else if nip + 1 < ins_end && m.insns[nip].opcode == 0x42 && m.insns[nip].u64_val == 0
                        && (m.insns[nip + 1].opcode == 0x51 || m.insns[nip + 1].opcode == 0x52) {
                        cc = if m.insns[nip + 1].opcode == 0x51 { CC_E } else { CC_NE };
                        nip += 2;
                        ready = true;
                    }
                } else if nip + 1 < ins_end && m.insns[nip].opcode == 0x41 && m.insns[nip].a == 0
                    && (m.insns[nip + 1].opcode == 0x46 || m.insns[nip + 1].opcode == 0x47) {
                    cc = if m.insns[nip + 1].opcode == 0x46 { CC_E } else { CC_NE };
                    nip += 2;
                }
                if ready {
                    while nip < ins_end {
                        if nip + 1 < ins_end && m.insns[nip].opcode == 0x21 && vs.local_forward[m.insns[nip].a]
                            && m.insns[nip + 1].opcode == 0x20 && m.insns[nip + 1].a == m.insns[nip].a {
                            nip += 2;
                            continue;
                        }
                        if m.insns[nip].opcode == 0x45 {
                            cc ^= 1;
                            nip += 1;
                            continue;
                        }
                        break;
                    }
                    if nip < ins_end {
                        let next = m.insns[nip];
                        let tw64 = w64 && imm_v > 0x7FFFFFFF;
                        let timm = imm_v as! i32;
                        if next.opcode == 0x0D {
                            vs_seal_block_dom(vs, blocks);
                            if cs && !ctx.spectre && vs_may_cold_br_call(m, ctx.fast_lbls, blocks, nip, ins_end) {
                                let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, ctx.fast_lbls, blocks, nip, ins_end);
                                if bok && vs_cold_call_stack_safe(vs, 1) {
                                    let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                                    x64_test_ri(a, tw64, vr, timm);
                                    if vown { vs_free_reg(vs, vr); }
                                    return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, cc ^ 1, 1, bcall, bcall, bargs, 0, 0);
                                }
                            }
                            let target = blocks[blocks.len - 1 - (next.a as i64)];
                            let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                            vs_flush(a, vs, offsets, true);
                            x64_test_ri(a, tw64, vr, timm);
                            if vown { vs_free_reg(vs, vr); }
                            x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
                            return true, nip + 1;
                        }
                        if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, ctx.spectre) && vs_may_cold_trap(m, nip, ins_end) {
                            let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
                            if tn > 0 {
                                let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                                let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                                x64_test_ri(a, tw64, vr, timm);
                                if vown { vs_free_reg(vs, vr); }
                                x64_jcc(a, cc, tlbl);
                                return true, nip + tn;
                            }
                        }
                        if next.opcode == 0x04 && !vs_block_saves_height(vs, nip) {
                            vs_seal_block_dom(vs, blocks);
                            var was_cold_if = false;
                            if cs && !ctx.spectre && vs_may_cold_call(m, ctx.fast_lbls, nip, ins_end) {
                                let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, ctx.fast_lbls, nip, ins_end);
                                if ck != 0 {
                                    if vs_cold_call_stack_safe(vs, ck) {
                                        let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                                        x64_test_ri(a, tw64, vr, timm);
                                        if vown { vs_free_reg(vs, vr); }
                                        return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, cc, ck, cend, ccall, cargs, cbase, coff, ins_end);
                                    }
                                    was_cold_if = true;
                                }
                            }
                            let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                            vs_flush(a, vs, offsets, !was_cold_if);
                            x64_test_ri(a, tw64, vr, timm);
                            if vown { vs_free_reg(vs, vr); }
                            return true, vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
                        }
                        if blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
                            || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
                            let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                            vs_flush(a, vs, offsets, true);
                            x64_test_ri(a, tw64, vr, timm);
                            if vown { vs_free_reg(vs, vr); }
                            return true, vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
                        }
                    }
                }
            }
        }

        // Fuse `(a & b) != 0` / `(a | b) != 0` / `(a ^ b) != 0` + [eqz] + br_if/if/sc-branch!
        if (k == 7 || k == 8 || k == 9) && ip + 1 < ins_end {
            var nip = ip + 1;
            var cc: u8 = CC_NE;
            var ready = !w64;
            if w64 {
                if m.insns[nip].opcode == 0x50 {
                    cc = CC_E; nip += 1; ready = true;
                } else if nip + 1 < ins_end && m.insns[nip].opcode == 0x42 && m.insns[nip].u64_val == 0
                    && (m.insns[nip + 1].opcode == 0x51 || m.insns[nip + 1].opcode == 0x52) {
                    cc = if m.insns[nip + 1].opcode == 0x51 { CC_E } else { CC_NE };
                    nip += 2; ready = true;
                }
            }
            if ready {
                while nip < ins_end {
                    if nip + 1 < ins_end && m.insns[nip].opcode == 0x21 && vs.local_forward[m.insns[nip].a]
                        && m.insns[nip + 1].opcode == 0x20 && m.insns[nip + 1].a == m.insns[nip].a {
                        nip += 2; continue;
                    }
                    if m.insns[nip].opcode == 0x45 { cc ^= 1; nip += 1; continue; }
                    break;
                }
                if nip < ins_end {
                    let next = m.insns[nip];
                    let is_br = next.opcode == 0x0D;
                    let is_if = next.opcode == 0x04 && !vs_block_saves_height(vs, nip);
                    let is_sc = blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
                        || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4));
                    if is_br || is_if || is_sc {
                        if is_br || is_if { vs_seal_block_dom(vs, blocks); }
                        if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
                        // A fused if can skip the cold-trap path that keeps
                        // cached locals live. Write them back before branching.
                        vs_vcache_flush(a, vs, offsets, !is_if);
                        if k == 7 {
                            // `test lhs, rhs` sets ZF without modifying either operand!
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64, rm);
                            let rr, rown = vs_vval_to_readonly(a, vs, offsets, rhs, w64, vs_reg_bit(lr));
                            x64_test_rr(a, w64, lr, rr);
                            if rown { vs_free_reg(vs, rr); }
                            if lown { vs_free_reg(vs, lr); }
                        } else if rhs.kind == VK_REG && lhs.kind != VK_REG {
                            vs_gpcache_evict_reg(a, vs, offsets, rhs.reg);
                            vs_emit_alu_vval(a, vs, offsets, w64, k, rhs.reg, lhs);
                            if lhs.kind == VK_IMM && (if w64 { lhs.imm == 0 } else { (lhs.imm as! u32) == 0 }) { x64_test_rr(a, w64, rhs.reg, rhs.reg); }
                            vs_free_reg(vs, rhs.reg);
                        } else {
                            let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, rm);
                            vs_emit_alu_vval(a, vs, offsets, w64, k, dst, rhs);
                            if rhs.kind == VK_IMM && (if w64 { rhs.imm == 0 } else { (rhs.imm as! u32) == 0 }) { x64_test_rr(a, w64, dst, dst); }
                            vs_free_reg(vs, dst);
                        }
                        vs_gpcache_flush(a, vs, offsets, !is_if);
                        if is_br {
                            let target = blocks[blocks.len - 1 - (next.a as i64)];
                            x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
                            return true, nip + 1;
                        }
                        if is_if { return true, vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc); }
                        return true, vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
                    }
                }
            }
        }


    return false, ip;
}

// Goose growable-array view with its address known only as `local P + C`:
//   local.get P; i64.const C; i64.add; local.tee T; i64.load tag; i64.eqz;
//   if { local.get T; load } else { T/const args; call F } end
// When T dies here, keep it as an addressing mode, test the tag in memory and
// load the lanes the program uses straight into GP registers. `ip` is the add.
fn vs_try_view(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ctx: const VsStepCtx&,
    cs: ColdStubPool&,
    lhs: const VVal&,
    disp: i32,
) -> i64 {
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    if ip + 10 >= ins_end || m.insns[ip + 3].opcode != 0x50 || m.insns[ip + 4].opcode != 0x04 { return -1; }
    let tidx = m.insns[ip + 1].a;
    let tag_off = m.insns[ip + 2].u64_val;
    if tidx == lhs.local_idx || vs_block_saves_height(vs, ip + 4) || !vs_cold_call_stack_safe(vs, 1) { return -1; }
    let ck, cend, ccall, cargs, cbase, voff = vs_match_cold_call(m, offsets, ctx.fast_lbls, ip + 4, ins_end);
    if (ck != 2 && ck != 4 && ck != 6) || cbase != tidx { return -1; }
    // The hot arm reads T first. Its last use there means T is dead at `end`.
    if (vs_insn_live(vs, ip + 5) & IL_LAST_USE) == 0 { return -1; }
    for p in cargs..ccall {
        if m.insns[p].opcode == 0x20 && m.insns[p].a != tidx { return -1; }
    }
    let vwidth: u64 = if ck == 4 { 8 } else { 16 };
    let sum = tag_off + 8;
    let g64 = a.implicit_guards64 && tag_off <= MEM64_GUARD_TAIL - 8 && voff <= MEM64_GUARD_TAIL - 16;
    if !g64 && voff + vwidth > sum { return -1; }
    let top = (disp as i64) + (if sum > voff + vwidth { sum } else { voff + vwidth }) as i64;
    if top > 0x7FFFFFFF || (disp as i64) < -0x7FFFFFFF { return -1; }

    // Pick the result form from the consumer.
    var lane: i32 = -1;
    var vloc: i64 = -1;
    var tee = false;
    var pair = false;
    var il: u8 = 0;
    if ck == 4 { lane = m.insns[ccall + 1].a as! i32; }
    else if ck == 6 { lane = m.insns[cend].a as! i32; }
    else if cend + 1 < ins_end {
        let n1 = m.insns[cend + 1];
        if (n1.opcode == 0x21 || n1.opcode == 0x22) && vs_is_v128_local(offsets, n1.a)
            && !vs.local_forward[n1.a] && !vs_vlocal_below(vs, n1.a, vs.stack.len) {
            il = vs_insn_live(vs, cend + 1);
            tee = n1.opcode == 0x22;
            pair = (il & IL_BB_ONLY) != 0 && (!tee || (cend + 2 < ins_end && m.insns[cend + 2].opcode == 0xFD1D));
            if pair || vs.vlocal_reg[n1.a] >= 0 || vs.vcache_count > 0 { vloc = n1.a as i64; }
        }
    }
    if lane > 1 { return -1; }

    if vs.vpair_loc >= 0 {
        if vloc == (vs.vpair_loc as i64) { vs_vpair_kill(vs); }
        else if pair || !vs.vpair_bb_only { vs_vpair_materialize(a, vs, offsets); }
    }
    if pair { vs_vcache_kill(vs, vloc as! u32); }
    if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, tidx); }
    vs_gpcache_kill_local(vs, tidx);
    vs_bound_kill(vs, tidx);
    let breg, bown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
    let bbit = vs_reg_bit(breg);
    let add_c = (disp as i64) as! u64;
    let lhs_ok = disp >= 0 && (lhs.local_idx as i64) < vs.bound_val.len && vs.bound_val[lhs.local_idx] >= 1
        && ((g64 && add_c + sum <= MEM64_GUARD_TAIL) || vs.bound_val[lhs.local_idx] >= add_c + sum);
    if !lhs_ok && !(g64 && vs_boff_guarded(vs, lhs.local_idx, add_c, sum))
        && vs_boff_find(vs, lhs.local_idx, add_c) < (if g64 { 1 } else { sum }) {
        var treg = breg;
        if disp != 0 {
            treg = vs_alloc_reg(a, vs, offsets, bbit);
            x64_lea_disp(a, treg, breg, disp);
        }
        vs_emit_fast_bounds(a, vs, offsets, true, tag_off, 8, treg, bbit, ctx.traps.bounds);
        if disp != 0 { vs_free_reg(vs, treg); }
        vs_boff_record(vs, lhs.local_idx, add_c, sum);
    }

    // Every register move must precede the branch, which the stub resumes after.
    var lo: i8 = -1;
    var hi: i8 = -1;
    var target_x: u8 = 0;
    var kept = false; // breg became a result
    if lane >= 0 || pair {
        let first = if bown && vs.gp_cache[breg] < 0 { kept = true; breg }
            else { vs_alloc_reg(a, vs, offsets, bbit) };
        if pair {
            lo = first as! i8;
            hi = vs_alloc_reg(a, vs, offsets, bbit | vs_reg_bit(first)) as! i8;
        } else if lane == 0 { lo = first as! i8; }
        else { hi = first as! i8; }
    } else if vloc >= 0 {
        let txr = vs.vlocal_reg[vloc];
        target_x = if txr >= 0 { txr as! u8 } else { vs_vcache_alloc(a, vs, offsets, vloc as! u32, (il & IL_BB_ONLY) != 0) };
    }
    var ret_mask: u32 = 0;
    if lo >= 0 { ret_mask |= vs_reg_bit(lo as! u8); }
    if hi >= 0 { ret_mask |= vs_reg_bit(hi as! u8); }

    let cold_lbl = x64_new_label(a);
    let resume_lbl = x64_new_label(a);
    let astart = cs.call_args.len as! i32;
    let c_fidx = m.insns[ccall].a as i64;
    let c_fty = m.subtypes[m.functions[c_fidx - (m.imported_funcs as i64)]];
    for p in cargs..ccall {
        let ai = m.insns[p];
        let wide = m.val_types[c_fty.start1 + p - cargs].kind != wtype::ValKind.I32;
        if ai.opcode == 0x20 {
            cs.call_args.push(ColdCallArg { wide_param: wide, mode: 3, is64: wide, reg: breg, disp: disp, .. });
        } else if ai.opcode == 0x41 {
            cs.call_args.push(ColdCallArg { wide_param: wide, mode: 1, is64: false, imm: ai.a as u64, .. });
        } else {
            cs.call_args.push(ColdCallArg { wide_param: wide, mode: 1, is64: wide, imm: ai.u64_val, .. });
        }
    }
    var live = vs.live_mask | vs.vol_pinned_mask;
    if vs.gp_cache_dirty {
        for r in VS_SCRATCH_REGS { if vs.gp_cache[r] >= 0 { live |= vs_reg_bit(r); } }
    }
    let xskip: u32 = if target_x > 0 { vs_reg_bit(target_x) } else { 0 };
    var vmask: u32 = vs.xmm_pinned_mask;
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] >= 0 { vmask |= vs_reg_bit(vs.vcache_regs[i] as! u8); }
    }
    cs.calls.push(ColdCallStub {
        cold_lbl: cold_lbl,
        resume_lbl: resume_lbl,
        fast_lbl: ctx.fast_lbls[c_fidx],
        args_start: astart,
        args_len: (ccall - cargs) as! u8,
        ret_lo: lo,
        ret_hi: hi,
        ret_xmm: target_x as! i8,
        live_below: live & ~ret_mask,
        vcache_mask: (vmask & ~xskip) as! u16,
    });
    let tag_disp = ((disp as i64) + (tag_off as i64)) as! i32;
    let val_disp = ((disp as i64) + (voff as i64)) as! i32;
    x64_rex(a, true, 0, breg, R12);
    a.code.push(0x83);
    x64_modrm_sib_disp(a, 7, R12, breg, tag_disp);
    a.code.push(0);
    x64_jcc(a, CC_NE, cold_lbl);
    if hi >= 0 { x64_load_idx64_d(a, hi as! u8, R12, breg, if ck == 4 { val_disp } else { val_disp + 8 }); }
    if lo >= 0 { x64_load_idx64_d(a, lo as! u8, R12, breg, val_disp); }
    if ret_mask == 0 { x64_movdqu_idx_d(a, target_x, R12, breg, val_disp); }
    x64_bind(a, resume_lbl);
    if bown && !kept { vs_free_reg(vs, breg); }

    if lane >= 0 {
        vs.stack.push(VVal { kind: VK_REG, reg: (if lo >= 0 { lo } else { hi }) as! u8, .. });
        return cend + 1;
    }
    if pair {
        vs.vpair_loc = vloc as! i32;
        vs.vpair_bb_only = true;
        vs.vpair_lo = VVal { kind: VK_REG, is64: true, reg: lo as! u8, .. };
        vs.vpair_hi = VVal { kind: VK_REG, is64: true, reg: hi as! u8, .. };
        if tee {
            vs_emit_vpair_extract(a, vs, m, cend + 3, offsets, vloc as! u32, m.insns[cend + 2].a as! i32, false);
            return cend + 3;
        }
        return cend + 2;
    }
    if vloc >= 0 {
        if tee { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: vloc as! u32, .. }); }
        return cend + 2;
    }
    vs.xmm_live_mask |= vs_reg_bit(0);
    vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
    return cend + 1;
}

fn vs_step_alu_add_mem64(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ctx: const VsStepCtx&,
    cs: ColdStubPool&?,
    lhs: const VVal&,
    rhs: const VVal&,
) -> bool, i64 {
    let op: u16 = 0x7C;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
        // Fold `local.get ptr; i64.const C; i64.add` directly into an immediately following memory-0 load
        // when `ptr` already has a proven memory-0 bound (> 0 => ptr <= R13 << 2^64, so ptr+C cannot wrap)!
        if op == 0x7C && ctx.memory64 && !ctx.spectre && !vs.in_hr && ip + 1 < ins_end
            && lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && rhs.imm <= 0x7FFFFFFF
            && (lhs.local_idx as i64) < vs.bound_val.len && vs.bound_val[lhs.local_idx] > 0 {
            let next = m.insns[ip + 1];
            let nop = next.opcode;
            if nop >= 0x28 && nop <= 0x35 && next.b == 0 {
                var lw: u64 = 4;
                if nop == 0x29 || nop == 0x2B { lw = 8; }
                else if nop == 0x2C || nop == 0x2D || nop == 0x30 || nop == 0x31 { lw = 1; }
                else if nop == 0x2E || nop == 0x2F || nop == 0x32 || nop == 0x33 { lw = 2; }
                let eff = next.u64_val + rhs.imm;
                if next.u64_val <= 0x7FFFFFFF && eff <= 0x7FFFFFFF && eff + lw <= 0x7FFFFFFF {
                    let areg, aown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                    vs_check_mem0_bounds(a, vs, offsets, true, eff, lw, areg, lhs, 0, ctx.traps.bounds);
                    let fuse_sx = nop == 0x28 && ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xAC;
                    let dst = vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown);
                    let d = eff as! i32;
                    if fuse_sx { x64_load_idx32_sx64_d(a, dst, R12, areg, d); }
                    else if nop == 0x28 || nop == 0x2A || nop == 0x35 { x64_load_idx32_d(a, dst, R12, areg, d); }
                    else if nop == 0x29 || nop == 0x2B { x64_load_idx64_d(a, dst, R12, areg, d); }
                    else if nop == 0x2C { x64_load_idx8_sx_d(a, false, dst, R12, areg, d); }
                    else if nop == 0x2D || nop == 0x31 { x64_load_idx8_zx_d(a, dst, R12, areg, d); }
                    else if nop == 0x2E { x64_load_idx16_sx_d(a, false, dst, R12, areg, d); }
                    else if nop == 0x2F || nop == 0x33 { x64_load_idx16_zx_d(a, dst, R12, areg, d); }
                    else if nop == 0x30 { x64_load_idx8_sx_d(a, true, dst, R12, areg, d); }
                    else if nop == 0x32 { x64_load_idx16_sx_d(a, true, dst, R12, areg, d); }
                    else { x64_load_idx32_sx64_d(a, dst, R12, areg, d); }
                    if aown && areg != dst { vs_free_reg(vs, areg); }
                    let lub = vs_load_ubound(nop);
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: lub > 0, ubound: lub, .. });
                    return true, ip + (if fuse_sx { 3 } else { 2 });
                }
            }
            if ip + 2 < ins_end && (nop == 0x41 || nop == 0x42
                || (nop == 0x20 && vs_is_scalar_local(offsets, next.a)
                    && ((next.a as i64) >= vs.flocal_reg.len || vs.flocal_reg[next.a] < 0))) {
                let st = m.insns[ip + 2];
                let sop = st.opcode;
                if sop >= 0x36 && sop <= 0x3E && sop != 0x38 && sop != 0x39 && st.b == 0 {
                    var sw: u64 = 4;
                    if sop == 0x37 { sw = 8; }
                    else if sop == 0x3A || sop == 0x3C { sw = 1; }
                    else if sop == 0x3B || sop == 0x3D { sw = 2; }
                    let eff = st.u64_val + rhs.imm;
                    if st.u64_val <= 0x7FFFFFFF && eff <= 0x7FFFFFFF && eff + sw <= 0x7FFFFFFF {
                        let areg, aown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                        let am = vs_reg_bit(areg);
                        vs_check_mem0_bounds(a, vs, offsets, true, eff, sw, areg, lhs, 0, ctx.traps.bounds);
                        let d = eff as! i32;
                        if nop == 0x41 || nop == 0x42 {
                            let iv = if nop == 0x41 { next.a as u64 } else { next.u64_val };
                            if sop == 0x3A || sop == 0x3C {
                                x64_store_idx8_imm8_d(a, R12, areg, (iv & 0xFF) as! u8, d);
                            } else if (sop == 0x3B || sop == 0x3D) && (iv & 0xFFFF) != 0 {
                                x64_store_idx16_imm16_d(a, R12, areg, (iv & 0xFFFF) as! u16, d);
                            } else if (sop == 0x36 || sop == 0x3E) && (iv as! u32) != 0 {
                                x64_store_idx32_imm32_d(a, R12, areg, iv as! i32, d);
                            } else if sop == 0x37 && iv != 0 && vs_fits_i32(iv) {
                                x64_store_idx64_imm32_d(a, R12, areg, iv as! i32, d);
                            } else {
                                let vr = vs_alloc_reg(a, vs, offsets, am);
                                x64_mov_ri_opt(a, sw == 8, vr, iv);
                                if sop == 0x36 || sop == 0x3E { x64_store_idx32_d(a, R12, areg, vr, d); }
                                else if sop == 0x37 { x64_store_idx64_d(a, R12, areg, vr, d); }
                                else { x64_store_idx16_d(a, R12, areg, vr, d); }
                                vs_free_reg(vs, vr);
                            }
                        } else {
                            let vv = vs_scalar_local_vval(vs, next.a);
                            let vreg, vown = vs_vval_to_readonly(a, vs, offsets, vv, sw == 8, am);
                            if sop == 0x36 || sop == 0x3E { x64_store_idx32_d(a, R12, areg, vreg, d); }
                            else if sop == 0x37 { x64_store_idx64_d(a, R12, areg, vreg, d); }
                            else if sop == 0x3A || sop == 0x3C { x64_store_idx8_d(a, R12, areg, vreg, d); }
                            else { x64_store_idx16_d(a, R12, areg, vreg, d); }
                            if vown { vs_free_reg(vs, vreg); }
                        }
                        if aown { vs_free_reg(vs, areg); }
                        return true, ip + 3;
                    }
                }
            }
        }
        // Scoped `(base + C)` bounds-check subsumption + LEA fusion for any scalar local (preserves exact u64 wrap semantics!).
        if op == 0x7C && ctx.memory64 && !ctx.spectre && !vs.in_hr && ip + 1 < ins_end
            && lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && vs_fits_i32(rhs.imm)
            && (lhs.local_idx as i64) < vs.bound_val.len {
            let next = m.insns[ip + 1];
            let nop = next.opcode;
            let lhs_bounded = rhs.imm <= 0x7FFFFFFF && (lhs.local_idx as i64) < vs.bound_val.len && vs.bound_val[lhs.local_idx] >= 1;
            if nop >= 0x28 && nop <= 0x35 && next.b == 0 {
                var lw: u64 = 4;
                if nop == 0x29 || nop == 0x2B { lw = 8; }
                else if nop == 0x2C || nop == 0x2D || nop == 0x30 || nop == 0x31 { lw = 1; }
                else if nop == 0x2E || nop == 0x2F || nop == 0x32 || nop == 0x33 { lw = 2; }
                let loff = next.u64_val;
                if loff <= 0x7FFFFFFF && loff + lw <= 0x7FFFFFFF {
                    let sum = loff + lw;
                    let g64_l = a.implicit_guards64 && loff <= MEM64_GUARD_TAIL && lw <= MEM64_GUARD_TAIL - loff;
                    let had_boff = (g64_l && vs_boff_guarded(vs, lhs.local_idx, rhs.imm, sum))
                        || vs_boff_find(vs, lhs.local_idx, rhs.imm) >= (if g64_l { 1 } else { sum });
                    let eff = (rhs.imm as! i64) + (loff as i64);
                    let can_fold = eff >= -2147483648 && eff <= 2147483647;
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                    let fuse_sx = nop == 0x28 && ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xAC;
                    // If lhs is already proven < R13 (<= 2^56), lhs + rhs.imm (0..2^31-1) cannot wrap u64!
                    if lhs_bounded && rhs.imm + loff <= 0x7FFFFFFF && rhs.imm + sum <= 0x7FFFFFFF {
                        let tot = rhs.imm + sum;
                        let g64_tot = a.implicit_guards64 && tot <= MEM64_GUARD_TAIL;
                        if !g64_tot && vs.bound_val[lhs.local_idx] < tot && !had_boff {
                            vs_emit_fast_bounds(a, vs, offsets, true, rhs.imm + loff, lw, breg, 0, ctx.traps.bounds);
                        }
                        vs_bound_record(vs, lhs.local_idx, tot);
                        let dst = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                        let d = (rhs.imm + loff) as! i32;
                        if fuse_sx { x64_load_idx32_sx64_d(a, dst, R12, breg, d); }
                        else if nop == 0x28 || nop == 0x2A || nop == 0x35 { x64_load_idx32_d(a, dst, R12, breg, d); }
                        else if nop == 0x29 || nop == 0x2B { x64_load_idx64_d(a, dst, R12, breg, d); }
                        else if nop == 0x2C { x64_load_idx8_sx_d(a, false, dst, R12, breg, d); }
                        else if nop == 0x2D || nop == 0x31 { x64_load_idx8_zx_d(a, dst, R12, breg, d); }
                        else if nop == 0x2E { x64_load_idx16_sx_d(a, false, dst, R12, breg, d); }
                        else if nop == 0x2F || nop == 0x33 { x64_load_idx16_zx_d(a, dst, R12, breg, d); }
                        else if nop == 0x30 { x64_load_idx8_sx_d(a, true, dst, R12, breg, d); }
                        else if nop == 0x32 { x64_load_idx16_sx_d(a, true, dst, R12, breg, d); }
                        else { x64_load_idx32_sx64_d(a, dst, R12, breg, d); }
                        if bown && breg != dst { vs_free_reg(vs, breg); }
                        let lub = vs_load_ubound(nop);
                        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: lub > 0, ubound: lub, .. });
                        return true, ip + (if fuse_sx { 3 } else { 2 });
                    }
                    if had_boff && can_fold {
                        let dst = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                        let d = eff as! i32;
                        if fuse_sx { x64_load_idx32_sx64_d(a, dst, R12, breg, d); }
                        else if nop == 0x28 || nop == 0x2A || nop == 0x35 { x64_load_idx32_d(a, dst, R12, breg, d); }
                        else if nop == 0x29 || nop == 0x2B { x64_load_idx64_d(a, dst, R12, breg, d); }
                        else if nop == 0x2C { x64_load_idx8_sx_d(a, false, dst, R12, breg, d); }
                        else if nop == 0x2D || nop == 0x31 { x64_load_idx8_zx_d(a, dst, R12, breg, d); }
                        else if nop == 0x2E { x64_load_idx16_sx_d(a, false, dst, R12, breg, d); }
                        else if nop == 0x2F || nop == 0x33 { x64_load_idx16_zx_d(a, dst, R12, breg, d); }
                        else if nop == 0x30 { x64_load_idx8_sx_d(a, true, dst, R12, breg, d); }
                        else if nop == 0x32 { x64_load_idx16_sx_d(a, true, dst, R12, breg, d); }
                        else { x64_load_idx32_sx64_d(a, dst, R12, breg, d); }
                        if bown && breg != dst { vs_free_reg(vs, breg); }
                        let lub = vs_load_ubound(nop);
                        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: lub > 0, ubound: lub, .. });
                        return true, ip + (if fuse_sx { 3 } else { 2 });
                    }
                    let areg = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                    if rhs.imm != 0 {
                        x64_lea_disp(a, areg, breg, rhs.imm as! i32);
                    } else if areg != breg {
                        x64_mov_rr(a, true, areg, breg);
                    }
                    if !had_boff {
                        vs_emit_fast_bounds(a, vs, offsets, true, loff, lw, areg, 0, ctx.traps.bounds);
                        vs_boff_record(vs, lhs.local_idx, rhs.imm, sum);
                    }
                    let d = loff as! i32;
                    if fuse_sx { x64_load_idx32_sx64_d(a, areg, R12, areg, d); }
                    else if nop == 0x28 || nop == 0x2A || nop == 0x35 { x64_load_idx32_d(a, areg, R12, areg, d); }
                    else if nop == 0x29 || nop == 0x2B { x64_load_idx64_d(a, areg, R12, areg, d); }
                    else if nop == 0x2C { x64_load_idx8_sx_d(a, false, areg, R12, areg, d); }
                    else if nop == 0x2D || nop == 0x31 { x64_load_idx8_zx_d(a, areg, R12, areg, d); }
                    else if nop == 0x2E { x64_load_idx16_sx_d(a, false, areg, R12, areg, d); }
                    else if nop == 0x2F || nop == 0x33 { x64_load_idx16_zx_d(a, areg, R12, areg, d); }
                    else if nop == 0x30 { x64_load_idx8_sx_d(a, true, areg, R12, areg, d); }
                    else if nop == 0x32 { x64_load_idx16_sx_d(a, true, areg, R12, areg, d); }
                    else { x64_load_idx32_sx64_d(a, areg, R12, areg, d); }
                    if bown && breg != areg { vs_free_reg(vs, breg); }
                    let lub = vs_load_ubound(nop);
                    vs.stack.push(VVal { kind: VK_REG, reg: areg, zext32: lub > 0, ubound: lub, .. });
                    return true, ip + (if fuse_sx { 3 } else { 2 });
                }
            }
            if nop == 0xFD00 && next.b == 0 {
                let loff = next.u64_val;
                if loff <= 0x7FFFFFFF && loff + 16 <= 0x7FFFFFFF {
                    let sum = loff + 16;
                    let cf_v128 = !(ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xFD1D && m.insns[ip + 2].a == 0);
                    let g64_v = a.implicit_guards64 && cf_v128 && loff <= MEM64_GUARD_TAIL && 16 <= MEM64_GUARD_TAIL - loff;
                    let had_boff = (g64_v && vs_boff_guarded(vs, lhs.local_idx, rhs.imm, sum))
                        || vs_boff_find(vs, lhs.local_idx, rhs.imm) >= (if g64_v { 1 } else { sum });
                    let eff = (rhs.imm as! i64) + (loff as i64);
                    let lane_disp = if ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xFD1D {
                        8 * (m.insns[ip + 2].a as i64)
                    } else { 0 };
                    let can_fold = eff >= -2147483648 && eff + lane_disp <= 2147483647;
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                    var lreg: u8 = breg;
                    var lown = bown;
                    var ld: i32 = 0;
                    if lhs_bounded && rhs.imm + loff <= 0x7FFFFFFF && rhs.imm + sum <= 0x7FFFFFFF {
                        let tot = rhs.imm + sum;
                        let g64_vtot = a.implicit_guards64 && cf_v128 && tot <= MEM64_GUARD_TAIL;
                        if !g64_vtot && vs.bound_val[lhs.local_idx] < tot && !had_boff {
                            vs_emit_fast_bounds(a, vs, offsets, true, rhs.imm + loff, 16, breg, 0, ctx.traps.bounds, cf_v128);
                        }
                        vs_bound_record(vs, lhs.local_idx, tot);
                        ld = (rhs.imm + loff) as! i32;
                    } else if had_boff && can_fold {
                        ld = eff as! i32;
                    } else {
                        let areg = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                        if rhs.imm != 0 { x64_lea_disp(a, areg, breg, rhs.imm as! i32); }
                        else if areg != breg { x64_mov_rr(a, true, areg, breg); }
                        if bown && breg != areg { vs_free_reg(vs, breg); }
                        if !had_boff {
                            vs_emit_fast_bounds(a, vs, offsets, true, loff, 16, areg, 0, ctx.traps.bounds, cf_v128);
                            vs_boff_record(vs, lhs.local_idx, rhs.imm, sum);
                        }
                        lreg = areg;
                        lown = true;
                        ld = loff as! i32;
                    }
                    if ip + 2 < ins_end {
                        let n2 = m.insns[ip + 2];
                        if n2.opcode == 0xFD1D {
                            let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lreg, lown);
                            x64_load_idx64_d(a, dst, R12, lreg, ld + (n2.a as! i32) * 8);
                            if lown && lreg != dst { vs_free_reg(vs, lreg); }
                            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                            return true, ip + 3;
                        }
                        if (n2.opcode == 0x21 || n2.opcode == 0x22)
                            && vs_is_v128_local(offsets, n2.a) && !vs.local_forward[n2.a] {
                            let il2 = vs_insn_live(vs, ip + 2);
                            let tidx = n2.a;
                            if (il2 & IL_DEAD_DEF) == 0 {
                                if vs.stack.len > 0 { vs_detach_vlocal(a, vs, offsets, tidx); }
                                vs_vpair_kill_if(vs, tidx);
                                let txr = vs.vlocal_reg[tidx];
                                if txr >= 0 {
                                    x64_movdqu_idx_d(a, txr as! u8, R12, lreg, ld);
                                    if lown { vs_free_reg(vs, lreg); }
                                    if n2.opcode == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: tidx, .. }); }
                                    return true, ip + 3;
                                } else if vs.vcache_count > 0 {
                                    let cx = vs_vcache_alloc(a, vs, offsets, tidx, (il2 & IL_BB_ONLY) != 0);
                                    x64_movdqu_idx_d(a, cx, R12, lreg, ld);
                                    if lown { vs_free_reg(vs, lreg); }
                                    if n2.opcode == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: tidx, .. }); }
                                    return true, ip + 3;
                                }
                            }
                        }
                    }
                    let dst_x = vs_alloc_xmm(a, vs, offsets);
                    x64_movdqu_idx_d(a, dst_x, R12, lreg, ld);
                    if lown { vs_free_reg(vs, lreg); }
                    vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
                    return true, ip + 2;
                }
            }
            if nop == 0x22 && vs_is_scalar_local(offsets, next.a) && ip + 2 < ins_end {
                let n2 = m.insns[ip + 2];
                if n2.opcode == 0x29 && n2.b == 0 && n2.u64_val <= 0x7FFFFFFF && n2.u64_val + 8 <= 0x7FFFFFFF {
                    // `local.get param; i64.const C; i64.add; local.tee tmp; i64.load off` (slice header read!)
                    if cs {
                        let vnip = vs_try_view(a, vs, m, ip, ctx, cs, lhs, rhs.imm as! i32);
                        if vnip >= 0 { return true, vnip; }
                    }
                    let tidx = next.a;
                    let il_t = vs_insn_live(vs, ip + 1);
                    let dead_t = (il_t & IL_DEAD_DEF) != 0;
                    let loff = n2.u64_val;
                    let sum = loff + 8;
                    let g64_t = a.implicit_guards64 && loff <= MEM64_GUARD_TAIL && 8 <= MEM64_GUARD_TAIL - loff;
                    let lhs_subsumes = lhs_bounded && ((g64_t && rhs.imm + sum <= MEM64_GUARD_TAIL)
                        || (rhs.imm + sum <= 0x7FFFFFFF && vs.bound_val[lhs.local_idx] >= rhs.imm + sum));
                    let had_boff = lhs_subsumes || (g64_t && vs_boff_guarded(vs, lhs.local_idx, rhs.imm, sum)) || vs_boff_find(vs, lhs.local_idx, rhs.imm) >= (if g64_t { 1 } else { sum });
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                    if !dead_t {
                        if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, tidx); }
                        vs_gpcache_kill_local(vs, tidx);
                        vs_bound_kill(vs, tidx);
                    }
                    let tlr = if dead_t { -1 } else { vs.local_reg[tidx] };
                    var areg: u8 = 0;
                    var aown = false;
                    if tlr >= 0 {
                        areg = tlr as! u8;
                        x64_lea_disp(a, areg, breg, rhs.imm as! i32);
                        if bown { vs_free_reg(vs, breg); }
                    } else {
                        areg = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                        aown = true;
                        x64_lea_disp(a, areg, breg, rhs.imm as! i32);
                        if bown && breg != areg { vs_free_reg(vs, breg); }
                        if !dead_t {
                            if (il_t & IL_BB_ONLY) != 0 {
                                vs_gpcache_set(a, vs, offsets, areg, tidx, true);
                            } else {
                                x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, tidx), areg);
                                vs_gpcache_set(a, vs, offsets, areg, tidx);
                            }
                        }
                    }
                    if !had_boff {
                        vs_emit_fast_bounds(a, vs, offsets, true, loff, 8, areg, 0, ctx.traps.bounds);
                        if dead_t || tidx != lhs.local_idx {
                            vs_boff_record(vs, lhs.local_idx, rhs.imm, sum);
                            if lhs_bounded && rhs.imm + sum <= 0x7FFFFFFF {
                                vs_bound_record(vs, lhs.local_idx, rhs.imm + sum);
                            }
                        }
                    }
                    if !dead_t { vs_bound_record(vs, tidx, sum); }
                    let dst = if !dead_t && tlr < 0 && aown && (il_t & IL_BB_ONLY) != 0 && vs_find_free_reg(vs, vs_reg_bit(areg)) >= 0 {
                        vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg))
                    } else {
                        vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown)
                    };
                    x64_load_idx64_d(a, dst, R12, areg, loff as! i32);
                    if aown && areg != dst { vs_free_reg(vs, areg); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 3;
                }
            }
        }


    return false, ip;
}

fn vs_step_alu_add_idx_load(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ctx: const VsStepCtx&,
    lhs: const VVal&,
    rhs: const VVal&,
) -> bool, i64 {
    let op: u16 = 0x7C;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
        // Fold static/bounded `const_base + bounded_idx` or `gslack_base + bounded_idx` into a single zero-check GP load!
        if op == 0x7C && ctx.memory64 && !ctx.spectre && !vs.in_hr && ip + 1 < ins_end {
            let next = m.insns[ip + 1];
            let nop = next.opcode;
            if vs_is_gp_load(nop) && next.b == 0 && next.u64_val <= 0x7FFFFFFF {
                let lw = vs_scalar_load_width(nop);
                let loff = next.u64_val;
                // Case 1: const_base + bounded_idx (either operand order) -> single `[R12 + idx + eff_base]`!
                let imm_lhs = lhs.kind == VK_IMM && rhs.kind == VK_REG && rhs.ubound > 0;
                let imm_rhs = rhs.kind == VK_IMM && lhs.kind == VK_REG && lhs.ubound > 0;
                if imm_lhs || imm_rhs {
                    let base_imm = if imm_lhs { lhs.imm } else { rhs.imm };
                    let idx_v = if imm_lhs { rhs } else { lhs };
                    if base_imm <= 0x7FFFFFFF && base_imm + loff <= 0x7FFFFFFF {
                        let eff_base = base_imm + loff;
                        let max_end: u64 = eff_base + (idx_v.ubound as u64) + lw;
                        if max_end >= eff_base && (max_end <= vs.min_mem0_bytes || (a.implicit_guards64 && max_end <= MEM64_GUARD_TAIL))
                            && idx_v.reg != RSP && idx_v.reg != R12 {
                            let fuse_sx = nop == 0x28 && ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xAC;
                            let dst = vs_alloc_dst_or_reuse(a, vs, offsets, idx_v.reg, true);
                            vs_emit_gp_load_idx_d(a, nop, fuse_sx, dst, R12, idx_v.reg, eff_base as! i32, 0);
                            if idx_v.reg != dst { vs_free_reg(vs, idx_v.reg); }
                            let is_z32 = !fuse_sx && (nop == 0x28 || nop == 0x2C || nop == 0x2D || nop == 0x2E || nop == 0x2F || nop == 0x31 || nop == 0x33 || nop == 0x35);
                            let lub = vs_load_ubound(nop);
                            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: is_z32 || lub > 0, ubound: lub, .. });
                            return true, ip + (if fuse_sx { 3 } else { 2 });
                        }
                    }
                }
                // Case 2: gslack_base + bounded_idx (either operand order, implicit_guards64) -> `lea` + zero-check load!
                let loc_lhs = a.implicit_guards64 && lhs.kind == VK_LOCAL && rhs.kind == VK_REG && rhs.ubound > 0;
                let loc_rhs = a.implicit_guards64 && rhs.kind == VK_LOCAL && lhs.kind == VK_REG && lhs.ubound > 0;
                if loc_lhs || loc_rhs {
                    let base_v = if loc_lhs { lhs } else { rhs };
                    let idx_v = if loc_lhs { rhs } else { lhs };
                    let bs = vs_gslack_get(vs, base_v.local_idx);
                    if bs >= 0 {
                        let max_off: u64 = (bs as u64) + (idx_v.ubound as u64) + loff + lw;
                        if max_off <= MEM64_GUARD_TAIL {
                            let breg, bown = vs_vval_to_readonly(a, vs, offsets, base_v, true, vs_reg_bit(idx_v.reg));
                            let fuse_sx = nop == 0x28 && ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xAC;
                            let dst = vs_alloc_dst_or_reuse(a, vs, offsets, idx_v.reg, true);
                            x64_lea_sib_w(a, true, dst, breg, idx_v.reg);
                            vs_emit_gp_load_idx_d(a, nop, fuse_sx, dst, R12, dst, loff as! i32, 0);
                            if bown && breg != dst { vs_free_reg(vs, breg); }
                            if idx_v.reg != dst { vs_free_reg(vs, idx_v.reg); }
                            let is_z32 = !fuse_sx && (nop == 0x28 || nop == 0x2C || nop == 0x2D || nop == 0x2E || nop == 0x2F || nop == 0x31 || nop == 0x33 || nop == 0x35);
                            let lub = vs_load_ubound(nop);
                            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: is_z32 || lub > 0, ubound: lub, .. });
                            return true, ip + (if fuse_sx { 3 } else { 2 });
                        }
                    }
                }
            }
        }

    return false, ip;
}

fn vs_step_alu_other(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cs: ColdStubPool&?,
    w64: bool,
    k: u16,
    lhs: const VVal&,
    rhs: const VVal&,
) -> bool, i64 {
    let insns = m.insns[..];
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
        // Rotate idiom peephole: `(x >> C) | (x << (W - C))` or `(x << C) | (x >> (W - C))` -> `rorx`/`ror`!
        // Handles direct 4-insn, Goose's 5-insn wrapped-const (`i64.const c2; i32.wrap_i64`),
        // and 6-insn masked-shift (`const c2; const 31|63; and; sh; or|xor`) forms.
        if (k == 10 || k == 12) && lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && ip + 4 < ins_end {
            let mask_w: u64 = if w64 { 63 } else { 31 };
            let c1 = rhs.imm & mask_w;
            if c1 != 0 {
                let want_op: u16 = if k == 12 { (if w64 { 0x86 } else { 0x74 }) } else { (if w64 { 0x88 } else { 0x76 }) };
                let const_op: u16 = if w64 { 0x42 } else { 0x41 };
                let and_op: u16 = if w64 { 0x83 } else { 0x71 };
                let or_op: u16 = if w64 { 0x84 } else { 0x72 };
                let xor_op: u16 = if w64 { 0x85 } else { 0x73 };
                let i1 = insns[ip + 1];
                let i2 = insns[ip + 2];
                let i3 = insns[ip + 3];
                let i4 = insns[ip + 4];
                var rot_adv: i64 = 0;
                var c2_raw: u64 = 0;
                if i1.opcode == 0x20 && i1.a == lhs.local_idx {
                    if i2.opcode == const_op {
                        c2_raw = if w64 { i2.u64_val } else { i2.a as u64 };
                        if i3.opcode == want_op && (i4.opcode == or_op || i4.opcode == xor_op) {
                            rot_adv = 5;
                        } else if ip + 6 < ins_end && i3.opcode == const_op && i4.opcode == and_op
                            && insns[ip + 5].opcode == want_op
                            && (insns[ip + 6].opcode == or_op || insns[ip + 6].opcode == xor_op) {
                            let mv = if w64 { i3.u64_val } else { i3.a as u64 };
                            if mv == mask_w { rot_adv = 7; }
                        }
                    } else if !w64 && i2.opcode == 0x42 && i3.opcode == 0xA7 && ip + 5 < ins_end {
                        c2_raw = i2.u64_val;
                        if i4.opcode == want_op && (insns[ip + 5].opcode == or_op || insns[ip + 5].opcode == xor_op) {
                            rot_adv = 6;
                        }
                    }
                }
                if rot_adv != 0 {
                    let c2 = c2_raw & mask_w;
                    let width_w: u64 = if w64 { 64 } else { 32 };
                    if c1 + c2 == width_w {
                        let rcnt: u8 = (if k == 12 { c1 } else { width_w - c1 }) as! u8;
                        if a.isa >= 3 {
                            let sreg, sown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            let dreg = if sown { sreg } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(sreg)) };
                            if sown { vs_gpcache_evict_reg(a, vs, offsets, dreg); }
                            x64_vex_rrr(a, 3, 3, w64, 0xF0, dreg, 0, sreg);
                            a.code.push(rcnt);
                            vs.stack.push(VVal { kind: VK_REG, is64: w64, reg: dreg, .. });
                        } else {
                            let dreg = vs_vval_to_writable(a, vs, offsets, lhs, w64);
                            x64_shift_imm(a, w64, 1, dreg, rcnt);
                            vs.stack.push(VVal { kind: VK_REG, is64: w64, reg: dreg, .. });
                        }
                        return true, ip + rot_adv;
                    }
                }
            }
        }


        // mul (with scaled-index LEA fusion, *3/*5/*9 LEA, power-of-two shift, and zero-copy 3-operand imul-imm!)
        if k == 2 {
            if rhs.kind == VK_IMM {
                let v = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
                let sh = vs_power_of_two(v);
                // Fused `base + (idx * 2|4|8)` -> single-instruction `lea (%base, %idx, 2|4|8), %dst`!
                if sh >= 1 && sh <= 3 && ip + 1 < ins_end
                    && insns[ip + 1].opcode == (if w64 { 0x7C } else { 0x6A })
                    && vs.stack.len >= 1 && lhs.kind != VK_IMM && vs.stack[vs.stack.len - 1].kind != VK_IMM {
                    let base = vs.stack.pop();
                    let pr_s, plid_s, ptee_s = vs_peek_pinned_dest(vs, m, ip + 2, ins_end, offsets);
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, base, w64);
                    let bm = vs_reg_bit(breg);
                    let ireg, iown = vs_vval_to_readonly(a, vs, offsets, lhs, w64, if bown { bm } else { 0 });
                    let im = vs_reg_bit(ireg);
                    if pr_s >= 0 {
                        let dr = pr_s as! u8;
                        x64_lea_sib_scale_w(a, w64, dr, breg, ireg, sh as! u8);
                        if bown { vs_free_reg(vs, breg); }
                        if iown && ireg != breg { vs_free_reg(vs, ireg); }
                        vs_bound_kill(vs, plid_s);
                        if ptee_s { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_s, .. }); }
                        return true, ip + 3;
                    }
                    var dst: u8 = 0;
                    if bown && vs.gp_cache[breg] < 0 {
                        dst = breg;
                    } else if iown && vs.gp_cache[ireg] < 0 {
                        dst = ireg;
                    } else {
                        dst = vs_alloc_reg(a, vs, offsets, bm | im);
                    }
                    x64_lea_sib_scale_w(a, w64, dst, breg, ireg, sh as! u8);
                    if bown && breg != dst { vs_free_reg(vs, breg); }
                    if iown && ireg != dst && ireg != breg { vs_free_reg(vs, ireg); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
                    return true, ip + 2;
                }
                if v == 3 || v == 5 || v == 9 {
                    let scale: u8 = if v == 3 { 1 } else if v == 5 { 2 } else { 3 };
                    let sr, sown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    let dst = if sown && vs.gp_cache[sr] < 0 { sr } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr)) };
                    x64_lea_sib_scale_w(a, w64, dst, sr, sr, scale);
                    if sown && sr != dst { vs_free_reg(vs, sr); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
                    return true, ip + 1;
                }
                if sh < 0 && (!w64 || vs_fits_i32(v)) {
                    let sr, sown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    let dst = if sown && vs.gp_cache[sr] < 0 { sr } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr)) };
                    if w64 { x64_imul_rri(a, true, dst, sr, v as! i32); }
                    else { x64_mul_i32_const(a, dst, sr, v as u32, sr); }
                    if sown && sr != dst { vs_free_reg(vs, sr); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
                    return true, ip + 1;
                }
            }
            let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, rm);
            var mul_noop = false;
            if rhs.kind == VK_IMM {
                let v = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
                let sh = vs_power_of_two(v);
                if sh == 0 {
                    mul_noop = true;
                } else if sh > 0 {
                    x64_shift_imm(a, w64, 4, dst, sh as! u8);
                } else {
                    let tr = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
                    x64_mov_ri_opt(a, w64, tr, v);
                    x64_imul_rr(a, w64, dst, tr);
                    vs_free_reg(vs, tr);
                }
            } else {
                let rr, rown = vs_vval_to_readonly(a, vs, offsets, rhs, w64, vs_reg_bit(dst));
                x64_imul_rr(a, w64, dst, rr);
                if rown { vs_free_reg(vs, rr); }
            }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64 && (!mul_noop || lhs.kind != VK_REG || lhs.zext32), .. });
            return true, ip + 1;
        }

        // Constant unsigned division and remainder. Zero still traps below.
        if (k == 4 || k == 6) && rhs.kind == VK_IMM {
            let v = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
            let sh = vs_power_of_two(v);
            if sh >= 0 {
                let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64);
                let div_noop = k == 4 && sh == 0;
                if k == 4 {
                    if sh > 0 { x64_shift_imm(a, w64, 5, dst, sh as! u8); }
                } else {
                    let mask = v - 1;
                    if !w64 || vs_fits_i32(mask) {
                        x64_alu_ri(a, w64, 4, dst, mask as! i32);
                    } else {
                        let tr = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
                        x64_mov_ri_opt(a, w64, tr, mask);
                        x64_and_rr(a, w64, dst, tr);
                        vs_free_reg(vs, tr);
                    }
                }
                vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64 && (!div_noop || lhs.kind != VK_REG || lhs.zext32), .. });
                return true, ip + 1;
            }
            if !w64 && v != 0 {
                let num = vs_vval_to_writable(a, vs, offsets, lhs, false);
                // A wrap or a register result may still carry high bits.
                if lhs.kind == VK_REG && !lhs.zext32 && num == lhs.reg { x64_mov_rr(a, false, num, num); }
                let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(num));
                x64_div_rem_u32_const(a, num, tmp, v, k == 6);
                vs_free_reg(vs, tmp);
                vs.stack.push(VVal { kind: VK_REG, reg: num, zext32: true, .. });
                return true, ip + 1;
            }
        }

        // shifts / rotates (k = 10..14)
        if k >= 10 {
            let sub: u8 = if k == 10 { 4 } else if k == 11 { 7 } else if k == 12 { 5 } else if k == 13 { 0 } else { 1 };
            if rhs.kind == VK_IMM {
                let sh = (rhs.imm & (if w64 { 63 } else { 31 })) as! u8;
                // Fused `(x >>_s/u 48|32) cmp C` -> `cmp word/dword [rbp+disp+6|4], imm` or BMI2 `rorx + cmp r16/r32, imm`!
                if w64 && (k == 11 || k == 12) && (sh == 48 || sh == 32)
                    && lhs.kind != VK_IMM && ip + 2 < ins_end
                    && insns[ip + 1].opcode == 0x42 {
                    let cop = insns[ip + 2].opcode;
                    if cop >= 0x51 && cop <= 0x5A {
                        let c = insns[ip + 1].u64_val;
                        var sh_ok = false;
                        var sh_cc: u8 = ctx.cc_table[cop - 0x51];
                        if k == 11 {
                            if cop == 0x51 || cop == 0x52 || cop == 0x53 || cop == 0x55 || cop == 0x57 || cop == 0x59 {
                                if sh == 48 {
                                    let ci = c as! i64;
                                    sh_ok = ci >= -32768 && ci <= 32767;
                                } else {
                                    sh_ok = vs_fits_i32(c);
                                }
                            }
                        } else {
                            sh_ok = if sh == 48 { c <= 65535 } else { c <= 0xFFFFFFFF };
                            if cop == 0x53 { sh_cc = CC_B; }
                            else if cop == 0x55 { sh_cc = CC_A; }
                            else if cop == 0x57 { sh_cc = CC_BE; }
                            else if cop == 0x59 { sh_cc = CC_AE; }
                        }
                        if sh_ok {
                            let is_mem_lhs = lhs.kind == VK_LOCAL && vs.local_reg[lhs.local_idx] < 0
                                && vs_gpcache_find(vs, lhs.local_idx) < 0 && vs_gpconst_find(vs, lhs.local_idx) < 0;
                            if is_mem_lhs || a.isa >= 3 {
                                return true, vs_finish_shift_cmp(a, vs, m, ip + 2, ins_end, offsets, blocks, ctx.traps, ctx.memory64, ctx.spectre, ctx.func_lbls, cs, ctx.fast_lbls, sh_cc, lhs, sh, c, is_mem_lhs);
                            }
                        }
                    }
                }
                // Fused static-table `const_base + (bounded_idx << 1|2|3)` + GP load -> single `[R12 + idx*scale + disp32]`!
                if w64 && ctx.memory64 && !ctx.spectre && !vs.in_hr && k == 10 && sh >= 1 && sh <= 3
                    && lhs.kind == VK_REG && lhs.ubound > 0 && lhs.reg != RSP && lhs.reg != R12 {
                    // Pattern A: `const_base` on stack; `(idx << sh); i64.add; load`
                    if ip + 2 < ins_end && insns[ip + 1].opcode == 0x7C
                        && vs.stack.len >= 1 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
                        let next = insns[ip + 2];
                        let nop = next.opcode;
                        if vs_is_gp_load(nop) && next.b == 0 && next.u64_val <= 0x7FFFFFFF {
                            let base_imm = vs.stack[vs.stack.len - 1].imm;
                            let lw = vs_scalar_load_width(nop);
                            let loff = next.u64_val;
                            if base_imm <= 0x7FFFFFFF && base_imm + loff <= 0x7FFFFFFF {
                                let eff_base = base_imm + loff;
                                let max_idx: u64 = (lhs.ubound as u64) << (sh as u64);
                                let max_end: u64 = eff_base + max_idx + lw;
                                if max_end >= eff_base && (max_end <= vs.min_mem0_bytes || (a.implicit_guards64 && max_end <= MEM64_GUARD_TAIL)) {
                                    let _ = vs.stack.pop();
                                    let fuse_sx = nop == 0x28 && ip + 3 < ins_end && insns[ip + 3].opcode == 0xAC;
                                    let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lhs.reg, true);
                                    vs_emit_gp_load_idx_d(a, nop, fuse_sx, dst, R12, lhs.reg, eff_base as! i32, sh);
                                    if lhs.reg != dst { vs_free_reg(vs, lhs.reg); }
                                    let is_z32 = !fuse_sx && (nop == 0x28 || nop == 0x2C || nop == 0x2D || nop == 0x2E || nop == 0x2F || nop == 0x31 || nop == 0x33 || nop == 0x35);
                                    let lub = vs_load_ubound(nop);
                                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: is_z32 || lub > 0, ubound: lub, .. });
                                    return true, ip + (if fuse_sx { 4 } else { 3 });
                                }
                            }
                        }
                    }
                    // Pattern B: `(idx << sh); i64.const base; i64.add; load`
                    if ip + 3 < ins_end && insns[ip + 1].opcode == 0x42 && insns[ip + 2].opcode == 0x7C {
                        let next = insns[ip + 3];
                        let nop = next.opcode;
                        if vs_is_gp_load(nop) && next.b == 0 && next.u64_val <= 0x7FFFFFFF {
                            let base_imm = insns[ip + 1].u64_val;
                            let lw = vs_scalar_load_width(nop);
                            let loff = next.u64_val;
                            if base_imm <= 0x7FFFFFFF && base_imm + loff <= 0x7FFFFFFF {
                                let eff_base = base_imm + loff;
                                let max_idx: u64 = (lhs.ubound as u64) << (sh as u64);
                                let max_end: u64 = eff_base + max_idx + lw;
                                if max_end >= eff_base && (max_end <= vs.min_mem0_bytes || (a.implicit_guards64 && max_end <= MEM64_GUARD_TAIL)) {
                                    let fuse_sx = nop == 0x28 && ip + 4 < ins_end && insns[ip + 4].opcode == 0xAC;
                                    let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lhs.reg, true);
                                    vs_emit_gp_load_idx_d(a, nop, fuse_sx, dst, R12, lhs.reg, eff_base as! i32, sh);
                                    if lhs.reg != dst { vs_free_reg(vs, lhs.reg); }
                                    let is_z32 = !fuse_sx && (nop == 0x28 || nop == 0x2C || nop == 0x2D || nop == 0x2E || nop == 0x2F || nop == 0x31 || nop == 0x33 || nop == 0x35);
                                    let lub = vs_load_ubound(nop);
                                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: is_z32 || lub > 0, ubound: lub, .. });
                                    return true, ip + (if fuse_sx { 5 } else { 4 });
                                }
                            }
                        }
                    }
                    // Pattern C: `gslack_base` on stack; `(idx << sh); i64.add; load` (implicit_guards64) -> `lea` + zero-check load!
                    if a.implicit_guards64 && ip + 2 < ins_end && insns[ip + 1].opcode == 0x7C
                        && vs.stack.len >= 1 && vs.stack[vs.stack.len - 1].kind == VK_LOCAL {
                        let base_v = vs.stack[vs.stack.len - 1];
                        let bs = vs_gslack_get(vs, base_v.local_idx);
                        let next = insns[ip + 2];
                        let nop = next.opcode;
                        if bs >= 0 && vs_is_gp_load(nop) && next.b == 0 && next.u64_val <= 0x7FFFFFFF {
                            let lw = vs_scalar_load_width(nop);
                            let loff = next.u64_val;
                            let max_off: u64 = (bs as u64) + ((lhs.ubound as u64) << (sh as u64)) + loff + lw;
                            if max_off <= MEM64_GUARD_TAIL {
                                let _ = vs.stack.pop();
                                let breg, bown = vs_vval_to_readonly(a, vs, offsets, base_v, true, vs_reg_bit(lhs.reg));
                                let fuse_sx = nop == 0x28 && ip + 3 < ins_end && insns[ip + 3].opcode == 0xAC;
                                let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lhs.reg, true);
                                x64_lea_sib_scale_w(a, true, dst, breg, lhs.reg, sh);
                                vs_emit_gp_load_idx_d(a, nop, fuse_sx, dst, R12, dst, loff as! i32, 0);
                                if bown && breg != dst { vs_free_reg(vs, breg); }
                                if lhs.reg != dst { vs_free_reg(vs, lhs.reg); }
                                let is_z32 = !fuse_sx && (nop == 0x28 || nop == 0x2C || nop == 0x2D || nop == 0x2E || nop == 0x2F || nop == 0x31 || nop == 0x33 || nop == 0x35);
                                let lub = vs_load_ubound(nop);
                                vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: is_z32 || lub > 0, ubound: lub, .. });
                                return true, ip + (if fuse_sx { 4 } else { 3 });
                            }
                        }
                    }
                }
                // Fused `base + (idx << 1|2|3)` -> single-instruction `lea (%base, %idx, 2|4|8), %dst`!
                if k == 10 && sh >= 1 && sh <= 3 && ip + 1 < ins_end
                    && insns[ip + 1].opcode == (if w64 { 0x7C } else { 0x6A })
                    && vs.stack.len >= 1 && lhs.kind != VK_IMM && vs.stack[vs.stack.len - 1].kind != VK_IMM {
                    let base = vs.stack.pop();
                    let pr_s, plid_s, ptee_s = vs_peek_pinned_dest(vs, m, ip + 2, ins_end, offsets);
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, base, w64);
                    let bm = vs_reg_bit(breg);
                    let ireg, iown = vs_vval_to_readonly(a, vs, offsets, lhs, w64, if bown { bm } else { 0 });
                    let im = vs_reg_bit(ireg);
                    if pr_s >= 0 {
                        let dr = pr_s as! u8;
                        x64_lea_sib_scale_w(a, w64, dr, breg, ireg, sh);
                        if bown { vs_free_reg(vs, breg); }
                        if iown && ireg != breg { vs_free_reg(vs, ireg); }
                        vs_bound_kill(vs, plid_s);
                        if ptee_s { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_s, .. }); }
                        return true, ip + 3;
                    }
                    var dst: u8 = 0;
                    if bown && vs.gp_cache[breg] < 0 {
                        dst = breg;
                    } else if iown && vs.gp_cache[ireg] < 0 {
                        dst = ireg;
                    } else {
                        dst = vs_alloc_reg(a, vs, offsets, bm | im);
                    }
                    x64_lea_sib_scale_w(a, w64, dst, breg, ireg, sh);
                    if bown && breg != dst { vs_free_reg(vs, breg); }
                    if iown && ireg != dst && ireg != breg { vs_free_reg(vs, ireg); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
                    return true, ip + 2;
                }
                var pr_sh: i8 = -1; var plid_sh: u32 = 0; var ptee_sh = false;
                if vs_can_peek_pinned(vs, m, ip + 1, ins_end) {
                    let p0, p1, p2 = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
                    pr_sh = p0; plid_sh = p1; ptee_sh = p2;
                }
                if pr_sh >= 0 {
                    let dr = pr_sh as! u8;
                    if lhs.kind == VK_REG {
                        if lhs.reg != dr || (!w64 && sh == 0 && !lhs.zext32) { x64_mov_rr(a, w64, dr, lhs.reg); }
                        vs_free_reg(vs, lhs.reg);
                    } else if lhs.kind == VK_LOCAL {
                        let slr = vs.local_reg[lhs.local_idx];
                        if slr >= 0 {
                            if (slr as! u8) != dr { x64_mov_rr(a, w64, dr, slr as! u8); }
                        } else {
                            let cr = vs_gpcache_find(vs, lhs.local_idx, 0);
                            if cr >= 0 { x64_mov_rr(a, w64, dr, cr as! u8); }
                            else { x64_mov_rm(a, w64 && !vs.local_is_32[lhs.local_idx], dr, RBP, vs_ldisp(vs, offsets, lhs.local_idx)); }
                        }
                    } else {
                        x64_mov_ri_opt(a, w64, dr, lhs.imm);
                    }
                    if a.isa >= 3 && k >= 13 && sh != 0 {
                        x64_vex_rrr(a, 3, 3, w64, 0xf0, dr, 0, dr);
                        a.code.push(if sub == 1 { sh } else if w64 { 64 - sh } else { 32 - sh });
                    } else if sh != 0 { x64_shift_imm(a, w64, sub, dr, sh); }
                    vs_bound_kill(vs, plid_sh);
                    if ptee_sh { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_sh, .. }); }
                    return true, ip + 2;
                }
                let ub = vs_shift_ubound(k, w64, lhs, sh);
                let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64);
                if a.isa >= 3 && k >= 13 && sh != 0 {
                    x64_vex_rrr(a,3,3,w64,0xf0,dst,0,dst); // rorx
                    a.code.push(if sub == 1 { sh } else if w64 { 64-sh } else { 32-sh });
                } else if sh != 0 { x64_shift_imm(a, w64, sub, dst, sh); }
                let z32 = (!w64 && (sh != 0 || lhs.kind != VK_REG || lhs.zext32))
                    || (w64 && k == 12 && sh >= 32) || ub > 0;
                vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: z32, ubound: ub, .. });
                return true, ip + 1;
            }
            if a.isa >= 3 && k <= 12 {
                let dst = vs_vval_to_writable(a,vs,offsets,lhs,w64,rm);
                let count, owned = vs_vval_to_readonly(a,vs,offsets,rhs,w64,vs_reg_bit(dst));
                x64_bmi_shift(a,w64,sub,dst,count);
                if owned { vs_free_reg(vs,count); }
                vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
                return true, ip + 1;
            }
            // Legacy variable shifts and rotates require the count in CL.
            vs_evict_reg(a, vs, offsets, RCX, rm | (if lhs.kind == VK_REG { vs_reg_bit(lhs.reg) } else { 0 }));
            var dst: u8 = 0;
            if lhs.kind == VK_REG && lhs.reg == RCX {
                dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(RCX) | rm);
                x64_mov_rr(a, w64, dst, RCX);
                vs_free_reg(vs, RCX);
            } else {
                dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, vs_reg_bit(RCX) | rm);
            }
            if rhs.kind == VK_REG {
                if rhs.reg != RCX {
                    vs_gpcache_evict_reg(a, vs, offsets, RCX);
                    x64_mov_rr(a, false, RCX, rhs.reg);
                    vs_free_reg(vs, rhs.reg);
                } else {
                    vs_free_reg(vs, RCX);
                }
            } else if rhs.kind == VK_LOCAL {
                let lr = vs.local_reg[rhs.local_idx];
                if lr >= 0 {
                    vs_gpcache_evict_reg(a, vs, offsets, RCX);
                    x64_mov_rr(a, false, RCX, lr as! u8);
                } else {
                    let cr = vs_gpcache_find(vs, rhs.local_idx, 0);
                    if cr >= 0 {
                        if cr != (RCX as i32) {
                            vs_gpcache_evict_reg(a, vs, offsets, RCX);
                            x64_mov_rr(a, false, RCX, cr as! u8);
                        }
                    } else {
                        vs_gpcache_evict_reg(a, vs, offsets, RCX);
                        x64_mov_rm(a, false, RCX, RBP, vs_ldisp(vs, offsets, rhs.local_idx));
                    }
                }
            }
            x64_shift_cl(a, w64, sub, dst);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
            return true, ip + 1;
        }

        // General div/rem (k = 3, 4, 5, 6): uses RAX, RDX, RCX
        let fixed = vs_reg_bit(RAX) | vs_reg_bit(RCX) | vs_reg_bit(RDX);
        // Flush any remaining vstack items using RAX/RCX/RDX cleanly via eviction
        vs_evict_reg(a, vs, offsets, RAX, fixed);
        vs_evict_reg(a, vs, offsets, RCX, fixed);
        vs_evict_reg(a, vs, offsets, RDX, fixed);
        vs_gpcache_evict_reg(a, vs, offsets, RAX);
        vs_gpcache_evict_reg(a, vs, offsets, RCX);
        vs_gpcache_evict_reg(a, vs, offsets, RDX);
        // Load rhs -> RCX, lhs -> RAX without stepping on each other
        let r_in_rax = rhs.kind == VK_REG && rhs.reg == RAX;
        let l_in_rcx = lhs.kind == VK_REG && lhs.reg == RCX;
        if r_in_rax && l_in_rcx {
            x64_mov_rr(a, true, RDX, RAX);
            x64_mov_rr(a, true, RAX, RCX);
            x64_mov_rr(a, true, RCX, RDX);
            vs_free_reg(vs, RAX);
            vs_free_reg(vs, RCX);
        } else if r_in_rax {
            x64_mov_rr(a, true, RCX, RAX);
            vs_free_reg(vs, RAX);
            if lhs.kind == VK_REG {
                x64_mov_rr(a, true, RAX, lhs.reg);
                vs_free_reg(vs, lhs.reg);
            } else if lhs.kind == VK_IMM {
                x64_mov_ri_opt(a, w64, RAX, lhs.imm);
            } else {
                let lr = vs.local_reg[lhs.local_idx];
                if lr >= 0 { x64_mov_rr(a, w64, RAX, lr as! u8); }
                else {
                    let cr = vs_gpcache_find(vs, lhs.local_idx, 0);
                    if cr >= 0 { x64_mov_rr(a, w64, RAX, cr as! u8); }
                    else { x64_mov_rm(a, w64 && !vs.local_is_32[lhs.local_idx], RAX, RBP, vs_ldisp(vs, offsets, lhs.local_idx)); }
                }
            }
        } else {
            // Load lhs -> RAX first (safe unless lhs == RAX already), then rhs -> RCX
            if lhs.kind == VK_REG {
                if lhs.reg != RAX { x64_mov_rr(a, true, RAX, lhs.reg); }
                vs_free_reg(vs, lhs.reg);
            } else if lhs.kind == VK_IMM {
                x64_mov_ri_opt(a, w64, RAX, lhs.imm);
            } else {
                let lr = vs.local_reg[lhs.local_idx];
                if lr >= 0 { x64_mov_rr(a, w64, RAX, lr as! u8); }
                else {
                    let cr = vs_gpcache_find(vs, lhs.local_idx, 0);
                    if cr >= 0 { x64_mov_rr(a, w64, RAX, cr as! u8); }
                    else { x64_mov_rm(a, w64 && !vs.local_is_32[lhs.local_idx], RAX, RBP, vs_ldisp(vs, offsets, lhs.local_idx)); }
                }
            }
            if rhs.kind == VK_REG {
                if rhs.reg != RCX { x64_mov_rr(a, true, RCX, rhs.reg); }
                vs_free_reg(vs, rhs.reg);
            } else if rhs.kind == VK_IMM {
                x64_mov_ri_opt(a, w64, RCX, rhs.imm);
            } else {
                let lr = vs.local_reg[rhs.local_idx];
                if lr >= 0 { x64_mov_rr(a, w64, RCX, lr as! u8); }
                else {
                    let cr = vs_gpcache_find(vs, rhs.local_idx, 0);
                    if cr >= 0 { x64_mov_rr(a, w64, RCX, cr as! u8); }
                    else { x64_mov_rm(a, w64, RCX, RBP, vs_ldisp(vs, offsets, rhs.local_idx)); }
                }
            }
        }
        if k == 3 || k == 5 {
            x64_test_rr(a, w64, RCX, RCX);
            x64_jcc(a, CC_E, ctx.traps.divide);
            let l_go = x64_new_label(a);
            let l_done = x64_new_label(a);
            x64_cmp_ri(a, w64, RCX, -1);
            x64_jcc(a, CC_NE, l_go);
            if w64 { x64_mov_ri64(a, RDX, 0x8000000000000000); }
            else { x64_mov_ri32(a, RDX, 0x80000000); }
            x64_cmp_rr(a, w64, RAX, RDX);
            x64_jcc(a, CC_NE, l_go);
            if k == 3 { x64_jmp(a, ctx.traps.overflow); }
            else { x64_xor_rr(a, false, RAX, RAX); x64_jmp(a, l_done); }
            x64_bind(a, l_go);
            if w64 { x64_cqo(a); } else { x64_cdq(a); }
            x64_idiv(a, w64, RCX);
            if k == 5 { x64_mov_rr(a, w64, RAX, RDX); }
            x64_bind(a, l_done);
        } else {
            x64_test_rr(a, w64, RCX, RCX);
            x64_jcc(a, CC_E, ctx.traps.divide);
            x64_xor_rr(a, false, RDX, RDX);
            x64_div(a, w64, RCX);
            if k == 6 { x64_mov_rr(a, w64, RAX, RDX); }
        }
        vs.live_mask |= vs_reg_bit(RAX);
        vs.stack.push(VVal { kind: VK_REG, reg: RAX, zext32: !w64, .. });
        return true, ip + 1;

}

// Whether a store takes the value on top of the stack as its address, after
// straight code that leaves all locals alone. disp is added to its offset.
fn vs_reaches_store(m: const wdec::Module&, from: i64, end: i64, disp: i64) -> bool {
    var depth: i64 = 0;
    for ip in from..min(end, from + 32) {
        let op = m.insns[ip].opcode;
        if op == 0x20 || op == 0x23 || (op >= 0x41 && op <= 0x44) { depth += 1; continue; }
        if op >= 0x36 && op <= 0x3E {
            return depth == 1 && m.insns[ip].b == 0 && vs_address_fits(m.insns[ip].u64_val, disp);
        }
        if (op >= 0x28 && op <= 0x35) || op == 0x45 || op == 0x50 || (op >= 0x67 && op <= 0x69) || (op >= 0x79 && op <= 0x7B) ||
            (op >= 0x8B && op <= 0x91) || (op >= 0x99 && op <= 0x9F) || (op >= 0xA7 && op <= 0xC4) {
            if depth < 1 { return false; }
            continue;
        }
        if op < 0x46 || op > 0xA6 || depth < 2 { return false; }
        depth -= 1;
    }
    return false;
}

fn vs_address_fits(offset: u64, disp: i64) -> bool {
    return offset <= 0x7FFFFFF0 && (offset as! i64) + disp <= 0x7FFFFFF0;
}

// Without bounds checks, `(x << 0..3) + C` needs no instructions of its own when
// a load or store uses it, since x64 addresses wrap like i64.add does.
fn vs_step_address(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, ip: i64, ctx: const VsStepCtx&,
    k: u16, lhs: const VVal&, rhs: const VVal&) -> bool, i64 {
    if !a.trusted64 || !ctx.memory64 || ctx.spectre || vs.in_hr || rhs.kind != VK_IMM ||
        (lhs.kind != VK_REG && lhs.kind != VK_LOCAL) { return false, ip; }
    var scale: u8 = 0;
    var disp: i64 = 0;
    if k == 10 && rhs.imm >= 1 && rhs.imm <= 3 { scale = rhs.imm as! u8; }
    else if k == 0 && vs_fits_i32(rhs.imm) { disp = rhs.imm as! i64; }
    else { return false, ip; }
    var next = ip + 1;
    while next + 2 < ctx.ins_end && m.insns[next].opcode == 0x42 && m.insns[next + 1].opcode == 0x7C {
        let more = m.insns[next].u64_val;
        if !vs_fits_i32(more) || !vs_fits_i32((disp + (more as! i64)) as! u64) { break; }
        disp += more as! i64;
        next += 2;
    }
    if next >= ctx.ins_end { return false, ip; }
    let op = m.insns[next].opcode;
    let load = op >= 0x28 && op <= 0x35 && m.insns[next].b == 0 && vs_address_fits(m.insns[next].u64_val, disp);
    let access = load || vs_reaches_store(m, next, ctx.ins_end, disp);
    if !access && (scale == 0 || next == ip + 1) { return false, ip; }
    let reg, own = vs_vval_to_readonly(a, vs, ctx.offsets, lhs, true);
    if access {
        vs.stack.push(VVal { kind: VK_ADDRESS, reg: reg, zext32: own, imm: disp as! u64, ubound: scale as u32, .. });
        return true, next;
    }
    let pinned, local, tee = vs_peek_pinned_dest(vs, m, next, ctx.ins_end, ctx.offsets);
    let dst = if pinned >= 0 { pinned as! u8 } else { vs_alloc_dst_or_reuse(a, vs, ctx.offsets, reg, own) };
    x64_lea_scaled(a, dst, reg, scale, disp as! i32);
    if own && dst != reg { vs_free_reg(vs, reg); }
    if pinned < 0 { vs.stack.push(VVal { kind: VK_REG, reg: dst, .. }); return true, next; }
    vs_bound_kill(vs, local);
    if tee { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: local, .. }); }
    return true, next + 1;
}

fn vs_step_alu(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let insns = m.insns[..];
    let op = insns[ip].opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let cs = cold_stubs;
        let w64 = op >= 0x7C;
        let k = if w64 { op - 0x7C } else { op - 0x6A };
        let rhs = vs_pop_raw(a, vs, offsets);
        let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
        let lhs = vs_pop_raw(a, vs, offsets, rm);

        // Compile-time constant folding for pure ops
        if lhs.kind == VK_IMM && rhs.kind == VK_IMM && (k <= 2 || (k >= 7 && k <= 12)) {
            var res: u64 = 0;
            if w64 {
                let x = lhs.imm;
                let y = rhs.imm;
                let sh = (y & 63) as u32;
                if k == 0 { res = x + y; }
                else if k == 1 { res = x - y; }
                else if k == 2 { res = x * y; }
                else if k == 7 { res = x & y; }
                else if k == 8 { res = x | y; }
                else if k == 9 { res = x ^ y; }
                else if k == 10 { res = x << sh; }
                else if k == 11 { res = ((x as! i64) >> sh) as! u64; }
                else { res = x >> sh; }
                vs.stack.push(VVal { kind: VK_IMM, is64: true, imm: res, .. });
            } else {
                let x = lhs.imm as! u32;
                let y = rhs.imm as! u32;
                let sh = y & 31;
                var r32: u32 = 0;
                if k == 0 { r32 = x + y; }
                else if k == 1 { r32 = x - y; }
                else if k == 2 { r32 = x * y; }
                else if k == 7 { r32 = x & y; }
                else if k == 8 { r32 = x | y; }
                else if k == 9 { r32 = x ^ y; }
                else if k == 10 { r32 = x << sh; }
                else if k == 11 { r32 = ((x as! i32) >> sh) as! u32; }
                else { r32 = x >> sh; }
                vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: r32 as u64, .. });
            }
            return true, ip + 1;
        }

    if w64 && (k == 0 || k == 10) {
        let done, next = vs_step_address(a, vs, m, ip, ctx, k, lhs, rhs);
        if done { return true, next; }
    }

    if (k >= 2 && k <= 6) || k >= 10 {
        return vs_step_alu_other(a, vs, m, ip, blocks, ctx, cs, w64, k, lhs, rhs);
    }
        // Elide redundant `(x & 63)` / `(x & 31)` right before shift (x86-64 hardware already masks CL!)
        if k == 7 && rhs.kind == VK_IMM && ip + 1 < ins_end {
            let want_mask: u64 = if w64 { 63 } else { 31 };
            let rbits = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
            let nop = insns[ip + 1].opcode;
            if rbits == want_mask && ((w64 && nop >= 0x86 && nop <= 0x88) || (!w64 && nop >= 0x74 && nop <= 0x76)) {
                vs.stack.push(lhs);
                return true, ip + 1;
            }
        }


    if (k == 7 || k == 8 || k == 9) && ip + 1 < ins_end {
        let nop1 = insns[ip + 1].opcode;
        if (w64 && (nop1 == 0x50 || nop1 == 0x42))
            || (!w64 && (nop1 == 0x04 || nop1 == 0x05 || nop1 == 0x0B || nop1 == 0x0D
                || nop1 == 0x21 || nop1 == 0x41 || nop1 == 0x45)) {
            let ok_bb, nip_bb = vs_step_alu_bit_branch(a, vs, m, ip, blocks, ctx, cs, w64, k, lhs, rhs);
            if ok_bb { return true, nip_bb; }
        }
    }
        // In-place 2-op pinned local update: `local.get X; const C; add/sub; (local.get M | const M); and/or/xor; local.set/tee X`
        // Turns `i = (i + 1) & mask` into `add dr, 1; and dr, mask` with zero scratch registers or copies!
        if (k == 0 || k == 1) && lhs.kind == VK_LOCAL
            && vs.local_reg[lhs.local_idx] >= 0 && rhs.kind == VK_IMM && (!w64 || vs_fits_i32(rhs.imm))
            && ip + 3 < ins_end {
            let n1 = insns[ip + 1];
            let n2 = insns[ip + 2];
            let n3 = insns[ip + 3];
            let k2_ok = if w64 { n2.opcode >= 0x83 && n2.opcode <= 0x85 } else { n2.opcode >= 0x71 && n2.opcode <= 0x73 };
            if k2_ok && (n3.opcode == 0x21 || n3.opcode == 0x22) && n3.a == lhs.local_idx
                && (vs_insn_live(vs, ip + 3) & IL_DEAD_DEF) == 0
                && !vs_local_below(vs, lhs.local_idx, vs.stack.len) {
                let dr = vs.local_reg[lhs.local_idx] as! u8;
                var m_ok = false;
                var mv = VVal {};
                if n1.opcode == (if w64 { 0x42 } else { 0x41 }) {
                    m_ok = true;
                    mv = VVal { kind: VK_IMM, is64: w64, imm: if w64 { n1.u64_val } else { n1.a as u64 }, .. };
                } else if n1.opcode == 0x20 && vs_is_scalar_local(offsets, n1.a)
                    && n1.a != lhs.local_idx && vs.local_reg[n1.a] != vs.local_reg[lhs.local_idx]
                    && ((n1.a as i64) >= vs.flocal_reg.len || vs.flocal_reg[n1.a] < 0) {
                    m_ok = true;
                    mv = vs_scalar_local_vval(vs, n1.a);
                }
                if m_ok {
                    let k2: u16 = if w64 { n2.opcode - 0x7C } else { n2.opcode - 0x6A };
                    vs_emit_alu_vval(a, vs, offsets, w64, k, dr, rhs);
                    vs_emit_alu_vval(a, vs, offsets, w64, k2, dr, mv);
                    vs_bound_kill(vs, lhs.local_idx);
                    if n3.opcode == 0x22 { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: lhs.local_idx, .. }); }
                    return true, ip + 4;
                }
            }
        }

        // In-place cached local update: local.get X; <rhs>; add/sub/and/or/xor; local.set/tee X
        if (k == 0 || k == 1 || k == 7 || k == 8 || k == 9) && lhs.kind == VK_LOCAL
            && vs.local_reg[lhs.local_idx] >= 0 && ip + 1 < ins_end
            && (insns[ip + 1].opcode == 0x21 || insns[ip + 1].opcode == 0x22)
            && insns[ip + 1].a == lhs.local_idx
            && (vs_insn_live(vs, ip + 1) & IL_DEAD_DEF) == 0
            && !vs_local_below(vs, lhs.local_idx, vs.stack.len) {
            let dr = vs.local_reg[lhs.local_idx] as! u8;
            vs_emit_alu_vval(a, vs, offsets, w64, k, dr, rhs);
            if ctx.memory64 && w64 && k == 0 && rhs.kind == VK_IMM && rhs.imm <= MEM64_GUARD_TAIL {
                vs_bound_add(vs, lhs.local_idx, lhs.local_idx, rhs.imm);
            } else {
                vs_bound_kill(vs, lhs.local_idx);
            }
            if insns[ip + 1].opcode == 0x22 { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: lhs.local_idx, .. }); }
            return true, ip + 2;
        }

        // In-place memory update for unpinned cross-CF i64 local:
        //   local.get X; i64.const C | reg/pinned_local; add/sub/and/or/xor; local.set X
        if (k == 0 || k == 1 || k == 7 || k == 8 || k == 9) && w64 && lhs.kind == VK_LOCAL
            && vs.local_reg[lhs.local_idx] < 0
            && ip + 1 < ins_end && insns[ip + 1].opcode == 0x21 && insns[ip + 1].a == lhs.local_idx
            && !vs_local_below(vs, lhs.local_idx, vs.stack.len)
            && vs_gpcache_find(vs, lhs.local_idx, 0) < 0 {
            let il1 = vs_insn_live(vs, ip + 1);
            if (il1 & (IL_DEAD_DEF | IL_BB_ONLY)) == 0 {
                if (k == 0 || k == 1) && rhs.kind == VK_IMM && vs_fits_i32(rhs.imm) {
                    let im = rhs.imm as! i32;
                    if im != 0 {
                        x64_alu_mi(a, true, if k == 0 { 0 } else { 5 }, RBP, vs_ldisp(vs, offsets, lhs.local_idx), im);
                    }
                    if ctx.memory64 && k == 0 && rhs.imm <= MEM64_GUARD_TAIL {
                        vs_bound_add(vs, lhs.local_idx, lhs.local_idx, rhs.imm);
                    } else {
                        vs_bound_kill(vs, lhs.local_idx);
                    }
                    return true, ip + 2;
                }
                if rhs.kind == VK_REG || (rhs.kind == VK_LOCAL && vs.local_reg[rhs.local_idx] >= 0) {
                    let sr: u8 = if rhs.kind == VK_REG { rhs.reg } else { vs.local_reg[rhs.local_idx] as! u8 };
                    let mr_op: u8 = if k == 0 { 0x01 } else if k == 1 { 0x29 } else if k == 7 { 0x21 } else if k == 8 { 0x09 } else { 0x31 };
                    x64_alu_rm(a, true, mr_op, sr, RBP, vs_ldisp(vs, offsets, lhs.local_idx));
                    if rhs.kind == VK_REG { vs_free_reg(vs, sr); }
                    vs_bound_kill(vs, lhs.local_idx);
                    return true, ip + 2;
                }
            }
        }

        // Commutative in-place update: <lhs>; local.get X; add/and/or/xor; local.set/tee X
        if (k == 0 || k == 7 || k == 8 || k == 9) && rhs.kind == VK_LOCAL
            && vs.local_reg[rhs.local_idx] >= 0 && ip + 1 < ins_end
            && (insns[ip + 1].opcode == 0x21 || insns[ip + 1].opcode == 0x22)
            && insns[ip + 1].a == rhs.local_idx
            && (vs_insn_live(vs, ip + 1) & IL_DEAD_DEF) == 0
            && !vs_local_below(vs, rhs.local_idx, vs.stack.len) {
            let dr = vs.local_reg[rhs.local_idx] as! u8;
            vs_emit_alu_vval(a, vs, offsets, w64, k, dr, lhs);
            vs_bound_kill(vs, rhs.local_idx);
            if insns[ip + 1].opcode == 0x22 { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: rhs.local_idx, .. }); }
            return true, ip + 2;
        }


    if op == 0x7C && ctx.memory64 && !ctx.spectre && !vs.in_hr && ip + 1 < ins_end
        && lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && vs_fits_i32(rhs.imm)
        && (lhs.local_idx as i64) < vs.bound_val.len {
        let nop1 = insns[ip + 1].opcode;
        if (nop1 >= 0x28 && nop1 <= 0x35) || nop1 == 0x20 || nop1 == 0x22
            || nop1 == 0x41 || nop1 == 0x42 || nop1 == 0xFD00 {
            let ok_m64, nip_m64 = vs_step_alu_add_mem64(a, vs, m, ip, ctx, cs, lhs, rhs);
            if ok_m64 { return true, nip_m64; }
        }
    }
        // Identity folding for `0 | x` / `x | 0`
        if k == 8 {
            if lhs.kind == VK_IMM && (if w64 { lhs.imm == 0 } else { (lhs.imm as! u32) == 0 })
                && (w64 || (ip + 1 < ins_end && (insns[ip + 1].opcode == 0x04 || insns[ip + 1].opcode == 0x0D || insns[ip + 1].opcode == 0x72 || insns[ip + 1].opcode == 0x45))) {
                vs.stack.push(rhs);
                return true, ip + 1;
            }
            if rhs.kind == VK_IMM && (if w64 { rhs.imm == 0 } else { (rhs.imm as! u32) == 0 })
                && (w64 || (ip + 1 < ins_end && (insns[ip + 1].opcode == 0x04 || insns[ip + 1].opcode == 0x0D || insns[ip + 1].opcode == 0x72 || insns[ip + 1].opcode == 0x45))) {
                vs.stack.push(lhs);
                return true, ip + 1;
            }
        }
        // Redundant AND elimination (via bit-cover of proven ubound) + single-instruction movzx for & 0xFF / & 0xFFFF!
        if k == 7 && (rhs.kind == VK_IMM || lhs.kind == VK_IMM) {
            let imm_v = if rhs.kind == VK_IMM { rhs } else { lhs };
            let src_v = if rhs.kind == VK_IMM { lhs } else { rhs };
            let mask: u64 = if w64 { imm_v.imm } else { imm_v.imm & 0xFFFFFFFF };
            let ok_and, nip_and = vs_try_fast_and_imm(a, vs, m, ip, ins_end, offsets, w64, src_v, mask);
            if ok_and { return true, nip_and; }
        }

    if op == 0x7C && ctx.memory64 && !ctx.spectre && !vs.in_hr && ip + 1 < ins_end
        && ((lhs.kind == VK_REG && lhs.ubound > 0) || (rhs.kind == VK_REG && rhs.ubound > 0)) {
        let ok_il, nip_il = vs_step_alu_add_idx_load(a, vs, m, ip, ctx, lhs, rhs);
        if ok_il { return true, nip_il; }
    }
        // Standard add/sub/and/or/xor (with LEA fusion and direct-to-pinned-dest emission!)
        if k == 0 || k == 1 || k == 7 || k == 8 || k == 9 {
            var pr_a: i8 = -1; var plid_a: u32 = 0; var ptee_a = false;
            if vs_can_peek_pinned(vs, m, ip + 1, ins_end) {
                let p0, p1, p2 = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
                pr_a = p0; plid_a = p1; ptee_a = p2;
            }
            // Fast 1-instruction LEA for pinned/cached local or reg +/- imm32 (either operand order for add)
            let lea_swap = k == 0 && lhs.kind == VK_IMM && rhs.kind != VK_IMM && (!w64 || vs_fits_i32(lhs.imm));
            let lea_base = if lea_swap { rhs } else { lhs };
            let lea_imm_v = if lea_swap { lhs } else { rhs };
            if (k == 0 || k == 1) && lea_imm_v.kind == VK_IMM && (!w64 || vs_fits_i32(lea_imm_v.imm))
                && (lea_base.kind == VK_LOCAL || (lea_base.kind == VK_REG && pr_a >= 0)) {
                let sr_i: i32 = if lea_base.kind == VK_REG { lea_base.reg as i32 }
                    else if vs.local_reg[lea_base.local_idx] >= 0 { vs.local_reg[lea_base.local_idx] as i32 }
                    else { vs_gpcache_find(vs, lea_base.local_idx, 0) };
                let im = lea_imm_v.imm as! i32;
                if sr_i >= 0 && (k == 0 || im != -2147483648) {
                    let sr = sr_i as! u8;
                    let disp = if k == 0 { im } else { 0 - im };
                    if pr_a >= 0 {
                        let dr = pr_a as! u8;
                        if disp == 0 {
                            if dr != sr || (!w64 && (lea_base.kind != VK_REG || !lea_base.zext32)) { x64_mov_rr(a, w64, dr, sr); }
                        } else {
                            x64_lea_disp_w(a, w64, dr, sr, disp);
                        }
                        if lea_base.kind == VK_REG { vs_free_reg(vs, sr); }
                        if ctx.memory64 && w64 && k == 0 && lea_base.kind == VK_LOCAL && lea_imm_v.imm <= MEM64_GUARD_TAIL {
                            vs_bound_add(vs, plid_a, lea_base.local_idx, lea_imm_v.imm);
                        } else if ctx.memory64 && w64 && k == 0 && lea_base.kind == VK_REG && lea_base.base_loc >= 0 && (lea_base.base_off as u64) + lea_imm_v.imm <= MEM64_GUARD_TAIL {
                            vs_bound_add(vs, plid_a, lea_base.base_loc as u32, (lea_base.base_off as u64) + lea_imm_v.imm);
                        } else {
                            vs_bound_kill(vs, plid_a);
                        }
                        if ptee_a { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_a, .. }); }
                        return true, ip + 2;
                    }
                    let dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr));
                    if disp == 0 { x64_mov_rr(a, w64, dst, sr); }
                    else { x64_lea_disp_w(a, w64, dst, sr, disp); }
                    let track_bo = ctx.memory64 && op == 0x7C && lea_base.kind == VK_LOCAL && lea_imm_v.imm <= 0x7FFFFFFF;
                    vs.stack.push(VVal {
                        kind: VK_REG,
                        reg: dst,
                        zext32: !w64,
                        base_loc: if track_bo { lea_base.local_idx as i32 } else { -1 },
                        base_off: if track_bo { lea_imm_v.imm as! u32 } else { 0 },
                        ..
                    });
                    return true, ip + 1;
                }
            }
            // Fast 1-instruction LEA for (local|reg) + (local|reg)
            if k == 0 && (lhs.kind == VK_LOCAL || (lhs.kind == VK_REG && pr_a >= 0))
                && (rhs.kind == VK_LOCAL || (rhs.kind == VK_REG && pr_a >= 0)) {
                let l_i: i32 = if lhs.kind == VK_REG { lhs.reg as i32 }
                    else if vs.local_reg[lhs.local_idx] >= 0 { vs.local_reg[lhs.local_idx] as i32 }
                    else { vs_gpcache_find(vs, lhs.local_idx, 0) };
                let r_i: i32 = if rhs.kind == VK_REG { rhs.reg as i32 }
                    else if vs.local_reg[rhs.local_idx] >= 0 { vs.local_reg[rhs.local_idx] as i32 }
                    else { vs_gpcache_find(vs, rhs.local_idx, 0) };
                if l_i >= 0 && r_i >= 0 {
                    let lr = l_i as! u8;
                    let rr = r_i as! u8;
                    if pr_a >= 0 {
                        let dr = pr_a as! u8;
                        x64_lea_sib_w(a, w64, dr, lr, rr);
                        if lhs.kind == VK_REG { vs_free_reg(vs, lr); }
                        if rhs.kind == VK_REG { vs_free_reg(vs, rr); }
                        vs_bound_kill(vs, plid_a);
                        if ptee_a { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_a, .. }); }
                        return true, ip + 2;
                    }
                    // Fused `(a + b) >> sh -> pinned_local` (e.g. binary search midpoint `lea r11d, [rbx+r8]; shr r11d, 1`)
                    if ip + 3 < ins_end && insns[ip + 1].opcode == (if w64 { 0x42 } else { 0x41 })
                        && ((w64 && insns[ip + 2].opcode >= 0x86 && insns[ip + 2].opcode <= 0x88)
                            || (!w64 && insns[ip + 2].opcode >= 0x74 && insns[ip + 2].opcode <= 0x76)) {
                        let pr_sh2, plid_sh2, ptee_sh2 = vs_peek_pinned_dest(vs, m, ip + 3, ins_end, offsets);
                        if pr_sh2 >= 0 {
                            let dr = pr_sh2 as! u8;
                            let sop = insns[ip + 2].opcode;
                            let sh2_raw = if w64 { insns[ip + 1].u64_val } else { insns[ip + 1].a as u64 };
                            let sh2 = (sh2_raw & (if w64 { 63 } else { 31 })) as! u8;
                            let sub2: u8 = if sop == 0x74 || sop == 0x86 { 4 } else if sop == 0x75 || sop == 0x87 { 7 } else { 5 };
                            x64_lea_sib_w(a, w64, dr, lr, rr);
                            if sh2 != 0 { x64_shift_imm(a, w64, sub2, dr, sh2); }
                            if lhs.kind == VK_REG { vs_free_reg(vs, lr); }
                            if rhs.kind == VK_REG { vs_free_reg(vs, rr); }
                            vs_bound_kill(vs, plid_sh2);
                            if ptee_sh2 { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_sh2, .. }); }
                            return true, ip + 4;
                        }
                    }
                    let dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(lr) | vs_reg_bit(rr));
                    x64_lea_sib_w(a, w64, dst, lr, rr);
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
                    return true, ip + 1;
                }
            }
            // Direct-to-pinned-dest for add/sub/and/or/xor when rhs does not alias dest pinned reg.
            if pr_a >= 0 {
                let dr = pr_a as! u8;
                let rhs_aliases = rhs.kind == VK_LOCAL && vs.local_reg[rhs.local_idx] == pr_a;
                let lhs_aliases = lhs.kind == VK_LOCAL && vs.local_reg[lhs.local_idx] == pr_a;
                let comm = k == 0 || k == 7 || k == 8 || k == 9;
                if !rhs_aliases || (comm && !lhs_aliases) {
                    let first = if rhs_aliases { rhs } else { lhs };
                    let second = if rhs_aliases { lhs } else { rhs };
                    if first.kind == VK_IMM {
                        x64_mov_ri_opt(a, w64, dr, first.imm);
                    } else if first.kind == VK_REG {
                        x64_mov_rr(a, w64, dr, first.reg);
                        vs_free_reg(vs, first.reg);
                    } else {
                        let sr = vs.local_reg[first.local_idx];
                        if sr >= 0 {
                            if (sr as! u8) != dr { x64_mov_rr(a, w64, dr, sr as! u8); }
                        } else {
                            let cr = vs_gpcache_find(vs, first.local_idx, 0);
                            if cr >= 0 { x64_mov_rr(a, w64, dr, cr as! u8); }
                            else { x64_mov_rm(a, w64 && !vs.local_is_32[first.local_idx], dr, RBP, vs_ldisp(vs, offsets, first.local_idx)); }
                        }
                    }
                    vs_emit_alu_vval(a, vs, offsets, w64, k, dr, second);
                    vs_bound_kill(vs, plid_a);
                    if ptee_a { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_a, .. }); }
                    return true, ip + 2;
                }
            }
            // Commutative: if rhs is an owned VK_REG and lhs is NOT VK_REG, reuse rhs as dst!
            if (k == 0 || k == 7 || k == 8 || k == 9) && rhs.kind == VK_REG && lhs.kind != VK_REG {
                vs_gpcache_evict_reg(a, vs, offsets, rhs.reg);
                let alu_noop = lhs.kind == VK_IMM && (k == 0 || k == 8 || k == 9) && (if w64 { lhs.imm == 0 } else { (lhs.imm as! u32) == 0 });
                let ub = vs_alu_ubound(k, w64, rhs, lhs, alu_noop);
                vs_emit_alu_vval(a, vs, offsets, w64, k, rhs.reg, lhs);
                vs.stack.push(VVal { kind: VK_REG, reg: rhs.reg, zext32: (!w64 && (!alu_noop || rhs.zext32)) || ub > 0, ubound: ub, .. });
                return true, ip + 1;
            }
            let alu_noop = rhs.kind == VK_IMM && (k == 0 || k == 1 || k == 8 || k == 9) && (if w64 { rhs.imm == 0 } else { (rhs.imm as! u32) == 0 });
            let ub = vs_alu_ubound(k, w64, lhs, rhs, alu_noop);
            let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, rm);
            vs_emit_alu_vval(a, vs, offsets, w64, k, dst, rhs);
            let track_bo = ctx.memory64 && op == 0x7C && lhs.kind == VK_LOCAL && rhs.kind == VK_IMM && rhs.imm <= 0x7FFFFFFF;
            vs.stack.push(VVal {
                kind: VK_REG,
                reg: dst,
                zext32: (!w64 && (!alu_noop || lhs.kind != VK_REG || lhs.zext32)) || ub > 0,
                base_loc: if track_bo { lhs.local_idx as i32 } else { -1 },
                base_off: if track_bo { rhs.imm as! u32 } else { 0 },
                ubound: ub,
                ..
            });
            return true, ip + 1;
        }


    return false, ip;
}

fn vs_step_eqz(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let insns = m.insns[..];
    let op = insns[ip].opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let cs = cold_stubs;
        let w64 = op == 0x50;
        let lhs = vs_pop_raw(a, vs, offsets);
        var nip = ip + 1;
        while nip + 1 < ins_end && insns[nip].opcode == 0x21 && vs.local_forward[insns[nip].a]
            && insns[nip + 1].opcode == 0x20 && insns[nip + 1].a == insns[nip].a {
            nip += 2;
        }
        if nip < ins_end {
            let next = insns[nip];
            var zfact_e = X64CmpFact {};
            var has_ze = false;
            if lhs.kind == VK_LOCAL {
                let zf, hze = vs_cmp_make(vs, w64, CC_E, lhs, VVal { kind: VK_IMM, is64: w64, imm: 0, .. });
                zfact_e = zf; has_ze = hze;
            }
            if next.opcode == 0x45 {
                // Double negation (`!= 0`): fuse with br_if, if, cold-trap, or setne
                let zfact_ne = vs_cmp_negate(zfact_e);
                let zknown_ne: i32 = if has_ze && !vs.in_hr && !a.recording_layout { vs_cmp_query(vs, zfact_ne) } else { 0 };
                var nip2 = nip + 1;
                while nip2 + 1 < ins_end && insns[nip2].opcode == 0x21 && vs.local_forward[insns[nip2].a]
                    && insns[nip2 + 1].opcode == 0x20 && insns[nip2 + 1].a == insns[nip2].a {
                    nip2 += 2;
                }
                if nip2 < ins_end {
                    let n2 = insns[nip2];
                    if n2.opcode == 0x0D {
                        if zknown_ne < 0 { return true, nip2 + 1; }
                        vs_seal_block_dom(vs, blocks);
                        if cs && !ctx.spectre && vs_may_cold_br_call(m, ctx.fast_lbls, blocks, nip2, ins_end) {
                            let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, ctx.fast_lbls, blocks, nip2, ins_end);
                            if bok && vs_cold_call_stack_safe(vs, 1) {
                                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                                x64_test_rr(a, w64, lr, lr);
                                if lown { vs_free_reg(vs, lr); }
                                return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, CC_E, 1, bcall, bcall, bargs, 0, 0);
                            }
                        }
                        let target = blocks[blocks.len - 1 - (n2.a as i64)];
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        vs_flush(a, vs, offsets, true);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                        if has_ze && !vs.in_hr { vs_cmp_record(vs, zfact_e); }
                        return true, nip2 + 1;
                    }
                    if n2.opcode == 0x04 && zknown_ne < 0 && vs_may_cold_trap(m, nip2, ins_end) {
                        let tn, _, _, _ = vs_match_cold_trap(m, nip2, ins_end, cs && cs.allow_traps);
                        if tn > 0 { return true, nip2 + tn; }
                    }
                    if n2.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, ctx.spectre) && vs_may_cold_trap(m, nip2, ins_end) {
                        let tn, tfi, targ, thas = vs_match_cold_trap(m, nip2, ins_end, cs.allow_traps);
                        if tn > 0 {
                            let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            x64_jcc(a, CC_NE, tlbl);
                            if has_ze && !vs.in_hr { vs_cmp_record(vs, zfact_e); }
                            return true, nip2 + tn;
                        }
                    }
                    if n2.opcode == 0x04 && !vs_block_saves_height(vs, nip2) {
                        vs_seal_block_dom(vs, blocks);
                        var was_cold_if = false;
                        if cs && !ctx.spectre && vs_may_cold_call(m, ctx.fast_lbls, nip2, ins_end) {
                            let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, ctx.fast_lbls, nip2, ins_end);
                            if ck != 0 {
                                if vs_cold_call_stack_safe(vs, ck) {
                                    let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                                    x64_test_rr(a, w64, lr, lr);
                                    if lown { vs_free_reg(vs, lr); }
                                    return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, CC_NE, ck, cend, ccall, cargs, cbase, coff, ins_end);
                                }
                                was_cold_if = true;
                            }
                        }
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        vs_flush(a, vs, offsets, !was_cold_if);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        return true, vs_start_if(a, vs, m, blocks, nip2, ins_end, vs.in_hr, CC_NE, has_ze, zfact_ne);
                    }
                    if blocks.len > 0 && ((n2.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
                        || (n2.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        vs_flush(a, vs, offsets, true);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        return true, vs_finish_sc_branch(a, vs, m, blocks, nip2, ins_end, vs.in_hr, CC_NE);
                    }
                }
                if lhs.kind == VK_IMM {
                    let nz = if w64 { lhs.imm != 0 } else { (lhs.imm as! u32) != 0 };
                    vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: if nz { 1 } else { 0 }, .. });
                    return true, nip2;
                }
                if zknown_ne != 0 {
                    vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: if zknown_ne > 0 { 1 } else { 0 }, .. });
                    return true, nip2;
                }
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lr, lown);
                x64_test_rr(a, w64, lr, lr);
                if lown && lr != dst { vs_free_reg(vs, lr); }
                x64_setcc(a, CC_NE, dst);
                x64_movzx_r8(a, dst, dst);
                vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
                return true, nip2;
            }
            let zknown_e: i32 = if has_ze && !vs.in_hr && !a.recording_layout { vs_cmp_query(vs, zfact_e) } else { 0 };
            if next.opcode == 0x0D {
                if zknown_e < 0 { return true, nip + 1; }
                vs_seal_block_dom(vs, blocks);
                if cs && !ctx.spectre && vs_may_cold_br_call(m, ctx.fast_lbls, blocks, nip, ins_end) {
                    let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, ctx.fast_lbls, blocks, nip, ins_end);
                    if bok && vs_cold_call_stack_safe(vs, 1) {
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, CC_NE, 1, bcall, bcall, bargs, 0, 0);
                    }
                }
                let target = blocks[blocks.len - 1 - (next.a as i64)];
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets, true);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
                if has_ze && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(zfact_e)); }
                return true, nip + 1;
            }
            if next.opcode == 0x04 && zknown_e < 0 && vs_may_cold_trap(m, nip, ins_end) {
                let tn, _, _, _ = vs_match_cold_trap(m, nip, ins_end, cs && cs.allow_traps);
                if tn > 0 { return true, nip + tn; }
            }
            if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, ctx.spectre) && vs_may_cold_trap(m, nip, ins_end) {
                let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
                if tn > 0 {
                    let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                    let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    x64_test_rr(a, w64, lr, lr);
                    if lown { vs_free_reg(vs, lr); }
                    x64_jcc(a, CC_E, tlbl);
                    if has_ze && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(zfact_e)); }
                    return true, nip + tn;
                }
            }
            if cs && vs_can_fold_trap(cs, vs, ctx.spectre) {
                if next.opcode == 0x72 && vs.stack.len >= 1
                    && vs.stack[vs.stack.len - 1].kind == VK_IMM && vs.stack[vs.stack.len - 1].imm == 0 {
                    if vs_may_cold_trap(m, nip + 1, ins_end) {
                        let tn, tfi, targ, thas = vs_match_cold_trap(m, nip + 1, ins_end, cs.allow_traps);
                        if tn > 0 {
                            let _ = vs.stack.pop();
                            if zknown_e < 0 { return true, nip + 1 + tn; }
                            let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            x64_jcc(a, CC_E, tlbl);
                            if has_ze && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(zfact_e)); }
                            return true, nip + 1 + tn;
                        }
                    }
                    if vs_may_or_cold_trap(m, nip + 1, ins_end) {
                        let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip + 1, ins_end, cs.allow_traps);
                        if or_ok {
                            if zknown_e < 0 { return true, nip + 1; }
                            let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            x64_jcc(a, CC_E, tlbl);
                            if has_ze && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(zfact_e)); }
                            return true, nip + 1;
                        }
                    }
                }
                if next.opcode == 0x20 || next.opcode == 0x23 || next.opcode == 0x41 || next.opcode == 0x42 {
                    let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip, ins_end, cs.allow_traps);
                    if or_ok {
                        if zknown_e < 0 {
                            vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: 0, .. });
                            return true, nip;
                        }
                        let tlbl = vs_alloc_cold_trap(a, cs, ctx.func_lbls, tfi, targ, thas);
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        x64_jcc(a, CC_E, tlbl);
                        if has_ze && !vs.in_hr { vs_cmp_record(vs, vs_cmp_negate(zfact_e)); }
                        vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: 0, .. });
                        return true, nip;
                    }
                }
            }
            if next.opcode == 0x04 && !vs_block_saves_height(vs, nip) {
                vs_seal_block_dom(vs, blocks);
                var was_cold_if = false;
                if cs && !ctx.spectre && vs_may_cold_call(m, ctx.fast_lbls, nip, ins_end) {
                    let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, ctx.fast_lbls, nip, ins_end);
                    if ck != 0 {
                        if vs_cold_call_stack_safe(vs, ck) {
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            return true, vs_emit_cold_call(a, vs, m, offsets, cs, ctx.fast_lbls, ctx.traps, ctx.memory64, CC_E, ck, cend, ccall, cargs, cbase, coff, ins_end);
                        }
                        was_cold_if = true;
                    }
                }
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets, !was_cold_if);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                return true, vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, CC_E, has_ze, zfact_e);
            }
            if blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
                || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets, true);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                return true, vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, CC_E);
            }
            if zknown_e != 0 {
                vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: if zknown_e > 0 { 1 } else { 0 }, .. });
                return true, nip;
            }
        }
        if lhs.kind == VK_IMM {
            let z = if w64 { lhs.imm == 0 } else { (lhs.imm as! u32) == 0 };
            vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: if z { 1 } else { 0 }, .. });
            return true, nip;
        }
        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
        // Allocate destination BEFORE test so spilling never clobbers EFLAGS
        let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lr, lown);
        x64_test_rr(a, w64, lr, lr);
        if lown && lr != dst { vs_free_reg(vs, lr); }
        x64_setcc(a, CC_E, dst);
        x64_movzx_r8(a, dst, dst);
        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: true, .. });
        return true, nip;

}

fn vs_step_conv(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let op = m.insns[ip].opcode;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let cs = cold_stubs;
        if op == 0xBC || op == 0xBD {
            // i32.reinterpret_f32 / i64.reinterpret_f64: convert XMM float value to GP register if needed.
            if vs.stack.len > 0 {
                let top = vs.stack[vs.stack.len - 1];
                if top.kind == VK_IMM {
                    vs.stack[vs.stack.len - 1].is64 = (op == 0xBD);
                } else if top.kind == VK_F32 || top.kind == VK_F64
                    || (top.kind == VK_LOCAL && (top.local_idx as i64) < vs.flocal_reg.len && vs.flocal_reg[top.local_idx] >= 0) {
                    let r = vs_pop_writable(a, vs, offsets, op == 0xBD);
                    vs.stack.push(VVal { kind: VK_REG, reg: r, is64: op == 0xBD, zext32: op == 0xBC, .. });
                }
            }
            return true, ip + 1;
        }
        if op == 0xBE || op == 0xBF {
            // f32.reinterpret_i32 / f64.reinterpret_i64: keep imm or convert GP to XMM.
            if vs.stack.len > 0 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
                vs.stack[vs.stack.len - 1].is64 = (op == 0xBF);
                return true, ip + 1;
            }
            let wide = op == 0xBF;
            let v = vs_pop_float_raw(a, vs, offsets, wide);
            let dx = vs_fval_to_xmm_rw(a, vs, offsets, v, wide);
            vs.stack.push(VVal { kind: if wide { VK_F64 } else { VK_F32 }, reg: dx, is64: wide, .. });
            return true, ip + 1;
        }
        let v = vs_pop_raw(a, vs, offsets);
        if v.kind == VK_IMM {
            var r: u64 = v.imm;
            var is64 = false;
            if op == 0xA7 { r = v.imm & 0xFFFFFFFF; is64 = false; }
            else if op == 0xAD { r = v.imm & 0xFFFFFFFF; is64 = true; }
            else if op == 0xAC || op == 0xC4 { r = ((v.imm as! i32) as i64) as! u64; is64 = true; }
            else if op == 0xC0 { r = (((v.imm as! i8) as i32) as! u32) as u64; is64 = false; }
            else if op == 0xC1 { r = (((v.imm as! i16) as i32) as! u32) as u64; is64 = false; }
            else if op == 0xC2 { r = ((v.imm as! i8) as i64) as! u64; is64 = true; }
            else if op == 0xC3 { r = ((v.imm as! i16) as i64) as! u64; is64 = true; }
            vs.stack.push(VVal { kind: VK_IMM, is64: is64, imm: r, .. });
            return true, ip + 1;
        }
        if op == 0xA7 && ip + 1 < ins_end {
            let nop = m.insns[ip + 1].opcode;
            var elide = nop == 0x45 || (nop >= 0x46 && nop <= 0x4F) || (nop >= 0x6A && nop <= 0x76)
                || nop == 0x36 || nop == 0x3A || nop == 0x3B || nop == 0x04 || nop == 0x0D;
            if !elide && nop == 0x41 && ip + 2 < ins_end {
                let n2 = m.insns[ip + 2].opcode;
                let imm_c = m.insns[ip + 1].a;
                if (n2 >= 0x46 && n2 <= 0x4F)
                    || ((n2 == 0x6A || n2 == 0x6B || (n2 >= 0x71 && n2 <= 0x73)) && imm_c != 0)
                    || (n2 == 0x6C && imm_c != 0 && imm_c != 1)
                    || (n2 >= 0x74 && n2 <= 0x76 && (imm_c & 31) != 0) {
                    elide = true;
                }
            }
            if elide {
                var ve = v;
                if ve.kind == VK_REG { ve.zext32 = false; }
                vs.stack.push(ve);
                return true, ip + 1;
            }
        }
        if op == 0xAC && ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x42
            && vs_fits_i32(m.insns[ip + 1].u64_val) {
            let cop = m.insns[ip + 2].opcode;
            if cop == 0x51 || cop == 0x52 || cop == 0x53 || cop == 0x55 || cop == 0x57 || cop == 0x59 {
                let rhs_c = VVal { kind: VK_IMM, is64: false, imm: ((m.insns[ip + 1].u64_val as! i32) as! u32) as u64, .. };
                return true, vs_finish_cmp(a, vs, m, ip + 2, blocks, ctx, cs, false, ctx.cc_table[cop - 0x51], v, rhs_c);
            }
        }
        if op == 0xAD && ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x42
            && m.insns[ip + 1].u64_val <= 0x7FFFFFFF {
            let cop = m.insns[ip + 2].opcode;
            if cop == 0x51 || cop == 0x52 || cop == 0x54 || cop == 0x56 || cop == 0x58 || cop == 0x5A {
                let rhs_c = VVal { kind: VK_IMM, is64: false, imm: m.insns[ip + 1].u64_val, .. };
                return true, vs_finish_cmp(a, vs, m, ip + 2, blocks, ctx, cs, false, ctx.cc_table[cop - 0x51], v, rhs_c);
            }
        }
        if op == 0xA7 || op == 0xAD {
            if v.kind == VK_REG && v.zext32 {
                vs.stack.push(v);
                return true, ip + 1;
            }
            if op == 0xAD && v.kind == VK_LOCAL {
                let lr = vs.local_reg[v.local_idx];
                if lr >= 0 && vs.local_is_32[v.local_idx] {
                    vs.stack.push(v);
                    return true, ip + 1;
                }
            }
            var pr_z: i8 = -1; var plid_z: u32 = 0; var ptee_z = false;
            if vs_can_peek_pinned(vs, m, ip + 1, ins_end) {
                let p0, p1, p2 = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
                pr_z = p0; plid_z = p1; ptee_z = p2;
            }
            if pr_z >= 0 {
                let dr = pr_z as! u8;
                let sr, sown = vs_vval_to_readonly(a, vs, offsets, v, false);
                x64_mov_rr(a, false, dr, sr);
                if sown { vs_free_reg(vs, sr); }
                vs_bound_kill(vs, plid_z);
                if ptee_z { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_z, .. }); }
                return true, ip + 2;
            }
            let r = vs_vval_to_writable(a, vs, offsets, v, false);
            if v.kind == VK_REG && r == v.reg { x64_mov_rr(a, false, r, r); }
            let ub = if v.kind == VK_REG && v.ubound > 0 { v.ubound } else { 0 };
            vs.stack.push(VVal { kind: VK_REG, reg: r, zext32: true, ubound: ub, .. });
            return true, ip + 1;
        }
        var pr_x: i8 = -1; var plid_x: u32 = 0; var ptee_x = false;
        if vs_can_peek_pinned(vs, m, ip + 1, ins_end) {
            let p0, p1, p2 = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
            pr_x = p0; plid_x = p1; ptee_x = p2;
        }
        let sr, sown = vs_vval_to_readonly(a, vs, offsets, v, false);
        let r = if pr_x >= 0 { pr_x as! u8 } else { vs_alloc_dst_or_reuse(a, vs, offsets, sr, sown) };
        if op == 0xAC || op == 0xC4 { x64_movsx_r32(a, r, sr); }
        else if op == 0xC0 { x64_movsx_r8(a, false, r, sr); }
        else if op == 0xC1 { x64_movsx_r16(a, false, r, sr); }
        else if op == 0xC2 { x64_movsx_r8(a, true, r, sr); }
        else if op == 0xC3 { x64_movsx_r16(a, true, r, sr); }
        if sown && sr != r { vs_free_reg(vs, sr); }
        if pr_x >= 0 {
            vs_bound_kill(vs, plid_x);
            if ptee_x { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid_x, .. }); }
            return true, ip + 2;
        }
        vs.stack.push(VVal { kind: VK_REG, reg: r, zext32: op == 0xC0 || op == 0xC1, .. });
        return true, ip + 1;

}

fn vs_step(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&? = null,
) -> bool, i64 {
    let op = m.insns[ip].opcode;
    if op == 0x41 || op == 0x43 {
        vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: m.insns[ip].a as u64, .. });
        return true, ip + 1;
    }
    if op == 0x42 || op == 0x44 {
        vs.stack.push(VVal { kind: VK_IMM, is64: true, imm: m.insns[ip].u64_val, .. });
        return true, ip + 1;
    }
    if op <= 0x1F {
        if op == 0x01 { return true, ip + 1; }
        if op == 0x1A {
            if vs.stack.len > 0 {
                let v = vs.stack.pop();
                if v.kind == VK_REG { vs_free_reg(vs, v.reg); }
                else if v.kind == VK_XMM || v.kind == VK_F32 || v.kind == VK_F64 { vs_free_xmm(vs, v.reg); }
            } else {
                x64_add_ri(a, true, RSP, if m.insns[ip].aux == 1 { 16 } else { 8 });
            }
            return true, ip + 1;
        }
        if op >= 0x10 && op <= 0x13 {
            return vs_step_calls(a, vs, m, ip, blocks, ctx, cold_stubs);
        }
        return vs_step_ctrl(a, vs, m, ip, blocks, ctx, cold_stubs);
    }
    if op >= 0xFA00 {
        if op == 0xFC0A || op == 0xFC0B {
            return vs_step_bulk(a, vs, m, ip, ctx, cold_stubs);
        }
        if op >= 0xFC00 && op <= 0xFC06 && op != 0xFC05 {
            return vs_step_float(a, vs, m, ip, blocks, ctx, cold_stubs);
        }
        return vs_step_simd(a, vs, m, ip, blocks, ctx);
    }
    if op <= 0x22 {
        return vs_step_local(a, vs, m, ip, blocks, ctx);
    }
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    if op <= 0x24 {
    // scalar global.get / global.set (non-vector, non-store-imported)
    if (op == 0x23 || op == 0x24) && !(m.insns[ip].a < ctx.vector_globals.len && ctx.vector_globals[m.insns[ip].a] != 0)
        && !(vs.store_mode && m.insns[ip].a < m.imported_globals) {
        let gbase, disp = x64_global_address(a,m.insns[ip].a as! i32);
        if op == 0x23 {
            // An unused or no-op save/restore local snapshot of a scalar global has no side effects.
            if ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x21
                && ((vs_insn_live(vs, ip + 1) & IL_DEAD_DEF) != 0
                    || (vs_insn_live(vs, ip) & IL_NOOP_GLOBAL) != 0) {
                return true, ip + 2;
            }
            let gt, gok = wdec::mod_global_type(m, m.insns[ip].a);
            let is_i32_g = gok && gt.value.kind == wtype::ValKind.I32;
            var pr: i8 = -1; var plid: u32 = 0; var ptee = false;
            if vs_can_peek_pinned(vs, m, ip + 1, ins_end) {
                let p0, p1, p2 = vs_peek_pinned_dest(vs, m, ip + 1, ins_end, offsets);
                pr = p0; plid = p1; ptee = p2;
            }
            if pr >= 0 {
                let dr = pr as! u8;
                x64_mov_rm(a, !vs.local_is_32[plid], dr, gbase, disp);
                vs_bound_kill(vs, plid);
                if ptee { vs.stack.push(VVal { kind: VK_LOCAL, local_idx: plid, .. }); }
                return true, ip + 2;
            }
            let r = vs_alloc_reg(a, vs, offsets);
            x64_mov_rm(a, !is_i32_g, r, gbase, disp);
            vs.stack.push(VVal { kind: VK_REG, reg: r, zext32: is_i32_g, .. });
        } else {
            let v = vs_pop_raw(a, vs, offsets);
            if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                x64_mov_mi32(a, true, gbase, disp, v.imm as! i32);
            } else {
                let r, own = vs_vval_to_readonly(a, vs, offsets, v, true);
                x64_mov_mr(a, true, gbase, disp, r);
                if own { vs_free_reg(vs, r); }
            }
        }
        return true, ip + 1;
    }

        return false, ip;
    }
    if op >= 0x28 && op <= 0x3E {
        return vs_step_mem(a, vs, m, ip, ctx);
    }
    if op >= 0x45 && op <= 0x8A {
        if (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A) {
            return vs_step_alu(a, vs, m, ip, blocks, ctx, cold_stubs);
        }
        if (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
            let w64 = op >= 0x51;
            let k = if w64 { op - 0x51 } else { op - 0x46 };
            let rhs = vs_pop_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_raw(a, vs, offsets, rm);
            return true, vs_finish_cmp(a, vs, m, ip, blocks, ctx, cold_stubs, w64, ctx.cc_table[k], lhs, rhs);
        }
        if op == 0x45 || op == 0x50 {
            return vs_step_eqz(a, vs, m, ip, blocks, ctx, cold_stubs);
        }
        if op >= 0x5B && op <= 0x66 {
            return vs_step_float(a, vs, m, ip, blocks, ctx, cold_stubs);
        }
    // clz / ctz (0x67, 0x68, 0x79, 0x7A)
    if op == 0x67 || op == 0x68 || op == 0x79 || op == 0x7A {
        let w64 = op == 0x79 || op == 0x7A;
        let is_clz = op == 0x67 || op == 0x79;
        let dst = vs_pop_writable(a, vs, offsets, w64);
        if a.isa >= 3 {
            x64_count_zeros(a,w64,is_clz,dst,dst);
        } else {
            let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
            x64_count_zeros(a,w64,is_clz,dst,tmp);
            vs_free_reg(vs,tmp);
        }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, zext32: !w64, .. });
        return true, ip + 1;
    }


        return false, ip;
    }
    if op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xBC && op <= 0xC4) {
        return vs_step_conv(a, vs, m, ip, blocks, ctx, cold_stubs);
    }
    if op == 0x3F {
    // memory.size (memory 0) + fused `memory.size << 16` -> R13 (or [R15 + a.mem0_len_slot])
    if op == 0x3F && ctx.memory == 0 && !vs.store_mode {
        if ip + 2 < ins_end {
            let n1 = m.insns[ip + 1];
            let n2 = m.insns[ip + 2];
            if ctx.memory64 && n1.opcode == 0x42 && n1.u64_val == 16 && n2.opcode == 0x86 {
                let r = vs_alloc_reg(a, vs, offsets);
                if a.free_r13_r14 || a.free_r13 { x64_mov_rm(a, true, r, R15, a.mem0_len_slot); }
                else { x64_mov_rr(a, true, r, R13); }
                vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
                return true, ip + 3;
            }
            if !ctx.memory64 && n1.opcode == 0x41 && n1.a == 16 && n2.opcode == 0x74 {
                let r = vs_alloc_reg(a, vs, offsets);
                if a.free_r13_r14 || a.free_r13 { x64_mov_rm(a, false, r, R15, a.mem0_len_slot); }
                else { x64_mov_rr(a, false, r, R13); }
                vs.stack.push(VVal { kind: VK_REG, reg: r, zext32: true, .. });
                return true, ip + 3;
            }
        }
        let r = vs_alloc_reg(a, vs, offsets);
        x64_mov_rm(a, true, r, R15, 0);
        vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
        return true, ip + 1;
    }

        return false, ip;
    }
    if op >= 0x8B && op <= 0xBB {
        return vs_step_float(a, vs, m, ip, blocks, ctx, cold_stubs);
    }
    return false, ip;
}

// Execute consecutive vs_step-handled instructions in a tight loop without returning
// to x64_compile_func_body on every instruction (stops before loops, unhandled ops,
// or pattern-matcher triggers).
fn vs_step_fast_run(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    start_ip: i64,
    blocks: X64Block[>..<]&,
    ctx: const VsStepCtx&,
    cold_stubs: ColdStubPool&?,
    stop_on_block: bool,
    stop_sw: bool,
    stop_hs: bool,
    stop_float_loop: bool,
) -> i64, bool {
    let insns = m.insns[..];
    var ip = start_ip;
    let ins_end = ctx.ins_end;
    let offsets = ctx.offsets;
    let offsets_len = offsets.len;
    let body_start = vs.body_start;
    let il_len = vs.insn_liveness.len;
    let has_const_locs = vs.local_is_const.len > 0;
    let check_sw = stop_sw && vs.sw_cand_ips.len > 0;
    while ip < ins_end {
        let op = insns[ip].opcode;
        if ip >= vs.straight_ip && vs.stack.len == 0 && (op == 0x20 || op == 0x41 || op == 0x42) { return ip, false; }
        if op == 0x20 {
            if vs.stack.len == 0 {
                if stop_hs { return ip, false; }
                if stop_float_loop && blocks.len > 0 && blocks[blocks.len - 1].is_loop { return ip, false; }
                if check_sw && a.cold_depth == 0 && ip + 5 < ins_end
                    && insns[ip + 1].opcode == 0x41 && insns[ip + 2].opcode == 0x46
                    && insns[ip + 3].opcode == 0x04 && vs_is_sw_cand(vs.sw_cand_ips, ip) {
                    return ip, false;
                }
            }
            let idx = insns[ip].a;
            let idx_i = idx as i64;
            if idx_i + 1 < offsets_len && offsets[idx_i + 1] - offsets[idx_i] == 8
                && (vs.local_reg[idx_i] >= 0 || !vs.gp_const_dirty) && (!has_const_locs || !vs.local_is_const[idx_i]) {
                let rel = ip - body_start;
                let il: u8 = if rel >= 0 && rel < il_len { vs.insn_liveness[rel] } else { 0 };
                if il == 0 || (il == IL_LAST_USE && (vs.local_reg[idx_i] >= 0 || !vs.gp_cache_dirty)) {
                    vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
                    ip += 1;
                    continue;
                }
            }
        } else if op == 0x41 || op == 0x43 {
            vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: insns[ip].a as u64, .. });
            ip += 1;
            continue;
        } else if op == 0x42 || op == 0x44 {
            vs.stack.push(VVal { kind: VK_IMM, is64: true, imm: insns[ip].u64_val, .. });
            ip += 1;
            continue;
        } else if op == 0x03 {
            return ip, false;
        } else if op == 0x02 && stop_on_block {
            return ip, false;
        } else if op == 0x01 {
            ip += 1;
            continue;
        } else if op == 0x1A && vs.stack.len > 0 {
            let v = vs.stack.pop();
            if v.kind == VK_REG { vs_free_reg(vs, v.reg); }
            else if v.kind == VK_XMM || v.kind == VK_F32 || v.kind == VK_F64 { vs_free_xmm(vs, v.reg); }
            ip += 1;
            continue;
        } else if op == 0x2B && stop_float_loop && blocks.len > 0 && blocks[blocks.len - 1].is_loop {
            return ip, false;
        }
        var handled = false;
        var next_ip = ip;
        if op <= 0x1F {
            if op >= 0x10 && op <= 0x13 {
                let h, nip = vs_step_calls(a, vs, m, ip, blocks, ctx, cold_stubs);
                handled = h; next_ip = nip;
            } else if op == 0x1A {
                x64_add_ri(a, true, RSP, if insns[ip].aux == 1 { 16 } else { 8 });
                handled = true; next_ip = ip + 1;
            } else {
                let h, nip = vs_step_ctrl(a, vs, m, ip, blocks, ctx, cold_stubs);
                handled = h; next_ip = nip;
            }
        } else if op <= 0x22 {
            let h, nip = vs_step_local(a, vs, m, ip, blocks, ctx);
            handled = h; next_ip = nip;
        } else if op >= 0x28 && op <= 0x3E {
            let h, nip = vs_step_mem(a, vs, m, ip, ctx);
            handled = h; next_ip = nip;
        } else if (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A) {
            let h, nip = vs_step_alu(a, vs, m, ip, blocks, ctx, cold_stubs);
            handled = h; next_ip = nip;
        } else if (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
            let w64 = op >= 0x51;
            let k = if w64 { op - 0x51 } else { op - 0x46 };
            let rhs = vs_pop_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_raw(a, vs, offsets, rm);
            handled = true;
            next_ip = vs_finish_cmp(a, vs, m, ip, blocks, ctx, cold_stubs, w64, ctx.cc_table[k], lhs, rhs);
        } else if op == 0x45 || op == 0x50 {
            let h, nip = vs_step_eqz(a, vs, m, ip, blocks, ctx, cold_stubs);
            handled = h; next_ip = nip;
        } else if op >= 0xFA00 {
            if op == 0xFC0A || op == 0xFC0B {
                let h, nip = vs_step_bulk(a, vs, m, ip, ctx, cold_stubs);
                handled = h; next_ip = nip;
            } else if op >= 0xFC00 && op <= 0xFC06 && op != 0xFC05 {
                let h, nip = vs_step_float(a, vs, m, ip, blocks, ctx, cold_stubs);
                handled = h; next_ip = nip;
            } else {
                let h, nip = vs_step_simd(a, vs, m, ip, blocks, ctx);
                handled = h; next_ip = nip;
            }
        } else if op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xBC && op <= 0xC4) {
            let h, nip = vs_step_conv(a, vs, m, ip, blocks, ctx, cold_stubs);
            handled = h; next_ip = nip;
        } else {
            let h, nip = vs_step(a, vs, m, ip, blocks, ctx, cold_stubs);
            handled = h; next_ip = nip;
        }
        if !handled { return ip, true; }
        ip = next_ip;
    }
    return ip, false;
}

fn vs_hr_load_u32(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], dst: u8, lid: u32) {
    let lr = vs.local_reg[lid];
    if lr >= 0 { x64_mov_rr(a, false, dst, lr as! u8); }
    else { x64_mov_rm(a, false, dst, RBP, vs_ldisp(vs, offsets, lid)); }
}

fn vs_hr_end_calc(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], end: const HrEnd&) {
    // Expects base upper bound (cutoff or max_cursor) in RCX; leaves 64-bit end in RAX.
    x64_mov_rr(a, true, RAX, RCX);
    for i in 0..end.n_locals {
        vs_hr_load_u32(a, vs, offsets, R11, end.locals[i]);
        x64_add_rr(a, true, RAX, R11);
    }
    if end.bias != 0 {
        if end.bias <= 0x7FFFFFFF {
            x64_add_ri(a, true, RAX, end.bias as! i32);
        } else if end.bias <= 0xFFFFFFFF {
            x64_mov_ri32(a, R11, end.bias as! u32);
            x64_add_rr(a, true, RAX, R11);
        } else {
            x64_mov_ri64(a, R11, end.bias);
            x64_add_rr(a, true, RAX, R11);
        }
    }
}

fn vs_emit_hr_entry_check(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    hr: const HrPlan&,
    span_offs: const i32[:],
    fallback_lbl: i64,
) {
    vs_flush(a, vs, offsets);
    if hr.is_counted {
        vs_hr_load_u32(a, vs, offsets, RAX, hr.counter);
        vs_hr_load_u32(a, vs, offsets, RDX, hr.cutoff);
        x64_cmp_rr(a, false, RAX, RDX);
        x64_jcc(a, CC_AE, fallback_lbl);
        x64_sub_rr(a, true, RDX, RAX);
        x64_sub_ri(a, true, RDX, 1);
        let sh = vs_power_of_two(hr.stride as u64);
        if sh > 0 {
            x64_shift_imm(a, true, 4, RDX, sh as! u8);
        } else if sh < 0 {
            x64_mov_ri32(a, R11, hr.stride);
            x64_imul_rr(a, true, RDX, R11);
        }
        vs_hr_load_u32(a, vs, offsets, RCX, hr.cursor);
        x64_add_rr(a, true, RCX, RDX);
        x64_mov_ri32(a, RDX, 0xFFFFFFFF);
        x64_cmp_rr(a, true, RCX, RDX);
        x64_jcc(a, CC_A, fallback_lbl);
    } else if !hr.is_direct_limit {
        vs_hr_load_u32(a, vs, offsets, RAX, hr.cursor);
        vs_hr_load_u32(a, vs, offsets, RCX, hr.cutoff);
        x64_mov_rr(a, false, RDX, RAX);
        x64_or_rr(a, false, RDX, RCX);
        x64_cmp_ri(a, false, RDX, 0x7FFFFFFF);
        x64_jcc(a, CC_A, fallback_lbl);
        x64_cmp_ri(a, false, RCX, hr.headroom as! i32);
        x64_jcc(a, CC_B, fallback_lbl);
    }
    for vw in hr.views {
        if hr.is_direct_limit { vs_hr_load_u32(a, vs, offsets, RCX, vw.cutoff); }
        vs_hr_end_calc(a, vs, offsets, vw);
        vs_hr_load_u32(a, vs, offsets, RDX, vw.key);
        x64_cmp_rr(a, true, RAX, RDX);
        x64_jcc(a, CC_A, fallback_lbl);
    }
    for sp, i in hr.spans {
        if hr.is_direct_limit { vs_hr_load_u32(a, vs, offsets, RCX, sp.cutoff); }
        vs_hr_end_calc(a, vs, offsets, sp);
        x64_mov_ri32(a, RDX, 0xFFFFFFFF);
        x64_cmp_rr(a, true, RAX, RDX);
        x64_jcc(a, CC_A, fallback_lbl);
        x64_alu_rm(a, true, 0x3B, RAX, R15, span_offs[i] + 8);
        x64_jcc(a, CC_A, fallback_lbl);
    }
}

fn vs_emit_hr_head_if(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    hr: const HrPlan&,
    blocks: X64Block[>..<]&,
) {
    vs_flush(a, vs, offsets);
    let el = x64_new_label(a);
    let els = x64_new_label(a);
    let lr_cut = vs.local_reg[hr.cutoff];
    if lr_cut >= 0 {
        x64_lea_disp_w(a, false, RAX, lr_cut as! u8, (0 - (hr.headroom as i64)) as! i32);
    } else {
        x64_mov_rm(a, false, RAX, RBP, vs_ldisp(vs, offsets, hr.cutoff));
        x64_sub_ri(a, false, RAX, hr.headroom as! i32);
    }
    let lr_cur = vs.local_reg[hr.cursor];
    if lr_cur >= 0 {
        x64_cmp_rr(a, false, lr_cur as! u8, RAX);
    } else {
        x64_mov_rm(a, false, RCX, RBP, vs_ldisp(vs, offsets, hr.cursor));
        x64_cmp_rr(a, false, RCX, RAX);
    }
    x64_jcc(a, CC_BE, els);
    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
}

fn vs_emit_hr_load(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    ins: wdec::Instruction,
    extra_off: i32,
    memory64: bool,
    addr_zext32: bool = false,
    dst_vlocal: i32 = -1,
    dst_vtee: bool = false,
) {
    let addr = vs_pop_raw(a, vs, offsets);
    var areg: u8 = 0;
    var aown = false;
    if memory64 {
        let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
        areg = r; aown = own;
    } else {
        areg = vs_vval_to_writable(a, vs, offsets, addr, false);
        aown = true;
        if addr.kind == VK_REG && !addr_zext32 { x64_mov_rr(a, false, areg, areg); }
    }
    let base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
    x64_mov_rm(a, true, base_reg, R15, extra_off);
    var disp: i32 = 0;
    if ins.u64_val <= 0x7FFFFFFF {
        disp = ins.u64_val as! i32;
    } else {
        x64_mov_ri32(a, R11, ins.u64_val as! u32);
        x64_add_rr(a, true, base_reg, R11);
    }
    let op = ins.opcode;
    if op == 0xfd00 {
        if dst_vlocal >= 0 {
            let tidx = dst_vlocal as u32;
            if vs.stack.len > 0 { vs_detach_vlocal(a, vs, offsets, tidx); }
            vs_vpair_kill_if(vs, tidx);
            let txr = vs.vlocal_reg[tidx] as! u8;
            x64_movdqu_idx_d(a, txr, base_reg, areg, disp);
            vs_free_reg(vs, base_reg);
            if aown { vs_free_reg(vs, areg); }
            if dst_vtee { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: tidx, .. }); }
            return;
        }
        let dst_x = vs_alloc_xmm(a, vs, offsets);
        x64_movdqu_idx_d(a, dst_x, base_reg, areg, disp);
        vs_free_reg(vs, base_reg);
        if aown { vs_free_reg(vs, areg); }
        vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
    } else {
        let dst = base_reg;
        if op == 0x28 || op == 0x2A || op == 0x35 { x64_load_idx32_d(a, dst, base_reg, areg, disp); }
        else if op == 0x29 || op == 0x2B { x64_load_idx64_d(a, dst, base_reg, areg, disp); }
        else if op == 0x2C { x64_load_idx8_sx_d(a, false, dst, base_reg, areg, disp); }
        else if op == 0x2D || op == 0x31 { x64_load_idx8_zx_d(a, dst, base_reg, areg, disp); }
        else if op == 0x2E { x64_load_idx16_sx_d(a, false, dst, base_reg, areg, disp); }
        else if op == 0x2F || op == 0x33 { x64_load_idx16_zx_d(a, dst, base_reg, areg, disp); }
        else if op == 0x30 { x64_load_idx8_sx_d(a, true, dst, base_reg, areg, disp); }
        else if op == 0x32 { x64_load_idx16_sx_d(a, true, dst, base_reg, areg, disp); }
        else { x64_load_idx32_sx64_d(a, dst, base_reg, areg, disp); }
        if aown { vs_free_reg(vs, areg); }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
    }
}
