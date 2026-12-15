namespace waot;

import std;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;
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

// Guard info for a defined function that returns param 0 unchanged when global[g] == 0.
struct GuardFuncInfo {
    global_idx: i32 = -1,
    is64: bool = true,
}

// Out-of-line slow-path stub emitted at the end of .text when global[g] != 0.
// arg1 is resolved at recording time so stubs can be emitted after all bodies.
struct ColdGuardStub {
    cold_lbl: i64 = 0,
    resume_lbl: i64 = 0,
    func_lbl: i64 = 0,
    dst: u8 = 0,
    arg1_mode: u8 = 0, // 0=reg, 1=imm, 2=[rbp+disp]
    arg1_reg: u8 = 0,
    arg1_disp: i32 = 0,
    arg1_imm: u64 = 0,
    live_below: u32 = 0,
}

root struct X64VState {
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
    // Per-local mapping for v128 locals: -1 = stack slot, >=0 = XMM reg number (4..15)
    vlocal_reg: i8[>..] = [],
    // List of pinned local indices (all callee-saved across defined Wasm calls!)
    pinned_locals: u32[>..] = [],
    pinned_vlocals: u32[>..] = [],
    // Exact list of GP regs saved/restored in prologue/epilogue/tail-calls
    saved_regs: u8[>..] = [],
    save_base_disp: i32 = 0,
    has_clobbers: bool = false,
    callee_saved_calls: bool = true,
    min_mem0_bytes: u64 = 0,
}

// Scan defined functions once per module for 2-param -> 1-result functions whose entry
// exits directly to `local.get 0; end` when `global.get G == 0` with zero side effects.
fn vs_detect_guard_funcs(m: const wdec::Module&, vector_globals: const u32[:], out: GuardFuncInfo[>..]&) {
    out.clear();
    let total = wdec::mod_total_funcs(m);
    out.resize(total, GuardFuncInfo {});
    for bi in 0..m.bodies.len {
        let fidx = (m.imported_funcs as i64) + bi;
        let ty = m.subtypes[m.functions[bi]];
        if ty.len1 != 2 || ty.len2 != 1 { continue; }
        if m.val_types[ty.start1].kind == wtype::ValKind.V128
            || m.val_types[ty.start1 + 1].kind == wtype::ValKind.V128
            || m.val_types[ty.start2].kind == wtype::ValKind.V128 { continue; }
        let body = m.bodies[bi];
        if body.insns_len < 12 { continue; }
        let s = body.insns_start;
        let e = s + body.insns_len;
        // Pattern: block(void); loop(void); global.get G; local.set L; loop(void);
        //          local.get L; i64.eqz|i32.eqz; br_if 2; ...; end(outer); local.get 0; end(fn)
        let i0 = m.insns[s];
        let i1 = m.insns[s + 1];
        let i2 = m.insns[s + 2];
        let i3 = m.insns[s + 3];
        let i4 = m.insns[s + 4];
        let i5 = m.insns[s + 5];
        let i6 = m.insns[s + 6];
        let i7 = m.insns[s + 7];
        if i0.opcode != 0x02 || (i0.u64_val as! i64) != -64 { continue; }
        if i1.opcode != 0x03 || (i1.u64_val as! i64) != -64 { continue; }
        if i2.opcode != 0x23 { continue; }
        let gidx = i2.a;
        if gidx < vector_globals.len && vector_globals[gidx] != 0 { continue; }
        // Assigning the global to param 0 destroys the proposed identity.
        if i3.opcode != 0x21 || i3.a == 0 || i4.opcode != 0x03 || (i4.u64_val as! i64) != -64 { continue; }
        if i5.opcode != 0x20 || i5.a != i3.a { continue; }
        if i6.opcode != 0x50 && i6.opcode != 0x45 { continue; }
        if i7.opcode != 0x0D || i7.a != 2 { continue; }
        // Verify trailing `end; local.get 0; end` and that `s` closes exactly at `e - 3`.
        if m.insns[e - 1].opcode != 0x0B || m.insns[e - 2].opcode != 0x20
            || m.insns[e - 2].a != 0 || m.insns[e - 3].opcode != 0x0B { continue; }
        var depth: i64 = 0;
        var close_pos: i64 = -1;
        for ip in s..e - 1 {
            let op = m.insns[ip].opcode;
            if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F { depth += 1; }
            else if op == 0x0B {
                depth -= 1;
                if depth == 0 { close_pos = ip; break; }
            }
        }
        if close_pos != e - 3 { continue; }
        out[fidx] = GuardFuncInfo { global_idx: gidx as! i32, is64: i6.opcode == 0x50 };
    }
}

