namespace wrt;

import std;
import binary;
import dictionary;
import runtime.engine;
import types.error;
import types.types;
import decode.module;
import runtime.numeric;
import runtime.store;
import runtime.scalar_memory;

// ---- Packed 64-bit Register Bytecode Instruction Format ----
// bits  0..7 : opcode (integer, control or memory operation)
// bits  8..19: a (12-bit reg / subop)
// bits 20..31: b (12-bit reg / const idx)
// bits 32..43: c (12-bit reg / imm12 / frame bump)
// bits 44..63: aux (20-bit jump target ip / signed imm20 / const idx / body idx)

let FOP_MOV: u8 = 1;
let FOP_CONST_S20: u8 = 2;
let FOP_CONST_POOL: u8 = 3;
let FOP_BR: u8 = 4;
let FOP_BR_IF_NZ: u8 = 5;
let FOP_BR_IF_Z: u8 = 6;
let FOP_BR_IF_LT_S_I32_IMM: u8 = 7;
let FOP_BR_IF_GE_S_I32_IMM: u8 = 8;
let FOP_BR_IF_LT_U_I32_CONST: u8 = 9;
let FOP_BR_IF_LT_U_I64_CONST: u8 = 10;
let FOP_BR_IF_LT_S_I64_CONST: u8 = 11;
let FOP_BR_IF_LT_S_I32: u8 = 12;
let FOP_BR_IF_GE_S_I32: u8 = 13;
let FOP_BR_IF_LT_U_I32: u8 = 14;
let FOP_BR_IF_LT_U_I64: u8 = 15;
let FOP_BR_IF_EQ_I32: u8 = 16;
let FOP_BR_IF_NE_I32: u8 = 17;
let FOP_RET0: u8 = 18;
let FOP_RET1: u8 = 19;
let FOP_CALL1_FAST: u8 = 20;   // a=dst, b=arg0, c=caller_nregs, aux=callee_entry_ip (0 non-param locals)
let FOP_CALL_BODY: u8 = 21;    // a=dst (4095=void), b=arg_base, c=caller_nregs, aux=callee_body_idx
let FOP_ADD_I32: u8 = 22;
let FOP_SUB_I32: u8 = 23;
let FOP_MUL_I32: u8 = 24;
let FOP_ADD_I32_IMM: u8 = 25;
let FOP_SUB_I32_IMM: u8 = 26;
let FOP_AND_I32: u8 = 27;
let FOP_OR_I32: u8 = 28;
let FOP_XOR_I32: u8 = 29;
let FOP_SHL_I32: u8 = 30;
let FOP_SHR_S_I32: u8 = 31;
let FOP_SHR_U_I32: u8 = 32;
let FOP_DIV_REM_I32: u8 = 33;  // aux: 0=div_s, 1=div_u, 2=rem_s, 3=rem_u
let FOP_CMP_I32: u8 = 34;      // aux: 0=eqz, 1=eq, 2=ne, 3=lt_s, 4=lt_u, 5=gt_s, 6=gt_u, 7=le_s, 8=le_u, 9=ge_s, 10=ge_u
let FOP_ADD_I64: u8 = 35;
let FOP_SUB_I64: u8 = 36;
let FOP_MUL_I64: u8 = 37;
let FOP_ADD_I64_IMM: u8 = 38;
let FOP_SUB_I64_IMM: u8 = 39;
let FOP_AND_I64: u8 = 40;
let FOP_OR_I64: u8 = 41;
let FOP_XOR_I64: u8 = 42;
let FOP_SHL_I64: u8 = 43;
let FOP_SHR_S_I64: u8 = 44;
let FOP_SHR_U_I64: u8 = 45;
let FOP_DIV_REM_I64: u8 = 46;
let FOP_CMP_I64: u8 = 47;
let FOP_LOAD_I32_MEM0: u8 = 48;  // a=dst, b=addr, c=has_off, aux=off_const_idx
let FOP_LOAD_I64_MEM0: u8 = 49;
let FOP_LOAD_SUB_MEM0: u8 = 50;  // a=dst, b=addr, c=subkind(0..9) | (has_off<<4), aux=off_const_idx
let FOP_STORE_I32_MEM0: u8 = 51; // a=addr, b=val, c=has_off, aux=off_const_idx
let FOP_STORE_I64_MEM0: u8 = 52;
let FOP_STORE_SUB_MEM0: u8 = 53; // a=addr, b=val, c=subkind(0=u8,1=u16,2=u32) | (has_off<<4), aux=off_const_idx
let FOP_STEP32: u8 = 54;  // a += signed c; branch to aux if a < unsigned const[b]
let FOP_STEP64: u8 = 55;
let FOP_SELECT: u8 = 56;         // a=dst, b=v1, c=cond, aux=v2_reg
let FOP_CONV: u8 = 57;           // a=dst, b=src, aux=subkind
let FOP_BIT_I32: u8 = 58;        // a=dst, b=lhs, c=rhs, aux: 0=clz, 1=ctz, 2=popcnt, 3=rotl, 4=rotr
let FOP_BIT_I64: u8 = 59;        // a=dst, b=lhs, c=rhs, aux: 0=clz, 1=ctz, 2=popcnt, 3=rotl, 4=rotr
let FOP_CONTROL: u8 = 60;       // aux=body index at its first structured control
let FOP_ADD_I32_STORE_MEM0: u8 = 61; // a=addr, b=rhs, c=lhs (stores lhs+rhs to mem0[addr] when off=0)
let FOP_LOAD_I32_ADD_MEM0: u8 = 62;  // a=acc_dst, b=addr, c=acc_src (acc_dst = acc_src + mem0[addr] when off=0)
let FOP_ACC_STEP64: u8 = 63;    // self-loop: regs[a] += regs[b]; regs[b] += s20(aux); repeat while regs[b] <u consts[c]
let FOP_STORE_STEP32: u8 = 64;  // self-loop: mem0[regs[a]] = regs[a] + regs[b]; regs[a] += 4; repeat while regs[a] <u consts[aux]
let FOP_LOAD_ADD_STEP32: u8 = 65; // self-loop: regs[a] += mem0[regs[b]]; regs[b] += 4; repeat while regs[b] <u consts[aux]
let FOP_CALL1_SUB_IMM: u8 = 66; // a=dst, b=src, c=caller_nregs|(imm<<6), aux=callee_entry_ip (skips next slot on return)
let FOP_GLOBAL_GET: u8 = 67;
let FOP_GLOBAL_SET: u8 = 68;
let FOP_BR_TABLE: u8 = 69;
let FOP_UNREACHABLE: u8 = 70;
let FOP_DEFER_CALL: u8 = 71;
let FOP_RET_MANY: u8 = 72; // a=first result register, b=count
let FOP_CALL_INDIRECT: u8 = 73; // a=destination, b=arguments, c=selector, aux=source PC
let FOP_MEMORY_COPY: u8 = 74; // a=destination, b=source, c=length, memory zero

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
}

struct LowerBlock {
    opcode: u16 = 0,
    arity: i64 = 0,
    res_reg: i64 = -1,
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
    dst_reg: i64 = 0,
    arg0_reg: i64 = 0,
    caller_idx: i64 = 0,
    is_single_arg: bool = false,
    sub_prev: i64 = -1,
    sub_src: i64 = 0,
    sub_imm: i64 = 0,
}

