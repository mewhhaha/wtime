namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_reuse;
import aot.store_integer;
import aot.x64_vreg;

// A value can be shared by multiple locals and pending operands. Only
// overwrite a register once its last reference has been consumed.
fn leaf_free(locals: const IntegerValue[:], vals: const IntegerValue[:], avoid: u8) -> u8 {
    for r in VS_SCRATCH_REGS {
        if r != avoid && !integer_live(r,IntegerValue {},locals) &&
            !integer_live(r,IntegerValue {},vals) { return r; }
    }
    return 255;
}

// A guarded leaf has one fallthrough path. Its only exits are traps and
// the final return. Reject spills rather than allocate a partial frame.
fn x64_guarded_leaf(a: X64Asm&, m: const wdec::Module&, bi: i64, traps: X64Traps) -> bool {
    let b = m.bodies[bi];
    let ty = m.subtypes[m.functions[bi]];
    let count = ty.len1 + b.locals_len;
    if ty.len1 > 3 || count > 12 || b.stack_peak > 5 || ty.len2 != 1 ||
        !vs_guarded_leaf(m.insns[b.insns_start..b.insns_start+b.insns_len]) ||
        m.val_types[ty.start2].kind != wtype::ValKind.I32 { return false; }
    var locals: IntegerValue[12] = [IntegerValue {};12];
    var vals: IntegerValue[5] = [IntegerValue {};5];
    for i in ty.len1 {
        if m.val_types[ty.start1+i].kind != wtype::ValKind.I32 { return false; }
        locals[i] = IntegerValue { reg: VS_FAST_ARGS[i], .. };
    }
    for i in b.locals_len {
        if m.local_types[b.locals_start+i].kind != wtype::ValKind.I32 { return false; }
    }
    var state = X64VState {};
    state.bound_val.resize(count,0);
    var sp: i64 = 0;
    let end = b.insns_start + b.insns_len - 1;
    var last: i64[12] = [0;12];
    for j in b.insns_start..end {
        let v = m.insns[j];
        if v.opcode == 0x20 { last[v.a] = j; }
    }
    var ip = b.insns_start;
    while ip < end {
        let ins = m.insns[ip];
        ip += 1;
        let op = ins.opcode;
        if op == 0x20 || op == 0x41 {
            if sp >= 5 { return false; }
            vals[sp] = if op == 0x20 { locals[ins.a] } else { IntegerValue { bits: ins.a as u64, .. } };
            if op == 0x20 && last[ins.a] < ip { locals[ins.a] = IntegerValue {}; }
            sp += 1;
        } else if op == 0x21 || op == 0x22 {
            if sp == 0 { return false; }
            locals[ins.a] = vals[sp-1];
            state.bound_val[ins.a] = 0;
            if op == 0x21 { sp -= 1; }
        } else if op == 4 {
            let n, _, _, _ = vs_match_cold_trap(m,ip-1,end,false);
            if n == 0 || sp == 0 { return false; }
            sp -= 1;
            let x = vals[sp];
            if x.reg != 255 { x64_test_rr(a,false,x.reg,x.reg); }
            else {
                if x.bits != 0 { x64_jmp(a,traps.unreachable); }
                ip += n-1;
                continue;
            }
            x64_jcc(a,CC_NE,traps.unreachable);
            ip += n-1;
        } else {
            if sp == 0 { return false; }
            let unary = op == 0x45 || op == 0x28;
            var rhs = IntegerValue {};
            if !unary {
                if sp < 2 { return false; }
                sp -= 1;
                rhs = vals[sp];
            }
            let lhs = vals[sp-1];
            var reg = lhs.reg;
            if reg == 255 || reg == rhs.reg || integer_live(reg,IntegerValue {},locals[..count]) ||
                integer_live(reg,IntegerValue {},vals[..sp-1]) {
                reg = leaf_free(locals[..count],vals[..sp-1],rhs.reg);
            }
            if reg == 255 { return false; }
            let dst = IntegerValue { reg: reg, .. };
            if op >= 0x45 && op <= 0x4F {
                var left = lhs;
                if lhs.reg == 255 {
                    integer_load(a,false,reg,lhs);
                    left = dst;
                }
                if !integer_alu(a,false,7,left,rhs) { return false; }
                let cc = if op == 0x45 { CC_E } else { INTEGER_CC[op-0x46] };
                let n, _, _, _ = vs_match_cold_trap(m,ip,end,false);
                if n != 0 {
                    x64_jcc(a,cc,traps.unreachable);
                    ip += n;
                    sp -= 1;
                    continue;
                }
                // On fallthrough the comparison is false. The shared
                // matcher only skips pure work and already checked loads.
                let first, _, _, _ = vs_match_or_cold_trap(state,m,ip,end,false);
                if first {
                    x64_jcc(a,cc,traps.unreachable);
                    vals[sp-1] = IntegerValue {};
                    continue;
                }
                if ip < end && m.insns[ip].opcode == 0x72 && sp > 1 {
                    let before = vals[sp-2];
                    let tail, _, _, _ = vs_match_cold_trap(m,ip+1,end,false);
                    if tail != 0 && before.reg == 255 && before.bits == 0 {
                        x64_jcc(a,cc,traps.unreachable);
                        ip += 1+tail;
                        sp -= 2;
                        continue;
                    }
                }
                x64_setcc(a,cc,reg);
                x64_movzx_r8(a,reg,reg);
            } else if op == 0x28 {
                if ins.b != 0 || ins.u64_val > 0x7ffffffb { return false; }
                let mem,_ = wdec::mod_memory_type(m,0);
                if mem.index_type != wtype::IndexType.I32 || mem.shared { return false; }
                // Guarded memory32 covers this zero-extended address and
                // displacement. Do not mark later fields as checked. An OR
                // guard must still evaluate a potentially trapping RHS load.
                var span = if a.implicit_guards { 0 as u64 } else { ins.u64_val + 4 };
                let prev = m.insns[ip-2];
                if span > 0 && (prev.opcode == 0x20 || prev.opcode == 0x22) {
                    if state.bound_val[prev.a] >= span { span = 0; }
                    else {
                        span = vs_field_span(m,ip-1,end,prev.a,span);
                        state.bound_val[prev.a] = span;
                    }
                }
                // Memory32 ignores the high half of an incoming argument,
                // even if the allocator reuses its register for the address.
                if lhs.reg == reg { x64_mov_rr(a,false,reg,reg); }
                else { integer_load(a,false,reg,lhs); }
                if span > 0 {
                    let tmp = leaf_free(locals[..count],vals[..sp-1],reg);
                    if tmp == 255 { return false; }
                    x64_lea_disp(a,tmp,reg,span as! i32);
                    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a,true,0x3B,tmp,R15,a.mem0_len_slot); }
                    else { x64_cmp_rr(a,true,tmp,R13); }
                    x64_jcc(a,CC_A,traps.bounds);
                }
                x64_load_idx32_d(a,reg,R12,reg,ins.u64_val as! i32);
            } else if op == 0x74 || op == 0x76 {
                if rhs.reg != 255 { return false; }
                integer_load(a,false,reg,lhs);
                x64_shift_imm(a,false,if op == 0x74 { 4 } else { 5 },reg,rhs.bits as! u8);
            } else if op == 0x6A || op == 0x6B || (op >= 0x71 && op <= 0x73) {
                let groups: u8[10] = [0,5,0,0,0,0,0,4,1,6];
                integer_load(a,false,reg,lhs);
                if !integer_alu(a,false,groups[op-0x6A],dst,rhs) { return false; }
            } else { return false; }
            vals[sp-1] = dst;
        }
    }
    if sp != 1 { return false; }
    integer_load(a,false,RAX,vals[0]);
    return true;
}
