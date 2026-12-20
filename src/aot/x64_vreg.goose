namespace waot;

import std;
import aot.native_guards;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;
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

const VS_PIN_REGS: u8[5] = [3, 8, 9, 10, 6]; // RBX, R8, R9, R10, RSI (all callee-saved!)
const VS_SCRATCH_REGS: u8[5] = [0, 1, 2, 7, 11]; // RAX, RCX, RDX, RDI, R11
const VS_XMM_SCRATCH: u8[4] = [0, 1, 2, 3]; // XMM0..XMM3
const VS_XMM_PIN: u8[12] = [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]; // XMM4..XMM15

struct VVal {
    kind: u8 = 0,
    reg: u8 = 0,
    is64: bool = false,
    local_idx: u32 = 0,
    imm: u64 = 0,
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
    mode: u8 = 0, // 0=pinned_reg, 1=imm, 2=[rbp+disp]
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
    extract_lane: i8 = -1, // -1=none, 0=lane0->RAX, 1=lane1->RAX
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
    mem_grow_lbl: i64 = -1,
    mem_grow_used: bool = false,
    guards: ColdGuardStub[>..] = [],
    chain: GuardChainStep[>..] = [],
    traps: ColdTrapStub[>..] = [],
    calls: ColdCallStub[>..] = [],
    call_args: ColdCallArg[>..] = [],
}

const IL_DEAD_DEF: u8 = 1;
const IL_BB_ONLY: u8 = 2;
const IL_LAST_USE: u8 = 4;

root struct X64VState {
    reuse: X64CheckReuse = X64CheckReuse {},
    inline_budget: i64 = 384,
    // End of a packed field sequence and its available copy source in XMM8..9.
    packed_store_end: i64 = -1,
    packed_base: u32 = 0,
    packed_bytes: u64 = 0,
    active: bool = false,
    save_heights: bool = false,
    stack: VVal[>..] = [],
    live_mask: u32 = 0,
    pinned_mask: u32 = 0,
    xmm_live_mask: u32 = 0,
    xmm_pinned_mask: u32 = 0,
    // Per-local mapping: -1 = stack slot [RBP - offsets[i+1]], >=0 = GP reg number
    local_reg: i8[>..] = [],
    local_ro: bool[>..] = [],
    local_forward: bool[>..] = [],
    local_two_use: bool[>..] = [],
    local_needs_zero: bool[>..] = [],
    // Per-local mapping for v128 locals: -1 = stack slot, >=0 = XMM reg number (4..15)
    vlocal_reg: i8[>..] = [],
    // List of pinned local indices (all callee-saved across defined Wasm calls!)
    pinned_locals: u32[>..] = [],
    pinned_vlocals: u32[>..] = [],
    vpin_first: i64[>..] = [],
    vpin_last: i64[>..] = [],
    // Exact list of GP regs saved/restored in prologue/epilogue/tail-calls
    saved_regs: u8[>..] = [],
    local_disp: i32[>..] = [],
    save_base_disp: i32 = 0,
    has_clobbers: bool = false,
    has_shared_regs: bool = false,
    callee_saved_calls: bool = true,
    store_mode: bool = false,
    min_mem0_bytes: u64 = 0,
    // Fast internal register ABI: 0=stack ABI, 1=fast void, 2=fast scalar(RAX), 3=fast v128(XMM0)
    fast_ret_kind: u8 = 0,
    fast_epilogue_lbl: i64 = -1,
    in_hr: bool = false,
    // Scoped proven memory-0 headroom bounds: local[idx] + bound_val[idx] <= R13
    single_def_ip: i64[>..] = [],
    bound_val: u64[>..] = [],
    bound_active: u32[>..] = [],
    bound_alias: i32[>..] = [],
    bound_alias_list: u32[>..] = [],
    bound_log_idx: u32[>..] = [],
    bound_log_old: u64[>..] = [],
    bound_marks: i64[>..] = [],
    bound_mods: u32[>..] = [],
    bound_mod_marks: i64[>..] = [],
    // Scoped proven headroom for `(immutable_base + C)` expressions (preserves exact u64 wrap semantics!)
    boff_base: u32[>..] = [],
    boff_add: u64[>..] = [],
    boff_val: u64[>..] = [],
    boff_marks: i64[>..] = [],
    // Basic-block write-back v128 cache in unused XMM4..XMM15 (zero call spills; preserved by ColdCallStub!)
    vcache_regs: i8[4] = [-1, -1, -1, -1],
    vcache_locals: i32[4] = [-1, -1, -1, -1],
    vcache_dirty: bool[4] = [false, false, false, false],
    vcache_bb_only: bool[4] = [false, false, false, false],
    vcache_count: i32 = 0,
    vcache_next: i32 = 0,
    v_bb_only: bool[>..] = [],
    // Basic-block write-back GP scratch-reg local cache: gp_cache[r] = unpinned scalar local idx, or -1
    gp_cache: i32[16] = [-1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1],
    gp_dirty: bool[16] = [false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false],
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
    insn_liveness: u8[>..] = [],
}

fn vs_insn_live(vs: const X64VState&, ip: i64) -> u8 {
    let rel = ip - vs.body_start;
    if rel >= 0 && rel < vs.insn_liveness.len { return vs.insn_liveness[rel]; }
    return 0;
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
    vs_gpconst_clear(vs);
    if !vs.gp_cache_dirty { return; }
    vs.gp_cache[RAX] = -1; vs.gp_dirty[RAX] = false;
    vs.gp_cache[RCX] = -1; vs.gp_dirty[RCX] = false;
    vs.gp_cache[RDX] = -1; vs.gp_dirty[RDX] = false;
    vs.gp_cache[RDI] = -1; vs.gp_dirty[RDI] = false;
    vs.gp_cache[R11] = -1; vs.gp_dirty[R11] = false;
    vs.gp_cache_dirty = false;
}

fn vs_gpcache_evict_reg(a: X64Asm&, vs: X64VState&, offsets: const i32[:], r: u8) {
    if !vs.gp_cache_dirty { return; }
    if vs.gp_dirty[r] && vs.gp_cache[r] >= 0 {
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, vs.gp_cache[r] as u32), r);
        vs.gp_dirty[r] = false;
    }
    vs.gp_cache[r] = -1;
}

fn vs_gpcache_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    vs_gpconst_flush(a, vs, offsets, at_cf);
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
    vs_gpconst_flush_local(a, vs, offsets, idx);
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
    vs_gpconst_kill(vs, idx);
    if !vs.gp_cache_dirty { return; }
    let t = idx as i32;
    if vs.gp_cache[RAX] == t { vs.gp_cache[RAX] = -1; vs.gp_dirty[RAX] = false; }
    if vs.gp_cache[RCX] == t { vs.gp_cache[RCX] = -1; vs.gp_dirty[RCX] = false; }
    if vs.gp_cache[RDX] == t { vs.gp_cache[RDX] = -1; vs.gp_dirty[RDX] = false; }
    if vs.gp_cache[RDI] == t { vs.gp_cache[RDI] = -1; vs.gp_dirty[RDI] = false; }
    if vs.gp_cache[R11] == t { vs.gp_cache[R11] = -1; vs.gp_dirty[R11] = false; }
}

fn vs_gpcache_set(a: X64Asm&, vs: X64VState&, offsets: const i32[:], r: u8, idx: u32, dirty: bool = false) {
    if (vs.pinned_mask & vs_reg_bit(r)) != 0 || vs.local_reg[idx] >= 0 { return; }
    if vs.gp_dirty[r] && vs.gp_cache[r] >= 0 && vs.gp_cache[r] != (idx as i32) {
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, vs.gp_cache[r] as u32), r);
        vs.gp_dirty[r] = false;
    }
    vs_gpcache_kill_local(vs, idx);
    vs.gp_cache[r] = idx as i32;
    vs.gp_dirty[r] = dirty;
    vs.gp_cache_dirty = true;
}

fn vs_gpcache_find(vs: const X64VState&, idx: u32, avoid_mask: u32 = 0) -> i32 {
    if !vs.gp_cache_dirty { return -1; }
    let t = idx as i32;
    for r in VS_SCRATCH_REGS {
        if vs.gp_cache[r] == t && (avoid_mask & vs_reg_bit(r)) == 0 { return r as i32; }
    }
    return -1;
}

fn vs_vcache_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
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
    for i in 0..vs.vcache_count {
        vs.vcache_locals[i] = -1;
        vs.vcache_dirty[i] = false;
        vs.vcache_bb_only[i] = false;
    }
}

fn vs_vcache_flush_clear(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    vs_vcache_flush(a, vs, offsets, at_cf);
    vs_vcache_clear(vs);
}

fn vs_vcache_flush_local(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32) {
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
    let target = idx as i32;
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] == target { return vs.vcache_regs[i] as i32; }
    }
    return -1;
}

fn vs_vcache_kill(vs: X64VState&, idx: u32) {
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
    for i in 0..vs.vcache_count {
        if vs.vcache_locals[i] == target { slot = i; break; }
    }
    if slot < 0 {
        for i in 0..vs.vcache_count {
            if vs.vcache_locals[i] < 0 { slot = i; break; }
        }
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

fn vs_bound_reset_all(vs: X64VState&) {
    vs_gpcache_clear(vs);
    for k in vs.bound_active { vs.bound_val[k] = 0; }
    vs.bound_active.clear();
    vs_bound_clear_aliases(vs);
    vs.bound_log_idx.clear();
    vs.bound_log_old.clear();
    vs.bound_marks.clear();
    vs.bound_mods.clear();
    vs.bound_mod_marks.clear();
    vs.boff_base.clear();
    vs.boff_add.clear();
    vs.boff_val.clear();
    vs.boff_marks.clear();
}

fn vs_bound_set_val(vs: X64VState&, idx: u32, val: u64) {
    let old = vs.bound_val[idx];
    if old == val { return; }
    if old == 0 && val != 0 { vs.bound_active.push(idx); }
    vs.bound_log_idx.push(idx);
    vs.bound_log_old.push(old);
    vs.bound_val[idx] = val;
}

fn vs_bound_record(vs: X64VState&, idx: u32, sum: u64) {
    if vs.in_hr || (idx as i64) >= vs.bound_val.len { return; }
    if sum > vs.bound_val[idx] { vs_bound_set_val(vs, idx, sum); }
    let al = vs.bound_alias[idx];
    if al >= 0 && sum > vs.bound_val[al] { vs_bound_set_val(vs, al as u32, sum); }
}

fn vs_bound_kill(vs: X64VState&, idx: u32) {
    if vs.in_hr || (idx as i64) >= vs.bound_val.len { return; }
    if vs.bound_val[idx] != 0 { vs_bound_set_val(vs, idx, 0); }
    vs_boff_kill(vs, idx);
    if vs.bound_alias_list.len > 0 {
        let tid = idx as i32;
        for k in vs.bound_alias_list {
            if k == idx || vs.bound_alias[k] == tid { vs.bound_alias[k] = -1; }
        }
    }
    if vs.bound_mod_marks.len > 0 { vs.bound_mods.push(idx); }
}

fn vs_bound_copy(vs: X64VState&, dst: u32, src: u32) {
    if vs.in_hr || dst == src || (dst as i64) >= vs.bound_val.len || (src as i64) >= vs.bound_val.len { return; }
    vs_bound_kill(vs, dst);
    let sb = vs.bound_val[src];
    if sb > 0 { vs_bound_set_val(vs, dst, sb); }
    vs.bound_alias[dst] = src as i32;
    vs.bound_alias_list.push(dst);
}

fn vs_enter_block(vs: X64VState&, is_loop: bool, loop_ip: i64 = -1) {
    if vs.in_hr {
        if is_loop {
            vs_vcache_clear(vs);
            vs_gpcache_clear(vs);
        }
        return;
    }
    vs_bound_clear_aliases(vs);
    vs.bound_marks.push(vs.bound_log_idx.len);
    vs.bound_mod_marks.push(vs.bound_mods.len);
    vs.boff_marks.push(vs.boff_base.len);
    if is_loop {
        vs_vcache_clear(vs);
        vs_gpcache_clear(vs);
        for idx in vs.bound_active {
            if vs.bound_val[idx] == 0 { continue; }
            let sd = vs.single_def_ip[idx];
            if sd < 0 || (loop_ip >= 0 && sd >= loop_ip) || (loop_ip < 0 && sd != 0) {
                vs_bound_set_val(vs, idx, 0);
            }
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
            vs.gp_cache[r] = lid;
            vs.gp_dirty[r] = false;
            vs.gp_cache_dirty = true;
        }
    }
    for i in 0..vs.vcache_count {
        let vl = blk.else_vc[i];
        if vl >= 0 {
            vs.vcache_locals[i] = vl;
            vs.vcache_dirty[i] = false;
            vs.vcache_bb_only[i] = false;
        }
    }
}

fn vs_on_else(vs: X64VState&, blk: const X64Block& = X64Block {}) {
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);
    vs_restore_block_cache(vs, blk);
    if vs.in_hr || vs.bound_marks.len == 0 { return; }
    vs_bound_clear_aliases(vs);
    let mark = vs.bound_marks[vs.bound_marks.len - 1];
    while vs.bound_log_idx.len > mark {
        let idx = vs.bound_log_idx.pop();
        vs.bound_val[idx] = vs.bound_log_old.pop();
    }
    if vs.boff_marks.len > 0 {
        let bm = vs.boff_marks[vs.boff_marks.len - 1];
        vs.boff_base.resize(bm, 0);
        vs.boff_add.resize(bm, 0);
        vs.boff_val.resize(bm, 0);
    }
}

fn vs_on_end(vs: X64VState&) {
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);
    if vs.in_hr || vs.bound_marks.len == 0 { return; }
    vs_bound_clear_aliases(vs);
    let mark = vs.bound_marks.pop();
    while vs.bound_log_idx.len > mark {
        let idx = vs.bound_log_idx.pop();
        vs.bound_val[idx] = vs.bound_log_old.pop();
    }
    if vs.boff_marks.len > 0 {
        let bm = vs.boff_marks.pop();
        vs.boff_base.resize(bm, 0);
        vs.boff_add.resize(bm, 0);
        vs.boff_val.resize(bm, 0);
    }
    if vs.bound_mod_marks.len > 0 {
        let mmark = vs.bound_mod_marks.pop();
        for i in mmark..vs.bound_mods.len {
            let idx = vs.bound_mods[i];
            if vs.bound_val[idx] != 0 { vs_bound_set_val(vs, idx, 0); }
            vs_boff_kill(vs, idx);
        }
        if vs.bound_mod_marks.len == 0 { vs.bound_mods.clear(); }
    }
}

fn vs_on_sc_merge(vs: X64VState&) {
    vs_vcache_clear(vs);
    vs_gpcache_clear(vs);
    if vs.in_hr || vs.bound_marks.len == 0 { return; }
    vs_bound_clear_aliases(vs);
    let mark = vs.bound_marks[vs.bound_marks.len - 1];
    while vs.bound_log_idx.len > mark {
        let idx = vs.bound_log_idx.pop();
        vs.bound_val[idx] = vs.bound_log_old.pop();
    }
    if vs.boff_marks.len > 0 {
        let bm = vs.boff_marks[vs.boff_marks.len - 1];
        vs.boff_base.resize(bm, 0);
        vs.boff_add.resize(bm, 0);
        vs.boff_val.resize(bm, 0);
    }
    if vs.bound_mod_marks.len > 0 {
        let mmark = vs.bound_mod_marks[vs.bound_mod_marks.len - 1];
        for i in mmark..vs.bound_mods.len {
            let idx = vs.bound_mods[i];
            if vs.bound_val[idx] != 0 { vs_bound_set_val(vs, idx, 0); }
            vs_boff_kill(vs, idx);
        }
    }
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
        // Save any live scratch regs that were below args at the call site
        for r in VS_SCRATCH_REGS {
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
        // Restore live scratch regs in reverse order
        var idx: i64 = 4;
        while idx >= 0 {
            let r = VS_SCRATCH_REGS[idx];
            if (stub.live_below & vs_reg_bit(r)) != 0 { x64_pop(a, r); }
            idx -= 1;
        }
        if common >= 0 { x64_ret(a); } else { x64_jmp(a, stub.resume_lbl); }
    }
    for t in pool.traps {
        x64_bind(a, t.cold_lbl);
        if t.has_arg {
            x64_push_imm32(a, t.arg0 as! i32);
        }
        x64_call(a, t.func_lbl);
        x64_jmp(a, pool.traps_unreachable);
    }
    for c in pool.calls {
        x64_bind(a, c.cold_lbl);
        for r in VS_SCRATCH_REGS {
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
        for k in 0..(c.args_len as i64) {
            let arg = pool.call_args[(c.args_start as i64) + k];
            let dst = VS_FAST_ARGS[k];
            if arg.mode == 0 {
                if dst != arg.reg { x64_mov_rr(a, true, dst, arg.reg); }
            } else if arg.mode == 1 {
                x64_mov_ri_opt(a, arg.is64, dst, arg.imm);
            } else {
                x64_mov_rm(a, true, dst, RBP, arg.disp);
            }
        }
        x64_call(a, c.fast_lbl);
        if c.extract_lane == 0 {
            x64_movq_gpr_xmm(a, RAX, 0);
        } else if c.extract_lane == 1 {
            x64_pextrq(a, RAX, 0, 1);
        } else if c.ret_xmm > 0 {
            x64_sse_op(a, 0x66, 0x6F, c.ret_xmm as! u8, 0);
        }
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
        var idx: i64 = 4;
        while idx >= 0 {
            let r = VS_SCRATCH_REGS[idx];
            if (c.live_below & vs_reg_bit(r)) != 0 { x64_pop(a, r); }
            idx -= 1;
        }
        x64_jmp(a, c.resume_lbl);
    }
}

// Shared module-level fast memory.copy helper for memory 0.
// ABI: RDI = dst (zext if mem32), R11 = src (zext if mem32), RCX = len (zext if mem32).
// Preserves all callee-saved GP regs [RBX, R8, R9, R10, RSI] and XMM4..XMM15.
fn vs_emit_fast_memcpy_helper(a: X64Asm&, lbl: i64, trap_lbl: i64) {
    x64_bind(a, lbl);
    x64_mov_rr(a, true, RAX, R11);
    x64_add_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_B, trap_lbl);
    x64_cmp_rr(a, true, RAX, R13);
    x64_jcc(a, CC_A, trap_lbl);
    x64_mov_rr(a, true, RAX, RDI);
    x64_add_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_B, trap_lbl);
    x64_cmp_rr(a, true, RAX, R13);
    x64_jcc(a, CC_A, trap_lbl);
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
    // Non-overlapping or forward-overlapping (dst < src): 64-byte XMM loop + tail dispatch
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
    x64_push(a, RSI);
    x64_mov_rr(a, true, RSI, R11);
    x64_add_rr(a, true, RSI, RCX);
    x64_add_rr(a, true, RDI, RCX);
    x64_sub_ri(a, true, RSI, 1);
    x64_sub_ri(a, true, RDI, 1);
    a.code.push(0xFD); // std
    a.code.append("\xf3\xa4"); // rep movsb
    a.code.push(0xFC); // cld
    x64_pop(a, RSI);
    x64_ret(a);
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
            x64_add_rr(a, true, RDI, R13);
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
    x64_mov_rr(a, true, R13, RDX);
    if update_extra0 {
        x64_mov_mr(a, true, R15, extra0_off, R13);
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
    return cs.allow_traps || (cs.traps_unreachable >= 0 && !spectre && !vs.save_heights);
}

// Match `if(void) { [i32.const imm; call f | call f]; unreachable } end`.
// Returns (consumed_insns, func_idx_or_neg1, arg0, has_arg).
fn vs_match_cold_trap(m: const wdec::Module&, ip: i64, ins_end: i64, calls: bool = true) -> i64, i64, u32, bool {
    if ip >= ins_end { return 0, -1, 0, false; }
    let i0 = m.insns[ip];
    if i0.opcode != 0x04 || i0.imm_kind != wdec::IMM_BLOCK || (i0.u64_val as! i64) != -64 {
        return 0, -1, 0, false;
    }
    if ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x00 && m.insns[ip + 2].opcode == 0x0B {
        return 3, -1, 0, false;
    }
    if !calls { return 0, -1, 0, false; }
    if ip + 3 < ins_end && m.insns[ip + 1].opcode == 0x10 && m.insns[ip + 2].opcode == 0x00 && m.insns[ip + 3].opcode == 0x0B {
        let fi = m.insns[ip + 1].a;
        let tidx, ok = wdec::mod_func_type_idx(m, fi);
        if ok && m.subtypes[tidx].len1 == 0 && m.subtypes[tidx].len2 == 0 {
            return 4, fi as i64, 0, false;
        }
    }
    if ip + 4 < ins_end && m.insns[ip + 1].opcode == 0x41 && m.insns[ip + 2].opcode == 0x10
        && m.insns[ip + 3].opcode == 0x00 && m.insns[ip + 4].opcode == 0x0B {
        let fi = m.insns[ip + 2].a;
        let tidx, ok = wdec::mod_func_type_idx(m, fi);
        if ok && m.subtypes[tidx].len1 == 1 && m.subtypes[tidx].len2 == 0
            && m.val_types[m.subtypes[tidx].start1].kind != wtype::ValKind.V128 {
            return 5, fi as i64, m.insns[ip + 1].a, true;
        }
    }
    return 0, -1, 0, false;
}