fn fast_add_const(eng: Engine&, v: u64) -> i64 {
    // Reuse recent constants to keep pool compact
    let n = eng.fast_consts.len;
    let start = if n > 32 { n - 32 } else { 0 };
    for i in start..n {
        if eng.fast_consts[i] == v { return i; }
    }
    eng.fast_consts.push(v);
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
        eng.fast_code.push(fpack(FOP_MOV, dst, slot.reg, 0, 0));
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
            eng.fast_code.push(fpack(FOP_MOV, t, local_reg, 0, 0));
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
    if st.len1+st.len2+eng.pool.bodies[g_bi].locals_len > 256 {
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
    for i in 0..body.locals_len {
        let _, ok = fast_val_kind_ok(eng.pool.local_types[body.locals_start + i]);
        if !ok { eng.fast_fns[g_bi].entry = -2; return false; }
    }
    let total_locs = st.len1 + body.locals_len;
    if total_locs > local_slot_limit(eng.config.limits) {
        eng.fast_fns[g_bi].entry = -2;
        return false;
    }

    eng.fast_fns[g_bi].may_defer = false;
    let code_start = eng.fast_code.len;
    let max_regs,uses_memory = fast_lower(eng,me,g_bi,total_locs,st.len1,st.len2,body.insns_start,
        body.insns_start+body.insns_len,false,call_patches);
    if max_regs < 0 {
        eng.fast_fns[g_bi].entry = -2;
        return false;
    }
    eng.fast_body_order.push(g_bi);
    eng.fast_fns[g_bi].entry = code_start;
    eng.fast_fns[g_bi].uses_memory = uses_memory;
    eng.fast_fns[g_bi].nregs = if max_regs < 1 { 1 } else { max_regs };
    eng.fast_fns[g_bi].nparams = st.len1;
    eng.fast_fns[g_bi].nlocals = body.locals_len;
    eng.fast_fns[g_bi].nresults = st.len2;
    eng.fast_fns[g_bi].res_kind = res_kind;
    return true;
}

// Loop headers are known immediately. Thread unresolved forward edges
// through the spare target field until the matching end. Zero ends the list.
fn fast_edge(eng: Engine&, target: LowerBlock&, op: u8, a: i64) {
    var dest = target.start_ip;
    if target.opcode != 0x03 {
        dest = target.exit_head+1;
        target.exit_head = eng.fast_code.len;
    }
    eng.fast_code.push(fpack(op,a,0,0,dest));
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

// Scalar producers can target a local directly when no older operand
// needs its old value. A tee also leaves an alias on the operand stack.
fn fast_result_slot(eng: const Engine&, slots: const FastLocal[:], stack: VSlot[>..]&,
    blk: LowerBlock, ip: i64&, end: i64, next_temp: i64&, max_regs: i64&) -> i64 {
    ip += 1;
    if ip < end {
        let ins = eng.pool.insns[ip];
        if ins.opcode == 0x21 || ins.opcode == 0x22 {
            let dst = slots[ins.a].reg;
            if !fast_has_local_alias(stack,dst) {
                if ins.opcode == 0x22 { stack.push(VSlot { kind: VK_LOCAL, reg: dst, .. }); }
                else if stack.len == blk.stack_base { next_temp = blk.temp_base; }
                ip += 1;
                return dst;
            }
        }
    }
    let dst = next_temp;
    next_temp += 1;
    max_regs = max(max_regs,next_temp);
    stack.push(VSlot { kind: VK_TEMP, reg: dst, .. });
    return dst;
}

fn fast_lower(eng: Engine&, me: ModuleEntry, g_bi: i64, total_locs: i64, params: i64, nresults: i64,
    ins_start: i64, ins_end: i64, region: bool, call_patches: CallPatch[>..]&) -> i64,bool {
    var uses_memory = false;
    let code_start = eng.fast_code.len;
    var vstack: VSlot[>..] = [];
    var blocks: LowerBlock[>..] = [];
    let slots = fast_local_plan(eng,total_locs,params,ins_start,ins_end,region);
    var next_temp = total_locs;
    var max_regs = total_locs;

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
        start_ip: code_start,
        ..
    });

    var ip = ins_start;
    var ok_all = true;
    var first_load: i64 = -1;
    var last_load: i64 = -2;
    var last_offset: u64 = 0;
    var needs_control = !region && eng.fast_fns[g_bi].control_start < 0;

    let labels_per_frame = control_label_limit(eng.config.limits) / eng.config.limits.max_call_depth;
    while ip < ins_end {
        // Even at maximum recursion, the fast path must fit the source
        // operand and local budgets. Otherwise defer to per-op accounting.
        if next_temp > 256 || eng.fast_code.len >= 900000 || eng.fast_consts.len > 4096
            || (!region && blocks.len - 1 > labels_per_frame)
            || vstack.len > eng.config.limits.max_stack_height / eng.config.limits.max_call_depth {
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
            if bt == -64 { arity = 0; }
            else if bt >= -4 && bt <= -1 { arity = 1; }
            else { ok_all = false; break; }

            var else_fx: i64 = -1;
            if op == 0x04 {
                let cv = vstack.pop();
                let cr = fast_materialize(eng, cv, next_temp, max_regs);
                else_fx = eng.fast_code.len;
                eng.fast_code.push(fpack(FOP_BR_IF_Z, cr, 0, 0, 0));
            }
            // Keep local aliases within a single control region.
            if vstack.len != 0 { ok_all = false; break; }
            var res_r: i64 = -1;
            if arity == 1 {
                res_r = next_temp;
                next_temp += 1;
                if next_temp > max_regs { max_regs = next_temp; }
            }
            let sip = eng.fast_code.len;
            blocks.push(LowerBlock {
                opcode: op,
                arity: arity,
                res_reg: res_r,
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
            vstack.resize(blk.stack_base, VSlot {});
            next_temp = blk.temp_base;
            ip += 1;
        } else if op == 0x0B {
            let blk = blocks.pop();
            if blocks.len == 0 {
                if nresults > 1 {
                    fast_label_values(eng,vstack,blk);
                    fast_resolve_edges(eng,blk);
                    eng.fast_code.push(fpack(FOP_RET_MANY,blk.res_reg,nresults,0,0));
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
                    eng.fast_code.push(fpack(FOP_RET0, 0, 0, 0, 0));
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
                if blocks.len == 1 && ip+2 == ins_end && blk.arity == nresults {
                    eng.fast_code[at] = if blk.arity == 1 { fpack(FOP_RET1,blk.res_reg,0,0,0) }
                        else { fpack(FOP_RET0,0,0,0,0) };
                } else {
                    fpatch_aux(eng.fast_code,at,eng.fast_code.len);
                }
            }
            vstack.resize(blk.stack_base, VSlot {});
            next_temp = blk.temp_base;
            if blk.arity == 1 {
                vstack.push(VSlot { kind: VK_TEMP, reg: blk.res_reg, .. });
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
                let count = wdec::pool_len(ins);
                if eng.fast_code.len+count+2 >= 900000 { ok_all = false; break; }
                // Validation guarantees the same argument types on every
                // edge. Only the selected edge writes its result register.
                var src: i64 = 0;
                if fast_label_reg(blocks[cur_b-ins.b]) >= 0 {
                    src = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                }
                eng.fast_code.push(fpack(FOP_BR_TABLE,selector,src,0,count));
                for k in 0..count+1 {
                    let depth = if k == count { ins.b } else { eng.pool.u32_pool[ins.pool_start+k] };
                    let dst = fast_label_reg(blocks[cur_b-depth]);
                    fast_edge(eng,blocks[cur_b-depth],FOP_BR,dst);
                }
            } else {
                let target = if op == 0x0F { 0 } else { cur_b-ins.a };
                fast_label_values(eng,vstack,blocks[target]);
                fast_edge(eng,blocks[target],if op == 0x0D { FOP_BR_IF_NZ } else { FOP_BR },selector);
            }
            ip += 1;
            if op != 0x0D {
                // No fallthrough value. Skip the stack-polymorphic suffix
                // and let the normal else/end handling resolve incoming edges.
                let blk = blocks[cur_b];
                vstack.resize(blk.stack_base,VSlot {});
                for i in blk.arity { vstack.push(VSlot { kind: VK_TEMP, reg: blk.res_reg+i, .. }); }
                var nested: i64 = 0;
                while ip < ins_end {
                    let dead = eng.pool.insns[ip].opcode;
                    if nested == 0 && (dead == 0x05 || dead == 0x0B) { break; }
                    if (dead >= 2 && dead <= 4) || dead == 0x1F { nested += 1; }
                    if dead == 0x0B { nested -= 1; }
                    ip += 1;
                }
            }
        } else if op == 0xfc0a && ins.a == 0 && ins.b == 0 {
            uses_memory = true;
            let count = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let src = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            let dst = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
            eng.fast_code.push(fpack(FOP_MEMORY_COPY,dst,src,count,0));
            if vstack.len == 0 { next_temp = blocks[cur_b].temp_base; }
            ip += 1;
        } else if op == 0x10 || op == 0x11 {
            let indirect = op == 0x11;
            if !indirect && ins.a < me.imported_funcs { ok_all = false; break; }
            let callee_local = if indirect { 0 } else { (ins.a-me.imported_funcs) as i64 };
            let callee_g_bi = me.bodies_start+callee_local;
            let ctidx = if indirect { ins.a } else { eng.pool.functions[me.functions_start+callee_local] };
            let cst = eng.pool.subtypes[me.subtypes_start+ctidx];
            if cst.len1+cst.len2 > 256 { ok_all = false; break; }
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
            args_r.resize(cst.len1, 0);
            var ai = cst.len1 - 1;
            while ai >= 0 {
                let av = vstack.pop();
                args_r[ai] = fast_materialize(eng, av, next_temp, max_regs);
                ai -= 1;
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
            if !indirect && cst.len1 == 1 && cst.len2 == 1 {
                // Tentatively emit FOP_CALL_BODY; module patcher upgrades to FOP_CALL1_FAST or FOP_CALL1_SUB_IMM
                var sprev: i64 = -1;
                var ssrc: i64 = 0;
                var simm: i64 = 0;
                if ip > ins_start && eng.pool.insns[ip - 1].opcode == 0x6B && eng.fast_code.len > blocks[cur_b].start_ip {
                    let prev = eng.fast_code.len - 1;
                    let pw = eng.fast_code[prev];
                    if (pw & 0xFF) == (FOP_SUB_I32_IMM as u64) && ((pw >> 8) & 0xFFF) == (args_r[0] as u64)
                        && args_r[0] >= total_locs && dst_r < 256 {
                        let sr = ((pw >> 20) & 0xFFF) as i64;
                        let im = s20_of(pw >> 44);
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
                    dst_reg: dst_r,
                    arg0_reg: args_r[0],
                    caller_idx: g_bi,
                    is_single_arg: true,
                    sub_prev: sprev,
                    sub_src: ssrc,
                    sub_imm: simm,
                });
            } else {
                // Copy args to contiguous block at arg_base
                let arg_base = next_temp;
                next_temp += cst.len1;
                if next_temp > max_regs { max_regs = next_temp; }
                for k in 0..cst.len1 {
                    eng.fast_code.push(fpack(FOP_MOV, arg_base + k, args_r[k], 0, 0));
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
                        dst_reg: dst_r,
                        arg0_reg: arg_base,
                        caller_idx: g_bi,
                        is_single_arg: false,
                    });
                }
                next_temp = arg_base;
            }
            if consumed == 0 {
                for k in cst.len2 { vstack.push(VSlot { kind: VK_TEMP, reg: dst_r+k, .. }); }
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
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
            eng.fast_code.push(fpack(FOP_SELECT, dst, r1, cr, r2));
        } else if op == 0x20 {
            // The producer already wrote this copy's destination.
            if slots[ins.a].reg != ins.a { ip += 2; continue; }
            vstack.push(VSlot { kind: VK_LOCAL, reg: ins.a as i64, .. });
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
            vstack.push(VSlot { kind: VK_LOCAL, reg: dst, .. });
            ip += 1;
        } else if op == 0x23 || op == 0x24 {
            if !fast_global_supported(eng,me,ins.a) { ok_all = false; break; }
            if op == 0x23 {
                // Capture the value now, even across a later set or call.
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
                eng.fast_code.push(fpack(FOP_GLOBAL_GET,dst,0,0,ins.a));
            } else {
                let src = fast_materialize(eng,vstack.pop(),next_temp,max_regs);
                eng.fast_code.push(fpack(FOP_GLOBAL_SET,src,0,0,ins.a));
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
                    eng.fast_code.push(fpack(FOP_LOAD_I32_ADD_MEM0, acc_dst, ar, acc_src_r, 0));
                    if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                    ip += 3;
                    continue;
                } else {
                    vstack.push(acc_src_v);
                }
            }

            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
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
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
                eng.fast_code.push(fpack(if is64 { FOP_CMP_I64 } else { FOP_CMP_I32 }, dst, lr, 0, 0));
            } else {
                let rv = vstack.pop();
                let lv = vstack.pop();

                // Check fused cmp + br_if (0-arity target)
                if ip + 1 < ins_end && eng.pool.insns[ip + 1].opcode == 0x0D {
                    let br_ins = eng.pool.insns[ip + 1];
                    let tidx_b = cur_b - (br_ins.a as i64);
                    let target = blocks[tidx_b];
                    let is_loop = target.opcode == 0x03;
                    if is_loop {
                        let lr = fast_materialize(eng, lv, next_temp, max_regs);
                        let tgt_ip = if is_loop { target.start_ip } else { 0 };
                        var fused = false;
                        if !is64 && sub == 3 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            eng.fast_code.push(fpack(FOP_BR_IF_LT_S_I32_IMM, lr, 0, (rv.imm as! i32) as i64, tgt_ip));
                            fused = true;
                        } else if !is64 && sub == 9 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            eng.fast_code.push(fpack(FOP_BR_IF_GE_S_I32_IMM, lr, 0, (rv.imm as! i32) as i64, tgt_ip));
                            fused = true;
                        } else if sub == 4 && rv.kind == VK_CONST {
                            let ci = fast_add_const(eng, rv.imm);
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
                                        } else if !is64 && step == 4 && ci <= 0xFFFFF && op0 == FOP_ADD_I32_STORE_MEM0
                                            && a0 == lr && ((c0 == lr && b0 != lr) || (b0 == lr && c0 != lr)) {
                                            let other = if c0 == lr { b0 } else { c0 };
                                            eng.fast_code[tgt_ip] = fpack(FOP_STORE_STEP32, lr, other, 0, ci);
                                            let _ = eng.fast_code.pop();
                                        } else if !is64 && step == 4 && ci <= 0xFFFFF && op0 == FOP_LOAD_I32_ADD_MEM0
                                            && a0 == c0 && b0 == lr && a0 != lr {
                                            eng.fast_code[tgt_ip] = fpack(FOP_LOAD_ADD_STEP32, a0, lr, 0, ci);
                                            let _ = eng.fast_code.pop();
                                        }
                                    }
                                    fused = true;
                                }
                            }
                            if !fused {
                                eng.fast_code.push(fpack(if is64 { FOP_BR_IF_LT_U_I64_CONST } else { FOP_BR_IF_LT_U_I32_CONST }, lr, ci, 0, tgt_ip));
                                fused = true;
                            }
                        } else if is64 && sub == 3 && rv.kind == VK_CONST {
                            let ci = fast_add_const(eng, rv.imm);
                            eng.fast_code.push(fpack(FOP_BR_IF_LT_S_I64_CONST, lr, ci, 0, tgt_ip));
                            fused = true;
                        } else if !is64 && (sub == 1 || sub == 2 || sub == 3 || sub == 4 || sub == 9) {
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            let fop: u8 = if sub == 1 { FOP_BR_IF_EQ_I32 }
                                else if sub == 2 { FOP_BR_IF_NE_I32 }
                                else if sub == 3 { FOP_BR_IF_LT_S_I32 }
                                else if sub == 4 { FOP_BR_IF_LT_U_I32 }
                                else { FOP_BR_IF_GE_S_I32 };
                            eng.fast_code.push(fpack(fop, lr, rr, 0, tgt_ip));
                            fused = true;
                        } else if is64 && sub == 4 {
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            eng.fast_code.push(fpack(FOP_BR_IF_LT_U_I64, lr, rr, 0, tgt_ip));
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
                            eng.fast_code.push(fpack(FOP_BR_IF_GE_S_I32_IMM, lr, 0, (rv.imm as! i32) as i64, 0));
                        } else if !is64 && sub == 9 && rv.kind == VK_CONST && fits_s12((rv.imm as! i32) as i64) {
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            eng.fast_code.push(fpack(FOP_BR_IF_LT_S_I32_IMM, lr, 0, (rv.imm as! i32) as i64, 0));
                        } else if !is64 && sub == 1 {
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            eng.fast_code.push(fpack(FOP_BR_IF_NE_I32, lr, rr, 0, 0));
                        } else if !is64 && sub == 2 {
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            eng.fast_code.push(fpack(FOP_BR_IF_EQ_I32, lr, rr, 0, 0));
                        } else if !is64 && sub == 3 {
                            let lr = fast_materialize(eng, lv, next_temp, max_regs);
                            let rr = fast_materialize(eng, rv, next_temp, max_regs);
                            else_fx = eng.fast_code.len;
                            eng.fast_code.push(fpack(FOP_BR_IF_GE_S_I32, lr, rr, 0, 0));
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
                            ip += 2;
                            continue;
                        }
                    }
                }

                // General comparison
                let lr = fast_materialize(eng, lv, next_temp, max_regs);
                let rr = fast_materialize(eng, rv, next_temp, max_regs);
                let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
                eng.fast_code.push(fpack(if is64 { FOP_CMP_I64 } else { FOP_CMP_I32 }, dst, lr, rr, sub));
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
                eng.fast_code.push(fpack(FOP_ADD_I32_STORE_MEM0, ar, rr, lr, 0));
                if vstack.len == blocks[cur_b].stack_base { next_temp = blocks[cur_b].temp_base; }
                ip += 2;
                continue;
            }

            let sv: i64 = if is64 { rv.imm as! i64 } else { (rv.imm as! i32) as i64 };
            let immediate = (k == 0 || k == 1) && rv.kind == VK_CONST && fits_s20(sv);
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let rr = if immediate { 0 } else { fast_materialize(eng, rv, next_temp, max_regs) };
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
            if immediate {
                let fop: u8 = if is64 {
                    if k == 0 { FOP_ADD_I64_IMM } else { FOP_SUB_I64_IMM }
                } else {
                    if k == 0 { FOP_ADD_I32_IMM } else { FOP_SUB_I32_IMM }
                };
                eng.fast_code.push(fpack(fop, dst, lr, 0, sv));
            } else {
                if k == 0 { eng.fast_code.push(fpack(if is64 { FOP_ADD_I64 } else { FOP_ADD_I32 }, dst, lr, rr, 0)); }
                else if k == 1 { eng.fast_code.push(fpack(if is64 { FOP_SUB_I64 } else { FOP_SUB_I32 }, dst, lr, rr, 0)); }
                else if k == 2 { eng.fast_code.push(fpack(if is64 { FOP_MUL_I64 } else { FOP_MUL_I32 }, dst, lr, rr, 0)); }
                else if k >= 3 && k <= 6 { eng.fast_code.push(fpack(if is64 { FOP_DIV_REM_I64 } else { FOP_DIV_REM_I32 }, dst, lr, rr, k - 3)); }
                else if k == 7 { eng.fast_code.push(fpack(if is64 { FOP_AND_I64 } else { FOP_AND_I32 }, dst, lr, rr, 0)); }
                else if k == 8 { eng.fast_code.push(fpack(if is64 { FOP_OR_I64 } else { FOP_OR_I32 }, dst, lr, rr, 0)); }
                else if k == 9 { eng.fast_code.push(fpack(if is64 { FOP_XOR_I64 } else { FOP_XOR_I32 }, dst, lr, rr, 0)); }
                else if k == 10 { eng.fast_code.push(fpack(if is64 { FOP_SHL_I64 } else { FOP_SHL_I32 }, dst, lr, rr, 0)); }
                else if k == 11 { eng.fast_code.push(fpack(if is64 { FOP_SHR_S_I64 } else { FOP_SHR_S_I32 }, dst, lr, rr, 0)); }
                else if k == 12 { eng.fast_code.push(fpack(if is64 { FOP_SHR_U_I64 } else { FOP_SHR_U_I32 }, dst, lr, rr, 0)); }
                else if k == 13 { eng.fast_code.push(fpack(if is64 { FOP_BIT_I64 } else { FOP_BIT_I32 }, dst, lr, rr, 3)); }
                else { eng.fast_code.push(fpack(if is64 { FOP_BIT_I64 } else { FOP_BIT_I32 }, dst, lr, rr, 4)); }
            }
        } else if op == 0x67 || op == 0x68 || op == 0x69 || op == 0x79 || op == 0x7A || op == 0x7B {
            let is64 = op >= 0x79;
            let sub: i64 = if is64 { (op - 0x79) as i64 } else { (op - 0x67) as i64 };
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
            eng.fast_code.push(fpack(if is64 { FOP_BIT_I64 } else { FOP_BIT_I32 }, dst, lr, 0, sub));
        } else if op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xC0 && op <= 0xC4) {
            // Integer conversions & sign extensions
            let lv = vstack.pop();
            let lr = fast_materialize(eng, lv, next_temp, max_regs);
            let dst = fast_result_slot(eng,slots,vstack,blocks[cur_b],ip,ins_end,next_temp,max_regs);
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
        } else {
            // Unsupported op (floats, SIMD, GC, exceptions, table mutation, etc.) -> fall back cleanly
            ok_all = false;
            break;
        }
    }

    // Bound the extra scratch space per active frame, even for long sequences of temporaries.
    if !ok_all || blocks.len != 0 || eng.fast_consts.len > 4096 || max_regs > 256 {
        eng.fast_code.resize(code_start, 0);
        return -1,false;
    }

    return max_regs,uses_memory;
}

