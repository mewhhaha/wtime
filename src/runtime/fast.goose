namespace wrt;

import std;
import math;
import binary;
import dictionary;
import runtime.engine;
import types.error;
import types.types;
import decode.module;
import runtime.numeric;
import runtime.store;
import runtime.scalar_memory;
import runtime.v128;

// ---- Packed 64-bit Register Bytecode Instruction Format ----
// bits  0..7 : opcode (integer, control or memory operation)
// bits  8..19: a (12-bit reg / subop)
// bits 20..31: b (12-bit reg / const idx)
// bits 32..43: c (12-bit reg / imm12 / frame bump)
// bits 44..63: aux (20-bit jump target ip / signed imm20 / const idx / body idx)

// Core opcodes 0..63 (fits in ONE single 64-entry jump table in fast_exec_core!)
let FOP_MOV: u8 = 1;
let FOP_CONST_S20: u8 = 2;
let FOP_CONST_POOL: u8 = 3;
let FOP_BR: u8 = 4;
let FOP_BR_IF_Z_NZ: u8 = 5;       // a=reg, b=0(nz)|1(z), aux=target
let FOP_BR_IF_S_I32_IMM: u8 = 6;  // a=reg, b=0(lt_s)|1(ge_s), c=s12, aux=target
let FOP_BR_IF_LT_U_I32_CONST: u8 = 7;
let FOP_BR_IF_S_I32: u8 = 8;      // a=lhs, b=rhs, c=0(lt_s)|1(ge_s), aux=target
let FOP_BR_IF_U_I32: u8 = 9;      // a=lhs, b=rhs, c=0(lt_u)|1(ge_u), aux=target
let FOP_BR_IF_EQ_I32: u8 = 10;    // a=lhs, b=rhs, c=0(eq)|1(ne), aux=target
let FOP_BR_IF_I64: u8 = 11;       // a=lhs, b=rhs/ci, c=0(lt_u_c)|1(lt_s_c)|2(lt_u)|3(ge_u), aux=target
let FOP_BR_IF_F: u8 = 12;         // a=lhs, b=rhs, c=sub(0..5)|inv(8)|is64(16), aux=target
let FOP_BR_TABLE: u8 = 13;
let FOP_STEP32: u8 = 14;          // a += s12(c); branch to aux if a <u const[b]
let FOP_STEP64: u8 = 15;
let FOP_ACC_STEP64: u8 = 16;      // self-loop: regs[a]+=regs[b]; regs[b]+=s20(aux) while <u consts[c]
let FOP_MEM_STEP32: u8 = 17;      // c=0: STORE_STEP32, c=1: LOAD_ADD_STEP32
let FOP_RET1: u8 = 18;
let FOP_RET_V: u8 = 19;           // b=0: void return; b>0: multi-return from a..a+b
let FOP_CALL1_FAST: u8 = 20;      // a=dst, b=arg0, c=caller_nregs, aux=callee_entry_ip
let FOP_CALL1_SUB_IMM: u8 = 21;   // a=dst, b=src, c=caller_nregs|(imm<<6), aux=callee_entry_ip
let FOP_CALL_BODY: u8 = 22;       // a=dst (4095=void), b=arg_base, c=caller_nregs, aux=callee_body_idx
let FOP_ADD_I32: u8 = 23;
let FOP_SUB_I32: u8 = 24;
let FOP_MUL_I32: u8 = 25;
let FOP_ADD_I32_IMM: u8 = 26;     // a = b + s20(aux)
let FOP_AND_I32: u8 = 27;
let FOP_OR_I32: u8 = 28;
let FOP_SHL_I32: u8 = 29;
let FOP_SHR_U_I32: u8 = 30;
let FOP_AND_I32_IMM: u8 = 31;
let FOP_SHL_I32_IMM: u8 = 32;
let FOP_SHR_U_I32_IMM: u8 = 33;
let FOP_BIT_I32: u8 = 34;         // aux: 0..4 clz/ctz/popcnt/rotl/rotr, 7=xor, 9=shr_s
let FOP_DIV_REM_I32: u8 = 35;     // aux: 0=div_s, 1=div_u, 2=rem_s, 3=rem_u
let FOP_CMP_I32: u8 = 36;         // aux: 0..10 eqz..ge_u
let FOP_ADD_I64: u8 = 37;
let FOP_ADD_I64_IMM: u8 = 38;     // a = b + s20(aux)
let FOP_ALU_I64: u8 = 39;         // aux: 0..4 bit, 5..12 sub/mul/and/or/xor/shl/shr_s/shr_u, 13..16 div/rem
let FOP_CMP_I64: u8 = 40;
let FOP_SELECT: u8 = 41;          // a=dst, b=v1, c=cond, aux=v2_reg
let FOP_CONV: u8 = 42;            // aux: 0..7 int convs, 8..33 float convs (8 + fconv_sub)
let FOP_LOAD_I32_MEM0: u8 = 43;   // a=dst, b=addr, c=has_off | (extra<<1), aux=off_const_idx
let FOP_LOAD_I64_MEM0: u8 = 44;
let FOP_LOAD_SUB_MEM0: u8 = 45;   // a=dst, b=addr, c=subkind(0..9) | (has_off<<4), aux=off_const_idx
let FOP_LOAD_I32_IDX: u8 = 46;
let FOP_STORE_I32_MEM0: u8 = 47;  // a=addr, b=val, c=has_off | (extra<<1), aux=off_const_idx
let FOP_STORE_I64_MEM0: u8 = 48;
let FOP_STORE_SUB_MEM0: u8 = 49;  // a=addr, b=val, c=subkind(0..2) | (has_off<<4), aux=off_const_idx
let FOP_MEM_FUSED_I32: u8 = 50;   // aux=0: ADD_I32_STORE_MEM0, aux=1: LOAD_I32_ADD_MEM0
let FOP_MEM_BULK: u8 = 51;        // aux=0: memory.copy, aux=1: memory.fill
let FOP_GLOBAL: u8 = 52;          // b=0: global.get, b=1: global.set
let FOP_F32_ADD: u8 = 53;
let FOP_F32_SUB: u8 = 54;
let FOP_F32_MUL: u8 = 55;
let FOP_CMP_F32: u8 = 56;
let FOP_FLOAT_MISC: u8 = 57;      // aux: 0..10 f32 misc/div/abs/neg/sqrt, 16..35 f64 op (16 + sub)
let FOP_VEC: u8 = 58;
let FOP_VEC_MEM: u8 = 59;
let FOP_V_MOV: u8 = 60;           // bit11(a)=0: aux 0=mov,1=ext_lo,2=ext_hi; bit11(a)=1: replace_u32(c=val,aux=lane)
let FOP_V_SELECT: u8 = 61;        // mode=(bit11(a)<<1)|bit11(b): 0=bitselect, 1=vec_select, 2=shuffle_u32x4
let FOP_V_I_BIN: u8 = 62;         // aux: 0=add32,1=sub32,2=mul32,3=eq32,4=and,5=add64,6=extmul_lo,7=extmul_hi,8=shr32i,9=shr64i
let FOP_V_F32X4_BIN: u8 = 63;     // aux: 0..3 add/sub/mul/div, 4..9 eq/ne/lt/gt/le/ge

// Fallback-only opcodes 64..71 (handled in fast_exec_loop)
let FOP_CONTROL: u8 = 64;         // aux=body index at its first structured control
let FOP_UNREACHABLE: u8 = 65;
let FOP_DEFER_CALL: u8 = 66;
let FOP_CALL_INDIRECT: u8 = 67;   // a=destination, b=arguments, c=selector, aux=source PC
let FOP_CALL_SLOW: u8 = 68;       // a=destination, b=arguments, aux=callee func index
let FOP_SHUFFLE: u8 = 69;
let FOP_MEM_SIZE: u8 = 70;
let FOP_MEM_GROW: u8 = 71;

// Vector frames keep low halves in 0..1790 and high halves at +1792 (14 KiB =
// 0x3800, half a 4 KiB page away mod 4096 to avoid x86 4K aliasing hazards).
let VHI: i64 = 1792;
let FAST_REG_WIN: i64 = 4096;
let FAST_MAX_REGS: i64 = 4094;

// Cache module indices only. The same code may run against several
// instances with distinct local globals or aliased imports.
fn fast_global_supported(eng: const Engine&, me: ModuleEntry, index: u32) -> bool {
    if index > 0xfffff { return false; }
    if index >= me.imported_globals {
        let _,ok = fast_val_kind_ok(eng.pool.globals[me.globals_start + (index-me.imported_globals)].ty.value);
        return ok;
    }
    var n: u32 = 0;
    for imp in eng.pool.imports[me.imports_start..me.imports_start+me.imports_len] {
        if imp.kind == wdec::ImportKindTag.Global {
            if n == index {
                let _,ok = fast_val_kind_ok(imp.global_type.value);
                return ok;
            }
            n += 1;
        }
    }
    return false;
}

fn fpack(op: u8, a: i64, b: i64, c: i64, aux: i64) -> u64 {
    (op as u64)
        | (((a as! u64) & 0xFFF) << 8)
        | (((b as! u64) & 0xFFF) << 20)
        | (((c as! u64) & 0xFFF) << 32)
        | (((aux as! u64) & 0xFFFFF) << 44)
}

fn fpatch_aux(code: u64[>..]&, idx: i64, aux: i64) {
    let w = code[idx] & 0x00000FFFFFFFFFFF;
    code[idx] = w | (((aux as! u64) & 0xFFFFF) << 44);
}

fn s20_of(u: u64) -> i64 {
    let v = (u & 0xFFFFF) as! i64;
    if (v & 0x80000) != 0 { return v - 0x100000; }
    return v;
}

fn s12_of(u: u64) -> i64 {
    let v = (u & 0xFFF) as! i64;
    if (v & 0x800) != 0 { return v - 0x1000; }
    return v;
}

fn fits_s20(v: i64) -> bool {
    v >= -524288 && v <= 524287
}

fn fits_s12(v: i64) -> bool {
    v >= -2048 && v <= 2047
}

// ---- Register Lowering State ----

let VK_LOCAL: u8 = 0;
let VK_TEMP: u8 = 1;
let VK_CONST: u8 = 2;

struct VSlot {
    kind: u8 = 0,
    reg: i64 = 0,
    imm: u64 = 0,
    is_v128: bool = false,
}

struct LowerBlock {
    opcode: u16 = 0,
    arity: i64 = 0,
    res_reg: i64 = -1,
    res_is_v128: bool = false,
    stack_base: i64 = 0,
    temp_base: i64 = 0,
    start_ip: i64 = 0,
    else_fixup: i64 = -1,
    then_exit: i64 = -1,
    exit_head: i64 = -1,
}

struct CallPatch {
    resume_at: i64 = -1,
    code_idx: i64 = 0,
    callee_body_idx: i64 = 0,
    callee_func_idx: u32 = 0,
    dst_reg: i64 = 0,
    arg0_reg: i64 = 0,
    caller_idx: i64 = 0,
    live_stack: i64 = 0,
    live_labels: i64 = 0,
    is_single_arg: bool = false,
    sub_prev: i64 = -1,
    sub_src: i64 = 0,
    sub_imm: i64 = 0,
}

fn fast_add_const(eng: Engine&, v: u64) -> i64 {
    let existing = eng.fast_const_map.get(v);
    if existing { return existing; }
    let n = eng.fast_consts.len;
    eng.fast_consts.push(v);
    let _ = eng.fast_const_map.insert(v, n);
    return n;
}

fn fast_val_kind_ok(vt: wtype::ValType) -> u8, bool {
    match vt.kind {
        I32 => { return 0, true; },
        I64 => { return 1, true; },
        F32 => { return 2, true; },
        F64 => { return 3, true; },
        _ => { return 0, false; },
    }
}

fn fast_materialize(
    eng: Engine&,
    slot: VSlot,
    next_temp: i64&,
    max_regs: i64&,
) -> i64 {
    if slot.kind != VK_CONST { return slot.reg; }
    let r = next_temp;
    next_temp += 1;
    if next_temp > max_regs { max_regs = next_temp; }
    let sv = slot.imm as! i64;
    if fits_s20(sv) {
        eng.fast_code.push(fpack(FOP_CONST_S20, r, 0, 0, sv));
    } else {
        let ci = fast_add_const(eng, slot.imm);
        eng.fast_code.push(fpack(FOP_CONST_POOL, r, 0, 0, ci));
    }
    return r;
}

fn fast_emit_store_to(eng: Engine&, dst: i64, slot: VSlot) {
    if slot.kind == VK_CONST {
        let sv = slot.imm as! i64;
        if fits_s20(sv) {
            eng.fast_code.push(fpack(FOP_CONST_S20, dst, 0, 0, sv));
        } else {
            let ci = fast_add_const(eng, slot.imm);
            eng.fast_code.push(fpack(FOP_CONST_POOL, dst, 0, 0, ci));
        }
    } else if slot.reg != dst {
        eng.fast_code.push(fpack(if slot.is_v128 { FOP_V_MOV } else { FOP_MOV }, dst, slot.reg, 0, 0));
    }
}

fn fast_preserve_local(
    eng: Engine&,
    vstack: VSlot[>..]&,
    local_reg: i64,
    next_temp: i64&,
    max_regs: i64&,
) {
    for i in vstack.len {
        if vstack[i].kind == VK_LOCAL && vstack[i].reg == local_reg {
            let t = next_temp;
            next_temp += 1;
            if next_temp > max_regs { max_regs = next_temp; }
            eng.fast_code.push(fpack(if vstack[i].is_v128 { FOP_V_MOV } else { FOP_MOV }, t, local_reg, 0, 0));
            vstack[i].kind = VK_TEMP;
            vstack[i].reg = t;
        }
    }
}

fn fast_has_local_alias(vstack: const VSlot[:], local_reg: i64) -> bool {
    for s in vstack {
        if s.kind == VK_LOCAL && s.reg == local_reg { return true; }
    }
    return false;
}

fn fast_compile_body(
    eng: Engine&,
    mod_id: i64,
    local_bi: i64,
    call_patches: CallPatch[>..]&,
) -> bool {
    let me = eng.modules[mod_id];
    let g_bi = me.bodies_start + local_bi;
    if eng.fast_fns[g_bi].entry != -1 {
        return eng.fast_fns[g_bi].entry >= 0;
    }

    let tidx = eng.pool.functions[me.functions_start + local_bi];
    let st = eng.pool.subtypes[me.subtypes_start + (tidx as i64)];
    if st.len1+st.len2+eng.pool.bodies[g_bi].locals_len > FAST_MAX_REGS {
        eng.fast_fns[g_bi].entry = -2;
        return false;
    }
    for i in 0..st.len1 {
        let _, ok = fast_val_kind_ok(eng.pool.val_types[st.start1 + i]);
        if !ok { eng.fast_fns[g_bi].entry = -2; return false; }
    }
    var res_kind: u8 = 0;
    for i in st.len2 {
        let rk, ok = fast_val_kind_ok(eng.pool.val_types[st.start2+i]);
        if !ok { eng.fast_fns[g_bi].entry = -2; return false; }
        res_kind = rk;
    }

    let body = eng.pool.bodies[g_bi];
    let total_locs = st.len1 + body.locals_len;
    var local_is_v128: bool[>..] = [];
    local_is_v128.resize(total_locs, false);
    var body_has_v128 = false;
    for i in 0..body.locals_len {
        let lt = eng.pool.local_types[body.locals_start + i];
        if lt.kind == wtype::ValKind.V128 {
            local_is_v128[st.len1 + i] = true;
            body_has_v128 = true;
        } else {
            let _, ok = fast_val_kind_ok(lt);
            if !ok { eng.fast_fns[g_bi].entry = -2; return false; }
        }
    }
    if total_locs > local_slot_limit(eng.config.limits) {
        eng.fast_fns[g_bi].entry = -2;
        return false;
    }

    eng.fast_fns[g_bi].may_defer = false;
    let code_start = eng.fast_code.len;
    let max_regs,peak_stack,peak_labels,uses_memory,fn_has_v128,fn_needs_zero = fast_lower(eng,me,g_bi,total_locs,st.len1,st.len2,
        body.insns_start,body.insns_start+body.insns_len,false,local_is_v128,body_has_v128,call_patches);
    let has_v128 = body_has_v128 || fn_has_v128;
    let frame_regs = if has_v128 { max_regs + VHI } else { max(max_regs, 1) };
    if max_regs < 0 || (has_v128 && max_regs > 1790) || frame_regs > FAST_MAX_REGS {
        eng.fast_code.resize(code_start, 0);
        eng.fast_fns[g_bi].entry = -2;
        return false;
    }
    eng.fast_body_order.push(g_bi);
    eng.fast_fns[g_bi].entry = code_start;
    eng.fast_fns[g_bi].uses_memory = uses_memory;
    eng.fast_fns[g_bi].nregs = frame_regs;
    eng.fast_fns[g_bi].nparams = st.len1;
    eng.fast_fns[g_bi].nlocals = body.locals_len;
    eng.fast_fns[g_bi].nresults = st.len2;
    eng.fast_fns[g_bi].bounds = [peak_stack, peak_labels, peak_stack, peak_labels, 0, peak_stack, 0, peak_labels];
    eng.fast_fns[g_bi].res_kind = res_kind;
    eng.fast_fns[g_bi].has_v128 = has_v128;
    eng.fast_fns[g_bi].needs_zero = fn_needs_zero;
    return true;
}

// Loop headers are known immediately. Thread unresolved forward edges
// through the spare target field until the matching end. Zero ends the list.
fn fast_edge(eng: Engine&, target: LowerBlock&, op: u8, a: i64) {
    fast_edge_ex(eng, target, op, a, 0, 0);
}

fn fast_edge_ex(eng: Engine&, target: LowerBlock&, op: u8, a: i64, b: i64, c: i64) {
    var dest = target.start_ip;
    if target.opcode != 0x03 {
        dest = target.exit_head+1;
        target.exit_head = eng.fast_code.len;
    }
    eng.fast_code.push(fpack(op,a,b,c,dest));
}

fn fast_resolve_edges(eng: Engine&, blk: LowerBlock) {
    var site = blk.exit_head;
    while site >= 0 {
        let prev = ((eng.fast_code[site] >> 44) as i64)-1;
        fpatch_aux(eng.fast_code,site,eng.fast_code.len);
        site = prev;
    }
}

// Simple loop types have no parameters, even when they return a value.
fn fast_label_reg(blk: LowerBlock) -> i64 {
    return if blk.opcode == 0x03 { -1 } else { blk.res_reg };
}

// Label results have a private span, separate from locals and scratch
// registers. A conditional branch must leave the fallthrough stack intact.
fn fast_label_values(eng: Engine&, stack: const VSlot[:], target: LowerBlock) {
    if target.opcode == 0x03 { return; }
    for i in target.arity {
        fast_emit_store_to(eng,target.res_reg+i,stack[stack.len-target.arity+i]);
    }
}

struct FastLocal {
    reg: i64 = 0,
    first: i64 = -1,
    last: i64 = -1,
    read: i64 = -1,
}

// A temporary whose sole read is get src / set dst can use dst from
// its first definition. Work backwards so a chain uses its final slot.
// Do not change any local visible to a resumed interpreter or loop exit.
fn fast_local_plan(eng: const Engine&, count: i64, params: i64, start: i64, end: i64, region: bool) -> FastLocal[>..] {
    var slots: FastLocal[>..] = [];
    for i in count { slots.push(FastLocal { reg: i, .. }); }
    if region { return slots; }
    for ip in start..end {
        let ins = eng.pool.insns[ip];
        if ins.opcode == 0x03 { return slots; }
        if ins.opcode < 0x20 || ins.opcode > 0x22 { continue; }
        let r = ins.a;
        if slots[r].first < 0 { slots[r].first = ip; }
        slots[r].last = ip;
        if ins.opcode != 0x21 && slots[r].read < 0 { slots[r].read = ip; }
    }
    var ip = end-1;
    while ip > start {
        ip -= 1;
        let get = eng.pool.insns[ip];
        if get.opcode != 0x20 || get.a < params { continue; }
        let src = slots[get.a];
        let set = eng.pool.insns[ip+1];
        if set.opcode != 0x21 || src.read != ip || src.last != ip || src.first == ip { continue; }
        let dst = slots[set.a].reg;
        // Bound compile work per local. In straight-line code the set
        // always executes. At a join a path could skip every definition,
        // so both slots must still have matching initial zero values.
        if ip-src.first > 256 { continue; }
        let fresh = dst >= params && slots[dst].first >= ip+1;
        var ends: i64 = 0;
        var pos = ip;
        while pos > src.first {
            let item = eng.pool.insns[pos-1];
            let op = item.opcode;
            if op >= 0x20 && op <= 0x22 && slots[item.a].reg == dst { break; }
            if op >= 0x02 && op <= 0x11 {
                // A forward branch must land before the copy. Calls can
                // expose the original frame, so never span a call.
                if fresh && op == 0x0B { ends += 1; }
                else if !fresh || op != 0x0C || item.a >= ends { break; }
            }
            pos -= 1;
        }
        if pos == src.first {
            slots[get.a].reg = dst;
            slots[dst].first = min(slots[dst].first,src.first);
        }
    }
    return slots;
}

// Scalar or vector producers can target a local directly when no older operand
// needs its old value. A tee also leaves an alias on the operand stack.
fn fast_result_slot(eng: const Engine&, slots: const FastLocal[:], stack: VSlot[>..]&,
    blk: LowerBlock, ip: i64&, end: i64, next_temp: i64&, max_regs: i64&, peak_stack: i64&, is_v128: bool = false) -> i64 {
    if stack.len + 1 > peak_stack { peak_stack = stack.len + 1; }
    ip += 1;
    if ip < end {
        let ins = eng.pool.insns[ip];
        if ins.opcode == 0x21 || ins.opcode == 0x22 {
            let dst = slots[ins.a].reg;
            if !fast_has_local_alias(stack,dst) {
                if ins.opcode == 0x22 { stack.push(VSlot { kind: VK_LOCAL, reg: dst, is_v128: is_v128, .. }); }
                else if stack.len == blk.stack_base { next_temp = blk.temp_base; }
                ip += 1;
                return dst;
            }
        }
    }
    let dst = next_temp;
    next_temp += 1;
    max_regs = max(max_regs,next_temp);
    stack.push(VSlot { kind: VK_TEMP, reg: dst, is_v128: is_v128, .. });
    return dst;
}