fn vs_emit_cold_stubs(a: X64Asm&, stubs: const ColdGuardStub[:]) {
    for stub in stubs {
        x64_bind(a, stub.cold_lbl);
        // Save any live scratch regs that were below arg0 at the call site
        for r in VS_SCRATCH_REGS {
            if (stub.live_below & vs_reg_bit(r)) != 0 { x64_push(a, r); }
        }
        x64_push(a, stub.dst);
        if stub.arg1_mode == 0 {
            x64_push(a, stub.arg1_reg);
        } else if stub.arg1_mode == 1 {
            if vs_fits_i32(stub.arg1_imm) {
                x64_push_imm32(a, stub.arg1_imm as! i32);
            } else {
                x64_mov_ri64(a, RAX, stub.arg1_imm);
                x64_push(a, RAX);
            }
        } else {
            x64_mov_rm(a, true, RAX, RBP, stub.arg1_disp);
            x64_push(a, RAX);
        }
        x64_call(a, stub.func_lbl);
        x64_pop(a, stub.dst);
        // Restore live scratch regs in reverse order
        var idx: i64 = 4;
        while idx >= 0 {
            let r = VS_SCRATCH_REGS[idx];
            if (stub.live_below & vs_reg_bit(r)) != 0 { x64_pop(a, r); }
            idx -= 1;
        }
        x64_jmp(a, stub.resume_lbl);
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
    return op == 0x10 || op == 0x11 || op == 0x14;
}

fn vs_local_disp(offsets: const i32[:], idx: u32) -> i32 {
    return 0 - offsets[(idx as i64) + 1];
}

// A tail jump to a host wrapper skips the caller's epilogue on return.
// Its volatile registers can therefore change across any chain of direct
// calls ending there. Use caller saves throughout such modules.
fn vs_has_host_tail(m: const wdec::Module&) -> bool {
    if m.imported_funcs == 0 { return false; }
    for ins in m.insns {
        if (ins.opcode == 0x12 && ins.a < m.imported_funcs)
            || ins.opcode == 0x13 || ins.opcode == 0x15 { return true; }
    }
    return false;
}

// Use the same rule for prologue saves and per-instruction reloads.
// Otherwise a reload can read a parameter slot that was never initialized.
fn vs_clobbers(ins: const wdec::Instruction&, imports: u32, callee_saved: bool) -> bool {
    let op = ins.opcode;
    if op == 0x10 { return !callee_saved || ins.a < imports; }
    if op == 0xFC0B { return false; }
    if op == 0xFC0A && ins.a == ins.b { return false; }
    return op == 0x11 || op == 0x14 || op == 0x40 || op == 0x25 || op == 0x26
        || (op >= 0xFC08 && op <= 0xFC16) || (op >= 0xFE00 && op <= 0xFE4E)
        || (op >= 0x8D && op <= 0x90) || (op >= 0x9B && op <= 0x9E);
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
) {
    vs.active = true;
    vs.save_heights = m.bodies[body_idx].needs_stack_restore;
    vs.min_mem0_bytes = min_mem0;
    vs.callee_saved_calls = callee_saved_calls;
    vs.local_reg.resize(total_locs, -1);
    vs.local_ro.resize(total_locs, true);
    vs.local_forward.resize(total_locs, false);
    vs.local_two_use.resize(total_locs, false);
    vs.vlocal_reg.resize(total_locs, -1);

    let body = m.bodies[body_idx];
    let body_end = body.insns_start + body.insns_len;
    var weights: i64[>..] = [];
    weights.resize(total_locs, 0);
    var def_count: i64[>..] = [];
    var use_count: i64[>..] = [];
    var def_ip: i64[>..] = [];
    var use_ip: i64[>..] = [];
    def_count.resize(total_locs, 0);
    use_count.resize(total_locs, 0);
    def_ip.resize(total_locs, -1);
    use_ip.resize(total_locs, -1);
    var loop_depth: i64 = 0;
    var if_in_loop: i64 = 0;
    var block_kind: u8[>..] = []; // 0 = block/try/if-outside-loop, 1 = loop, 2 = if-inside-loop
    var clobber_count: i64 = 0;

    for ip in body.insns_start..body_end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x02 || op == 0x1F {
            block_kind.push(0);
        } else if op == 0x04 {
            if loop_depth > 0 {
                block_kind.push(2);
                if_in_loop += 1;
            } else {
                block_kind.push(0);
            }
        } else if op == 0x03 {
            block_kind.push(1);
            loop_depth += 1;
        } else if op == 0x0B {
            if block_kind.len > 0 {
                let k = block_kind.pop();
                if k == 1 { loop_depth -= 1; }
                else if k == 2 { if_in_loop -= 1; }
            }
        } else if op >= 0x20 && op <= 0x22 {
            let idx = ins.a as i64;
            if idx < total_locs {
                let eff = if if_in_loop > 0 {
                    if loop_depth > if_in_loop { loop_depth - if_in_loop } else { 1 }
                } else { loop_depth };
                let sh: u32 = if eff > 4 { 12 } else { (eff * 3) as u32 };
                weights[idx] += (1 as i64) << sh;
                if op == 0x20 {
                    use_count[idx] += 1;
                    use_ip[idx] = ip;
                } else {
                    def_count[idx] += 1;
                    def_ip[idx] = ip;
                    vs.local_ro[idx] = false;
                }
            }
        } else if vs_clobbers(ins, m.imported_funcs, callee_saved_calls) {
            clobber_count += 1;
        }
    }
    vs.has_clobbers = clobber_count > 0;

    // Identify single-use temporaries that can be forwarded directly on the virtual stack.
    for i in nparams..total_locs {
        vs.local_ro[i] = false;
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

    // Boost locals accessed on the hot top-level path of host-range SIMD scan loops so rare
    // nested hit-verification loops cannot evict scan cursors, cutoffs, or vector splats.
    if roles.len > 1 {
        var ip = body.insns_start;
        while ip < body_end {
            if m.insns[ip].opcode == 0x03 {
                var hr = HrPlan {};
                if hr_plan_loop(m, body_idx, ip, roles, hr) {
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

    // Pick up to 5 hottest scalar locals into [RBX, R8, R9, R10, RSI].
    // Direct Wasm calls do not clobber any of them, so spill overhead only applies to clobber_count!
    let other_min: i64 = if clobber_count <= 2 { 3 } else {
        let s = clobber_count * 3;
        if s > 3 { s } else { 3 }
    };
    for slot in 0..5 {
        var best: i64 = -1;
        var best_w: i64 = if slot == 0 { 2 } else { other_min };
        for i in 0..total_locs {
            if vs.local_reg[i] >= 0 || vs.local_forward[i] || !vs_is_scalar_local(offsets, i as u32) { continue; }
            if weights[i] >= best_w {
                best_w = weights[i];
                best = i;
            }
        }
        if best < 0 { break; }
        let reg = VS_PIN_REGS[slot];
        vs.local_reg[best] = reg as! i8;
        vs.pinned_mask |= vs_reg_bit(reg);
        vs.pinned_locals.push(best as u32);
    }

    // Pick up to 12 hottest v128 locals into XMM4..XMM15.
    for slot in 0..12 {
        var best: i64 = -1;
        var best_w: i64 = 2;
        for i in 0..total_locs {
            if vs.vlocal_reg[i] >= 0 || vs.local_forward[i] || !vs_is_v128_local(offsets, i as u32) { continue; }
            if weights[i] >= best_w {
                best_w = weights[i];
                best = i;
            }
        }
        if best < 0 { break; }
        let xreg = VS_XMM_PIN[slot];
        vs.vlocal_reg[best] = xreg as! i8;
        vs.xmm_pinned_mask |= vs_reg_bit(xreg);
        vs.pinned_vlocals.push(best as u32);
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
            x64_stack_slot(a, RBP, vs_local_disp(offsets, v.local_idx), true);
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
            let disp = vs_local_disp(offsets, v.local_idx);
            x64_stack_slot(a, RBP, disp + 8, true);
            x64_stack_slot(a, RBP, disp, true);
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

// Flush entire virtual stack onto [RSP].
fn vs_flush(a: X64Asm&, vs: X64VState&, offsets: const i32[:]) {
    if vs.stack.len == 0 { return; }
    vs_spill_prefix(a, vs, offsets, vs.stack.len);
}

// Allocate a free scratch register (avoiding avoid_mask), spilling bottom of vstack if needed.
fn vs_alloc_reg(a: X64Asm&, vs: X64VState&, offsets: const i32[:], avoid_mask: u32 = 0) -> u8 {
    let f = vs_find_free_reg(vs, avoid_mask);
    if f >= 0 {
        let r = f as! u8;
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
    vs.live_mask |= vs_reg_bit(r);
    return r;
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
                x64_mov_rr(a, true, nr, r);
                vs.stack[i].reg = nr;
                vs.live_mask = (vs.live_mask & ~bit) | vs_reg_bit(nr);
            } else {
                vs_spill_prefix(a, vs, offsets, i + 1);
            }
            return;
        }
    }
}

// Materialize any VK_LOCAL(idx) currently on vstack before local `idx` is overwritten.
fn vs_detach_local(a: X64Asm&, vs: X64VState&, offsets: const i32[:], idx: u32, limit: i64 = -1) {
    let n = if limit < 0 || limit > vs.stack.len { vs.stack.len } else { limit };
    var i: i64 = 0;
    while i < n && i < vs.stack.len {
        if vs.stack[i].kind == VK_LOCAL && vs.stack[i].local_idx == idx {
            let r = vs_alloc_reg(a, vs, offsets);
            // Re-scan in case vs_alloc_reg spilled prefix and shifted indices
            var found: i64 = -1;
            let lim = if limit < 0 || limit > vs.stack.len { vs.stack.len } else { limit };
            for j in 0..lim {
                if vs.stack[j].kind == VK_LOCAL && vs.stack[j].local_idx == idx { found = j; break; }
            }
            if found < 0 { vs_free_reg(vs, r); return; }
            let lr = vs.local_reg[idx];
            if lr >= 0 { x64_mov_rr(a, true, r, lr as! u8); }
            else { x64_mov_rm(a, true, r, RBP, vs_local_disp(offsets, idx)); }
            vs.stack[found] = VVal { kind: VK_REG, reg: r, .. };
            i = found + 1;
        } else {
            i += 1;
        }
    }
}

fn vs_local_below(vs: const X64VState&, idx: u32, below: i64) -> bool {
    for i in 0..below {
        if vs.stack[i].kind == VK_LOCAL && vs.stack[i].local_idx == idx { return true; }
    }
    return false;
}

// Spill caller-saved pinned locals (all pinned locals except RBX) before a call or clobbering helper.
fn vs_spill_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], include_rbx: bool = false) {
    for idx in vs.pinned_locals {
        let r = vs.local_reg[idx] as! u8;
        if r == RBX && !include_rbx { continue; }
        if !include_rbx && vs.local_ro[idx] { continue; }
        x64_mov_mr(a, true, RBP, vs_local_disp(offsets, idx), r);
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
    var i: i64 = 0;
    while i < vs.stack.len {
        if vs.stack[i].kind == VK_VLOCAL && vs.stack[i].local_idx == idx {
            let x = vs_alloc_xmm(a, vs, offsets);
            var found: i64 = -1;
            for j in 0..vs.stack.len {
                if vs.stack[j].kind == VK_VLOCAL && vs.stack[j].local_idx == idx { found = j; break; }
            }
            if found < 0 { vs_free_xmm(vs, x); return; }
            let xr = vs.vlocal_reg[idx];
            if xr >= 0 { x64_sse_op(a, 0x66, 0x6F, x, xr as! u8); }
            else { x64_movdqu_rm(a, x, RBP, vs_local_disp(offsets, idx)); }
            vs.stack[found] = VVal { kind: VK_XMM, reg: x, .. };
            i = found + 1;
        } else {
            i += 1;
        }
    }
}

fn vs_vlocal_below(vs: const X64VState&, idx: u32, below: i64) -> bool {
    for i in 0..below {
        if vs.stack[i].kind == VK_VLOCAL && vs.stack[i].local_idx == idx { return true; }
    }
    return false;
}

fn vs_spill_xmm_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:]) {
    for idx in vs.pinned_vlocals {
        let xr = vs.vlocal_reg[idx] as! u8;
        x64_movdqu_mr(a, RBP, vs_local_disp(offsets, idx), xr);
    }
}

fn vs_reload_xmm_caller(a: X64Asm&, vs: const X64VState&, offsets: const i32[:]) {
    for idx in vs.pinned_vlocals {
        let xr = vs.vlocal_reg[idx] as! u8;
        x64_movdqu_rm(a, xr, RBP, vs_local_disp(offsets, idx));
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
    else { x64_movdqu_rm(a, x, RBP, vs_local_disp(offsets, v.local_idx)); }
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
    let x = vs_alloc_xmm(a, vs, offsets, avoid_mask);
    if xr >= 0 { x64_sse_op(a, 0x66, 0x6F, x, xr as! u8); }
    else { x64_movdqu_rm(a, x, RBP, vs_local_disp(offsets, v.local_idx)); }
    return x, true;
}

fn vs_emit_sse_bin_vval(a: X64Asm&, vs: X64VState&, offsets: const i32[:], sse_op: u8, dst: u8, rhs: VVal) {
    let rx, own = vs_vec_to_readonly(a, vs, offsets, rhs, vs_reg_bit(dst));
    x64_sse_op(a, 0x66, sse_op, dst, rx);
    if own { vs_free_xmm(vs, rx); }
}

fn vs_add_v128_rodata(a: X64Asm&, lo: u64, hi: u64) -> i64 {
    let off = a.rodata.len;
    binary::write_u64le(a.rodata, lo);
    binary::write_u64le(a.rodata, hi);
    return off;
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
    for idx in vs.pinned_locals {
        let r = vs.local_reg[idx] as! u8;
        if r == RBX && !include_rbx { continue; }
        x64_mov_rm(a, true, r, RBP, vs_local_disp(offsets, idx));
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
            return v.reg;
        }
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_mov_rr(a, w64, r, v.reg);
        vs_free_reg(vs, v.reg);
        return r;
    }
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
    if v.kind == VK_IMM {
        x64_mov_ri_opt(a, w64, r, v.imm);
    } else {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else { x64_mov_rm(a, w64, r, RBP, vs_local_disp(offsets, v.local_idx)); }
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
        if (avoid_mask & vs_reg_bit(v.reg)) == 0 { return v.reg; }
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask | vs_reg_bit(v.reg));
        x64_mov_rr(a, w64, r, v.reg);
        vs_free_reg(vs, v.reg);
        return r;
    }
    let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
    if v.kind == VK_IMM {
        x64_mov_ri_opt(a, w64, r, v.imm);
    } else {
        let lr = vs.local_reg[v.local_idx];
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else { x64_mov_rm(a, w64, r, RBP, vs_local_disp(offsets, v.local_idx)); }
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
        let r = vs_alloc_reg(a, vs, offsets, avoid_mask);
        if lr >= 0 { x64_mov_rr(a, w64, r, lr as! u8); }
        else { x64_mov_rm(a, w64, r, RBP, vs_local_disp(offsets, v.local_idx)); }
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
        if lr >= 0 {
            let r = lr as! u8;
            if k == 0 { x64_add_rr(a, w64, dst, r); }
            else if k == 1 { x64_sub_rr(a, w64, dst, r); }
            else if k == 7 { x64_and_rr(a, w64, dst, r); }
            else if k == 8 { x64_or_rr(a, w64, dst, r); }
            else { x64_xor_rr(a, w64, dst, r); }
        } else {
            let disp = vs_local_disp(offsets, rhs.local_idx);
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
    if rhs.kind == VK_IMM && (!w64 || vs_fits_i32(rhs.imm)) {
        x64_cmp_ri(a, w64, lr, rhs.imm as! i32);
    } else if rhs.kind == VK_LOCAL && vs.local_reg[rhs.local_idx] < 0 {
        x64_alu_rm(a, w64, 0x3B, lr, RBP, vs_local_disp(offsets, rhs.local_idx));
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

fn vs_power_of_two(v: u64) -> i32 {
    if v == 0 || (v & (v - 1)) != 0 { return -1; }
    var n: i32 = 0;
    var x = v;
    while x > 1 { x >>= 1; n += 1; }
    return n;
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
    cold_stubs: ColdGuardStub[>..]&? = null,
) -> bool, i64 {
    let ins = m.insns[ip];
    let op = ins.opcode;

    // Early-exit global-zero identity guard call: 2-instruction fast path + out-of-line cold stub!
    let cs = cold_stubs;
    if cs && op == 0x10 && vs.callee_saved_calls && vs.pinned_vlocals.len == 0 && (ins.a as i64) < guard_funcs.len && guard_funcs[ins.a].global_idx >= 0 {
        let gi = guard_funcs[ins.a];
        let arg1 = vs_pop_raw(a, vs, offsets);
        let m1 = if arg1.kind == VK_REG { vs_reg_bit(arg1.reg) } else { 0 };
        let arg0 = vs_pop_raw(a, vs, offsets, m1);
        let dst = vs_vval_to_writable(a, vs, offsets, arg0, true, m1);
        let live_below = vs.live_mask & ~vs_reg_bit(dst) & ~m1;
        let cold_lbl = x64_new_label(a);
        let resume_lbl = x64_new_label(a);
        x64_cmp_mi8(a, gi.is64, R14, gi.global_idx * 8, 0);
        x64_jcc(a, CC_NE, cold_lbl);
        x64_bind(a, resume_lbl);
        if arg1.kind == VK_REG { vs_free_reg(vs, arg1.reg); }
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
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
            else { a1_mode = 2; a1_disp = vs_local_disp(offsets, arg1.local_idx); }
        }
        cs.push(ColdGuardStub {
            cold_lbl: cold_lbl,
            resume_lbl: resume_lbl,
            func_lbl: func_lbls[ins.a],
            dst: dst,
            arg1_mode: a1_mode,
            arg1_reg: a1_reg,
            arg1_disp: a1_disp,
            arg1_imm: a1_imm,
            live_below: live_below,
        });
        return true, ip + 1;
    }

    // nop
    if op == 0x01 { return true, ip + 1; }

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

    // Fused v128 local.get + i64x2.extract_lane 0/1 (when unpinned on stack)
    if op == 0x20 && vs_is_v128_local(offsets, ins.a) && vs.vlocal_reg[ins.a] < 0 && ip + 1 < ins_end
        && m.insns[ip + 1].opcode == 0xFD1D {
        let lane = m.insns[ip + 1].a as i32;
        let disp = (0 - offsets[(ins.a as i64) + 1]) + lane * 8;
        let dst = vs_alloc_reg(a, vs, offsets);
        x64_mov_rm(a, true, dst, RBP, disp);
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
            vs_emit_fast_bounds(a, vs, offsets, memory64, off, 16, areg, 0, traps.bounds);
            let dst = if aown { areg } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg)) };
            x64_load_idx64_d(a, dst, R12, areg, (off + lane) as! i32);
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
                else { x64_movdqu_rm(a, dx, RBP, vs_local_disp(offsets, v.local_idx)); }
            }
            if op == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. }); }
        } else {
            let disp = vs_local_disp(offsets, idx);
            if v.kind == VK_VLOCAL && v.local_idx == idx {
                if op == 0x22 { vs.stack.push(VVal { kind: VK_VLOCAL, local_idx: idx, .. }); }
            } else {
                let sx, s_own = vs_vec_to_readonly(a, vs, offsets, v);
                x64_movdqu_mr(a, RBP, disp, sx);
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
        if op == 0x20 {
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
            // Pop top value first, detach any OLDER alias of idx, then write idx
            let v = vs_pop_raw(a, vs, offsets);
            if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
            let lr = vs.local_reg[idx];
            if lr >= 0 {
                let dr = lr as! u8;
                if v.kind == VK_LOCAL && v.local_idx == idx {
                    // self-assign no-op
                } else if v.kind == VK_IMM {
                    x64_mov_ri_opt(a, v.is64, dr, v.imm);
                } else if v.kind == VK_REG {
                    if v.reg != dr { x64_mov_rr(a, true, dr, v.reg); }
                    vs_free_reg(vs, v.reg);
                } else {
                    let sr = vs.local_reg[v.local_idx];
                    if sr >= 0 { x64_mov_rr(a, true, dr, sr as! u8); }
                    else { x64_mov_rm(a, true, dr, RBP, vs_local_disp(offsets, v.local_idx)); }
                }
            } else {
                let disp = vs_local_disp(offsets, idx);
                if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                    x64_mov_mi32(a, true, RBP, disp, v.imm as! i32);
                } else if v.kind == VK_LOCAL && v.local_idx == idx {
                    // self-assign no-op
                } else {
                    let sr, s_own = vs_vval_to_readonly(a, vs, offsets, v, true);
                    x64_mov_mr(a, true, RBP, disp, sr);
                    if s_own { vs_free_reg(vs, sr); }
                }
            }
            return true, ip + 1;
        }
        // local.tee
        let v = vs_pop_raw(a, vs, offsets);
        if vs.stack.len > 0 { vs_detach_local(a, vs, offsets, idx); }
        let lr = vs.local_reg[idx];
        if lr >= 0 {
            let dr = lr as! u8;
            if v.kind == VK_LOCAL && v.local_idx == idx {
            } else if v.kind == VK_IMM {
                x64_mov_ri_opt(a, v.is64, dr, v.imm);
            } else if v.kind == VK_REG {
                if v.reg != dr { x64_mov_rr(a, true, dr, v.reg); }
                vs_free_reg(vs, v.reg);
            } else {
                let sr = vs.local_reg[v.local_idx];
                if sr >= 0 { x64_mov_rr(a, true, dr, sr as! u8); }
                else { x64_mov_rm(a, true, dr, RBP, vs_local_disp(offsets, v.local_idx)); }
            }
            vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
        } else {
            let disp = vs_local_disp(offsets, idx);
            if v.kind == VK_IMM && ((v.is64 && vs_fits_i32(v.imm)) || (!v.is64 && (v.imm & 0xFFFFFFFF) <= 0x7FFFFFFF)) {
                x64_mov_mi32(a, true, RBP, disp, v.imm as! i32);
                vs.stack.push(v);
            } else {
                let sr, s_own = vs_vval_to_readonly(a, vs, offsets, v, true);
                x64_mov_mr(a, true, RBP, disp, sr);
                if s_own {
                    vs.stack.push(VVal { kind: VK_REG, reg: sr, .. });
                } else {
                    vs.stack.push(VVal { kind: VK_LOCAL, local_idx: idx, .. });
                }
            }
        }
        return true, ip + 1;
    }

    // scalar global.get / global.set (non-vector, non-store)
    if (op == 0x23 || op == 0x24) && !(ins.a < vector_globals.len && vector_globals[ins.a] != 0) {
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

    // memory.size (memory 0)
    if op == 0x3F && memory == 0 {
        let r = vs_alloc_reg(a, vs, offsets);
        x64_mov_rm(a, true, r, R15, 0);
        vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
        return true, ip + 1;
    }

    // When branches discard operands the main emitter records the base
    // height of each if, including those following a comparison.
    if op == 0x04 && !vs.save_heights {
        let el = x64_new_label(a);
        let els = x64_new_label(a);
        let cond = vs_pop_raw(a, vs, offsets);
        let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
        vs_flush(a, vs, offsets);
        x64_test_rr(a, false, cr, cr);
        if cown { vs_free_reg(vs, cr); }
        x64_jcc(a, CC_E, els);
        blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
        return true, ip + 1;
    }

    // standalone br_if (0x0D)
    if op == 0x0D {
        let target = blocks[blocks.len - 1 - (ins.a as i64)];
        let cond = vs_pop_raw(a, vs, offsets);
        let cr, cown = vs_vval_to_readonly(a, vs, offsets, cond, false);
        vs_flush(a, vs, offsets);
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
            vs_flush(a, vs, offsets);
            vs_free_reg(vs, RAX);
        } else {
            let r, own = vs_vval_to_readonly(a, vs, offsets, idx, false);
            vs_flush(a, vs, offsets);
            if r != RAX { x64_mov_rr(a, false, RAX, r); }
            if own { vs_free_reg(vs, r); }
        }
        if n >= 6 {
            var targets: i64[>..] = [];
            for k in 0..n {
                let lbl_d = m.u32_pool[ins.pool_start + k];
                let target = blocks[blocks.len - 1 - (lbl_d as i64)];
                targets.push(if target.is_loop { target.start_lbl } else { target.end_lbl });
            }
            x64_emit_br_table_pic(a, targets, def_lbl, spectre);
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

    // i32.eqz / i64.eqz (0x45 / 0x50) + fused eqz + if / br_if
    if op == 0x45 || op == 0x50 {
        let w64 = op == 0x50;
        let lhs = vs_pop_raw(a, vs, offsets);
        if ip + 1 < ins_end {
            let next = m.insns[ip + 1];
            if next.opcode == 0x0D {
                let target = blocks[blocks.len - 1 - (next.a as i64)];
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                x64_jcc(a, CC_E, if target.is_loop { target.start_lbl } else { target.end_lbl });
                return true, ip + 2;
            }
            if next.opcode == 0x04 && !vs.save_heights {
                let el = x64_new_label(a);
                let els = x64_new_label(a);
                let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
                vs_flush(a, vs, offsets);
                x64_test_rr(a, w64, lr, lr);
                if lown { vs_free_reg(vs, lr); }
                x64_jcc(a, CC_NE, els);
                blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
                return true, ip + 2;
            }
        }
        if lhs.kind == VK_IMM {
            let z = if w64 { lhs.imm == 0 } else { (lhs.imm as! u32) == 0 };
            vs.stack.push(VVal { kind: VK_IMM, is64: false, imm: if z { 1 } else { 0 }, .. });
            return true, ip + 1;
        }
        let lr, lown = vs_vval_to_readonly(a, vs, offsets, lhs, w64);
        // Allocate destination BEFORE test so spilling never clobbers EFLAGS
        let dst = if lown { lr } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(lr)) };
        x64_test_rr(a, w64, lr, lr);
        x64_setcc(a, CC_E, dst);
        x64_movzx_r8(a, dst, dst);
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, ip + 1;
    }

    // integer comparisons (0x46..0x4F, 0x51..0x5A) + fused cmp + if / br_if
    if (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) {
        let w64 = op >= 0x51;
        let k = if w64 { op - 0x51 } else { op - 0x46 };
        let cc = cc_table[k];
        let rhs = vs_pop_raw(a, vs, offsets);
        let rm = if rhs.kind == VK_REG { vs_reg_bit(rhs.reg) } else { 0 };
        let lhs = vs_pop_raw(a, vs, offsets, rm);
        let lm = if lhs.kind == VK_REG { vs_reg_bit(lhs.reg) } else { 0 };

        if ip + 1 < ins_end {
            let next = m.insns[ip + 1];
            if next.opcode == 0x0D {
                let target = blocks[blocks.len - 1 - (next.a as i64)];
                vs_flush(a, vs, offsets);
                vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                x64_jcc(a, cc, if target.is_loop { target.start_lbl } else { target.end_lbl });
                return true, ip + 2;
            }
            if next.opcode == 0x04 && !vs.save_heights {
                let el = x64_new_label(a);
                let els = x64_new_label(a);
                vs_flush(a, vs, offsets);
                vs_emit_cmp_vvals(a, vs, offsets, w64, lhs, rhs);
                x64_jcc(a, cc ^ 1, els);
                blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
                return true, ip + 2;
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
        return true, ip + 1;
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

        // In-place cached local update: local.get X; <rhs>; add/sub/and/or/xor; local.set X
        if (k == 0 || k == 1 || k == 7 || k == 8 || k == 9) && lhs.kind == VK_LOCAL
            && vs.local_reg[lhs.local_idx] >= 0 && ip + 1 < ins_end
            && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == lhs.local_idx
            && !vs_local_below(vs, lhs.local_idx, vs.stack.len) {
            let dr = vs.local_reg[lhs.local_idx] as! u8;
            vs_emit_alu_vval(a, vs, offsets, w64, k, dr, rhs);
            return true, ip + 2;
        }

        // Commutative in-place update: <lhs>; local.get X; add/and/or/xor; local.set X
        if (k == 0 || k == 7 || k == 8 || k == 9) && rhs.kind == VK_LOCAL
            && vs.local_reg[rhs.local_idx] >= 0 && ip + 1 < ins_end
            && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == rhs.local_idx
            && !vs_local_below(vs, rhs.local_idx, vs.stack.len) {
            let dr = vs.local_reg[rhs.local_idx] as! u8;
            vs_emit_alu_vval(a, vs, offsets, w64, k, dr, lhs);
            return true, ip + 2;
        }

        // Standard add/sub/and/or/xor (with LEA fusion for non-destructive add/sub of cached locals!)
        if k == 0 || k == 1 || k == 7 || k == 8 || k == 9 {
            // Fast 1-instruction LEA for cached_local +/- imm32
            if (k == 0 || k == 1) && lhs.kind == VK_LOCAL && vs.local_reg[lhs.local_idx] >= 0
                && rhs.kind == VK_IMM && (!w64 || vs_fits_i32(rhs.imm)) {
                let im = rhs.imm as! i32;
                if k == 0 || im != -2147483648 {
                    let disp = if k == 0 { im } else { 0 - im };
                    let dst = vs_alloc_reg(a, vs, offsets);
                    let lr = vs.local_reg[lhs.local_idx] as! u8;
                    if disp == 0 { x64_mov_rr(a, w64, dst, lr); }
                    else { x64_lea_disp_w(a, w64, dst, lr, disp); }
                    vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                    return true, ip + 1;
                }
            }
            // Fast 1-instruction LEA for cached_local + cached_local
            if k == 0 && lhs.kind == VK_LOCAL && rhs.kind == VK_LOCAL
                && vs.local_reg[lhs.local_idx] >= 0 && vs.local_reg[rhs.local_idx] >= 0 {
                let dst = vs_alloc_reg(a, vs, offsets);
                x64_lea_sib_w(a, w64, dst, vs.local_reg[lhs.local_idx] as! u8, vs.local_reg[rhs.local_idx] as! u8);
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                return true, ip + 1;
            }
            // Commutative: if rhs is an owned VK_REG and lhs is NOT VK_REG, reuse rhs as dst!
            if (k == 0 || k == 7 || k == 8 || k == 9) && rhs.kind == VK_REG && lhs.kind != VK_REG {
                vs_emit_alu_vval(a, vs, offsets, w64, k, rhs.reg, lhs);
                vs.stack.push(VVal { kind: VK_REG, reg: rhs.reg, .. });
                return true, ip + 1;
            }
            let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64, rm);
            vs_emit_alu_vval(a, vs, offsets, w64, k, dst, rhs);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // mul (with power-of-two shift strength reduction!)
        if k == 2 {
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

        // div_u / rem_u with constant power-of-two strength reduction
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
        }

        // shifts / rotates (k = 10..14)
        if k >= 10 {
            let sub: u8 = if k == 10 { 4 } else if k == 11 { 7 } else if k == 12 { 5 } else if k == 13 { 0 } else { 1 };
            if rhs.kind == VK_IMM {
                let sh = (rhs.imm & (if w64 { 63 } else { 31 })) as! u8;
                let dst = vs_vval_to_writable(a, vs, offsets, lhs, w64);
                if sh != 0 { x64_shift_imm(a, w64, sub, dst, sh); }
                vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
                return true, ip + 1;
            }
            // Variable shift requires shift count in RCX (CL)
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
                    x64_mov_rr(a, false, RCX, rhs.reg);
                    vs_free_reg(vs, rhs.reg);
                } else {
                    vs_free_reg(vs, RCX);
                }
            } else if rhs.kind == VK_LOCAL {
                let lr = vs.local_reg[rhs.local_idx];
                if lr >= 0 { x64_mov_rr(a, false, RCX, lr as! u8); }
                else { x64_mov_rm(a, false, RCX, RBP, vs_local_disp(offsets, rhs.local_idx)); }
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
                else { x64_mov_rm(a, w64, RAX, RBP, vs_local_disp(offsets, lhs.local_idx)); }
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
                else { x64_mov_rm(a, w64, RAX, RBP, vs_local_disp(offsets, lhs.local_idx)); }
            }
            if rhs.kind == VK_REG {
                if rhs.reg != RCX { x64_mov_rr(a, true, RCX, rhs.reg); }
                vs_free_reg(vs, rhs.reg);
            } else if rhs.kind == VK_IMM {
                x64_mov_ri_opt(a, w64, RCX, rhs.imm);
            } else {
                let lr = vs.local_reg[rhs.local_idx];
                if lr >= 0 { x64_mov_rr(a, w64, RCX, lr as! u8); }
                else { x64_mov_rm(a, w64, RCX, RBP, vs_local_disp(offsets, rhs.local_idx)); }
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

    // Scalar memory loads (memory 0 or extra memory with extra_off != 0, !spectre)
    if op >= 0x28 && op <= 0x35 && (memory == 0 || extra_off != 0) && !spectre {
        var w: u64 = 4;
        if op == 0x29 || op == 0x2B { w = 8; }
        else if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 { w = 1; }
        else if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 { w = 2; }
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
                vs_emit_fast_bounds(a, vs, offsets, memory64, off, w, areg, 0, traps.bounds);
            } else {
                vs_emit_extra_bounds(a, vs, offsets, memory64, off, w, areg, extra_off, 0, traps.bounds);
                base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                bown = true;
                x64_mov_rm(a, true, base_reg, R15, extra_off);
            }
            let dst = if aown { areg } else if bown { base_reg } else { vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg)) };
            let d = off as! i32;
            if op == 0x28 || op == 0x2A || op == 0x35 { x64_load_idx32_d(a, dst, base_reg, areg, d); }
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
            return true, ip + 1;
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
                vs_emit_fast_bounds(a, vs, offsets, memory64, off, w, areg, vm, traps.bounds);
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
        let r = vs_vval_to_writable(a, vs, offsets, v, true);
        if op == 0xA7 || op == 0xAD { x64_mov_rr(a, false, r, r); }
        else if op == 0xAC || op == 0xC4 { x64_movsx_r32(a, r, r); }
        else if op == 0xC0 { x64_movsx_r8(a, false, r, r); }
        else if op == 0xC1 { x64_movsx_r16(a, false, r, r); }
        else if op == 0xC2 { x64_movsx_r8(a, true, r, r); }
        else if op == 0xC3 { x64_movsx_r16(a, true, r, r); }
        vs.stack.push(VVal { kind: VK_REG, reg: r, .. });
        return true, ip + 1;
    }

    // clz / ctz (0x67, 0x68, 0x79, 0x7A)
    if op == 0x67 || op == 0x68 || op == 0x79 || op == 0x7A {
        let w64 = op == 0x79 || op == 0x7A;
        let is_clz = op == 0x67 || op == 0x79;
        let dst = vs_pop_writable(a, vs, offsets, w64);
        let l_z = x64_new_label(a);
        let l_d = x64_new_label(a);
        x64_test_rr(a, w64, dst, dst);
        x64_jcc(a, CC_E, l_z);
        if is_clz {
            let tmp = vs_alloc_reg(a, vs, offsets, vs_reg_bit(dst));
            x64_bsr(a, w64, dst, dst);
            x64_mov_ri32(a, tmp, if w64 { 63 } else { 31 });
            x64_sub_rr(a, w64, tmp, dst);
            x64_mov_rr(a, w64, dst, tmp);
            vs_free_reg(vs, tmp);
        } else {
            x64_bsf(a, w64, dst, dst);
        }
        x64_jmp(a, l_d);
        x64_bind(a, l_z);
        x64_mov_ri32(a, dst, if w64 { 64 } else { 32 });
        x64_bind(a, l_d);
        vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
        return true, ip + 1;
    }

    // Register-allocated SIMD operations (zero [RSP] spills!)
    if op >= 0xFD00 && op <= 0xFDFF {
        let sub = op - 0xFD00;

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
                    vs_emit_fast_bounds(a, vs, offsets, memory64, off, 16, areg, 0, traps.bounds);
                } else {
                    vs_emit_extra_bounds(a, vs, offsets, memory64, off, 16, areg, extra_off, 0, traps.bounds);
                    base_reg = vs_alloc_reg(a, vs, offsets, vs_reg_bit(areg));
                    bown = true;
                    x64_mov_rm(a, true, base_reg, R15, extra_off);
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
                    vs_emit_fast_bounds(a, vs, offsets, memory64, off, 16, areg, 0, traps.bounds);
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

        // v128.const
        if sub == 12 {
            let dst_x = vs_alloc_xmm(a, vs, offsets);
            if ins.u64_val == 0 && ins.u64_val2 == 0 {
                x64_sse_op(a, 0x66, 0xEF, dst_x, dst_x); // pxor
            } else {
                let ro = vs_add_v128_rodata(a, ins.u64_val, ins.u64_val2);
                x64_movdqu_rip(a, dst_x, ro);
            }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4/i64x2/f32x4/f64x2.splat
        if sub >= 15 && sub <= 20 {
            let widths: i32[6] = [1, 2, 4, 8, 4, 8];
            let w = widths[sub - 15];
            let src = vs_pop_raw(a, vs, offsets);
            let dst_x = vs_alloc_xmm(a, vs, offsets);
            if src.kind == VK_IMM {
                var lane: u64 = src.imm;
                if w == 1 { lane = (lane & 0xFF) * 0x0101010101010101; }
                else if w == 2 { lane = (lane & 0xFFFF) * 0x0001000100010001; }
                else if w == 4 { lane = (lane & 0xFFFFFFFF) | ((lane & 0xFFFFFFFF) << 32); }
                if lane == 0 {
                    x64_sse_op(a, 0x66, 0xEF, dst_x, dst_x);
                } else {
                    let ro = vs_add_v128_rodata(a, lane, lane);
                    x64_movdqu_rip(a, dst_x, ro);
                }
            } else {
                let sr, sown = vs_vval_to_readonly(a, vs, offsets, src, w == 8);
                x64_movq_xmm_gpr(a, dst_x, sr);
                if sown { vs_free_reg(vs, sr); }
                if w == 1 { x64_sse_op(a, 0x66, 0x60, dst_x, dst_x); }
                if w <= 2 { x64_sse_op(a, 0x66, 0x61, dst_x, dst_x); }
                if w <= 4 { x64_sse_op(a, 0x66, 0x62, dst_x, dst_x); }
                x64_sse_op(a, 0x66, 0x6C, dst_x, dst_x);
            }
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
                let disp = vs_local_disp(offsets, v.local_idx) + byte_off;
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
            let dst = vs_alloc_reg(a, vs, offsets);
            if byte_off == 0 {
                let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
                if size == 8 { x64_movq_gpr_xmm(a, dst, sx); }
                else { x64_movd_gpr_xmm(a, dst, sx); }
                if sown { vs_free_xmm(vs, sx); }
            } else {
                let wx = vs_vec_to_writable(a, vs, offsets, v);
                x64_sse_shift_imm(a, 0x73, 3, wx, byte_off as! u8); // psrldq
                if size == 8 { x64_movq_gpr_xmm(a, dst, wx); }
                else { x64_movd_gpr_xmm(a, dst, wx); }
                vs_free_xmm(vs, wx);
            }
            if size == 1 {
                if signed { x64_movsx_r8(a, false, dst, dst); }
                else { x64_movzx_r8(a, dst, dst); }
            } else if size == 2 {
                if signed { x64_movsx_r16(a, false, dst, dst); }
                else { x64_alu_ri(a, false, 4, dst, 0xFFFF); }
            }
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
            return true, ip + 1;
        }

        // i8x16/i16x8/i32x4.eq / ne (sub 35,36,45,46,55,56)
        if sub == 35 || sub == 36 || sub == 45 || sub == 46 || sub == 55 || sub == 56 {
            let size = ((sub - 35) / 10) as u8;
            let is_ne = ((sub - 35) % 10) == 1;
            let rhs = vs_pop_vec_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
            var dst: u8 = 0;
            if rhs.kind == VK_XMM && lhs.kind != VK_XMM {
                dst = rhs.reg;
                vs_emit_sse_bin_vval(a, vs, offsets, 0x74 + size, dst, lhs);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, 0x74 + size, dst, rhs);
            }
            if is_ne {
                let ones = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
                x64_sse_op(a, 0x66, 0x76, ones, ones); // pcmpeqd ones, ones
                x64_sse_op(a, 0x66, 0xEF, dst, ones);  // pxor dst, ones
                vs_free_xmm(vs, ones);
            }
            vs.stack.push(VVal { kind: VK_XMM, reg: dst, .. });
            return true, ip + 1;
        }

        // v128.not (77)
        if sub == 77 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let dst = vs_vec_to_writable(a, vs, offsets, v);
            let ones = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(dst));
            x64_sse_op(a, 0x66, 0x76, ones, ones);
            x64_sse_op(a, 0x66, 0xEF, dst, ones);
            vs_free_xmm(vs, ones);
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

        // v128.any_true (83) + fused br_if / if
        if sub == 83 {
            let v = vs_pop_vec_raw(a, vs, offsets);
            let sx, sown = vs_vec_to_readonly(a, vs, offsets, v);
            let tmp = vs_alloc_xmm(a, vs, offsets, vs_reg_bit(sx));
            let dst = vs_alloc_reg(a, vs, offsets);
            x64_sse_op(a, 0x66, 0xEF, tmp, tmp); // pxor tmp, tmp
            x64_sse_op(a, 0x66, 0x74, tmp, sx);  // pcmpeqb tmp, sx
            x64_pmovmskb(a, dst, tmp);
            vs_free_xmm(vs, tmp);
            if sown { vs_free_xmm(vs, sx); }
            if ip + 1 < ins_end {
                let next = m.insns[ip + 1];
                if next.opcode == 0x0D {
                    let target = blocks[blocks.len - 1 - (next.a as i64)];
                    vs_flush(a, vs, offsets);
                    x64_cmp_ri(a, false, dst, 0xFFFF);
                    vs_free_reg(vs, dst);
                    x64_jcc(a, CC_NE, if target.is_loop { target.start_lbl } else { target.end_lbl });
                    return true, ip + 2;
                }
                if next.opcode == 0x04 && !vs.save_heights {
                    let el = x64_new_label(a);
                    let els = x64_new_label(a);
                    vs_flush(a, vs, offsets);
                    x64_cmp_ri(a, false, dst, 0xFFFF);
                    vs_free_reg(vs, dst);
                    x64_jcc(a, CC_E, els);
                    blocks.push(X64Block { opcode: 0x04, start_lbl: -1, else_lbl: els, end_lbl: el, arity: 0, is_loop: false });
                    return true, ip + 2;
                }
            }
            x64_cmp_ri(a, false, dst, 0xFFFF);
            x64_setcc(a, CC_NE, dst);
            x64_movzx_r8(a, dst, dst);
            vs.stack.push(VVal { kind: VK_REG, reg: dst, .. });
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

        // General SSE2 binary vector ops (pand, por, pxor, padd*, psub*, pmullw, etc.)
        let bin_op = x64_vec_binary(sub);
        if bin_op != 0 {
            let is_comm = sub == 78 || sub == 80 || sub == 81 || sub == 110 || sub == 111 || sub == 112
                || sub == 123 || sub == 142 || sub == 143 || sub == 144 || sub == 149
                || sub == 155 || sub == 174 || sub == 186 || sub == 206;
            let rhs = vs_pop_vec_raw(a, vs, offsets);
            let rm = if rhs.kind == VK_XMM { vs_reg_bit(rhs.reg) } else { 0 };
            let lhs = vs_pop_vec_raw(a, vs, offsets, rm);
            // In-place pinned v128 local update: local.get X; rhs; op; local.set X
            if lhs.kind == VK_VLOCAL && vs.vlocal_reg[lhs.local_idx] >= 0 && ip + 1 < ins_end
                && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == lhs.local_idx
                && !vs_vlocal_below(vs, lhs.local_idx, vs.stack.len) {
                let dx = vs.vlocal_reg[lhs.local_idx] as! u8;
                vs_emit_sse_bin_vval(a, vs, offsets, bin_op, dx, rhs);
                return true, ip + 2;
            }
            if is_comm && rhs.kind == VK_VLOCAL && vs.vlocal_reg[rhs.local_idx] >= 0 && ip + 1 < ins_end
                && m.insns[ip + 1].opcode == 0x21 && m.insns[ip + 1].a == rhs.local_idx
                && !vs_vlocal_below(vs, rhs.local_idx, vs.stack.len) {
                let dx = vs.vlocal_reg[rhs.local_idx] as! u8;
                vs_emit_sse_bin_vval(a, vs, offsets, bin_op, dx, lhs);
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
                        x64_movdqu_rm(a, dx, RBP, vs_local_disp(offsets, lhs.local_idx));
                    }
                    vs_emit_sse_bin_vval(a, vs, offsets, bin_op, dx, rhs);
                    return true, ip + 2;
                }
            }
            var dst: u8 = 0;
            if is_comm && rhs.kind == VK_XMM && lhs.kind != VK_XMM {
                dst = rhs.reg;
                vs_emit_sse_bin_vval(a, vs, offsets, bin_op, dst, lhs);
            } else {
                dst = vs_vec_to_writable(a, vs, offsets, lhs, rm);
                vs_emit_sse_bin_vval(a, vs, offsets, bin_op, dst, rhs);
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
    else { x64_mov_rm(a, false, dst, RBP, vs_local_disp(offsets, lid)); }
}