// A caller inherits both the memory binding and the possibility of a
// deferred call. Propagate changes through cycles and cached callees.
fn inherit_fast_requirements(eng: Engine&, caller: i64, callee: i64) -> bool {
    var changed = false;
    if eng.fast_fns[callee].uses_memory && !eng.fast_fns[caller].uses_memory {
        eng.fast_fns[caller].uses_memory = true;
        changed = true;
    }
    if eng.fast_fns[callee].may_defer && !eng.fast_fns[caller].may_defer {
        eng.fast_fns[caller].may_defer = true;
        changed = true;
    }
    return changed;
}

fn fast_dependencies(eng: Engine&, patches: const CallPatch[:]) {
    var work: i64[>..] = [];
    for cp in patches {
        if inherit_fast_requirements(eng,cp.caller_idx,cp.callee_body_idx) { work.push(cp.caller_idx); }
    }
    if work.len == 0 { return; }
    var heads = dictionary<u64,i64> {};
    var prev: i64[>..] = [];
    for cp,i in patches {
        let key = cp.callee_body_idx as u64;
        let old = heads.get(key);
        prev.push(if old { old } else { -1 });
        let _ = heads.insert(key,i);
    }
    while work.len > 0 {
        let head = heads.get(work.pop() as u64);
        if !head { continue; }
        var edge: i64 = head;
        while edge >= 0 {
            let caller = patches[edge].caller_idx;
            if inherit_fast_requirements(eng,caller,patches[edge].callee_body_idx) {
                work.push(caller);
            }
            edge = prev[edge];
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
    let const_start = eng.fast_consts.len;
    var call_patches: CallPatch[>..] = [];
    var root_end = code_start;
    var root_consts = const_start;
    var current = root_idx;
    var cursor: i64 = 0;
    while true {
        let edges = call_patches.len;
        let constants = eng.fast_consts.len;
        let compiled = current <= 0xFFFFF && fast_compile_body(eng,mod_id,current-me.bodies_start,call_patches);
        if !compiled && cursor > 0 && fast_can_defer_call(eng,call_patches[cursor-1].caller_idx) {
            // The wrapper may be encountered for the first time through
            // this graph. Drop only the failed body's tentative additions
            // and replace its incoming call with a guarded exit.
            eng.fast_consts.resize(constants,0);
            call_patches.resize(edges,CallPatch {});
            cursor -= 1;
            let edge = call_patches[cursor];
            eng.fast_fns[edge.caller_idx].may_defer = true;
            eng.fast_code[edge.code_idx] = fpack(FOP_DEFER_CALL,0,0,0,0);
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
                eng.fast_consts.resize(root_consts,0);
                eng.fast_code[call_patches[0].code_idx] = fpack(FOP_DEFER_CALL,0,0,0,0);
                eng.fast_fns[root_idx].entry = code_start;
                eng.fast_fns[root_idx].may_defer = true;
                return;
            }
            eng.fast_fns[root_idx].entry = -2;
            eng.fast_code.resize(code_start, 0);
            eng.fast_body_order.resize(order_start, 0);
            eng.fast_consts.resize(const_start, 0);
            return;
        }
        if current == root_idx && cursor == 0 && call_patches.len == 1 {
            root_end = eng.fast_code.len;
            root_consts = eng.fast_consts.len;
        }
        if cursor == call_patches.len { break; }
        current = call_patches[cursor].callee_body_idx;
        cursor += 1;
    }
    fast_dependencies(eng,call_patches);
    // The source stack below the arguments must be empty at every
    // resumable edge. Otherwise a lost temporary could affect the result.
    for cp in call_patches {
        if eng.fast_fns[cp.callee_body_idx].may_defer && cp.resume_at < 0 {
            for i in order_start..eng.fast_body_order.len { eng.fast_fns[eng.fast_body_order[i]].entry = -1; }
            eng.fast_fns[root_idx].entry = -2;
            eng.fast_code.resize(code_start,0);
            eng.fast_body_order.resize(order_start,0);
            eng.fast_consts.resize(const_start,0);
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
        } else if cp.is_single_arg && eng.fast_fns[cp.callee_body_idx].nregs <= 64 && eng.fast_fns[cp.callee_body_idx].nlocals == 0 && callee_entry <= 0xFFFFF {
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
fn fast_locals_fit(eng: const Engine&, s: const Store&, csp: i64, pc: i64, budget: i64) -> bool {
    var left = budget;
    for i in 0..csp+1 {
        let f = eng.fast_fns[fast_body_at(eng,if i == csp { pc } else { s.fast_ret_ip[i]-1 })];
        left -= f.nparams+f.nlocals;
        if left < 0 { return false; }
    }
    return true;
}

fn fast_trap(eng: const Engine&, s: Store&, inst_id: i64, ip: i64, csp: i64, err: wtype::Error) -> RunOutcome, bool, i64 {
    // Inline loops already have a source frame. Its normal unwind records
    // both the faulting function and its callers.
    if inst_id >= 0 && err.kind == wtype::ErrorKind.Trap {
        let me = eng.modules[s.instances[inst_id].mod_id];
        var depth = csp;
        while depth >= 0 {
            let pc = if depth == csp { ip - 1 } else { s.fast_ret_ip[depth] - 1 };
            let idx = fast_body_at(eng,pc) - me.bodies_start + me.imported_funcs;
            record_trap_frame(s,s.funcs[store_inst_func(s, inst_id, idx as u32)]);
            depth -= 1;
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
    if nested {
        // Reserve operand and label space for the remaining call depth.
        // Local slots are accounted for as each function enters.
        let depth = eng.config.limits.max_call_depth;
        let left = s.limits.max_call_depth - s.frames.len;
        if left <= 0 || left * (eng.config.limits.max_stack_height/depth) > s.limits.max_stack_height - stack_base
            || left * (control_label_limit(eng.config.limits)/depth) > remaining_labels(s) {
            return FastEntry {};
        }
    }
    let inst_id = fi0.inst_id;

    fast_compile_reachable(eng, mod_id, g_bi);
    let entry_ip = eng.fast_fns[g_bi].entry;
    if entry_ip < 0 || eng.fast_fns[g_bi].nparams+eng.fast_fns[g_bi].nlocals > local_slot_limit(s.limits)-s.locals.len {
        return FastEntry {};
    }
    if (nested || eng.fast_fns[g_bi].may_defer) && execution_quantum(s) != 0 { return FastEntry {}; }
    let wide,ok = fast_memory(eng.fast_fns[g_bi].uses_memory,s,inst_id);
    if !ok { return FastEntry {}; }

    if s.fast_regs.len < 512 { s.fast_regs.resize(512, 0); }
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
    for i in nparams0..nparams0 + nlocals0 {
        s.fast_regs[i] = 0;
    }

    return FastEntry { bi: g_bi, ip: entry_ip, wide: wide };
}

// A function that crosses the host boundary cannot run as a whole in the
// register interpreter. Lower a closed, call-free loop between host calls.
// A surrounding void block, when present, supplies an exit label.
fn fast_compile_loop(eng: Engine&, frame: CallFrame, bi: i64, start: i64, end: i64) -> FastLoop {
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
    // Only the last instruction may unconditionally branch. That keeps
    // the stack concrete at every instruction and rules out outside exits.
    var back = false;
    for ip in first..stop {
        let ins = eng.pool.insns[ip];
        let op = ins.opcode;
        if op == 0x0C {
            if ip != stop-1 || ins.a != 0 { return FastLoop {}; }
            back = true;
        } else if op == 0x0D {
            if ins.a > 1 || (bare && ins.a != 0) { return FastLoop {}; }
            if ins.a == 0 { back = true; }
        } else if op != 0x01 && op != 0x1A && op != 0x1B && !(op >= 0x20 && op <= 0x24)
            && !(op >= 0x28 && op <= 0x3E) && !(op >= 0x41 && op <= 0x5A)
            && !(op >= 0x67 && op <= 0x8A) && op != 0xA7 && op != 0xAC && op != 0xAD
            && !(op >= 0xC0 && op <= 0xC4) { return FastLoop {}; }
    }
    if !back { return FastLoop {}; }
    let entry = eng.fast_code.len;
    let mark = eng.fast_consts.len;
    var calls: CallPatch[>..] = [];
    let n,uses_memory = fast_lower(eng,eng.modules[frame.mod_id],-1,frame.locals_count,0,0,start+1,end+1,true,calls);
    if n < 0 {
        eng.fast_consts.resize(mark,0);
        return FastLoop {};
    }
    return FastLoop { entry: entry, uses_memory: uses_memory };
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
        frame.locals_count > 256 || end-start > 256 || remaining_labels(s) < 2
        || end-start > s.limits.max_stack_height-s.stack.len {
        return FastEntry {};
    }
    let cached = eng.fast_loops.get(start as u64);
    var region = FastLoop {};
    if cached { region = cached; }
    else {
        region = fast_compile_loop(eng,frame,bi,start,end);
        let _ = eng.fast_loops.insert(start as u64,region);
    }
    if region.entry < 0 { return FastEntry {}; }
    let wide,ok = fast_memory(region.uses_memory,s,frame.inst_id);
    if !ok { return FastEntry {}; }
    for i in frame.locals_count {
        let k = s.locals[frame.locals_base+i].kind;
        if k != wtype::ValKind.I32 && k != wtype::ValKind.I64 && k != wtype::ValKind.F32 && k != wtype::ValKind.F64 {
            return FastEntry {};
        }
    }
    if s.fuel_active {
        let wrapped = eng.pool.insns[start].opcode == 0x02;
        let skip: i64 = if wrapped { 1 } else { 0 };
        let cost = loop_fuel(s,frame,eng.pool.insns[start+1+skip..end-skip],wrapped);
        if cost == 0 || cost > s.fuel_remaining { return FastEntry {}; }
        s.fuel_remaining -= cost;
    }
    if s.fast_regs.len < 512 { s.fast_regs.resize(512,0); }
    for i in frame.locals_count { s.fast_regs[i] = s.locals[frame.locals_base+i].lo; }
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

fn fast_slice(eng: Engine&, s: Store&, inst_id: i64, g_bi: i64, cursor: FastCursor&,
    mem0_is64: bool) -> RunOutcome, bool {
    let quantum = execution_quantum(s);
    var remaining = if quantum > 0 { quantum } else { -1 };
    var ret_val: u64 = 0;
    loop {
        let out, handled, grow_need = fast_exec_loop(
            eng, s, inst_id, g_bi, cursor, remaining, ret_val, mem0_is64,
        );
        // Release all bytecode slices before compiling a newly selected
        // target. Retry the lookup, never the caller's prior instructions.
        if grow_need < 0 {
            fast_compile_reachable(eng,s.instances[inst_id].mod_id,-grow_need-1);
            continue;
        }
        if grow_need == 0 {
            if !handled || out.kind != OutcomeKind.Returned || g_bi < 0 {
                return out, handled;
            }
            break;
        }
        if grow_need > s.fast_regs.len {
            s.fast_regs.resize(max(s.fast_regs.len * 2 + 64, grow_need), 0);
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
    let reg_lim = regs.len - 64;
    let ret_lim = if max_depth < ret_ip.len { max_depth } else { ret_ip.len };

    while true {
        let w = code[ip];
        ip += 1;
        match (w & 0xFF) as! u8 {
            0 => {},
            1 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = regs[fp + (((w >> 20) & 0xFFF) as i64)];
            },
            2 => {
                let sv = ((w >> 44) & 0xFFFFF) as! i64;
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
            },
            3 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = consts[((w >> 44) & 0xFFFFF) as i64];
            },
            4 => { ip = ((w >> 44) & 0xFFFFF) as i64; },
            69 => { ip = fast_table_target(code,regs,fp,ip,w); },
            5 => { if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! u32) != 0 { ip = ((w >> 44) & 0xFFFFF) as i64; } },
            6 => { if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! u32) == 0 { ip = ((w >> 44) & 0xFFFFF) as i64; } },
            7 => {
                let s12 = ((w >> 32) & 0xFFF) as! i64;
                let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! i32;
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! i32) < imm { ip = ((w >> 44) & 0xFFFFF) as i64; }
            },
            8 => {
                let s12 = ((w >> 32) & 0xFFF) as! i64;
                let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! i32;
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! i32) >= imm { ip = ((w >> 44) & 0xFFFFF) as i64; }
            },
            9 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! u32) < (consts[((w >> 20) & 0xFFF) as i64] as! u32) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            10 => {
                if regs[fp + (((w >> 8) & 0xFFF) as i64)] < consts[((w >> 20) & 0xFFF) as i64] {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            11 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! i64) < (consts[((w >> 20) & 0xFFF) as i64] as! i64) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            12 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! i32) < (regs[fp + (((w >> 20) & 0xFFF) as i64)] as! i32) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            13 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! i32) >= (regs[fp + (((w >> 20) & 0xFFF) as i64)] as! i32) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            14 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! u32) < (regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            15 => {
                if regs[fp + (((w >> 8) & 0xFFF) as i64)] < regs[fp + (((w >> 20) & 0xFFF) as i64)] {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            16 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! u32) == (regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            17 => {
                if (regs[fp + (((w >> 8) & 0xFFF) as i64)] as! u32) != (regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) {
                    ip = ((w >> 44) & 0xFFFFF) as i64;
                }
            },
            18 => {
                if csp == 0 {
                    cursor = FastCursor { ip: ip, fp: fp, csp: 0 };
                    return 0, 0;
                }
                csp -= 1;
                fp = ret_fp[csp];
                ip = ret_ip[csp];
            },
            19 => {
                let rv = regs[fp + (((w >> 8) & 0xFFF) as i64)];
                if csp == 0 {
                    ret_val = rv;
                    cursor = FastCursor { ip: ip, fp: fp, csp: 0 };
                    return 0, 0;
                }
                csp -= 1;
                regs[ret_dst[csp]] = rv;
                fp = ret_fp[csp];
                ip = ret_ip[csp];
            },
            20 => {
                let nfp = fp + (((w >> 32) & 0xFFF) as i64);
                if nfp >= local_budget {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                }
                if csp >= ret_lim || nfp >= reg_lim {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if csp >= max_depth { return 3, 0; }
                    return 2, nfp + 65;
                }
                regs[nfp] = regs[fp + (((w >> 20) & 0xFFF) as i64)];
                ret_ip[csp] = ip;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + (((w >> 8) & 0xFFF) as i64);
                csp += 1;
                fp = nfp;
                ip = ((w >> 44) & 0xFFFFF) as i64;
            },
            22 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) + (regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32)) as u64;
            },
            23 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) - (regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32)) as u64;
            },
            24 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) * (regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32)) as u64;
            },
            25 => {
                let sv = ((w >> 44) & 0xFFFFF) as! i64;
                let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u32;
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) + imm) as u64;
            },
            26 => {
                let sv = ((w >> 44) & 0xFFFFF) as! i64;
                let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u32;
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) - imm) as u64;
            },
            27 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) & (regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32)) as u64;
            },
            28 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) | (regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32)) as u64;
            },
            29 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) ^ (regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32)) as u64;
            },
            30 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) << ((regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32) & 31)) as u64;
            },
            31 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = (((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! i32) >> ((regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32) & 31)) as! u32) as u64;
            },
            32 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) >> ((regs[fp + (((w >> 32) & 0xFFF) as i64)] as! u32) & 31)) as u64;
            },
            34 => {
                let x = regs[fp+(((w >> 20) & 4095) as i64)] as! u32;
                let y = regs[fp+(((w >> 32) & 4095) as i64)] as! u32;
                regs[fp+(((w >> 8) & 4095) as i64)] = fast_cmp32(x,y,(w >> 44) as i64);
            },
            35 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = regs[fp + (((w >> 20) & 0xFFF) as i64)] + regs[fp + (((w >> 32) & 0xFFF) as i64)];
            },
            36 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = regs[fp + (((w >> 20) & 0xFFF) as i64)] - regs[fp + (((w >> 32) & 0xFFF) as i64)];
            },
            37 => {
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = regs[fp + (((w >> 20) & 0xFFF) as i64)] * regs[fp + (((w >> 32) & 0xFFF) as i64)];
            },
            38 => {
                let sv = ((w >> 44) & 0xFFFFF) as! i64;
                let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = regs[fp + (((w >> 20) & 0xFFF) as i64)] + imm;
            },
            39 => {
                let sv = ((w >> 44) & 0xFFFFF) as! i64;
                let imm = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = regs[fp + (((w >> 20) & 0xFFF) as i64)] - imm;
            },
            54 => {
                let a = ((w >> 8) & 0xFFF) as i64;
                let s12 = ((w >> 32) & 0xFFF) as! i64;
                let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! u32;
                let v = (regs[fp + a] as! u32) + imm;
                regs[fp + a] = v as u64;
                if v < (consts[((w >> 20) & 0xFFF) as i64] as! u32) { ip = ((w >> 44) & 0xFFFFF) as i64; }
            },
            55 => {
                let a = ((w >> 8) & 0xFFF) as i64;
                let s12 = ((w >> 32) & 0xFFF) as! i64;
                let imm = (if (s12 & 0x800) != 0 { s12 - 0x1000 } else { s12 }) as! u64;
                let v = regs[fp + a] + imm;
                regs[fp + a] = v;
                if v < consts[((w >> 20) & 0xFFF) as i64] { ip = ((w >> 44) & 0xFFFFF) as i64; }
            },
            63 => {
                let a = ((w >> 8) & 0xFFF) as i64;
                let b = ((w >> 20) & 0xFFF) as i64;
                var acc = regs[fp + a];
                var ctr = regs[fp + b];
                let sv = ((w >> 44) & 0xFFFFF) as! i64;
                let step = (if (sv & 0x80000) != 0 { sv - 0x100000 } else { sv }) as! u64;
                let bound = consts[((w >> 32) & 0xFFF) as i64];
                loop {
                    acc += ctr;
                    ctr += step;
                    if ctr >= bound { break; }
                }
                regs[fp + a] = acc;
                regs[fp + b] = ctr;
            },
            64 => {
                let a = ((w >> 8) & 0xFFF) as i64;
                var idx = regs[fp + a] as! u32;
                let bv = regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32;
                let bound = consts[((w >> 44) & 0xFFFFF) as i64] as! u32;
                let bound_u64 = bound as u64;
                if !mem0_is64 && (idx & 3) == 0 && idx < bound
                    && bound_u64 <= 0xFFFFFFFC && ((bound_u64 + 3) >> 2) <= (mem0.len as u64) {
                    var wi = (idx >> 2) as i64;
                    while idx < bound {
                        mem0[wi] = idx + bv;
                        idx += 4;
                        wi += 1;
                    }
                    regs[fp + a] = idx as u64;
                } else {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                }
            },
            65 => {
                let a = ((w >> 8) & 0xFFF) as i64;
                let b = ((w >> 20) & 0xFFF) as i64;
                var sum = regs[fp + a] as! u32;
                var idx = regs[fp + b] as! u32;
                let bound = consts[((w >> 44) & 0xFFFFF) as i64] as! u32;
                let bound_u64 = bound as u64;
                if !mem0_is64 && (idx & 3) == 0 && idx < bound
                    && bound_u64 <= 0xFFFFFFFC && ((bound_u64 + 3) >> 2) <= (mem0.len as u64) {
                    var wi = (idx >> 2) as i64;
                    while idx < bound {
                        sum += mem0[wi];
                        idx += 4;
                        wi += 1;
                    }
                    regs[fp + a] = sum as u64;
                    regs[fp + b] = idx as u64;
                } else {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                }
            },
            67 => {
                let addr = global_indices[(w >> 44) as i64];
                regs[fp + (((w >> 8) & 0xFFF) as i64)] = globals[addr].val.lo;
            },
            68 => {
                let addr = global_indices[(w >> 44) as i64];
                globals[addr].val.lo = regs[fp + (((w >> 8) & 0xFFF) as i64)];
            },
            66 => {
                let c = ((w >> 32) & 0xFFF) as i64;
                let nfp = fp + (c & 63);
                if nfp >= local_budget {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    return 1, 0;
                }
                if csp >= ret_lim || nfp >= reg_lim {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if csp >= max_depth { return 3, 0; }
                    return 2, nfp + 65;
                }
                regs[nfp] = ((regs[fp + (((w >> 20) & 0xFFF) as i64)] as! u32) - ((c >> 6) as! u32)) as u64;
                ret_ip[csp] = ip + 1;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + (((w >> 8) & 0xFFF) as i64);
                csp += 1;
                fp = nfp;
                ip = ((w >> 44) & 0xFFFFF) as i64;
            },
            _ => {
                cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                return 1, 0;
            },
        }
    }
    return 0, 0;
}