fn fast_lower(eng: Engine&, me: ModuleEntry, g_bi: i64, total_locs: i64, params: i64, nresults: i64,
    ins_start: i64, ins_end: i64, region: bool, local_is_v128: const bool[:], init_v128: bool,
    call_patches: CallPatch[>..]&) -> i64,i64,i64,bool,bool,bool {
    var uses_memory = false;
    var has_v128 = init_v128;
    var fn_needs_zero = false;
    let code_start = eng.fast_code.len;
    var vstack: VSlot[>..] = [];
    var blocks: LowerBlock[>..] = [];
    let slots = fast_local_plan(eng,total_locs,params,ins_start,ins_end,region);
    var next_temp = total_locs;
    var max_regs = total_locs;
    var peak_stack: i64 = max(params, nresults);
    var peak_labels: i64 = 0;

    // Determine which declared locals may be read before being written on entry.
    if !region && total_locs > params {
        var defined_depth: i64[>..] = [];
        defined_depth.resize(total_locs, -1);
        for i in 0..params { defined_depth[i] = 0; }
        var needs_z: bool[>..] = [];
        needs_z.resize(total_locs, false);
        var def_reg: i64[>..] = [];
        var def_dep: i64[>..] = [];
        var depth: i64 = 0;
        for scan_ip in ins_start..ins_end {
            let sins = eng.pool.insns[scan_ip];
            let sop = sins.opcode;
            if sop == 0x02 || sop == 0x03 || sop == 0x04 {
                depth += 1;
            } else if sop == 0x05 {
                while def_dep.len > 0 && def_dep[def_dep.len - 1] == depth {
                    let _ = def_dep.pop();
                    defined_depth[def_reg.pop()] = -1;
                }
            } else if sop == 0x0B {
                while def_dep.len > 0 && def_dep[def_dep.len - 1] == depth {
                    let _ = def_dep.pop();
                    defined_depth[def_reg.pop()] = -1;
                }
                if depth > 0 { depth -= 1; }
            } else if sop == 0x20 {
                let r = slots[sins.a].reg;
                if defined_depth[r] < 0 { needs_z[r] = true; }
            } else if sop == 0x21 || sop == 0x22 {
                let r = slots[sins.a].reg;
                if defined_depth[r] < 0 {
                    defined_depth[r] = depth;
                    def_reg.push(r);
                    def_dep.push(depth);
                }
            }
        }
        var nz_count: i64 = 0;
        for r in params..total_locs {
            if needs_z[r] { nz_count += 1; }
        }
        if nz_count > 16 {
            fn_needs_zero = true;
        } else if nz_count > 0 {
            for r in params..total_locs {
                if needs_z[r] {
                    eng.fast_code.push(fpack(FOP_CONST_S20, r, 0, 0, 0));
                    if local_is_v128[r] {
                        if r + VHI > FAST_MAX_REGS { eng.fast_code.resize(code_start, 0); return -1,0,0,false,false,false; }
                        eng.fast_code.push(fpack(FOP_CONST_S20, r + VHI, 0, 0, 0));
                    }
                }
            }
        }
    }

    var fn_res_reg: i64 = -1;
    if nresults > 0 {
        fn_res_reg = next_temp;
        next_temp += nresults;
        max_regs = next_temp;
    }
    // A standalone loop uses the root label for backedges.
    let bare = region && eng.pool.insns[ins_start-1].opcode == 0x03;
    blocks.push(LowerBlock {
        opcode: if bare { 0x03 } else { 0x00 },
        arity: nresults,
        res_reg: fn_res_reg,
        stack_base: 0,
        temp_base: next_temp,
        start_ip: eng.fast_code.len,
        ..
    });

    var ip = ins_start;
    var ok_all = true;
    var first_load: i64 = -1;
    var last_load: i64 = -2;
    var last_offset: u64 = 0;
    var first_store: i64 = -1;
    var last_store: i64 = -2;
    var last_store_off: u64 = 0;
    var bb_start: i64 = eng.fast_code.len;
    var needs_control = !region && eng.fast_fns[g_bi].control_start < 0;

    let max_stack_lim = eng.config.limits.max_stack_height;
    let max_label_lim = control_label_limit(eng.config.limits);
    while ip < ins_end {
        if vstack.len > peak_stack { peak_stack = vstack.len; }
        if blocks.len - 1 > peak_labels { peak_labels = blocks.len - 1; }
        if next_temp > FAST_MAX_REGS || eng.fast_code.len >= 1040000 || eng.fast_consts.len > 1000000
            || (!region && peak_labels > max_label_lim)
            || peak_stack > max_stack_lim {
            ok_all = false;
            break;
        }
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        let cur_b = blocks.len - 1;

        if op == 0x01 {
            // nop
            ip += 1;
        } else if op == 0x02 || op == 0x03 || op == 0x04 {
            // block / loop / if
            // Lowering visits both arms and their callees. Publish the map
            // only when execution actually reaches this body's first label.
            if needs_control {
                eng.fast_code.push(fpack(FOP_CONTROL,0,0,0,g_bi));
                needs_control = false;
            }
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE { ok_all = false; break; }
            let bt = ins.u64_val as! i64;
            var arity: i64 = 0;
            var res_v128 = false;
            if bt == -64 { arity = 0; }
            else if bt >= -4 && bt <= -1 { arity = 1; }
            else if bt == -5 { arity = 1; res_v128 = true; has_v128 = true; }
            else { ok_all = false; break; }

            var else_fx: i64 = -1;
            var cond_r: i64 = -1;
            if op == 0x04 {
                let cv = vstack.pop();
                cond_r = fast_materialize(eng, cv, next_temp, max_regs);
            }
            // Freeze outer local aliases before branching into a nested control region.
            for vi in vstack.len {
                if vstack[vi].kind == VK_LOCAL {
                    let t = next_temp;
                    next_temp += 1;
                    if next_temp > max_regs { max_regs = next_temp; }
                    eng.fast_code.push(fpack(if vstack[vi].is_v128 { FOP_V_MOV } else { FOP_MOV }, t, vstack[vi].reg, 0, 0));
                    vstack[vi].kind = VK_TEMP;
                    vstack[vi].reg = t;
                }
            }
            if op == 0x04 {
                else_fx = eng.fast_code.len;
                eng.fast_code.push(fpack(FOP_BR_IF_Z_NZ, cond_r, 1, 0, 0));
            }
            var res_r: i64 = -1;
            if arity == 1 {
                res_r = next_temp;
                next_temp += 1;
                if next_temp > max_regs { max_regs = next_temp; }
            }
            if next_temp > FAST_MAX_REGS { ok_all = false; break; }
            let sip = eng.fast_code.len;
            bb_start = sip;
            last_load = -2;
            last_store = -2;
            blocks.push(LowerBlock {
                opcode: op,
                arity: arity,
                res_reg: res_r,
                res_is_v128: res_v128,
                stack_base: vstack.len,
                temp_base: next_temp,
                start_ip: sip,
                else_fixup: else_fx,
                ..
            });
            ip += 1;
        } else if op == 0x05 {
            // else
            let blk = blocks[cur_b];
            if blk.arity == 1 {
                let rv = vstack.pop();
                fast_emit_store_to(eng, blk.res_reg, rv);
            }
            blocks[cur_b].then_exit = eng.fast_code.len;
            eng.fast_code.push(fpack(FOP_BR, 0, 0, 0, 0));
            if blk.else_fixup >= 0 {
                fpatch_aux(eng.fast_code, blk.else_fixup, eng.fast_code.len);
                blocks[cur_b].else_fixup = -1;
            }
            blocks[cur_b].opcode = 0x05;
            bb_start = eng.fast_code.len;
            last_load = -2;
            last_store = -2;
            vstack.resize(blk.stack_base, VSlot {});
            next_temp = blk.temp_base;
            ip += 1;
        } else if op == 0x0B {
            let blk = blocks.pop();
            if blocks.len == 0 {
                if nresults > 1 {
                    fast_label_values(eng,vstack,blk);
                    fast_resolve_edges(eng,blk);
                    eng.fast_code.push(fpack(FOP_RET_V,blk.res_reg,nresults,0,0));
                } else if nresults == 1 {
                    let rv = vstack.pop();
                    if rv.kind != VK_CONST && blk.exit_head < 0 {
                        eng.fast_code.push(fpack(FOP_RET1, rv.reg, 0, 0, 0));
                    } else {
                        fast_emit_store_to(eng, blk.res_reg, rv);
                        fast_resolve_edges(eng,blk);
                        eng.fast_code.push(fpack(FOP_RET1, blk.res_reg, 0, 0, 0));
                    }
                } else {
                    fast_resolve_edges(eng,blk);
                    eng.fast_code.push(fpack(FOP_RET_V, 0, 0, 0, 0));
                }
                ip += 1;
                break;
            }
            if blk.arity == 1 {
                let rv = vstack.pop();
                fast_emit_store_to(eng, blk.res_reg, rv);
            }
            if blk.else_fixup >= 0 {
                fpatch_aux(eng.fast_code, blk.else_fixup, eng.fast_code.len);
            }
            fast_resolve_edges(eng,blk);
            if blk.then_exit >= 0 {
                // Only the matching end tells us if the then arm can
                // return directly, without consulting an unexecuted map.
                let at = blk.then_exit;
                if blocks.len == 1 && ip+2 == ins_end && blk.arity == nresults && !blk.res_is_v128 {
                    eng.fast_code[at] = if blk.arity == 1 { fpack(FOP_RET1,blk.res_reg,0,0,0) }
                        else { fpack(FOP_RET_V,0,0,0,0) };
                } else {
                    fpatch_aux(eng.fast_code,at,eng.fast_code.len);
                }
            }
            vstack.resize(blk.stack_base, VSlot {});
            next_temp = blk.temp_base;
            bb_start = eng.fast_code.len;
            last_load = -2;
            last_store = -2;
            if blk.arity == 1 {
                vstack.push(VSlot { kind: VK_TEMP, reg: blk.res_reg, is_v128: blk.res_is_v128, .. });
            }
            ip += 1;
        } else if op == 0x00 || (op >= 0x0C && op <= 0x0F) {
            var selector: i64 = 0;
            if op == 0x0D || op == 0x0E {
                selector = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            }
            if op == 0x00 {
                eng.fast_code.push(fpack(FOP_UNREACHABLE,0,0,0,0));
            } else if op == 0x0E && blocks[cur_b-ins.b].arity > 1 {
                // Only the function label can have multiple results here.
                // All validated targets must therefore return to it.
                fast_label_values(eng,vstack,blocks[0]);
                fast_edge(eng,blocks[0],FOP_BR,0);
            } else if op == 0x0E {
                if blocks[cur_b-ins.b].res_is_v128 { ok_all = false; break; }
                let count = wdec::pool_len(ins);
                if eng.fast_code.len+count+2 >= 1040000 { ok_all = false; break; }
                // Validation guarantees the same argument types on every
                // edge. Only the selected edge writes its result register.
                var src: i64 = 0;
                if fast_label_reg(blocks[cur_b-ins.b]) >= 0 {
                    src = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                }
                eng.fast_code.push(fpack(FOP_BR_TABLE,selector,src,0,count));
                for k in 0..count+1 {
                    let depth = if k == count { ins.b } else { eng.pool.u32_pool[wdec::pool_start(ins)+k] };
                    let dst = fast_label_reg(blocks[cur_b-depth]);
                    fast_edge(eng,blocks[cur_b-depth],FOP_BR,dst);
                }
            } else {
                let target = if op == 0x0F { 0 } else { cur_b-ins.a };
                fast_label_values(eng,vstack,blocks[target]);
                fast_edge(eng,blocks[target],if op == 0x0D { FOP_BR_IF_Z_NZ } else { FOP_BR },selector);
            }
            ip += 1;
            if op != 0x0D {
                // No fallthrough value. Skip the stack-polymorphic suffix
                // and let the normal else/end handling resolve incoming edges.
                let blk = blocks[cur_b];
                vstack.resize(blk.stack_base,VSlot {});
                for i in blk.arity { vstack.push(VSlot { kind: VK_TEMP, reg: blk.res_reg+i, is_v128: blk.res_is_v128, .. }); }
                var nested: i64 = 0;
                while ip < ins_end {
                    let dead = eng.pool.insns[ip].opcode;
                    if nested == 0 && (dead == 0x05 || dead == 0x0B) { break; }
                    if (dead >= 2 && dead <= 4) || dead == 0x1F { nested += 1; }
                    if dead == 0x0B { nested -= 1; }
                    ip += 1;
                }
            }
        } else if op >= 0xfc00 && op <= 0xfc07 {
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            eng.fast_code.push(fpack(FOP_CONV, dst, lr, 0, 26 + ((op - 0xfc00) as i64)));
        } else if op == 0xfc0a && ins.a == 0 && ins.b == 0 {
            uses_memory = true;
            let count = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let src = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let dst = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            eng.fast_code.push(fpack(FOP_MEM_BULK,dst,src,count,0));
            if vstack.len == 0 { next_temp = blocks[cur_b].temp_base; }
            ip += 1;
        } else if op == 0xfc0b && ins.a == 0 {
            uses_memory = true;
            let count = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let val = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let dst = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            eng.fast_code.push(fpack(FOP_MEM_BULK,dst,val,count,1));
            if vstack.len == 0 { next_temp = blocks[cur_b].temp_base; }
            ip += 1;
        } else if op == 0x3f && ins.a == 0 {
            uses_memory = true;
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            eng.fast_code.push(fpack(FOP_MEM_SIZE,dst,0,0,0));
        } else if op == 0x40 && ins.a == 0 {
            uses_memory = true;
            let delta = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            eng.fast_code.push(fpack(FOP_MEM_GROW,dst,delta,0,0));
        } else if op == 0x10 || op == 0x11 {
            let indirect = op == 0x11;
            if !indirect && ins.a < me.imported_funcs { ok_all = false; break; }
            let callee_local = if indirect { 0 } else { (ins.a-me.imported_funcs) as i64 };
            let callee_g_bi = me.bodies_start+callee_local;
            let ctidx = if indirect { ins.a } else { eng.pool.functions[me.functions_start+callee_local] };
            let cst = eng.pool.subtypes[me.subtypes_start+ctidx];
            if cst.len1+cst.len2 > FAST_MAX_REGS { ok_all = false; break; }
            var selector: i64 = 0;
            if indirect {
                // On an unsupported target we can reconstruct the call from
                // its arguments and selector, with no other live operands.
                if region || ip > 0xfffff || vstack.len != cst.len1+1 { ok_all = false; break; }
                for k in cst.len1+cst.len2 {
                    let at = if k < cst.len1 { cst.start1+k } else { cst.start2+k-cst.len1 };
                    let _,ok = fast_val_kind_ok(eng.pool.val_types[at]);
                    if !ok { ok_all = false; break; }
                }
                if !ok_all { break; }
                selector = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                eng.fast_fns[g_bi].may_defer = true;
            }

            // Pop arguments in reverse
            var args_r: i64[>..] = [];
            var args_v128: bool[>..] = [];
            args_r.resize(cst.len1, 0);
            args_v128.resize(cst.len1, false);
            var any_call_v128 = false;
            var ai = cst.len1 - 1;
            while ai >= 0 {
                let av = vstack.pop();
                args_r[ai] = fast_materialize(eng, av, next_temp, max_regs);
                let is_v = av.is_v128 || eng.pool.val_types[cst.start1 + ai].kind == wtype::ValKind.V128;
                args_v128[ai] = is_v;
                if is_v { any_call_v128 = true; has_v128 = true; }
                ai -= 1;
            }
            for k in 0..cst.len2 {
                if eng.pool.val_types[cst.start2 + k].kind == wtype::ValKind.V128 {
                    any_call_v128 = true;
                    has_v128 = true;
                }
            }
            // Wasm pops results in reverse order. A descending run of
            // local.set instructions can receive the whole span directly.
            var dst_r: i64 = 4095;
            var consumed: i64 = 0;
            if cst.len2 > 0 {
                if ip+cst.len2 < ins_end {
                    let last = eng.pool.insns[ip+cst.len2];
                    let first = if last.opcode == 0x21 { slots[last.a].reg } else { -1 };
                    for k in cst.len2 {
                        let set = eng.pool.insns[ip+cst.len2-k];
                        if set.opcode != 0x21 || slots[set.a].reg != first+k || fast_has_local_alias(vstack,first+k) { break; }
                        consumed += 1;
                    }
                    if consumed == cst.len2 { dst_r = first; }
                    else { consumed = 0; }
                }
                if consumed == 0 {
                    dst_r = next_temp;
                    next_temp += cst.len2;
                    max_regs = max(max_regs,next_temp);
                }
            }
            if !indirect && cst.len1 == 1 && cst.len2 == 1 && !any_call_v128 {
                // Tentatively emit FOP_CALL_BODY; module patcher upgrades to FOP_CALL1_FAST or FOP_CALL1_SUB_IMM
                var sprev: i64 = -1;
                var ssrc: i64 = 0;
                var simm: i64 = 0;
                if ip > ins_start && eng.pool.insns[ip - 1].opcode == 0x6B && eng.fast_code.len > blocks[cur_b].start_ip {
                    let prev = eng.fast_code.len - 1;
                    let pw = eng.fast_code[prev];
                    if (pw & 0xFF) == (FOP_ADD_I32_IMM as u64) && ((pw >> 8) & 0xFFF) == (args_r[0] as u64)
                        && args_r[0] >= total_locs && dst_r < 256 {
                        let sr = ((pw >> 20) & 0xFFF) as i64;
                        let im = -s20_of(pw >> 44);
                        if sr < 256 && im >= 1 && im <= 63 {
                            sprev = prev;
                            ssrc = sr;
                            simm = im;
                        }
                    }
                }
                let cidx = eng.fast_code.len;
                eng.fast_code.push(fpack(FOP_CALL_BODY, dst_r, args_r[0], 0, callee_g_bi));
                call_patches.push(CallPatch {
                    resume_at: if vstack.len == 0 { ip } else { -1 },
                    code_idx: cidx,
                    callee_body_idx: callee_g_bi,
                    callee_func_idx: ins.a,
                    dst_reg: dst_r,
                    arg0_reg: args_r[0],
                    caller_idx: g_bi,
                    live_stack: vstack.len,
                    live_labels: blocks.len - 1,
                    is_single_arg: true,
                    sub_prev: sprev,
                    sub_src: ssrc,
                    sub_imm: simm,
                });
            } else {
                // Reuse already-contiguous args directly; otherwise copy to arg_base.
                var arg_base = next_temp;
                var contiguous = cst.len1 == 0;
                if cst.len1 > 0 {
                    contiguous = true;
                    let a0 = args_r[0];
                    for k in 1..cst.len1 {
                        if args_r[k] != a0 + k { contiguous = false; break; }
                    }
                    if contiguous { arg_base = a0; }
                }
                let saved_temp = next_temp;
                if !contiguous {
                    next_temp += cst.len1;
                    if next_temp > max_regs { max_regs = next_temp; }
                    for k in 0..cst.len1 {
                        eng.fast_code.push(fpack(if args_v128[k] { FOP_V_MOV } else { FOP_MOV }, arg_base + k, args_r[k], 0, 0));
                    }
                }
                if indirect {
                    eng.fast_code.push(fpack(FOP_CALL_INDIRECT,dst_r,arg_base,selector,ip));
                } else {
                    let cidx = eng.fast_code.len;
                    eng.fast_code.push(fpack(FOP_CALL_BODY, dst_r, arg_base, 0, callee_g_bi));
                    call_patches.push(CallPatch {
                        resume_at: if vstack.len == 0 { ip } else { -1 },
                        code_idx: cidx,
                        callee_body_idx: callee_g_bi,
                        callee_func_idx: ins.a,
                        dst_reg: dst_r,
                        arg0_reg: arg_base,
                        caller_idx: g_bi,
                        live_stack: vstack.len,
                        live_labels: blocks.len - 1,
                        is_single_arg: false,
                    });
                }
                next_temp = saved_temp;
            }
            if vstack.len + cst.len2 > peak_stack { peak_stack = vstack.len + cst.len2; }
            if consumed == 0 {
                for k in cst.len2 {
                    let rv128 = eng.pool.val_types[cst.start2 + k].kind == wtype::ValKind.V128;
                    vstack.push(VSlot { kind: VK_TEMP, reg: dst_r+k, is_v128: rv128, .. });
                }
            }
            if vstack.len == 0 { next_temp = blocks[cur_b].temp_base; }
            ip += 1+consumed;
        } else if op == 0x1A {
            let _ = vstack.pop();
            ip += 1;
        } else if op == 0x1B {
            let cond = vstack.pop();
            let v2 = vstack.pop();
            let v1 = vstack.pop();
            let cr = fast_materialize(eng, cond, next_temp, max_regs);
            let r1 = fast_materialize(eng, v1, next_temp, max_regs);
            let r2 = fast_materialize(eng, v2, next_temp, max_regs);
            let is_v = v1.is_v128;
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,is_v);
            if is_v { eng.fast_code.push(fpack(FOP_V_SELECT, dst, r1 | 2048, cr, r2)); } else { eng.fast_code.push(fpack(FOP_SELECT, dst, r1, cr, r2)); }
        } else if op == 0x20 {
            // The producer already wrote this copy's destination.
            if slots[ins.a].reg != ins.a {
                if vstack.len + 1 > peak_stack { peak_stack = vstack.len + 1; }
                ip += 2;
                continue;
            }
            vstack.push(VSlot { kind: VK_LOCAL, reg: ins.a as i64, is_v128: local_is_v128[ins.a], .. });
            ip += 1;
        } else if op == 0x21 {
            // local.set
            let dst = slots[ins.a].reg;
            let sv = vstack.pop();
            fast_preserve_local(eng, vstack, dst, next_temp, max_regs);
            fast_emit_store_to(eng, dst, sv);
            if vstack.len == blocks[cur_b].stack_base {
                next_temp = blocks[cur_b].temp_base;
            }
            ip += 1;
        } else if op == 0x22 {
            // local.tee
            let dst = slots[ins.a].reg;
            let sv = vstack.pop();
            fast_preserve_local(eng, vstack, dst, next_temp, max_regs);
            fast_emit_store_to(eng, dst, sv);
            vstack.push(VSlot { kind: VK_LOCAL, reg: dst, is_v128: sv.is_v128, .. });
            ip += 1;
        } else if op == 0x23 || op == 0x24 {
            if !fast_global_supported(eng,me,ins.a) { ok_all = false; break; }
            if op == 0x23 {
                // Capture the value now, even across a later set or call.
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                eng.fast_code.push(fpack(FOP_GLOBAL,dst,0,0,ins.a));
            } else {
                let src = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                eng.fast_code.push(fpack(FOP_GLOBAL,src,1,0,ins.a));
                if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                ip += 1;
            }
        } else if op == 0x41 {
            vstack.push(VSlot { kind: VK_CONST, imm: ins.a as u64, .. });
            ip += 1;
        } else if op == 0x42 {
            vstack.push(VSlot { kind: VK_CONST, imm: ins.u64_val, .. });
            ip += 1;
        } else if op == 0x43 {
            vstack.push(VSlot { kind: VK_CONST, imm: ins.a as u64, .. });
            ip += 1;
        } else if op == 0x44 {
            vstack.push(VSlot { kind: VK_CONST, imm: ins.u64_val, .. });
            ip += 1;
        } else if op >= 0x28 && op <= 0x35 {
            uses_memory = true;
            // Memory 0 loads only in fast tier
            if ins.b != 0 { ok_all = false; break; }
            let av = vstack.pop();
            let ar = fast_materialize(eng, av, next_temp, max_regs);
            let has_off: i64 = if ins.u64_val != 0 { 1 } else { 0 };
            let off_ci: i64 = if has_off != 0 { fast_add_const(eng, ins.u64_val) } else { 0 };

            // Peephole: `i32.load(addr)` (off=0) + `i32.add` + `local.set acc` (or `acc` already on stack)
            if op == 0x28 && has_off == 0 && vstack.len > blocks[cur_b].stack_base
                && ip + 2 < ins_end && eng.pool.insns[ip + 1].opcode == 0x6A && eng.pool.insns[ip + 2].opcode == 0x21 {
                let acc_dst = slots[eng.pool.insns[ip + 2].a].reg;
                let acc_src_v = vstack.pop();
                if !fast_has_local_alias(vstack, acc_dst) {
                    let acc_src_r = fast_materialize(eng, acc_src_v, next_temp, max_regs);
                    eng.fast_code.push(fpack(FOP_MEM_FUSED_I32, acc_dst, ar, acc_src_r, 1));
                    if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                    ip += 3;
                    continue;
                } else {
                    vstack.push(acc_src_v);
                }
            }

            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            if (op == 0x28 || op == 0x2A) && has_off == 0 && av.kind == VK_TEMP && eng.fast_code.len > bb_start {
                let p1 = eng.fast_code.len - 1;
                let w1 = eng.fast_code[p1];
                if (w1 as! u8) == FOP_ADD_I32 && (((w1 >> 8) & 4095) as i64) == ar {
                    let b1 = ((w1 >> 20) & 4095) as i64;
                    let c1 = ((w1 >> 32) & 4095) as i64;
                    var fused_idx = false;
                    if p1 > bb_start {
                        let w0 = eng.fast_code[p1 - 1];
                        if (w0 as! u8) == FOP_SHL_I32_IMM {
                            let d0 = ((w0 >> 8) & 4095) as i64;
                            let s0 = ((w0 >> 20) & 4095) as i64;
                            let sh0 = ((w0 >> 44) & 31) as i64;
                            if d0 >= total_locs && ((d0 == c1 && b1 != d0) || (d0 == b1 && c1 != d0)) {
                                let base_r = if d0 == c1 { b1 } else { c1 };
                                let _ = eng.fast_code.pop();
                                eng.fast_code[p1 - 1] = fpack(FOP_LOAD_I32_IDX, dst, base_r, s0, sh0);
                                last_load = -2;
                                fused_idx = true;
                            }
                        }
                    }
                    if !fused_idx {
                        eng.fast_code[p1] = fpack(FOP_LOAD_I32_IDX, dst, b1, c1, 0);
                        last_load = -2;
                        fused_idx = true;
                    }
                    if fused_idx { continue; }
                }
            }
            if op == 0x28 || op == 0x2A {
                // Keep every instruction as a valid branch target. The high
                // bits of c on the first load count adjacent extra words.
                let at = eng.fast_code.len;
                if at == last_load+1 && at-first_load < 2048 && ins.u64_val > last_offset &&
                    ins.u64_val-last_offset == 4 && ((eng.fast_code[last_load] >> 20) & 4095) == (ar as u64) &&
                    ((eng.fast_code[last_load] >> 8) & 4095) != (ar as u64) {
                    eng.fast_code[first_load] += (2 as u64) << 32;
                } else { first_load = at; }
                last_load = at;
                last_offset = ins.u64_val;
                eng.fast_code.push(fpack(FOP_LOAD_I32_MEM0, dst, ar, has_off, off_ci));
            } else if op == 0x29 || op == 0x2B {
                eng.fast_code.push(fpack(FOP_LOAD_I64_MEM0, dst, ar, has_off, off_ci));
            } else {
                let sub = (op - 0x2C) as i64;
                eng.fast_code.push(fpack(FOP_LOAD_SUB_MEM0, dst, ar, sub | (has_off << 4), off_ci));
            }
        } else if op >= 0x36 && op <= 0x3E {
            uses_memory = true;
            // Memory 0 stores
            if ins.b != 0 { ok_all = false; break; }
            let vv = vstack.pop();
            let av = vstack.pop();
            let vr = fast_materialize(eng, vv, next_temp, max_regs);
            let ar = fast_materialize(eng, av, next_temp, max_regs);
            let has_off: i64 = if ins.u64_val != 0 { 1 } else { 0 };
            let off_ci: i64 = if has_off != 0 { fast_add_const(eng, ins.u64_val) } else { 0 };
            if op == 0x36 || op == 0x38 {
                let at = eng.fast_code.len;
                if at == last_store+1 && at-first_store < 2048 && ins.u64_val > last_store_off &&
                    ins.u64_val-last_store_off == 4 && ((eng.fast_code[last_store] >> 8) & 4095) == (ar as u64) {
                    eng.fast_code[first_store] += (2 as u64) << 32;
                } else { first_store = at; }
                last_store = at;
                last_store_off = ins.u64_val;
                eng.fast_code.push(fpack(FOP_STORE_I32_MEM0, ar, vr, has_off, off_ci));
            } else if op == 0x37 || op == 0x39 {
                eng.fast_code.push(fpack(FOP_STORE_I64_MEM0, ar, vr, has_off, off_ci));
            } else {
                var sub: i64 = 0;
                if op == 0x3B || op == 0x3D { sub = 1; }
                else if op == 0x3E { sub = 2; }
                eng.fast_code.push(fpack(FOP_STORE_SUB_MEM0, ar, vr, sub | (has_off << 4), off_ci));
            }
            if vstack.len == blocks[cur_b].stack_base {
                next_temp = blocks[cur_b].temp_base;
            }
            ip += 1;
        } else if op >= 0x45 && op <= 0x5A {
            // Integer comparisons — fuse with immediately following `br_if` or `if`
            let is64 = op >= 0x50;
            let sub: i64 = if is64 { (op - 0x50) as i64 } else { (op - 0x45) as i64 };
            // sub: 0=eqz, 1=eq, 2=ne, 3=lt_s, 4=lt_u, 5=gt_s, 6=gt_u, 7=le_s, 8=le_u, 9=ge_s, 10=ge_u
            if sub == 0 {
                let lv = vstack.pop();
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                if !is64 && ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x0D {
                    let tidx_b = cur_b - (eng.pool.insns[ip + 1].a as i64);
                    if blocks[tidx_b].opcode == 0x03 || blocks[tidx_b].arity == 0 {
                        fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_Z_NZ, lr, 1, 0);
                        if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                        ip += 2;
                        continue;
                    }
                }
                if !is64 && vstack.len == 0 && ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x04 && eng.pool.insns[ip + 1].imm_kind != wdec::IMM_BLOCK_TYPE {
                    let bt = eng.pool.insns[ip + 1].u64_val as! i64;
                    if bt == -64 || (bt >= -4 && bt <= -1) {
                        let arity: i64 = if bt == -64 { 0 } else { 1 };
                        let else_fx = eng.fast_code.len;
                        eng.fast_code.push(fpack(FOP_BR_IF_Z_NZ, lr, 0, 0, 0));
                        var res_r: i64 = -1;
                        if arity == 1 {
                            res_r = next_temp; next_temp += 1; if next_temp > max_regs { max_regs = next_temp; }
                        }
                        blocks.push(LowerBlock {
                            opcode: 0x04,
                            arity: arity,
                            res_reg: res_r,
                            stack_base: vstack.len,
                            temp_base: next_temp,
                            start_ip: eng.fast_code.len,
                            else_fixup: else_fx,
                            ..
                        });
                        bb_start = eng.fast_code.len;
                        last_load = -2;
                        last_store = -2;
                        ip += 2;
                        continue;
                    }
                }
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                eng.fast_code.push(fpack(if is64 { FOP_CMP_I64 } else { FOP_CMP_I32 }, dst, lr, 0, 0));
            } else {
                let rv = vstack.pop();
                let lv = vstack.pop();

                // Check fused cmp + br_if (0-arity target, both loops and forward exits)
                if ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x0D {
                    let br_ins = eng.pool.insns[ip + 1];
                    let tidx_b = cur_b - (br_ins.a as i64);
                    let target = blocks[tidx_b];
                    let is_loop = target.opcode == 0x03;
                    if is_loop || target.arity == 0 {
                        let lr = fast_materialize(eng, lv, next_temp, max_regs);
                        let tgt_ip = if is_loop { target.start_ip } else { 0 };
                        var fused = false;
                        if !is64 && sub == 3 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_S_I32_IMM, lr, 0, (rv.imm as! i32) as i64);
                            fused = true;
                        } else if !is64 && sub == 9 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_S_I32_IMM, lr, 1, (rv.imm as! i32) as i64);
                            fused = true;
                        } else if is_loop && sub == 4 && rv.kind == VK_CONST {
                            let ci = fast_add_const(eng, rv.imm);
                            if ci < 4096 {
                                // Fold a counter update only within the same basic block.
                                // The intervening get and const must not emit code.
                                let prev = eng.fast_code.len - 1;
                                if prev >= target.start_ip && ip >= ins_start + 4
                                    && eng.pool.insns[ip - 4].opcode == (if is64 { 0x7C } else { 0x6A })
                                    && eng.pool.insns[ip - 3].opcode == 0x21
                                    && eng.pool.insns[ip - 2].opcode == 0x20
                                    && eng.pool.insns[ip - 2].a == eng.pool.insns[ip - 3].a
                                    && eng.pool.insns[ip - 1].opcode == (if is64 { 0x42 } else { 0x41 }) {
                                    let w = eng.fast_code[prev];
                                    let step = s20_of(w >> 44);
                                    if (w as! u8) == (if is64 { FOP_ADD_I64_IMM } else { FOP_ADD_I32_IMM })
                                        && ((w >> 8) & 4095) == (lr as u64)
                                        && ((w >> 20) & 4095) == (lr as u64) && fits_s12(step) {
                                        eng.fast_code[prev] = fpack(if is64 { FOP_STEP64 } else { FOP_STEP32 }, lr, ci, step, tgt_ip);
                                        // Fuse 2-op self-loops into single super-instructions
                                        if prev == tgt_ip + 1 && prev == eng.fast_code.len - 1 {
                                            let w0 = eng.fast_code[tgt_ip];
                                            let op0 = (w0 & 0xFF) as! u8;
                                            let a0 = ((w0 >> 8) & 0xFFF) as i64;
                                            let b0 = ((w0 >> 20) & 0xFFF) as i64;
                                            let c0 = ((w0 >> 32) & 0xFFF) as i64;
                                            if is64 && op0 == FOP_ADD_I64 && a0 != lr && ci <= 0xFFF
                                                && ((b0 == a0 && c0 == lr) || (c0 == a0 && b0 == lr)) {
                                                eng.fast_code[tgt_ip] = fpack(FOP_ACC_STEP64, a0, lr, ci, step);
                                                let _ = eng.fast_code.pop();
                                            } else if !is64 && step == 4 && ci <= 0xFFFFF && (op0 == FOP_MEM_FUSED_I32 && (w0 >> 44) == 0)
                                                && a0 == lr && ((c0 == lr && b0 != lr) || (b0 == lr && c0 != lr)) {
                                                let other = if c0 == lr { b0 } else { c0 };
                                                eng.fast_code[tgt_ip] = fpack(FOP_MEM_STEP32, lr, other, 0, ci);
                                                let _ = eng.fast_code.pop();
                                            } else if !is64 && step == 4 && ci <= 0xFFFFF && (op0 == FOP_MEM_FUSED_I32 && (w0 >> 44) == 1)
                                                && a0 == c0 && b0 == lr && a0 != lr {
                                                eng.fast_code[tgt_ip] = fpack(FOP_MEM_STEP32, a0, lr, 1, ci);
                                                let _ = eng.fast_code.pop();
                                            }
                                        }
                                        fused = true;
                                    }
                                }
                                if !fused {
                                    eng.fast_code.push(fpack(if is64 { FOP_BR_IF_I64 } else { FOP_BR_IF_LT_U_I32_CONST }, lr, ci, 0, tgt_ip));
                                    fused = true;
                                }
                            } else {
                                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                                if is64 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, lr, rr, 2); }
                                else { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_U_I32, lr, rr, 0); }
                                fused = true;
                            }
                        } else if sub == 4 && rv.kind == VK_CONST {
                            let ci = fast_add_const(eng, rv.imm);
                            if ci < 4096 {
                                fast_edge_ex(eng, blocks[tidx_b], if is64 { FOP_BR_IF_I64 } else { FOP_BR_IF_LT_U_I32_CONST }, lr, ci, 0);
                            } else {
                                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                                if is64 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, lr, rr, 2); }
                                else { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_U_I32, lr, rr, 0); }
                            }
                            fused = true;
                        } else if is64 && sub == 3 && rv.kind == VK_CONST {
                            let ci = fast_add_const(eng, rv.imm);
                            if ci < 4096 {
                                fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, lr, ci, 1);
                                fused = true;
                            }
                        } else if !is64 {
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            if sub == 1 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_EQ_I32, lr, rr, 0); }
                            else if sub == 2 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_EQ_I32, lr, rr, 1); }
                            else if sub == 3 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_S_I32, lr, rr, 0); }
                            else if sub == 4 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_U_I32, lr, rr, 0); }
                            else if sub == 5 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_S_I32, rr, lr, 0); }
                            else if sub == 6 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_U_I32, rr, lr, 0); }
                            else if sub == 7 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_S_I32, rr, lr, 1); }
                            else if sub == 8 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_U_I32, rr, lr, 1); }
                            else if sub == 9 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_S_I32, lr, rr, 1); }
                            else { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_U_I32, lr, rr, 1); }
                            fused = true;
                        } else if is64 && (sub == 4 || sub == 6 || sub == 8 || sub == 10) {
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            if sub == 4 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, lr, rr, 2); }
                            else if sub == 6 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, rr, lr, 2); }
                            else if sub == 8 { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, rr, lr, 3); }
                            else { fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_I64, lr, rr, 3); }
                            fused = true;
                        }
                        if fused {
                            if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                            ip += 2;
                            continue;
                        }
                    }
                }

                // Check fused cmp + `if` (inverted branch to else!)
                if vstack.len == 0 && ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x04 && eng.pool.insns[ip + 1].imm_kind != wdec::IMM_BLOCK_TYPE {
                    let if_ins = eng.pool.insns[ip + 1];
                    let bt = if_ins.u64_val as! i64;
                    if bt == -64 || (bt >= -4 && bt <= -1) {
                        let arity: i64 = if bt == -64 { 0 } else { 1 };
                        var else_fx: i64 = -1;
                        if !is64 && sub == 3 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            // if (lr <s imm) -> jump to else if lr >=s imm
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            eng.fast_code.push(fpack(FOP_BR_IF_S_I32_IMM, lr, 1, (rv.imm as! i32) as i64, 0));
                        } else if !is64 && sub == 9 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            eng.fast_code.push(fpack(FOP_BR_IF_S_I32_IMM, lr, 0, (rv.imm as! i32) as i64, 0));
                        } else if !is64 {
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            if sub == 1 { eng.fast_code.push(fpack(FOP_BR_IF_EQ_I32, lr, rr, 1, 0)); }
                            else if sub == 2 { eng.fast_code.push(fpack(FOP_BR_IF_EQ_I32, lr, rr, 0, 0)); }
                            else if sub == 3 { eng.fast_code.push(fpack(FOP_BR_IF_S_I32, lr, rr, 1, 0)); }
                            else if sub == 4 { eng.fast_code.push(fpack(FOP_BR_IF_U_I32, lr, rr, 1, 0)); }
                            else if sub == 5 { eng.fast_code.push(fpack(FOP_BR_IF_S_I32, rr, lr, 1, 0)); }
                            else if sub == 6 { eng.fast_code.push(fpack(FOP_BR_IF_U_I32, rr, lr, 1, 0)); }
                            else if sub == 7 { eng.fast_code.push(fpack(FOP_BR_IF_S_I32, rr, lr, 0, 0)); }
                            else if sub == 8 { eng.fast_code.push(fpack(FOP_BR_IF_U_I32, rr, lr, 0, 0)); }
                            else if sub == 9 { eng.fast_code.push(fpack(FOP_BR_IF_S_I32, lr, rr, 0, 0)); }
                            else { eng.fast_code.push(fpack(FOP_BR_IF_U_I32, lr, rr, 0, 0)); }
                        }
                        if else_fx >= 0 {
                            var res_r: i64 = -1;
                            if arity == 1 {
                                res_r = next_temp; next_temp += 1; if next_temp > max_regs { max_regs = next_temp; }
                            }
                            blocks.push(LowerBlock {
                                opcode: 0x04,
                                arity: arity,
                                res_reg: res_r,
                                stack_base: vstack.len,
                                temp_base: next_temp,
                                start_ip: eng.fast_code.len,
                                else_fixup: else_fx,
                                ..
                            });
                            bb_start = eng.fast_code.len;
                            last_load = -2;
                            last_store = -2;
                            ip += 2;
                            continue;
                        }
                    }
                }

                // General comparison
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                eng.fast_code.push(fpack(if is64 { FOP_CMP_I64 } else { FOP_CMP_I32 }, dst, lr, rr, sub));
            }
        } else if op >= 0x5B && op <= 0x66 {
            // Floating-point comparisons — fuse with immediately following `br_if` or `if`
            let is64 = op >= 0x61;
            let sub: i64 = if is64 { (op - 0x61) as i64 } else { (op - 0x5B) as i64 };
            let rv = vstack.pop();
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let rr = fast_materialize(eng, rv, next_temp, max_regs);
            if ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x0D {
                let tidx_b = cur_b - (eng.pool.insns[ip + 1].a as i64);
                if blocks[tidx_b].opcode == 0x03 || blocks[tidx_b].arity == 0 {
                    fast_edge_ex(eng, blocks[tidx_b], FOP_BR_IF_F, lr, rr, sub | (if is64 { 16 } else { 0 }));
                    if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                    ip += 2;
                    continue;
                }
            }
            if ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x04 && eng.pool.insns[ip + 1].imm_kind != wdec::IMM_BLOCK_TYPE {
                let bt = eng.pool.insns[ip + 1].u64_val as! i64;
                if bt == -64 || (bt >= -4 && bt <= -1) {
                    if needs_control {
                        eng.fast_code.push(fpack(FOP_CONTROL,0,0,0,g_bi));
                        needs_control = false;
                    }
                    let arity: i64 = if bt == -64 { 0 } else { 1 };
                    for vi in vstack.len {
                        if vstack[vi].kind == VK_LOCAL {
                            let t = next_temp;
                            next_temp += 1;
                            if next_temp > max_regs { max_regs = next_temp; }
                            eng.fast_code.push(fpack(if vstack[vi].is_v128 { FOP_V_MOV } else { FOP_MOV }, t, vstack[vi].reg, 0, 0));
                            vstack[vi].kind = VK_TEMP;
                            vstack[vi].reg = t;
                        }
                    }
                    let else_fx = eng.fast_code.len;
                    eng.fast_code.push(fpack(FOP_BR_IF_F, lr, rr, sub | 8 | (if is64 { 16 } else { 0 }), 0));
                    var res_r: i64 = -1;
                    if arity == 1 {
                        res_r = next_temp; next_temp += 1; if next_temp > max_regs { max_regs = next_temp; }
                    }
                    blocks.push(LowerBlock {
                        opcode: 0x04,
                        arity: arity,
                        res_reg: res_r,
                        stack_base: vstack.len,
                        temp_base: next_temp,
                        start_ip: eng.fast_code.len,
                        else_fixup: else_fx,
                        ..
                    });
                    bb_start = eng.fast_code.len;
                    last_load = -2;
                    last_store = -2;
                    ip += 2;
                    continue;
                }
            }
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            if is64 { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, rr, 30 + sub)); } else { eng.fast_code.push(fpack(FOP_CMP_F32, dst, lr, rr, sub)); }
        } else if op >= 0x8B && op <= 0x98 {
            if op <= 0x91 {
                let lv = vstack.pop();
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                if op == 0x8B { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, 0, 8)); }
                else if op == 0x8C { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, 0, 9)); }
                else if op == 0x91 { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, 0, 10)); }
                else { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, 0, (op - 0x8D) as i64)); }
            } else {
                let rv = vstack.pop();
                let lv = vstack.pop();
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                if op == 0x92 { eng.fast_code.push(fpack(FOP_F32_ADD, dst, lr, rr, 0)); }
                else if op == 0x93 { eng.fast_code.push(fpack(FOP_F32_SUB, dst, lr, rr, 0)); }
                else if op == 0x94 { eng.fast_code.push(fpack(FOP_F32_MUL, dst, lr, rr, 0)); }
                else if op == 0x95 { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, rr, 7)); }
                else { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, rr, 4 + ((op - 0x96) as i64))); }
            }
        } else if op >= 0x99 && op <= 0xA6 {
            if op <= 0x9F {
                let lv = vstack.pop();
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, 0, 16 + ((op - 0x99) as i64)));
            } else {
                let rv = vstack.pop();
                let lv = vstack.pop();
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
                if op >= 0xA0 && op <= 0xA3 { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, rr, 26 + ((op - 0xA0) as i64))); }
                else { eng.fast_code.push(fpack(FOP_FLOAT_MISC, dst, lr, rr, 23 + ((op - 0xA4) as i64))); }
            }
        } else if (op >= 0xA8 && op <= 0xAB) || (op >= 0xAE && op <= 0xBF) {
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            if op == 0xBC || op == 0xBE {
                eng.fast_code.push(fpack(FOP_CONV, dst, lr, 0, 0));
            } else if op == 0xBD || op == 0xBF {
                if dst != lr { eng.fast_code.push(fpack(FOP_MOV, dst, lr, 0, 0)); }
            } else {
                var sub: i64 = 0;
                if op <= 0xAB { sub = (op - 0xA8) as i64; }
                else if op <= 0xB1 { sub = 4 + ((op - 0xAE) as i64); }
                else { sub = 8 + ((op - 0xB2) as i64); }
                eng.fast_code.push(fpack(FOP_CONV, dst, lr, 0, 8 + sub));
            }
        } else if (op >= 0x6A && op <= 0x78) || (op >= 0x7C && op <= 0x8A) {
            // Integer binary ops (with immediate fusion & destination steering!)
            let is64 = op >= 0x7C;
            let k: i64 = if is64 { (op - 0x7C) as i64 } else { (op - 0x6A) as i64 };
            // k: 0=add, 1=sub, 2=mul, 3=div_s, 4=div_u, 5=rem_s, 6=rem_u, 7=and, 8=or, 9=xor, 10=shl, 11=shr_s, 12=shr_u, 13=rotl, 14=rotr
            let rv = vstack.pop();
            let lv = vstack.pop();

            // Peephole: `i32.add` immediately followed by `i32.store` (offset 0)
            if !is64 && k == 0 && vstack.len > blocks[cur_b].stack_base
                && ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x36
                && eng.pool.insns[ip + 1].b == 0 && eng.pool.insns[ip + 1].u64_val == 0 {
                let av = vstack.pop();
                let ar = fast_materialize(eng, av, next_temp, max_regs);
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                uses_memory = true;
                eng.fast_code.push(fpack(FOP_MEM_FUSED_I32, ar, rr, lr, 0));
                if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                ip += 2;
                continue;
            }

            let sv: i64 = if is64 { rv.imm as! i64 } else { (rv.imm as! i32) as i64 };
            let add_sv: i64 = if k == 1 { -sv } else { sv };
            let immediate = rv.kind == VK_CONST && (
                (k == 0 && fits_s20(sv)) ||
                (k == 1 && sv != (-9223372036854775807 - 1) && fits_s20(add_sv)) ||
                (!is64 && k == 7 && fits_s20(sv)) ||
                (!is64 && (k == 10 || k == 12))
            );
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let rr = if immediate { 0 } else { fast_materialize(eng, rv, next_temp, max_regs) };
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            if immediate {
                if k == 0 || k == 1 {
                    eng.fast_code.push(fpack(if is64 { FOP_ADD_I64_IMM } else { FOP_ADD_I32_IMM }, dst, lr, 0, add_sv));
                } else if k == 7 {
                    eng.fast_code.push(fpack(FOP_AND_I32_IMM, dst, lr, 0, sv));
                } else if k == 10 {
                    eng.fast_code.push(fpack(FOP_SHL_I32_IMM, dst, lr, 0, sv & 31));
                } else {
                    eng.fast_code.push(fpack(FOP_SHR_U_I32_IMM, dst, lr, 0, sv & 31));
                }
            } else if is64 {
                if k == 0 { eng.fast_code.push(fpack(FOP_ADD_I64, dst, lr, rr, 0)); }
                else if k == 1 { eng.fast_code.push(fpack(FOP_ALU_I64, dst, lr, rr, 5)); }
                else if k == 2 { eng.fast_code.push(fpack(FOP_ALU_I64, dst, lr, rr, 6)); }
                else if k >= 3 && k <= 6 { eng.fast_code.push(fpack(FOP_ALU_I64, dst, lr, rr, 13 + (k - 3))); }
                else if k >= 7 && k <= 12 { eng.fast_code.push(fpack(FOP_ALU_I64, dst, lr, rr, 7 + (k - 7))); }
                else if k == 13 { eng.fast_code.push(fpack(FOP_ALU_I64, dst, lr, rr, 3)); }
                else { eng.fast_code.push(fpack(FOP_ALU_I64, dst, lr, rr, 4)); }
            } else {
                if k == 0 { eng.fast_code.push(fpack(FOP_ADD_I32, dst, lr, rr, 0)); }
                else if k == 1 { eng.fast_code.push(fpack(FOP_SUB_I32, dst, lr, rr, 0)); }
                else if k == 2 { eng.fast_code.push(fpack(FOP_MUL_I32, dst, lr, rr, 0)); }
                else if k >= 3 && k <= 6 { eng.fast_code.push(fpack(FOP_DIV_REM_I32, dst, lr, rr, k - 3)); }
                else if k == 7 { eng.fast_code.push(fpack(FOP_AND_I32, dst, lr, rr, 0)); }
                else if k == 8 { eng.fast_code.push(fpack(FOP_OR_I32, dst, lr, rr, 0)); }
                else if k == 10 { eng.fast_code.push(fpack(FOP_SHL_I32, dst, lr, rr, 0)); }
                else if k == 12 { eng.fast_code.push(fpack(FOP_SHR_U_I32, dst, lr, rr, 0)); }
                else if k <= 12 { eng.fast_code.push(fpack(FOP_BIT_I32, dst, lr, rr, 5 + (k - 7))); }
                else if k == 13 { eng.fast_code.push(fpack(FOP_BIT_I32, dst, lr, rr, 3)); }
                else { eng.fast_code.push(fpack(FOP_BIT_I32, dst, lr, rr, 4)); }
            }
        } else if op == 0x67 || op == 0x68 || op == 0x69 || op == 0x79 || op == 0x7A || op == 0x7B {
            let is64 = op >= 0x79;
            let sub: i64 = if is64 { (op - 0x79) as i64 } else { (op - 0x67) as i64 };
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            eng.fast_code.push(fpack(if is64 { FOP_ALU_I64 } else { FOP_BIT_I32 }, dst, lr, 0, sub));
        } else if op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xC0 && op <= 0xC4) {
            // Integer conversions & sign extensions
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack);
            var sub: i64 = 0;
            if op == 0xA7 { sub = 0; }      // i32.wrap_i64
            else if op == 0xAC { sub = 1; } // i64.extend_i32_s
            else if op == 0xAD { sub = 2; } // i64.extend_i32_u
            else if op == 0xC0 { sub = 3; } // i32.extend8_s
            else if op == 0xC1 { sub = 4; } // i32.extend16_s
            else if op == 0xC2 { sub = 5; } // i64.extend8_s
            else if op == 0xC3 { sub = 6; } // i64.extend16_s
            else { sub = 7; }               // i64.extend32_s
            eng.fast_code.push(fpack(FOP_CONV, dst, lr, 0, sub));
        } else if (op >> 8) == 0xfd {
            has_v128 = true;
            let sub = op & 255;
            if sub == 12 {
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,true);
                if dst + VHI > FAST_MAX_REGS { ok_all = false; break; }
                let lo = fast_add_const(eng,ins.u64_val);
                let hi = fast_add_const(eng,ins.u64_val2);
                eng.fast_code.push(fpack(FOP_CONST_POOL,dst,0,0,lo));
                eng.fast_code.push(fpack(FOP_CONST_POOL,dst+VHI,0,0,hi));
            } else if sub == 0 || sub == 9 || sub == 11 || sub == 92 {
                if ins.b != 0 { ok_all = false; break; }
                uses_memory = true;
                var src: i64 = 0;
                if sub == 11 { src = vstack.pop().reg; }
                let base = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                let offset = fast_add_const(eng,ins.u64_val);
                if sub == 11 {
                    ip += 1;
                    if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                } else {
                    src = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,true);
                }
                eng.fast_code.push(fpack(FOP_VEC_MEM,src,base,sub,offset));
            } else if sub == 13 {
                if ip > 0xfffff { ok_all = false; break; }
                let pc = ip;
                let rhs = vstack.pop().reg;
                let lhs = vstack.pop().reg;
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,true);
                var packed: i64 = 0;
                var word_shuf = true;
                for k in 4 {
                    let s0 = v128_get_u8(ins.u64_val, ins.u64_val2, k * 4);
                    if (s0 & 3) != 0 || v128_get_u8(ins.u64_val, ins.u64_val2, k * 4 + 1) != s0 + 1
                        || v128_get_u8(ins.u64_val, ins.u64_val2, k * 4 + 2) != s0 + 2
                        || v128_get_u8(ins.u64_val, ins.u64_val2, k * 4 + 3) != s0 + 3 {
                        word_shuf = false;
                        break;
                    }
                    packed |= ((s0 >> 2) as i64) << (k * 3);
                }
                if word_shuf {
                    eng.fast_code.push(fpack(FOP_V_SELECT,dst | 2048,lhs,rhs,packed));
                } else {
                    eng.fast_code.push(fpack(FOP_SHUFFLE,dst,lhs,rhs,pc));
                }
            } else if sub == 28 || sub == 32 {
                // i32x4.replace_lane / f32x4.replace_lane
                let val_r = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                let vec_r = vstack.pop().reg;
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,true);
                eng.fast_code.push(fpack(FOP_V_MOV,dst | 2048,vec_r,val_r,ins.a as i64));
            } else if sub == 82 {
                // v128.bitselect(v1, v2, mask)
                let mask_r = vstack.pop().reg;
                let v2_r = vstack.pop().reg;
                let v1_r = vstack.pop().reg;
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,true);
                eng.fast_code.push(fpack(FOP_V_SELECT,dst,v1_r,v2_r,mask_r));
            } else {
                // Leave other lane loads/stores and non-32-bit lane ops to normal dispatch.
                let splat = sub == 17 || sub == 19;
                let extract32 = sub == 27 || sub == 31;
                if (sub < 35 && !extract32 && !splat) || (sub >= 84 && sub <= 93) {
                    ok_all = false;
                    break;
                }
                if (sub == 173 || sub == 205) && vstack[vstack.len - 1].kind == VK_CONST {
                    let sh = vstack.pop().imm as i64;
                    let lhs = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                    let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,true);
                    if sub == 173 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,sh & 31,8)); }
                    else { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,sh & 63,9)); }
                } else {
                    var rhs: i64 = 0;
                    let is_red = vec_reduction(sub);
                    let res_v = !extract32 && !is_red;
                    if extract32 { rhs = ins.a as i64; }
                    else if !splat && !wdec::simd_unary(op) && !is_red {
                        rhs = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                    }
                    let lhs = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                    let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs,peak_stack,res_v);
                    if sub == 174 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,0)); }
                    else if sub == 177 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,1)); }
                    else if sub == 181 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,2)); }
                    else if sub == 55 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,3)); }
                    else if sub == 78 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,4)); }
                    else if sub == 206 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,5)); }
                    else if sub == 222 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,6)); }
                    else if sub == 223 { eng.fast_code.push(fpack(FOP_V_I_BIN,dst,lhs,rhs,7)); }
                    else if sub == 201 { eng.fast_code.push(fpack(FOP_V_MOV,dst,lhs,0,1)); }
                    else if sub == 202 { eng.fast_code.push(fpack(FOP_V_MOV,dst,lhs,0,2)); }
                    else if sub >= 228 && sub <= 231 { eng.fast_code.push(fpack(FOP_V_F32X4_BIN,dst,lhs,rhs,(sub - 228) as i64)); }
                    else if sub >= 65 && sub <= 70 { eng.fast_code.push(fpack(FOP_V_F32X4_BIN,dst,lhs,rhs,4 + ((sub - 65) as i64))); }
                    else if extract32 { eng.fast_code.push(fpack(FOP_VEC,dst,lhs,rhs,27)); }
                    else { eng.fast_code.push(fpack(FOP_VEC,dst,lhs,rhs,sub)); }
                }
            }
        } else {
            // Unsupported op (GC, exceptions, table mutation, etc.) -> fall back cleanly
            ok_all = false;
            break;
        }
    }

    // Bound the extra scratch space per active frame, even for long sequences of temporaries.
    if !ok_all || blocks.len != 0 || eng.fast_consts.len > 1000000 || max_regs > FAST_MAX_REGS || (has_v128 && max_regs > 1790) {
        eng.fast_code.resize(code_start, 0);
        return -1,0,0,false,false,false;
    }

    return max_regs,peak_stack,peak_labels,uses_memory,has_v128,fn_needs_zero;
}