// Match `[cmp_result] <pure non-trapping ops> 0x72(i32.or) [<pure ops> 0x72]* <cold_trap>`.
// Returns (matched, tfi, targ, thas).
fn vs_match_or_cold_trap(vs: const X64VState&, m: const wdec::Module&,
                         start_ip: i64, ins_end: i64, calls: bool) -> bool, i64, u32, bool {
    let lim = if start_ip + 48 < ins_end { start_ip + 48 } else { ins_end };
    var h: i64 = 1;
    var or_count: i64 = 0;
    var p = start_ip;
    while p < lim {
        let op = m.insns[p].opcode;
        if op == 0x20 || op == 0x23 || op == 0x41 || op == 0x42 {
            h += 1;
        } else if op >= 0x28 && op <= 0x35 && p > start_ip && m.insns[p-1].opcode == 0x20 {
            // Only skip a non-shared read already covered by a dominating
            // memory-0 check. Otherwise its trap must precede unreachable.
            let idx = m.insns[p-1].a;
            let load = m.insns[p];
            let width = vs_scalar_load_width(op);
            if calls || vs.in_hr || load.b != 0 || m.memories.len == 0 || m.memories[0].shared || idx >= vs.bound_val.len ||
                load.u64_val > 0x7FFFFFFF - width || vs.bound_val[idx] < load.u64_val + width {
                return false, -1, 0, false;
            }
        } else if op == 0x45 || op == 0x50 || op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xC0 && op <= 0xC4) {
            if h < 2 { return false, -1, 0, false; }
        } else if op == 0x6A || op == 0x6B || op == 0x6C || (op >= 0x71 && op <= 0x76)
            || op == 0x7C || op == 0x7D || op == 0x7E || (op >= 0x83 && op <= 0x88)
            || (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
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

// Move 0..5 scalar call arguments from `args` into VS_FAST_ARGS[0..n-1] using parallel mov/xchg.
fn vs_place_fast_args(a: X64Asm&, vs: X64VState&, offsets: const i32[:], args: const VVal[:], n: i64) {
    var src_reg: i8[5] = [-1, -1, -1, -1, -1];
    for i in 0..n {
        if args[i].kind == VK_REG {
            src_reg[i] = args[i].reg as! i8;
        }
    }
    // Phase 1: Place all VK_REG args into their target VS_FAST_ARGS[i] registers.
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
                x64_mov_rr(a, true, VS_FAST_ARGS[i], src_reg[i] as! u8);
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
    // Phase 2: Materialize VK_LOCAL and VK_IMM args directly into their target VS_FAST_ARGS[i].
    for i in 0..n {
        let av = args[i];
        let dst = VS_FAST_ARGS[i];
        if av.kind == VK_LOCAL {
            let lr = vs.local_reg[av.local_idx];
            if lr >= 0 { x64_mov_rr(a, true, dst, lr as! u8); }
            else { x64_mov_rm(a, true, dst, RBP, vs_ldisp(vs, offsets, av.local_idx)); }
        } else if av.kind == VK_IMM {
            x64_mov_ri_opt(a, av.is64, dst, av.imm);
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
    } else if v.kind == VK_IMM {
        x64_mov_ri_opt(a, v.is64, dst, v.imm);
    } else if v.kind == VK_LOCAL {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, true, dst, lr as! u8); }
        else { x64_mov_rm(a, true, dst, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
    }
}

// Load fast-ABI return value into RAX (kind==2), XMM0 (kind==3), or RAX+RDX (kind==4) and clear vstack.
fn vs_emit_fast_ret_val(a: X64Asm&, vs: X64VState&, offsets: const i32[:], kind: u8) {
    if kind == 2 {
        if vs.stack.len > 0 {
            let v = vs.stack.pop();
            if v.kind == VK_REG {
                if v.reg != RAX { x64_mov_rr(a, true, RAX, v.reg); }
            } else if v.kind == VK_IMM {
                x64_mov_ri_opt(a, v.is64, RAX, v.imm);
            } else if v.kind == VK_LOCAL {
                let lr = vs.local_reg[v.local_idx];
                if lr >= 0 { x64_mov_rr(a, true, RAX, lr as! u8); }
                else {
                    let cr = vs_gpcache_find(vs, v.local_idx);
                    if cr >= 0 { x64_mov_rr(a, true, RAX, cr as! u8); }
                    else { x64_mov_rm(a, true, RAX, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                }
            }
        } else {
            x64_pop(a, RAX);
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

// Direct calls can use register entries when the function has no tail calls.
fn vs_prepare_fast_abi(a: X64Asm&, m: const wdec::Module&, fast_lbls: i64[>..]&, library: bool = false) {
    fast_lbls.clear();
    let total = wdec::mod_total_funcs(m);
    fast_lbls.resize(total, -1);
    // A checked library needs a stack entry for exported and indirect
    // calls. Only pay for a second entry where there is a direct caller.
    var direct: bool[>..] = [];
    if library {
        direct.resize(total, false);
        for ins in m.insns {
            if ins.opcode == 0x10 { direct[ins.a] = true; }
        }
    }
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
            if !vs_library_signature(m, ty) { continue; }
            let code = m.insns[body.insns_start..body.insns_start+body.insns_len];
            if !vs_numeric_leaf(code) && !vs_guarded_leaf(code) { continue; }
            vs_note_checked(a,m,fidx,ty,code);
            if body.locals_len == 0 { numeric_plan(a, m, fidx, ty, code); }
            fast_lbls[fidx] = x64_new_label(a);
            continue;
        }
        var eligible = true;
        for ip in body.insns_start..(body.insns_start + body.insns_len) {
            let op = m.insns[ip].opcode;
            if op == 0x12 || op == 0x13 || op == 0x15 { eligible = false; break; }
        }
        if !eligible { continue; }
        fast_lbls[fidx] = x64_new_label(a);
    }
}

fn vs_fits_i32(v: u64) -> bool {
    return ((v as! i32) as i64 as! u64) == v;
}

fn vs_reg_bit(r: u8) -> u32 {
    return (1 as u32) << (r as u32);
}

fn vs_is_scalar_local(offsets: const i32[:], idx: u32) -> bool {
    let i = idx as i64;
    return i >= 0 && i + 1 < offsets.len && offsets[i + 1] - offsets[i] == 8;
}

fn vs_is_v128_local(offsets: const i32[:], idx: u32) -> bool {
    let i = idx as i64;
    return i >= 0 && i + 1 < offsets.len && offsets[i + 1] - offsets[i] == 16;
}

fn vs_clobbers_xmm(ins: const wdec::Instruction&) -> bool {
    let op = ins.opcode;
    if op == 0xFC0B { return false; }
    if op == 0xFC0A && ins.a == ins.b { return false; }
    return op == 0x10 || op == 0x11 || op == 0x14 || op == 0x40 || op == 0x25 || op == 0x26
        || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFE00 && op <= 0xFE4E)
        || (op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E);
}

fn vs_ldisp(vs: const X64VState&, offsets: const i32[:], idx: u32) -> i32 {
    if vs.local_disp.len != 0 { return vs.local_disp[idx]; }
    return 0 - offsets[(idx as i64) + 1];
}

// A tail jump to a host wrapper skips the caller's epilogue on return.
// Its volatile registers can therefore change across any chain of direct
// calls ending there. Use caller saves throughout such modules.
fn vs_has_host_tail(m: const wdec::Module&) -> bool {
    return m.imported_funcs != 0 && m.saw_host_tail;
}

// Use the same rule for prologue saves and per-instruction reloads.
// Otherwise a reload can read a parameter slot that was never initialized.
fn vs_clobbers(ins: const wdec::Instruction&, imports: u32, callee_saved: bool, no_store: bool = false) -> bool {
    let op = ins.opcode;
    if op == 0x10 { return !callee_saved || ins.a < imports; }
    if op == 0xFC0B { return false; }
    if op == 0xFC0A && ins.a == ins.b { return false; }
    if no_store && ((op == 0x40 && ins.a == 0) || op == 0x25 || op == 0x26) { return false; }
    return op == 0x11 || op == 0x14 || op == 0x40 || op == 0x25 || op == 0x26
        || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFE00 && op <= 0xFE4E)
        || (op >= 0xFB00 && op <= 0xFBFF)
        || (op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E);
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

// Pre-scan body to pick hottest scalar & v128 locals (loop-weighted) into pinned regs.
fn vs_init(
    vs: X64VState&,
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
) {
    vs.active = true;
    vs.store_mode = !no_store;
    vs.save_heights = m.bodies[body_idx].needs_stack_restore;
    vs.min_mem0_bytes = min_mem0;
    vs.callee_saved_calls = callee_saved_calls;
    vs.local_reg.resize(total_locs, -1);
    vs.local_ro.resize(total_locs, true);
    vs.local_forward.resize(total_locs, false);
    vs.local_two_use.resize(total_locs, false);
    vs.local_needs_zero.resize(total_locs, false);
    vs.param_used.resize(nparams, false);
    vs.param_bb_only.resize(nparams, false);
    vs.param_needs_home.resize(nparams, false);
    vs.vlocal_reg.resize(total_locs, -1);
    vs.v_bb_only.resize(total_locs, false);
    vs.single_def_ip.resize(total_locs, -1);
    vs.bound_val.resize(total_locs, 0);
    vs.bound_alias.resize(total_locs, -1);

    let body = m.bodies[body_idx];
    let body_end = body.insns_start + body.insns_len;
    var weights: i64[>..] = [];
    weights.resize(total_locs, 0);
    var def_count: i64[>..] = [];
    var use_count: i64[>..] = [];
    var def_ip: i64[>..] = [];
    var use_ip: i64[>..] = [];
    var must_def: bool[>..] = [];
    var def_log: u32[>..] = [];
    var scope_marks: i64[>..] = [];
    def_count.resize(total_locs, 0);
    use_count.resize(total_locs, 0);
    def_ip.resize(total_locs, -1);
    use_ip.resize(total_locs, -1);
    must_def.resize(total_locs, false);
    for i in 0..nparams { must_def[i] = true; }
    var first_ip: i64[>..] = [];
    var last_ip: i64[>..] = [];
    first_ip.resize(total_locs, -1);
    last_ip.resize(total_locs, -1);
    var loop_stack: i64[>..] = [];
    var loop_starts: i64[>..] = [];
    var loop_ends: i64[>..] = [];
    var gp_clobber_ips: i64[>..] = [];
    var xmm_clobber_ips: i64[>..] = [];
    var f_kind: u8[>..] = [];
    var f_lid: i64[>..] = [];
    var end_kinds: u8[>..] = [];
    var end_lids: i64[>..] = [];
    var nloops: i64 = 0;
    var has_try = false;
    var loop_depth: i64 = 0;
    var if_in_loop: i64 = 0;
    var block_kind: u8[>..] = []; // 0 = block/try/if-outside-loop, 1 = loop, 2 = if-inside-loop
    var clobber_count: i64 = 0;
    var xmm_clobber_weight: i64 = 0;
    var has_any_call = false;
    var uses_r14 = false;
    var uses_r15 = false;
    let use_cold_calls = allow_cold_traps && !vs.save_heights && callee_saved_calls && fast_lbls.len > 0 && roles.len <= 1;
    let use_cold_guards = allow_cold_traps && !vs.save_heights && guard_funcs.len > 0 && roles.len <= 1;

    for ip in body.insns_start..body_end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x02 || op == 0x1F {
            block_kind.push(0);
            scope_marks.push(def_log.len);
            if op == 0x1F { has_try = true; has_any_call = true; f_kind.push(3); } else { f_kind.push(0); }
            f_lid.push(-1);
        } else if op == 0x04 {
            if loop_depth > 0 {
                block_kind.push(2);
                if_in_loop += 1;
            } else {
                block_kind.push(0);
            }
            scope_marks.push(def_log.len);
            var fk: u8 = 2;
            if use_cold_calls {
                let ck, _, _, _, _, _ = vs_match_cold_call(m, offsets, fast_lbls, ip, body_end);
                if ck != 0 { fk = 4; }
            }
            f_kind.push(fk);
            f_lid.push(-1);
        } else if op == 0x03 {
            block_kind.push(1);
            loop_depth += 1;
            loop_stack.push(ip);
            scope_marks.push(def_log.len);
            f_kind.push(1);
            f_lid.push(nloops);
            nloops += 1;
        } else if op == 0x05 {
            if scope_marks.len > 0 {
                let mark = scope_marks[scope_marks.len - 1];
                while def_log.len > mark {
                    must_def[def_log.pop()] = false;
                }
            }
        } else if op == 0x0B {
            if f_kind.len > 0 {
                end_kinds.push(f_kind.pop());
                end_lids.push(f_lid.pop());
            }
            if block_kind.len > 0 {
                let k = block_kind.pop();
                if k == 1 {
                    loop_depth -= 1;
                    if loop_stack.len > 0 {
                        loop_starts.push(loop_stack.pop());
                        loop_ends.push(ip);
                    }
                } else if k == 2 { if_in_loop -= 1; }
            }
            if scope_marks.len > 0 {
                let mark = scope_marks.pop();
                while def_log.len > mark {
                    must_def[def_log.pop()] = false;
                }
            }
        } else if op >= 0x20 && op <= 0x22 {
            let idx = ins.a as i64;
            if idx < total_locs {
                if first_ip[idx] < 0 { first_ip[idx] = ip; }
                last_ip[idx] = ip;
                let eff = if if_in_loop > 0 {
                    if loop_depth > if_in_loop { loop_depth - if_in_loop } else { 1 }
                } else { loop_depth };
                let sh: u32 = if eff > 4 { 12 } else { (eff * 3) as u32 };
                weights[idx] += (1 as i64) << sh;
                // Favor integer recurrences over equally frequent temporaries.
                // Spilling a loop-carried result delays the next iteration.
                if op == 0x21 && loop_stack.len > 0 && use_count[idx] > 0 &&
                    use_ip[idx] >= loop_stack[loop_stack.len-1] {
                    let prev = m.insns[ip-1].opcode;
                    if (prev >= 0x6A && prev <= 0x78) || (prev >= 0x7C && prev <= 0x8A) {
                        weights[idx] += (1 as i64) << sh;
                    }
                }
                if op == 0x20 {
                    use_count[idx] += 1;
                    use_ip[idx] = ip;
                    if !must_def[idx] { vs.local_needs_zero[idx] = true; }
                } else {
                    def_count[idx] += 1;
                    def_ip[idx] = ip;
                    vs.local_ro[idx] = false;
                    if !must_def[idx] {
                        must_def[idx] = true;
                        def_log.push(idx as u32);
                    }
                }
            }
        } else {
            if op == 0x10 || op == 0x11 || op == 0x12 || op == 0x13 || op == 0x14 || op == 0x15
                || op == 0x08 || op == 0x0A {
                has_any_call = true;
            }
            if op == 0x23 || op == 0x24 { uses_r14 = true; }
            if op == 0x3F || op == 0x40 || op == 0x25 || op == 0x26
                || (ins.imm_kind == wdec::IMM_MEMARG && ins.b != 0)
                || (ins.imm_kind == wdec::IMM_MEMLANE && ins.b != 0)
                || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFB00 && op <= 0xFBFF)
                || (op >= 0xFE00 && op <= 0xFEFF) {
                uses_r15 = true;
            }
            if vs_clobbers(ins, m.imported_funcs, callee_saved_calls, no_store) {
                clobber_count += 1;
                gp_clobber_ips.push(ip);
            }
            if vs_clobbers_xmm(ins) {
                xmm_clobber_ips.push(ip);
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
    for i in 0..nparams {
        vs.param_used[i] = last_ip[i] >= 0;
    }

    var spare_idx: i64 = -1;
    // Identify single-use temporaries that can be forwarded directly on the virtual stack.
    for i in nparams..total_locs {
        vs.local_ro[i] = false;
        if last_ip[i] < 0 && spare_idx < 0 { spare_idx = i; }
        if def_count[i] == 1 && use_count[i] == 1 && def_ip[i] >= 0 && m.insns[def_ip[i]].opcode == 0x21 {
            let dip = def_ip[i];
            let uip = use_ip[i];
            if uip == dip + 1 {
                vs.local_forward[i] = true;
            } else if uip == dip + 2 {
                let ins1 = m.insns[dip + 1];
                let op1 = ins1.opcode;
                if (op1 == 0x20 && ins1.a != (i as u32)) || (op1 >= 0x41 && op1 <= 0x44) {
                    vs.local_forward[i] = true;
                }
            }
        } else if def_count[i] == 1 && use_count[i] == 2 && def_ip[i] >= 0 && m.insns[def_ip[i]].opcode == 0x21 {
            vs.local_two_use[i] = true;
        }
    }

    // Unified structured-CFG backward liveness over all non-forward locals:
    //   1. Exact entry_live -> eliminates spurious prologue zero-stores (`local_needs_zero`)
    //   2. Exact `v_crosses` + `v_bb_only` -> for all v128 locals
    //   3. Per-instruction `insn_liveness` (`IL_DEAD_DEF`, `IL_BB_ONLY`, `IL_LAST_USE`) ->
    //      eliminates dead & BB-only scalar/v128 stores to [RBP] via write-back caching!
    var v_crosses: bool[>..] = [];
    v_crosses.resize(total_locs, false);
    var u_slot: i32[>..] = [];
    u_slot.resize(total_locs, -1);
    var u_list: u32[>..] = [];
    for i in 0..total_locs {
        if last_ip[i] >= 0 && !vs.local_forward[i] {
            u_slot[i] = u_list.len as! i32;
            u_list.push(i as u32);
        }
    }
    let nu = u_list.len;
    if nu > 0 {
        if has_try {
            if xmm_clobber_ips.len > 0 {
                for k in 0..nu {
                    let i = u_list[k] as i64;
                    if !vs_is_v128_local(offsets, i as u32) { continue; }
                    var lo: i64 = 0;
                    var hi: i64 = xmm_clobber_ips.len;
                    while lo < hi {
                        let mid = (lo + hi) >> 1;
                        if xmm_clobber_ips[mid] < first_ip[i] { lo = mid + 1; } else { hi = mid; }
                    }
                    if lo < xmm_clobber_ips.len && xmm_clobber_ips[lo] < last_ip[i] {
                        v_crosses[i] = true;
                    }
                }
            }
        } else {
            let nw = (nu + 63) >> 6;
            let has_xmm_clob = xmm_clobber_ips.len > 0;
            let use_cold_traps = allow_cold_traps && !vs.save_heights;
            var loop_live_in: u64[>..] = [];
            loop_live_in.resize(nloops * nw, 0);
            var v_crosses_w: u64[>..] = [];
            v_crosses_w.resize(nw, 0);
            var v_cf_live_w: u64[>..] = [];
            v_cf_live_w.resize(nw, 0);
            var live_w: u64[>..] = [];
            live_w.resize(nw, 0);
            var cf_live_w: u64[>..] = [];
            cf_live_w.resize(nw, 0);
            var tmp_w: u64[>..] = [];
            tmp_w.resize(nw, 0);
            var b_exit: u64[>..] = [];
            var b_cf_exit: u64[>..] = [];
            var b_else_in: u64[>..] = [];
            var b_has_else: bool[>..] = [];
            var b_kind: u8[>..] = [];
            var b_lid: i64[>..] = [];
            vs.insn_liveness.resize(body.insns_len, 0);
            let last_body_ip = if body_end > body.insns_start && m.insns[body_end - 1].opcode == 0x0B {
                body_end - 2
            } else { body_end - 1 };
            var changed = true;
            var iter: i64 = 0;
            while changed && iter < 8 {
                changed = false;
                iter += 1;
                for w in 0..nw {
                    v_crosses_w[w] = 0;
                    v_cf_live_w[w] = 0;
                    live_w[w] = 0;
                    cf_live_w[w] = 0;
                }
                var ec = end_kinds.len;
                var bd: i64 = 0;
                b_has_else.clear();
                b_kind.clear();
                b_lid.clear();
                var ip = last_body_ip;
                while ip >= body.insns_start {
                    let ins = m.insns[ip];
                    let op = ins.opcode;
                    if op == 0x20 {
                        let idx = ins.a as i64;
                        if idx < total_locs {
                            let s = u_slot[idx] as i64;
                            if s >= 0 {
                                let w = s >> 6;
                                let bit = (1 as u64) << ((s & 63) as u32);
                                vs.insn_liveness[ip - body.insns_start] = if (live_w[w] & bit) == 0 { IL_LAST_USE } else { 0 };
                                live_w[w] |= bit;
                            }
                        }
                    } else if op == 0x21 || op == 0x22 {
                        let idx = ins.a as i64;
                        if idx < total_locs {
                            let s = u_slot[idx] as i64;
                            if s >= 0 {
                                let w = s >> 6;
                                let bit = (1 as u64) << ((s & 63) as u32);
                                if (live_w[w] & bit) == 0 {
                                    vs.insn_liveness[ip - body.insns_start] = IL_DEAD_DEF | IL_BB_ONLY;
                                } else if (cf_live_w[w] & bit) == 0 {
                                    vs.insn_liveness[ip - body.insns_start] = IL_BB_ONLY;
                                } else {
                                    vs.insn_liveness[ip - body.insns_start] = 0;
                                }
                                live_w[w] &= ~bit;
                                cf_live_w[w] &= ~bit;
                            }
                        }
                    } else if op == 0x0B {
                        let is_cold_end = ec > 0 && end_kinds[ec - 1] == 4;
                        var is_trap_end = false;
                        if !is_cold_end && use_cold_traps && ip > body.insns_start && m.insns[ip - 1].opcode == 0x00 {
                            if ip - 2 >= body.insns_start {
                                let tn, _, _, _ = vs_match_cold_trap(m, ip - 2, body_end);
                                if tn == 3 { is_trap_end = true; }
                            }
                            if !is_trap_end && ip - 3 >= body.insns_start {
                                let tn, _, _, _ = vs_match_cold_trap(m, ip - 3, body_end);
                                if tn == 4 { is_trap_end = true; }
                            }
                            if !is_trap_end && ip - 4 >= body.insns_start {
                                let tn, _, _, _ = vs_match_cold_trap(m, ip - 4, body_end);
                                if tn == 5 { is_trap_end = true; }
                            }
                        }
                        if !is_trap_end && !is_cold_end {
                            for w in 0..nw {
                                v_cf_live_w[w] |= live_w[w];
                                cf_live_w[w] = live_w[w];
                            }
                        }
                        if ec > 0 {
                            ec -= 1;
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
                            b_has_else.push(false);
                            b_kind.push(end_kinds[ec]);
                            b_lid.push(end_lids[ec]);
                            bd += 1;
                        }
                    } else if op == 0x05 {
                        if bd > 0 {
                            let top = bd - 1;
                            let base = top * nw;
                            let in_cold_call = b_kind[top] == 4;
                            for w in 0..nw {
                                b_else_in[base + w] = live_w[w];
                                live_w[w] = b_exit[base + w];
                                if !in_cold_call {
                                    v_cf_live_w[w] |= b_else_in[base + w] | b_exit[base + w];
                                    cf_live_w[w] = live_w[w];
                                }
                            }
                            b_has_else[top] = true;
                        }
                    } else if op == 0x04 {
                        if bd > 0 {
                            bd -= 1;
                            let base = bd * nw;
                            let he = b_has_else.pop();
                            let bk = b_kind.pop();
                            let _ = b_lid.pop();
                            var live_empty = true;
                            for w in 0..nw {
                                if live_w[w] != 0 { live_empty = false; break; }
                            }
                            var is_trap_if = false;
                            if bk != 4 && use_cold_traps && !he && live_empty {
                                let tn, _, _, _ = vs_match_cold_trap(m, ip, body_end);
                                if tn > 0 { is_trap_if = true; }
                            }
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
                            } else if is_trap_if {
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
                    } else if op == 0x02 {
                        if bd > 0 {
                            bd -= 1;
                            let _ = b_has_else.pop();
                            let _ = b_kind.pop();
                            let _ = b_lid.pop();
                        }
                        if vs.save_heights {
                            for w in 0..nw {
                                cf_live_w[w] = live_w[w];
                                v_cf_live_w[w] |= live_w[w];
                            }
                        }
                    } else if op == 0x03 {
                        for w in 0..nw {
                            cf_live_w[w] = live_w[w];
                            v_cf_live_w[w] |= live_w[w];
                        }
                        if bd > 0 {
                            bd -= 1;
                            let _ = b_has_else.pop();
                            let _ = b_kind.pop();
                            let lid = b_lid.pop();
                            if lid >= 0 {
                                let lbase = lid * nw;
                                for w in 0..nw {
                                    let nl = loop_live_in[lbase + w] | live_w[w];
                                    if nl != loop_live_in[lbase + w] {
                                        loop_live_in[lbase + w] = nl;
                                        changed = true;
                                    }
                                }
                            }
                        }
                    } else if op == 0x0C {
                        let d = ins.a as i64;
                        if d >= bd {
                            for w in 0..nw { live_w[w] = 0; }
                        } else {
                            let t = bd - 1 - d;
                            if b_kind[t] == 1 {
                                let lbase = b_lid[t] * nw;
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
                    } else if op == 0x0D || op == 0xD5 || op == 0xD6
                        || op == 0xFB18 || op == 0xFB19 || op == 0xFB25 || op == 0xFB26 {
                        let d = ins.a as i64;
                        if d < bd {
                            let t = bd - 1 - d;
                            if b_kind[t] == 1 {
                                let lbase = b_lid[t] * nw;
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
                    } else if op == 0x0E {
                        for w in 0..nw { tmp_w[w] = 0; }
                        let dd = ins.b as i64;
                        if dd < bd {
                            let t = bd - 1 - dd;
                            if b_kind[t] == 1 {
                                let lbase = b_lid[t] * nw;
                                for w in 0..nw { tmp_w[w] |= loop_live_in[lbase + w]; }
                            } else {
                                let tbase = t * nw;
                                for w in 0..nw { tmp_w[w] |= b_exit[tbase + w]; }
                            }
                        }
                        let npl = wdec::pool_len(ins);
                        for k in 0..npl {
                            let d = m.u32_pool[ins.pool_start + k] as i64;
                            if d < bd {
                                let t = bd - 1 - d;
                                if b_kind[t] == 1 {
                                    let lbase = b_lid[t] * nw;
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
                    } else if op == 0x10 || op == 0x11 || op == 0x14 || op == 0x08 || op == 0x0A
                        || (has_xmm_clob && vs_clobbers_xmm(ins)) {
                        let xc = has_xmm_clob && vs_clobbers_xmm(ins);
                        let is_cold_call_op = op == 0x10 && bd > 0 && b_kind[bd - 1] == 4;
                        let is_cold_guard_op = op == 0x10 && use_cold_guards
                            && (ins.a as i64) < guard_funcs.len && guard_funcs[ins.a].global_idx >= 0;
                        let transparent = is_cold_call_op || is_cold_guard_op;
                        for w in 0..nw {
                            if !transparent { cf_live_w[w] = live_w[w]; }
                            if xc {
                                v_crosses_w[w] |= live_w[w];
                                if !transparent { v_cf_live_w[w] |= live_w[w]; }
                            }
                        }
                    }
                    ip -= 1;
                }
            }
            if !changed {
                for k in 0..nu {
                    let i = u_list[k] as i64;
                    let w = k >> 6;
                    let bit = (1 as u64) << ((k & 63) as u32);
                    if i < nparams && (cf_live_w[w] & bit) == 0 {
                        vs.param_bb_only[i] = true;
                    }
                    if i >= nparams && vs.local_needs_zero[i] && (live_w[w] & bit) == 0 {
                        vs.local_needs_zero[i] = false;
                    }
                    if vs_is_v128_local(offsets, i as u32) {
                        if (v_crosses_w[w] & bit) != 0 { v_crosses[i] = true; }
                        if (v_cf_live_w[w] & bit) == 0 { vs.v_bb_only[i] = true; }
                    }
                }
            } else {
                vs.insn_liveness.clear();
                if has_xmm_clob {
                    for k in 0..nu {
                        let i = u_list[k] as i64;
                        if vs_is_v128_local(offsets, i as u32) { v_crosses[i] = true; }
                    }
                }
            }
        }
    }

    // Extend live ranges for params/zero-initialized locals from function entry and across loops.
    for i in 0..total_locs {
        if last_ip[i] < 0 { continue; }
        if i < nparams || vs.local_needs_zero[i] {
            first_ip[i] = body.insns_start - 1;
        }
        for lk in 0..loop_starts.len {
            let ls = loop_starts[lk];
            let le = loop_ends[lk];
            if first_ip[i] < ls && last_ip[i] >= ls && le > last_ip[i] {
                last_ip[i] = le;
            }
        }
    }

    // Record immutable / single-def locals so proven bounds survive inner loops!
    for i in 0..nparams {
        if vs.local_ro[i] { vs.single_def_ip[i] = 0; }
    }
    for i in nparams..total_locs {
        if def_count[i] == 1 && !vs.local_needs_zero[i] && def_ip[i] >= 0 {
            vs.single_def_ip[i] = def_ip[i];
        }
    }

    // Boost locals accessed on the hot top-level path of host-range SIMD scan loops so rare
    // nested hit-verification loops cannot evict scan cursors, cutoffs, or vector splats.
    if roles.len > 1 {
        var ip = body.insns_start;
        while ip < body_end {
            if m.insns[ip].opcode == 0x03 {
                var hr = HrPlan {};
                if hr_load_pre_plan(pre_hr_words, body_idx, ip, hr) {
                    if (hr.cursor as i64) < total_locs { weights[hr.cursor] += 4096; }
                    if (hr.cutoff as i64) < total_locs { weights[hr.cutoff] += 4096; }
                    if hr.is_counted && (hr.counter as i64) < total_locs { weights[hr.counter] += 4096; }
                    for rd in hr.reads {
                        for j in 0..rd.address.n_locals {
                            let lid = hr_sum_get(rd.address, j) as i64;
                            if lid < total_locs { weights[lid] += 4096; }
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
                        let ins = m.insns[ip + off];
                        let op = ins.opcode;
                        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
                            if op == 0x03 && rdepth <= 1 && off + 4 < hr.end {
                                // Boost the loop-guard local of a direct inner loop (e.g. `while mask != 0`).
                                let n1 = m.insns[ip + off + 1];
                                if n1.opcode == 0x20 && (n1.a as i64) < total_locs
                                    && !vs.local_forward[n1.a] && !vs.local_two_use[n1.a] {
                                    weights[n1.a] += 2048;
                                }
                            }
                            rdepth += 1;
                        } else if op == 0x0B {
                            if rdepth > 0 { rdepth -= 1; }
                        } else if rdepth == 0 && op >= 0x20 && op <= 0x22 {
                            let lid = ins.a as i64;
                            if lid < total_locs && !vs.local_forward[lid] && !vs.local_two_use[lid] {
                                weights[lid] += 2048;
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
    var local_lc: i64[>..] = [];
    local_lc.resize(total_locs, 0);
    if gp_clobber_ips.len > 0 {
        for i in 0..total_locs {
            if last_ip[i] < 0 || vs.local_forward[i] || !vs_is_scalar_local(offsets, i as u32) { continue; }
            let fi = first_ip[i];
            let li = last_ip[i];
            var lo: i64 = 0;
            var hi: i64 = gp_clobber_ips.len;
            while lo < hi {
                let mid = (lo + hi) >> 1;
                if gp_clobber_ips[mid] < fi { lo = mid + 1; } else { hi = mid; }
            }
            var lo2 = lo;
            var hi2: i64 = gp_clobber_ips.len;
            while lo2 < hi2 {
                let mid = (lo2 + hi2) >> 1;
                if gp_clobber_ips[mid] < li { lo2 = mid + 1; } else { hi2 = mid; }
            }
            local_lc[i] = lo2 - lo;
        }
    }
    // Greedy weighted interval coloring of scalar locals into [RBX, R8, R9, R10, RSI].
    // Direct Wasm calls preserve all 5; per-local GP clobber counts let clobber-free locals
    // pack all 5 registers with zero extra spills even in large functions!
    var gp_cands: u32[>..] = [];
    for i in 0..total_locs {
        if !vs.local_forward[i] && last_ip[i] >= 0 && weights[i] >= 2
            && vs_is_scalar_local(offsets, i as u32) {
            gp_cands.push(i as u32);
        }
    }
    vs_sort_by_weight(gp_cands, weights);
    var slot_starts: i64[>..] = [];
    var slot_ends: i64[>..] = [];
    var slot_locs: u32[>..] = [];
    for slot in 0..5 {
        let reg = VS_PIN_REGS[slot];
        if vs.store_mode && reg == RBX { continue; }
        slot_starts.clear();
        slot_ends.clear();
        slot_locs.clear();
        var primary: i64 = -1;
        var slot_needs_spill = false;
        var slot_weight: i64 = 0;
        for ci in 0..gp_cands.len {
            let i = gp_cands[ci] as i64;
            if vs.local_reg[i] >= 0 { continue; }
            let lc = if slot > 0 || vs.store_mode { local_lc[i] } else { 0 };
            if lc > 0 {
                let req = if lc * 2 > 24 { 24 } else if lc * 2 < 3 { 3 } else { lc * 2 };
                if weights[i] < req { continue; }
            }
            let fi = first_ip[i];
            let li = last_ip[i];
            var overlap = false;
            for k in 0..slot_starts.len {
                if fi <= slot_ends[k] && slot_starts[k] <= li { overlap = true; break; }
            }
            if overlap { continue; }
            slot_starts.push(fi);
            slot_ends.push(li);
            slot_locs.push(i as u32);
            slot_weight += weights[i] + (if i < nparams { 1 } else { 0 });
            if (slot > 0 || vs.store_mode) && (lc > 0 || has_try) { slot_needs_spill = true; }
            if primary < 0 { primary = i; }
        }
        if primary < 0 { break; }
        if !vs.has_clobbers && slot_weight < 3 { break; }
        for k in 0..slot_locs.len {
            let li_idx = slot_locs[k] as i64;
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
    // Pure leaf functions without globals/ctx ops (or zero-global/zero-import callee-saved functions for R14)
    // can also pin R14 and R15 (saved/restored in prologue/epilogue).
    let can_pin_r14_nonleaf = !uses_r14 && m.imported_funcs == 0 && m.globals.len == 0 && m.imported_globals == 0
        && vs.callee_saved_calls && !vs.has_clobbers && !has_try && !vs.save_heights && !vs.store_mode;
    if ((!has_any_call && !vs.has_clobbers && !has_try && !vs.save_heights && !vs.store_mode) || can_pin_r14_nonleaf) {
        var extra_regs: u8[2] = [0, 0];
        var n_extra: i64 = 0;
        if !uses_r14 { extra_regs[n_extra] = R14; n_extra += 1; }
        if !has_any_call && allow_cold_traps && !uses_r15 && roles.len <= 1 { extra_regs[n_extra] = R15; n_extra += 1; }
        for es in 0..n_extra {
            let reg = extra_regs[es];
            slot_starts.clear();
            slot_ends.clear();
            var primary: i64 = -1;
            for ci in 0..gp_cands.len {
                let i = gp_cands[ci] as i64;
                if vs.local_reg[i] >= 0 { continue; }
                let fi = first_ip[i];
                let li = last_ip[i];
                var overlap = false;
                for k in 0..slot_starts.len {
                    if fi <= slot_ends[k] && slot_starts[k] <= li { overlap = true; break; }
                }
                if overlap { continue; }
                vs.local_reg[i] = reg as! i8;
                slot_starts.push(fi);
                slot_ends.push(li);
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

    // Pin v128 locals into XMM4..XMM15 using `v_crosses` computed by the unified backward pass above.
    let xmm_min: i64 = if xmm_clobber_weight == 0 { 2 } else {
        let s = xmm_clobber_weight * 4;
        if s > 3 { s } else { 3 }
    };
    var next_xslot: i64 = 0;
    while next_xslot < 12 {
        var best: i64 = -1;
        var best_w: i64 = xmm_min;
        for i in 0..total_locs {
            if vs.vlocal_reg[i] >= 0 || vs.local_forward[i] || last_ip[i] < 0
                || !vs_is_v128_local(offsets, i as u32) { continue; }
            if weights[i] < best_w { continue; }
            if !v_crosses[i] { continue; }
            best_w = weights[i];
            best = i;
        }
        if best < 0 { break; }
        let xreg = VS_XMM_PIN[next_xslot];
        vs.vlocal_reg[best] = xreg as! i8;
        vs.xmm_pinned_mask |= vs_reg_bit(xreg);
        vs.pinned_vlocals.push(best as u32);
        vs.vpin_first.push(if has_try { -1 } else { first_ip[best] });
        vs.vpin_last.push(if has_try { 0x7FFFFFFF } else { last_ip[best] });
        next_xslot += 1;
    }
    var v_cands: u32[>..] = [];
    for i in 0..total_locs {
        if vs.vlocal_reg[i] < 0 && !vs.local_forward[i] && last_ip[i] >= 0
            && weights[i] >= 2 && !v_crosses[i] && vs_is_v128_local(offsets, i as u32) {
            v_cands.push(i as u32);
        }
    }
    vs_sort_by_weight(v_cands, weights);
    for xslot in next_xslot..12 {
        let xreg = VS_XMM_PIN[xslot];
        slot_starts.clear();
        slot_ends.clear();
        var any_x = false;
        for ci in 0..v_cands.len {
            let i = v_cands[ci] as i64;
            if vs.vlocal_reg[i] >= 0 { continue; }
            let fi = first_ip[i];
            let li = last_ip[i];
            var overlap = false;
            for k in 0..slot_starts.len {
                if fi <= slot_ends[k] && slot_starts[k] <= li { overlap = true; break; }
            }
            if overlap { continue; }
            vs.vlocal_reg[i] = xreg as! i8;
            vs.xmm_pinned_mask |= vs_reg_bit(xreg);
            slot_starts.push(fi);
            slot_ends.push(li);
            any_x = true;
        }
        if !any_x { break; }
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

    if vs.has_clobbers {
        for idx in vs.pinned_locals {
            if (idx as i64) < nparams && vs.local_ro[idx] && vs.local_reg[idx] >= 0
                && (vs.local_reg[idx] as! u8) != RBX {
                vs.param_needs_home[idx] = true;
            }
        }
    }
    // Build the exact callee-saved register list to preserve for callers:
    // - Always preserve any pinned reg in [RBX, R8, R9, R10, RSI]
    // - If has_clobbers (imports, indirect calls, memory.copy/fill/grow, SIMD, float, etc.),
    //   also preserve all of [R8, R9, R10, RSI] so callers' callee-saved regs stay intact!
    var save_mask: u32 = vs.pinned_mask;
    if callee_saved_calls && vs.has_clobbers {
        save_mask |= vs_reg_bit(R8) | vs_reg_bit(R9) | vs_reg_bit(R10) | vs_reg_bit(RSI);
    }
    for r in VS_PIN_REGS {
        if (save_mask & vs_reg_bit(r)) != 0 { vs.saved_regs.push(r); }
    }
    if (save_mask & vs_reg_bit(R14)) != 0 { vs.saved_regs.push(R14); }
    if (save_mask & vs_reg_bit(R15)) != 0 { vs.saved_regs.push(R15); }
    // When frame exceeds the 128-byte disp8 window, place saved_regs at
    // [-8 .. -save_bytes] and pack the hottest stack-resident locals next
    // so the most frequently accessed slots use 4-byte disp8 instead of 7-byte disp32.
    if allow_pack && total_locs > 0 && offsets[total_locs] > 128 {
        var order: u32[>..] = [];
        var dweights: i64[>..] = [];
        order.resize(total_locs, 0);
        dweights.resize(total_locs, 0);
        var is_spill: u8[>..] = [];
        is_spill.resize(total_locs, 0);
        for p in vs.pinned_locals { is_spill[p] = 1; }
        for p in vs.pinned_vlocals { is_spill[p] = 1; }
        for i in 0..total_locs {
            order[i] = i as u32;
            let pinned_only = (vs.local_reg[i] >= 0 || vs.vlocal_reg[i] >= 0)
                && is_spill[i] == 0
                && !(i < nparams && vs.param_needs_home[i]);
            dweights[i] = if pinned_only { 0 } else { weights[i] + 1 };
        }
        vs_sort_by_weight(order, dweights);
        vs.local_disp.resize(total_locs, 0);
        var pos: i32 = (vs.saved_regs.len * 8) as! i32;
        for idx in order {
            let w = offsets[(idx as i64) + 1] - offsets[idx as i64];
            pos += w;
            vs.local_disp[idx] = 0 - pos;
        }
    }
    if spare_idx >= 0 { vs.reuse.spare_disp = vs_ldisp(vs, offsets, spare_idx as u32); }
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

fn vs_free_reg(vs: X64VState&, r: u8) {
    vs.live_mask &= ~vs_reg_bit(r);
}

fn vs_find_free_reg(vs: const X64VState&, avoid_mask: u32 = 0) -> i32 {
    let busy = vs.live_mask | vs.pinned_mask | avoid_mask;
    if vs.gp_cache_dirty {
        for r in VS_SCRATCH_REGS {
            if (busy & vs_reg_bit(r)) == 0 && vs.gp_cache[r] < 0 { return r as i32; }
        }
        for r in VS_SCRATCH_REGS {
            if (busy & vs_reg_bit(r)) == 0 && !vs.gp_dirty[r] { return r as i32; }
        }
    }
    for r in VS_SCRATCH_REGS {
        if (busy & vs_reg_bit(r)) == 0 { return r as i32; }
    }
    return -1;
}

fn vs_free_xmm(vs: X64VState&, x: u8) {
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
    } else if v.kind == VK_LOCAL {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 {
            x64_push(a, lr as! u8);
        } else {
            let cr = vs_gpcache_find(vs, v.local_idx);
            if cr >= 0 { x64_push(a, cr as! u8); }
            else { x64_stack_slot(a, RBP, vs_ldisp(vs, offsets, v.local_idx), true); }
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
        // push imm32 sign-extends. Repair the upper half for wide constants
        // and for i32 values whose bit 31 is set.
        let bits = if v.is64 { v.imm } else { v.imm & 0xFFFFFFFF };
        x64_push_imm32(a, bits as! i32);
        if !vs_fits_i32(bits) { x64_mov_mi32(a, false, RSP, 4, (bits >> 32) as! i32); }
    }
}

// Spill vstack[0..count] onto [RSP] in order and remove them from vstack.
fn vs_spill_prefix(a: X64Asm&, vs: X64VState&, offsets: const i32[:], count: i64) {
    if count <= 0 { return; }
    let n = if count > vs.stack.len { vs.stack.len } else { count };
    for i in 0..n {
        let v = vs.stack[i];
        vs_push_vval(a, vs, offsets, v);
        if v.kind == VK_REG { vs_free_reg(vs, v.reg); }
        else if v.kind == VK_XMM { vs_free_xmm(vs, v.reg); }
    }
    let rem = vs.stack.len - n;
    for i in 0..rem { vs.stack[i] = vs.stack[i + n]; }
    vs.stack.resize(rem, VVal {});
}

// Flush entire virtual stack onto [RSP] and sync any dirty write-back vcache/gp_cache slots.
// Spill vstack BEFORE flushing caches so VK_VLOCAL/VK_LOCAL items read live caches before bb-only slots drop.
fn vs_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:], at_cf: bool = false) {
    if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
    vs_vcache_flush(a, vs, offsets, at_cf);
    vs_gpcache_flush(a, vs, offsets, at_cf);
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
    // Spill up to and including the bottom-most VK_REG not in avoid_mask
    var spill_idx: i64 = -1;
    for i in 0..vs.stack.len {
        if vs.stack[i].kind == VK_REG && (avoid_mask & vs_reg_bit(vs.stack[i].reg)) == 0 {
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
    for i in 0..vs.stack.len {
        if vs.stack[i].kind == VK_REG && vs.stack[i].reg == r {
            let alt = vs_find_free_reg(vs, avoid_mask | bit);
            if alt >= 0 {
                let nr = alt as! u8;
                vs_gpcache_evict_reg(a, vs, offsets, nr);
                x64_mov_rr(a, true, nr, r);
                vs.stack[i].reg = nr;
                vs.live_mask = (vs.live_mask & ~bit) | vs_reg_bit(nr);
                vs.gp_cache[nr] = vs.gp_cache[r];
                vs.gp_dirty[nr] = vs.gp_dirty[r];
                vs.gp_cache[r] = -1;
                vs.gp_dirty[r] = false;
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
    let n = if limit < 0 || limit > vs.stack.len { vs.stack.len } else { limit };
    var i: i64 = 0;
    while i < n && i < vs.stack.len {
        let match_i = vs.stack[i].kind == VK_LOCAL
            && (vs.stack[i].local_idx == idx || (target_r >= 0 && vs.local_reg[vs.stack[i].local_idx] == target_r));
        if match_i {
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
                else { x64_mov_rm(a, true, r, RBP, vs_ldisp(vs, offsets, flid)); }
            }
            vs.stack[found] = VVal { kind: VK_REG, reg: r, .. };
            i = found + 1;
        } else {
            i += 1;
        }
    }
}

fn vs_local_below(vs: const X64VState&, idx: u32, below: i64) -> bool {
    let target_r = vs.local_reg[idx];
    for i in 0..below {
        if vs.stack[i].kind == VK_LOCAL
            && (vs.stack[i].local_idx == idx || (target_r >= 0 && vs.local_reg[vs.stack[i].local_idx] == target_r)) {
            return true;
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
        if vs.stack[i].kind == VK_XMM && (avoid_mask & vs_reg_bit(vs.stack[i].reg)) == 0 {
            spill_idx = i;
            break;
        }
    }
    if spill_idx < 0 { spill_idx = vs.stack.len - 1; }
    vs_spill_prefix(a, vs, offsets, spill_idx + 1);
    let f2 = vs_find_free_xmm(vs, avoid_mask);
    let x = (if f2 >= 0 { f2 } else { 0 }) as! u8;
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
}

fn vs_reload_xmm_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], at_ip: i64 = -1) {
    for k in 0..vs.pinned_vlocals.len {
        if at_ip >= 0 && (at_ip <= vs.vpin_first[k] || at_ip >= vs.vpin_last[k]) { continue; }
        let idx = vs.pinned_vlocals[k];
        let xr = vs.vlocal_reg[idx] as! u8;
        x64_movdqu_rm(a, xr, RBP, vs_ldisp(vs, offsets, idx));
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
        let dst = vs_vec_to_writable(a, vs, offsets, vec);
        let sh_op: u8 = if is16 { 0x71 } else if is32 { 0x72 } else { 0x73 };
        let ext: u8 = if kind == 0 { 6 } else if kind == 1 { 4 } else { 2 };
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
            if r >= 0 { x64_mov_rm(a, true, r as! u8, RBP, vs_ldisp(vs, offsets, i as u32)); }
        }
        return;
    }
    for idx in vs.pinned_locals {
        let r = vs.local_reg[idx] as! u8;
        if r == RBX { continue; }
        x64_mov_rm(a, true, r, RBP, vs_ldisp(vs, offsets, idx));
    }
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
    let cr = if v.kind == VK_LOCAL && vs.local_reg[v.local_idx] < 0 { vs_gpcache_find(vs, v.local_idx, 0) } else { -1 };
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask | (if cr >= 0 { vs_reg_bit(cr as! u8) } else { 0 }));
    if v.kind == VK_IMM {
        x64_mov_ri_opt(a, w64, r, v.imm);
    } else {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else if cr >= 0 {
            let cr2 = vs_gpcache_find(vs, v.local_idx, 0);
            if cr2 >= 0 { x64_mov_rr(a, w64, r, cr2 as! u8); }
            else { x64_mov_rm(a, w64, r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        }
        else { x64_mov_rm(a, w64, r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
    }
    return r;
}

// Pop raw VVal (if stack empty, pops from [RSP] into an owned scratch reg).
fn vs_pop_raw(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> VVal {
    if vs.stack.len > 0 { return vs.stack.pop(); }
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
    let cr = if v.kind == VK_LOCAL && vs.local_reg[v.local_idx] < 0 { vs_gpcache_find(vs, v.local_idx, 0) } else { -1 };
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask | (if cr >= 0 { vs_reg_bit(cr as! u8) } else { 0 }));
    if v.kind == VK_IMM {
        x64_mov_ri_opt(a, w64, r, v.imm);
    } else {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else if cr >= 0 {
            let cr2 = vs_gpcache_find(vs, v.local_idx, 0);
            if cr2 >= 0 { x64_mov_rr(a, w64, r, cr2 as! u8); }
            else { x64_mov_rm(a, w64, r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        }
        else { x64_mov_rm(a, w64, r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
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
    if v.kind == VK_LOCAL {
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
        if lr < 0 {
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
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | (if cr_any >= 0 { vs_reg_bit(cr_any as! u8) } else { 0 }));
        if lr >= 0 {
            x64_mov_rr(a, w64, r, lr as! u8);
        } else if cr_any >= 0 {
            let cr2 = vs_gpcache_find(vs, v.local_idx, 0);
            if cr2 >= 0 { x64_mov_rr(a, w64, r, cr2 as! u8); }
            else { x64_mov_rm(a, true, r, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
        } else {
            x64_mov_rm(a, true, r, RBP, vs_ldisp(vs, offsets, v.local_idx));
            vs_gpcache_set(a, vs, offsets, r, v.local_idx);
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
    memory64: bool, offset: u64, width: u64, areg: u8, avoid_mask: u32, trap_lbl: i64) {
    let sum = offset + width;
    if offset == 0 && width == 1 {
        x64_cmp_rr(a, true, areg, R13);
        x64_jcc(a, CC_AE, trap_lbl);
        return;
    }
    let tmp = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(areg));
    if vs.min_mem0_bytes >= sum {
        x64_lea_disp(a, tmp, R13, (0 - (sum as i64)) as! i32);
        x64_cmp_rr(a, true, areg, tmp);
        x64_jcc(a, CC_A, trap_lbl);
    } else if !memory64 {
        x64_lea_disp(a, tmp, areg, sum as! i32);
        x64_cmp_rr(a, true, tmp, R13);
        x64_jcc(a, CC_A, trap_lbl);
    } else {
        x64_mov_rr(a, true, tmp, R13);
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
fn vs_field_span(m: const wdec::Module&, ip: i64, end: i64, base: u32, first: u64) -> u64 {
    if m.memories.len == 0 || m.memories[0].shared { return first; }
    var span = first;
    var next = ip + 1;
    while next + 1 < end && next - ip <= 32 {
        let ins = m.insns[next];
        let op = ins.opcode;
        if op == 0x21 || op == 0x22 {
            if ins.a == base { break; }
            next += 1;
            continue;
        }
        // Constants, comparisons, integer arithmetic (except div/rem),
        // shifts and non-trapping conversions cannot interrupt the reads.
        if op == 0x1A || op == 0x1B || (op >= 0x41 && op <= 0x6C) ||
           (op >= 0x71 && op <= 0x7E) || (op >= 0x83 && op <= 0x8A) ||
           op == 0xA7 || op == 0xAC || op == 0xAD {
            next += 1;
            continue;
        }
        if op != 0x20 { break; }
        if ins.a != base { next += 1; continue; }
        let load = m.insns[next+1];
        if load.opcode < 0x28 || load.opcode > 0x35 || load.b != 0 { break; }
        let width = vs_scalar_load_width(load.opcode);
        if load.u64_val > 0x7FFFFFFF - width { break; }
        let size = load.u64_val + width;
        if size > span { span = size; }
        next += 2;
    }
    return span;
}

// Subsuming memory-0 bounds check: skips check if dominating check already proved headroom >= offset + width.
fn vs_check_mem0_bounds(a: X64Asm&, vs: X64VState&, offsets: const i32[:],
    memory64: bool, offset: u64, width: u64, areg: u8, addr: VVal, avoid_mask: u32, trap_lbl: i64) {
    let sum = offset + width;
    if !vs.in_hr {
        var idx: i64 = -1;
        if addr.kind == VK_LOCAL { idx = addr.local_idx as i64; }
        else if addr.kind == VK_REG && vs.gp_cache[addr.reg] >= 0 { idx = vs.gp_cache[addr.reg] as i64; }
        if idx >= 0 && idx < vs.bound_val.len {
            if vs.bound_val[idx] >= sum { return; }
            vs_emit_fast_bounds(a, vs, offsets, memory64, offset, width, areg, avoid_mask, trap_lbl);
            vs_bound_record(vs, idx as u32, sum);
            return;
        }
    }
    vs_emit_fast_bounds(a, vs, offsets, memory64, offset, width, areg, avoid_mask, trap_lbl);
}

fn vs_power_of_two(v: u64) -> i32 {
    if v == 0 || (v & (v - 1)) != 0 { return -1; }
    var n: i32 = 0;
    var x = v;
    while x > 1 { x >>= 1; n += 1; }
    return n;
}

// Return 1 (RAX), 2 (XMM0), 3 (short-circuit `&&` into following `if`), or 4 (short-circuit `||` into following `if`)
// when `if` at `ip` is a small single-result `if .. else .. end` with no branch targeting its `end`.
fn vs_if_res_mode(m: const wdec::Module&, ip: i64, ins_end: i64, in_hr: bool = false) -> u8 {
    if ip >= ins_end { return 0; }
    let ins = m.insns[ip];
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
        let op = m.insns[p].opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F {
            depth += 1;
        } else if op == 0x05 {
            if depth == 0 { else_ip = p; }
        } else if op == 0x0B {
            if depth == 0 {
                if else_ip < 0 { return 0; }
                if !in_hr && bt == -1 && p + 1 < ins_end
                    && m.insns[p + 1].opcode == 0x04 && m.insns[p + 1].imm_kind == wdec::IMM_BLOCK {
                    if p == else_ip + 2 && m.insns[else_ip + 1].opcode == 0x41 && m.insns[else_ip + 1].a == 0 {
                        return 3;
                    }
                    if else_ip == ip + 2 && m.insns[ip + 1].opcode == 0x41 && m.insns[ip + 1].a == 1 {
                        return 4;
                    }
                }
                return mode;
            }
            depth -= 1;
        } else if op == 0x0C || op == 0x0D {
            if (m.insns[p].a as i64) == depth { return 0; }
        } else if op == 0x0E {
            if (m.insns[p].b as i64) == depth { return 0; }
            let pi = m.insns[p];
            for k in 0..wdec::pool_len(pi) {
                if (m.u32_pool[pi.pool_start + k] as i64) == depth { return 0; }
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
    if if_ip + 2 >= ins_end || fast_lbls.len == 0 { return 0, 0, 0, 0, 0, 0; }
    let i0 = m.insns[if_ip];
    if i0.opcode != 0x04 || i0.imm_kind != wdec::IMM_BLOCK { return 0, 0, 0, 0, 0, 0; }
    let bt = i0.u64_val as! i64;
    if bt == -64 {
        // Scan up to 5 pure scalar args + call + [else] + end
        let lim = if if_ip + 8 < ins_end { if_ip + 8 } else { ins_end };
        var p = if_ip + 1;
        while p < lim {
            let op = m.insns[p].opcode;
            if (op == 0x20 && vs_is_scalar_local(offsets, m.insns[p].a)) || op == 0x41 || op == 0x42 {
                p += 1;
            } else { break; }
        }
        let nargs = p - (if_ip + 1);
        if nargs <= 5 && p + 1 < ins_end && m.insns[p].opcode == 0x10 {
            var end_ip: i64 = -1;
            if m.insns[p + 1].opcode == 0x0B {
                end_ip = p + 1;
            } else if p + 2 < ins_end && m.insns[p + 1].opcode == 0x05 && m.insns[p + 2].opcode == 0x0B {
                end_ip = p + 2;
            }
            if end_ip >= 0 {
                let fi = m.insns[p].a as i64;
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
        if m.insns[if_ip + 1].opcode == 0x20 && vs_is_scalar_local(offsets, m.insns[if_ip + 1].a)
            && m.insns[if_ip + 2].opcode == 0xFD00 && m.insns[if_ip + 2].b == 0
            && m.insns[if_ip + 2].u64_val <= 0x7FFFFFFF && m.insns[if_ip + 2].u64_val + 16 <= 0x7FFFFFFF
            && m.insns[if_ip + 3].opcode == 0x05 {
            let a_start = if_ip + 4;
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
                    if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                        && !vs_has_v128_params(m, fty) {
                        if p + 2 < ins_end && m.insns[p + 2].opcode == 0xFD1D {
                            return 6, p + 2, p, a_start, m.insns[if_ip + 1].a, m.insns[if_ip + 2].u64_val;
                        }
                        return 2, p + 1, p, a_start, m.insns[if_ip + 1].a, m.insns[if_ip + 2].u64_val;
                    }
                }
            }
        }
        // Kind 3: then = `<0..5 args>; call fast_f`, else = `local.get base; v128.load off`
        let a_start = if_ip + 1;
        let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
        var p = a_start;
        while p < lim {
            let op = m.insns[p].opcode;
            if (op == 0x20 && vs_is_scalar_local(offsets, m.insns[p].a)) || op == 0x41 || op == 0x42 {
                p += 1;
            } else { break; }
        }
        let nargs = p - a_start;
        if nargs <= 5 && p + 4 < ins_end && m.insns[p].opcode == 0x10 && m.insns[p + 1].opcode == 0x05
            && m.insns[p + 2].opcode == 0x20 && vs_is_scalar_local(offsets, m.insns[p + 2].a)
            && m.insns[p + 3].opcode == 0xFD00 && m.insns[p + 3].b == 0
            && m.insns[p + 3].u64_val <= 0x7FFFFFFF && m.insns[p + 3].u64_val + 16 <= 0x7FFFFFFF
            && m.insns[p + 4].opcode == 0x0B {
            let fi = m.insns[p].a as i64;
            if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                    && !vs_has_v128_params(m, fty) {
                    if p + 5 < ins_end && m.insns[p + 5].opcode == 0xFD1D {
                        return 7, p + 5, p, a_start, m.insns[p + 2].a, m.insns[p + 3].u64_val;
                    }
                    return 3, p + 4, p, a_start, m.insns[p + 2].a, m.insns[p + 3].u64_val;
                }
            }
        }
    }
    if bt == -2 && if_ip + 7 < ins_end {
        // Kind 4: then = `local.get base; i64.load off`, else = `<0..5 args>; call fast_v128_f; i64x2.extract_lane 0|1`
        if m.insns[if_ip + 1].opcode == 0x20 && vs_is_scalar_local(offsets, m.insns[if_ip + 1].a)
            && m.insns[if_ip + 2].opcode == 0x29 && m.insns[if_ip + 2].b == 0
            && m.insns[if_ip + 2].u64_val <= 0x7FFFFFFF && m.insns[if_ip + 2].u64_val + 8 <= 0x7FFFFFFF
            && m.insns[if_ip + 3].opcode == 0x05 {
            let a_start = if_ip + 4;
            let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
            var p = a_start;
            while p < lim {
                let op = m.insns[p].opcode;
                if (op == 0x20 && vs_is_scalar_local(offsets, m.insns[p].a)) || op == 0x41 || op == 0x42 {
                    p += 1;
                } else { break; }
            }
            let nargs = p - a_start;
            if nargs <= 5 && p + 2 < ins_end && m.insns[p].opcode == 0x10
                && m.insns[p + 1].opcode == 0xFD1D && m.insns[p + 2].opcode == 0x0B {
                let fi = m.insns[p].a as i64;
                if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                    let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                    if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                        && !vs_has_v128_params(m, fty) {
                        return 4, p + 2, p, a_start, m.insns[if_ip + 1].a, m.insns[if_ip + 2].u64_val;
                    }
                }
            }
        }
        // Kind 5: then = `<0..5 args>; call fast_v128_f; i64x2.extract_lane 0|1`, else = `local.get base; i64.load off`
        let a_start = if_ip + 1;
        let lim = if a_start + 6 < ins_end { a_start + 6 } else { ins_end };
        var p = a_start;
        while p < lim {
            let op = m.insns[p].opcode;
            if (op == 0x20 && vs_is_scalar_local(offsets, m.insns[p].a)) || op == 0x41 || op == 0x42 {
                p += 1;
            } else { break; }
        }
        let nargs = p - a_start;
        if nargs <= 5 && p + 5 < ins_end && m.insns[p].opcode == 0x10 && m.insns[p + 1].opcode == 0xFD1D
            && m.insns[p + 2].opcode == 0x05
            && m.insns[p + 3].opcode == 0x20 && vs_is_scalar_local(offsets, m.insns[p + 3].a)
            && m.insns[p + 4].opcode == 0x29 && m.insns[p + 4].b == 0
            && m.insns[p + 4].u64_val <= 0x7FFFFFFF && m.insns[p + 4].u64_val + 8 <= 0x7FFFFFFF
            && m.insns[p + 5].opcode == 0x0B {
            let fi = m.insns[p].a as i64;
            if fi < fast_lbls.len && fast_lbls[fi] >= 0 {
                let fty = m.subtypes[m.functions[fi - (m.imported_funcs as i64)]];
                if fty.len1 == nargs && fty.len2 == 1 && m.val_types[fty.start2].kind == wtype::ValKind.V128
                    && !vs_has_v128_params(m, fty) {
                    return 5, p + 5, p, a_start, m.insns[p + 3].a, m.insns[p + 4].u64_val;
                }
            }
        }
    }
    return 0, 0, 0, 0, 0, 0;
}

fn vs_cold_call_stack_safe(vs: const X64VState&, kind: u8) -> bool {
    if !vs.callee_saved_calls || vs.xmm_live_mask != 0 || vs.in_hr || vs.save_heights {
        return false;
    }
    for v in vs.stack {
        if v.kind == VK_XMM { return false; }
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
    traps: X64Traps,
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
    let cold_lbl = x64_new_label(a);
    let resume_lbl = x64_new_label(a);
    let astart = cs.call_args.len as i32;
    let nargs = (call_ip - args_start_ip) as u8;
    var written_args_mask: u32 = 0;
    for p in args_start_ip..call_ip {
        let k = p - args_start_ip;
        let ai = m.insns[p];
        if ai.opcode == 0x20 {
            let lr = vs.local_reg[ai.a];
            if lr >= 0 {
                cs.call_args.push(ColdCallArg { mode: 0, reg: lr as! u8, .. });
            } else {
                let ci = vs_gpconst_find(vs, ai.a);
                if ci >= 0 {
                    cs.call_args.push(ColdCallArg { mode: 1, is64: vs.gp_const_64[ci], imm: vs.gp_const_val[ci], .. });
                } else {
                    let cr = vs_gpcache_find(vs, ai.a, written_args_mask);
                    if cr >= 0 {
                        cs.call_args.push(ColdCallArg { mode: 0, reg: cr as! u8, .. });
                    } else {
                        vs_gpcache_flush_local(a, vs, offsets, ai.a);
                        cs.call_args.push(ColdCallArg { mode: 2, disp: vs_ldisp(vs, offsets, ai.a), .. });
                    }
                }
            }
        } else if ai.opcode == 0x41 {
            cs.call_args.push(ColdCallArg { mode: 1, is64: false, imm: ai.a as u64, .. });
        } else {
            cs.call_args.push(ColdCallArg { mode: 1, is64: true, imm: ai.u64_val, .. });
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
        extract_lane: elane,
        ret_xmm: if fused_vloc >= 0 { target_xmm as! i8 } else { 0 },
        live_below: vs.live_mask | gpc_mask,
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
        areg = vs_vval_to_writable(a, vs, offsets, addr, false);
        aown = true;
    }
    let width: u64 = if kind == 4 || kind == 5 { 8 } else { 16 };
    let sum = load_off + width;
    if (base_local as i64) >= vs.bound_val.len || vs.bound_val[base_local] < sum {
        vs_emit_fast_bounds(a, vs, offsets, memory64, load_off, width, areg, 0, traps.bounds);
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
fn vs_start_if(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, blocks: X64Block[>..<]&, if_ip: i64, ins_end: i64, in_hr: bool, true_cc: u8) -> i64 {
    let rmode = vs_if_res_mode(m, if_ip, ins_end, in_hr);
    let el = x64_new_label(a);
    let els = x64_new_label(a);
    vs_enter_block(vs, false);
    if rmode == 4 {
        let then_lbl = x64_new_label(a);
        x64_jcc(a, true_cc, then_lbl);
        blocks.push(X64Block { opcode: 0x04, start_lbl: then_lbl, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, res_mode: 4, .. });
        return if_ip + 3;
    }
    x64_jcc(a, true_cc ^ 1, els);
    var blk = X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false, res_mode: rmode, .. };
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
        for i in 0..vs.vcache_count {
            if vs.vcache_locals[i] >= 0 && !vs.vcache_dirty[i] {
                blk.else_vc[i] = vs.vcache_locals[i];
                any_c = true;
            }
        }
        blk.has_else_cache = any_c;
        if rmode == 0 && any_c {
            // If a no-else `if` exits unconditionally (return/unreachable/br >0) with no branch
            // targeting its own `end`, the only path reaching `end` is the `jcc els` fallthrough,
            // so the clean pre-`if` caches are guaranteed valid at `end`.
            let scan_end = if if_ip + 65 < ins_end { if_ip + 65 } else { ins_end };
            var depth: i64 = 0;
            var ok = true;
            var p = if_ip + 1;
            while p < scan_end {
                let sop = m.insns[p].opcode;
                if sop == 0x02 || sop == 0x03 || sop == 0x04 {
                    depth += 1;
                } else if sop == 0x1F || sop == 0x0E {
                    ok = false;
                    break;
                } else if sop == 0x05 {
                    if depth == 0 { ok = false; break; }
                } else if sop == 0x0C || sop == 0x0D || sop == 0xD5 || sop == 0xD6
                    || sop == 0xFB18 || sop == 0xFB19 || sop == 0xFB25 || sop == 0xFB26 {
                    if (m.insns[p].a as i64) == depth { ok = false; break; }
                } else if sop == 0x0B {
                    if depth == 0 {
                        if p > if_ip + 1 {
                            let prev = m.insns[p - 1];
                            let pop = prev.opcode;
                            if pop == 0x0F || pop == 0x00 || (pop == 0x0C && prev.a > 0) {
                                blk.restore_end_cache = true;
                            }
                        }
                        break;
                    }
                    depth -= 1;
                }
                p += 1;
            }
            if !ok { blk.restore_end_cache = false; }
        }
    }
    blocks.push(blk);
    return if_ip + 1;
}

// Complete a short-circuit `&&` (at `else_ip`, res_mode==3) or `||` (at `end_ip`, res_mode==4)
// branch into the immediately following consumer `if` (flags already set, vs already flushed).
fn vs_finish_sc_branch(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, blocks: X64Block[>..<]&, term_ip: i64, ins_end: i64, in_hr: bool, true_cc: u8) -> i64 {
    let bidx = blocks.len - 1;
    if blocks[bidx].res_mode == 3 {
        let rm2 = vs_if_res_mode(m, term_ip + 3, ins_end, in_hr);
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
    let rm2 = vs_if_res_mode(m, term_ip + 1, ins_end, in_hr);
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
fn vs_finish_cmp(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    cmp_ip: i64,
    ins_end: i64,
    offsets: const i32[:],
    blocks: X64Block[>..<]&,
    traps: X64Traps,
    memory64: bool,
    spectre: bool,
    func_lbls: const i64[:],
    cs: ColdStubPool&?,
    fast_lbls: const i64[:],
    w64: bool,
    cc0: u8,
    lhs: VVal,
    rhs: VVal,
) -> i64 {
    var cc = cc0;
    let lm = if lhs.kind == VK_REG { vs_reg_bit(lhs.reg) } else { 0 };
    let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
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
    if nip < ins_end {
        let next = m.insns[nip];
        if next.opcode == 0x0D {
            if cs && !spectre {
                let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, fast_lbls, blocks, nip, ins_end);
                if bok && vs_cold_call_stack_safe(vs, 1) {
                    vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                    return vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, cc ^ 1, 1, bcall, bcall, bargs, 0, 0);
                }
            }
            let target = blocks[blocks.len - 1 - (next.a as i64)];
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, true);
            vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
            vs_gpcache_flush(a, vs, offsets, true);
            x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
            return nip + 1;
        }
        if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) {
            let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
            if tn > 0 {
                let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                x64_jcc(a, cc, tlbl);
                return nip + tn;
            }
        }
        if cs && vs_can_fold_trap(cs, vs, spectre) {
            if next.opcode == 0x72 && vs.stack.len >= 1
                && vs.stack[vs.stack.len - 1].kind == VK_IMM && vs.stack[vs.stack.len - 1].imm == 0 {
                if nip + 1 < ins_end && m.insns[nip + 1].opcode == 0x04 {
                    let tn, tfi, targ, thas = vs_match_cold_trap(m, nip + 1, ins_end, cs.allow_traps);
                    if tn > 0 {
                        let _ = vs.stack.pop();
                        let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        x64_jcc(a, cc, tlbl);
                        return nip + 1 + tn;
                    }
                }
                let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip + 1, ins_end, cs.allow_traps);
                if or_ok {
                    let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                    vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                    x64_jcc(a, cc, tlbl);
                    return nip + 1;
                }
            }
            let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip, ins_end, cs.allow_traps);
            if or_ok {
                let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                x64_jcc(a, cc, tlbl);
                vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: 0, .. });
                return nip;
            }
        }
        if next.opcode == 0x04 && !vs.save_heights {
            var was_cold_if = false;
            if cs && !spectre {
                let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, fast_lbls, nip, ins_end);
                if ck != 0 {
                    if vs_cold_call_stack_safe(vs, ck) {
                        vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                        return vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, cc, ck, cend, ccall, cargs, cbase, coff, ins_end);
                    }
                    was_cold_if = true;
                }
            }
            if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
            vs_vcache_flush(a, vs, offsets, !was_cold_if);
            vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
            vs_gpcache_flush(a, vs, offsets, !was_cold_if);
            return vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, cc);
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
    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
    return nip;
}

// Scalar FP values use the same virtual slots as integers. Copy the
// bits into a scratch XMM register without flushing unrelated operands.
fn vs_pop_float(a: X64Asm&, vs: X64VState&, offsets: const i32[:], x: u8, wide: bool) {
    let v = vs_pop_raw(a, vs, offsets);
    let r, owned = vs_vval_to_readonly(a, vs, offsets, v, wide);
    if wide { x64_movq_xmm_gpr(a, x, r); }
    else { x64_movd_xmm_gpr(a, x, r); }
    if owned { vs_free_reg(vs, r); }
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
            store.u64_val != (i as u64)*8 || vs.local_reg[val.a] < 0 { return -1, -1, 0; }
        regs[i] = vs.local_reg[val.a];
    }
    return regs[0], regs[1], 0;
}

// Try to emit one instruction (or fused pair) via the virtual operand stack.
// Returns (handled, next_ip_after). If handled == false, caller must flush & run legacy path.
fn vs_step(
    a: X64Asm&,
    vs: X64VState&,
    m: const wdec::Module&,
    ip: i64,
    ins_end: i64,
    offsets: const i32[:],
    blocks: X64Block[>..<]&,
    traps: X64Traps,
    memory: u32,
    memory64: bool,
    extra_off: i32,
    spectre: bool,
    vector_globals: const u32[:],
    cc_table: const u8[:],
    guard_funcs: const GuardFuncInfo[:],
    func_lbls: const i64[:],
    cold_stubs: ColdStubPool&? = null,
    fast_lbls: const i64[:] = [],
    library_stack_trap: i64 = -1,
) -> bool, i64 {
    let ins = m.insns[ip];
    let op = ins.opcode;

    // Early-exit global-zero identity or void guard call: 2-instruction fast path + out-of-line cold stub!
    let cs = cold_stubs;
    if cs && op == 0x10 && vs.callee_saved_calls && vs.xmm_live_mask == 0
        && (ins.a as i64) < guard_funcs.len && guard_funcs[ins.a].global_idx >= 0 {
        let gi = guard_funcs[ins.a];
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
            let live_below = (vs.live_mask & ~m0 & ~m1) | gpc_mask;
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
            x64_cmp_mi8(a, gi.is64, R14, gi.global_idx * 8, 0);
            x64_jcc(a, CC_NE, cold_lbl);
            x64_bind(a, resume_lbl);
            if arg0.kind == VK_REG { vs_free_reg(vs, arg0.reg); }
            if arg1.kind == VK_REG { vs_free_reg(vs, arg1.reg); }
            cs.guards.push(ColdGuardStub {
                cold_lbl: cold_lbl,
                resume_lbl: resume_lbl,
                func_lbl: func_lbls[ins.a],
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
        let live_below = (vs.live_mask & ~vs_reg_bit(dst) & ~m1) | gpc_mask;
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
            if cur_ip + 1 < ins_end && m.insns[cur_ip].opcode == 0x42
                && m.insns[cur_ip + 1].opcode == 0x10 && m.insns[cur_ip + 1].a == ins.a {
                cs.chain.push(GuardChainStep { add_off: 0, arg1_imm: m.insns[cur_ip].u64_val });
                chain_len += 1;
                cur_ip += 2;
            } else if cur_ip + 3 < ins_end && m.insns[cur_ip].opcode == 0x42
                && m.insns[cur_ip + 1].opcode == 0x7C && m.insns[cur_ip + 2].opcode == 0x42
                && m.insns[cur_ip + 3].opcode == 0x10 && m.insns[cur_ip + 3].a == ins.a
                && vs_fits_i32(m.insns[cur_ip].u64_val) {
                let off = (m.insns[cur_ip].u64_val as! i32) as i64;
                let next_total = total_add + off;
                if next_total < -2147483648 || next_total > 2147483647 { break; }
                total_add = next_total;
                cs.chain.push(GuardChainStep { add_off: m.insns[cur_ip].u64_val, arg1_imm: m.insns[cur_ip + 2].u64_val });
                chain_len += 1;
                cur_ip += 4;
            } else {
                break;
            }
        }
        let cold_lbl = x64_new_label(a);
        let resume_lbl = x64_new_label(a);
        x64_cmp_mi8(a, gi.is64, R14, gi.global_idx * 8, 0);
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
            func_lbl: func_lbls[ins.a],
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
        && (ins.a as i64) < fast_lbls.len && fast_lbls[ins.a] >= 0 {
        let fidx = ins.a as i64;
        let is_gf = fidx < guard_funcs.len && guard_funcs[fidx].global_idx >= 0;
        let tidx = m.functions[fidx - (m.imported_funcs as i64)];
        let fty = m.subtypes[tidx];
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
        let extra_s = if ns > 5 { ns - 5 } else { 0 };
        if extra_s == 0 || vs.stack.len >= n {
        var args: VVal[16] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
        var arg_reg_mask: u32 = 0;
        var arg_xmm_mask: u32 = 0;
        let n_on_vs = if vs.stack.len < n { vs.stack.len } else { n };
        let in_loop = blocks.len > 0 && blocks[blocks.len-1].is_loop;
        let inline_leaf = ip != vs.reuse.cached_ip && ip != vs.reuse.repeat_ip &&
                          numeric_can_inline(a, fidx, library_stack_trap, vs.inline_budget, in_loop);
        var combine: i8 = -1;
        let n_on_rsp = n - n_on_vs;
        var k = n - 1;
        while k >= n_on_rsp {
            let av = vs.stack.pop();
            if av.kind == VK_REG { arg_reg_mask |= vs_reg_bit(av.reg); }
            else if av.kind == VK_XMM { arg_xmm_mask |= vs_reg_bit(av.reg); }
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
                        vs_gpcache_evict_reg(a, vs, offsets, r);
                        vs.live_mask |= vs_reg_bit(r);
                    } else {
                        r = vs_alloc_reg(a, vs, offsets, arg_reg_mask);
                    }
                    x64_pop(a, r);
                    arg_reg_mask |= vs_reg_bit(r);
                    args[rk] = VVal { kind: VK_REG, reg: r, .. };
                }
                rk -= 1;
            }
        } else if vs.stack.len > 0 {
            // Spill below-call vstack items ONLY if any holds a caller-saved GP, XMM scratch, or pinned v128 local.
            var need_flush = false;
            for j in 0..vs.stack.len {
                let vk = vs.stack[j].kind;
                if vk == VK_REG || vk == VK_XMM || (vk == VK_VLOCAL && vs.vlocal_reg[vs.stack[j].local_idx] >= 0) {
                    need_flush = true;
                    break;
                }
            }
            if need_flush {
                // For (lhs op inline_call(...)) -> local, keep lhs in the
                // destination register across the call. All arguments must
                // already be in scratch registers so no read sees the early write.
                if inline_leaf && in_loop && !vs.in_hr && !vs.save_heights && !vs.has_shared_regs &&
                    vs.stack.len == 1 && vs.stack[0].kind == VK_REG && ip+2 < ins_end {
                    let op2 = m.insns[ip+1].opcode;
                    let dest = m.insns[ip+2];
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
        var s_args: VVal[12] = [VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}, VVal {}];
        var v_args: VVal[4] = [VVal {}, VVal {}, VVal {}, VVal {}];
        var si: i64 = 0;
        var vi: i64 = 0;
        for i in 0..n {
            if m.val_types[fty.start1 + i].kind == wtype::ValKind.V128 {
                v_args[vi] = args[i];
                vi += 1;
            } else {
                s_args[si] = args[i];
                si += 1;
            }
        }
        vs_vcache_flush(a, vs, offsets, !is_gf);
        if nv > 0 {
            vs_place_fast_vargs(a, vs, offsets, v_args[..nv], nv);
        }
        vs_vcache_clear(vs);
        if is_gf { vs_gpcache_flush(a, vs, offsets, false); }
        for ei in 5..ns {
            let av = s_args[ei];
            if av.kind == VK_REG {
                x64_push(a, av.reg);
            } else if av.kind == VK_LOCAL {
                let lr = vs.local_reg[av.local_idx];
                if lr >= 0 { x64_push(a, lr as! u8); }
                else { x64_push_m(a, RBP, vs_ldisp(vs, offsets, av.local_idx)); }
            } else if !av.is64 || vs_fits_i32(av.imm) {
                x64_push_imm32(a, av.imm as! i32);
            } else {
                x64_sub_ri(a, true, RSP, 8);
                x64_mov_mi32(a, false, RSP, 0, av.imm as! i32);
                x64_mov_mi32(a, false, RSP, 4, (av.imm >> 32) as! i32);
            }
        }
        let n_reg_s = if ns < 5 { ns } else { 5 };
        if n_reg_s > 0 {
            vs_gpcache_clear(vs);
            vs_place_fast_args(a, vs, offsets, s_args[..n_reg_s], n_reg_s);
        }
        vs.live_mask &= ~arg_reg_mask;
        vs.xmm_live_mask &= ~arg_xmm_mask;
        vs_gpcache_clear(vs);
        if vs.pinned_vlocals.len > 0 { vs_spill_xmm_caller(a, vs, offsets, ip); }
        if ip == vs.reuse.cached_ip {
            // The high word marks success even for a zero result. A miss
            // executes the normal stack check and all traps before saving.
            let hit = x64_new_label(a);
            x64_mov_rm(a,true,RAX,RBP,vs.reuse.spare_disp);
            x64_test_rr(a,true,RAX,RAX);
            x64_jcc(a,CC_NE,hit);
            x64_call(a,fast_lbls[fidx]);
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
            numeric_stack_check(a, leaf, library_stack_trap);
            vs.inline_budget -= (leaf.len as i64)+24;
            let start = leaf.start as i64;
            a.code.append(a.numeric_code[start..start+(leaf.len as i64)]);
        } else {
            x64_call(a, fast_lbls[fidx]);
        }
        if library_stack_trap >= 0 && !spectre && !vs.in_hr && !vs.save_heights &&
            fidx < a.checked_leaves.len && a.checked_leaves[fidx] && ip >= vs.body_start+2 &&
            vs.stack.len == 0 && ip >= vs.reuse.repeat_ip {
            if ip != vs.reuse.repeat_ip {
                let site = vs_pair_source(m,vs.body_start,ip);
                vs.reuse.source = -1;
                if site >= 0 {
                    let fi = m.insns[site].a;
                    if fi < a.stable_pairs.len && a.stable_pairs[fi] { vs.reuse.source = fi as i64; }
                }
            }
            let target = vs_repeat_target(a,m,ip,ins_end,vs.reuse.source);
            if target >= 0 {
                vs.reuse.repeat_ip = target;
                vs.reuse.repeat_disp = vs_ldisp(vs, offsets,m.insns[ip+1].a);
                // The tee may otherwise be kept entirely in a register.
                x64_mov_mr(a,true,RBP,vs.reuse.repeat_disp,RAX);
            }
        }
        if extra_s > 0 { x64_add_ri(a, true, RSP, (extra_s * 8) as! i32); }
        if vs.pinned_vlocals.len > 0 { vs_reload_xmm_caller(a, vs, offsets, ip); }
        if combine >= 0 {
            if m.insns[ip+1].opcode == 0x6A { x64_add_rr(a, false, combine as u8, RAX); }
            else { x64_xor_rr(a, false, combine as u8, RAX); }
            return true, ip+3;
        }
        if fty.len2 == 1 {
            if m.val_types[fty.start2].kind == wtype::ValKind.V128 {
                vs.xmm_live_mask |= vs_reg_bit(0);
                vs.stack.push(VVal { kind: VK_XMM, reg: 0, .. });
            } else {
                vs.live_mask |= vs_reg_bit(RAX);
                vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
            }
        } else if fty.len2 == 2 {
            vs.live_mask |= vs_reg_bit(RAX) | vs_reg_bit(RDX);
            vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
            vs.stack.push(VVal { kind: VK_REG, reg: RDX, .. });
        }
        return true, ip + 1;
        }
    }

    // Fast-ABI early return (`0x0F return`): place result in RAX/XMM0 and jump to fast_epilogue_lbl!
    if op == 0x0F && vs.fast_ret_kind != 0 {
        vs_emit_fast_ret_val(a, vs, offsets, vs.fast_ret_kind);
        vs_vcache_clear(vs);
        vs_gpcache_clear(vs);
        x64_jmp(a, vs.fast_epilogue_lbl);
        x64_flush_bounds_island(a);
        return true, ip + 1;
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
        vs_emit_fast_ret_val(a, vs, offsets, if rm == 1 { 2 } else { 3 });
        vs_vcache_flush(a, vs, offsets, true);
        if blk.else_lbl >= 0 { x64_bind(a, blk.else_lbl); }
        x64_bind(a, blk.end_lbl);
        vs_on_end(vs);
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
    if op == 0x02 && !vs.save_heights && !a.recording_layout {
        if vs.stack.len > 0 { vs_spill_prefix(a, vs, offsets, vs.stack.len); }
        let el = x64_new_label(a);
        vs_enter_block(vs, false);
        blocks.push(X64Block { opcode: 0x02, start_lbl: -1, else_lbl: -1, end_lbl: el, arity: 0, is_loop: false, .. });
        return true, ip + 1;
    }

    // scalar and v128 drop
    if op == 0x1A {
        if vs.stack.len > 0 {
            let v = vs.stack.pop();
            if v.kind == VK_REG { vs_free_reg(vs, v.reg); }
            else if v.kind == VK_XMM { vs_free_xmm(vs, v.reg); }
        } else {
            x64_add_ri(a, true, RSP, if ins.aux == 1 { 16 } else { 8 });
        }
        return true, ip + 1;
    }

    // Keep arithmetic on the virtual stack. Each instruction rounds at
    // its original precision, even for consecutive multiply and add.
    if vs.xmm_live_mask == 0 && ((op >= 0x92 && op <= 0x95) || (op >= 0xA0 && op <= 0xA3)) {
        let wide = op >= 0xA0;
        let k = if wide { op - 0xA0 } else { op - 0x92 };
        vs_pop_float(a, vs, offsets, 1, wide);
        vs_pop_float(a, vs, offsets, 0, wide);
        let dst = vs_alloc_reg(a, vs, offsets);
        numeric_float_op(a, if wide { 0xF2 } else { 0xF3 }, k, 0, 1);
        if wide { x64_movq_gpr_xmm(a, dst, 0); }
        else { x64_movd_gpr_xmm(a, dst, 0); }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, ip + 1;
    }

    // Ordered float comparison followed by scalar select. Compare in
    // the direction that makes unordered false for both A and AE. The
    // selected values can have a different width from the operands.
    if vs.xmm_live_mask == 0 && ((op >= 0x5D && op <= 0x60) || (op >= 0x63 && op <= 0x66))
        && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x1B && m.insns[ip + 1].aux != 1 {
        let wide = op >= 0x63;
        let k = if wide { op - 0x63 } else { op - 0x5D };
        let swap = k == 0 || k == 2;
        vs_pop_float(a, vs, offsets, if swap { 0 } else { 1 }, wide);
        vs_pop_float(a, vs, offsets, if swap { 1 } else { 0 }, wide);
        let dst = vs_pop_writable(a, vs, offsets, true);
        let first = vs_pop_raw(a, vs, offsets, vs_reg_bit(dst));
        let src, owned = vs_vval_to_readonly(a, vs, offsets, first, true, vs_reg_bit(dst));
        if wide { x64_ucomisd(a, 0, 1); } else { x64_ucomiss(a, 0, 1); }
        x64_cmovcc(a, true, if k < 2 { CC_A } else { CC_AE }, dst, src);
        if owned { vs_free_reg(vs, src); }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, ip + 2;
    }

    // scalar select (branchless cmov)
    if (op == 0x1B && ins.aux != 1) || (op == 0x1C && m.val_types[ins.pool_start].kind != wtype::ValKind.V128) {
        let cond = vs_pop_raw(a, vs, offsets);
        let cm = if cond.kind == VK_REG { vs_reg_bit(cond.reg) } else { 0 };
        let v2 = vs_pop_raw(a, vs, offsets, cm);
        let m2 = cm | (if v2.kind == VK_REG { vs_reg_bit(v2.reg) } else { 0 });
        let v1 = vs_pop_raw(a, vs, offsets, m2);
        if cond.kind == VK_IMM {
            if (cond.imm as! u32) != 0 {
                if v2.kind == VK_REG { vs_free_reg(vs, v2.reg); }
                vs.stack.push(v1);
            } else {
                if v1.kind == VK_REG { vs_free_reg(vs, v1.reg); }
                vs.stack.push(v2);
            }
            return true, ip + 1;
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

    // Fused v128 local.get + i64x2.extract_lane 0/1 (when unpinned on stack; checks vcache first!)
    if op == 0x20 && vs_is_v128_local(offsets, ins.a) && vs.vlocal_reg[ins.a] < 0 && ip + 1 < ins_end
        && m.insns[ip + 1].opcode == 0xFD1D {
        let lane = m.insns[ip + 1].a as i32;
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

    // Fused v128.load + i64x2.extract_lane 0/1 (memory 0, !spectre)
    if op == 0xFD00 && memory == 0 && !spectre && ip + 1 < ins_end
        && m.insns[ip + 1].opcode == 0xFD1D {
        let off = ins.u64_val;
        if off <= 0x7FFFFFFF && off + 16 <= 0x7FFFFFFF {
            let lane = (m.insns[ip + 1].a as u64) * 8;
            let addr = vs_pop_raw(a, vs, offsets);
            var areg: u8 = 0;
            var aown = false;
            if memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                areg = r; aown = own;
            } else {
                areg = vs_vval_to_writable(a, vs, offsets, addr, false);
                aown = true;
                if addr.kind == VK_REG { x64_mov_rr(a, false, areg, areg); }
            }
            vs_check_mem0_bounds(a, vs, offsets, memory64, off, 16, areg, addr, 0, traps.bounds);
            let dst = vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown);
            x64_load_idx64_d(a, dst, R12, areg, (off + lane) as! i32);
            if aown && areg != dst { vs_free_reg(vs, areg); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 2;
        }
    }

    // v128 local.get / local.set / local.tee
    if op >= 0x20 && op <= 0x22 && vs_is_v128_local(offsets, ins.a) {
        let idx = ins.a;
        if op == 0x20 {
            vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. });
            return true, ip + 1;
        }
        if op == 0x21 && vs.local_forward[idx] {
            if ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x20 && m.insns[ip + 1].a == idx {
                return true, ip + 2;
            }
            if ip + 2 < ins_end && m.insns[ip + 2].opcode == 0x20 && m.insns[ip + 2].a == idx {
                let ins1 = m.insns[ip + 1];
                let op1 = ins1.opcode;
                let val = vs_pop_vec_raw(a, vs, offsets);
                if op1 == 0x20 {
                    if vs_is_v128_local(offsets, ins1.a) {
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
            if op == 0x21 {
                let v = vs_pop_vec_raw(a, vs, offsets);
                if v.kind == VK_XMM { vs_free_xmm(vs, v.reg); }
            }
            return true, ip + 1;
        }
        let v = vs_pop_vec_raw(a, vs, offsets);
        if vs.stack.len > 0 { vs_detach_vlocal(a, vs, offsets, idx); }
        let xr = vs.vlocal_reg[idx];
        if xr >= 0 {
            let dx = xr as! u8;
            if v.kind == VK_VLOCAL && v.local_idx == idx {
            } else if v.kind == VK_XMM {
                if v.reg != dx { x64_sse_op(a, 0x66, 0x6F, dx, v.reg); }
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

    // scalar local.get / local.set / local.tee
    if op >= 0x20 && op <= 0x22 && vs_is_scalar_local(offsets, ins.a) {
        let idx = ins.a;
        let il = vs_insn_live(vs, ip);
        if op == 0x20 {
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
                        vs.gp_cache[ur] = -1;
                        vs.gp_dirty[ur] = false;
                        vs.live_mask |= vs_reg_bit(ur);
                        vs.stack.push(VVal { kind: VK_REG, reg: ur, .. });
                        return true, ip + 1;
                    }
                }
            }
            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
            return true, ip + 1;
        }
        if op == 0x21 {
            if vs.local_forward[idx] {
                if ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x20 && m.insns[ip + 1].a == idx {
                    return true, ip + 2;
                }
                if ip + 2 < ins_end && m.insns[ip + 2].opcode == 0x20 && m.insns[ip + 2].a == idx {
                    let ins1 = m.insns[ip + 1];
                    let op1 = ins1.opcode;
                    let val = vs_pop_raw(a, vs, offsets);
                    if op1 == 0x20 {
                        if vs_is_v128_local(offsets, ins1.a) {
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
            if (il & IL_DEAD_DEF) != 0 {
                let v = vs_pop_raw(a, vs, offsets);
                if v.kind == VK_REG { vs_free_reg(vs, v.reg); }
                return true, ip + 1;
            }
            // Pop top value first, detach any OLDER alias of idx, then write idx
            let v = vs_pop_raw(a, vs, offsets);
            if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
            let self_set = v.kind == VK_LOCAL && v.local_idx == idx;
            if !self_set {
                vs_gpcache_kill_local(vs, idx);
                if v.kind == VK_LOCAL { vs_bound_copy(vs, idx, v.local_idx); }
                else { vs_bound_kill(vs, idx); }
            }
            let lr = vs.local_reg[idx];
            if lr >= 0 {
                let dr = lr as! u8;
                if self_set {
                    // self-assign no-op
                } else if v.kind == VK_IMM {
                    x64_mov_ri_opt(a, v.is64, dr, v.imm);
                } else if v.kind == VK_REG {
                    if v.reg != dr { x64_mov_rr(a, true, dr, v.reg); }
                    vs_free_reg(vs, v.reg);
                } else {
                    let sr = vs.local_reg[v.local_idx];
                    if sr >= 0 { x64_mov_rr(a, true, dr, sr as! u8); }
                    else {
                        let cr = vs_gpcache_find(vs, v.local_idx);
                        if cr >= 0 { x64_mov_rr(a, true, dr, cr as! u8); }
                        else { x64_mov_rm(a, true, dr, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                    }
                }
            } else {
                let disp = vs_ldisp(vs, offsets, idx);
                let bb_only = (il & IL_BB_ONLY) != 0;
                if self_set {
                    // self-assign no-op
                } else if bb_only && v.kind == VK_REG {
                    vs_gpcache_set(a, vs, offsets, v.reg, idx, true);
                    vs_free_reg(vs, v.reg);
                } else if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                    if bb_only {
                        vs_gpconst_set(a, vs, offsets, idx, v.imm, v.is64);
                    } else {
                        x64_mov_mi32(a, true, RBP, disp, v.imm as! i32);
                    }
                } else {
                    let sr, s_own = vs_vval_to_readonly(a, vs, offsets, v, true);
                    if bb_only && s_own {
                        vs_gpcache_set(a, vs, offsets, sr, idx, true);
                        vs_free_reg(vs, sr);
                    } else {
                        x64_mov_mr(a, true, RBP, disp, sr);
                        vs_gpcache_set(a, vs, offsets, sr, idx);
                        if s_own { vs_free_reg(vs, sr); }
                    }
                }
            }
            return true, ip + 1;
        }
        // local.tee
        if (il & IL_DEAD_DEF) != 0 {
            return true, ip + 1;
        }
        let v = vs_pop_raw(a, vs, offsets);
        if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
        let self_tee = v.kind == VK_LOCAL && v.local_idx == idx;
        if !self_tee {
            vs_gpcache_kill_local(vs, idx);
            if v.kind == VK_LOCAL { vs_bound_copy(vs, idx, v.local_idx); }
            else { vs_bound_kill(vs, idx); }
        }
        let lr = vs.local_reg[idx];
        if lr >= 0 {
            let dr = lr as! u8;
            if self_tee {
            } else if v.kind == VK_IMM {
                x64_mov_ri_opt(a, v.is64, dr, v.imm);
            } else if v.kind == VK_REG {
                if v.reg != dr { x64_mov_rr(a, true, dr, v.reg); }
                vs_free_reg(vs, v.reg);
            } else {
                let sr = vs.local_reg[v.local_idx];
                if sr >= 0 { x64_mov_rr(a, true, dr, sr as! u8); }
                else {
                    let cr = vs_gpcache_find(vs, v.local_idx);
                    if cr >= 0 { x64_mov_rr(a, true, dr, cr as! u8); }
                    else { x64_mov_rm(a, true, dr, RBP, vs_ldisp(vs, offsets, v.local_idx)); }
                }
            }
            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
        } else {
            let disp = vs_ldisp(vs, offsets, idx);
            let bb_only = (il & IL_BB_ONLY) != 0;
            if self_tee {
                vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
            } else if bb_only && v.kind == VK_REG {
                vs_gpcache_set(a, vs, offsets, v.reg, idx, true);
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
                if bb_only && s_own {
                    vs_gpcache_set(a, vs, offsets, sr, idx, true);
                    vs_free_reg(vs, sr);
                    vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
                } else {
                    x64_mov_mr(a, true, RBP, disp, sr);
                    vs_gpcache_set(a, vs, offsets, sr, idx);
                    if s_own {
                        vs.stack.push(VVal { kind: VK_REG, reg: sr, .. });
                    } else {
                        vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
                    }
                }
            }
        }
        return true, ip + 1;
    }

    // scalar global.get / global.set (non-vector, non-store-imported)
    if (op == 0x23 || op == 0x24) && !(ins.a < vector_globals.len && vector_globals[ins.a] != 0)
        && !(vs.store_mode && ins.a < m.imported_globals) {
        let disp = ((ins.a as i64) * 8) as! i32;
        if op == 0x23 {
            let r = vs_alloc_reg(a, vs, offsets);
            x64_mov_rm(a, true, r, R14, disp);
            vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
        } else {
            let v = vs_pop_raw(a, vs, offsets);
            if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                x64_mov_mi32(a, true, R14, disp, v.imm as! i32);
            } else {
                let r, own = vs_vval_to_readonly(a, vs, offsets, v, true);
                x64_mov_mr(a, true, R14, disp, r);
                if own { vs_free_reg(vs, r); }
            }
        }
        return true, ip + 1;
    }

    // constants
    if op == 0x41 || op == 0x43 {
        vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: ins.a as u64, .. });
        return true, ip + 1;
    }
    if op == 0x42 || op == 0x44 {
        vs.stack.push(VVal { kind: VK_IMM, is64: true, imm: ins.u64_val, .. });
        return true, ip + 1;
    }

    // memory.size (memory 0) + fused `memory.size << 16` -> R13 (exact byte size already in register!)
    if op == 0x3F && memory == 0 && !vs.store_mode {
        if ip + 2 < ins_end {
            let n1 = m.insns[ip + 1];
            let n2 = m.insns[ip + 2];
            if memory64 && n1.opcode == 0x42 && n1.u64_val == 16 && n2.opcode == 0x86 {
                let r = vs_alloc_reg(a, vs, offsets);
                x64_mov_rr(a, true, r, R13);
                vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
                return true, ip + 3;
            }
            if !memory64 && n1.opcode == 0x41 && n1.a == 16 && n2.opcode == 0x74 {
                let r = vs_alloc_reg(a, vs, offsets);
                x64_mov_rr(a, false, r, R13);
                vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
                return true, ip + 3;
            }
        }
        let r = vs_alloc_reg(a, vs, offsets);
        x64_mov_rm(a, true, r, R15, 0);
        vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
        return true, ip + 1;
    }

    // Out-of-line cold trap guard: `if(void) { [i32.const; call f]; unreachable } end`
    // Never returns to `end`, so the hot fallthrough keeps the virtual stack live without flushing!
    if op == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) {
        let tn, tfi, targ, thas = vs_match_cold_trap(m, ip, ins_end, cs.allow_traps);
        if tn > 0 {
            let cond = vs_pop_raw(a, vs, offsets);
            if cond.kind == VK_IMM {
                if (cond.imm as! u32) != 0 {
                    let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                    x64_jmp(a, tlbl);
                }
                return true, ip + tn;
            }
            let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
            let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
            x64_test_rr(a, false, cr, cr);
            if cown { vs_free_reg(vs, cr); }
            x64_jcc(a, CC_NE, tlbl);
            return true, ip + tn;
        }
    }

    // When branches discard operands the main emitter records the base
    // height of each if, including those following a comparison.
    if op == 0x04 && !vs.save_heights {
        let cond = vs_pop_raw(a, vs, offsets);
        var was_cold_if = false;
        if cs && !spectre {
            let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, fast_lbls, ip, ins_end);
            if ck != 0 {
                if vs_cold_call_stack_safe(vs, ck) {
                    let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
                    x64_test_rr(a, false, cr, cr);
                    if cown { vs_free_reg(vs, cr); }
                    return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, CC_NE, ck, cend, ccall, cargs, cbase, coff, ins_end);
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
        let cond = vs_pop_raw(a, vs, offsets);
        if cs && !spectre {
            let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, fast_lbls, blocks, ip, ins_end);
            if bok && vs_cold_call_stack_safe(vs, 1) {
                let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
                x64_test_rr(a, false, cr, cr);
                if cown { vs_free_reg(vs, cr); }
                return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, CC_E, 1, bcall, bcall, bargs, 0, 0);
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
            var targets: i64[>..] = [];
            for k in 0..n {
                let lbl_d = m.u32_pool[ins.pool_start + k];
                let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                targets.push(if target.is_loop { target.start_lbl } else { target.end_lbl });
            }
            x64_emit_br_table_pic(a, targets, def_lbl, spectre, vs.store_mode);
        } else {
            for k in 0..n {
                let lbl_d = m.u32_pool[ins.pool_start + k];
                let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                x64_cmp_ri(a, false, RAX, k as! i32);
                x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
            }
            x64_jmp(a, def_lbl);
        }
        return true, ip + 1;
    }

    // i32.eqz / i64.eqz (0x45 / 0x50) + fused double-eqz and eqz + if / br_if / cold-trap
    if op == 0x45 || op == 0x50 {
        let w64 = op == 0x50;
        let lhs = vs_pop_raw(a, vs, offsets);
        var nip = ip + 1;
        while nip + 1 < ins_end && m.insns[nip].opcode == 0x21 && vs.local_forward[m.insns[nip].a]
            && m.insns[nip + 1].opcode == 0x20 && m.insns[nip + 1].a == m.insns[nip].a {
            nip += 2;
        }
        if nip < ins_end {
            let next = m.insns[nip];
            if next.opcode == 0x45 {
                // Double negation (`!= 0`): fuse with br_if, if, cold-trap, or setne
                var nip2 = nip + 1;
                while nip2 + 1 < ins_end && m.insns[nip2].opcode == 0x21 && vs.local_forward[m.insns[nip2].a]
                    && m.insns[nip2 + 1].opcode == 0x20 && m.insns[nip2 + 1].a == m.insns[nip2].a {
                    nip2 += 2;
                }
                if nip2 < ins_end {
                    let n2 = m.insns[nip2];
                    if n2.opcode == 0x0D {
                        if cs && !spectre {
                            let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, fast_lbls, blocks, nip2, ins_end);
                            if bok && vs_cold_call_stack_safe(vs, 1) {
                                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                                x64_test_rr(a, w64, lr, lr);
                                if lown { vs_free_reg(vs, lr); }
                                return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, CC_E, 1, bcall, bcall, bargs, 0, 0);
                            }
                        }
                        let target = blocks[blocks.len - 1 - (n2.a as i64)];
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        vs_flush(a, vs, offsets, true);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                        return true, nip2 + 1;
                    }
                    if n2.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) {
                        let tn, tfi, targ, thas = vs_match_cold_trap(m, nip2, ins_end, cs.allow_traps);
                        if tn > 0 {
                            let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            x64_jcc(a, CC_NE, tlbl);
                            return true, nip2 + tn;
                        }
                    }
                    if n2.opcode == 0x04 && !vs.save_heights {
                        var was_cold_if = false;
                        if cs && !spectre {
                            let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, fast_lbls, nip2, ins_end);
                            if ck != 0 {
                                if vs_cold_call_stack_safe(vs, ck) {
                                    let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                                    x64_test_rr(a, w64, lr, lr);
                                    if lown { vs_free_reg(vs, lr); }
                                    return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, CC_NE, ck, cend, ccall, cargs, cbase, coff, ins_end);
                                }
                                was_cold_if = true;
                            }
                        }
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        vs_flush(a, vs, offsets, !was_cold_if);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        return true, vs_start_if(a, vs, m, blocks, nip2, ins_end, vs.in_hr, CC_NE);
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
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                let dst = vs_alloc_dst_or_reuse(a, vs, offsets, lr, lown);
                x64_test_rr(a, w64, lr, lr);
                if lown && lr != dst { vs_free_reg(vs, lr); }
                x64_setcc(a, CC_NE, dst);
                x64_movzx_r8(a, dst, dst);
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                return true, nip2;
            }
            if next.opcode == 0x0D {
                if cs && !spectre {
                    let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, fast_lbls, blocks, nip, ins_end);
                    if bok && vs_cold_call_stack_safe(vs, 1) {
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, CC_NE, 1, bcall, bcall, bargs, 0, 0);
                    }
                }
                let target = blocks[blocks.len - 1 - (next.a as i64)];
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets, true);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
                return true, nip + 1;
            }
            if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) {
                let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
                if tn > 0 {
                    let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                    let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    x64_test_rr(a, w64, lr, lr);
                    if lown { vs_free_reg(vs, lr); }
                    x64_jcc(a, CC_E, tlbl);
                    return true, nip + tn;
                }
            }
            if cs && vs_can_fold_trap(cs, vs, spectre) {
                if next.opcode == 0x72 && vs.stack.len >= 1
                    && vs.stack[vs.stack.len - 1].kind == VK_IMM && vs.stack[vs.stack.len - 1].imm == 0 {
                    if nip + 1 < ins_end && m.insns[nip + 1].opcode == 0x04 {
                        let tn, tfi, targ, thas = vs_match_cold_trap(m, nip + 1, ins_end, cs.allow_traps);
                        if tn > 0 {
                            let _ = vs.stack.pop();
                            let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            x64_jcc(a, CC_E, tlbl);
                            return true, nip + 1 + tn;
                        }
                    }
                    let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip + 1, ins_end, cs.allow_traps);
                    if or_ok {
                        let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                        x64_test_rr(a, w64, lr, lr);
                        if lown { vs_free_reg(vs, lr); }
                        x64_jcc(a, CC_E, tlbl);
                        return true, nip + 1;
                    }
                }
                let or_ok, tfi, targ, thas = vs_match_or_cold_trap(vs, m, nip, ins_end, cs.allow_traps);
                if or_ok {
                    let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                    let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    x64_test_rr(a, w64, lr, lr);
                    if lown { vs_free_reg(vs, lr); }
                    x64_jcc(a, CC_E, tlbl);
                    vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: 0, .. });
                    return true, nip;
                }
            }
            if next.opcode == 0x04 && !vs.save_heights {
                var was_cold_if = false;
                if cs && !spectre {
                    let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, fast_lbls, nip, ins_end);
                    if ck != 0 {
                        if vs_cold_call_stack_safe(vs, ck) {
                            let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                            x64_test_rr(a, w64, lr, lr);
                            if lown { vs_free_reg(vs, lr); }
                            return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, CC_E, ck, cend, ccall, cargs, cbase, coff, ins_end);
                        }
                        was_cold_if = true;
                    }
                }
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets, !was_cold_if);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                return true, vs_start_if(a, vs, m, blocks, nip, ins_end, vs.in_hr, CC_E);
            }
            if blocks.len > 0 && ((next.opcode == 0x05 && blocks[blocks.len - 1].res_mode == 3)
                || (next.opcode == 0x0B && blocks[blocks.len - 1].res_mode == 4)) {
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets, true);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                return true, vs_finish_sc_branch(a, vs, m, blocks, nip, ins_end, vs.in_hr, CC_E);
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
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, nip;
    }

    // integer comparisons (0x46..0x4F, 0x51..0x5A) + fused cmp + [eqz / dead set-get] + if / br_if
    if (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
        let w64 = op >= 0x51;
        let k = if w64 { op - 0x51 } else { op - 0x46 };
        let rhs = vs_pop_raw(a, vs, offsets);
        let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
        let lhs = vs_pop_raw(a, vs, offsets, rm);
        return true, vs_finish_cmp(a, vs, m, ip, ins_end, offsets, blocks, traps, memory64, spectre, func_lbls, cs, fast_lbls, w64, cc_table[k], lhs, rhs);
    }

    // integer binary ops (0x6A..0x78, 0x7C..0x8A)
    if (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A) {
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

        // Elide redundant `(x & 63)` / `(x & 31)` right before shift (x86-64 hardware already masks CL!)
        if k == 7 && rhs.kind == VK_IMM && ip + 1 < ins_end {
            let want_mask: u64 = if w64 { 63 } else { 31 };
            let rbits = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
            let nop = m.insns[ip + 1].opcode;
            if rbits == want_mask && ((w64 && nop >= 0x86 && nop <= 0x88) || (!w64 && nop >= 0x74 && nop <= 0x76)) {
                vs.stack.push(lhs);
                return true, ip + 1;
            }
        }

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
                            if cs && !spectre {
                                let bok, bcall, bargs = vs_match_cold_br_call(m, offsets, fast_lbls, blocks, nip, ins_end);
                                if bok && vs_cold_call_stack_safe(vs, 1) {
                                    let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                                    x64_test_ri(a, tw64, vr, timm);
                                    if vown { vs_free_reg(vs, vr); }
                                    return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, cc ^ 1, 1, bcall, bcall, bargs, 0, 0);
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
                        if next.opcode == 0x04 && cs && vs_can_fold_trap(cs, vs, spectre) {
                            let tn, tfi, targ, thas = vs_match_cold_trap(m, nip, ins_end, cs.allow_traps);
                            if tn > 0 {
                                let tlbl = vs_alloc_cold_trap(a, cs, func_lbls, tfi, targ, thas);
                                let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                                x64_test_ri(a, tw64, vr, timm);
                                if vown { vs_free_reg(vs, vr); }
                                x64_jcc(a, cc, tlbl);
                                return true, nip + tn;
                            }
                        }
                        if next.opcode == 0x04 && !vs.save_heights {
                            var was_cold_if = false;
                            if cs && !spectre {
                                let ck, cend, ccall, cargs, cbase, coff = vs_match_cold_call(m, offsets, fast_lbls, nip, ins_end);
                                if ck != 0 {
                                    if vs_cold_call_stack_safe(vs, ck) {
                                        let vr, vown = vs_vval_to_readonly(a, vs, offsets, val_v, tw64);
                                        x64_test_ri(a, tw64, vr, timm);
                                        if vown { vs_free_reg(vs, vr); }
                                        return true, vs_emit_cold_call(a, vs, m, offsets, cs, fast_lbls, traps, memory64, cc, ck, cend, ccall, cargs, cbase, coff, ins_end);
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

        // In-place cached local update: local.get X; <rhs>; add/sub/and/or/xor; local.set X
        if (k == 0 || k == 1 || k == 7 || k == 8 || k == 9) && lhs.kind == VK_LOCAL
            && vs.local_reg[lhs.local_idx] >= 0 && ip + 1 < ins_end
            && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == lhs.local_idx
            && !vs_local_below(vs, lhs.local_idx, vs.stack.len) {
            let dr = vs.local_reg[lhs.local_idx] as! u8;
            vs_emit_alu_vval(a, vs, offsets, w64, k, dr, rhs);
            vs_bound_kill(vs, lhs.local_idx);
            return true, ip + 2;
        }

        // In-place memory update for unpinned cross-CF i64 local: local.get X; i64.const C; add/sub; local.set X
        if (k == 0 || k == 1) && w64 && lhs.kind == VK_LOCAL
            && vs.local_reg[lhs.local_idx] < 0 && rhs.kind == VK_IMM && vs_fits_i32(rhs.imm)
            && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == lhs.local_idx
            && !vs_local_below(vs, lhs.local_idx, vs.stack.len)
            && vs_gpcache_find(vs, lhs.local_idx, 0) < 0 {
            let il1 = vs_insn_live(vs, ip + 1);
            if (il1 & (IL_DEAD_DEF | IL_BB_ONLY)) == 0 {
                let im = rhs.imm as! i32;
                if im != 0 {
                    x64_alu_mi(a, true, if k == 0 { 0 } else { 5 }, RBP, vs_ldisp(vs, offsets, lhs.local_idx), im);
                }
                vs_bound_kill(vs, lhs.local_idx);
                return true, ip + 2;
            }
        }

        // Commutative in-place update: <lhs>; local.get X; add/and/or/xor; local.set X
        if (k == 0 || k == 7 || k == 8 || k == 9) && rhs.kind == VK_LOCAL
            && vs.local_reg[rhs.local_idx] >= 0 && ip + 1 < ins_end
            && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == rhs.local_idx
            && !vs_local_below(vs, rhs.local_idx, vs.stack.len) {
            let dr = vs.local_reg[rhs.local_idx] as! u8;
            vs_emit_alu_vval(a, vs, offsets, w64, k, dr, lhs);
            vs_bound_kill(vs, rhs.local_idx);
            return true, ip + 2;
        }

        // Fold `local.get ptr; i64.const C; i64.add` directly into an immediately following memory-0 load
        // when `ptr` already has a proven memory-0 bound (> 0 => ptr <= R13 << 2^64, so ptr+C cannot wrap)!
        if op == 0x7C && memory64 && !spectre && !vs.in_hr && ip + 1 < ins_end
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
                    vs_check_mem0_bounds(a, vs, offsets, true, eff, lw, areg, lhs, 0, traps.bounds);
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
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + (if fuse_sx { 3 } else { 2 });
                }
            }
        }
        // Scoped `(base + C)` bounds-check subsumption + LEA fusion for any scalar local (preserves exact u64 wrap semantics!).
        if op == 0x7C && memory64 && !spectre && !vs.in_hr && ip + 1 < ins_end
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
                    let had_boff = vs_boff_find(vs, lhs.local_idx, rhs.imm) >= sum;
                    let eff = (rhs.imm as! i64) + (loff as i64);
                    let can_fold = eff >= -2147483648 && eff <= 2147483647;
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                    let fuse_sx = nop == 0x28 && ip + 2 < ins_end && m.insns[ip + 2].opcode == 0xAC;
                    // If lhs is already proven < R13 (<= 2^56), lhs + rhs.imm (0..2^31-1) cannot wrap u64!
                    if lhs_bounded && rhs.imm + loff <= 0x7FFFFFFF && rhs.imm + sum <= 0x7FFFFFFF {
                        let tot = rhs.imm + sum;
                        if vs.bound_val[lhs.local_idx] < tot && !had_boff {
                            vs_emit_fast_bounds(a, vs, offsets, true, rhs.imm + loff, lw, breg, 0, traps.bounds);
                            vs_bound_record(vs, lhs.local_idx, tot);
                        }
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
                        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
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
                        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                        return true, ip + (if fuse_sx { 3 } else { 2 });
                    }
                    let areg = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                    if rhs.imm != 0 {
                        x64_lea_disp(a, areg, breg, rhs.imm as! i32);
                    } else if areg != breg {
                        x64_mov_rr(a, true, areg, breg);
                    }
                    if !had_boff {
                        vs_emit_fast_bounds(a, vs, offsets, true, loff, lw, areg, 0, traps.bounds);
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
                    vs.stack.push(VVal { kind: VK_REG, reg: areg, .. });
                    return true, ip + (if fuse_sx { 3 } else { 2 });
                }
            }
            if nop == 0xFD00 && next.b == 0 {
                let loff = next.u64_val;
                if loff <= 0x7FFFFFFF && loff + 16 <= 0x7FFFFFFF {
                    let sum = loff + 16;
                    let had_boff = vs_boff_find(vs, lhs.local_idx, rhs.imm) >= sum;
                    let eff = (rhs.imm as! i64) + (loff as i64);
                    let can_fold = eff >= -2147483648 && eff <= 2147483647;
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, lhs, true);
                    var lreg: u8 = breg;
                    var lown = bown;
                    var ld: i32 = 0;
                    if lhs_bounded && rhs.imm + loff <= 0x7FFFFFFF && rhs.imm + sum <= 0x7FFFFFFF {
                        let tot = rhs.imm + sum;
                        if vs.bound_val[lhs.local_idx] < tot && !had_boff {
                            vs_emit_fast_bounds(a, vs, offsets, true, rhs.imm + loff, 16, breg, 0, traps.bounds);
                            vs_bound_record(vs, lhs.local_idx, tot);
                        }
                        ld = (rhs.imm + loff) as! i32;
                    } else if had_boff && can_fold {
                        ld = eff as! i32;
                    } else {
                        let areg = vs_alloc_dst_or_reuse(a, vs, offsets, breg, bown);
                        if rhs.imm != 0 { x64_lea_disp(a, areg, breg, rhs.imm as! i32); }
                        else if areg != breg { x64_mov_rr(a, true, areg, breg); }
                        if bown && breg != areg { vs_free_reg(vs, breg); }
                        if !had_boff {
                            vs_emit_fast_bounds(a, vs, offsets, true, loff, 16, areg, 0, traps.bounds);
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
                    let tidx = next.a;
                    let il_t = vs_insn_live(vs, ip + 1);
                    let dead_t = (il_t & IL_DEAD_DEF) != 0;
                    let loff = n2.u64_val;
                    let sum = loff + 8;
                    let lhs_subsumes = lhs_bounded && rhs.imm + sum <= 0x7FFFFFFF && vs.bound_val[lhs.local_idx] >= rhs.imm + sum;
                    let had_boff = lhs_subsumes || vs_boff_find(vs, lhs.local_idx, rhs.imm) >= sum;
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
                        vs_emit_fast_bounds(a, vs, offsets, true, loff, 8, areg, 0, traps.bounds);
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

        // Identity folding for `0 | x` / `x | 0`
        if k == 8 {
            if lhs.kind == VK_IMM && (if w64 { lhs.imm == 0 } else { (lhs.imm as! u32) == 0 })
                && (w64 || (ip + 1 < ins_end && (m.insns[ip + 1].opcode == 0x04 || m.insns[ip + 1].opcode == 0x0D || m.insns[ip + 1].opcode == 0x72 || m.insns[ip + 1].opcode == 0x45))) {
                vs.stack.push(rhs);
                return true, ip + 1;
            }
            if rhs.kind == VK_IMM && (if w64 { rhs.imm == 0 } else { (rhs.imm as! u32) == 0 })
                && (w64 || (ip + 1 < ins_end && (m.insns[ip + 1].opcode == 0x04 || m.insns[ip + 1].opcode == 0x0D || m.insns[ip + 1].opcode == 0x72 || m.insns[ip + 1].opcode == 0x45))) {
                vs.stack.push(lhs);
                return true, ip + 1;
            }
        }
        // Standard add/sub/and/or/xor (with LEA fusion for non-destructive add/sub of pinned or gp_cache locals!)
        if k == 0 || k == 1 || k == 7 || k == 8 || k == 9 {
            // Fast 1-instruction LEA for pinned/cached local +/- imm32
            if (k == 0 || k == 1) && lhs.kind == VK_LOCAL
                && rhs.kind == VK_IMM && (!w64 || vs_fits_i32(rhs.imm)) {
                let sr_i: i32 = if vs.local_reg[lhs.local_idx] >= 0 { vs.local_reg[lhs.local_idx] as i32 }
                    else { vs_gpcache_find(vs, lhs.local_idx, 0) };
                let im = rhs.imm as! i32;
                if sr_i >= 0 && (k == 0 || im != -2147483648) {
                    let sr = sr_i as! u8;
                    let disp = if k == 0 { im } else { 0 - im };
                    let dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr));
                    if disp == 0 { x64_mov_rr(a, w64, dst, sr); }
                    else { x64_lea_disp_w(a, w64, dst, sr, disp); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
            }
            // Fast 1-instruction LEA for pinned/cached local + pinned/cached local
            if k == 0 && lhs.kind == VK_LOCAL && rhs.kind == VK_LOCAL {
                let l_i: i32 = if vs.local_reg[lhs.local_idx] >= 0 { vs.local_reg[lhs.local_idx] as i32 }
                    else { vs_gpcache_find(vs, lhs.local_idx, 0) };
                let r_i: i32 = if vs.local_reg[rhs.local_idx] >= 0 { vs.local_reg[rhs.local_idx] as i32 }
                    else { vs_gpcache_find(vs, rhs.local_idx, 0) };
                if l_i >= 0 && r_i >= 0 {
                    let lr = l_i as! u8;
                    let rr = r_i as! u8;
                    let dst = vs_alloc_reg(a, vs, offsets, vs_reg_bit(lr) | vs_reg_bit(rr));
                    x64_lea_sib_w(a, w64, dst, lr, rr);
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
            }
            // Commutative: if rhs is an owned VK_REG and lhs is NOT VK_REG, reuse rhs as dst!
            if (k == 0 || k == 7 || k == 8 || k == 9) && rhs.kind == VK_REG && lhs.kind != VK_REG {
                vs_gpcache_evict_reg(a, vs, offsets, rhs.reg);
                vs_emit_alu_vval(a, vs, offsets, w64, k, rhs.reg, lhs);
                vs.stack.push(VVal { kind: VK_REG, reg: rhs.reg, .. });
                return true, ip + 1;
            }
            let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, rm);
            vs_emit_alu_vval(a, vs, offsets, w64, k, dst, rhs);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // mul (with scaled-index LEA fusion, *3/*5/*9 LEA, power-of-two shift, and zero-copy 3-operand imul-imm!)
        if k == 2 {
            if rhs.kind == VK_IMM {
                let v = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
                let sh = vs_power_of_two(v);
                // Fused `base + (idx * 2|4|8)` -> single-instruction `lea (%base, %idx, 2|4|8), %dst`!
                if sh >= 1 && sh <= 3 && ip + 1 < ins_end
                    && m.insns[ip + 1].opcode == (if w64 { 0x7C } else { 0x6A })
                    && vs.stack.len >= 1 && lhs.kind != VK_IMM && vs.stack[vs.stack.len - 1].kind != VK_IMM {
                    let base = vs.stack.pop();
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, base, w64);
                    let bm = vs_reg_bit(breg);
                    let ireg, iown = vs_vval_to_readonly(a, vs, offsets, lhs, w64, if bown { bm } else { 0 });
                    let im = vs_reg_bit(ireg);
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
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 2;
                }
                if v == 3 || v == 5 || v == 9 {
                    let scale: u8 = if v == 3 { 1 } else if v == 5 { 2 } else { 3 };
                    let sr, sown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    let dst = if sown && vs.gp_cache[sr] < 0 { sr } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr)) };
                    x64_lea_sib_scale_w(a, w64, dst, sr, sr, scale);
                    if sown && sr != dst { vs_free_reg(vs, sr); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
                if sh < 0 && (!w64 || vs_fits_i32(v)) {
                    let sr, sown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                    let dst = if sown && vs.gp_cache[sr] < 0 { sr } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(sr)) };
                    if w64 { x64_imul_rri(a, true, dst, sr, v as! i32); }
                    else { x64_mul_i32_const(a, dst, sr, v as u32, sr); }
                    if sown && sr != dst { vs_free_reg(vs, sr); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
            }
            let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, rm);
            if rhs.kind == VK_IMM {
                let v = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
                let sh = vs_power_of_two(v);
                if sh == 0 {
                    // mul by 1 -> no-op (for i32 ensure zero-ext already done by writable)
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
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // Constant unsigned division and remainder. Zero still traps below.
        if (k == 4 || k == 6) && rhs.kind == VK_IMM {
            let v = if w64 { rhs.imm } else { rhs.imm & 0xFFFFFFFF };
            let sh = vs_power_of_two(v);
            if sh >= 0 {
                let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64);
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
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                return true, ip + 1;
            }
            if !w64 && v != 0 {
                let num = vs_vval_to_writable(a, vs, offsets, lhs, false);
                // A wrap or a register result may still carry high bits.
                if lhs.kind == VK_REG { x64_mov_rr(a, false, num, num); }
                let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(num));
                x64_div_rem_u32_const(a, num, tmp, v, k == 6);
                vs_free_reg(vs, tmp);
                vs.stack.push(VVal { kind: VK_REG, reg: num, .. });
                return true, ip + 1;
            }
        }

        // shifts / rotates (k = 10..14)
        if k >= 10 {
            let sub: u8 = if k == 10 { 4 } else if k == 11 { 7 } else if k == 12 { 5 } else if k == 13 { 0 } else { 1 };
            if rhs.kind == VK_IMM {
                let sh = (rhs.imm & (if w64 { 63 } else { 31 })) as! u8;
                // Fused `base + (idx << 1|2|3)` -> single-instruction `lea (%base, %idx, 2|4|8), %dst`!
                if k == 10 && sh >= 1 && sh <= 3 && ip + 1 < ins_end
                    && m.insns[ip + 1].opcode == (if w64 { 0x7C } else { 0x6A })
                    && vs.stack.len >= 1 && lhs.kind != VK_IMM && vs.stack[vs.stack.len - 1].kind != VK_IMM {
                    let base = vs.stack.pop();
                    let breg, bown = vs_vval_to_readonly(a, vs, offsets, base, w64);
                    let bm = vs_reg_bit(breg);
                    let ireg, iown = vs_vval_to_readonly(a, vs, offsets, lhs, w64, if bown { bm } else { 0 });
                    let im = vs_reg_bit(ireg);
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
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 2;
                }
                let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64);
                if a.isa >= 3 && k >= 13 && sh != 0 {
                    x64_vex_rrr(a,3,3,w64,0xf0,dst,0,dst); // rorx
                    a.code.push(if sub == 1 { sh } else if w64 { 64-sh } else { 32-sh });
                } else if sh != 0 { x64_shift_imm(a, w64, sub, dst, sh); }
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                return true, ip + 1;
            }
            if a.isa >= 3 && k <= 12 {
                let dst = vs_vval_to_writable(a,vs,offsets,lhs,w64,rm);
                let count, owned = vs_vval_to_readonly(a,vs,offsets,rhs,w64,vs_reg_bit(dst));
                x64_bmi_shift(a,w64,sub,dst,count);
                if owned { vs_free_reg(vs,count); }
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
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
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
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
                    else { x64_mov_rm(a, w64, RAX, RBP, vs_ldisp(vs, offsets, lhs.local_idx)); }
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
                    else { x64_mov_rm(a, w64, RAX, RBP, vs_ldisp(vs, offsets, lhs.local_idx)); }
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
            x64_jcc(a, CC_E, traps.divide);
            let l_go = x64_new_label(a);
            let l_done = x64_new_label(a);
            x64_cmp_ri(a, w64, RCX, -1);
            x64_jcc(a, CC_NE, l_go);
            if w64 { x64_mov_ri64(a, RDX, 0x8000000000000000); }
            else { x64_mov_ri32(a, RDX, 0x80000000); }
            x64_cmp_rr(a, w64, RAX, RDX);
            x64_jcc(a, CC_NE, l_go);
            if k == 3 { x64_jmp(a, traps.overflow); }
            else { x64_xor_rr(a, false, RAX, RAX); x64_jmp(a, l_done); }
            x64_bind(a, l_go);
            if w64 { x64_cqo(a); } else { x64_cdq(a); }
            x64_idiv(a, w64, RCX);
            if k == 5 { x64_mov_rr(a, w64, RAX, RDX); }
            x64_bind(a, l_done);
        } else {
            x64_test_rr(a, w64, RCX, RCX);
            x64_jcc(a, CC_E, traps.divide);
            x64_xor_rr(a, false, RDX, RDX);
            x64_div(a, w64, RCX);
            if k == 6 { x64_mov_rr(a, w64, RAX, RDX); }
        }
        vs.live_mask |= vs_reg_bit(RAX);
        vs.stack.push(VVal { kind: VK_REG, reg: RAX, .. });
        return true, ip + 1;
    }

    // Fast inline memory.fill for small constant lengths (<= 64B, memory 0, !spectre)
    if op == 0xFC0B && memory == 0 && !spectre && vs.stack.len >= 1 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
        let raw_n = vs.stack[vs.stack.len - 1].imm;
        let n = if memory64 { raw_n } else { raw_n & 0xFFFFFFFF };
        if n <= (if a.small { 16 } else { 64 }) {
            let _ = vs_pop_raw(a, vs, offsets); // len
            let val_v = vs_pop_raw(a, vs, offsets);
            let vm = if val_v.kind == VK_REG { vs_reg_bit(val_v.reg) } else { 0 };
            let dst_v = vs_pop_raw(a, vs, offsets, vm);
            var dreg: u8 = 0;
            var down = false;
            if memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, dst_v, true, vm);
                dreg = r; down = own;
            } else {
                dreg = vs_vval_to_writable(a, vs, offsets, dst_v, false, vm);
                down = true;
                if dst_v.kind == VK_REG { x64_mov_rr(a, false, dreg, dreg); }
            }
            let dm = vs_reg_bit(dreg);
            if n == 0 {
                x64_cmp_rr(a, true, dreg, R13);
                x64_jcc(a, CC_A, traps.bounds);
                if val_v.kind == VK_REG { vs_free_reg(vs, val_v.reg); }
                if down { vs_free_reg(vs, dreg); }
                return true, ip + 1;
            }
            vs_check_mem0_bounds(a, vs, offsets, memory64, 0, n, dreg, dst_v, vm, traps.bounds);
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
    if op == 0xFC0A && ins.a == 0 && ins.b == 0 && !spectre && vs.stack.len >= 1 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
        let raw_n = vs.stack[vs.stack.len - 1].imm;
        let n = if memory64 { raw_n } else { raw_n & 0xFFFFFFFF };
        if n <= (if a.small { 16 } else { 64 }) {
            let _ = vs_pop_raw(a, vs, offsets); // len
            let src_v = vs_pop_raw(a, vs, offsets);
            let sm0 = if src_v.kind == VK_REG { vs_reg_bit(src_v.reg) } else { 0 };
            let dst_v = vs_pop_raw(a, vs, offsets, sm0);
            let dm0 = if dst_v.kind == VK_REG { vs_reg_bit(dst_v.reg) } else { 0 };
            var sreg: u8 = 0;
            var sown = false;
            if memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, src_v, true, dm0);
                sreg = r; sown = own;
            } else {
                sreg = vs_vval_to_writable(a, vs, offsets, src_v, false, dm0);
                sown = true;
                if src_v.kind == VK_REG { x64_mov_rr(a, false, sreg, sreg); }
            }
            let sm = vs_reg_bit(sreg);
            var dreg: u8 = 0;
            var down = false;
            if memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, dst_v, true, sm);
                dreg = r; down = own;
            } else {
                dreg = vs_vval_to_writable(a, vs, offsets, dst_v, false, sm);
                down = true;
                if dst_v.kind == VK_REG { x64_mov_rr(a, false, dreg, dreg); }
            }
            let both = sm | vs_reg_bit(dreg);
            if n == 0 {
                x64_cmp_rr(a, true, sreg, R13);
                x64_jcc(a, CC_A, traps.bounds);
                x64_cmp_rr(a, true, dreg, R13);
                x64_jcc(a, CC_A, traps.bounds);
                if down { vs_free_reg(vs, dreg); }
                if sown { vs_free_reg(vs, sreg); }
                return true, ip + 1;
            }
            var need_src = true;
            var need_dst = true;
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
            if need_src && need_dst && (vs.min_mem0_bytes >= n || memory64) {
                let btmp = vs_alloc_reg(a, vs, offsets, both);
                if vs.min_mem0_bytes >= n {
                    x64_lea_disp(a, btmp, R13, (0 - (n as i64)) as! i32);
                } else {
                    x64_mov_rr(a, true, btmp, R13);
                    x64_sub_ri(a, true, btmp, n as! i32);
                    x64_jcc(a, CC_B, traps.bounds);
                }
                x64_cmp_rr(a, true, sreg, btmp);
                x64_jcc(a, CC_A, traps.bounds);
                x64_cmp_rr(a, true, dreg, btmp);
                x64_jcc(a, CC_A, traps.bounds);
                vs_free_reg(vs, btmp);
                if !vs.in_hr {
                    if sidx >= 0 && sidx < vs.bound_val.len { vs_bound_record(vs, sidx as u32, n); }
                    if didx >= 0 && didx < vs.bound_val.len { vs_bound_record(vs, didx as u32, n); }
                }
            } else {
                if need_src { vs_check_mem0_bounds(a, vs, offsets, memory64, 0, n, sreg, src_v, both, traps.bounds); }
                if need_dst { vs_check_mem0_bounds(a, vs, offsets, memory64, 0, n, dreg, dst_v, both, traps.bounds); }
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
                let lo, hi, packed = vs_copy_prefix(vs, m, ip, memory64, n, library_stack_trap >= 0);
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
                    x64_store_idx64_d(a, R12, dreg, lo as u8, 0);
                    x64_store_idx64_d(a, R12, dreg, hi as u8, 8);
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
                } else {
                    let t1 = vs_alloc_reg(a, vs, offsets, both | vs_reg_bit(t0));
                    x64_load_idx64_d(a, t1, R12, sreg, (n - 8) as! i32);
                    x64_store_idx64_d(a, R12, dreg, t0, 0);
                    x64_store_idx64_d(a, R12, dreg, t1, (n - 8) as! i32);
                    vs_free_reg(vs, t1);
                }
                vs_free_reg(vs, t0);
            } else if n >= 4 {
                let t0 = vs_alloc_reg(a, vs, offsets, both);
                x64_load_idx32_d(a, t0, R12, sreg, 0);
                if n == 4 {
                    x64_store_idx32_d(a, R12, dreg, t0, 0);
                } else {
                    let t1 = vs_alloc_reg(a, vs, offsets, both | vs_reg_bit(t0));
                    x64_load_idx32_d(a, t1, R12, sreg, (n - 4) as! i32);
                    x64_store_idx32_d(a, R12, dreg, t0, 0);
                    x64_store_idx32_d(a, R12, dreg, t1, (n - 4) as! i32);
                    vs_free_reg(vs, t1);
                }
                vs_free_reg(vs, t0);
            } else if n >= 2 {
                let t0 = vs_alloc_reg(a, vs, offsets, both);
                x64_load_idx16_zx_d(a, t0, R12, sreg, 0);
                if n == 2 {
                    x64_store_idx16_d(a, R12, dreg, t0, 0);
                } else {
                    let t1 = vs_alloc_reg(a, vs, offsets, both | vs_reg_bit(t0));
                    x64_load_idx16_zx_d(a, t1, R12, sreg, 1);
                    x64_store_idx16_d(a, R12, dreg, t0, 0);
                    x64_store_idx16_d(a, R12, dreg, t1, 1);
                    vs_free_reg(vs, t1);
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

    // Scalar memory loads (memory 0 or extra memory with extra_off != 0, !spectre)
    if op >= 0x28 && op <= 0x35 && (memory == 0 || extra_off != 0) && !spectre {
        let w = vs_scalar_load_width(op);
        let off = ins.u64_val;
        if off <= 0x7FFFFFFF && off + w <= 0x7FFFFFFF {
            let addr = vs_pop_raw(a, vs, offsets);
            // Constant address statically within min_mem0_bytes -> zero bounds checks!
            if memory == 0 && addr.kind == VK_IMM {
                let base_a = if memory64 { addr.imm } else { addr.imm & 0xFFFFFFFF };
                let eff = base_a + off;
                if eff >= base_a && eff + w >= eff && eff + w <= vs.min_mem0_bytes && eff <= 0x7FFFFFFF {
                    let dst = vs_alloc_reg(a, vs, offsets);
                    let d = eff as! i32;
                    if op == 0x28 || op == 0x2A || op == 0x35 { x64_mov_rm(a, false, dst, R12, d); }
                    else if op == 0x29 || op == 0x2B { x64_mov_rm(a, true, dst, R12, d); }
                    else if op == 0x2C { x64_load_disp8_sx(a, false, dst, R12, d); }
                    else if op == 0x2D || op == 0x31 { x64_load_disp8_zx(a, dst, R12, d); }
                    else if op == 0x2E { x64_load_disp16_sx(a, false, dst, R12, d); }
                    else if op == 0x2F || op == 0x33 { x64_load_disp16_zx(a, dst, R12, d); }
                    else if op == 0x30 { x64_load_disp8_sx(a, true, dst, R12, d); }
                    else if op == 0x32 { x64_load_disp16_sx(a, true, dst, R12, d); }
                    else { x64_load_disp32_sx64(a, dst, R12, d); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
            }
            var areg: u8 = 0;
            var aown = false;
            if memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                areg = r; aown = own;
            } else {
                // Zero-extend 32->64 into a writable scratch register
                areg = vs_vval_to_writable(a, vs, offsets, addr, false);
                aown = true;
                if addr.kind == VK_REG { x64_mov_rr(a, false, areg, areg); }
            }
            var base_reg: u8 = R12;
            var bown = false;
            if memory == 0 {
                var span = off + w;
                if !vs.in_hr && addr.kind == VK_LOCAL && addr.local_idx < vs.bound_val.len
                    && vs.bound_val[addr.local_idx] < span {
                    span = vs_field_span(m, ip, ins_end, addr.local_idx, span);
                }
                vs_check_mem0_bounds(a, vs, offsets, memory64, 0, span, areg, addr, 0, traps.bounds);
            } else {
                vs_emit_extra_bounds(a, vs, offsets, memory64, off, w, areg, extra_off, 0, traps.bounds);
                base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                bown = true;
                x64_mov_rm(a, true, base_reg, R15, extra_off);
            }
            let fuse_sx = op == 0x28 && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0xAC;
            let dst = if bown && !(aown && vs.gp_cache[areg] < 0) { base_reg }
                else { vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown) };
            let d = off as! i32;
            if fuse_sx { x64_load_idx32_sx64_d(a, dst, base_reg, areg, d); }
            else if op == 0x28 || op == 0x2A || op == 0x35 { x64_load_idx32_d(a, dst, base_reg, areg, d); }
            else if op == 0x29 || op == 0x2B { x64_load_idx64_d(a, dst, base_reg, areg, d); }
            else if op == 0x2C { x64_load_idx8_sx_d(a, false, dst, base_reg, areg, d); }
            else if op == 0x2D || op == 0x31 { x64_load_idx8_zx_d(a, dst, base_reg, areg, d); }
            else if op == 0x2E { x64_load_idx16_sx_d(a, false, dst, base_reg, areg, d); }
            else if op == 0x2F || op == 0x33 { x64_load_idx16_zx_d(a, dst, base_reg, areg, d); }
            else if op == 0x30 { x64_load_idx8_sx_d(a, true, dst, base_reg, areg, d); }
            else if op == 0x32 { x64_load_idx16_sx_d(a, true, dst, base_reg, areg, d); }
            else { x64_load_idx32_sx64_d(a, dst, base_reg, areg, d); }
            if bown && base_reg != dst { vs_free_reg(vs, base_reg); }
            if aown && areg != dst { vs_free_reg(vs, areg); }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            if op == 0x2D && ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x41 && m.insns[ip + 1].a == 255
                && m.insns[ip + 2].opcode == 0x71 {
                return true, ip + 3;
            }
            return true, ip + (if fuse_sx { 2 } else { 1 });
        }
    }

    // Scalar memory stores (memory 0 or extra memory with extra_off != 0, !spectre)
    if op >= 0x36 && op <= 0x3E && (memory == 0 || extra_off != 0) && !spectre {
        var w: u64 = 4;
        if op == 0x37 || op == 0x39 { w = 8; }
        else if op == 0x3A || op == 0x3C { w = 1; }
        else if op == 0x3B || op == 0x3D { w = 2; }
        let off = ins.u64_val;
        if off <= 0x7FFFFFFF && off + w <= 0x7FFFFFFF {
            let val = vs_pop_raw(a, vs, offsets);
            let vm = if val.kind == VK_REG { vs_reg_bit(val.reg) } else { 0 };
            let addr = vs_pop_raw(a, vs, offsets, vm);
            if memory == 0 && addr.kind == VK_IMM {
                let base_a = if memory64 { addr.imm } else { addr.imm & 0xFFFFFFFF };
                let eff = base_a + off;
                if eff >= base_a && eff + w >= eff && eff + w <= vs.min_mem0_bytes && eff <= 0x7FFFFFFF {
                    let vreg, vown = vs_vval_to_readonly(a, vs, offsets, val, w == 8);
                    let d = eff as! i32;
                    if op == 0x36 || op == 0x38 || op == 0x3E { x64_mov_mr(a, false, R12, d, vreg); }
                    else if op == 0x37 || op == 0x39 { x64_mov_mr(a, true, R12, d, vreg); }
                    else if op == 0x3A || op == 0x3C { x64_store_disp8(a, R12, d, vreg); }
                    else { x64_store_disp16(a, R12, d, vreg); }
                    if vown { vs_free_reg(vs, vreg); }
                    return true, ip + 1;
                }
            }
            var areg: u8 = 0;
            var aown = false;
            if memory64 {
                let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true, vm);
                areg = r; aown = own;
            } else {
                areg = vs_vval_to_writable(a, vs, offsets, addr, false, vm);
                aown = true;
                if addr.kind == VK_REG { x64_mov_rr(a, false, areg, areg); }
            }
            let am = vs_reg_bit(areg);
            var base_reg: u8 = R12;
            var bown = false;
            if memory == 0 {
                vs_check_mem0_bounds(a, vs, offsets, memory64, off, w, areg, addr, vm, traps.bounds);
            } else {
                vs_emit_extra_bounds(a, vs, offsets, memory64, off, w, areg, extra_off, vm, traps.bounds);
                base_reg = vs_alloc_reg(a, vs, offsets, vm | am);
                bown = true;
                x64_mov_rm(a, true, base_reg, R15, extra_off);
            }
            let bm = if bown { vs_reg_bit(base_reg) } else { 0 };
            let vreg, vown = vs_vval_to_readonly(a, vs, offsets, val, w == 8, am | bm);
            let d = off as! i32;
            if op == 0x36 || op == 0x38 || op == 0x3E { x64_store_idx32_d(a, base_reg, areg, vreg, d); }
            else if op == 0x37 || op == 0x39 { x64_store_idx64_d(a, base_reg, areg, vreg, d); }
            else if op == 0x3A || op == 0x3C { x64_store_idx8_d(a, base_reg, areg, vreg, d); }
            else { x64_store_idx16_d(a, base_reg, areg, vreg, d); }
            if vown { vs_free_reg(vs, vreg); }
            if bown { vs_free_reg(vs, base_reg); }
            if aown { vs_free_reg(vs, areg); }
            return true, ip + 1;
        }
    }

    // Integer conversions & reinterpretations (wrap, extend, sign-ext, reinterpret)
    if op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xBC && op <= 0xC4) {
        if op >= 0xBC && op <= 0xBF {
            // Reinterpret is a no-op on 64-bit register/stack values; preserve i32/i64 imm width flag
            if vs.stack.len > 0 && vs.stack[vs.stack.len - 1].kind == VK_IMM {
                vs.stack[vs.stack.len - 1].is64 = (op == 0xBD || op == 0xBF);
            }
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
            if nop == 0x45 || (nop >= 0x46 && nop <= 0x4F) || (nop >= 0x6A && nop <= 0x76)
                || nop == 0x36 || nop == 0x3A || nop == 0x3B || nop == 0x04 || nop == 0x0D {
                vs.stack.push(v);
                return true, ip + 1;
            }
        }
        if op == 0xAC && ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x42
            && vs_fits_i32(m.insns[ip + 1].u64_val) {
            let cop = m.insns[ip + 2].opcode;
            if cop == 0x51 || cop == 0x52 || cop == 0x53 || cop == 0x55 || cop == 0x57 || cop == 0x59 {
                let rhs_c = VVal { kind: VK_IMM, is64: false, imm: ((m.insns[ip + 1].u64_val as! i32) as! u32) as u64, .. };
                return true, vs_finish_cmp(a, vs, m, ip + 2, ins_end, offsets, blocks, traps, memory64, spectre, func_lbls, cs, fast_lbls, false, cc_table[cop - 0x51], v, rhs_c);
            }
        }
        if op == 0xAD && ip + 2 < ins_end && m.insns[ip + 1].opcode == 0x42
            && m.insns[ip + 1].u64_val <= 0x7FFFFFFF {
            let cop = m.insns[ip + 2].opcode;
            if cop == 0x51 || cop == 0x52 || cop == 0x54 || cop == 0x56 || cop == 0x58 || cop == 0x5A {
                let rhs_c = VVal { kind: VK_IMM, is64: false, imm: m.insns[ip + 1].u64_val, .. };
                return true, vs_finish_cmp(a, vs, m, ip + 2, ins_end, offsets, blocks, traps, memory64, spectre, func_lbls, cs, fast_lbls, false, cc_table[cop - 0x51], v, rhs_c);
            }
        }
        if op == 0xA7 || op == 0xAD {
            let r = vs_vval_to_writable(a, vs, offsets, v, false);
            if v.kind == VK_REG { x64_mov_rr(a, false, r, r); }
            vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
            return true, ip + 1;
        }
        let sr, sown = vs_vval_to_readonly(a, vs, offsets, v, false);
        let r = vs_alloc_dst_or_reuse(a, vs, offsets, sr, sown);
        if op == 0xAC || op == 0xC4 { x64_movsx_r32(a, r, sr); }
        else if op == 0xC0 { x64_movsx_r8(a, false, r, sr); }
        else if op == 0xC1 { x64_movsx_r16(a, false, r, sr); }
        else if op == 0xC2 { x64_movsx_r8(a, true, r, sr); }
        else if op == 0xC3 { x64_movsx_r16(a, true, r, sr); }
        if sown && sr != r { vs_free_reg(vs, sr); }
        vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
        return true, ip + 1;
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
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, ip + 1;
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
        if ((sub >= 1 && sub <= 10) || sub == 92 || sub == 93) && (memory == 0 || extra_off != 0) && !spectre {
            let off = ins.u64_val;
            let size: u64 = if sub <= 6 || sub == 93 { 8 } else if sub == 92 { 4 } else { (1 as u64) << (sub - 7) };
            if off <= 0x7FFFFFFF && off + size <= 0x7FFFFFFF {
                let addr = vs_pop_raw(a, vs, offsets);
                var areg: u8 = 0;
                var aown = false;
                if memory64 {
                    let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                    areg = r; aown = own;
                } else {
                    areg = vs_vval_to_writable(a, vs, offsets, addr, false);
                    aown = true;
                    if addr.kind == VK_REG { x64_mov_rr(a, false, areg, areg); }
                }
                var base_reg: u8 = R12;
                var bown = false;
                if memory == 0 {
                    vs_check_mem0_bounds(a, vs, offsets, memory64, off, size, areg, addr, 0, traps.bounds);
                } else {
                    vs_emit_extra_bounds(a, vs, offsets, memory64, off, size, areg, extra_off, 0, traps.bounds);
                    base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                    bown = true;
                    x64_mov_rm(a, true, base_reg, R15, extra_off);
                }
                let tmp = if bown && !(aown && vs.gp_cache[areg] < 0) { base_reg }
                    else { vs_alloc_dst_or_reuse(a, vs, offsets, areg, aown) };
                if size == 1 { x64_load_idx8_zx_d(a, tmp, base_reg, areg, off as! i32); }
                else if size == 2 { x64_load_idx16_zx_d(a, tmp, base_reg, areg, off as! i32); }
                else if size == 4 { x64_load_idx32_d(a, tmp, base_reg, areg, off as! i32); }
                else { x64_load_idx64_d(a, tmp, base_reg, areg, off as! i32); }
                if bown && base_reg != tmp { vs_free_reg(vs, base_reg); }
                if aown && areg != tmp { vs_free_reg(vs, areg); }
                let dst_x = vs_alloc_xmm(a, vs, offsets);
                if size == 8 { x64_movq_xmm_gpr(a, dst_x, tmp); }
                else { x64_movd_xmm_gpr(a, dst_x, tmp); }
                vs_free_reg(vs, tmp);
                if sub <= 6 {
                    let ext_ops: u8[6] = [0x20, 0x30, 0x23, 0x33, 0x25, 0x35];
                    x64_sse38_op(a, ext_ops[sub - 1], dst_x, dst_x);
                } else if sub <= 10 {
                    if size == 1 { x64_sse_op(a, 0x66, 0x60, dst_x, dst_x); }
                    if size <= 2 { x64_sse_op(a, 0x66, 0x61, dst_x, dst_x); }
                    if size <= 4 { x64_pshufd(a, dst_x, dst_x, 0); }
                    else { x64_sse_op(a, 0x66, 0x6C, dst_x, dst_x); }
                }
                vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
                return true, ip + 1;
            }
        }

        // v128.load (memory 0 or extra_off != 0, !spectre)
        if sub == 0 && (memory == 0 || extra_off != 0) && !spectre {
            let off = ins.u64_val;
            if off <= 0x7FFFFFFF && off + 16 <= 0x7FFFFFFF {
                let addr = vs_pop_raw(a, vs, offsets);
                var areg: u8 = 0;
                var aown = false;
                if memory64 {
                    let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                    areg = r; aown = own;
                } else {
                    areg = vs_vval_to_writable(a, vs, offsets, addr, false);
                    aown = true;
                    if addr.kind == VK_REG { x64_mov_rr(a, false, areg, areg); }
                }
                var base_reg: u8 = R12;
                var bown = false;
                if memory == 0 {
                    vs_check_mem0_bounds(a, vs, offsets, memory64, off, 16, areg, addr, 0, traps.bounds);
                } else {
                    vs_emit_extra_bounds(a, vs, offsets, memory64, off, 16, areg, extra_off, 0, traps.bounds);
                    base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                    bown = true;
                    x64_mov_rm(a, true, base_reg, R15, extra_off);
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
        if sub == 11 && (memory == 0 || extra_off != 0) && !spectre {
            let off = ins.u64_val;
            if off <= 0x7FFFFFFF && off + 16 <= 0x7FFFFFFF {
                let val = vs_pop_vec_raw(a, vs, offsets);
                let addr = vs_pop_raw(a, vs, offsets);
                var areg: u8 = 0;
                var aown = false;
                if memory64 {
                    let r, own = vs_vval_to_readonly(a, vs, offsets, addr, true);
                    areg = r; aown = own;
                } else {
                    areg = vs_vval_to_writable(a, vs, offsets, addr, false);
                    aown = true;
                    if addr.kind == VK_REG { x64_mov_rr(a, false, areg, areg); }
                }
                var base_reg: u8 = R12;
                var bown = false;
                if memory == 0 {
                    vs_check_mem0_bounds(a, vs, offsets, memory64, off, 16, areg, addr, 0, traps.bounds);
                } else {
                    vs_emit_extra_bounds(a, vs, offsets, memory64, off, 16, areg, extra_off, 0, traps.bounds);
                    base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                    bown = true;
                    x64_mov_rm(a, true, base_reg, R15, extra_off);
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
        if sub == 21 || sub == 22 || sub == 24 || sub == 25 || sub == 27 || sub == 29 || sub == 31 || sub == 33 {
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
                    let target = blocks[blocks.len - 1 - (next.a as i64)];
                    vs_flush(a, vs, offsets);
                    x64_sse38_op(a, 0x17, sx, sx); // ptest sx, sx
                    if sown { vs_free_xmm(vs, sx); }
                    x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    return true, ip + 2;
                }
                if next.opcode == 0x04 && !vs.save_heights {
                    let el = x64_new_label(a);
                    let els = x64_new_label(a);
                    vs_flush(a, vs, offsets);
                    x64_sse38_op(a, 0x17, sx, sx); // ptest sx, sx
                    if sown { vs_free_xmm(vs, sx); }
                    x64_jcc(a, CC_E, els);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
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
                    let target = blocks[blocks.len - 1 - (next.a as i64)];
                    vs_flush(a, vs, offsets);
                    x64_test_rr(a, false, dst, dst);
                    vs_free_reg(vs, dst);
                    x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    return true, ip + 2;
                }
                if next.opcode == 0x04 && !vs.save_heights {
                    let el = x64_new_label(a);
                    let els = x64_new_label(a);
                    vs_flush(a, vs, offsets);
                    x64_test_rr(a, false, dst, dst);
                    vs_free_reg(vs, dst);
                    x64_jcc(a, CC_E, els);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
                    return true, ip + 2;
                }
            }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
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
                var dst: u8 = 0;
                if fop >= 10 {
                    // SSE minps/maxps keep the second operand on equal/unordered; pass (rhs, lhs).
                    dst = vs_vec_to_writable(a, vs, offsets, rhs, lm);
                    let lx, lown = vs_vec_to_readonly(a, vs, offsets, lhs, vs_reg_bit(dst));
                    x64_sse_op(a, prefix, if fop == 10 { 0x5D } else { 0x5F }, dst, lx);
                    if lown { vs_free_xmm(vs, lx); }
                } else {
                    let codes: u8[4] = [0x58, 0x5C, 0x59, 0x5E];
                    let comm = fop == 4 || fop == 6;
                    if comm && rhs.kind == VK_XMM && lhs.kind != VK_XMM {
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
            // Direct pinned destination fusion: local.get A; rhs; op; local.set B (B pinned, B != rhs)
            if lhs.kind == VK_VLOCAL && ip + 1 < ins_end && m.insns[ip + 1].opcode == 0x21 {
                let dst_lid = m.insns[ip + 1].a;
                if vs_is_v128_local(offsets, dst_lid) && vs.vlocal_reg[dst_lid] >= 0
                    && !(rhs.kind == VK_VLOCAL && rhs.local_idx == dst_lid)
                    && !vs_vlocal_below(vs, dst_lid, vs.stack.len) {
                    let dx = vs.vlocal_reg[dst_lid] as! u8;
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