// The register loop only binds private memory zero. Cache offsets, not
// pointers, since appending a sparse page may relocate mem_chunks.
// A zero tag is empty. Page indices have at most 48 bits.
struct WordPages {
    tags: u64[4] = [0; 4],
    bases: i64[4] = [0; 4],
}

fn fast_page(s: const Store&, pages: WordPages&, index: u64) -> i64 {
    let slot = index & 3;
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
        pages.tags[index & 3] = index+1;
        pages.bases[index & 3] = base;
    }
    write_chunk_u32(s,base+(off as i64),v);
    return true;
}

fn fast_exec_loop(eng: Engine&, s: Store&, inst_id: i64, g_bi: i64, cursor: FastCursor&,
    remaining: i64&, ret_val: u64&, mem0_is64: bool) -> RunOutcome, bool, i64 {
    let max_depth = s.limits.max_call_depth - s.frames.len - 1;
    let local_budget = local_slot_limit(s.limits)-s.locals.len;
    // Inlined loops already have a source frame. A nested register call
    // needs its own trace before the ordinary dispatcher unwinds callers.
    let trace_inst = if g_bi < 0 { -1 } else { inst_id };

    if remaining < 0 {
        while true {
            let status, grow = fast_exec_core(
                eng.fast_code, eng.fast_consts, s.fast_regs, s.fast_mem0,
                s.globals, s.inst_u32s[s.instances[inst_id].globals_start..],
                s.fast_ret_ip, s.fast_ret_fp, s.fast_ret_dst,
                max_depth, local_budget, mem0_is64, cursor, ret_val,
            );
            if status == 0 { return RunOutcome { kind: OutcomeKind.Returned, .. }, true, 0; }
            if status == 2 { return RunOutcome {}, true, grow; }
            if status == 3 {
                return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
            }
            let w0 = eng.fast_code[cursor.ip];
            if ((w0 & 0xFF) as! u8) == 60 {
                ensure_controls(eng, ((w0 >> 44) & 0xFFFFF) as i64);
                eng.fast_code[cursor.ip] = 0;
                cursor.ip += 1;
                continue;
            }
            break;
        }
    }

    // Growth, rollback and host re-entry require leaving this loop.
    // Discard cached page offsets on every exit, including fallback.
    var pages = WordPages {};

    // Bind local slice views so inner dispatch avoids Store/Engine struct reloads.
    let code: const u64[:] = eng.fast_code;
    let consts: const u64[:] = eng.fast_consts;
    let regs: u64[:] = s.fast_regs;
    let mem0: u32[:] = s.fast_mem0;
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
            1 => { regs[fp + a] = regs[fp + b]; },
            2 => { regs[fp + a] = s20_of(w >> 44) as! u64; },
            3 => { regs[fp + a] = consts[aux]; },
            4 => { ip = aux; },
            69 => { ip = fast_table_target(code,regs,fp,ip,w); },
            5 => { if (regs[fp + a] as! u32) != 0 { ip = aux; } },
            6 => { if (regs[fp + a] as! u32) == 0 { ip = aux; } },
            7 => { if (regs[fp + a] as! i32) < (s12_of(w >> 32) as! i32) { ip = aux; } },
            8 => { if (regs[fp + a] as! i32) >= (s12_of(w >> 32) as! i32) { ip = aux; } },
            9 => { if (regs[fp + a] as! u32) < (consts[b] as! u32) { ip = aux; } },
            10 => { if regs[fp + a] < consts[b] { ip = aux; } },
            11 => { if (regs[fp + a] as! i64) < (consts[b] as! i64) { ip = aux; } },
            12 => { if (regs[fp + a] as! i32) < (regs[fp + b] as! i32) { ip = aux; } },
            13 => { if (regs[fp + a] as! i32) >= (regs[fp + b] as! i32) { ip = aux; } },
            14 => { if (regs[fp + a] as! u32) < (regs[fp + b] as! u32) { ip = aux; } },
            15 => { if regs[fp + a] < regs[fp + b] { ip = aux; } },
            16 => { if (regs[fp + a] as! u32) == (regs[fp + b] as! u32) { ip = aux; } },
            17 => { if (regs[fp + a] as! u32) != (regs[fp + b] as! u32) { ip = aux; } },
            18 => {
                // FOP_RET0
                if csp == 0 { break; }
                csp -= 1;
                fp = ret_fp[csp];
                ip = ret_ip[csp];
            },
            19 => {
                // FOP_RET1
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
            20 => {
                // FOP_CALL1_FAST: a=dst, b=arg0, c=caller_nregs, aux=callee_entry_ip (0 declared locals)
                if csp >= max_depth {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
                }
                let nfp = fp + c;
                if nfp+1 > local_budget && !fast_locals_fit(eng,s,csp,ip-1,local_budget-1) {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"active local slots limit"), .. },true,0;
                }
                if nfp + 64 >= regs.len || csp >= ret_ip.len {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if remaining >= 0 { remaining += 1; }
                    return RunOutcome {}, true, nfp + 65;
                }
                regs[nfp] = regs[fp + b];
                ret_ip[csp] = ip;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + a;
                csp += 1;
                fp = nfp;
                ip = aux;
            },
            74 => {
                let mask = if mem0_is64 { ~(0 as u64) } else { 0xffffffff as u64 };
                let err = mem_copy(s,0,regs[fp+a] & mask,0,regs[fp+b] & mask,regs[fp+c] & mask);
                if !wtype::err_is_ok(err) { return fast_trap(eng,s,trace_inst,ip,csp,err); }
            },
            72 => {
                if csp == 0 { break; }
                csp -= 1;
                for k in b { regs[ret_dst[csp]+k] = regs[fp+a+k]; }
                fp = ret_fp[csp];
                ip = ret_ip[csp];
            },
            21, 73 => {
                var callee = aux;
                var bump = c;
                if op == FOP_CALL_INDIRECT {
                    let ins = eng.pool.insns[aux];
                    let table = store_inst_table(s,inst_id,ins.b);
                    let raw = regs[fp+c];
                    let slot = if s.tables[table].ty.index_type == wtype::IndexType.I64 { raw } else { raw & 0xffffffff };
                    let rv,err = table_get(s,table,slot);
                    cursor = FastCursor { ip: ip-1, fp: fp, csp: csp };
                    if !wtype::err_is_ok(err) { return fast_trap(eng,s,trace_inst,ip,csp,err); }
                    if rv.kind == wtype::RefKind.Null {
                        return fast_trap(eng,s,trace_inst,ip,csp,wtype::err_trap(wtype::TrapCode.NullReference,"null indirect call"));
                    }
                    let fi = s.funcs[rv.idx];
                    // The dispatcher handles imports, other instances and
                    // canonical subtype checks for non-identical signatures.
                    if fi.is_host || fi.inst_id != inst_id || fi.type_idx != ins.a { return RunOutcome {},false,0; }
                    callee = eng.modules[fi.mod_id].bodies_start+fi.local_idx;
                    if eng.fast_fns[callee].entry == -1 { return RunOutcome {},true,-callee-1; }
                    if eng.fast_fns[callee].entry < 0 { return RunOutcome {},false,0; }
                    if eng.fast_fns[callee].uses_memory {
                        let _,ok = fast_memory(true,s,inst_id);
                        if !ok { return RunOutcome {},false,0; }
                    }
                    bump = eng.fast_fns[fast_body_at(eng,ip-1)].nregs;
                }
                if csp >= max_depth {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
                }
                let nfp = fp + bump;
                let cnregs = eng.fast_fns[callee].nregs;
                let cnparams = eng.fast_fns[callee].nparams;
                let cnlocals = eng.fast_fns[callee].nlocals;
                if nfp+cnparams+cnlocals > local_budget && !fast_locals_fit(eng,s,csp,ip-1,local_budget-(cnparams+cnlocals)) {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"active local slots limit"), .. },true,0;
                }
                if nfp + cnregs + 16 >= regs.len || csp >= ret_ip.len {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if remaining >= 0 { remaining += 1; }
                    return RunOutcome {}, true, nfp + cnregs + 64;
                }
                for k in 0..cnparams {
                    regs[nfp + k] = regs[fp + b + k];
                }
                for k in cnparams..cnparams + cnlocals {
                    regs[nfp + k] = 0;
                }
                ret_ip[csp] = ip;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + a;
                csp += 1;
                fp = nfp;
                ip = eng.fast_fns[callee].entry;
            },
            22 => { regs[fp + a] = ((regs[fp + b] as! u32) + (regs[fp + c] as! u32)) as u64; },
            23 => { regs[fp + a] = ((regs[fp + b] as! u32) - (regs[fp + c] as! u32)) as u64; },
            24 => { regs[fp + a] = ((regs[fp + b] as! u32) * (regs[fp + c] as! u32)) as u64; },
            25 => { regs[fp + a] = ((regs[fp + b] as! u32) + (s20_of(w >> 44) as! u32)) as u64; },
            26 => { regs[fp + a] = ((regs[fp + b] as! u32) - (s20_of(w >> 44) as! u32)) as u64; },
            27 => { regs[fp + a] = ((regs[fp + b] as! u32) & (regs[fp + c] as! u32)) as u64; },
            28 => { regs[fp + a] = ((regs[fp + b] as! u32) | (regs[fp + c] as! u32)) as u64; },
            29 => { regs[fp + a] = ((regs[fp + b] as! u32) ^ (regs[fp + c] as! u32)) as u64; },
            30 => { regs[fp + a] = ((regs[fp + b] as! u32) << ((regs[fp + c] as! u32) & 31)) as u64; },
            31 => { regs[fp + a] = (((regs[fp + b] as! i32) >> ((regs[fp + c] as! u32) & 31)) as! u32) as u64; },
            32 => { regs[fp + a] = ((regs[fp + b] as! u32) >> ((regs[fp + c] as! u32) & 31)) as u64; },
            33 => {
                let x = regs[fp + b] as! u32;
                let y = regs[fp + c] as! u32;
                var r: u32 = 0;
                var te = wtype::err_ok();
                if aux == 0 { let v, e = i32_div_s(x as! i32, y as! i32); r = v as! u32; te = e; }
                else if aux == 1 { if y == 0 { te = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); } else { r = x / y; } }
                else if aux == 2 { let v, e = i32_rem_s(x as! i32, y as! i32); r = v as! u32; te = e; }
                else { if y == 0 { te = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); } else { r = x % y; } }
                if !wtype::err_is_ok(te) { return fast_trap(eng, s, trace_inst, ip, csp, te); }
                regs[fp + a] = r as u64;
            },
            34 => { regs[fp+a] = fast_cmp32(regs[fp+b] as! u32,regs[fp+c] as! u32,aux); },
            35 => { regs[fp + a] = regs[fp + b] + regs[fp + c]; },
            36 => { regs[fp + a] = regs[fp + b] - regs[fp + c]; },
            37 => { regs[fp + a] = regs[fp + b] * regs[fp + c]; },
            38 => { regs[fp + a] = regs[fp + b] + (s20_of(w >> 44) as! u64); },
            39 => { regs[fp + a] = regs[fp + b] - (s20_of(w >> 44) as! u64); },
            40 => { regs[fp + a] = regs[fp + b] & regs[fp + c]; },
            41 => { regs[fp + a] = regs[fp + b] | regs[fp + c]; },
            42 => { regs[fp + a] = regs[fp + b] ^ regs[fp + c]; },
            43 => { regs[fp + a] = regs[fp + b] << ((regs[fp + c] as! u32) & 63); },
            44 => { regs[fp + a] = ((regs[fp + b] as! i64) >> ((regs[fp + c] as! u32) & 63)) as! u64; },
            45 => { regs[fp + a] = regs[fp + b] >> ((regs[fp + c] as! u32) & 63); },
            46 => {
                let x = regs[fp + b];
                let y = regs[fp + c];
                var r: u64 = 0;
                var te = wtype::err_ok();
                if aux == 0 { let v, e = i64_div_s(x as! i64, y as! i64); r = v as! u64; te = e; }
                else if aux == 1 { if y == 0 { te = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); } else { r = x / y; } }
                else if aux == 2 { let v, e = i64_rem_s(x as! i64, y as! i64); r = v as! u64; te = e; }
                else { if y == 0 { te = wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); } else { r = x % y; } }
                if !wtype::err_is_ok(te) { return fast_trap(eng, s, trace_inst, ip, csp, te); }
                regs[fp + a] = r;
            },
            47 => {
                let x = regs[fp + b];
                let y = regs[fp + c];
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
                regs[fp + a] = if r { 1 } else { 0 };
            },
            48 => {
                // FOP_LOAD_I32_MEM0
                var ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                if (c & 1) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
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
                        continue;
                    }
                }
                let v,ok = fast_load_word(s,pages,ea);
                if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
                regs[fp+a] = v as u64;
            },
            49 => {
                // FOP_LOAD_I64_MEM0
                var ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                if c != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let v,err = mem_load_u64(s,0,ea);
                if !wtype::err_is_ok(err) { return fast_trap(eng,s,trace_inst,ip,csp,err); }
                regs[fp+a] = v;
            },
            50 => {
                // FOP_LOAD_SUB_MEM0
                let sub = c & 0xF;
                var ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                if (c & 0x10) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                if sub >= 8 {
                    let v,ok = fast_load_word(s,pages,ea);
                    if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
                    regs[fp+a] = if sub == 8 { ((v as! i32) as! i64) as! u64 } else { v as u64 };
                    continue;
                }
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
                if !wtype::err_is_ok(te) { return fast_trap(eng, s, trace_inst, ip, csp, te); }
                regs[fp + a] = rv;
            },
            51 => {
                // FOP_STORE_I32_MEM0
                var ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                if c != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let ok = fast_store_word(s,pages,ea,regs[fp+b] as! u32);
                if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
            },
            52 => {
                // FOP_STORE_I64_MEM0
                var ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                if c != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let err = mem_store_u64(s,0,ea,regs[fp+b]);
                if !wtype::err_is_ok(err) { return fast_trap(eng,s,trace_inst,ip,csp,err); }
            },
            53 => {
                let sub = c & 0xF;
                var ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                if (c & 0x10) != 0 {
                    let sum = ea + consts[aux];
                    if sum < ea { return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.MemoryOutOfBounds, "address overflow")); }
                    ea = sum;
                }
                let v = regs[fp + b];
                if sub >= 2 {
                    if !fast_store_word(s,pages,ea,v as! u32) { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
                    continue;
                }
                let te = if sub == 0 { mem_store_u8(s,0,ea,v as! u8) } else { mem_store_u16(s,0,ea,v as! u16) };
                if !wtype::err_is_ok(te) { return fast_trap(eng, s, trace_inst, ip, csp, te); }
            },
            54 => {
                let v = (regs[fp + a] as! u32) + (s12_of(w >> 32) as! u32);
                regs[fp + a] = v as u64;
                if v < (consts[b] as! u32) { ip = aux; }
            },
            55 => {
                let v = regs[fp + a] + (s12_of(w >> 32) as! u64);
                regs[fp + a] = v;
                if v < consts[b] { ip = aux; }
            },
            56 => {
                regs[fp + a] = if (regs[fp + c] as! u32) != 0 { regs[fp + b] } else { regs[fp + aux] };
            },
            57 => {
                let x = regs[fp + b];
                if aux == 0 { regs[fp + a] = x & 0xFFFFFFFF; }
                else if aux == 1 { regs[fp + a] = ((x as! i32) as i64) as! u64; }
                else if aux == 2 { regs[fp + a] = x & 0xFFFFFFFF; }
                else if aux == 3 { regs[fp + a] = ((x as! i8) as! i32 as! u32) as u64; }
                else if aux == 4 { regs[fp + a] = ((x as! i16) as! i32 as! u32) as u64; }
                else if aux == 5 { regs[fp + a] = ((x as! i8) as i64) as! u64; }
                else if aux == 6 { regs[fp + a] = ((x as! i16) as i64) as! u64; }
                else { regs[fp + a] = ((x as! i32) as i64) as! u64; }
            },
            58 => {
                let x = regs[fp + b] as! u32;
                let y = regs[fp + c] as! u32;
                var r: u32 = 0;
                if aux == 0 { r = clz32(x); }
                else if aux == 1 { r = ctz32(x); }
                else if aux == 2 { r = popcnt32(x); }
                else if aux == 3 { r = rotl32(x, y); }
                else { r = rotr32(x, y); }
                regs[fp + a] = r as u64;
            },
            59 => {
                let x = regs[fp + b];
                let y = regs[fp + c];
                var r: u64 = 0;
                if aux == 0 { r = clz64(x); }
                else if aux == 1 { r = ctz64(x); }
                else if aux == 2 { r = popcnt64(x); }
                else if aux == 3 { r = rotl64(x, y); }
                else { r = rotr64(x, y); }
                regs[fp + a] = r;
            },
            60 => {
                ensure_controls(eng,aux);
                // Metadata maintenance consumes no guest quantum.
                if remaining >= 0 { remaining += 1; }
            },
            61 => {
                // FOP_ADD_I32_STORE_MEM0: mem0[a] = (c + b) as u32
                let ea: u64 = if mem0_is64 { regs[fp + a] } else { regs[fp + a] & 0xFFFFFFFF };
                let ok = fast_store_word(s,pages,ea,(regs[fp+c] as! u32)+(regs[fp+b] as! u32));
                if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
            },
            62 => {
                // FOP_LOAD_I32_ADD_MEM0: regs[a] = regs[c] + mem0[b]
                let ea: u64 = if mem0_is64 { regs[fp + b] } else { regs[fp + b] & 0xFFFFFFFF };
                let v,ok = fast_load_word(s,pages,ea);
                if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
                regs[fp+a] = ((regs[fp+c] as! u32)+v) as u64;
            },
            63 => {
                // FOP_ACC_STEP64: regs[a] += regs[b]; regs[b] += step; repeat while regs[b] <u consts[c]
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
            64 => {
                // FOP_STORE_STEP32: mem0[regs[a]] = regs[a] + regs[b]; regs[a] += 4; while regs[a] <u consts[aux]
                var idx = regs[fp + a] as! u32;
                let bv = regs[fp + b] as! u32;
                let bound = consts[aux] as! u32;
                let bound_u64 = bound as u64;
                if remaining < 0 && !mem0_is64 && (idx & 3) == 0 && idx < bound
                    && bound_u64 <= 0xFFFFFFFC && ((bound_u64 + 3) >> 2) <= (mem0.len as u64) {
                    var wi = (idx >> 2) as i64;
                    while idx < bound {
                        mem0[wi] = idx + bv;
                        idx += 4;
                        wi += 1;
                    }
                    regs[fp + a] = idx as u64;
                } else {
                    let ea: u64 = if mem0_is64 { regs[fp + a] } else { idx as u64 };
                    let ok = fast_store_word(s,pages,ea,idx+bv);
                    if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
                    idx += 4;
                    regs[fp + a] = idx as u64;
                    if idx < bound { ip -= 1; }
                }
            },
            65 => {
                // FOP_LOAD_ADD_STEP32: regs[a] += mem0[regs[b]]; regs[b] += 4; while regs[b] <u consts[aux]
                var sum = regs[fp + a] as! u32;
                var idx = regs[fp + b] as! u32;
                let bound = consts[aux] as! u32;
                let bound_u64 = bound as u64;
                if remaining < 0 && !mem0_is64 && (idx & 3) == 0 && idx < bound
                    && bound_u64 <= 0xFFFFFFFC && ((bound_u64 + 3) >> 2) <= (mem0.len as u64) {
                    var wi = (idx >> 2) as i64;
                    while idx < bound {
                        sum += mem0[wi];
                        idx += 4;
                        wi += 1;
                    }
                    regs[fp + a] = sum as u64;
                    regs[fp + b] = idx as u64;
                } else if remaining < 0 && !mem0_is64 && !s.mems[0].is_flat0 && (idx & 3) == 0 &&
                    idx < bound && bound_u64 <= 0xFFFFFFFC &&
                    mem_check_range(s,0,0,(bound_u64+3) & 0xFFFFFFFC) {
                    // Range-checked, read-only scan. Resolve each sparse chunk once.
                    let end = (bound_u64 + 3) & 0xFFFFFFFC;
                    var at = idx as u64;
                    while at < end {
                        let page = at >> MEM_CHUNK_SHIFT;
                        let base = fast_page(s,pages,page);
                        var stop = (page+1) << MEM_CHUNK_SHIFT;
                        if stop > end { stop = end; }
                        if base >= 0 {
                            var off = base + ((at & ((MEM_CHUNK_SIZE as u64)-1)) as i64);
                            let limit = off + ((stop-at) as i64);
                            while off < limit {
                                sum += binary::u32le(s.mem_chunks,off);
                                off += 4;
                            }
                        }
                        at = stop;
                    }
                    regs[fp+a] = sum as u64;
                    regs[fp+b] = end;
                } else {
                    let ea: u64 = if mem0_is64 { regs[fp + b] } else { idx as u64 };
                    let v,ok = fast_load_word(s,pages,ea);
                    if !ok { return fast_trap(eng,s,trace_inst,ip,csp,mem_bounds_error()); }
                    sum += v;
                    idx += 4;
                    regs[fp + a] = sum as u64;
                    regs[fp + b] = idx as u64;
                    if idx < bound { ip -= 1; }
                }
            },
            67 => { regs[fp+a] = s.globals[store_inst_global(s,inst_id,aux as u32)].val.lo; },
            71 => {
                cursor = FastCursor { ip: ip-1, fp: fp, csp: csp };
                return RunOutcome {},false,0;
            },
            70 => { return fast_trap(eng,s,trace_inst,ip,csp,wtype::err_trap(wtype::TrapCode.Unreachable,"unreachable")); },
            68 => { s.globals[store_inst_global(s,inst_id,aux as u32)].val.lo = regs[fp+a]; },
            66 => {
                // FOP_CALL1_SUB_IMM: a=dst, b=src, c=caller_nregs|(imm<<6), aux=callee_entry_ip
                if csp >= max_depth {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit, "call depth exhausted"), .. }, true, 0;
                }
                let nfp = fp + (c & 63);
                if nfp+1 > local_budget && !fast_locals_fit(eng,s,csp,ip-1,local_budget-1) {
                    return RunOutcome { kind: OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.ResourceLimit,"active local slots limit"), .. },true,0;
                }
                if nfp + 64 >= regs.len || csp >= ret_ip.len {
                    cursor = FastCursor { ip: ip - 1, fp: fp, csp: csp };
                    if remaining >= 0 { remaining += 1; }
                    return RunOutcome {}, true, nfp + 65;
                }
                regs[nfp] = ((regs[fp + b] as! u32) - ((c >> 6) as! u32)) as u64;
                ret_ip[csp] = ip + 1;
                ret_fp[csp] = fp;
                ret_dst[csp] = fp + a;
                csp += 1;
                fp = nfp;
                ip = aux;
            },
            _ => {
                return fast_trap(eng, s, trace_inst, ip, csp, wtype::err_trap(wtype::TrapCode.Other, "invalid fast op"));
            },
        }
    }

    return RunOutcome { kind: OutcomeKind.Returned, .. }, true, 0;
}