// A caller inherits memory binding, deferral, and worst-case stack/label
// bounds across direct calls. Propagate monotonic bounds through cycles and
// compute exact acyclic tree bounds with Kahn topological order.
fn inherit_fast_requirements(eng: Engine&, cp: CallPatch) -> bool {
    let caller = cp.caller_idx;
    let callee = cp.callee_body_idx;
    var changed = false;
    if eng.fast_fns[callee].uses_memory && !eng.fast_fns[caller].uses_memory {
        eng.fast_fns[caller].uses_memory = true;
        changed = true;
    }
    if eng.fast_fns[callee].may_defer && !eng.fast_fns[caller].may_defer {
        eng.fast_fns[caller].may_defer = true;
        changed = true;
    }
    let es = max(cp.live_stack, eng.fast_fns[callee].bounds[FB_EDGE_STACK]);
    if es > eng.fast_fns[caller].bounds[FB_EDGE_STACK] {
        eng.fast_fns[caller].bounds[FB_EDGE_STACK] = es;
        changed = true;
    }
    if eng.fast_fns[callee].bounds[FB_NODE_STACK] > eng.fast_fns[caller].bounds[FB_NODE_STACK] {
        eng.fast_fns[caller].bounds[FB_NODE_STACK] = eng.fast_fns[callee].bounds[FB_NODE_STACK];
        changed = true;
    }
    let el = max(cp.live_labels, eng.fast_fns[callee].bounds[FB_EDGE_LABELS]);
    if el > eng.fast_fns[caller].bounds[FB_EDGE_LABELS] {
        eng.fast_fns[caller].bounds[FB_EDGE_LABELS] = el;
        changed = true;
    }
    if eng.fast_fns[callee].bounds[FB_NODE_LABELS] > eng.fast_fns[caller].bounds[FB_NODE_LABELS] {
        eng.fast_fns[caller].bounds[FB_NODE_LABELS] = eng.fast_fns[callee].bounds[FB_NODE_LABELS];
        changed = true;
    }
    return changed;
}

fn fast_cap_add(a: i64, b: i64, cap: i64) -> i64 {
    if b >= cap - a { return cap; }
    return a + b;
}

fn fast_dependencies(eng: Engine&, order_start: i64, patches: const CallPatch[:]) {
    if patches.len == 0 { return; }
    var heads = dictionary<u64,i64> {};
    var prev: i64[>..] = [];
    for cp,i in patches {
        let key = cp.callee_body_idx as u64;
        let old = heads.get(key);
        prev.push(if old { old } else { -1 });
        let _ = heads.insert(key,i);
    }
    var work: i64[>..] = [];
    for cp in patches {
        if inherit_fast_requirements(eng,cp) { work.push(cp.caller_idx); }
    }
    while work.len > 0 {
        let head = heads.get(work.pop() as u64);
        if !head { continue; }
        var edge: i64 = head;
        while edge >= 0 {
            let cp = patches[edge];
            if inherit_fast_requirements(eng,cp) { work.push(cp.caller_idx); }
            edge = prev[edge];
        }
    }

    let k = eng.fast_body_order.len - order_start;
    if k <= 0 { return; }
    let stack_lim = eng.config.limits.max_stack_height;
    let stack_cap = if stack_lim < 9223372036854775807 { stack_lim + 1 } else { stack_lim };
    let label_lim = control_label_limit(eng.config.limits);
    let label_cap = if label_lim < 9223372036854775807 { label_lim + 1 } else { label_lim };

    var batch_idx = dictionary<u64,i64> {};
    var out_deg: i64[>..] = [];
    out_deg.resize(k, 0);
    for i in 0..k {
        let _ = batch_idx.insert(eng.fast_body_order[order_start + i] as u64, i);
    }
    for cp in patches {
        let caller_local = batch_idx.get(cp.caller_idx as u64);
        if !caller_local { continue; }
        let callee_local = batch_idx.get(cp.callee_body_idx as u64);
        if callee_local {
            out_deg[caller_local] += 1;
        } else {
            let ts = fast_cap_add(cp.live_stack, eng.fast_fns[cp.callee_body_idx].bounds[FB_TREE_STACK], stack_cap);
            if ts > eng.fast_fns[cp.caller_idx].bounds[FB_TREE_STACK] { eng.fast_fns[cp.caller_idx].bounds[FB_TREE_STACK] = ts; }
            let tl = fast_cap_add(cp.live_labels, eng.fast_fns[cp.callee_body_idx].bounds[FB_TREE_LABELS], label_cap);
            if tl > eng.fast_fns[cp.caller_idx].bounds[FB_TREE_LABELS] { eng.fast_fns[cp.caller_idx].bounds[FB_TREE_LABELS] = tl; }
        }
    }
    var ready: i64[>..] = [];
    for i in 0..k {
        if out_deg[i] == 0 { ready.push(i); }
    }
    while ready.len > 0 {
        let v = eng.fast_body_order[order_start + ready.pop()];
        let v_ts = eng.fast_fns[v].bounds[FB_TREE_STACK];
        let v_tl = eng.fast_fns[v].bounds[FB_TREE_LABELS];
        let head = heads.get(v as u64);
        if !head { continue; }
        var edge: i64 = head;
        while edge >= 0 {
            let cp = patches[edge];
            let u_local = batch_idx.get(cp.caller_idx as u64);
            if u_local {
                let ts = fast_cap_add(cp.live_stack, v_ts, stack_cap);
                if ts > eng.fast_fns[cp.caller_idx].bounds[FB_TREE_STACK] { eng.fast_fns[cp.caller_idx].bounds[FB_TREE_STACK] = ts; }
                let tl = fast_cap_add(cp.live_labels, v_tl, label_cap);
                if tl > eng.fast_fns[cp.caller_idx].bounds[FB_TREE_LABELS] { eng.fast_fns[cp.caller_idx].bounds[FB_TREE_LABELS] = tl; }
                out_deg[u_local] -= 1;
                if out_deg[u_local] == 0 { ready.push(u_local); }
            }
            edge = prev[edge];
        }
    }
    for i in 0..k {
        if out_deg[i] > 0 {
            let bi = eng.fast_body_order[order_start + i];
            eng.fast_fns[bi].bounds[FB_TREE_STACK] = stack_cap;
            eng.fast_fns[bi].bounds[FB_TREE_LABELS] = label_cap;
        }
    }
}

// A memory-independent wrapper may have a conditional call into code
// we cannot lower. If the branch reaches that call, the dispatcher can
// restart the wrapper from the original arguments. Require a single call,
// no indirect calls, no backward edge and no guest-visible writes before it.
fn fast_can_defer_call(eng: const Engine&, bi: i64) -> bool {
    if eng.fast_fns[bi].uses_memory { return false; }
    let body = eng.pool.bodies[bi];
    var conditional = false;
    var seen = false;
    for ip in body.insns_start..body.insns_start+body.insns_len {
        let op = eng.pool.insns[ip].opcode;
        if op == 0x03 || op == 0x11 || (!seen && op == 0x24) { return false; }
        if op == 0x04 || op == 0x0D || op == 0x0E { conditional = true; }
        if op == 0x10 {
            if seen || !conditional { return false; }
            seen = true;
        }
    }
    return seen;
}