fn vs_hr_end_calc(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], end: const HrEnd&) {
    // Expects base upper bound (cutoff or max_cursor) in RCX; leaves 64-bit end in RAX.
    x64_mov_rr(a, true, RAX, RCX);
    for i in 0..end.n_locals {
        vs_hr_load_u32(a, vs, offsets, RDI, end.locals[i]);
        x64_add_rr(a, true, RAX, RDI);
    }
    if end.bias != 0 {
        if end.bias <= 0x7FFFFFFF {
            x64_add_ri(a, true, RAX, end.bias as! i32);
        } else {
            x64_mov_ri32(a, RDI, end.bias);
            x64_add_rr(a, true, RAX, RDI);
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
            x64_mov_ri32(a, RDI, hr.stride);
            x64_imul_rr(a, true, RDX, RDI);
        }
        vs_hr_load_u32(a, vs, offsets, RCX, hr.cursor);
        x64_add_rr(a, true, RCX, RDX);
        x64_mov_ri32(a, RDX, 0xFFFFFFFF);
        x64_cmp_rr(a, true, RCX, RDX);
        x64_jcc(a, CC_A, fallback_lbl);
    } else {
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
        vs_hr_end_calc(a, vs, offsets, vw);
        vs_hr_load_u32(a, vs, offsets, RDX, vw.key);
        x64_cmp_rr(a, true, RAX, RDX);
        x64_jcc(a, CC_A, fallback_lbl);
    }
    for sp, i in hr.spans {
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
        x64_mov_rm(a, false, RAX, RBP, vs_local_disp(offsets, hr.cutoff));
        x64_sub_ri(a, false, RAX, hr.headroom as! i32);
    }
    let lr_cur = vs.local_reg[hr.cursor];
    if lr_cur >= 0 {
        x64_cmp_rr(a, false, lr_cur as! u8, RAX);
    } else {
        x64_mov_rm(a, false, RCX, RBP, vs_local_disp(offsets, hr.cursor));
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
    let dst_x = vs_alloc_xmm(a, vs, offsets);
    x64_movdqu_idx_d(a, dst_x, base_reg, areg, ins.u64_val as! i32);
    vs_free_reg(vs, base_reg);
    if aown { vs_free_reg(vs, areg); }
    vs.stack.push(VVal { kind: VK_XMM, reg: dst_x, .. });
}