// Use the patch list as a work queue. A cycle reaches an already lowered
// body. If any target is unsupported, roll back the batch except for a
// guarded entry that can run independently. Published entries stay valid.
fn fast_compile_reachable(eng: Engine&, mod_id: i64, root_idx: i64) {
    let me = eng.modules[mod_id];
    if eng.fast_fns[root_idx].entry != -1 { return; }
    let code_start = eng.fast_code.len;
    let order_start = eng.fast_body_order.len;
    var call_patches: CallPatch[>..] = [];
    var root_end = code_start;
    var current = root_idx;
    var cursor: i64 = 0;
    while true {
        let edges = call_patches.len;
        let compiled = current <= 0xFFFFF && fast_compile_body(eng,mod_id,current-me.bodies_start,call_patches);
        if !compiled && cursor > 0 && fast_can_defer_call(eng,call_patches[cursor-1].caller_idx) {
            // The wrapper may be encountered for the first time through
            // this graph. Drop only the failed body's tentative additions
            // and replace its incoming call with a guarded exit.
            call_patches.resize(edges,CallPatch {});
            cursor -= 1;
            let edge = call_patches[cursor];
            eng.fast_fns[edge.caller_idx].may_defer = true;
            eng.fast_code[edge.code_idx] = fpack(FOP_DEFER_CALL,0,0,0,0);
            let last = call_patches.pop();
            if cursor < call_patches.len { call_patches[cursor] = last; }
        } else if !compiled && cursor > 0 && call_patches[cursor-1].resume_at >= 0 {
            // Leave the caller compiled and run only the uncompiled callee
            // in the general interpreter, resuming the caller on return.
            call_patches.resize(edges,CallPatch {});
            cursor -= 1;
            let edge = call_patches[cursor];
            eng.fast_fns[edge.caller_idx].may_defer = true;
            let _ = eng.fast_calls.insert((edge.code_idx+1) as u64,edge.resume_at);
            eng.fast_code[edge.code_idx] = fpack(FOP_CALL_SLOW,edge.dst_reg,edge.arg0_reg,0,edge.callee_func_idx as i64);
            let last = call_patches.pop();
            if cursor < call_patches.len { call_patches[cursor] = last; }
        } else if !compiled {
            for cp in call_patches {
                if eng.fast_fns[cp.callee_body_idx].entry >= code_start {
                    eng.fast_fns[cp.callee_body_idx].entry = -1;
                }
            }
            if root_end > code_start && fast_can_defer_call(eng,root_idx) {
                eng.fast_code.resize(root_end,0);
                eng.fast_body_order.resize(order_start+1,0);
                eng.fast_code[call_patches[0].code_idx] = fpack(FOP_DEFER_CALL,0,0,0,0);
                eng.fast_fns[root_idx].entry = code_start;
                eng.fast_fns[root_idx].may_defer = true;
                return;
            }
            eng.fast_fns[root_idx].entry = -2;
            eng.fast_code.resize(code_start, 0);
            eng.fast_body_order.resize(order_start, 0);
            return;
        }
        if current == root_idx && cursor == 0 && call_patches.len == 1 {
            root_end = eng.fast_code.len;
        }
        if cursor == call_patches.len { break; }
        current = call_patches[cursor].callee_body_idx;
        cursor += 1;
    }
    fast_dependencies(eng,order_start,call_patches);
    // The source stack below the arguments must be empty at every
    // resumable edge. Otherwise a lost temporary could affect the result.
    for cp in call_patches {
        if eng.fast_fns[cp.callee_body_idx].may_defer && cp.resume_at < 0 {
            for i in order_start..eng.fast_body_order.len { eng.fast_fns[eng.fast_body_order[i]].entry = -1; }
            eng.fast_fns[root_idx].entry = -2;
            eng.fast_code.resize(code_start,0);
            eng.fast_body_order.resize(order_start,0);
            return;
        }
    }
    for cp in call_patches {
        let callee_entry = eng.fast_fns[cp.callee_body_idx].entry;
        let caller_nregs = eng.fast_fns[cp.caller_idx].nregs;
        if eng.fast_fns[cp.callee_body_idx].may_defer {
            // Keep the argument registers intact for the cold path.
            let _ = eng.fast_calls.insert((cp.code_idx+1) as u64,cp.resume_at);
            eng.fast_code[cp.code_idx] = fpack(FOP_CALL_BODY,cp.dst_reg,cp.arg0_reg,caller_nregs,cp.callee_body_idx);
        } else if cp.is_single_arg && eng.fast_fns[cp.callee_body_idx].nregs <= 64
            && !eng.fast_fns[cp.callee_body_idx].needs_zero && !eng.fast_fns[cp.callee_body_idx].has_v128
            && callee_entry <= 0xFFFFF {
            if cp.sub_prev >= 0 && caller_nregs < 64 {
                eng.fast_code[cp.sub_prev] = fpack(FOP_CALL1_SUB_IMM, cp.dst_reg, cp.sub_src, caller_nregs | (cp.sub_imm << 6), callee_entry);
                eng.fast_code[cp.code_idx] = fpack(FOP_CALL1_FAST, cp.dst_reg, cp.arg0_reg, caller_nregs, callee_entry);
            } else {
                eng.fast_code[cp.code_idx] = fpack(FOP_CALL1_FAST, cp.dst_reg, cp.arg0_reg, caller_nregs, callee_entry);
            }
        } else {
            eng.fast_code[cp.code_idx] = fpack(FOP_CALL_BODY, cp.dst_reg, cp.arg0_reg, caller_nregs, cp.callee_body_idx);
        }
    }
}

// ---- Fast Register-Bytecode Execution Loop ----

// Recover a source body on cold exits without storing a body ID on
// every register call. Entries are ordered by emission.
fn fast_body_at(eng: const Engine&, pc: i64) -> i64 {
    var lo: i64 = 0;
    var hi = eng.fast_body_order.len;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if eng.fast_fns[eng.fast_body_order[mid]].entry <= pc { lo = mid; }
        else { hi = mid; }
    }
    return eng.fast_body_order[lo];
}

// The register offset includes temporaries, so it bounds the number of
// live source locals. Only walk return PCs near the resource limit.
fn fast_locals_fit(eng: const Engine&, s: const Store&, loop_region: bool, csp: i64, pc: i64, budget: i64) -> bool {
    var left = budget;
    let first: i64 = if loop_region { 1 } else { 0 };
    for i in first..csp+1 {
        let f = eng.fast_fns[fast_body_at(eng,if i == csp { pc } else { s.fast_ret_ip[i]-1 })];
        left -= f.nparams+f.nlocals;
        if left < 0 { return false; }
    }
    return true;
}

fn fast_bounds_fit_arr(b: const i64[:], depth_left: i64, stack_left: i64, labels_left: i64) -> bool {
    if depth_left <= 0 || b[FB_MAX_STACK] > stack_left || b[FB_MAX_LABELS] > labels_left { return false; }
    if depth_left == 1 { return true; }
    let stack_ok = b[FB_TREE_STACK] <= stack_left
        || (b[FB_NODE_STACK] <= stack_left
            && (b[FB_EDGE_STACK] == 0 || depth_left - 1 <= (stack_left - b[FB_NODE_STACK]) / b[FB_EDGE_STACK]));
    let labels_ok = b[FB_TREE_LABELS] <= labels_left
        || (b[FB_NODE_LABELS] <= labels_left
            && (b[FB_EDGE_LABELS] == 0 || depth_left - 1 <= (labels_left - b[FB_NODE_LABELS]) / b[FB_EDGE_LABELS]));
    return stack_ok && labels_ok;
}

fn fast_bounds_fit(eng: const Engine&, bi: i64, depth_left: i64, stack_left: i64, labels_left: i64) -> bool {
    return fast_bounds_fit_arr(eng.fast_fns[bi].bounds, depth_left, stack_left, labels_left);
}

fn fast_labels_used(eng: const Engine&, s: const Store&, loop_region: bool, csp: i64, pc: i64) -> i64 {
    var used: i64 = 0;
    let first: i64 = if loop_region { 1 } else { 0 };
    for i in first..csp+1 {
        let f = eng.fast_fns[fast_body_at(eng,if i == csp { pc } else { s.fast_ret_ip[i]-1 })];
        used += f.bounds[FB_MAX_LABELS];
    }
    return used;
}

fn fast_trap(eng: const Engine&, s: Store&, inst_id: i64, loop_region: bool, ip: i64, csp: i64, err: wtype::Error) -> RunOutcome, bool, i64 {
    // Inline loops already have a source frame. Its normal unwind records
    // the enclosing frame; record any register callees above it.
    if err.kind == wtype::ErrorKind.Trap {
        let stop: i64 = if loop_region { 1 } else { 0 };
        if csp >= stop {
            let me = eng.modules[s.instances[inst_id].mod_id];
            var depth = csp;
            while depth >= stop {
                let pc = if depth == csp { ip - 1 } else { s.fast_ret_ip[depth] - 1 };
                let idx = fast_body_at(eng,pc) - me.bodies_start + me.imported_funcs;
                record_trap_frame(s,s.funcs[store_inst_func(s, inst_id, idx as u32)]);
                depth -= 1;
            }
        }
    }
    return RunOutcome { kind: OutcomeKind.Error, err: err, .. }, true, 0;
}

// Storage belongs to the current instance and can change on memory.grow.
// Cache the code's requirement, never the result of this binding check.
fn fast_memory(needed: bool, s: const Store&, inst_id: i64) -> bool,bool {
    if !needed { return s.mems.len > 0 && s.mems[0].ty.index_type == wtype::IndexType.I64,true; }
    let inst = s.instances[inst_id];
    if inst.mems_len == 0 || s.inst_u32s[inst.mems_start] != 0 ||
        s.mems[0].view_base != 0 || synchronized_access(s.mems[0]) {
        return false,false;
    }
    return s.mems[0].ty.index_type == wtype::IndexType.I64,true;
}

// Preparing an entry does not capture the host callback. Nested calls
// run without polling and can enter the register loop directly.
struct FastEntry {
    bi: i64 = -1,
    ip: i64 = -1,
    wide: bool = false,
}

// Called only after resolving the target, including table bounds, null
// checks and signature checks. Unsupported targets retain their source PC.
fn fast_prepare_invoke(
    eng: Engine&,
    s: Store&,
    fi0: FuncInst,
    args: const wtype::Value[:],
    stack_base: i64,
) -> FastEntry {
    let nested = stack_base >= 0;
    if s.budget_active || s.fuel_active || (s.quantum != 0 && !s.poll_interrupt) || s.wasi_exited
        || (!nested && (s.frames.len != 0 || s.stack.len != 0 || s.locals.len != 0))
        || eng.config.limits.max_call_depth <= 0 || s.limits.max_call_depth > eng.config.limits.max_call_depth
        || s.limits.max_call_depth <= 0 || s.limits.max_stack_height < eng.config.limits.max_stack_height
        || control_label_limit(s.limits) < control_label_limit(eng.config.limits)
        || local_slot_limit(s.limits) < local_slot_limit(eng.config.limits) { return FastEntry {}; }
    let mod_id = fi0.mod_id;
    let g_bi = eng.modules[mod_id].bodies_start + fi0.local_idx;
    if eng.fast_fns[g_bi].entry == -2 { return FastEntry {}; }
    let depth_left = s.limits.max_call_depth - s.frames.len;
    if depth_left <= 0 { return FastEntry {}; }
    let inst_id = fi0.inst_id;

    fast_compile_reachable(eng, mod_id, g_bi);
    let entry_ip = eng.fast_fns[g_bi].entry;
    let stack_budget = s.limits.max_stack_height - (if nested { stack_base } else { s.stack.len });
    if entry_ip < 0 || eng.fast_fns[g_bi].nparams+eng.fast_fns[g_bi].nlocals > local_slot_limit(s.limits)-s.locals.len
        || !fast_bounds_fit(eng, g_bi, depth_left, stack_budget, remaining_labels(s)) {
        return FastEntry {};
    }
    if (nested || eng.fast_fns[g_bi].may_defer) && execution_quantum(s) != 0 { return FastEntry {}; }
    let wide,ok = fast_memory(eng.fast_fns[g_bi].uses_memory,s,inst_id);
    if !ok { return FastEntry {}; }

    if s.fast_regs.len < FAST_REG_WIN { s.fast_regs.resize(FAST_REG_WIN, 0); }
    if s.fast_ret_ip.len < 64 {
        s.fast_ret_ip.resize(64, 0);
        s.fast_ret_fp.resize(64, 0);
        s.fast_ret_dst.resize(64, 0);
    }

    let nparams0 = eng.fast_fns[g_bi].nparams;
    let nlocals0 = eng.fast_fns[g_bi].nlocals;
    for i in 0..nparams0 {
        s.fast_regs[i] = if nested { s.stack[stack_base+i].lo } else { args[i].lo };
    }
    if eng.fast_fns[g_bi].needs_zero {
        for i in nparams0..nparams0 + nlocals0 {
            s.fast_regs[i] = 0;
        }
        if eng.fast_fns[g_bi].has_v128 {
            for i in nparams0..nparams0 + nlocals0 {
                s.fast_regs[i + VHI] = 0;
            }
        }
    }

    return FastEntry { bi: g_bi, ip: entry_ip, wide: wide };
}

// A function that crosses the host boundary cannot run as a whole in the
// register interpreter. Lower a closed, call-free loop between host calls.
// A surrounding void block, when present, supplies an exit label.
fn fast_compile_loop(eng: Engine&, s: const Store&, frame: CallFrame, bi: i64, start: i64, end: i64) -> FastLoop {
    let outer = eng.pool.insns[start];
    if outer.imm_kind == wdec::IMM_BLOCK_TYPE || outer.u64_val as! i64 != -64 { return FastLoop {}; }
    let bare = outer.opcode == 0x03;
    var first = start+1;
    var stop = end;
    if !bare {
        let header = eng.pool.insns[first];
        if header.imm_kind == wdec::IMM_BLOCK_TYPE || header.u64_val as! i64 != -64 ||
           control_end(eng,bi,first) != end-1 { return FastLoop {}; }
        first += 1;
        stop -= 1;
    }
    // Branch depths include every nested block, loop and conditional.
    // The region can jump back to its loop or out of its wrapping block.
    // Scalar loops can call register-compiled non-deferring guest functions.
    let me = eng.modules[frame.mod_id];
    var vectors = false;
    var has_calls = false;
    var back = false;
    var depth: i64 = 0;
    for ip in first..stop {
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        if op >= 0x02 && op <= 0x04 {
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE || ins.u64_val as! i64 != -64 { return FastLoop {}; }
            depth += 1;
        } else if op == 0x05 {
            if depth == 0 { return FastLoop {}; }
        } else if op == 0x0B {
            if depth == 0 { return FastLoop {}; }
            depth -= 1;
        } else if op == 0x0C || op == 0x0D {
            if ins.a > depth+1 || (bare && ins.a > depth) { return FastLoop {}; }
            if ins.a == depth { back = true; }
        } else if op == 0x10 {
            if ins.a < me.imported_funcs { return FastLoop {}; }
            has_calls = true;
        } else if op >= 0x20 && op <= 0x22 {
            // Check only locals this loop touches.
            let k = s.locals[frame.locals_base+ins.a].kind;
            if k == wtype::ValKind.V128 { vectors = true; }
            else if k != wtype::ValKind.I32 && k != wtype::ValKind.I64 && k != wtype::ValKind.F32 && k != wtype::ValKind.F64 {
                return FastLoop {};
            }
        } else if (op >> 8) == 0xfd {
            vectors = true;
        } else if op > 0x01 && op != 0x1A && op != 0x1B && op != 0x23 && op != 0x24
            && !(op >= 0x28 && op <= 0x40) && !(op >= 0x41 && op <= 0x66)
            && !(op >= 0x67 && op <= 0xC4)
            && !(op >= 0xFC00 && op <= 0xFC07) && op != 0xFC0A && op != 0xFC0B { return FastLoop {}; }
    }
    if !back || (has_calls && vectors) { return FastLoop {}; }
    if has_calls {
        for ip in first..stop {
            let ins = eng.pool.insns[ip];
            if ins.opcode != 0x10 { continue; }
            let cbi = me.bodies_start + (ins.a - me.imported_funcs) as i64;
            fast_compile_reachable(eng, frame.mod_id, cbi);
            if eng.fast_fns[cbi].entry < 0 || eng.fast_fns[cbi].may_defer { return FastLoop {}; }
        }
    }
    let entry = eng.fast_code.len;
    var local_is_v128: bool[>..] = [];
    local_is_v128.resize(frame.locals_count, false);
    for i in frame.locals_count {
        if s.locals[frame.locals_base+i].kind == wtype::ValKind.V128 { local_is_v128[i] = true; }
    }
    var calls: CallPatch[>..] = [];
    var n, peak_stack, peak_labels, uses_memory, loop_v128, _ = fast_lower(eng,me,-1,frame.locals_count,0,0,start+1,end+1,true,local_is_v128,vectors,calls);
    if n < 0 || ((vectors || loop_v128) && n > 1790) {
        eng.fast_code.resize(entry, 0);
        return FastLoop {};
    }
    // A scalar loop can leave a vector live in the enclosing frame.
    // Keep its upper half out of the register windows of nested calls.
    if has_calls {
        for i in frame.locals_count {
            if s.locals[frame.locals_base+i].kind == wtype::ValKind.V128 {
                n = max(n, i + VHI + 1);
            }
        }
        if n > FAST_MAX_REGS {
            eng.fast_code.resize(entry, 0);
            return FastLoop {};
        }
    }
    let stack_lim = eng.config.limits.max_stack_height;
    let stack_cap = if stack_lim < 9223372036854775807 { stack_lim + 1 } else { stack_lim };
    let label_lim = control_label_limit(eng.config.limits);
    let label_cap = if label_lim < 9223372036854775807 { label_lim + 1 } else { label_lim };
    var tree_stack = peak_stack;
    var tree_labels = peak_labels;
    var max_edge_stack: i64 = 0;
    var max_node_stack = peak_stack;
    var max_edge_labels: i64 = 0;
    var max_node_labels = peak_labels;
    for cp in calls {
        let f = eng.fast_fns[cp.callee_body_idx];
        if f.uses_memory { uses_memory = true; }
        tree_stack = max(tree_stack, fast_cap_add(cp.live_stack, f.bounds[FB_TREE_STACK], stack_cap));
        tree_labels = max(tree_labels, fast_cap_add(cp.live_labels, f.bounds[FB_TREE_LABELS], label_cap));
        max_edge_stack = max(max_edge_stack, max(cp.live_stack, f.bounds[FB_EDGE_STACK]));
        max_node_stack = max(max_node_stack, f.bounds[FB_NODE_STACK]);
        max_edge_labels = max(max_edge_labels, max(cp.live_labels, f.bounds[FB_EDGE_LABELS]));
        max_node_labels = max(max_node_labels, f.bounds[FB_NODE_LABELS]);
        let caller_nregs = if n < 1 { 1 } else { n };
        if cp.is_single_arg && f.nregs <= 64 && !f.needs_zero && !f.has_v128 && f.entry <= 0xFFFFF {
            if cp.sub_prev >= 0 && caller_nregs < 64 {
                eng.fast_code[cp.sub_prev] = fpack(FOP_CALL1_SUB_IMM, cp.dst_reg, cp.sub_src, caller_nregs | (cp.sub_imm << 6), f.entry);
            }
            eng.fast_code[cp.code_idx] = fpack(FOP_CALL1_FAST, cp.dst_reg, cp.arg0_reg, caller_nregs, f.entry);
        } else {
            eng.fast_code[cp.code_idx] = fpack(FOP_CALL_BODY, cp.dst_reg, cp.arg0_reg, caller_nregs, cp.callee_body_idx);
        }
    }
    return FastLoop {
        entry: entry, uses_memory: uses_memory, has_calls: has_calls,
        bounds: [peak_stack, peak_labels, tree_stack, tree_labels, max_edge_stack, max_node_stack, max_edge_labels, max_node_labels],
    };
}

// A register instruction may represent several source instructions. Prepay
// only a straight-line counted loop whose entire execution fits. Otherwise
// let source dispatch stop at the exact failing instruction, including traps.
fn loop_fuel(s: const Store&, frame: CallFrame, code: const wdec::Instruction[:], wrapped: bool) -> u64 {
    let n = code.len;
    if n < 5 || code[n-1].opcode != 0x0d || code[n-1].a != 0 { return 0; }

    // Locate the counter update before br_if. Clang also emits the bound
    // first for !=, or branches directly on the decremented count.
    let countdown = code[n-2].opcode == 0x22;
    var set = n-2;
    var bound_at: i64 = -1;
    if !countdown {
        let cmp = code[n-2].opcode;
        if n < 7 || (cmp != 0x49 && cmp != 0x48 && cmp != 0x47) { return 0; }
        if cmp == 0x47 && code[n-3].opcode == 0x22 {
            set = n-3;
            bound_at = n-7;
        } else {
            bound_at = n-3;
            set = n-4;
            if code[set].opcode == 0x20 {
                set -= 1;
                if code[set].opcode != 0x21 || code[set].a != code[set+1].a { return 0; }
            } else if code[set].opcode != 0x22 { return 0; }
        }
    }
    let cursor = code[set].a;
    if set < 3 || code[set-3].opcode != 0x20 || code[set-3].a != cursor ||
       code[set-2].opcode != 0x41 { return 0; }
    let step = code[set-2].a as u64;
    let initial = s.locals[frame.locals_base+cursor].lo & 0xffffffff;
    var end = set-3;
    var limit = cursor;
    var trips = initial;
    var highest = initial;
    if countdown {
        if code[set-1].opcode != 0x6b || step != 1 || initial == 0 { return 0; }
    } else {
        if code[set-1].opcode != 0x6a || step == 0 { return 0; }
        if bound_at < end { end = bound_at; }
        let rhs = code[bound_at];
        var bound = rhs.a as u64;
        if rhs.opcode == 0x20 {
            limit = rhs.a;
            if limit == cursor { return 0; }
            bound = s.locals[frame.locals_base+limit].lo & 0xffffffff;
        } else if rhs.opcode != 0x41 { return 0; }
        if initial >= bound { return 0; }
        trips = (bound-initial+step-1)/step;
        let next = initial+trips*step;
        if next > 0xffffffff { return 0; }
        if code[n-2].opcode == 0x48 && next > 0x7fffffff { return 0; }
        if code[n-2].opcode == 0x47 && next != bound { return 0; }
        highest = next-step;
    }

    // An unrolled loop can advance a separate pointer after its accesses.
    // Prove the largest address used before any fuel is charged.
    var pointer = cursor;
    if end >= 4 && code[end-1].opcode == 0x21 && code[end-2].opcode == 0x6a &&
       code[end-3].opcode == 0x41 && code[end-4].opcode == 0x20 && code[end-4].a == code[end-1].a {
        pointer = code[end-1].a;
        if pointer == cursor || pointer == limit { return 0; }
        let start = s.locals[frame.locals_base+pointer].lo & 0xffffffff;
        highest = start + (trips-1)*(code[end-3].a as u64);
        if highest > 0xffffffff { return 0; }
        end -= 4;
    }
    for ip in end {
        let op = code[ip].opcode;
        if (op == 0x21 || op == 0x22) &&
           (code[ip].a == cursor || code[ip].a == limit || code[ip].a == pointer) { return 0; }
        // Only prepay straight-line iterations.
        if op <= 0x0b || op == 0x10 || op == 0x11 || op == 0x3f || op == 0x40 || (op >> 8) == 0xfc || (op >> 8) == 0xfd { return 0; }
        if op == 0x0c || op == 0x0d || (op >= 0x6d && op <= 0x70) ||
           (op >= 0x7f && op <= 0x82) { return 0; }
        if op < 0x28 || op > 0x3e { continue; }

        // Prove the last access in memory zero. For stores, walk back
        // over a value formed from locals, constants and i32 arithmetic.
        var addr = ip-1;
        if op >= 0x36 {
            var need: i64 = 1;
            while need > 0 {
                if addr < 0 { return 0; }
                let value = code[addr].opcode;
                if value == 0x20 || value == 0x41 { need -= 1; }
                else if value >= 0x6a && value <= 0x6c { need += 1; }
                else { return 0; }
                addr -= 1;
            }
        }
        var last = highest;
        if addr >= 2 && code[addr].opcode == 0x6a && code[addr-1].opcode == 0x41 {
            last += code[addr-1].a as u64;
            if last > 0xffffffff { return 0; }
            addr -= 2;
        }
        if addr < 0 || code[addr].opcode != 0x20 || code[addr].a != pointer { return 0; }
        let offset = code[ip].u64_val;
        if offset > 0xffffffff || !mem_check_range(s,0,last+offset,scalar_memory_width(op)) { return 0; }
    }
    // The dispatcher already paid for the opening instruction. Each end
    // executes once, as does the loop opener inside an enclosing block.
    return trips*(n as u64) + (if wrapped { 3 } else { 1 });
}

fn fast_prepare_loop(eng: Engine&, s: Store&, frame: CallFrame, bi: i64, start: i64, end: i64) -> FastEntry {
    if s.fuel_active && execution_quantum(s) != 0 { return FastEntry {}; }
    if s.budget_active || (s.quantum != 0 && !s.poll_interrupt) || eng.config.limits.max_call_depth <= 0 ||
        frame.locals_count > FAST_MAX_REGS || end-start > 1024 || remaining_labels(s) < end-start
        || end-start > s.limits.max_stack_height-s.stack.len {
        return FastEntry {};
    }
    let cached = eng.fast_loops.get(start as u64);
    var region = FastLoop {};
    if cached { region = cached; }
    else {
        region = fast_compile_loop(eng,s,frame,bi,start,end);
        let _ = eng.fast_loops.insert(start as u64,region);
    }
    if region.entry < 0 { return FastEntry {}; }
    if region.has_calls {
        if s.fuel_active || execution_quantum(s) != 0 { return FastEntry {}; }
        let depth = eng.config.limits.max_call_depth;
        let left = s.limits.max_call_depth - s.frames.len;
        if left <= 0 || s.limits.max_call_depth > depth
            || s.limits.max_stack_height < eng.config.limits.max_stack_height
            || control_label_limit(s.limits) < control_label_limit(eng.config.limits)
            || local_slot_limit(s.limits) < local_slot_limit(eng.config.limits)
            || !fast_bounds_fit_arr(region.bounds, left + 1, s.limits.max_stack_height - s.stack.len, remaining_labels(s)) {
            return FastEntry {};
        }
    }
    let wide,ok = fast_memory(region.uses_memory,s,frame.inst_id);
    if !ok { return FastEntry {}; }
    if s.fuel_active {
        let wrapped = eng.pool.insns[start].opcode == 0x02;
        let skip: i64 = if wrapped { 1 } else { 0 };
        let cost = loop_fuel(s,frame,eng.pool.insns[start+1+skip..end-skip],wrapped);
        if cost == 0 || cost > s.fuel_remaining { return FastEntry {}; }
        s.fuel_remaining -= cost;
    }
    if s.fast_regs.len < FAST_REG_WIN { s.fast_regs.resize(FAST_REG_WIN,0); }
    if region.has_calls && s.fast_ret_ip.len < 64 {
        s.fast_ret_ip.resize(64, 0);
        s.fast_ret_fp.resize(64, 0);
        s.fast_ret_dst.resize(64, 0);
    }
    for i in frame.locals_count {
        let v = s.locals[frame.locals_base+i];
        s.fast_regs[i] = v.lo;
        if v.kind == wtype::ValKind.V128 { s.fast_regs[i+VHI] = v.hi; }
    }
    return FastEntry { ip: region.entry, wide: wide, .. };
}

// Save only dispatch state at an interrupt boundary. Registers, caller
// frames and guest writes remain in the Store. Keep the dispatch loop
// independent of the host callback to share it across embeddings.
struct FastCursor {
    ip: i64,
    fp: i64 = 0,
    csp: i64 = 0,
}

fn fast_unpolled(eng: Engine&, s: Store&, inst_id: i64, entry: FastEntry) -> RunOutcome,bool {
    var cursor = FastCursor { ip: entry.ip, .. };
    return fast_slice(eng,s,inst_id,entry.bi,cursor,entry.wide);
}

fn fast_step_until_interrupt(eng: Engine&, s: Store&, inst_id: i64, bi: i64, cursor: FastCursor&, wide: bool) -> RunOutcome,bool {
    loop {
        let out,handled = fast_slice(eng,s,inst_id,bi,cursor,wide);
        if out.kind != OutcomeKind.Paused { return out,handled; }
        if store_is_cancelled(s) {
            return RunOutcome {kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution cancelled"), ..},true;
        }
        if s.quantum == 0 { continue; }
        return out,handled;
    }
}

fn fast_execute<H>(eng: Engine&, s: Store&, inst_id: i64, entry: FastEntry) -> RunOutcome,bool {
    var cursor = FastCursor { ip: entry.ip, .. };
    loop {
        let out,handled = fast_step_until_interrupt(eng,s,inst_id,entry.bi,cursor,entry.wide);
        if out.kind != OutcomeKind.Paused { return out,handled; }
        let signal = H(HOST_INTERRUPT,0 as u32);
        if signal.kind != OutcomeKind.Returned { return signal,true; }
    }
}

// The register loop only binds private memory zero. Cache offsets, not
// pointers, since appending a sparse page may relocate mem_chunks.
// A zero tag is empty. Page indices have at most 48 bits.
// XOR-folding bit 4 avoids collisions between power-of-two array bases.
struct WordPages {
    tags: u64[16] = [0; 16],
    bases: i64[16] = [0; 16],
}

inline fn fast_page_slot(index: u64) -> u64 { (index ^ (index >> 4)) & 15 }

fn fast_vec_lane_u32(al: u64, ah: u64, bl: u64, bh: u64, lane: i64) -> u64 {
    if lane == 0 { return al & 0xFFFFFFFF; }
    if lane == 1 { return al >> 32; }
    if lane == 2 { return ah & 0xFFFFFFFF; }
    if lane == 3 { return ah >> 32; }
    if lane == 4 { return bl & 0xFFFFFFFF; }
    if lane == 5 { return bl >> 32; }
    if lane == 6 { return bh & 0xFFFFFFFF; }
    return bh >> 32;
}

fn fast_v_f32x4_other(aux: i64, al: u64, ah: u64, bl: u64, bh: u64) -> u64, u64 {
    if aux == 3 {
        let r0 = binary::bits_of_f32(binary::f32_of_bits(al as! u32) / binary::f32_of_bits(bl as! u32)) as u64;
        let r1 = binary::bits_of_f32(binary::f32_of_bits((al >> 32) as! u32) / binary::f32_of_bits((bl >> 32) as! u32)) as u64;
        let r2 = binary::bits_of_f32(binary::f32_of_bits(ah as! u32) / binary::f32_of_bits(bh as! u32)) as u64;
        let r3 = binary::bits_of_f32(binary::f32_of_bits((ah >> 32) as! u32) / binary::f32_of_bits((bh >> 32) as! u32)) as u64;
        return r0 | (r1 << 32), r2 | (r3 << 32);
    }
    let cmp_op: u16 = 0xFD00 | ((65 + (aux - 4)) as! u16);
    return eval_simd_binary(cmp_op, al, ah, bl, bh);
}

fn fast_vec_fallback(sub: u16, lo: u64, hi: u64, clo: u64, chi: u64) -> u64, u64, bool {
    let vec_op: u16 = 0xfd00 | sub;
    if vec_reduction(sub) { return eval_simd_to_i32(vec_op, lo, hi) as u64, 0, true; }
    if wdec::simd_unary(vec_op) {
        let rl, rh = eval_simd_unary(vec_op, lo, hi);
        return rl, rh, false;
    }
    if vec_shift(sub) {
        let rl, rh = eval_simd_shift(vec_op, lo, hi, clo as! u32);
        return rl, rh, false;
    }
    let rl, rh = eval_simd_binary(vec_op, lo, hi, clo, chi);
    return rl, rh, false;
}

fn fast_slice(eng: Engine&, s: Store&, inst_id: i64, g_bi: i64, cursor: FastCursor&,
    mem0_is64: bool) -> RunOutcome, bool {
    let quantum = execution_quantum(s);
    var remaining = if quantum > 0 { quantum } else { -1 };
    var ret_val: u64 = 0;
    // Growth, rollback and host re-entry require leaving this loop.
    // Discard cached page offsets on every exit, including fallback.
    var pages = WordPages {};
    let globals_start = s.instances[inst_id].globals_start;
    loop {
        if remaining < 0 {
            if cursor.fp + FAST_REG_WIN > s.fast_regs.len {
                s.fast_regs.resize(max(s.fast_regs.len * 2 + FAST_REG_WIN, cursor.fp + FAST_REG_WIN), 0);
            }
            let max_depth = s.limits.max_call_depth - s.frames.len - 1;
            let local_budget = local_slot_limit(s.limits) - s.locals.len;
            let has_mem0 = s.mems.len > 0;
            let mem0_len: u64 = if has_mem0 { s.mems[0].byte_len } else { 0 };
            let mem0_flat = has_mem0 && s.mems[0].is_flat0 && !mem0_is64;
            let status, grow = fast_exec_core(
                eng.fast_code, eng.fast_consts, s.fast_regs, s.fast_mem0,
                s.mem_chunks, s.mem0_pages, mem0_len, mem0_flat, eng.fast_fns,
                s.globals, s.inst_u32s[globals_start..],
                s.fast_ret_ip, s.fast_ret_fp, s.fast_ret_dst,
                max_depth, local_budget, mem0_is64, cursor, ret_val,
            );
            if status == 0 {
                if g_bi < 0 { return RunOutcome { kind: OutcomeKind.Returned, .. }, true; }
                break;
            }
            if status == 2 {
                if grow > s.fast_regs.len {
                    s.fast_regs.resize(max(s.fast_regs.len * 2 + FAST_REG_WIN, grow), 0);
                }
                if cursor.csp >= s.fast_ret_ip.len {
                    let nl = max(s.fast_ret_ip.len * 2, cursor.csp + 16);
                    s.fast_ret_ip.resize(nl, 0);
                    s.fast_ret_fp.resize(nl, 0);
                    s.fast_ret_dst.resize(nl, 0);
                }
                continue;
            }
            if status == 3 {
                return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true;
            }
            let w0 = eng.fast_code[cursor.ip];
            if ((w0 & 0xFF) as! u8) == FOP_CONTROL {
                ensure_controls(eng, ((w0 >> 44) & 0xFFFFF) as i64);
                eng.fast_code[cursor.ip] = 0;
                cursor.ip += 1;
                continue;
            }
        }
        let out, handled, grow_need = fast_exec_loop(
            eng, s, inst_id, g_bi, cursor, remaining, ret_val, mem0_is64, pages, remaining < 0,
        );
        // Release all bytecode slices before compiling a newly selected
        // target. Retry the lookup, never the caller's prior instructions.
        if grow_need < 0 {
            fast_compile_reachable(eng,s.instances[inst_id].mod_id,-grow_need-1);
            continue;
        }
        if grow_need == 1 { continue; }
        if grow_need == 0 {
            if !handled || out.kind != OutcomeKind.Returned || g_bi < 0 {
                return out, handled;
            }
            break;
        }
        if grow_need > s.fast_regs.len {
            s.fast_regs.resize(max(s.fast_regs.len * 2 + FAST_REG_WIN, grow_need), 0);
        }
        if cursor.csp >= s.fast_ret_ip.len {
            let nl = max(s.fast_ret_ip.len * 2, cursor.csp + 16);
            s.fast_ret_ip.resize(nl, 0);
            s.fast_ret_fp.resize(nl, 0);
            s.fast_ret_dst.resize(nl, 0);
        }
    }
    let rstart = s.last_results.len;
    let nres = eng.fast_fns[g_bi].nresults;
    if nres > 1 {
        let me = eng.modules[s.instances[inst_id].mod_id];
        let sig = eng.pool.functions[me.functions_start+g_bi-me.bodies_start];
        let st = eng.pool.subtypes[me.subtypes_start+sig];
        let base = eng.fast_fns[g_bi].nparams+eng.fast_fns[g_bi].nlocals;
        for i in nres {
            var v = wtype::val_default(eng.pool.val_types[st.start2+i]);
            v.lo = s.fast_regs[base+i];
            if v.kind == wtype::ValKind.I32 || v.kind == wtype::ValKind.F32 { v.lo &= 0xffffffff; }
            s.last_results.push(v);
        }
    } else if nres == 1 {
        let rk = eng.fast_fns[g_bi].res_kind;
        if rk == 0 { s.last_results.push(wtype::val_u32(ret_val as! u32)); }
        else if rk == 1 { s.last_results.push(wtype::val_u64(ret_val)); }
        else if rk == 2 { s.last_results.push(wtype::val_f32_bits(ret_val as! u32)); }
        else { s.last_results.push(wtype::val_f64_bits(ret_val)); }
    }
    return RunOutcome { kind: OutcomeKind.Returned, results_start: rstart, results_len: nres, .. }, true;
}

// Inline edge words follow the table header, default last. They are data,
// so dispatch and polling must both advance directly to the chosen PC.
fn fast_table_target(code: const u64[:], regs: u64[:], fp: i64, ip: i64, w: u64) -> i64 {
    let index = (regs[fp+(((w >> 8) & 4095) as i64)] as! u32) as i64;
    let count = (w >> 44) as i64;
    let edge = code[ip+(if index < count { index } else { count })];
    let dst = ((edge >> 8) & 4095) as i64;
    if dst != 4095 { regs[fp+dst] = regs[fp+(((w >> 20) & 4095) as i64)]; }
    return (edge >> 44) as i64;
}

fn fast_cmp32(x: u32, y: u32, aux: i64) -> u64 {
    var r = false;
    if aux == 0 { r = x == 0; }
    else if aux == 1 { r = x == y; }
    else if aux == 2 { r = x != y; }
    else if aux == 3 { r = (x as! i32) < (y as! i32); }
    else if aux == 4 { r = x < y; }
    else if aux == 5 { r = (x as! i32) > (y as! i32); }
    else if aux == 6 { r = x > y; }
    else if aux == 7 { r = (x as! i32) <= (y as! i32); }
    else if aux == 8 { r = x <= y; }
    else if aux == 9 { r = (x as! i32) >= (y as! i32); }
    else { r = x >= y; }
    return if r { 1 } else { 0 };
}

fn fast_cmp64(x: u64, y: u64, aux: i64) -> u64 {
    var r = false;
    if aux == 0 { r = x == 0; }
    else if aux == 1 { r = x == y; }
    else if aux == 2 { r = x != y; }
    else if aux == 3 { r = (x as! i64) < (y as! i64); }
    else if aux == 4 { r = x < y; }
    else if aux == 5 { r = (x as! i64) > (y as! i64); }
    else if aux == 6 { r = x > y; }
    else if aux == 7 { r = (x as! i64) <= (y as! i64); }
    else if aux == 8 { r = x <= y; }
    else if aux == 9 { r = (x as! i64) >= (y as! i64); }
    else { r = x >= y; }
    return if r { 1 } else { 0 };
}

inline fn fast_cmp_f32(x: u32, y: u32, sub: i64) -> u64 {
    let a = binary::f32_of_bits(x);
    let b = binary::f32_of_bits(y);
    var r = false;
    if sub == 0 { r = a == b; }
    else if sub == 1 { r = a != b; }
    else if sub == 2 { r = a < b; }
    else if sub == 3 { r = a > b; }
    else if sub == 4 { r = a <= b; }
    else { r = a >= b; }
    return if r { 1 } else { 0 };
}

fn fast_cmp_f64(x: u64, y: u64, sub: i64) -> u64 {
    let a = binary::f64_of_bits(x);
    let b = binary::f64_of_bits(y);
    var r = false;
    if sub == 0 { r = a == b; }
    else if sub == 1 { r = a != b; }
    else if sub == 2 { r = a < b; }
    else if sub == 3 { r = a > b; }
    else if sub == 4 { r = a <= b; }
    else { r = a >= b; }
    return if r { 1 } else { 0 };
}

fn fast_f32_misc(ab: u32, bb: u32, aux: i64) -> u64 {
    var rb: u32 = 0;
    if aux == 0 { rb = if f32_is_nan_bits(ab) { f32_quiet_nan(ab) } else { binary::bits_of_f32(ceil(binary::f32_of_bits(ab))) }; }
    else if aux == 1 { rb = if f32_is_nan_bits(ab) { f32_quiet_nan(ab) } else { binary::bits_of_f32(floor(binary::f32_of_bits(ab))) }; }
    else if aux == 2 { rb = if f32_is_nan_bits(ab) { f32_quiet_nan(ab) } else { binary::bits_of_f32(trunc(binary::f32_of_bits(ab))) }; }
    else if aux == 3 { rb = f32_nearest_bits(ab); }
    else if aux == 4 { rb = f32_min_bits(ab, bb); }
    else if aux == 5 { rb = f32_max_bits(ab, bb); }
    else { rb = (ab & 0x7FFFFFFF) | (bb & 0x80000000); }
    return rb as u64;
}

fn fast_f64_op(ab: u64, bb: u64, aux: i64) -> u64 {
    if aux == 10 { return binary::bits_of_f64(binary::f64_of_bits(ab) + binary::f64_of_bits(bb)); }
    if aux == 11 { return binary::bits_of_f64(binary::f64_of_bits(ab) - binary::f64_of_bits(bb)); }
    if aux == 12 { return binary::bits_of_f64(binary::f64_of_bits(ab) * binary::f64_of_bits(bb)); }
    if aux == 13 { return binary::bits_of_f64(binary::f64_of_bits(ab) / binary::f64_of_bits(bb)); }
    if aux >= 14 { return fast_cmp_f64(ab, bb, aux - 14); }
    if aux == 0 { return ab & 0x7FFFFFFFFFFFFFFF; }
    if aux == 1 { return ab ^ 0x8000000000000000; }
    if aux == 2 { return if f64_is_nan_bits(ab) { f64_quiet_nan(ab) } else { binary::bits_of_f64(ceil(binary::f64_of_bits(ab))) }; }
    if aux == 3 { return if f64_is_nan_bits(ab) { f64_quiet_nan(ab) } else { binary::bits_of_f64(floor(binary::f64_of_bits(ab))) }; }
    if aux == 4 { return if f64_is_nan_bits(ab) { f64_quiet_nan(ab) } else { binary::bits_of_f64(trunc(binary::f64_of_bits(ab))) }; }
    if aux == 5 { return f64_nearest_bits(ab); }
    if aux == 6 { return binary::bits_of_f64(sqrt(binary::f64_of_bits(ab))); }
    if aux == 7 { return f64_min_bits(ab, bb); }
    if aux == 8 { return f64_max_bits(ab, bb); }
    return (ab & 0x7FFFFFFFFFFFFFFF) | (bb & 0x8000000000000000);
}

fn fast_fconv_nontrap(v: u64, aux: i64) -> u64 {
    if aux == 8 { return binary::bits_of_f32((v as! i32) as! f32) as u64; }
    if aux == 9 { return binary::bits_of_f32((v as! u32) as! f32) as u64; }
    if aux == 10 { return binary::bits_of_f32((v as! i64) as! f32) as u64; }
    if aux == 11 { return binary::bits_of_f32(v as! f32) as u64; }
    if aux == 12 { return binary::bits_of_f32(binary::f64_of_bits(v) as! f32) as u64; }
    if aux == 13 { let f: f64 = v as! i32; return binary::bits_of_f64(f); }
    if aux == 14 { let f: f64 = v as! u32; return binary::bits_of_f64(f); }
    if aux == 15 { let f: f64 = v as! i64; return binary::bits_of_f64(f); }
    if aux == 16 { let f: f64 = v; return binary::bits_of_f64(f); }
    if aux == 17 { let f: f64 = binary::f32_of_bits(v as! u32); return binary::bits_of_f64(f); }
    if aux == 18 { return (i32_trunc_sat_f64_s(binary::f32_of_bits(v as! u32)) as! u32) as u64; }
    if aux == 19 { return i32_trunc_sat_f64_u(binary::f32_of_bits(v as! u32)) as u64; }
    if aux == 20 { return (i32_trunc_sat_f64_s(binary::f64_of_bits(v)) as! u32) as u64; }
    if aux == 21 { return i32_trunc_sat_f64_u(binary::f64_of_bits(v)) as u64; }
    if aux == 22 { return i64_trunc_sat_f64_s(binary::f32_of_bits(v as! u32)) as! u64; }
    if aux == 23 { return i64_trunc_sat_f64_u(binary::f32_of_bits(v as! u32)); }
    if aux == 24 { return i64_trunc_sat_f64_s(binary::f64_of_bits(v)) as! u64; }
    return i64_trunc_sat_f64_u(binary::f64_of_bits(v));
}

fn fast_fconv_trap(v: u64, aux: i64) -> u64, wtype::Error {
    if aux == 0 { let r, e = i32_trunc_f32_s(v as! u32); return (r as! u32) as u64, e; }
    if aux == 1 { let r, e = i32_trunc_f32_u(v as! u32); return r as u64, e; }
    if aux == 2 { let r, e = i32_trunc_f64_s(v); return (r as! u32) as u64, e; }
    if aux == 3 { let r, e = i32_trunc_f64_u(v); return r as u64, e; }
    if aux == 4 { let r, e = i64_trunc_f32_s(v as! u32); return r as! u64, e; }
    if aux == 5 { let r, e = i64_trunc_f32_u(v as! u32); return r, e; }
    if aux == 6 { let r, e = i64_trunc_f64_s(v); return r as! u64, e; }
    let r, e = i64_trunc_f64_u(v);
    return r, e;
}

// Unthrottled interpreter loop for hot unthrottled execution.
// Returns (status, grow_need):
//   0 = normal return at csp == 0 (ret_val written)
//   1 = fall back to full loop for slow/trapping op at cursor.ip
//   2 = grow fast_regs / fast_ret stacks to grow_need
//   3 = call depth exhausted
fn fast_exec_core(
    code: const u64[:],
    consts: const u64[:],
    regs: u64[:],
    mem0: u32[:],
    mem_chunks: u8[:],
    mem0_pages: const i64[:],
    mem0_len: u64,
    mem0_flat: bool,
    fast_fns: const FastFunction[:],
    globals: GlobalInst[:],
    global_indices: const u32[:],
    ret_ip: i64[:],
    ret_fp: i64[:],
    ret_dst: i64[:],
    max_depth: i64,
    local_budget: i64,
    mem0_is64: bool,
    cursor: FastCursor&,
    ret_val: u64&,
) -> i32, i64 {
    var ip = cursor.ip;
    var fp = cursor.fp;
    var csp = cursor.csp;
    let reg_lim = regs.len - FAST_REG_WIN;
    let ret_lim = if max_depth < ret_ip.len { max_depth } else { ret_ip.len };
    var fregs = regs[fp..fp+FAST_REG_WIN];
    assert(fregs.len == FAST_REG_WIN);

    while true {
        let w = code[ip];
        ip += 1;
        let op = (w & 0xFF) as! u8;
        match op {
                0 => {},
                FOP_MOV => {
                    fregs[((w >> 8) & 4095) as i64] = fregs[((w >> 20) & 4095) as i64];
                },
                FOP_CONST_S20 => {
                    let sv = ((w >> 44) & 0xFFFFF) as! i64;
                    fregs[((w >> 8) & 4095) as i64] = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
                },
                FOP_CONST_POOL => {
                    fregs[((w >> 8) & 4095) as i64] = consts[((w >> 44) & 0xFFFFF) as i64];
                },
                FOP_BR => { ip = ((w >> 44) & 0xFFFFF) as i64; },
                FOP_BR_IF_Z_NZ => {
                    if ((fregs[((w >> 8) & 4095) as i64] as! u32) != 0) != (((w >> 20) & 1) != 0) {
                        ip = ((w >> 44) & 0xFFFFF) as i64;
                    }
                },
                FOP_BR_IF_S_I32_IMM => {
                    let s12 = ((w >> 32) & 0xFFF) as! i64;
                    let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! i32;
                    if ((fregs[((w >> 8) & 4095) as i64] as! i32) < imm) != (((w >> 20) & 1) != 0) {
                        ip = ((w >> 44) & 0xFFFFF) as i64;
                    }
                },
                FOP_BR_IF_LT_U_I32_CONST => {
                    if (fregs[((w >> 8) & 4095) as i64] as! u32) < (consts[((w >> 20) & 0xFFF) as i64] as! u32) {
                        ip = ((w >> 44) & 0xFFFFF) as i64;
                    }
                },
                FOP_BR_IF_S_I32 => {
                    if ((fregs[((w >> 8) & 4095) as i64] as! i32) < (fregs[((w >> 20) & 4095) as i64] as! i32)) != (((w >> 32) & 1) != 0) {
                        ip = ((w >> 44) & 0xFFFFF) as i64;
                    }
                },
                FOP_BR_IF_U_I32 => {
                    if ((fregs[((w >> 8) & 4095) as i64] as! u32) < (fregs[((w >> 20) & 4095) as i64] as! u32)) != (((w >> 32) & 1) != 0) {
                        ip = ((w >> 44) & 0xFFFFF) as i64;
                    }
                },
                FOP_BR_IF_EQ_I32 => {
                    if ((fregs[((w >> 8) & 4095) as i64] as! u32) == (fregs[((w >> 20) & 4095) as i64] as! u32)) != (((w >> 32) & 1) != 0) {
                        ip = ((w >> 44) & 0xFFFFF) as i64;
                    }
                },
                FOP_BR_IF_I64 => {
                    let lv = fregs[((w >> 8) & 4095) as i64];
                    let k = ((w >> 32) & 3) as i64;
                    var take = false;
                    if k == 0 { take = lv < consts[((w >> 20) & 0xFFF) as i64]; }
                    else if k == 1 { take = (lv as! i64) < (consts[((w >> 20) & 0xFFF) as i64] as! i64); }
                    else if k == 2 { take = lv < fregs[((w >> 20) & 4095) as i64]; }
                    else { take = lv >= fregs[((w >> 20) & 4095) as i64]; }
                    if take { ip = ((w >> 44) & 0xFFFFF) as i64; }
                },
                FOP_BR_IF_F => {
                    let c = ((w >> 32) & 31) as i64;
                    let cond: u64 = if (c & 16) == 0 {
                        fast_cmp_f32(fregs[((w >> 8) & 4095) as i64] as! u32, fregs[((w >> 20) & 4095) as i64] as! u32, c & 7)
                    } else {
                        fast_cmp_f64(fregs[((w >> 8) & 4095) as i64], fregs[((w >> 20) & 4095) as i64], c & 7)
                    };
                    if (cond != 0) != ((c & 8) != 0) { ip = ((w >> 44) & 0xFFFFF) as i64; }
                },
                FOP_BR_TABLE => { ip = fast_table_target(code,regs,fp,ip,w); },
                FOP_STEP32 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let s12 = ((w >> 32) & 0xFFF) as! i64;
                    let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! u32;
                    let v = (fregs[a] as! u32) + imm;
                    fregs[a] = v as u64;
                    if v < (consts[((w >> 20) & 0xFFF) as i64] as! u32) { ip = ((w >> 44) & 0xFFFFF) as i64; }
                },
                FOP_STEP64 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let s12 = ((w >> 32) & 0xFFF) as! i64;
                    let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! u64;
                    let v = fregs[a] + imm;
                    fregs[a] = v;
                    if v < consts[((w >> 20) & 0xFFF) as i64] { ip = ((w >> 44) & 0xFFFFF) as i64; }
                },
                FOP_ACC_STEP64 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let b = ((w >> 20) & 4095) as i64;
                    var acc = fregs[a];
                    var ctr = fregs[b];
                    let sv = ((w >> 44) & 0xFFFFF) as! i64;
                    let step = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
                    let bound = consts[((w >> 32) & 0xFFF) as i64];
                    loop {
                        acc += ctr;
                        ctr += step;
                        if ctr >= bound { break; }
                    }
                    fregs[a] = acc;
                    fregs[b] = ctr;
                },
                FOP_MEM_STEP32 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let b = ((w >> 20) & 4095) as i64;
                    let bound = consts[((w >> 44) & 0xFFFFF) as i64] as! u32;
                    let bound_u64 = bound as u64;
                    if ((w >> 32) & 1) == 0 {
                        var idx = fregs[a] as! u32;
                        let bv = fregs[b] as! u32;
                        if mem0_flat && (idx & 3) == 0 && idx < bound
                            && bound_u64 <= 0xFFFFFFFC && ((bound_u64 + 3) >> 2) <= (mem0.len as u64) {
                            var wi = (idx >> 2) as i64;
                            while idx < bound {
                                mem0[wi] = idx + bv;
                                idx += 4;
                                wi += 1;
                            }
                            fregs[a] = idx as u64;
                        } else {
                            cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                            return 1, 0;
                        }
                    } else {
                        var sum = fregs[a] as! u32;
                        var idx = fregs[b] as! u32;
                        if mem0_flat && (idx & 3) == 0 && idx < bound
                            && bound_u64 <= 0xFFFFFFFC && ((bound_u64 + 3) >> 2) <= (mem0.len as u64) {
                            var wi = (idx >> 2) as i64;
                            while idx < bound {
                                sum += mem0[wi];
                                idx += 4;
                                wi += 1;
                            }
                            fregs[a] = sum as u64;
                            fregs[b] = idx as u64;
                        } else {
                            cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                            return 1, 0;
                        }
                    }
                },
                FOP_RET1 => {
                    let rv = fregs[((w >> 8) & 4095) as i64];
                    if csp == 0 {
                        ret_val = rv;
                        cursor = FastCursor { ip: ip, fp: fp, csp: 0 };
                        return 0, 0;
                    }
                    csp -= 1;
                    regs[ret_dst[csp]] = rv;
                    fp = ret_fp[csp];
                    fregs = regs[fp..fp+FAST_REG_WIN];
                    assert(fregs.len == FAST_REG_WIN);
                    ip = ret_ip[csp];
                },
                FOP_RET_V => {
                    let count = ((w >> 20) & 4095) as i64;
                    if csp == 0 {
                        if count > 0 {
                            cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                            return 1, 0;
                        }
                        return 0, 0;
                    }
                    csp -= 1;
                    let dst = ret_dst[csp];
                    if count > 0 {
                        let base = ((w >> 8) & 4095) as i64;
                        for k in 0..count { regs[dst + k] = fregs[(base + k) & 4095]; }
                    }
                    fp = ret_fp[csp];
                    fregs = regs[fp..fp+FAST_REG_WIN];
                    assert(fregs.len == FAST_REG_WIN);
                    ip = ret_ip[csp];
                },
                FOP_CALL1_FAST => {
                    let nfp = fp + (((w >> 32) & 0xFFF) as i64);
                    if nfp + 64 > local_budget {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    if csp >= ret_lim || nfp > reg_lim {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        if csp >= max_depth { return 3, 0; }
                        return 2, nfp + FAST_REG_WIN;
                    }
                    let arg0 = fregs[((w >> 20) & 4095) as i64];
                    let nregs = regs[nfp..nfp+FAST_REG_WIN];
                    assert(nregs.len == FAST_REG_WIN);
                    nregs[0] = arg0;
                    ret_ip[csp] = ip;
                    ret_fp[csp] = fp;
                    ret_dst[csp] = fp + (((w >> 8) & 4095) as i64);
                    csp += 1;
                    fp = nfp;
                    fregs = nregs;
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                },
                FOP_CALL1_SUB_IMM => {
                    let c = ((w >> 32) & 0xFFF) as i64;
                    let nfp = fp + (c & 63);
                    if nfp + 64 > local_budget {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    if csp >= ret_lim || nfp > reg_lim {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        if csp >= max_depth { return 3, 0; }
                        return 2, nfp + FAST_REG_WIN;
                    }
                    let arg0 = ((fregs[((w >> 20) & 4095) as i64] as! u32) - ((c >> 6) as! u32)) as u64;
                    let nregs = regs[nfp..nfp+FAST_REG_WIN];
                    assert(nregs.len == FAST_REG_WIN);
                    nregs[0] = arg0;
                    ret_ip[csp] = ip + 1;
                    ret_fp[csp] = fp;
                    ret_dst[csp] = fp + (((w >> 8) & 4095) as i64);
                    csp += 1;
                    fp = nfp;
                    fregs = nregs;
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                },
                FOP_CALL_BODY => {
                    let callee = ((w >> 44) & 0xFFFFF) as i64;
                    let nfp = fp + (((w >> 32) & 0xFFF) as i64);
                    let f = fast_fns[callee];
                    let cnparams = f.nparams;
                    let cnlocals = f.nlocals;
                    if nfp + f.nregs > local_budget {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    if csp >= ret_lim || nfp > reg_lim {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        if csp >= max_depth { return 3, 0; }
                        return 2, nfp + FAST_REG_WIN;
                    }
                    let b = ((w >> 20) & 4095) as i64;
                    let nregs = regs[nfp..nfp+FAST_REG_WIN];
                    assert(nregs.len == FAST_REG_WIN);
                    for k in 0..cnparams { nregs[k & 4095] = fregs[(b + k) & 4095]; }
                    if f.needs_zero {
                        for k in cnparams..cnparams + cnlocals { nregs[k & 4095] = 0; }
                        if f.has_v128 {
                            for k in cnparams..cnparams + cnlocals { nregs[(k & 2047) + 1792] = 0; }
                        }
                    }
                    ret_ip[csp] = ip;
                    ret_fp[csp] = fp;
                    ret_dst[csp] = fp + (((w >> 8) & 0xFFF) as i64);
                    csp += 1;
                    fp = nfp;
                    fregs = nregs;
                    ip = f.entry;
                },
                FOP_ADD_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) + (fregs[((w >> 32) & 4095) as i64] as! u32)) as u64;
                },
                FOP_SUB_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) - (fregs[((w >> 32) & 4095) as i64] as! u32)) as u64;
                },
                FOP_MUL_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) * (fregs[((w >> 32) & 4095) as i64] as! u32)) as u64;
                },
                FOP_ADD_I32_IMM => {
                    let sv = ((w >> 44) & 0xFFFFF) as! i64;
                    let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u32;
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) + imm) as u64;
                },
                FOP_AND_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) & (fregs[((w >> 32) & 4095) as i64] as! u32)) as u64;
                },
                FOP_OR_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) | (fregs[((w >> 32) & 4095) as i64] as! u32)) as u64;
                },
                FOP_SHL_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) << ((fregs[((w >> 32) & 4095) as i64] as! u32) & 31)) as u64;
                },
                FOP_SHR_U_I32 => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) >> ((fregs[((w >> 32) & 4095) as i64] as! u32) & 31)) as u64;
                },
                FOP_AND_I32_IMM => {
                    let sv = ((w >> 44) & 0xFFFFF) as! i64;
                    let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u32;
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) & imm) as u64;
                },
                FOP_SHL_I32_IMM => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) << (((w >> 44) & 31) as! u32)) as u64;
                },
                FOP_SHR_U_I32_IMM => {
                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 20) & 4095) as i64] as! u32) >> (((w >> 44) & 31) as! u32)) as u64;
                },
                FOP_BIT_I32 => {
                    let x = fregs[((w >> 20) & 4095) as i64] as! u32;
                    let y = fregs[((w >> 32) & 4095) as i64] as! u32;
                    let aux = (w >> 44) as i64;
                    var r: u32 = 0;
                    if aux == 1 { r = ctz32(x); }
                    else if aux == 7 { r = x ^ y; }
                    else if aux == 9 { r = ((x as! i32) >> ((y & 31) as! i32)) as! u32; }
                    else if aux == 0 { r = clz32(x); }
                    else if aux == 2 { r = popcnt32(x); }
                    else if aux == 3 { r = rotl32(x, y); }
                    else { r = rotr32(x, y); }
                    fregs[((w >> 8) & 4095) as i64] = r as u64;
                },
                FOP_DIV_REM_I32 => {
                    let x = fregs[((w >> 20) & 4095) as i64] as! u32;
                    let y = fregs[((w >> 32) & 4095) as i64] as! u32;
                    let aux = (w >> 44) as i64;
                    if y == 0 || (aux == 0 && (x as! i32) == -2147483648 && (y as! i32) == -1) {
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    var r: u32 = 0;
                    if aux == 0 { r = ((x as! i32) / (y as! i32)) as! u32; }
                    else if aux == 1 { r = x / y; }
                    else if aux == 2 { let rem, _ = i32_rem_s(x as! i32, y as! i32); r = rem as! u32; }
                    else { r = x % y; }
                    fregs[((w >> 8) & 4095) as i64] = r as u64;
                },
                FOP_CMP_I32 => {
                    let x = fregs[((w >> 20) & 4095) as i64] as! u32;
                    let y = fregs[((w >> 32) & 4095) as i64] as! u32;
                    fregs[((w >> 8) & 4095) as i64] = fast_cmp32(x,y,(w >> 44) as i64);
                },
                FOP_ADD_I64 => {
                    fregs[((w >> 8) & 4095) as i64] = fregs[((w >> 20) & 4095) as i64] + fregs[((w >> 32) & 4095) as i64];
                },
                FOP_ADD_I64_IMM => {
                    let sv = ((w >> 44) & 0xFFFFF) as! i64;
                    let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
                    fregs[((w >> 8) & 4095) as i64] = fregs[((w >> 20) & 4095) as i64] + imm;
                },
                FOP_ALU_I64 => {
                    let x = fregs[((w >> 20) & 4095) as i64];
                    let y = fregs[((w >> 32) & 4095) as i64];
                    let aux = (w >> 44) as i64;
                    var r: u64 = 0;
                    if aux == 5 { r = x - y; }
                    else if aux == 6 { r = x * y; }
                    else if aux == 7 { r = x & y; }
                    else if aux == 8 { r = x | y; }
                    else if aux == 9 { r = x ^ y; }
                    else if aux == 10 { r = x << (y & 63); }
                    else if aux == 11 { r = ((x as! i64) >> ((y & 63) as! i64)) as! u64; }
                    else if aux == 12 { r = x >> (y & 63); }
                    else if aux >= 13 {
                        if y == 0 || (aux == 13 && (x as! i64) == (-9223372036854775807 - 1) && (y as! i64) == -1) {
                            cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                            return 1, 0;
                        }
                        if aux == 13 { r = ((x as! i64) / (y as! i64)) as! u64; }
                        else if aux == 14 { r = x / y; }
                        else if aux == 15 { let rem, _ = i64_rem_s(x as! i64, y as! i64); r = rem as! u64; }
                        else { r = x % y; }
                    }
                    else if aux == 0 { r = clz64(x); }
                    else if aux == 1 { r = ctz64(x); }
                    else if aux == 2 { r = popcnt64(x); }
                    else if aux == 3 { r = rotl64(x, y); }
                    else { r = rotr64(x, y); }
                    fregs[((w >> 8) & 4095) as i64] = r;
                },
                FOP_CMP_I64 => {
                    fregs[((w >> 8) & 4095) as i64] = fast_cmp64(fregs[((w >> 20) & 4095) as i64], fregs[((w >> 32) & 4095) as i64], (w >> 44) as i64);
                },
                FOP_SELECT => {
                    fregs[((w >> 8) & 4095) as i64] = if (fregs[((w >> 32) & 4095) as i64] as! u32) != 0 {
                        fregs[((w >> 20) & 4095) as i64]
                    } else {
                        fregs[((w >> 44) & 4095) as i64]
                    };
                },
                FOP_CONV => {
                    let x = fregs[((w >> 20) & 4095) as i64];
                    let aux = (w >> 44) as i64;
                    if aux < 8 {
                        var r: u64 = 0;
                        if aux == 0 || aux == 2 { r = x & 0xFFFFFFFF; }
                        else if aux == 1 || aux == 7 { r = ((x as! i32) as i64) as! u64; }
                        else if aux == 3 { r = ((x as! i8) as! i32 as! u32) as u64; }
                        else if aux == 4 { r = ((x as! i16) as! i32 as! u32) as u64; }
                        else if aux == 5 { r = ((x as! i8) as! i64) as! u64; }
                        else { r = ((x as! i16) as! i64) as! u64; }
                        fregs[((w >> 8) & 4095) as i64] = r;
                    } else {
                        let fa = aux - 8;
                        if fa >= 8 {
                            fregs[((w >> 8) & 4095) as i64] = fast_fconv_nontrap(x, fa);
                        } else {
                            let fv: f64 = if fa == 0 || fa == 1 || fa == 4 || fa == 5 {
                                binary::f32_of_bits(x as! u32)
                            } else {
                                binary::f64_of_bits(x)
                            };
                            if !is_finite(fv) {
                                cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                                return 1, 0;
                            }
                            let t = trunc(fv);
                            if fa == 0 || fa == 2 {
                                if t < -2147483648.0 || t >= 2147483648.0 { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                                fregs[((w >> 8) & 4095) as i64] = (((t as! i64) as! i32) as! u32) as u64;
                            } else if fa == 1 || fa == 3 {
                                if t < 0.0 || t >= 4294967296.0 { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                                fregs[((w >> 8) & 4095) as i64] = ((t as! i64) as! u32) as u64;
                            } else if fa == 4 || fa == 6 {
                                if t < -9223372036854775808.0 || t >= 9223372036854775808.0 { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                                fregs[((w >> 8) & 4095) as i64] = i64_trunc_f64_s_val(t) as! u64;
                            } else {
                                if t < 0.0 || t >= 18446744073709551616.0 { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                                fregs[((w >> 8) & 4095) as i64] = u64_trunc_f64_u_val(t);
                            }
                        }
                    }
                },
                FOP_LOAD_I32_MEM0 => {
                    let b = ((w >> 20) & 4095) as i64;
                    let c = ((w >> 32) & 0xFFF) as i64;
                    var ea: u64 = if mem0_is64 { fregs[b] } else { fregs[b] & 0xFFFFFFFF };
                    if (c & 1) != 0 {
                        let sum = ea + consts[(w >> 44) as i64];
                        if sum < ea { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                        ea = sum;
                    }
                    if mem0_flat {
                        if (ea & 3) == 0 {
                            let count = if c >= 2 { (c >> 1) + 1 } else { 1 };
                            let wi = (ea >> 2) as i64;
                            if ea <= mem0_len && ((count as u64) * 4) <= mem0_len - ea {
                                if count == 1 {
                                    fregs[((w >> 8) & 4095) as i64] = mem0[wi] as u64;
                                } else {
                                    for j in count {
                                        fregs[((code[ip - 1 + j] >> 8) & 4095) as i64] = mem0[wi + j] as u64;
                                    }
                                    ip += count - 1;
                                }
                                continue;
                            }
                        }
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    let count = if c >= 2 { (c >> 1) + 1 } else { 1 };
                    let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                    let bytes = (count as u64) * 4;
                    if ea <= mem0_len && bytes <= mem0_len - ea && bytes <= (MEM_CHUNK_SIZE as u64) - off {
                        let idx = ea >> MEM_CHUNK_SHIFT;
                        if idx < 65536 {
                            let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                            if pbase >= 0 {
                                let base = pbase + (off as i64);
                                if count == 1 {
                                    fregs[((w >> 8) & 4095) as i64] = binary::u32le(mem_chunks, base) as u64;
                                } else {
                                    for j in count {
                                        fregs[((code[ip - 1 + j] >> 8) & 4095) as i64] = binary::u32le(mem_chunks, base + 4 * j) as u64;
                                    }
                                    ip += count - 1;
                                }
                            } else {
                                if count == 1 {
                                    fregs[((w >> 8) & 4095) as i64] = 0;
                                } else {
                                    for j in count {
                                        fregs[((code[ip - 1 + j] >> 8) & 4095) as i64] = 0;
                                    }
                                    ip += count - 1;
                                }
                            }
                            continue;
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_LOAD_I64_MEM0 => {
                    let b = ((w >> 20) & 4095) as i64;
                    let c = ((w >> 32) & 0xFFF) as i64;
                    var ea: u64 = if mem0_is64 { fregs[b] } else { fregs[b] & 0xFFFFFFFF };
                    if c != 0 {
                        let sum = ea + consts[(w >> 44) as i64];
                        if sum < ea { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                        ea = sum;
                    }
                    if mem0_flat {
                        if (ea & 3) == 0 && ea <= mem0_len && 8 <= mem0_len - ea {
                            let wi = (ea >> 2) as i64;
                            fregs[((w >> 8) & 4095) as i64] = (mem0[wi] as u64) | ((mem0[wi + 1] as u64) << 32);
                            continue;
                        }
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                    if ea <= mem0_len && 8 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 8 {
                        let idx = ea >> MEM_CHUNK_SHIFT;
                        if idx < 65536 {
                            let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                            fregs[((w >> 8) & 4095) as i64] = if pbase >= 0 { binary::u64le(mem_chunks, pbase + (off as i64)) } else { 0 };
                            continue;
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_LOAD_SUB_MEM0 => {
                    let b = ((w >> 20) & 4095) as i64;
                    let c = ((w >> 32) & 0xFFF) as i64;
                    let sub = c & 0xF;
                    var ea: u64 = if mem0_is64 { fregs[b] } else { fregs[b] & 0xFFFFFFFF };
                    if (c & 0x10) != 0 {
                        let sum = ea + consts[(w >> 44) as i64];
                        if sum < ea { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                        ea = sum;
                    }
                    if sub == 0 || sub == 1 || sub == 4 || sub == 5 {
                        if ea < mem0_len {
                            var byte: u8 = 0;
                            var hit = false;
                            if mem0_flat {
                                byte = ((mem0[(ea >> 2) as i64] >> (((ea & 3) * 8) as u32)) & 0xFF) as! u8;
                                hit = true;
                            } else {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    byte = if pbase >= 0 { mem_chunks[pbase + ((ea & ((MEM_CHUNK_SIZE as u64) - 1)) as i64)] } else { 0 };
                                    hit = true;
                                }
                            }
                            if hit {
                                var rv: u64 = byte as u64;
                                if sub == 0 { rv = ((byte as! i8) as! i32 as! u32) as u64; }
                                else if sub == 4 { rv = ((byte as! i8) as! i64) as! u64; }
                                fregs[((w >> 8) & 4095) as i64] = rv;
                                continue;
                            }
                        }
                    } else if sub == 2 || sub == 3 || sub == 6 || sub == 7 {
                        if mem0_flat {
                            if (ea & 3) <= 2 && ea <= mem0_len && 2 <= mem0_len - ea {
                                let v = ((mem0[(ea >> 2) as i64] >> (((ea & 3) * 8) as u32)) & 0xFFFF) as! u16;
                                var rv: u64 = v as u64;
                                if sub == 2 { rv = ((v as! i16) as! i32 as! u32) as u64; }
                                else if sub == 6 { rv = ((v as! i16) as! i64) as! u64; }
                                fregs[((w >> 8) & 4095) as i64] = rv;
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if ea <= mem0_len && 2 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 2 {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    let v: u16 = if pbase >= 0 {
                                        let p = pbase + (off as i64);
                                        (mem_chunks[p] as u16) | ((mem_chunks[p + 1] as u16) << 8)
                                    } else { 0 };
                                    var rv: u64 = v as u64;
                                    if sub == 2 { rv = ((v as! i16) as! i32 as! u32) as u64; }
                                    else if sub == 6 { rv = ((v as! i16) as! i64) as! u64; }
                                    fregs[((w >> 8) & 4095) as i64] = rv;
                                    continue;
                                }
                            }
                        }
                    } else if sub >= 8 {
                        if mem0_flat {
                            if (ea & 3) == 0 && ea <= mem0_len && 4 <= mem0_len - ea {
                                let v = mem0[(ea >> 2) as i64];
                                fregs[((w >> 8) & 4095) as i64] = if sub == 8 { ((v as! i32) as! i64) as! u64 } else { v as u64 };
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if ea <= mem0_len && 4 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 4 {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    let v: u32 = if pbase >= 0 { binary::u32le(mem_chunks, pbase + (off as i64)) } else { 0 };
                                    fregs[((w >> 8) & 4095) as i64] = if sub == 8 { ((v as! i32) as! i64) as! u64 } else { v as u64 };
                                    continue;
                                }
                            }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_LOAD_I32_IDX => {
                    let ea: u64 = ((fregs[((w >> 20) & 4095) as i64] as! u32) + ((fregs[((w >> 32) & 4095) as i64] as! u32) << (((w >> 44) & 31) as! u32))) as u64;
                    if mem0_flat {
                        if (ea & 3) == 0 && ea <= mem0_len && 4 <= mem0_len - ea {
                            fregs[((w >> 8) & 4095) as i64] = mem0[(ea >> 2) as i64] as u64;
                            continue;
                        }
                    } else {
                        let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                        if ea <= mem0_len && 4 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 4 {
                            let idx = ea >> MEM_CHUNK_SHIFT;
                            if idx < 65536 {
                                let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                fregs[((w >> 8) & 4095) as i64] = if pbase >= 0 { binary::u32le(mem_chunks, pbase + (off as i64)) as u64 } else { 0 };
                                continue;
                            }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_STORE_I32_MEM0 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let c = ((w >> 32) & 0xFFF) as i64;
                    var ea: u64 = if mem0_is64 { fregs[a] } else { fregs[a] & 0xFFFFFFFF };
                    if (c & 1) != 0 {
                        let sum = ea + consts[(w >> 44) as i64];
                        if sum < ea { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                        ea = sum;
                    }
                    let count = if c >= 2 { (c >> 1) + 1 } else { 1 };
                    let bytes = (count as u64) * 4;
                    if mem0_flat {
                        if (ea & 3) == 0 && ea <= mem0_len && bytes <= mem0_len - ea {
                            let wi = (ea >> 2) as i64;
                            if count == 1 {
                                mem0[wi] = fregs[((w >> 20) & 4095) as i64] as! u32;
                            } else {
                                for j in count {
                                    mem0[wi + j] = fregs[((code[ip - 1 + j] >> 20) & 4095) as i64] as! u32;
                                }
                                ip += count - 1;
                            }
                            continue;
                        }
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                    if ea <= mem0_len && bytes <= mem0_len - ea && bytes <= (MEM_CHUNK_SIZE as u64) - off {
                        let idx = ea >> MEM_CHUNK_SHIFT;
                        if idx < 65536 {
                            let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                            if pbase >= 0 {
                                let base = pbase + (off as i64);
                                if count == 1 {
                                    write_slice_u32(mem_chunks, base, fregs[((w >> 20) & 4095) as i64] as! u32);
                                } else {
                                    for j in count {
                                        write_slice_u32(mem_chunks, base + 4 * j, fregs[((code[ip - 1 + j] >> 20) & 4095) as i64] as! u32);
                                    }
                                    ip += count - 1;
                                }
                                continue;
                            }
                            if count == 1 && (fregs[((w >> 20) & 4095) as i64] as! u32) == 0 { continue; }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_STORE_I64_MEM0 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let c = ((w >> 32) & 0xFFF) as i64;
                    var ea: u64 = if mem0_is64 { fregs[a] } else { fregs[a] & 0xFFFFFFFF };
                    if c != 0 {
                        let sum = ea + consts[(w >> 44) as i64];
                        if sum < ea { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                        ea = sum;
                    }
                    let val = fregs[((w >> 20) & 4095) as i64];
                    if mem0_flat {
                        if (ea & 3) == 0 && ea <= mem0_len && 8 <= mem0_len - ea {
                            let wi = (ea >> 2) as i64;
                            mem0[wi] = val as! u32;
                            mem0[wi + 1] = (val >> 32) as! u32;
                            continue;
                        }
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                    let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                    if ea <= mem0_len && 8 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 8 {
                        let idx = ea >> MEM_CHUNK_SHIFT;
                        if idx < 65536 {
                            let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                            if pbase >= 0 {
                                write_slice_u64(mem_chunks, pbase + (off as i64), val);
                                continue;
                            }
                            if val == 0 { continue; }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_STORE_SUB_MEM0 => {
                    let a = ((w >> 8) & 4095) as i64;
                    let c = ((w >> 32) & 0xFFF) as i64;
                    let sub = c & 0xF;
                    var ea: u64 = if mem0_is64 { fregs[a] } else { fregs[a] & 0xFFFFFFFF };
                    if (c & 0x10) != 0 {
                        let sum = ea + consts[(w >> 44) as i64];
                        if sum < ea { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                        ea = sum;
                    }
                    let v = fregs[((w >> 20) & 4095) as i64];
                    if sub == 0 {
                        if ea < mem0_len {
                            if mem0_flat {
                                let wi = (ea >> 2) as i64;
                                let sh = ((ea & 3) * 8) as u32;
                                let mask = ~((0xFF as u32) << sh);
                                mem0[wi] = (mem0[wi] & mask) | (((v as! u32) & 0xFF) << sh);
                                continue;
                            } else {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    if pbase >= 0 {
                                        mem_chunks[pbase + ((ea & ((MEM_CHUNK_SIZE as u64) - 1)) as i64)] = v as! u8;
                                        continue;
                                    }
                                    if (v as! u8) == 0 { continue; }
                                }
                            }
                        }
                    } else if sub == 1 {
                        if mem0_flat {
                            if (ea & 3) <= 2 && ea <= mem0_len && 2 <= mem0_len - ea {
                                let wi = (ea >> 2) as i64;
                                let sh = ((ea & 3) * 8) as u32;
                                let mask = ~((0xFFFF as u32) << sh);
                                mem0[wi] = (mem0[wi] & mask) | (((v as! u32) & 0xFFFF) << sh);
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if ea <= mem0_len && 2 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 2 {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    if pbase >= 0 {
                                        let p = pbase + (off as i64);
                                        mem_chunks[p] = v as! u8;
                                        mem_chunks[p + 1] = (v >> 8) as! u8;
                                        continue;
                                    }
                                    if (v as! u16) == 0 { continue; }
                                }
                            }
                        }
                    } else if sub >= 2 {
                        if mem0_flat {
                            if (ea & 3) == 0 && ea <= mem0_len && 4 <= mem0_len - ea {
                                mem0[(ea >> 2) as i64] = v as! u32;
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if ea <= mem0_len && 4 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 4 {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    if pbase >= 0 {
                                        write_slice_u32(mem_chunks, pbase + (off as i64), v as! u32);
                                        continue;
                                    }
                                    if (v as! u32) == 0 { continue; }
                                }
                            }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_MEM_FUSED_I32 => {
                    if (w >> 44) == 0 {
                        let ea: u64 = if mem0_is64 { fregs[((w >> 8) & 4095) as i64] } else { fregs[((w >> 8) & 4095) as i64] & 0xFFFFFFFF };
                        let val = (fregs[((w >> 32) & 4095) as i64] as! u32) + (fregs[((w >> 20) & 4095) as i64] as! u32);
                        if mem0_flat {
                            if (ea & 3) == 0 && ea <= mem0_len && 4 <= mem0_len - ea {
                                mem0[(ea >> 2) as i64] = val;
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if ea <= mem0_len && 4 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 4 {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    if pbase >= 0 {
                                        write_slice_u32(mem_chunks, pbase + (off as i64), val);
                                        continue;
                                    }
                                    if val == 0 { continue; }
                                }
                            }
                        }
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    } else {
                        let ea: u64 = if mem0_is64 { fregs[((w >> 20) & 4095) as i64] } else { fregs[((w >> 20) & 4095) as i64] & 0xFFFFFFFF };
                        if mem0_flat {
                            if (ea & 3) == 0 && ea <= mem0_len && 4 <= mem0_len - ea {
                                fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 32) & 4095) as i64] as! u32) + mem0[(ea >> 2) as i64]) as u64;
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if ea <= mem0_len && 4 <= mem0_len - ea && off <= (MEM_CHUNK_SIZE as u64) - 4 {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    let v: u32 = if pbase >= 0 { binary::u32le(mem_chunks, pbase + (off as i64)) } else { 0 };
                                    fregs[((w >> 8) & 4095) as i64] = ((fregs[((w >> 32) & 4095) as i64] as! u32) + v) as u64;
                                    continue;
                                }
                            }
                        }
                        cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                        return 1, 0;
                    }
                },
                FOP_MEM_BULK => {
                    let dst = if mem0_is64 { fregs[((w >> 8) & 4095) as i64] } else { fregs[((w >> 8) & 4095) as i64] & 0xFFFFFFFF };
                    let n = if mem0_is64 { fregs[((w >> 32) & 4095) as i64] } else { fregs[((w >> 32) & 4095) as i64] & 0xFFFFFFFF };
                    if (w >> 44) == 0 {
                        let src = if mem0_is64 { fregs[((w >> 20) & 4095) as i64] } else { fregs[((w >> 20) & 4095) as i64] & 0xFFFFFFFF };
                        if dst <= mem0_len && n <= mem0_len - dst && src <= mem0_len && n <= mem0_len - src {
                            if n == 0 { continue; }
                            if mem0_flat {
                                if (dst & 3) == 0 && (src & 3) == 0 && (n & 3) == 0 {
                                    let di = (dst >> 2) as i64;
                                    let si = (src >> 2) as i64;
                                    let cnt = (n >> 2) as i64;
                                    mem0[di..di+cnt].move_from(mem0[si..si+cnt]);
                                    continue;
                                }
                            } else {
                                let doff = dst & ((MEM_CHUNK_SIZE as u64) - 1);
                                let soff = src & ((MEM_CHUNK_SIZE as u64) - 1);
                                if n <= (MEM_CHUNK_SIZE as u64) - doff && n <= (MEM_CHUNK_SIZE as u64) - soff {
                                    let didx = dst >> MEM_CHUNK_SHIFT;
                                    let sidx = src >> MEM_CHUNK_SHIFT;
                                    if didx < (mem0_pages.len as u64) && sidx < (mem0_pages.len as u64) {
                                        let db = mem0_pages[didx as i64];
                                        let sb = mem0_pages[sidx as i64];
                                        if db >= 0 && sb >= 0 {
                                            let dp = db + (doff as i64);
                                            let sp = sb + (soff as i64);
                                            let len = n as i64;
                                            mem_chunks[dp..dp+len].move_from(mem_chunks[sp..sp+len]);
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        let val = fregs[((w >> 20) & 4095) as i64] as! u8;
                        if dst <= mem0_len && n <= mem0_len - dst {
                            if n == 0 { continue; }
                            if mem0_flat {
                                if (dst & 3) == 0 && (n & 3) == 0 {
                                    let di = (dst >> 2) as i64;
                                    let cnt = (n >> 2) as i64;
                                    fill_span(mem0[di..di+cnt], (val as u32) * 0x01010101);
                                    continue;
                                }
                            } else {
                                let doff = dst & ((MEM_CHUNK_SIZE as u64) - 1);
                                if n <= (MEM_CHUNK_SIZE as u64) - doff {
                                    let didx = dst >> MEM_CHUNK_SHIFT;
                                    if didx < 65536 {
                                        let db: i64 = if (didx as i64) < mem0_pages.len { mem0_pages[didx as i64] } else { -1 };
                                        if db >= 0 {
                                            let dp = db + (doff as i64);
                                            fill_span(mem_chunks[dp..dp+(n as i64)], val);
                                            continue;
                                        }
                                        if val == 0 { continue; }
                                    }
                                }
                            }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_GLOBAL => {
                    let gidx = global_indices[(w >> 44) as i64] as i64;
                    if ((w >> 20) & 1) == 0 {
                        fregs[((w >> 8) & 4095) as i64] = globals[gidx].val.lo;
                    } else {
                        globals[gidx].val.lo = fregs[((w >> 8) & 4095) as i64];
                    }
                },
                FOP_F32_ADD => {
                    fregs[((w >> 8) & 4095) as i64] = binary::bits_of_f32(
                        binary::f32_of_bits(fregs[((w >> 20) & 4095) as i64] as! u32)
                        + binary::f32_of_bits(fregs[((w >> 32) & 4095) as i64] as! u32)
                    ) as u64;
                },
                FOP_F32_SUB => {
                    fregs[((w >> 8) & 4095) as i64] = binary::bits_of_f32(
                        binary::f32_of_bits(fregs[((w >> 20) & 4095) as i64] as! u32)
                        - binary::f32_of_bits(fregs[((w >> 32) & 4095) as i64] as! u32)
                    ) as u64;
                },
                FOP_F32_MUL => {
                    fregs[((w >> 8) & 4095) as i64] = binary::bits_of_f32(
                        binary::f32_of_bits(fregs[((w >> 20) & 4095) as i64] as! u32)
                        * binary::f32_of_bits(fregs[((w >> 32) & 4095) as i64] as! u32)
                    ) as u64;
                },
                FOP_CMP_F32 => {
                    fregs[((w >> 8) & 4095) as i64] = fast_cmp_f32(fregs[((w >> 20) & 4095) as i64] as! u32, fregs[((w >> 32) & 4095) as i64] as! u32, (w >> 44) as i64);
                },
                FOP_FLOAT_MISC => {
                    let aux = (w >> 44) as i64;
                    if aux < 16 {
                        let ab = fregs[((w >> 20) & 4095) as i64] as! u32;
                        if aux == 7 {
                            let a = binary::f32_of_bits(ab);
                            let b = binary::f32_of_bits(fregs[((w >> 32) & 4095) as i64] as! u32);
                            fregs[((w >> 8) & 4095) as i64] = binary::bits_of_f32(a / b) as u64;
                        } else if aux == 8 {
                            fregs[((w >> 8) & 4095) as i64] = (ab & 0x7FFFFFFF) as u64;
                        } else if aux == 9 {
                            fregs[((w >> 8) & 4095) as i64] = (ab ^ 0x80000000) as u64;
                        } else if aux == 10 {
                            fregs[((w >> 8) & 4095) as i64] = binary::bits_of_f32(sqrt(binary::f32_of_bits(ab) as f64) as f32) as u64;
                        } else {
                            fregs[((w >> 8) & 4095) as i64] = fast_f32_misc(ab, fregs[((w >> 32) & 4095) as i64] as! u32, aux);
                        }
                    } else {
                        fregs[((w >> 8) & 4095) as i64] = fast_f64_op(fregs[((w >> 20) & 4095) as i64], fregs[((w >> 32) & 4095) as i64], aux - 16);
                    }
                },
                FOP_VEC => {
                    let a = ((w >> 8) & 2047) as i64;
                    let b = ((w >> 20) & 2047) as i64;
                    let c = ((w >> 32) & 2047) as i64;
                    let sub = ((w >> 44) & 255) as! u16;
                    let lo = fregs[b];
                    let hi = fregs[b + 1792];
                    if sub == 17 || sub == 19 {
                        let x = (lo & 0xFFFFFFFF) | (lo << 32);
                        fregs[a] = x;
                        fregs[a + 1792] = x;
                    } else if sub == 27 {
                        fregs[a] = v128_get_u32(lo, hi, c);
                    } else if sub == 77 {
                        fregs[a] = ~lo; fregs[a + 1792] = ~hi;
                    } else if sub == 79 {
                        fregs[a] = lo & ~fregs[c]; fregs[a + 1792] = hi & ~fregs[c + 1792];
                    } else if sub == 80 {
                        fregs[a] = lo | fregs[c]; fregs[a + 1792] = hi | fregs[c + 1792];
                    } else if sub == 81 {
                        fregs[a] = lo ^ fregs[c]; fregs[a + 1792] = hi ^ fregs[c + 1792];
                    } else if sub == 83 {
                        fregs[a] = if (lo | hi) != 0 { 1 } else { 0 };
                    } else if sub == 163 {
                        fregs[a] = if (lo as! u32) != 0 && ((lo >> 32) as! u32) != 0 && (hi as! u32) != 0 && ((hi >> 32) as! u32) != 0 { 1 } else { 0 };
                    } else if sub == 56 {
                        let cl = fregs[c]; let ch = fregs[c + 1792];
                        let r0: u64 = if (lo as! u32) != (cl as! u32) { 0xFFFFFFFF } else { 0 };
                        let r1: u64 = if ((lo >> 32) as! u32) != ((cl >> 32) as! u32) { 0xFFFFFFFF00000000 } else { 0 };
                        let r2: u64 = if (hi as! u32) != (ch as! u32) { 0xFFFFFFFF } else { 0 };
                        let r3: u64 = if ((hi >> 32) as! u32) != ((ch >> 32) as! u32) { 0xFFFFFFFF00000000 } else { 0 };
                        fregs[a] = r0 | r1;
                        fregs[a + 1792] = r2 | r3;
                    } else if sub == 171 {
                        let sh = (fregs[c] as! u32) & 31;
                        fregs[a] = (((lo as! u32) << sh) as u64) | (((((lo >> 32) as! u32) << sh) as u64) << 32);
                        fregs[a + 1792] = (((hi as! u32) << sh) as u64) | (((((hi >> 32) as! u32) << sh) as u64) << 32);
                    } else if sub == 173 {
                        let sh = (fregs[c] as! u32) & 31;
                        fregs[a] = (((lo as! u32) >> sh) as u64) | (((((lo >> 32) as! u32) >> sh) as u64) << 32);
                        fregs[a + 1792] = (((hi as! u32) >> sh) as u64) | (((((hi >> 32) as! u32) >> sh) as u64) << 32);
                    } else if sub == 224 {
                        fregs[a] = lo & 0x7FFFFFFF7FFFFFFF;
                        fregs[a + 1792] = hi & 0x7FFFFFFF7FFFFFFF;
                    } else if sub == 225 {
                        fregs[a] = lo ^ 0x8000000080000000;
                        fregs[a + 1792] = hi ^ 0x8000000080000000;
                    } else if sub == 137 {
                        let t = lo >> 32;
                        fregs[a] = (lo & 0xFF) | ((lo & 0xFF00) << 8) | ((lo & 0xFF0000) << 16) | ((lo & 0xFF000000) << 24);
                        fregs[a + 1792] = (t & 0xFF) | ((t & 0xFF00) << 8) | ((t & 0xFF0000) << 16) | ((t & 0xFF000000) << 24);
                    } else if sub == 169 {
                        let t = lo >> 32;
                        fregs[a] = (lo & 0xFFFF) | ((lo & 0xFFFF0000) << 16);
                        fregs[a + 1792] = (t & 0xFFFF) | ((t & 0xFFFF0000) << 16);
                    } else if sub == 161 {
                        let r0 = ((0 as u32) - (lo as! u32)) as u64;
                        let r1 = ((0 as u32) - ((lo >> 32) as! u32)) as u64;
                        let r2 = ((0 as u32) - (hi as! u32)) as u64;
                        let r3 = ((0 as u32) - ((hi >> 32) as! u32)) as u64;
                        fregs[a] = r0 | (r1 << 32);
                        fregs[a + 1792] = r2 | (r3 << 32);
                    } else {
                        let rl, rh, is_sc = fast_vec_fallback(sub, lo, hi, fregs[c], fregs[c + 1792]);
                        fregs[a] = rl;
                        if !is_sc { fregs[a + 1792] = rh; }
                    }
                },
                FOP_VEC_MEM => {
                    let a = ((w >> 8) & 2047) as i64;
                    let b = ((w >> 20) & 4095) as i64;
                    let sub = ((w >> 32) & 0xFFF) as i64;
                    let base_addr = if mem0_is64 { fregs[b] } else { fregs[b] & 0xFFFFFFFF };
                    let ea = base_addr + consts[(w >> 44) as i64];
                    if ea < base_addr { cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp }; return 1, 0; }
                    let narrow = sub == 9 || sub == 92;
                    let width: u64 = if narrow { 4 } else { 16 };
                    if ea <= mem0_len && width <= mem0_len - ea {
                        if mem0_flat {
                            if (ea & 3) == 0 {
                                let wi = (ea >> 2) as i64;
                                if narrow {
                                    let x = mem0[wi] as u64;
                                    if sub == 9 {
                                        let p = x | (x << 32);
                                        fregs[a] = p;
                                        fregs[a + 1792] = p;
                                    } else {
                                        fregs[a] = x;
                                        fregs[a + 1792] = 0;
                                    }
                                } else if sub == 11 {
                                    let lo = fregs[a];
                                    let hi = fregs[a + 1792];
                                    mem0[wi] = lo as! u32;
                                    mem0[wi + 1] = (lo >> 32) as! u32;
                                    mem0[wi + 2] = hi as! u32;
                                    mem0[wi + 3] = (hi >> 32) as! u32;
                                } else {
                                    fregs[a] = (mem0[wi] as u64) | ((mem0[wi + 1] as u64) << 32);
                                    fregs[a + 1792] = (mem0[wi + 2] as u64) | ((mem0[wi + 3] as u64) << 32);
                                }
                                continue;
                            }
                        } else {
                            let off = ea & ((MEM_CHUNK_SIZE as u64) - 1);
                            if width <= (MEM_CHUNK_SIZE as u64) - off {
                                let idx = ea >> MEM_CHUNK_SHIFT;
                                if idx < 65536 {
                                    let pbase: i64 = if (idx as i64) < mem0_pages.len { mem0_pages[idx as i64] } else { -1 };
                                    if pbase >= 0 {
                                        let p = pbase + (off as i64);
                                        if narrow {
                                            let x = binary::u32le(mem_chunks, p) as u64;
                                            if sub == 9 {
                                                let v = x | (x << 32);
                                                fregs[a] = v;
                                                fregs[a + 1792] = v;
                                            } else {
                                                fregs[a] = x;
                                                fregs[a + 1792] = 0;
                                            }
                                        } else if sub == 11 {
                                            write_slice_u64(mem_chunks, p, fregs[a]);
                                            write_slice_u64(mem_chunks, p + 8, fregs[a + 1792]);
                                        } else {
                                            fregs[a] = binary::u64le(mem_chunks, p);
                                            fregs[a + 1792] = binary::u64le(mem_chunks, p + 8);
                                        }
                                        continue;
                                    } else if sub != 11 || (fregs[a] == 0 && fregs[a + 1792] == 0) {
                                        if sub != 11 {
                                            fregs[a] = 0;
                                            fregs[a + 1792] = 0;
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
                FOP_V_MOV => {
                    let a = ((w >> 8) & 2047) as i64;
                    let b = ((w >> 20) & 2047) as i64;
                    if ((w >> 19) & 1) == 0 {
                        let aux = (w >> 44) as i64;
                        if aux == 0 {
                            fregs[a] = fregs[b];
                            fregs[a + 1792] = fregs[b + 1792];
                        } else if aux == 1 {
                            let al = fregs[b];
                            fregs[a] = al & 0xFFFFFFFF;
                            fregs[a + 1792] = al >> 32;
                        } else {
                            let ah = fregs[b + 1792];
                            fregs[a] = ah & 0xFFFFFFFF;
                            fregs[a + 1792] = ah >> 32;
                        }
                    } else {
                        let v = fregs[((w >> 32) & 4095) as i64] & 0xFFFFFFFF;
                        let lane = ((w >> 44) & 3) as i64;
                        var lo = fregs[b];
                        var hi = fregs[b + 1792];
                        if lane == 0 { lo = (lo & 0xFFFFFFFF00000000) | v; }
                        else if lane == 1 { lo = (lo & 0x00000000FFFFFFFF) | (v << 32); }
                        else if lane == 2 { hi = (hi & 0xFFFFFFFF00000000) | v; }
                        else { hi = (hi & 0x00000000FFFFFFFF) | (v << 32); }
                        fregs[a] = lo;
                        fregs[a + 1792] = hi;
                    }
                },
                FOP_V_SELECT => {
                    let a = ((w >> 8) & 2047) as i64;
                    let b = ((w >> 20) & 2047) as i64;
                    let mode = ((((w >> 19) & 1) << 1) | ((w >> 31) & 1)) as i64;
                    if mode == 0 {
                        let c = ((w >> 32) & 2047) as i64;
                        let m = ((w >> 44) & 2047) as i64;
                        let ml = fregs[m]; let mh = fregs[m + 1792];
                        fregs[a] = (fregs[b] & ml) | (fregs[c] & ~ml);
                        fregs[a + 1792] = (fregs[b + 1792] & mh) | (fregs[c + 1792] & ~mh);
                    } else if mode == 1 {
                        let src = if (fregs[((w >> 32) & 4095) as i64] as! u32) != 0 { b } else { ((w >> 44) & 2047) as i64 };
                        fregs[a] = fregs[src];
                        fregs[a + 1792] = fregs[src + 1792];
                    } else {
                        let c = ((w >> 32) & 2047) as i64;
                        let m = (w >> 44) as i64;
                        let al = fregs[b]; let ah = fregs[b + 1792];
                        let bl = fregs[c]; let bh = fregs[c + 1792];
                        fregs[a] = fast_vec_lane_u32(al, ah, bl, bh, m & 7) | (fast_vec_lane_u32(al, ah, bl, bh, (m >> 3) & 7) << 32);
                        fregs[a + 1792] = fast_vec_lane_u32(al, ah, bl, bh, (m >> 6) & 7) | (fast_vec_lane_u32(al, ah, bl, bh, (m >> 9) & 7) << 32);
                    }
                },
                FOP_V_I_BIN => {
                    let a = ((w >> 8) & 2047) as i64;
                    let b = ((w >> 20) & 2047) as i64;
                    let aux = (w >> 44) as i64;
                    if aux == 0 {
                        let c = ((w >> 32) & 2047) as i64;
                        let al = fregs[b]; let bl = fregs[c];
                        fregs[a] = (((al as! u32) + (bl as! u32)) as u64) | (((((al >> 32) as! u32) + ((bl >> 32) as! u32)) as u64) << 32);
                        let ah = fregs[b + 1792]; let bh = fregs[c + 1792];
                        fregs[a + 1792] = (((ah as! u32) + (bh as! u32)) as u64) | (((((ah >> 32) as! u32) + ((bh >> 32) as! u32)) as u64) << 32);
                    } else if aux == 1 {
                        let c = ((w >> 32) & 2047) as i64;
                        let al = fregs[b]; let bl = fregs[c];
                        fregs[a] = (((al as! u32) - (bl as! u32)) as u64) | (((((al >> 32) as! u32) - ((bl >> 32) as! u32)) as u64) << 32);
                        let ah = fregs[b + 1792]; let bh = fregs[c + 1792];
                        fregs[a + 1792] = (((ah as! u32) - (bh as! u32)) as u64) | (((((ah >> 32) as! u32) - ((bh >> 32) as! u32)) as u64) << 32);
                    } else if aux == 2 {
                        let c = ((w >> 32) & 2047) as i64;
                        let al = fregs[b]; let bl = fregs[c];
                        fregs[a] = (((al as! u32) * (bl as! u32)) as u64) | (((((al >> 32) as! u32) * ((bl >> 32) as! u32)) as u64) << 32);
                        let ah = fregs[b + 1792]; let bh = fregs[c + 1792];
                        fregs[a + 1792] = (((ah as! u32) * (bh as! u32)) as u64) | (((((ah >> 32) as! u32) * ((bh >> 32) as! u32)) as u64) << 32);
                    } else if aux == 3 {
                        let c = ((w >> 32) & 2047) as i64;
                        let al = fregs[b]; let bl = fregs[c];
                        let m0: u64 = if (al as! u32) == (bl as! u32) { 0xFFFFFFFF } else { 0 };
                        let m1: u64 = if ((al >> 32) as! u32) == ((bl >> 32) as! u32) { 0xFFFFFFFF00000000 } else { 0 };
                        fregs[a] = m0 | m1;
                        let ah = fregs[b + 1792]; let bh = fregs[c + 1792];
                        let m2: u64 = if (ah as! u32) == (bh as! u32) { 0xFFFFFFFF } else { 0 };
                        let m3: u64 = if ((ah >> 32) as! u32) == ((bh >> 32) as! u32) { 0xFFFFFFFF00000000 } else { 0 };
                        fregs[a + 1792] = m2 | m3;
                    } else if aux == 4 {
                        let c = ((w >> 32) & 2047) as i64;
                        fregs[a] = fregs[b] & fregs[c];
                        fregs[a + 1792] = fregs[b + 1792] & fregs[c + 1792];
                    } else if aux == 5 {
                        let c = ((w >> 32) & 2047) as i64;
                        fregs[a] = fregs[b] + fregs[c];
                        fregs[a + 1792] = fregs[b + 1792] + fregs[c + 1792];
                    } else if aux == 6 {
                        let c = ((w >> 32) & 2047) as i64;
                        let al = fregs[b]; let bl = fregs[c];
                        fregs[a] = (al & 0xFFFFFFFF) * (bl & 0xFFFFFFFF);
                        fregs[a + 1792] = (al >> 32) * (bl >> 32);
                    } else if aux == 7 {
                        let c = ((w >> 32) & 2047) as i64;
                        let ah = fregs[b + 1792]; let bh = fregs[c + 1792];
                        fregs[a] = (ah & 0xFFFFFFFF) * (bh & 0xFFFFFFFF);
                        fregs[a + 1792] = (ah >> 32) * (bh >> 32);
                    } else if aux == 8 {
                        let sh = ((w >> 32) & 31) as u32;
                        let al = fregs[b];
                        fregs[a] = (((al as! u32) >> sh) as u64) | (((((al >> 32) as! u32) >> sh) as u64) << 32);
                        let ah = fregs[b + 1792];
                        fregs[a + 1792] = (((ah as! u32) >> sh) as u64) | (((((ah >> 32) as! u32) >> sh) as u64) << 32);
                    } else {
                        let sh = ((w >> 32) & 63) as u64;
                        fregs[a] = fregs[b] >> sh;
                        fregs[a + 1792] = fregs[b + 1792] >> sh;
                    }
                },
                FOP_V_F32X4_BIN => {
                    let a = ((w >> 8) & 2047) as i64;
                    let b = ((w >> 20) & 2047) as i64;
                    let c = ((w >> 32) & 2047) as i64;
                    let aux = (w >> 44) as i64;
                    let al = fregs[b]; let ah = fregs[b + 1792];
                    let bl = fregs[c]; let bh = fregs[c + 1792];
                    if aux == 0 {
                        let r0 = binary::bits_of_f32(binary::f32_of_bits(al as! u32) + binary::f32_of_bits(bl as! u32)) as u64;
                        let r1 = binary::bits_of_f32(binary::f32_of_bits((al >> 32) as! u32) + binary::f32_of_bits((bl >> 32) as! u32)) as u64;
                        let r2 = binary::bits_of_f32(binary::f32_of_bits(ah as! u32) + binary::f32_of_bits(bh as! u32)) as u64;
                        let r3 = binary::bits_of_f32(binary::f32_of_bits((ah >> 32) as! u32) + binary::f32_of_bits((bh >> 32) as! u32)) as u64;
                        fregs[a] = r0 | (r1 << 32);
                        fregs[a + 1792] = r2 | (r3 << 32);
                    } else if aux == 1 {
                        let r0 = binary::bits_of_f32(binary::f32_of_bits(al as! u32) - binary::f32_of_bits(bl as! u32)) as u64;
                        let r1 = binary::bits_of_f32(binary::f32_of_bits((al >> 32) as! u32) - binary::f32_of_bits((bl >> 32) as! u32)) as u64;
                        let r2 = binary::bits_of_f32(binary::f32_of_bits(ah as! u32) - binary::f32_of_bits(bh as! u32)) as u64;
                        let r3 = binary::bits_of_f32(binary::f32_of_bits((ah >> 32) as! u32) - binary::f32_of_bits((bh >> 32) as! u32)) as u64;
                        fregs[a] = r0 | (r1 << 32);
                        fregs[a + 1792] = r2 | (r3 << 32);
                    } else if aux == 2 {
                        let r0 = binary::bits_of_f32(binary::f32_of_bits(al as! u32) * binary::f32_of_bits(bl as! u32)) as u64;
                        let r1 = binary::bits_of_f32(binary::f32_of_bits((al >> 32) as! u32) * binary::f32_of_bits((bl >> 32) as! u32)) as u64;
                        let r2 = binary::bits_of_f32(binary::f32_of_bits(ah as! u32) * binary::f32_of_bits(bh as! u32)) as u64;
                        let r3 = binary::bits_of_f32(binary::f32_of_bits((ah >> 32) as! u32) * binary::f32_of_bits((bh >> 32) as! u32)) as u64;
                        fregs[a] = r0 | (r1 << 32);
                        fregs[a + 1792] = r2 | (r3 << 32);
                    } else {
                        let rl, rh = fast_v_f32x4_other(aux, al, ah, bl, bh);
                        fregs[a] = rl;
                        fregs[a + 1792] = rh;
                    }
                },
                _ => {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                },
            }
    }
    return 0, 0;
}

fn fast_page(s: const Store&, pages: WordPages&, index: u64) -> i64 {
    let slot = fast_page_slot(index);
    if pages.tags[slot] == index+1 { return pages.bases[slot]; }
    let base = mem_find_chunk(s,0,index);
    if base >= 0 {
        pages.tags[slot] = index+1;
        pages.bases[slot] = base;
    }
    return base;
}

// Inline the checked access as well as binary::u32le so individual
// loads stay in the register loop alongside grouped loads.
inline fn fast_load_word(s: const Store&, pages: WordPages&, ea: u64) -> u32,bool {
    let off = ea & ((MEM_CHUNK_SIZE as u64)-1);
    if s.mems[0].is_flat0 || off > (MEM_CHUNK_SIZE as u64)-4 { return mem_try_load_u32(s,0,ea); }
    if !mem_check_range(s,0,ea,4) { return 0,false; }
    let base = fast_page(s,pages,ea >> MEM_CHUNK_SHIFT);
    if base < 0 { return 0,true; }
    return binary::u32le(s.mem_chunks,base+(off as i64)),true;
}

fn fast_store_word(s: Store&, pages: WordPages&, ea: u64, v: u32) -> bool {
    let off = ea & ((MEM_CHUNK_SIZE as u64)-1);
    if s.mems[0].is_flat0 || off > (MEM_CHUNK_SIZE as u64)-4 { return mem_try_store_u32(s,0,ea,v); }
    if !mem_check_range(s,0,ea,4) { return false; }
    let index = ea >> MEM_CHUNK_SHIFT;
    var base = fast_page(s,pages,index);
    if base < 0 {
        if v == 0 { return true; }
        base = mem_ensure_chunk(s,0,index);
        let slot = fast_page_slot(index);
        pages.tags[slot] = index+1;
        pages.bases[slot] = base;
    }
    write_chunk_u32(s,base+(off as i64),v);
    return true;
}

fn vec_shuffle(al: u64, ah: u64, bl: u64, bh: u64, ml: u64, mh: u64) -> u64,u64 {
    var lo: u64 = 0;
    var hi: u64 = 0;
    for k in 16 {
        let sel = v128_get_u8(ml,mh,k);
        let byte = if sel < 16 { v128_get_u8(al,ah,sel) } else { v128_get_u8(bl,bh,sel-16) };
        v128_set_u8(lo,hi,k,byte);
    }
    return lo,hi;
}

fn vec_shift(sub: u16) -> bool {
    (sub >= 107 && sub <= 109) || (sub >= 139 && sub <= 141) ||
        (sub >= 171 && sub <= 173) || (sub >= 203 && sub <= 205)
}

fn vec_reduction(sub: u16) -> bool {
    sub == 83 || sub == 99 || sub == 100 || sub == 131 || sub == 132 ||
        sub == 163 || sub == 164 || sub == 195 || sub == 196
}

fn fast_exec_loop(eng: Engine&, s: Store&, inst_id: i64, g_bi: i64, cursor: FastCursor&,
    remaining: i64&, ret_val: u64&, mem0_is64: bool, pages: WordPages&, single_step: bool) -> RunOutcome, bool, i64 {
    let max_depth = s.limits.max_call_depth - s.frames.len - 1;
    let local_budget = local_slot_limit(s.limits)-s.locals.len;
    let stack_budget = s.limits.max_stack_height - s.stack.len;
    let label_budget = remaining_labels(s);
    let loop_region = g_bi < 0;

    // Bind local slice views so inner dispatch avoids Store/Engine struct reloads.
    let code: const u64[:] = eng.fast_code;
    let consts: const u64[:] = eng.fast_consts;
    let regs: u64[:] = s.fast_regs;
    let ret_ip: i64[:] = s.fast_ret_ip;
    let ret_fp: i64[:] = s.fast_ret_fp;
    let ret_dst: i64[:] = s.fast_ret_dst;

    var ip = cursor.ip;
    var fp = cursor.fp;
    var csp = cursor.csp;

    while true {
        if remaining >= 0 {
            if remaining == 0 {
                cursor = FastCursor { ip: ip, fp: fp, csp: csp };
                return RunOutcome { kind: OutcomeKind.Paused, .. }, true, 0;
            }
            remaining -= 1;
        }
        let w = code[ip];
        ip += 1;
        let op = (w & 0xFF) as! u8;
        let a = ((w >> 8) & 0xFFF) as i64;
        let b = ((w >> 20) & 0xFFF) as i64;
        let c = ((w >> 32) & 0xFFF) as i64;
        let aux = ((w >> 44) & 0xFFFFF) as i64;

        match op {
            0 => {
                // FOP_CONTROL already completed; consumes no guest quantum.
                if remaining >= 0 { remaining += 1; }
            },
            FOP_MOV => { regs[fp + a] = regs[fp + b]; },
            FOP_CONST_S20 => { regs[fp + a] = s20_of(w >> 44) as! u64; },
            FOP_CONST_POOL => { regs[fp + a] = consts[aux]; },
            FOP_BR => { ip = aux; },
            FOP_BR_IF_Z_NZ => {
                if ((regs[fp+a] as! u32) != 0) != ((b & 1) != 0) { ip = aux; }
            },
            FOP_BR_IF_S_I32_IMM => {
                let imm = (if (c & 0x800) != 0 { c - 0x1000 } else { c }) as! i32;
                if ((regs[fp+a] as! i32) < imm) != ((b & 1) != 0) { ip = aux; }
            },
            FOP_BR_IF_LT_U_I32_CONST => { if (regs[fp + a] as! u32) < (consts[b] as! u32) { ip = aux; } },
            FOP_BR_IF_S_I32 => {
                if ((regs[fp+a] as! i32) < (regs[fp+b] as! i32)) != ((c & 1) != 0) { ip = aux; }
            },
            FOP_BR_IF_U_I32 => {
                if ((regs[fp+a] as! u32) < (regs[fp+b] as! u32)) != ((c & 1) != 0) { ip = aux; }
            },
            FOP_BR_IF_EQ_I32 => {
                if ((regs[fp+a] as! u32) == (regs[fp+b] as! u32)) != ((c & 1) != 0) { ip = aux; }
            },
            FOP_BR_IF_I64 => {
                let lv = regs[fp+a];
                let k = c & 3;
                var take = false;
                if k == 0 { take = lv < consts[b]; }
                else if k == 1 { take = (lv as! i64) < (consts[b] as! i64); }
                else if k == 2 { take = lv < regs[fp+b]; }
                else { take = lv >= regs[fp+b]; }
                if take { ip = aux; }
            },
            FOP_BR_IF_F => {
                let cond: u64 = if (c & 16) == 0 {
                    fast_cmp_f32(regs[fp+a] as! u32, regs[fp+b] as! u32, c & 7)
                } else {
                    fast_cmp_f64(regs[fp+a], regs[fp+b], c & 7)
                };
                if (cond != 0) != ((c & 8) != 0) { ip = aux; }
            },
            FOP_BR_TABLE => { ip = fast_table_target(code,regs,fp,ip,w); },
            FOP_STEP32 => {
                let v = (regs[fp + a] as! u32) + (s12_of(w >> 32) as! u32);
                regs[fp + a] = v as u64;
                if v < (consts[b] as! u32) { ip = aux; }
            },
            FOP_STEP64 => {
                let v = regs[fp + a] + (s12_of(w >> 32) as! u64);
                regs[fp + a] = v;
                if v < consts[b] { ip = aux; }
            },
            FOP_ACC_STEP64 => {
                var acc = regs[fp + a];
                var ctr = regs[fp + b];
                let step = s20_of(w >> 44) as! u64;
                let bound = consts[c];
                if remaining < 0 {
                    loop {
                        acc += ctr;
                        ctr += step;
                        if ctr >= bound { break; }
                    }
                    regs[fp + a] = acc;
                    regs[fp + b] = ctr;
                } else {
                    acc += ctr;
                    ctr += step;
                    regs[fp + a] = acc;
                    regs[fp + b] = ctr;
                    if ctr < bound { ip -= 1; }
                }
            },
            FOP_MEM_STEP32 => {
                let bound = consts[aux] as! u32;
                let bound_u64 = bound as u64;
                if (c & 1) == 0 {
                    var idx = regs[fp+a] as! u32;
                    let bv = regs[fp+b] as! u32;
                    while idx < bound {
                        let ea = idx as u64;
                        let err = mem_store_u32(s, 0, ea, idx + bv);
                        if err.kind != wtype::ErrorKind.None { return fast_trap(eng, s, inst_id, loop_region, ip, csp, err); }
                        idx += 4;
                    }
                    regs[fp+a] = idx as u64;
                } else {
                    var sum = regs[fp+a] as! u32;
                    var idx = regs[fp+b] as! u32;
                    while idx < bound {
                        let v, err = mem_load_u32(s, 0, idx as u64);
                        if err.kind != wtype::ErrorKind.None { return fast_trap(eng, s, inst_id, loop_region, ip, csp, err); }
                        sum += v;
                        idx += 4;
                    }
                    regs[fp+a] = sum as u64;
                    regs[fp+b] = idx as u64;
                }
            },
            FOP_RET1 => {
                let rv = regs[fp + a];
                if csp == 0 {
                    ret_val = rv;
                    break;
                }
                csp -= 1;
                regs[ret_dst[csp]] = rv;
                fp = ret_fp[csp];
                ip = ret_ip[csp];
            },
            FOP_RET_V => {
                if csp == 0 {
                    return RunOutcome { kind: OutcomeKind.Returned, .. }, true, 0;
                }
                csp -= 1;
                let dst = ret_dst[csp];
                for k in 0..b { regs[dst + k] = regs[fp + a + k]; }
                fp = ret_fp[csp];
                ip = ret_ip[csp];
            },
            FOP_CALL1_FAST => {
                if csp >= max_depth {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
                }
                let nfp = fp + c;
                if nfp+64 > local_budget {
                    let cf = eng.fast_fns[fast_body_at(eng,aux)];
                    if nfp+cf.nparams+cf.nlocals > local_budget && !fast_locals_fit(eng,s,loop_region,csp,ip-1,local_budget-(cf.nparams+cf.nlocals)) {
                        return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"active local slots limit"), .. },true,0;
                    }
                }
                if nfp + FAST_REG_WIN > regs.len || csp >= ret_ip.len {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if remaining >= 0 { remaining += 1; }
                    return RunOutcome {}, true, nfp + FAST_REG_WIN;
                }
                regs[nfp] = regs[fp + b];
                ret_ip[csp] = ip;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + a;
                csp += 1;
                fp = nfp;
                ip = aux;
            },
            FOP_CALL1_SUB_IMM => {
                if csp >= max_depth {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
                }
                let nfp = fp + (c & 63);
                if nfp+64 > local_budget {
                    let cf = eng.fast_fns[fast_body_at(eng,aux)];
                    if nfp+cf.nparams+cf.nlocals > local_budget && !fast_locals_fit(eng,s,loop_region,csp,ip-1,local_budget-(cf.nparams+cf.nlocals)) {
                        return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"active local slots limit"), .. },true,0;
                    }
                }
                if nfp + FAST_REG_WIN > regs.len || csp >= ret_ip.len {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if remaining >= 0 { remaining += 1; }
                    return RunOutcome {}, true, nfp + FAST_REG_WIN;
                }
                regs[nfp] = ((regs[fp + b] as! u32) - ((c >> 6) as! u32)) as u64;
                ret_ip[csp] = ip + 1;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + a;
                csp += 1;
                fp = nfp;
                ip = aux;
            },
            FOP_CALL_BODY, FOP_CALL_INDIRECT => {
                var callee = aux;
                var bump = c;
                if op == FOP_CALL_INDIRECT {
                    let ins = eng.pool.insns[aux];
                    let table = store_inst_table(s,inst_id,ins.b);
                    let raw = regs[fp+c];
                    let slot = if s.tables[table].ty.index_type == wtype::IndexType.I64 { raw } else { raw & 0xffffffff };
                    let rv,err = table_get(s,table,slot);
                    cursor = FastCursor { ip: ip-1, fp: fp, csp: csp };
                    if !wtype::err_is_ok(err) { return fast_trap(eng,s,inst_id,loop_region,ip,csp,err); }
                    if rv.kind == wtype::RefKind.Null {
                        return fast_trap(eng,s,inst_id,loop_region,ip,csp,wtype::err_trap(wtype::TrapCode.NullReference,"null indirect call"));
                    }
                    let fi = s.funcs[rv.idx];
                    if fi.is_host || fi.inst_id != inst_id || fi.type_idx != ins.a { return RunOutcome {},false,0; }
                    callee = eng.modules[fi.mod_id].bodies_start+fi.local_idx;
                    if eng.fast_fns[callee].entry == -1 { return RunOutcome {},true,-callee-1; }
                    if eng.fast_fns[callee].entry < 0 { return RunOutcome {},false,0; }
                    if eng.fast_fns[callee].uses_memory {
                        let _,ok = fast_memory(true,s,inst_id);
                        if !ok { return RunOutcome {},false,0; }
                    }
                    if csp < max_depth {
                        let used_labels = fast_labels_used(eng,s,loop_region,csp,ip-1);
                        if !fast_bounds_fit(eng,callee,max_depth-csp,stack_budget,label_budget-used_labels) {
                            return RunOutcome {},false,0;
                        }
                    }
                    bump = eng.fast_fns[fast_body_at(eng,ip-1)].nregs;
                }
                if csp >= max_depth {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
                }
                let nfp = fp + bump;
                let cf = eng.fast_fns[callee];
                let cnparams = cf.nparams;
                let cnlocals = cf.nlocals;
                if nfp+cnparams+cnlocals > local_budget && !fast_locals_fit(eng,s,loop_region,csp,ip-1,local_budget-(cnparams+cnlocals)) {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"active local slots limit"), .. },true,0;
                }
                if nfp + FAST_REG_WIN > regs.len || csp >= ret_ip.len {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if remaining >= 0 { remaining += 1; }
                    return RunOutcome {}, true, nfp + FAST_REG_WIN;
                }
                for k in 0..cnparams {
                    regs[nfp + k] = regs[fp + b + k];
                }
                if cf.needs_zero {
                    for k in cnparams..cnparams + cnlocals {
                        regs[nfp + k] = 0;
                    }
                    if cf.has_v128 {
                        for k in cnparams..cnparams + cnlocals {
                            regs[nfp + k + VHI] = 0;
                        }
                    }
                }
                ret_ip[csp] = ip;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + a;
                csp += 1;
                fp = nfp;
                ip = cf.entry;
            },
            FOP_ADD_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) + (regs[fp + c] as! u32)) as u64; },
            FOP_SUB_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) - (regs[fp + c] as! u32)) as u64; },
            FOP_MUL_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) * (regs[fp + c] as! u32)) as u64; },
            FOP_ADD_I32_IMM => { regs[fp + a] = ((regs[fp + b] as! u32) + (s20_of(w >> 44) as! u32)) as u64; },
            FOP_AND_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) & (regs[fp + c] as! u32)) as u64; },
            FOP_OR_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) | (regs[fp + c] as! u32)) as u64; },
            FOP_SHL_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) << ((regs[fp + c] as! u32) & 31)) as u64; },
            FOP_SHR_U_I32 => { regs[fp + a] = ((regs[fp + b] as! u32) >> ((regs[fp + c] as! u32) & 31)) as u64; },
            FOP_AND_I32_IMM => {
                regs[fp + a] = ((regs[fp + b] as! u32) & (s20_of(w >> 44) as! u32)) as u64;
            },
            FOP_SHL_I32_IMM => {
                regs[fp + a] = ((regs[fp + b] as! u32) << ((aux & 31) as! u32)) as u64;
            },
            FOP_SHR_U_I32_IMM => {
                regs[fp + a] = ((regs[fp + b] as! u32) >> ((aux & 31) as! u32)) as u64;
            },
            FOP_BIT_I32 => {
                let x = regs[fp+b] as! u32;
                let y = regs[fp+c] as! u32;
                var r: u32 = 0;
                if aux == 5 { r = x & y; }
                else if aux == 6 { r = x | y; }
                else if aux == 7 { r = x ^ y; }
                else if aux == 8 { r = x << (y & 31); }
                else if aux == 9 { r = ((x as! i32) >> ((y & 31) as! i32)) as! u32; }
                else if aux == 10 { r = x >> (y & 31); }
                else if aux == 0 { r = clz32(x); }
                else if aux == 1 { r = ctz32(x); }
                else if aux == 2 { r = popcnt32(x); }
                else if aux == 3 { r = rotl32(x, y); }
                else { r = rotr32(x, y); }
                regs[fp+a] = r as u64;
            },
            FOP_DIV_REM_I32 => {
                let x = regs[fp + b] as! u32;
                let y = regs[fp + c] as! u32;
                var r: u32 = 0;
                var te = wtype::err_ok();
                if aux == 0 { let v, e = i32_div_s(x as! i32, y as! i32); r = v as! u32; te = e; }
                else if aux == 1 { if y == 0 { te = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); } else { r = x / y; } }
                else if aux == 2 { let v, e = i32_rem_s(x as! i32, y as! i32); r = v as! u32; te = e; }
                else { if y == 0 { te = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); } else { r = x % y; } }
                if !wtype::err_is_ok(te) { return fast_trap(eng, s, inst_id, loop_region, ip, csp, te); }
                regs[fp + a] = r as u64;
            },
            FOP_CMP_I32 => { regs[fp+a] = fast_cmp32(regs[fp+b] as! u32,regs[fp+c] as! u32,aux); },
            FOP_ADD_I64 => { regs[fp + a] = regs[fp + b] + regs[fp + c]; },
            FOP_ADD_I64_IMM => { regs[fp + a] = regs[fp + b] + (s20_of(w >> 44) as! u64); },
            FOP_ALU_I64 => {
                let x = regs[fp+b];
                let y = regs[fp+c];
                var r: u64 = 0;
                if aux == 5 { r = x - y; }
                else if aux == 6 { r = x * y; }
                else if aux == 7 { r = x & y; }
                else if aux == 8 { r = x | y; }
                else if aux == 9 { r = x ^ y; }
                else if aux == 10 { r = x << (y & 63); }
                else if aux == 11 { r = ((x as! i64) >> ((y & 63) as! i64)) as! u64; }
                else if aux == 12 { r = x >> (y & 63); }
                else if aux >= 13 {
                    if y == 0 { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer divide by zero")); }
                    if aux == 13 {
                        if (x as! i64) == (-9223372036854775807 - 1) && (y as! i64) == -1 {
                            return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer overflow"));
                        }
                        r = ((x as! i64) / (y as! i64)) as! u64;
                    } else if aux == 14 { r = x / y; }
                    else if aux == 15 { let rem, _ = i64_rem_s(x as! i64, y as! i64); r = rem as! u64; }
                    else { r = x % y; }
                }
                else if aux == 0 { r = clz64(x); }
                else if aux == 1 { r = ctz64(x); }
                else if aux == 2 { r = popcnt64(x); }
                else if aux == 3 { r = rotl64(x, y); }
                else { r = rotr64(x, y); }
                regs[fp+a] = r;
            },
            FOP_CMP_I64 => { regs[fp+a] = fast_cmp64(regs[fp+b], regs[fp+c], aux); },
            FOP_SELECT => {
                regs[fp + a] = if (regs[fp + c] as! u32) != 0 { regs[fp + b] } else { regs[fp + aux] };
            },
            FOP_CONV => {
                let x = regs[fp+b];
                if aux < 8 {
                    var r: u64 = 0;
                    if aux == 0 || aux == 2 { r = x & 0xFFFFFFFF; }
                    else if aux == 1 || aux == 7 { r = ((x as! i32) as i64) as! u64; }
                    else if aux == 3 { r = ((x as! i8) as! i32 as! u32) as u64; }
                    else if aux == 4 { r = ((x as! i16) as! i32 as! u32) as u64; }
                    else if aux == 5 { r = ((x as! i8) as! i64) as! u64; }
                    else { r = ((x as! i16) as! i64) as! u64; }
                    regs[fp+a] = r;
                } else {
                    let fa = aux - 8;
                    if fa >= 8 {
                        regs[fp+a] = fast_fconv_nontrap(x, fa);
                    } else {
                        let fv: f64 = if fa == 0 || fa == 1 || fa == 4 || fa == 5 {
                            binary::f32_of_bits(x as! u32)
                        } else {
                            binary::f64_of_bits(x)
                        };
                        if is_nan(fv) {
                            return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "invalid conversion to integer"));
                        }
                        if !is_finite(fv) {
                            return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer overflow"));
                        }
                        let t = trunc(fv);
                        if fa == 0 || fa == 2 {
                            if t < -2147483648.0 || t >= 2147483648.0 { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer overflow")); }
                            regs[fp+a] = (((t as! i64) as! i32) as! u32) as u64;
                        } else if fa == 1 || fa == 3 {
                            if t < 0.0 || t >= 4294967296.0 { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer overflow")); }
                            regs[fp+a] = ((t as! i64) as! u32) as u64;
                        } else if fa == 4 || fa == 6 {
                            if t < -9223372036854775808.0 || t >= 9223372036854775808.0 { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer overflow")); }
                            regs[fp+a] = i64_trunc_f64_s_val(t) as! u64;
                        } else {
                            if t < 0.0 || t >= 18446744073709551616.0 { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_new(wtype::ErrorKind.Trap, "integer overflow")); }
                            regs[fp+a] = u64_trunc_f64_u_val(t);
                        }
                    }
                }
            },
            FOP_LOAD_I32_MEM0 => {
                var ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                if (c & 1) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                if c >= 2 && remaining < 0 && !s.mems[0].is_flat0 {
                    let count = (c >> 1)+1;
                    let off = ea & ((MEM_CHUNK_SIZE as u64)-1);
                    let bytes = (count as u64)*4;
                    if ea <= s.mems[0].byte_len && bytes <= s.mems[0].byte_len-ea &&
                        bytes <= (MEM_CHUNK_SIZE as u64)-off {
                        let page = fast_page(s,pages,ea >> MEM_CHUNK_SHIFT);
                        for j in count {
                            let dst = ((code[ip-1+j] >> 8) & 4095) as i64;
                            regs[fp+dst] = if page < 0 { 0 } else { binary::u32le(s.mem_chunks,page+(off as i64)+4*j) as u64 };
                        }
                        ip += count-1;
                    } else {
                        let v,ok = fast_load_word(s,pages,ea);
                        if !ok { return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error()); }
                        regs[fp+a] = v as u64;
                    }
                } else {
                    let v,ok = fast_load_word(s,pages,ea);
                    if !ok { return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error()); }
                    regs[fp+a] = v as u64;
                }
            },
            FOP_LOAD_I64_MEM0 => {
                var ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                if c != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let v,err = mem_load_u64(s,0,ea);
                if !wtype::err_is_ok(err) { return fast_trap(eng,s,inst_id,loop_region,ip,csp,err); }
                regs[fp+a] = v;
            },
            FOP_LOAD_SUB_MEM0 => {
                let sub = c & 0xF;
                var ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                if (c & 0x10) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                if sub >= 8 {
                    let v,ok = fast_load_word(s,pages,ea);
                    if !ok { return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error()); }
                    regs[fp+a] = if sub == 8 { ((v as! i32) as! i64) as! u64 } else { v as u64 };
                } else {
                    var te = wtype::err_ok();
                    var rv: u64 = 0;
                    if sub == 0 { let v, e = mem_load_u8(s, 0, ea); te = e; rv = ((v as! i8) as! i32 as! u32) as u64; }
                    else if sub == 1 { let v, e = mem_load_u8(s, 0, ea); te = e; rv = v as u64; }
                    else if sub == 2 { let v, e = mem_load_u16(s, 0, ea); te = e; rv = ((v as! i16) as! i32 as! u32) as u64; }
                    else if sub == 3 { let v, e = mem_load_u16(s, 0, ea); te = e; rv = v as u64; }
                    else if sub == 4 { let v, e = mem_load_u8(s, 0, ea); te = e; rv = ((v as! i8) as! i64) as! u64; }
                    else if sub == 5 { let v, e = mem_load_u8(s, 0, ea); te = e; rv = v as u64; }
                    else if sub == 6 { let v, e = mem_load_u16(s, 0, ea); te = e; rv = ((v as! i16) as! i64) as! u64; }
                    else { let v, e = mem_load_u16(s, 0, ea); te = e; rv = v as u64; }
                    if !wtype::err_is_ok(te) { return fast_trap(eng, s, inst_id, loop_region, ip, csp, te); }
                    regs[fp + a] = rv;
                }
            },
            FOP_LOAD_I32_IDX => {
                let ea: u64 = ((regs[fp + b] as! u32) + ((regs[fp + c] as! u32) << ((aux & 31) as! u32))) as u64;
                let v,ok = fast_load_word(s,pages,ea);
                if !ok { return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error()); }
                regs[fp + a] = v as u64;
            },
            FOP_STORE_I32_MEM0 => {
                var ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                if (c & 1) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let ok = fast_store_word(s,pages,ea,regs[fp+b] as! u32);
                if !ok { return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error()); }
            },
            FOP_STORE_I64_MEM0 => {
                var ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                if c != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let err = mem_store_u64(s,0,ea,regs[fp+b]);
                if !wtype::err_is_ok(err) { return fast_trap(eng,s,inst_id,loop_region,ip,csp,err); }
            },
            FOP_STORE_SUB_MEM0 => {
                let sub = c & 0xF;
                var ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                if (c & 0x10) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, inst_id, loop_region, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let v = regs[fp + b];
                if sub >= 2 {
                    if !fast_store_word(s,pages,ea,v as! u32) { return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error()); }
                } else {
                    let te = if sub == 0 { mem_store_u8(s,0,ea,v as! u8) } else { mem_store_u16(s,0,ea,v as! u16) };
                    if !wtype::err_is_ok(te) { return fast_trap(eng, s, inst_id, loop_region, ip, csp, te); }
                }
            },
            FOP_MEM_FUSED_I32 => {
                if aux == 0 {
                    let ea = if mem0_is64 { regs[fp+a] } else { regs[fp+a] & 0xFFFFFFFF };
                    let val = (regs[fp+c] as! u32) + (regs[fp+b] as! u32);
                    let err = mem_store_u32(s, 0, ea, val);
                    if err.kind != wtype::ErrorKind.None { return fast_trap(eng, s, inst_id, loop_region, ip, csp, err); }
                } else {
                    let ea = if mem0_is64 { regs[fp+b] } else { regs[fp+b] & 0xFFFFFFFF };
                    let v, err = mem_load_u32(s, 0, ea);
                    if err.kind != wtype::ErrorKind.None { return fast_trap(eng, s, inst_id, loop_region, ip, csp, err); }
                    regs[fp+a] = ((regs[fp+c] as! u32) + v) as u64;
                }
            },
            FOP_MEM_BULK => {
                let dst = if mem0_is64 { regs[fp+a] } else { regs[fp+a] & 0xFFFFFFFF };
                let n = if mem0_is64 { regs[fp+c] } else { regs[fp+c] & 0xFFFFFFFF };
                if aux == 0 {
                    let src = if mem0_is64 { regs[fp+b] } else { regs[fp+b] & 0xFFFFFFFF };
                    let err = mem_copy(s, 0, dst, 0, src, n);
                    if err.kind != wtype::ErrorKind.None { return fast_trap(eng, s, inst_id, loop_region, ip, csp, err); }
                } else {
                    let err = mem_fill(s, 0, dst, regs[fp+b] as! u8, n);
                    if err.kind != wtype::ErrorKind.None { return fast_trap(eng, s, inst_id, loop_region, ip, csp, err); }
                }
            },
            FOP_GLOBAL => {
                let gi = store_inst_global(s, inst_id, aux as u32);
                if (b & 1) == 0 { regs[fp+a] = s.globals[gi].val.lo; }
                else { s.globals[gi].val.lo = regs[fp+a]; }
            },
            FOP_F32_ADD => { regs[fp + a] = binary::bits_of_f32(binary::f32_of_bits(regs[fp + b] as! u32) + binary::f32_of_bits(regs[fp + c] as! u32)) as u64; },
            FOP_F32_SUB => { regs[fp + a] = binary::bits_of_f32(binary::f32_of_bits(regs[fp + b] as! u32) - binary::f32_of_bits(regs[fp + c] as! u32)) as u64; },
            FOP_F32_MUL => { regs[fp + a] = binary::bits_of_f32(binary::f32_of_bits(regs[fp + b] as! u32) * binary::f32_of_bits(regs[fp + c] as! u32)) as u64; },
            FOP_CMP_F32 => { regs[fp + a] = fast_cmp_f32(regs[fp + b] as! u32, regs[fp + c] as! u32, aux); },
            FOP_FLOAT_MISC => {
                if aux < 16 {
                    let ab = regs[fp+b] as! u32;
                    if aux == 7 { regs[fp+a] = binary::bits_of_f32(binary::f32_of_bits(ab) / binary::f32_of_bits(regs[fp+c] as! u32)) as u64; }
                    else if aux == 8 { regs[fp+a] = (ab & 0x7FFFFFFF) as u64; }
                    else if aux == 9 { regs[fp+a] = (ab ^ 0x80000000) as u64; }
                    else if aux == 10 { regs[fp+a] = binary::bits_of_f32(sqrt(binary::f32_of_bits(ab) as f64) as f32) as u64; }
                    else { regs[fp+a] = fast_f32_misc(ab, regs[fp+c] as! u32, aux); }
                } else {
                    regs[fp+a] = fast_f64_op(regs[fp+b], regs[fp+c], aux - 16);
                }
            },
            FOP_VEC => {
                let sub = aux as! u16;
                let vec_op: u16 = 0xfd00 | sub;
                let lo = regs[fp+b];
                let hi = regs[fp+b+VHI];
                if sub == 17 || sub == 19 {
                    let x = (lo & 0xffffffff) | (lo << 32);
                    regs[fp+a] = x;
                    regs[fp+a+VHI] = x;
                } else if sub == 27 { regs[fp+a] = v128_get_u32(lo,hi,c); }
                else if vec_reduction(sub) { regs[fp+a] = eval_simd_to_i32(vec_op,lo,hi); }
                else if wdec::simd_unary(vec_op) {
                    regs[fp+a],regs[fp+a+VHI] = eval_simd_unary(vec_op,lo,hi);
                } else if vec_shift(sub) {
                    regs[fp+a],regs[fp+a+VHI] = eval_simd_shift(vec_op,lo,hi,regs[fp+c] as! u32);
                } else {
                    regs[fp+a],regs[fp+a+VHI] = eval_simd_binary(vec_op,lo,hi,regs[fp+c],regs[fp+c+VHI]);
                }
            },
            FOP_VEC_MEM => {
                let ea,ok = mem_effective_addr(regs[fp+b],consts[aux],mem0_is64);
                if !ok {
                    return fast_trap(eng,s,inst_id,loop_region,ip,csp,wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds,"address overflow"));
                }
                // Validate the entire vector before either half of a store.
                let narrow = c == 9 || c == 92;
                let width: u64 = if narrow { 4 } else { 16 };
                if !mem_check_range(s,0,ea,width) {
                    return fast_trap(eng,s,inst_id,loop_region,ip,csp,mem_bounds_error());
                }
                if narrow {
                    let word,_ = fast_load_word(s,pages,ea);
                    let x = word as u64;
                    regs[fp+a] = x;
                    regs[fp+a+VHI] = 0;
                    if c == 9 {
                        regs[fp+a] = x | (x << 32);
                        regs[fp+a+VHI] = regs[fp+a];
                    }
                } else {
                    let off = ea & ((MEM_CHUNK_SIZE as u64)-1);
                    if !s.mems[0].is_flat0 && off <= (MEM_CHUNK_SIZE as u64)-16 {
                        let index = ea >> MEM_CHUNK_SHIFT;
                        if c == 11 {
                            let lo = regs[fp+a];
                            let hi = regs[fp+a+VHI];
                            var base = fast_page(s,pages,index);
                            if base < 0 {
                                if lo != 0 || hi != 0 {
                                    base = mem_ensure_chunk(s,0,index);
                                    let slot = fast_page_slot(index);
                                    pages.tags[slot] = index+1;
                                    pages.bases[slot] = base;
                                }
                            }
                            if base >= 0 {
                                write_slice_u64(s.mem_chunks, base+(off as i64), lo);
                                write_slice_u64(s.mem_chunks, base+(off as i64)+8, hi);
                            }
                        } else {
                            let base = fast_page(s,pages,index);
                            if base < 0 {
                                regs[fp+a] = 0;
                                regs[fp+a+VHI] = 0;
                            } else {
                                regs[fp+a] = binary::u64le(s.mem_chunks, base+(off as i64));
                                regs[fp+a+VHI] = binary::u64le(s.mem_chunks, base+(off as i64)+8);
                            }
                        }
                    } else if c == 11 {
                        let _ = mem_store_u64(s,0,ea,regs[fp+a]);
                        let _ = mem_store_u64(s,0,ea+8,regs[fp+a+VHI]);
                    } else {
                        let lo,_ = mem_load_u64(s,0,ea);
                        let hi,_ = mem_load_u64(s,0,ea+8);
                        regs[fp+a] = lo;
                        regs[fp+a+VHI] = hi;
                    }
                }
            },
            FOP_V_MOV => {
                let va = a & 2047;
                let vb = b & 2047;
                if (a & 2048) == 0 {
                    if aux == 0 {
                        regs[fp+va] = regs[fp+vb];
                        regs[fp+va+VHI] = regs[fp+vb+VHI];
                    } else if aux == 1 {
                        let al = regs[fp+vb];
                        regs[fp+va] = al & 0xFFFFFFFF;
                        regs[fp+va+VHI] = al >> 32;
                    } else {
                        let ah = regs[fp+vb+VHI];
                        regs[fp+va] = ah & 0xFFFFFFFF;
                        regs[fp+va+VHI] = ah >> 32;
                    }
                } else {
                    let v = regs[fp+c] & 0xFFFFFFFF;
                    let lane = aux & 3;
                    var lo = regs[fp+vb];
                    var hi = regs[fp+vb+VHI];
                    if lane == 0 { lo = (lo & 0xFFFFFFFF00000000) | v; }
                    else if lane == 1 { lo = (lo & 0x00000000FFFFFFFF) | (v << 32); }
                    else if lane == 2 { hi = (hi & 0xFFFFFFFF00000000) | v; }
                    else { hi = (hi & 0x00000000FFFFFFFF) | (v << 32); }
                    regs[fp+va] = lo;
                    regs[fp+va+VHI] = hi;
                }
            },
            FOP_V_SELECT => {
                let va = a & 2047;
                let vb = b & 2047;
                let mode = (((a >> 11) & 1) << 1) | ((b >> 11) & 1);
                if mode == 0 {
                    let vc = c & 2047;
                    let vm = aux & 2047;
                    let ml = regs[fp+vm]; let mh = regs[fp+vm+VHI];
                    regs[fp+va] = (regs[fp+vb] & ml) | (regs[fp+vc] & ~ml);
                    regs[fp+va+VHI] = (regs[fp+vb+VHI] & mh) | (regs[fp+vc+VHI] & ~mh);
                } else if mode == 1 {
                    let src = if (regs[fp+c] as! u32) != 0 { vb } else { aux & 2047 };
                    regs[fp+va] = regs[fp+src];
                    regs[fp+va+VHI] = regs[fp+src+VHI];
                } else {
                    let vc = c & 2047;
                    let al = regs[fp+vb]; let ah = regs[fp+vb+VHI];
                    let bl = regs[fp+vc]; let bh = regs[fp+vc+VHI];
                    regs[fp+va] = fast_vec_lane_u32(al, ah, bl, bh, aux & 7) | (fast_vec_lane_u32(al, ah, bl, bh, (aux >> 3) & 7) << 32);
                    regs[fp+va+VHI] = fast_vec_lane_u32(al, ah, bl, bh, (aux >> 6) & 7) | (fast_vec_lane_u32(al, ah, bl, bh, (aux >> 9) & 7) << 32);
                }
            },
            FOP_V_I_BIN => {
                let va = a & 2047;
                let vb = b & 2047;
                if aux == 0 {
                    let vc = c & 2047;
                    let al = regs[fp+vb]; let bl = regs[fp+vc];
                    regs[fp+va] = (((al as! u32) + (bl as! u32)) as u64) | (((((al >> 32) as! u32) + ((bl >> 32) as! u32)) as u64) << 32);
                    let ah = regs[fp+vb+VHI]; let bh = regs[fp+vc+VHI];
                    regs[fp+va+VHI] = (((ah as! u32) + (bh as! u32)) as u64) | (((((ah >> 32) as! u32) + ((bh >> 32) as! u32)) as u64) << 32);
                } else if aux == 1 {
                    let vc = c & 2047;
                    let al = regs[fp+vb]; let bl = regs[fp+vc];
                    regs[fp+va] = (((al as! u32) - (bl as! u32)) as u64) | (((((al >> 32) as! u32) - ((bl >> 32) as! u32)) as u64) << 32);
                    let ah = regs[fp+vb+VHI]; let bh = regs[fp+vc+VHI];
                    regs[fp+va+VHI] = (((ah as! u32) - (bh as! u32)) as u64) | (((((ah >> 32) as! u32) - ((bh >> 32) as! u32)) as u64) << 32);
                } else if aux == 2 {
                    let vc = c & 2047;
                    let al = regs[fp+vb]; let bl = regs[fp+vc];
                    regs[fp+va] = (((al as! u32) * (bl as! u32)) as u64) | (((((al >> 32) as! u32) * ((bl >> 32) as! u32)) as u64) << 32);
                    let ah = regs[fp+vb+VHI]; let bh = regs[fp+vc+VHI];
                    regs[fp+va+VHI] = (((ah as! u32) * (bh as! u32)) as u64) | (((((ah >> 32) as! u32) * ((bh >> 32) as! u32)) as u64) << 32);
                } else if aux == 3 {
                    let vc = c & 2047;
                    let al = regs[fp+vb]; let bl = regs[fp+vc];
                    let m0: u64 = if (al as! u32) == (bl as! u32) { 0xFFFFFFFF } else { 0 };
                    let m1: u64 = if ((al >> 32) as! u32) == ((bl >> 32) as! u32) { 0xFFFFFFFF00000000 } else { 0 };
                    regs[fp+va] = m0 | m1;
                    let ah = regs[fp+vb+VHI]; let bh = regs[fp+vc+VHI];
                    let m2: u64 = if (ah as! u32) == (bh as! u32) { 0xFFFFFFFF } else { 0 };
                    let m3: u64 = if ((ah >> 32) as! u32) == ((bh >> 32) as! u32) { 0xFFFFFFFF00000000 } else { 0 };
                    regs[fp+va+VHI] = m2 | m3;
                } else if aux == 4 {
                    let vc = c & 2047;
                    regs[fp+va] = regs[fp+vb] & regs[fp+vc];
                    regs[fp+va+VHI] = regs[fp+vb+VHI] & regs[fp+vc+VHI];
                } else if aux == 5 {
                    let vc = c & 2047;
                    regs[fp+va] = regs[fp+vb] + regs[fp+vc];
                    regs[fp+va+VHI] = regs[fp+vb+VHI] + regs[fp+vc+VHI];
                } else if aux == 6 {
                    let vc = c & 2047;
                    let al = regs[fp+vb]; let bl = regs[fp+vc];
                    regs[fp+va] = (al & 0xFFFFFFFF) * (bl & 0xFFFFFFFF);
                    regs[fp+va+VHI] = (al >> 32) * (bl >> 32);
                } else if aux == 7 {
                    let vc = c & 2047;
                    let ah = regs[fp+vb+VHI]; let bh = regs[fp+vc+VHI];
                    regs[fp+va] = (ah & 0xFFFFFFFF) * (bh & 0xFFFFFFFF);
                    regs[fp+va+VHI] = (ah >> 32) * (bh >> 32);
                } else if aux == 8 {
                    let sh = (c & 31) as u32;
                    let al = regs[fp+vb];
                    regs[fp+va] = (((al as! u32) >> sh) as u64) | (((((al >> 32) as! u32) >> sh) as u64) << 32);
                    let ah = regs[fp+vb+VHI];
                    regs[fp+va+VHI] = (((ah as! u32) >> sh) as u64) | (((((ah >> 32) as! u32) >> sh) as u64) << 32);
                } else {
                    let sh = (c & 63) as u64;
                    regs[fp+va] = regs[fp+vb] >> sh;
                    regs[fp+va+VHI] = regs[fp+vb+VHI] >> sh;
                }
            },
            FOP_V_F32X4_BIN => {
                let al = regs[fp+b]; let ah = regs[fp+b+VHI];
                let bl = regs[fp+c]; let bh = regs[fp+c+VHI];
                if aux <= 2 {
                    let mop: u16 = 0xFD00 | ((228 + aux) as! u16);
                    regs[fp+a], regs[fp+a+VHI] = eval_simd_binary(mop, al, ah, bl, bh);
                } else {
                    regs[fp+a], regs[fp+a+VHI] = fast_v_f32x4_other(aux, al, ah, bl, bh);
                }
            },
            FOP_CONTROL => {
                ensure_controls(eng,aux);
                // Metadata maintenance consumes no guest quantum.
                if remaining >= 0 { remaining += 1; }
            },
            FOP_UNREACHABLE => { return fast_trap(eng,s,inst_id,loop_region,ip,csp,wtype::err_trap(wtype::TrapCode.Unreachable,"unreachable")); },
            FOP_DEFER_CALL => {
                cursor = FastCursor { ip: ip-1, fp: fp, csp: csp };
                return RunOutcome {},false,0;
            },
            FOP_CALL_SLOW => {
                cursor = FastCursor { ip: ip-1, fp: fp, csp: csp };
                return RunOutcome {}, false, 0;
            },
            FOP_SHUFFLE => {
                let mask = eng.pool.insns[aux];
                regs[fp+a],regs[fp+a+VHI] = vec_shuffle(regs[fp+b],regs[fp+b+VHI],regs[fp+c],regs[fp+c+VHI],mask.u64_val,mask.u64_val2);
            },
            FOP_MEM_SIZE => {
                let n = mem_byte_length(s,0) >> s.mems[0].ty.page_size_log2;
                regs[fp + a] = if mem0_is64 { n } else { n & 0xFFFFFFFF };
            },
            FOP_MEM_GROW => {
                let delta: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                let prev, ok = mem_grow(s, 0, delta);
                regs[fp + a] = if ok { prev } else if mem0_is64 { 0xFFFFFFFFFFFFFFFF as u64 } else { 0xFFFFFFFF as u64 };
                pages = WordPages {};
            },
            _ => {
                cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                return RunOutcome { .. }, false, 0;
            },
        }
        if single_step {
            cursor = FastCursor { ip: ip, fp: fp, csp: csp };
            return RunOutcome { .. }, true, 1;
        }
    }
    return RunOutcome { kind: OutcomeKind.Returned, .. }, true, 0;
}
