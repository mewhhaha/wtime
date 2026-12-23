namespace waot;

import std;
import types.error;
import types.types;
import decode.module;
import validate.validator;
import aot.c_ops;
import aot.c_host_range;

struct CLabel {
    id: i64,
    count: i64,
    looped: bool,
    otherwise: bool,
}

struct CSsaLabel {
    id: i64,
    base: i64,
    looped: bool,
    otherwise: bool,
    fast: bool,
    arg_start: i64,
    arg_len: i64,
    res_start: i64,
    res_len: i64,
}

root struct CModInfo {
    mem0_fixed: bool = false,
    mem0_can_grow: bool = true,
    global_written: bool[>..] = [],
    global_const_ok: bool[>..] = [],
    global_const_val: u64[>..] = [],
    direct_fn: bool[>..] = [],
}

fn c_is_direct_sig(m: const wdec::Module&, bi: i64) -> bool {
    let body = m.bodies[bi];
    if body.insns_len >= 3000 { return false; }
    let ft = m.subtypes[m.functions[bi]];
    if ft.len1 > 6 || ft.len2 > 1 { return false; }
    for j in ft.len1 {
        if m.val_types[ft.start1 + j].kind == wtype::ValKind.V128 { return false; }
    }
    if ft.len2 == 1 && m.val_types[ft.start2].kind == wtype::ValKind.V128 { return false; }
    return true;
}

fn c_direct_decl(out: u8[>..]&, m: const wdec::Module&, bi: i64, id: i64) {
    let ft = m.subtypes[m.functions[bi]];
    format(out, "static uint8_t body", id, "(Ctx *restrict ctx");
    for j in ft.len1 { format(out, ",uint64_t lu", j); }
    if ft.len2 == 1 { out.append(",uint64_t *restrict _ret"); }
    out.push(')');
}

root struct CSsaBounds {
    mem0_min: u64 = 0,
    spectre: bool = false,
    guard_variant: bool = false,
    local_is_i32: bool[>..] = [],
    st_c: i64[>..] = [],
    st_m: i64[>..] = [],
    // Only facts written since the last control-flow join are usable.
    // The counter resets for each function, so invalidation is constant
    // time even with thousands of locals. Zero means never written.
    generation: i64 = 1,
    written: i64[>..] = [],
    loc_c: i64[>..] = [],
    loc_m: i64[>..] = [],
}

fn c_ssa_b_push(st: u8[>..]&, b: CSsaBounds&, is_v: u8, c: i64 = -1, mx: i64 = -1) {
    st.push(is_v);
    b.st_c.push(c);
    b.st_m.push(mx);
}

fn c_ssa_b_pop(st: u8[>..]&, b: CSsaBounds&) -> i64, i64 {
    let _ = st.pop();
    let c = b.st_c.pop();
    let mx = b.st_m.pop();
    return c, mx;
}

fn c_ssa_b_resize(st: u8[>..]&, b: CSsaBounds&, n: i64) {
    st.resize(n, 0);
    b.st_c.resize(n, -1);
    b.st_m.resize(n, -1);
}

fn c_ssa_b_clear_locals(b: CSsaBounds&) {
    b.generation += 1;
}

fn c_jump(out: u8[>..]&, label: CLabel, level: i64) {
    if level==0 { out.append("goto done;"); return; }
    if label.count>0 {
        format(out,"memmove(s+base[",level,"],s+sp-",label.count,",",label.count,"*sizeof(V)); ");
    }
    format(out,"sp=base[",level,"]+",label.count,"; goto L",label.id,";");
}

fn c_extern_table(m: const wdec::Module&, table: u32) -> bool {
    let kind = m.tables[table].ty.element.heap.kind;
    return kind == wtype::HeapKind.Extern || kind == wtype::HeapKind.NoExtern;
}

fn c_indirect_check(out: u8[>..]&, m: const wdec::Module&, ins: wdec::Instruction) {
    format(out,"    if (WT_UNLIKELY(a>=",m.tables[ins.b].ty.limits.min,"ULL)) return 3;\n",
        "    WT_SPEC_BARRIER(); a+=WT_BASE",ins.b,"; if (WT_UNLIKELY(!slots[a].run)) return 4;\n",
        "    switch(slots[a].type) {\n");
    for i in m.subtypes.len {
        if wval::defined_subtype(m,0,i as u32,0,ins.a) { format(out,"    case ",i,": break;\n"); }
    }
    out.append("    default: return 4;\n    }\n    WT_SPEC_BARRIER();\n");
}

fn c_call(out: u8[>..]&, m: const wdec::Module&, ins: wdec::Instruction) {
    var ty=ins.a;
    if ins.opcode==0x10 {
        let idx,_=wdec::mod_func_type_idx(m,ins.a);
        ty=idx;
    } else {
        out.append("    a=s[--sp].u;\n");
        c_indirect_check(out,m,ins);
    }
    let ft=m.subtypes[ty];
    format(out,"    sp-=",ft.len1,"; tr=");
    if ins.opcode==0x10 { format(out,"f",ins.a); }
    else { out.append("slots[a].run"); }
    format(out,"(ctx,s+sp); if (tr) return tr; sp+=",ft.len2,";\n");
}

let C_TEMPS: const u8[:] = "    uint64_t a,b,n; uint8_t tr,*p,*q; V v;\n";

fn c_instruction_error(op: u16) -> wtype::Error {
    var err: u8[>..]=[];
    err.append("C backend unsupported opcode 0x");
    wtype::append_hex_padded(err,op,if op>255 { 4 } else { 2 });
    return wtype::err_new(wtype::ErrorKind.Link,err);
}

fn c_ssa_slot(out: u8[>..]&, is_v: bool, idx: i64) {
    format(out, if is_v { "sv" } else { "su" }, idx);
}

fn c_ssa_local(out: u8[>..]&, is_v: bool, idx: u32) {
    format(out, if is_v { "lv" } else { "lu" }, idx);
}

fn c_ssa_note_slot(is_v: bool, idx: i64, max_u: i64&, max_v: i64&) {
    if is_v { if idx + 1 > max_v { max_v = idx + 1; } }
    else { if idx + 1 > max_u { max_u = idx + 1; } }
}

fn c_ssa_jump(
    out: u8[>..]&,
    label: CSsaLabel,
    level: i64,
    sp: i64,
    ltypes: const u8[:],
    ret_is_v: const bool[:],
    direct_sig: bool,
) {
    if level == 0 {
        let n = ret_is_v.len;
        if direct_sig {
            if n == 1 { format(out, "*_ret=su", sp - 1, "; "); }
            out.append("return 0;");
            return;
        }
        for j in n {
            let src = sp - n + j;
            if ret_is_v[j] { format(out, "args[", j, "].v=sv", src, "; "); }
            else { format(out, "args[", j, "].u=su", src, "; "); }
        }
        out.append("return 0;");
        return;
    }
    let count = if label.looped { label.arg_len } else { label.res_len };
    let tstart = if label.looped { label.arg_start } else { label.res_start };
    if count > 0 && label.base != sp - count {
        for j in count {
            let is_v = ltypes[tstart + j] != 0;
            c_ssa_slot(out, is_v, label.base + j);
            out.push('=');
            c_ssa_slot(out, is_v, sp - count + j);
            out.append("; ");
        }
    }
    format(out, "goto L", if label.fast { "F" } else { "" }, label.id, ";");
}

fn c_ssa_addr(out: u8[>..]&, m: const wdec::Module&, mem: u32, idx_slot: i64, off: u64, width: i64, addr_max: i64, b: const CSsaBounds&) -> u8 {
    let mem64 = (mem as i64) < m.memories.len && m.memories[mem].index_type == wtype::IndexType.I64;
    if !mem64 && off <= 0xFFFFFFFF {
        if mem == 0 {
            // Classify the access independently of the memory policy. In
            // hardened builds the inbounds macros use ordinary loads/stores
            // and still need the checked address and barrier below.
            let in_bounds = addr_max >= 0 && ((addr_max as u64) + off + (width as u64)) <= b.mem0_min;
            if in_bounds && !b.spectre {
                format(out, "    p=m0+((uint64_t)(uint32_t)su", idx_slot);
                if off != 0 { format(out, "+", off, "ULL"); }
                out.append(");\n");
                return 2;
            }
            if b.guard_variant {
                out.append("#ifdef WT_GUARD_ACTIVE\n");
                format(out, "    p=m0+((uint64_t)(uint32_t)su", idx_slot);
                if off != 0 { format(out, "+", off, "ULL"); }
                out.append(");\n#else\n");
            }
            format(out, "    a=(uint32_t)su", idx_slot, "; if (WT_UNLIKELY(a+", off + (width as u64), "ULL>n0)) return 2; WT_SPEC_BARRIER(); p=m0+a");
            if off != 0 { format(out, "+", off, "ULL"); }
            out.append(";\n");
            if b.guard_variant { out.append("#endif\n"); }
            return if in_bounds { 2 } else { 1 };
        }
        format(out, "    a=(uint32_t)su", idx_slot, "; if (WT_UNLIKELY(a+", off + (width as u64), "ULL>n", mem, ")) return 2; WT_SPEC_BARRIER(); p=m", mem, "+a");
        if off != 0 { format(out, "+", off, "ULL"); }
        out.append(";\n");
    } else {
        format(out, "    p=range((Memory){m", mem, ",n", mem, ",1},su", idx_slot, ",", off, "ULL,", width, "); if (WT_UNLIKELY(!p)) return 2;\n");
    }
    return 0;
}

fn c_ssa_memory(
    out: u8[>..]&,
    m: const wdec::Module&,
    ins: wdec::Instruction,
    st: u8[>..]&,
    b: CSsaBounds&,
    max_u: i64&,
    max_v: i64&,
) {
    let widths: u8[23] = [4,8,4,8,1,1,2,2,1,1,2,2,4,4,4,8,4,8,1,2,1,2,4];
    let op = ins.opcode;
    let lane = op >= 0xfd54;
    let store = (op >= 0x36 && op <= 0x3e) || op == 0xfd0b || op >= 0xfd58;
    let width: i64 = if lane { 1 << (op & 3) } else if op > 0x3e { 16 } else { widths[op - 0x28] as i64 };
    var val_slot: i64 = 0;
    if store || lane {
        let _, _ = c_ssa_b_pop(st, b);
        val_slot = st.len;
    }
    let _, addr_max = c_ssa_b_pop(st, b);
    let addr_slot = st.len;
    let mode = c_ssa_addr(out, m, ins.b, addr_slot, ins.u64_val, width, addr_max, b);
    let lm = if mode == 2 { "WT_M0_L_INBOUNDS" } else { "WT_M0_L" };
    let sm = if mode == 2 { "WT_M0_S_INBOUNDS" } else { "WT_M0_S" };
    if store {
        if mode != 0 {
            if op == 0xfd0b {
                format(out, "    ", sm, "(wt_u128u,p,sv", val_slot, ");\n");
            } else if lane {
                let bits = width * 8;
                format(out, "    ", sm, "(wt_u", bits, "u,p,wt_as_u", bits, "(sv", val_slot, ")[", ins.aux, "]);\n");
            } else {
                let bits = width * 8;
                format(out, "    ", sm, "(wt_u", bits, "u,p,su", val_slot, ");\n");
            }
            return;
        }
        if op == 0xfd0b {
            format(out, "    memcpy(p,&sv", val_slot, ",16);\n");
        } else if lane {
            let bits = width * 8;
            format(out, "    { uint", bits, "_t _t=wt_as_u", bits, "(sv", val_slot, ")[", ins.aux, "]; memcpy(p,&_t,", width, "); }\n");
        } else if width == 1 {
            format(out, "    *p=(uint8_t)su", val_slot, ";\n");
        } else if width == 2 {
            format(out, "    { uint16_t _t=(uint16_t)su", val_slot, "; memcpy(p,&_t,2); }\n");
        } else if width == 4 {
            format(out, "    { uint32_t _t=(uint32_t)su", val_slot, "; memcpy(p,&_t,4); }\n");
        } else {
            format(out, "    memcpy(p,&su", val_slot, ",8);\n");
        }
        return;
    }
    let dst = st.len;
    if op == 0xfd00 {
        c_ssa_b_push(st, b, 1);
        c_ssa_note_slot(true, dst, max_u, max_v);
        if mode != 0 { format(out, "    ", lm, "(wt_u128u,p,sv", dst, ");\n"); }
        else { format(out, "    memcpy(&sv", dst, ",p,16);\n"); }
    } else if lane {
        c_ssa_b_push(st, b, 1);
        c_ssa_note_slot(true, dst, max_u, max_v);
        if mode != 0 {
            let bits = width * 8;
            format(out, "    { uint", bits, "_t _t; ", lm, "(wt_u", bits, "u,p,_t); sv", dst, "=wt_simd_replace(sv", val_slot, ",", bits, ",", ins.aux, ",_t); }\n");
        } else {
            format(out, "    a=0; memcpy(&a,p,", width, "); sv", dst, "=wt_simd_replace(sv", val_slot, ",", width * 8, ",", ins.aux, ",a);\n");
        }
    } else {
        let rmax: i64 = if op == 0x2d { 255 } else if op == 0x2f { 65535 } else { -1 };
        c_ssa_b_push(st, b, 0, -1, rmax);
        c_ssa_note_slot(false, dst, max_u, max_v);
        if mode != 0 {
            if op == 0x28 || op == 0x2a || op == 0x35 {
                format(out, "    { uint32_t _t; ", lm, "(wt_u32u,p,_t); su", dst, "=_t; }\n");
            } else if op == 0x29 || op == 0x2b {
                format(out, "    ", lm, "(wt_u64u,p,su", dst, ");\n");
            } else if op == 0x2d || op == 0x31 {
                format(out, "    { uint8_t _t; ", lm, "(wt_u8u,p,_t); su", dst, "=_t; }\n");
            } else if op == 0x2c {
                format(out, "    { uint8_t _t; ", lm, "(wt_u8u,p,_t); su", dst, "=(uint32_t)(int8_t)_t; }\n");
            } else if op == 0x30 {
                format(out, "    { uint8_t _t; ", lm, "(wt_u8u,p,_t); su", dst, "=(uint64_t)(int8_t)_t; }\n");
            } else if op == 0x2f || op == 0x33 {
                format(out, "    { uint16_t _t; ", lm, "(wt_u16u,p,_t); su", dst, "=_t; }\n");
            } else if op == 0x2e {
                format(out, "    { uint16_t _t; ", lm, "(wt_u16u,p,_t); su", dst, "=(uint32_t)(int16_t)_t; }\n");
            } else if op == 0x32 {
                format(out, "    { uint16_t _t; ", lm, "(wt_u16u,p,_t); su", dst, "=(uint64_t)(int16_t)_t; }\n");
            } else {
                format(out, "    { uint32_t _t; ", lm, "(wt_u32u,p,_t); su", dst, "=(uint64_t)(int32_t)_t; }\n");
            }
            return;
        }
        if op == 0x28 || op == 0x2a || op == 0x35 {
            format(out, "    { uint32_t _t; memcpy(&_t,p,4); su", dst, "=_t; }\n");
        } else if op == 0x29 || op == 0x2b {
            format(out, "    memcpy(&su", dst, ",p,8);\n");
        } else if op == 0x2d || op == 0x31 {
            format(out, "    su", dst, "=*p;\n");
        } else if op == 0x2c {
            format(out, "    su", dst, "=(uint32_t)(int8_t)*p;\n");
        } else if op == 0x30 {
            format(out, "    su", dst, "=(uint64_t)(int8_t)*p;\n");
        } else if op == 0x2f || op == 0x33 {
            format(out, "    { uint16_t _t; memcpy(&_t,p,2); su", dst, "=_t; }\n");
        } else if op == 0x2e {
            format(out, "    { int16_t _t; memcpy(&_t,p,2); su", dst, "=(uint32_t)_t; }\n");
        } else if op == 0x32 {
            format(out, "    { int16_t _t; memcpy(&_t,p,2); su", dst, "=(uint64_t)_t; }\n");
        } else {
            format(out, "    { int32_t _t; memcpy(&_t,p,4); su", dst, "=(uint64_t)_t; }\n");
        }
    }
}

fn c_ssa_extended_load(
    out: u8[>..]&,
    m: const wdec::Module&,
    ins: wdec::Instruction,
    st: u8[>..]&,
    b: CSsaBounds&,
    max_u: i64&,
    max_v: i64&,
) {
    let op = ins.opcode;
    let extend = op <= 0xfd06;
    let splat = op >= 0xfd07 && op <= 0xfd0a;
    let width: i64 = if extend { 1 << ((op - 0xfd01) / 2) } else if splat { 1 << (op - 0xfd07) }
        else if op == 0xfd5c { 4 } else { 8 };
    let bytes = if extend { 8 } else { width };
    let _, addr_max = c_ssa_b_pop(st, b);
    let dst = st.len;
    let mode = c_ssa_addr(out, m, ins.b, dst, ins.u64_val, bytes, addr_max, b);
    let lm = if mode == 2 { "WT_M0_L_INBOUNDS" } else { "WT_M0_L" };
    c_ssa_b_push(st, b, 1);
    c_ssa_note_slot(true, dst, max_u, max_v);
    if mode != 0 {
        if extend {
            let exts: const u8[:][6] = ["87","89","a7","a9","c7","c9"];
            format(out, "    { uint64_t _t; ", lm, "(wt_u64u,p,_t); sv", dst, "=wt_simd_", exts[op - 0xfd01], "(WT_V128_PAIR(_t,0ULL)); }\n");
        } else if splat {
            let bits = width * 8;
            format(out, "    { uint", bits, "_t _t; ", lm, "(wt_u", bits, "u,p,_t); sv", dst, "=wt_simd_splat(", bits, ",_t); }\n");
        } else if op == 0xfd5c {
            format(out, "    { uint32_t _t; ", lm, "(wt_u32u,p,_t); sv", dst, "=WT_V128_PAIR(_t,0ULL); }\n");
        } else {
            format(out, "    { uint64_t _t; ", lm, "(wt_u64u,p,_t); sv", dst, "=WT_V128_PAIR(_t,0ULL); }\n");
        }
        return;
    }
    if extend {
        let exts: const u8[:][6] = ["87","89","a7","a9","c7","c9"];
        format(out, "    { uint64_t _t; memcpy(&_t,p,8); sv", dst, "=wt_simd_", exts[op - 0xfd01], "(WT_V128_PAIR(_t,0ULL)); }\n");
    } else if splat {
        format(out, "    a=0; memcpy(&a,p,", width, "); sv", dst, "=wt_simd_splat(", width * 8, ",a);\n");
    } else if op == 0xfd5c {
        format(out, "    { uint32_t _t; memcpy(&_t,p,4); sv", dst, "=WT_V128_PAIR(_t,0ULL); }\n");
    } else {
        format(out, "    { uint64_t _t; memcpy(&_t,p,8); sv", dst, "=WT_V128_PAIR(_t,0ULL); }\n");
    }
}

fn c_ssa_numeric(out: u8[>..]&, op: u16, st: u8[>..]&, b: CSsaBounds&, max_u: i64&) -> bool {
    if op == 0x45 || op == 0x50 {
        let dst = st.len - 1;
        format(out, "    su", dst, "=!su", dst, ";\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = 1;
        return true;
    }
    if op >= 0x46 && op <= 0x66 {
        let ops: const u8[:][10] = ["==","!=","<","<",">",">","<=","<=",">=",">="];
        let fops: const u8[:][6] = ["==","!=","<",">","<=",">="];
        let float = op >= 0x5b;
        let index = if op >= 0x61 { op - 0x61 } else if float { op - 0x5b } else if op >= 0x51 { op - 0x51 } else { op - 0x46 };
        let cast = if op >= 0x61 { "wt_f64_bits" } else if float { "wt_f32_bits" } else if (index & 1) == 1 || index < 2 {
            if op < 0x51 { "(uint32_t)" } else { "" }
        } else if op >= 0x51 { "(int64_t)" } else { "(int32_t)" };
        let compare = if float { fops[index] } else { ops[index] };
        let _, _ = c_ssa_b_pop(st, b);
        let rhs = st.len;
        let lhs = rhs - 1;
        format(out, "    su", lhs, "=", cast, "(su", lhs, ")", compare, cast, "(su", rhs, ");\n");
        b.st_c[lhs] = -1;
        b.st_m[lhs] = 1;
        return true;
    }
    if op >= 0x67 && op <= 0x8a {
        let wide = op >= 0x79;
        let w = if wide { "64" } else { "32" };
        let sign = if wide { "(int64_t)" } else { "(int32_t)" };
        let narrow = if wide { "" } else { "(uint32_t)" };
        let kind = if wide { op - 0x79 } else { op - 0x67 };
        let ops: const u8[:][15] = ["clz","ctz","popcount","+","-","*","/","/","%","%","&","|","^","<<",">>"];
        if kind < 3 {
            let dst = st.len - 1;
            format(out, "    a=su", dst, "; su", dst, "=a ? __builtin_", ops[kind], if wide { "ll" } else { "" },
                "(a) : ", if kind == 2 { "0" } else { w }, ";\n");
            b.st_c[dst] = -1;
            b.st_m[dst] = if wide { -1 } else { 32 };
            return true;
        }
        let bc, bm = c_ssa_b_pop(st, b);
        let rhs = st.len;
        let lhs = rhs - 1;
        let ac = b.st_c[lhs];
        let am = b.st_m[lhs];
        let cast_u = if wide { "" } else { "(uint32_t)" };
        if kind >= 6 && kind <= 9 { format(out, "    if (WT_UNLIKELY(!", cast_u, "su", rhs, ")) return 5;\n"); }
        if kind == 6 || kind == 8 {
            format(out, "    a=su", lhs, "; b=su", rhs, "; if (WT_UNLIKELY(", sign, "a==INT", w, "_MIN && ", sign, "b==-1)) ",
                if kind == 6 { "return 6;" } else { "a=0;" }, "\n");
            format(out, "    su", lhs, "=", narrow, "(", sign, "a", ops[kind], sign, "b);\n");
        } else if kind >= 16 {
            let l = if kind == 16 { "<<" } else { ">>" };
            let r = if kind == 16 { ">>" } else { "<<" };
            format(out, "    a=", cast_u, "su", lhs, "; b=", cast_u, "su", rhs, "; su", lhs, "=", narrow, "((", cast_u, "a", l, "(b% ", w, ")) | (", cast_u, "a", r, "((-b)% ", w, ")));\n");
        } else if kind >= 13 {
            format(out, "    su", lhs, "=", narrow, "(", if kind == 14 { sign } else { cast_u }, "su", lhs,
                if kind == 13 { "<<" } else { ">>" }, "((uint32_t)su", rhs, "% ", w, "));\n");
        } else {
            format(out, "    su", lhs, "=", narrow, "(", cast_u, "su", lhs, ops[kind], cast_u, "su", rhs, ");\n");
        }
        var nc: i64 = -1;
        var nm: i64 = -1;
        if !wide {
            if op == 0x6a {
                if ac >= 0 && bc >= 0 { nc = (ac + bc) & 0xFFFFFFFF; }
                if am >= 0 && bm >= 0 && am + bm <= 0xFFFFFFFF { nm = am + bm; }
            } else if op == 0x6c {
                if ac >= 0 && bc >= 0 { nc = (((ac as u64) * (bc as u64)) & 0xFFFFFFFF) as i64; }
                if am >= 0 && bm >= 0 && (am as u64) * (bm as u64) <= 0xFFFFFFFF { nm = am * bm; }
            } else if op == 0x71 {
                if ac >= 0 && bc >= 0 { nc = ac & bc; }
                if am >= 0 && bm >= 0 { nm = if am < bm { am } else { bm }; }
                else if am >= 0 { nm = am; }
                else if bm >= 0 { nm = bm; }
            } else if op == 0x74 {
                if bc >= 0 {
                    let sh = bc & 31;
                    if ac >= 0 { nc = (ac << sh) & 0xFFFFFFFF; }
                    if am >= 0 && am <= (0xFFFFFFFF >> sh) { nm = am << sh; }
                }
            } else if op == 0x76 {
                if bc >= 0 {
                    let sh = bc & 31;
                    if ac >= 0 { nc = ac >> sh; }
                    let base_m: i64 = if am >= 0 { am } else { 0xFFFFFFFF };
                    nm = base_m >> sh;
                }
            }
        }
        b.st_c[lhs] = nc;
        b.st_m[lhs] = nm;
        return true;
    }
    let arity = c_float_arity(op);
    if arity != 0 {
        if arity == 2 { let _, _ = c_ssa_b_pop(st,b); }
        let lhs = st.len-1;
        format(out,"    { uint64_t fp_dst=su",lhs,";\n");
        if arity == 2 { format(out,"    uint64_t fp_rhs=su",st.len,";\n"); }
        c_float(out,op,"fp_dst","fp_rhs");
        format(out,"    su",lhs,"=fp_dst; }\n");
        b.st_c[lhs] = -1;
        b.st_m[lhs] = -1;
        return true;
    }
    if op >= 0xb2 && op <= 0xbb {
        let casts: const u8[:][5] = ["(int32_t)","(uint32_t)","(int64_t)","(uint64_t)","wt_f64_bits"];
        let cast = if op == 0xbb { "wt_f32_bits" } else { casts[(op - 0xb2) % 5] };
        let dst = st.len - 1;
        format(out, "    su", dst, "=bits", if op >= 0xb7 { "64" } else { "32" }, "(", cast, "(su", dst, "));\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    if op == 0xa7 {
        let dst = st.len - 1;
        format(out, "    su", dst, "=(uint32_t)su", dst, ";\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    if op == 0xac {
        let dst = st.len - 1;
        format(out, "    su", dst, "=(uint64_t)(int32_t)su", dst, ";\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    if op >= 0xc0 && op <= 0xc4 {
        let widths: u8[5] = [8,16,8,16,32];
        let dst = st.len - 1;
        format(out, "    su", dst, "=", if op <= 0xc1 { "(uint32_t)" } else { "(uint64_t)" }, "(int", widths[op - 0xc0], "_t)su", dst, ";\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    let _ = max_u;
    if op == 0xad || (op >= 0xbc && op <= 0xbf) {
        let dst = st.len - 1;
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    return false;
}

fn c_ssa_simd(out: u8[>..]&, ins: wdec::Instruction, st: u8[>..]&, b: CSsaBounds&, max_u: i64&, max_v: i64&) -> bool {
    let op = ins.opcode;
    if op >= 0xfa00 && op <= 0xfa13 {
        let sub = op - 0xfa00;
        if sub == 0 {
            let _, _ = c_ssa_b_pop(st, b);
            let rhs = st.len;
            let lhs = rhs - 1;
            format(out, "    sv", lhs, "=wt_simd_0e(sv", lhs, ",sv", rhs, ");\n");
        } else if sub <= 4 {
            let names: const u8[:][4] = ["f8","f9","fc","fd"];
            let dst = st.len - 1;
            format(out, "    sv", dst, "=wt_simd_", names[sub - 1], "(sv", dst, ");\n");
        } else if sub <= 8 {
            let names: const u8[:][4] = ["r05","r06","r07","r08"];
            let _, _ = c_ssa_b_pop(st, b);
            let _, _ = c_ssa_b_pop(st, b);
            let dst = st.len - 1;
            format(out, "    sv", dst, "=wt_simd_", names[sub - 5], "(sv", dst, ",sv", dst + 1, ",sv", dst + 2, ");\n");
        } else if sub <= 12 {
            let _, _ = c_ssa_b_pop(st, b);
            let _, _ = c_ssa_b_pop(st, b);
            let dst = st.len - 1;
            format(out, "    sv", dst, "=wt_simd_52(sv", dst, ",sv", dst + 1, ",sv", dst + 2, ");\n");
        } else if sub <= 16 {
            let names: const u8[:][4] = ["e8","e9","f4","f5"];
            let _, _ = c_ssa_b_pop(st, b);
            let rhs = st.len;
            let lhs = rhs - 1;
            format(out, "    sv", lhs, "=wt_simd_", names[sub - 13], "(sv", lhs, ",sv", rhs, ");\n");
        } else if sub == 17 {
            let _, _ = c_ssa_b_pop(st, b);
            let rhs = st.len;
            let lhs = rhs - 1;
            format(out, "    sv", lhs, "=wt_simd_82(sv", lhs, ",sv", rhs, ");\n");
        } else if sub == 18 {
            let _, _ = c_ssa_b_pop(st, b);
            let rhs = st.len;
            let lhs = rhs - 1;
            format(out, "    sv", lhs, "=wt_simd_r12(sv", lhs, ",sv", rhs, ");\n");
        } else {
            let _, _ = c_ssa_b_pop(st, b);
            let _, _ = c_ssa_b_pop(st, b);
            let dst = st.len - 1;
            format(out, "    sv", dst, "=wt_simd_r13(sv", dst, ",sv", dst + 1, ",sv", dst + 2, ");\n");
        }
        let top = st.len - 1;
        b.st_c[top] = -1;
        b.st_m[top] = -1;
        return true;
    }
    if op < 0xfd00 || op > 0xfdff { return false; }
    let sub = op & 0xff;
    if sub == 0x0c {
        let dst = st.len;
        c_ssa_b_push(st, b, 1);
        c_ssa_note_slot(true, dst, max_u, max_v);
        format(out, "    sv", dst, "=WT_V128_PAIR(", ins.u64_val, "ULL,", ins.u64_val2, "ULL);\n");
        return true;
    }
    if sub == 0x0d {
        let _, _ = c_ssa_b_pop(st, b);
        let rhs = st.len;
        let lhs = rhs - 1;
        format(out, "    sv", lhs, "=wt_from_u8(__builtin_shufflevector(wt_as_u8(sv", lhs, "),wt_as_u8(sv", rhs, ")");
        for j in 16 {
            let word = if j < 8 { ins.u64_val } else { ins.u64_val2 };
            let lane = (word >> (8 * (j % 8))) & 31;
            format(out, ",", lane);
        }
        out.append("));\n");
        b.st_c[lhs] = -1;
        b.st_m[lhs] = -1;
        return true;
    }
    if sub >= 0x0f && sub <= 0x14 {
        let bits: u8[6] = [8,16,32,64,32,64];
        let dst = st.len - 1;
        st[dst] = 1;
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        c_ssa_note_slot(true, dst, max_u, max_v);
        format(out, "    sv", dst, "=wt_simd_splat(", bits[sub - 0x0f], ",su", dst, ");\n");
        return true;
    }
    if sub >= 0x15 && sub <= 0x22 {
        let bits: u8[14] = [8,8,8,16,16,16,32,32,64,64,32,32,64,64];
        let bw = bits[sub - 0x15];
        if sub == 0x17 || sub == 0x1a || sub == 0x1c || sub == 0x1e || sub == 0x20 || sub == 0x22 {
            let _, _ = c_ssa_b_pop(st, b);
            let val = st.len;
            let vec = val - 1;
            format(out, "    sv", vec, "=wt_simd_replace(sv", vec, ",", bw, ",", ins.a, ",su", val, ");\n");
            b.st_c[vec] = -1;
            b.st_m[vec] = -1;
        } else {
            let dst = st.len - 1;
            st[dst] = 0;
            c_ssa_note_slot(false, dst, max_u, max_v);
            format(out, "    su", dst, "=");
            if sub == 0x15 { format(out, "(uint32_t)(int32_t)wt_as_i8(sv", dst, ")[", ins.a, "];\n"); }
            else if sub == 0x16 { format(out, "(uint32_t)wt_as_u8(sv", dst, ")[", ins.a, "];\n"); }
            else if sub == 0x18 { format(out, "(uint32_t)(int32_t)wt_as_i16(sv", dst, ")[", ins.a, "];\n"); }
            else if sub == 0x19 { format(out, "(uint32_t)wt_as_u16(sv", dst, ")[", ins.a, "];\n"); }
            else if sub == 0x1b || sub == 0x1f { format(out, "(uint32_t)wt_as_u32(sv", dst, ")[", ins.a, "];\n"); }
            else { format(out, "(uint64_t)wt_as_u64(sv", dst, ")[", ins.a, "];\n"); }
            b.st_c[dst] = -1;
            b.st_m[dst] = if sub == 0x16 { 255 } else if sub == 0x19 { 65535 } else { -1 };
        }
        return true;
    }
    if sub == 0x52 {
        let _, _ = c_ssa_b_pop(st, b);
        let _, _ = c_ssa_b_pop(st, b);
        let dst = st.len - 1;
        format(out, "    sv", dst, "=wt_simd_52(sv", dst, ",sv", dst + 1, ",sv", dst + 2, ");\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    if sub == 0x53 || sub == 0x63 || sub == 0x64 || sub == 0x83 || sub == 0x84
        || sub == 0xa3 || sub == 0xa4 || sub == 0xc3 || sub == 0xc4 {
        let dst = st.len - 1;
        st[dst] = 0;
        c_ssa_note_slot(false, dst, max_u, max_v);
        format(out, "    su", dst, "=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        format(out, "(sv", dst, ");\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = if sub == 0x64 { 65535 } else if sub == 0x84 { 255 } else if sub == 0xa4 { 15 } else if sub == 0xc4 { 3 } else { 1 };
        return true;
    }
    if (sub >= 0x6b && sub <= 0x6d) || (sub >= 0x8b && sub <= 0x8d)
        || (sub >= 0xab && sub <= 0xad) || (sub >= 0xcb && sub <= 0xcd) {
        let _, _ = c_ssa_b_pop(st, b);
        let cnt = st.len;
        let vec = cnt - 1;
        format(out, "    sv", vec, "=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        format(out, "(sv", vec, ",(uint32_t)su", cnt, ");\n");
        b.st_c[vec] = -1;
        b.st_m[vec] = -1;
        return true;
    }
    if wdec::simd_unary(op) {
        let dst = st.len - 1;
        format(out, "    sv", dst, "=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        format(out, "(sv", dst, ");\n");
        b.st_c[dst] = -1;
        b.st_m[dst] = -1;
        return true;
    }
    if c_simd_binary(sub) {
        let _, _ = c_ssa_b_pop(st, b);
        let rhs = st.len;
        let lhs = rhs - 1;
        format(out, "    sv", lhs, "=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        format(out, "(sv", lhs, ",sv", rhs, ");\n");
        b.st_c[lhs] = -1;
        b.st_m[lhs] = -1;
        return true;
    }
    return false;
}

fn c_hr_end_expr(out: u8[>..]&, end: const CHrEnd&, cutoff: u32, is_counted: bool) {
    if is_counted {
        out.append("_hr_mc");
    } else {
        format(out, "(uint64_t)(uint32_t)lu", cutoff);
    }
    for i in 0..end.n_locals {
        format(out, "+(uint32_t)lu", end.locals[i]);
    }
    if end.bias != 0 {
        format(out, "+", end.bias, "ULL");
    }
}

fn c_ssa_emit_insn(
    m: const wdec::Module&,
    bi: i64,
    ip: i64,
    wide: bool,
    fast_mode: bool,
    direct_sig: bool,
    cmod: const CModInfo&,
    ro_globals: const bool[:],
    local_is_v: const bool[:],
    ret_is_v: const bool[:],
    used_mems: const bool[:],
    ltypes: u8[>..]&,
    labels: CSsaLabel[>..]&,
    st: u8[>..]&,
    b: CSsaBounds&,
    max_u: i64&,
    max_v: i64&,
    dead: bool&,
    dead_depth: i64&,
    code: u8[>..]&,
) -> wtype::Error {
    let ft = m.subtypes[m.functions[bi]];
    let ins = m.insns[ip];
    let op = ins.opcode;
    let level = labels.len - 1;

    if dead {
        if op == 2 || op == 3 || op == 4 {
            dead_depth += 1;
        } else if op == 5 {
            if dead_depth == 0 {
                c_ssa_b_clear_locals(b);
                let lbl = labels[level];
                format(code, "E", if lbl.fast { "F" } else { "" }, lbl.id, ": ;\n");
                labels[level].otherwise = false;
                c_ssa_b_resize(st, b, lbl.base);
                for j in lbl.arg_len {
                    let t = ltypes[lbl.arg_start + j];
                    c_ssa_note_slot(t != 0, st.len, max_u, max_v);
                    c_ssa_b_push(st, b, t);
                }
                dead = false;
            }
        } else if op == 0x0b {
            if dead_depth > 0 {
                dead_depth -= 1;
            } else {
                c_ssa_b_clear_locals(b);
                let lbl = labels[level];
                if lbl.otherwise { format(code, "E", if lbl.fast { "F" } else { "" }, lbl.id, ": ;\n"); }
                if level != 0 && !lbl.looped { format(code, "L", if lbl.fast { "F" } else { "" }, lbl.id, ": ;\n"); }
                labels.resize(level);
                if level != 0 {
                    c_ssa_b_resize(st, b, lbl.base);
                    for j in lbl.res_len {
                        let t = ltypes[lbl.res_start + j];
                        c_ssa_note_slot(t != 0, st.len, max_u, max_v);
                        c_ssa_b_push(st, b, t);
                    }
                    dead = false;
                }
            }
        }
        return wtype::err_ok();
    }

    if op == 2 || op == 3 || op == 4 {
            if op == 3 { c_ssa_b_clear_locals(b); }
            let bt = ins.u64_val as! i64;
            let a_start = ltypes.len;
            var a_len: i64 = 0;
            var r_len: i64 = 0;
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE || bt < 0 {
                if bt != -64 {
                    r_len = 1;
                    ltypes.push(if bt == -5 { 1 } else { 0 });
                }
            } else {
                let bft = m.subtypes[bt];
                a_len = bft.len1;
                r_len = bft.len2;
                for j in a_len { ltypes.push(if m.val_types[bft.start1 + j].kind == wtype::ValKind.V128 { 1 } else { 0 }); }
                for j in r_len { ltypes.push(if m.val_types[bft.start2 + j].kind == wtype::ValKind.V128 { 1 } else { 0 }); }
            }
            let r_start = a_start + a_len;
            // Keep unrelated translation units identical after earlier
            // bodies change length. Zero denotes the function label.
            let label_id = 1 + ip - m.bodies[bi].insns_start;
            let pfx = if fast_mode { "F" } else { "" };
            if op == 4 {
                let _, _ = c_ssa_b_pop(st, b);
                format(code, "    if (!su", st.len, ") goto E", pfx, label_id, ";\n");
            }
            let base = st.len - a_len;
            if op == 3 { format(code, "L", pfx, label_id, ": ;\n"); }
            labels.push(CSsaLabel {
                id: label_id, base: base, looped: op == 3, otherwise: op == 4, fast: fast_mode,
                arg_start: a_start, arg_len: a_len, res_start: r_start, res_len: r_len,
            });
        } else if op == 5 {
            c_ssa_b_clear_locals(b);
            let lbl = labels[level];
            let pfx = if lbl.fast { "F" } else { "" };
            format(code, "    goto L", pfx, lbl.id, ";\nE", pfx, lbl.id, ": ;\n");
            labels[level].otherwise = false;
            c_ssa_b_resize(st, b, lbl.base);
            for j in lbl.arg_len {
                let t = ltypes[lbl.arg_start + j];
                c_ssa_note_slot(t != 0, st.len, max_u, max_v);
                c_ssa_b_push(st, b, t);
            }
        } else if op == 0x0b {
            c_ssa_b_clear_locals(b);
            let lbl = labels[level];
            let pfx = if lbl.fast { "F" } else { "" };
            if lbl.otherwise { format(code, "E", pfx, lbl.id, ": ;\n"); }
            if level != 0 && !lbl.looped { format(code, "L", pfx, lbl.id, ": ;\n"); }
            labels.resize(level);
            if level == 0 {
                if direct_sig {
                    if ft.len2 == 1 { format(code, "    *_ret=su", st.len - 1, ";\n"); }
                } else {
                    for j in ft.len2 {
                        let src = st.len - ft.len2 + j;
                        if ret_is_v[j] { format(code, "    args[", j, "].v=sv", src, ";\n"); }
                        else { format(code, "    args[", j, "].u=su", src, ";\n"); }
                    }
                }
                code.append("    return 0;\n");
            } else {
                c_ssa_b_resize(st, b, lbl.base);
                for j in lbl.res_len {
                    let t = ltypes[lbl.res_start + j];
                    c_ssa_note_slot(t != 0, st.len, max_u, max_v);
                    c_ssa_b_push(st, b, t);
                }
            }
        } else if op == 0x0c || op == 0x0d {
            let target = level - (ins.a as i64);
            if op == 0x0d {
                let _, _ = c_ssa_b_pop(st, b);
                format(code, "    if (su", st.len, ") { ");
                c_ssa_jump(code, labels[target], target, st.len, ltypes, ret_is_v, direct_sig);
                code.append(" }\n");
            } else {
                code.append("    { ");
                c_ssa_jump(code, labels[target], target, st.len, ltypes, ret_is_v, direct_sig);
                code.append(" }\n");
                dead = true;
                dead_depth = 0;
            }
        } else if op == 0x0e {
            let _, _ = c_ssa_b_pop(st, b);
            let idx_slot = st.len;
            let count = wdec::pool_len(ins);
            format(code, "    switch (su", idx_slot, ") {\n");
            for i in count + 1 {
                if i < count { format(code, "    case ", i, ": "); }
                else { code.append("    default: "); }
                let distance = if i < count { m.u32_pool[wdec::pool_start(ins) + i] } else { ins.b };
                let target = level - (distance as i64);
                c_ssa_jump(code, labels[target], target, st.len, ltypes, ret_is_v, direct_sig);
                code.push('\n');
            }
            code.append("    }\n");
            dead = true;
            dead_depth = 0;
        } else if op == 0x0f {
            code.append("    { ");
            c_ssa_jump(code, labels[0], 0, st.len, ltypes, ret_is_v, direct_sig);
            code.append(" }\n");
            dead = true;
            dead_depth = 0;
        } else if op == 0x00 {
            code.append("    return 1;\n");
            dead = true;
            dead_depth = 0;
        } else if op == 0x01 {
            // nop
        } else if op == 0x10 || op == 0x11 {
            var ty = ins.a;
            if op == 0x10 {
                let idx, _ = wdec::mod_func_type_idx(m, ins.a);
                ty = idx;
            } else {
                let _, _ = c_ssa_b_pop(st, b);
                format(code,"    a=su",st.len,";\n");
                c_indirect_check(code,m,ins);
            }
            let cft = m.subtypes[ty];
            let base = st.len - cft.len1;
            let use_direct = op == 0x10 && (ins.a as i64) < cmod.direct_fn.len && cmod.direct_fn[ins.a];
            if use_direct {
                c_ssa_b_resize(st, b, base);
                if cft.len2 == 1 {
                    let dst = st.len;
                    c_ssa_b_push(st, b, 0);
                    c_ssa_note_slot(false, dst, max_u, max_v);
                    format(code, "    { uint64_t _r=0; tr=body", ins.a, "(ctx");
                    for j in cft.len1 { format(code, ",su", base + j); }
                    format(code, ",&_r); if (WT_UNLIKELY(tr)) return tr; su", dst, "=_r; }\n");
                } else {
                    format(code, "    tr=body", ins.a, "(ctx");
                    for j in cft.len1 { format(code, ",su", base + j); }
                    code.append("); if (WT_UNLIKELY(tr)) return tr;\n");
                }
                if used_mems[0] && cmod.mem0_can_grow { code.append("    n0=ctx->mem[0].len; WT_ASSUME_MEM0_MIN(n0);\n"); }
            } else {
                for j in cft.len1 {
                    let is_v = m.val_types[cft.start1 + j].kind == wtype::ValKind.V128;
                    if is_v { format(code, "    ca[", j, "].v=sv", base + j, ";\n"); }
                    else { format(code, "    ca[", j, "].u=su", base + j, ";\n"); }
                }
                c_ssa_b_resize(st, b, base);
                code.append("    tr=");
                if op == 0x10 { format(code, "f", ins.a); }
                else { code.append("slots[a].run"); }
                format(code, "(ctx,", if cft.len1 > 0 || cft.len2 > 0 { "ca" } else { "NULL" }, "); if (WT_UNLIKELY(tr)) return tr;\n");
                if used_mems[0] && cmod.mem0_can_grow { code.append("    n0=ctx->mem[0].len; WT_ASSUME_MEM0_MIN(n0);\n"); }
                for j in cft.len2 {
                    let is_v = m.val_types[cft.start2 + j].kind == wtype::ValKind.V128;
                    let dst = st.len;
                    c_ssa_b_push(st, b, if is_v { 1 } else { 0 });
                    c_ssa_note_slot(is_v, dst, max_u, max_v);
                    if is_v { format(code, "    sv", dst, "=ca[", j, "].v;\n"); }
                    else { format(code, "    su", dst, "=ca[", j, "].u;\n"); }
                }
            }
        } else if op == 0x1a {
            let _, _ = c_ssa_b_pop(st, b);
        } else if op == 0x1b || op == 0x1c {
            let _, _ = c_ssa_b_pop(st, b);
            let cslot = st.len;
            let _, m2 = c_ssa_b_pop(st, b);
            let v2 = st.len;
            let v1 = v2 - 1;
            let is_v = st[v1] != 0;
            let m1 = b.st_m[v1];
            b.st_c[v1] = -1;
            b.st_m[v1] = if !is_v && m1 >= 0 && m2 >= 0 { if m1 > m2 { m1 } else { m2 } } else { -1 };
            format(code, "    if (!su", cslot, ") ");
            c_ssa_slot(code, is_v, v1);
            code.push('=');
            c_ssa_slot(code, is_v, v2);
            code.append(";\n");
        } else if op == 0x20 {
            let is_v = local_is_v[ins.a];
            let dst = st.len;
            let known = b.written[ins.a] == b.generation;
            let lc = if known { b.loc_c[ins.a] } else { -1 };
            let lm = if known { b.loc_m[ins.a] } else { -1 };
            c_ssa_b_push(st, b, if is_v { 1 } else { 0 }, lc, lm);
            c_ssa_note_slot(is_v, dst, max_u, max_v);
            code.append("    ");
            c_ssa_slot(code, is_v, dst);
            code.push('=');
            c_ssa_local(code, is_v, ins.a);
            code.append(";\n");
        } else if op == 0x21 || op == 0x22 {
            let is_v = local_is_v[ins.a];
            let src = st.len - 1;
            let vc = b.st_c[src];
            let vm = b.st_m[src];
            if op == 0x21 { let _, _ = c_ssa_b_pop(st, b); }
            if b.local_is_i32[ins.a] {
                b.written[ins.a] = b.generation;
                b.loc_c[ins.a] = vc;
                b.loc_m[ins.a] = vm;
            }
            code.append("    ");
            c_ssa_local(code, is_v, ins.a);
            code.push('=');
            c_ssa_slot(code, is_v, src);
            code.append(";\n");
        } else if op == 0x23 {
            let is_v = m.globals[ins.a].ty.value.kind == wtype::ValKind.V128;
            let dst = st.len;
            c_ssa_b_push(st, b, if is_v { 1 } else { 0 });
            c_ssa_note_slot(is_v, dst, max_u, max_v);
            if is_v { format(code, "    sv", dst, "=ctx->globals[", ins.a, "].v;\n"); }
            else if (ins.a as i64) < cmod.global_const_ok.len && cmod.global_const_ok[ins.a] {
                format(code, "    su", dst, "=", cmod.global_const_val[ins.a], "ULL;\n");
            } else if (ins.a as i64) < ro_globals.len && ro_globals[ins.a] {
                format(code, "    su", dst, "=rg", ins.a, ";\n");
            } else { format(code, "    su", dst, "=ctx->globals[", ins.a, "].u;\n"); }
        } else if op == 0x24 {
            let is_v = m.globals[ins.a].ty.value.kind == wtype::ValKind.V128;
            let _, _ = c_ssa_b_pop(st, b);
            let src = st.len;
            if is_v { format(code, "    ctx->globals[", ins.a, "].v=sv", src, ";\n"); }
            else { format(code, "    ctx->globals[", ins.a, "].u=su", src, ";\n"); }
        } else if op == 0x26 {
            let _, _ = c_ssa_b_pop(st,b);
            let _, _ = c_ssa_b_pop(st,b);
            format(code,"    a=su",st.len,"; if (WT_UNLIKELY(a>=",m.tables[ins.a].ty.limits.min,"ULL)) return 3;\n",
                "    WT_SPEC_BARRIER(); WT_TABLE",ins.a,"(a)=su",st.len+1,";\n");
        } else if op == 0x25 || op == 0xfc10 {
            let count = m.tables[ins.a].ty.limits.min;
            if op == 0xfc10 {
                let dst = st.len;
                c_ssa_b_push(st, b, 0);
                c_ssa_note_slot(false, dst, max_u, max_v);
                format(code, "    su", dst, "=", count, "ULL;\n");
            } else {
                let dst = st.len - 1;
                b.st_c[dst] = -1;
                b.st_m[dst] = -1;
                format(code, "    a=su", dst, "; if (WT_UNLIKELY(a>=", count, "ULL)) return 3;\n",
                    "    WT_SPEC_BARRIER(); su", dst, "=WT_TABLE",ins.a,"(a);\n");
            }
        } else if (op >= 0x28 && op <= 0x3e) || op == 0xfd00 || op == 0xfd0b || (op >= 0xfd54 && op <= 0xfd5b) {
            c_ssa_memory(code, m, ins, st, b, max_u, max_v);
        } else if (op >= 0xfd01 && op <= 0xfd0a) || op == 0xfd5c || op == 0xfd5d {
            c_ssa_extended_load(code, m, ins, st, b, max_u, max_v);
        } else if op == 0x3f {
            let dst = st.len;
            c_ssa_b_push(st, b, 0);
            c_ssa_note_slot(false, dst, max_u, max_v);
            format(code, "    su", dst, "=n", ins.a, ">>16;\n");
        } else if op == 0x40 {
            let dst = st.len - 1;
            b.st_c[dst] = -1;
            b.st_m[dst] = -1;
            format(code, "    su", dst, "=", if wide { "" } else { "(uint32_t)" }, "grow(ctx,su", dst, ");");
            if cmod.mem0_can_grow { code.append(" n0=ctx->mem[0].len; WT_ASSUME_MEM0_MIN(n0);"); }
            code.push('\n');
        } else if op == 0x41 || op == 0x43 {
            let dst = st.len;
            let cv: i64 = if op == 0x41 { ins.a as i64 } else { -1 };
            c_ssa_b_push(st, b, 0, cv, cv);
            c_ssa_note_slot(false, dst, max_u, max_v);
            format(code, "    su", dst, "=", ins.a, "u;\n");
        } else if op == 0x42 || op == 0x44 {
            let dst = st.len;
            c_ssa_b_push(st, b, 0);
            c_ssa_note_slot(false, dst, max_u, max_v);
            format(code, "    su", dst, "=", ins.u64_val, "ULL;\n");
        } else if op == 0xd0 {
            let dst = st.len;
            c_ssa_b_push(st, b, 0);
            c_ssa_note_slot(false, dst, max_u, max_v);
            format(code, "    su", dst, "=0;\n");
        } else if op == 0xd1 {
            let dst = st.len - 1;
            b.st_c[dst] = -1;
            b.st_m[dst] = 1;
            format(code, "    su", dst, "=!su", dst, ";\n");
        } else if op == 0xd2 {
            let dst = st.len;
            c_ssa_b_push(st, b, 0);
            c_ssa_note_slot(false, dst, max_u, max_v);
            format(code, "    su", dst, "=", ins.a + 1, "ULL;\n");
        } else if op == 0xfc09 {
            format(code, "    ctx->sizes[", ins.a, "]=0;\n");
        } else if op == 0xfc08 || op == 0xfc0a || op == 0xfc0b {
            let dst_m = if op == 0xfc08 { ins.b } else { ins.a };
            let c_len, _ = c_ssa_b_pop(st, b);
            let s_len = st.len;
            let _, _ = c_ssa_b_pop(st, b);
            let s_src = st.len;
            let _, _ = c_ssa_b_pop(st, b);
            let s_dst = st.len;
            if op == 0xfc0a && !wide && c_len >= 0 && c_len <= 4096 {
                format(code, "    a=(uint32_t)su", s_dst, "; b=(uint32_t)su", s_src,
                    "; if (WT_UNLIKELY(a+", c_len, "ULL>n", dst_m, " || b+", c_len, "ULL>n", ins.b,
                    ")) return 2; WT_SPEC_BARRIER(); memmove(m", dst_m, "+a,m", ins.b, "+b,", c_len, "ULL);\n");
            } else {
                format(code, "    n=su", s_len, "; b=su", s_src, "; p=range((Memory){m", dst_m, ",n", dst_m, ",1},su", s_dst, ",0,n); if (WT_UNLIKELY(!p)) return 2;\n");
                if op == 0xfc08 {
                    format(code, "    if (WT_UNLIKELY(b>ctx->sizes[", ins.a, "] || n>ctx->sizes[", ins.a, "]-b)) return 2;\n",
                        "    WT_SPEC_BARRIER(); memcpy(p,segments[", ins.a, "].bytes+b,n);\n");
                } else if op == 0xfc0a {
                    format(code, "    q=range((Memory){m", ins.b, ",n", ins.b, ",1},b,0,n); if (WT_UNLIKELY(!q)) return 2; memmove(p,q,n);\n");
                } else {
                    code.append("    memset(p,(int)b,n);\n");
                }
            }
        } else if (op >= 0xfd00 && op <= 0xfdff) || (op >= 0xfa00 && op <= 0xfa13) {
            if !c_ssa_simd(code, ins, st, b, max_u, max_v) { return c_instruction_error(op); }
        } else if !c_ssa_numeric(code, op, st, b, max_u) {
            return c_instruction_error(op);
        }
    return wtype::err_ok();
}

fn c_ssa_emit_fast_loop(
    m: const wdec::Module&,
    bi: i64,
    base_ip: i64,
    hr: const CHrPlan&,
    wide: bool,
    direct_sig: bool,
    cmod: const CModInfo&,
    ro_globals: const bool[:],
    local_is_v: const bool[:],
    ret_is_v: const bool[:],
    used_mems: const bool[:],
    ltypes: u8[>..]&,
    labels: CSsaLabel[>..]&,
    st: u8[>..]&,
    b: CSsaBounds&,
    max_u: i64&,
    max_v: i64&,
    code: u8[>..]&,
) -> wtype::Error {
    c_ssa_b_clear_locals(b);
    code.append("#ifndef WT_SPECTRE_MITIGATIONS\n");
    if hr.is_counted {
        format(code, "    if (WT_LIKELY((uint32_t)lu", hr.counter, "<(uint32_t)lu", hr.cutoff, ")) {\n",
            "    uint64_t _hr_mc=(uint64_t)(uint32_t)lu", hr.cursor,
            "+((uint64_t)(uint32_t)lu", hr.cutoff, "-(uint64_t)(uint32_t)lu", hr.counter, "-1ULL)*", hr.stride, "ULL;\n",
            "    if (WT_LIKELY(_hr_mc<=0xffffffffULL");
        for vw in hr.views {
            code.append(" && ");
            c_hr_end_expr(code, vw, vw.cutoff, true);
            format(code, "<=(uint32_t)lu", vw.key);
        }
        for sp in hr.spans {
            code.append(" && ");
            c_hr_end_expr(code, sp, sp.cutoff, true);
            format(code, "<=n", sp.key);
        }
        code.append(")) {\n");
    } else if hr.is_direct_limit {
        code.append("    if (WT_LIKELY(");
        var first = true;
        for vw in hr.views {
            if !first { code.append(" && "); }
            first = false;
            c_hr_end_expr(code, vw, vw.cutoff, false);
            format(code, "<=(uint32_t)lu", vw.key);
        }
        for sp in hr.spans {
            if !first { code.append(" && "); }
            first = false;
            c_hr_end_expr(code, sp, sp.cutoff, false);
            format(code, "<=n", sp.key);
        }
        code.append(")) {\n");
    } else {
        format(code, "    if (WT_LIKELY(((uint32_t)lu", hr.cursor, "|(uint32_t)lu", hr.cutoff, ")<=0x7fffffffu && (uint32_t)lu", hr.cutoff, ">=", hr.headroom, "u");
        for vw in hr.views {
            code.append(" && ");
            c_hr_end_expr(code, vw, vw.cutoff, false);
            format(code, "<=(uint32_t)lu", vw.key);
        }
        for sp in hr.spans {
            code.append(" && ");
            c_hr_end_expr(code, sp, sp.cutoff, false);
            format(code, "<=n", sp.key);
        }
        code.append(")) {\n");
    }
    let saved_st_len = st.len;
    let saved_lbl_len = labels.len;
    var fdead = false;
    var fdead_depth: i64 = 0;
    var ip = base_ip;
    let end_ip = base_ip + hr.end + 1;
    while ip < end_ip {
        if !fdead {
            let rel = ip - base_ip;
            let gidx = chr_find_guard(hr, rel);
            if gidx >= 0 {
                if hr.guards[gidx].pops_cond { let _, _ = c_ssa_b_pop(st, b); }
                ip = base_ip + hr.guards[gidx].end + 1;
                continue;
            }
            if !hr.is_counted && !hr.is_direct_limit && rel == hr.head {
                let cslot = st.len - 1;
                format(code, "    su", cslot, "=((uint32_t)lu", hr.cursor, ">(uint32_t)lu", hr.cutoff, "-", hr.headroom, "u);\n");
                b.st_c[cslot] = -1;
                b.st_m[cslot] = 1;
            }
            let ridx = chr_find_read(hr, rel);
            if ridx >= 0 {
                let rd = hr.reads[ridx];
                let _, _ = c_ssa_b_pop(st, b);
                let dst = st.len;
                format(code, "    p=m", rd.memory, "+((uint64_t)(uint32_t)su", dst);
                if rd.mem_off != 0 { format(code, "+", rd.mem_off, "ULL"); }
                code.append(");\n");
                let op = rd.opcode;
                if op == 0xfd00 {
                    c_ssa_b_push(st, b, 1);
                    c_ssa_note_slot(true, dst, max_u, max_v);
                    format(code, "    memcpy(&sv", dst, ",p,16);\n");
                } else {
                    let rmax: i64 = if op == 0x2d { 255 } else if op == 0x2f { 65535 } else { -1 };
                    c_ssa_b_push(st, b, 0, -1, rmax);
                    c_ssa_note_slot(false, dst, max_u, max_v);
                    if op == 0x28 || op == 0x2a || op == 0x35 {
                        format(code, "    { uint32_t _t; memcpy(&_t,p,4); su", dst, "=_t; }\n");
                    } else if op == 0x29 || op == 0x2b {
                        format(code, "    memcpy(&su", dst, ",p,8);\n");
                    } else if op == 0x2d || op == 0x31 {
                        format(code, "    su", dst, "=*p;\n");
                    } else if op == 0x2c {
                        format(code, "    su", dst, "=(uint32_t)(int8_t)*p;\n");
                    } else if op == 0x30 {
                        format(code, "    su", dst, "=(uint64_t)(int8_t)*p;\n");
                    } else if op == 0x2f || op == 0x33 {
                        format(code, "    { uint16_t _t; memcpy(&_t,p,2); su", dst, "=_t; }\n");
                    } else if op == 0x2e {
                        format(code, "    { int16_t _t; memcpy(&_t,p,2); su", dst, "=(uint32_t)_t; }\n");
                    } else if op == 0x32 {
                        format(code, "    { int16_t _t; memcpy(&_t,p,2); su", dst, "=(uint64_t)_t; }\n");
                    } else {
                        format(code, "    { int32_t _t; memcpy(&_t,p,4); su", dst, "=(uint64_t)_t; }\n");
                    }
                }
                ip += 1;
                continue;
            }
        }
        let e = c_ssa_emit_insn(
            m, bi, ip, wide, true, direct_sig, cmod, ro_globals, local_is_v, ret_is_v, used_mems,
            ltypes, labels, st, b, max_u, max_v, fdead, fdead_depth, code
        );
        if !wtype::err_is_ok(e) { return e; }
        ip += 1;
    }
    labels.resize(saved_lbl_len);
    c_ssa_b_resize(st, b, saved_st_len);
    c_ssa_b_clear_locals(b);
    if hr.is_counted {
        code.append("    }\n    }\n#endif\n");
    } else {
        code.append("    }\n#endif\n");
    }
    return wtype::err_ok();
}

fn c_function_ssa(m: const wdec::Module&, bi: i64, roles: const u8[:], spectre: bool, guard_variant: bool, cmod: const CModInfo&, out: u8[>..]&) -> wtype::Error {
    let ft = m.subtypes[m.functions[bi]];
    let id = bi + (m.imported_funcs as i64);
    let body = m.bodies[bi];
    let last = body.insns_start + body.insns_len;
    let wide = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
    let total_locals = ft.len1 + body.locals_len;
    let direct_sig = id < cmod.direct_fn.len && cmod.direct_fn[id];

    var local_is_v: bool[>..] = [];
    local_is_v.resize(total_locals, false);
    var bounds = CSsaBounds {
        mem0_min: if m.memories.len > 0 && !wide { m.memories[0].limits.min * 65536 } else { 0 },
        spectre: spectre,
        guard_variant: guard_variant,
        ..
    };
    bounds.local_is_i32.resize(total_locals, false);
    bounds.written.resize(total_locals, 0);
    bounds.loc_c.resize(total_locals, -1);
    bounds.loc_m.resize(total_locals, -1);
    for i in ft.len1 {
        let k = m.val_types[ft.start1 + i].kind;
        local_is_v[i] = k == wtype::ValKind.V128;
        bounds.local_is_i32[i] = k == wtype::ValKind.I32;
    }
    for i in body.locals_len {
        let k = m.local_types[body.locals_start + i].kind;
        local_is_v[ft.len1 + i] = k == wtype::ValKind.V128;
        bounds.local_is_i32[ft.len1 + i] = k == wtype::ValKind.I32;
    }
    var ret_is_v: bool[>..] = [];
    ret_is_v.resize(ft.len2, false);
    for i in ft.len2 {
        ret_is_v[i] = m.val_types[ft.start2 + i].kind == wtype::ValKind.V128;
    }

    var used_mems: bool[>..] = [];
    used_mems.resize(if m.memories.len > 0 { m.memories.len } else { 1 }, false);
    var ro_globals: bool[>..] = [];
    ro_globals.resize(m.globals.len, false);
    var has_calls = false;
    var max_call_arity: i64 = 0;
    for ip in body.insns_start..last {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x10 || op == 0x11 {
            has_calls = true;
            let use_direct = op == 0x10 && (ins.a as i64) < cmod.direct_fn.len && cmod.direct_fn[ins.a];
            if !use_direct {
                var ty = ins.a;
                if op == 0x10 {
                    let idx, _ = wdec::mod_func_type_idx(m, ins.a);
                    ty = idx;
                }
                let cft = m.subtypes[ty];
                if cft.len1 > max_call_arity { max_call_arity = cft.len1; }
                if cft.len2 > max_call_arity { max_call_arity = cft.len2; }
            }
        } else if op == 0x23 {
            let gi = ins.a as i64;
            if gi < cmod.global_written.len && !cmod.global_written[gi] && !cmod.global_const_ok[gi] &&
                m.globals[gi].ty.value.kind != wtype::ValKind.V128 {
                ro_globals[gi] = true;
            }
        } else if (op >= 0x28 && op <= 0x3e) || (op >= 0xfd00 && op <= 0xfd0b) || (op >= 0xfd54 && op <= 0xfd5d) || op == 0xfc08 {
            if (ins.b as i64) < used_mems.len { used_mems[ins.b] = true; }
        } else if op == 0x3f || op == 0x40 || op == 0xfc0b {
            if (ins.a as i64) < used_mems.len { used_mems[ins.a] = true; }
        } else if op == 0xfc0a {
            if (ins.a as i64) < used_mems.len { used_mems[ins.a] = true; }
            if (ins.b as i64) < used_mems.len { used_mems[ins.b] = true; }
        }
    }

    var ltypes: u8[>..] = [];
    var labels: CSsaLabel[>..] = [];
    for i in ft.len2 { ltypes.push(if ret_is_v[i] { 1 } else { 0 }); }
    labels.push(CSsaLabel {
        id: 0, base: 0, looped: false, otherwise: false, fast: false,
        arg_start: 0, arg_len: 0, res_start: 0, res_len: ft.len2,
    });

    var st: u8[>..] = [];
    var max_u: i64 = 0;
    var max_v: i64 = 0;
    var dead = false;
    var dead_depth: i64 = 0;
    var code: u8[>..] = [];

    for ip in body.insns_start..last {
        if !dead && !spectre && m.insns[ip].opcode == 3 {
            var hr = CHrPlan {};
            if chr_plan_loop(m, bi, ip, roles, hr, true) {
                let fe = c_ssa_emit_fast_loop(
                    m, bi, ip, hr, wide, direct_sig, cmod, ro_globals, local_is_v, ret_is_v, used_mems,
                    ltypes, labels, st, bounds, max_u, max_v, code
                );
                if !wtype::err_is_ok(fe) { return fe; }
            }
        }
        let emit_err = c_ssa_emit_insn(
            m, bi, ip, wide, false, direct_sig, cmod, ro_globals, local_is_v, ret_is_v, used_mems,
            ltypes, labels, st, bounds, max_u, max_v, dead, dead_depth, code
        );
        if !wtype::err_is_ok(emit_err) { return emit_err; }
    }

    let bytes = (total_locals + (body.stack_peak as i64) + 1) * 16 + ((body.maximum_nesting as i64) + 2) * 8;
    let need_room = has_calls || bytes > 512;
    if direct_sig {
        c_direct_decl(out, m, bi, id);
        out.append(" {\n    (void)ctx;\n");
        if ft.len2 == 1 { out.append("    (void)_ret;\n"); }
    } else {
        format(out, "static uint8_t body", id, "(Ctx *restrict ctx,V *restrict args) {\n");
        out.append("    (void)ctx; (void)args;\n");
    }
    if need_room {
        format(out, "    if (WT_UNLIKELY(!room(ctx,", bytes + 512, "))) return 8;\n");
    }
    out.append("    uint64_t a=0,b=0,n=0; uint8_t tr=0,*p=NULL,*q=NULL; V v={0}; (void)a;(void)b;(void)n;(void)tr;(void)p;(void)q;(void)v;\n");
    if max_call_arity > 0 {
        format(out, "    V ca[", max_call_arity, "];\n");
    }
    for mi in used_mems.len {
        if !used_mems[mi] { continue; }
        if mi == 0 {
            if cmod.mem0_fixed {
                out.append("    uint8_t *const restrict m0=ctx->mem[0].base; const size_t n0=WT_MEM0_MIN_BYTES; (void)m0;(void)n0;\n");
            } else if !cmod.mem0_can_grow {
                out.append("    uint8_t *const restrict m0=ctx->mem[0].base; const size_t n0=ctx->mem[0].len; WT_ASSUME_MEM0_MIN(n0); (void)m0;(void)n0;\n");
            } else {
                out.append("    uint8_t *const restrict m0=ctx->mem[0].base; size_t n0=ctx->mem[0].len; WT_ASSUME_MEM0_MIN(n0); (void)m0;(void)n0;\n");
            }
        } else {
            format(out, "    uint8_t *const m", mi, "=ctx->mem[", mi, "].base; const size_t n", mi, "=ctx->mem[", mi, "].len; (void)m", mi, ";(void)n", mi, ";\n");
        }
    }
    for gi in ro_globals.len {
        if ro_globals[gi] {
            format(out, "    const uint64_t rg", gi, "=ctx->globals[", gi, "].u;\n");
        }
    }
    let loc_start = if direct_sig { ft.len1 } else { 0 };
    for i in loc_start..total_locals {
        if local_is_v[i] {
            format(out, "    wt_v128 lv", i, "=");
            if i < ft.len1 { format(out, "args[", i, "].v;\n"); }
            else { out.append("WT_V128_ZERO;\n"); }
        } else {
            format(out, "    uint64_t lu", i, "=");
            if i < ft.len1 { format(out, "args[", i, "].u;\n"); }
            else { out.append("0;\n"); }
        }
    }
    if max_u > 0 {
        out.append("    uint64_t ");
        for i in max_u {
            if i > 0 { out.push(','); }
            format(out, "su", i, "=0");
        }
        out.append(";\n");
    }
    if max_v > 0 {
        out.append("    wt_v128 ");
        for i in max_v {
            if i > 0 { out.push(','); }
            format(out, "sv", i, "=WT_V128_ZERO");
        }
        out.append(";\n");
    }
    out.append(code);
    out.append("    return 0;\n}\n");
    format(out, if has_calls { "NOINLINE " } else { "" }, "uint8_t f", id, "(Ctx *ctx,V *args) {\n");
    if direct_sig {
        out.append("    (void)args;\n    return body");
        format(out, id, "(ctx");
        for j in ft.len1 { format(out, ",args[", j, "].u"); }
        if ft.len2 == 1 { out.append(",&args[0].u"); }
        out.append(");\n}\n");
    } else {
        format(out, "    return body", id, "(ctx,args);\n}\n");
    }
    return wtype::err_ok();
}

// Calls and table operations need the module layout. Keep them in
// the parent function when outlining large straight-line spans.
fn c_chunk_op(op: u16) -> bool {
    return op >= 0x1a && op != 0x25 && op != 0x26 && op != 0xfc10;
}

fn c_function(m: const wdec::Module&, bi: i64, roles: const u8[:], spectre: bool, isolated: bool, guard_variant: bool, cmod: const CModInfo&, out: u8[>..]&, chunks: u8[>..]&, header: u8[>..]&) -> wtype::Error {
    let body=m.bodies[bi];
    // Automatic Linux builds isolate large definitions in their own
    // translation units. Keep operands in typed slots there instead of
    // materializing the value stack. Bound both code and frame growth.
    // Direct source exports retain their outlined helpers and headers.
    let slots = body.locals_len + m.subtypes[m.functions[bi]].len1 + (body.stack_peak as i64);
    if body.insns_len < 3000 || (isolated && body.insns_len < 65536 && slots <= 8192) {
        return c_function_ssa(m, bi, roles, spectre, guard_variant, cmod, out);
    }
    let ft=m.subtypes[m.functions[bi]];
    let id=bi+(m.imported_funcs as i64);
    let last=body.insns_start+body.insns_len;
    let wide=m.memories.len>0 && m.memories[0].index_type==wtype::IndexType.I64;
    let locals=body.locals_len+ft.len1+1;
    let capacity=(body.stack_peak as i64)+1;
    let depth=(body.maximum_nesting as i64)+2;
    let bytes=(locals+capacity)*16+depth*8;
    var labels: CLabel[>..]=[];
    labels.push(CLabel {id: 0,count: ft.len2,looped: false,otherwise: false});
    var sub: i64=0;
    var code: u8[>..]=[];
    var ip=body.insns_start;
    while ip<last {
        let ins=m.insns[ip];
        let op=ins.opcode;
        let level=labels.len-1;
        // Only split straight-line spans. Branches and their target labels
        // stay together. The helper shares the live locals and operand stack.
        if c_chunk_op(op) {
            var end=ip;
            while end<last && end-ip<384 && c_chunk_op(m.insns[end].opcode) { end+=1; }
            if end-ip>=128 {
                if sub==0 {
                    format(header,"#include \"types.h\"\ntypedef struct { V l[",locals,"],s[",capacity,"]; size_t sp; } Frame",id,";\n");
                    format(chunks,"#include \"f",id,"_st.h\"\n");
                }
                format(header,"PRIVATE uint8_t f",id,"_part",sub,"(Ctx *,Frame",id," *);\n");
                format(chunks,"NOINLINE uint8_t f",id,"_part",sub,"(Ctx *ctx, Frame",id," *f) {\n",
                    "    V *s=f->s,*l=f->l; size_t sp=f->sp;\n",C_TEMPS);
                while ip<end {
                    if !c_basic(chunks,m.insns[ip],wide) { return c_instruction_error(m.insns[ip].opcode); }
                    ip+=1;
                }
                chunks.append("    f->sp=sp; return 0;\n}\n");
                format(code,"    frame.sp=sp; tr=f",id,"_part",sub,"(ctx,&frame); if (tr) return tr; sp=frame.sp;\n");
                sub+=1;
                continue;
            }
        }
        if op==2 || op==3 || op==4 {
            let bt=ins.u64_val as! i64;
            var args: i64=0;
            var results: i64=0;
            if ins.imm_kind==wdec::IMM_BLOCK_TYPE || bt<0 {
                if bt != -64 { results=1; }
            } else {
                args=m.subtypes[bt].len1;
                results=m.subtypes[bt].len2;
            }
            if op==4 { code.append("    a=s[--sp].u;\n"); }
            format(code,"    base[",level+1,"]=sp-",args,";\n");
            let label_id=1+ip-body.insns_start;
            if op==3 { format(code,"L",label_id,": ;\n"); }
            if op==4 { format(code,"    if (!a) goto E",label_id,";\n"); }
            labels.push(CLabel {id: label_id,count: if op==3 { args } else { results },looped: op==3,otherwise: op==4});
        } else if op==5 {
            format(code,"    goto L",labels[level].id,";\nE",labels[level].id,": ;\n");
            labels[level].otherwise=false;
        } else if op==0x0b {
            let label=labels[level];
            if label.otherwise { format(code,"E",label.id,": ;\n"); }
            if level!=0 && !label.looped { format(code,"L",label.id,": ;\n"); }
            labels.resize(level);
        } else if op==0x0c || op==0x0d {
            let target=level-(ins.a as i64);
            code.append(if op==0x0c { "    { " } else { "    if (s[--sp].u) { " });
            c_jump(code,labels[target],target);
            code.append(" }\n");
        } else if op==0x0e {
            let count=wdec::pool_len(ins);
            code.append("    switch (s[--sp].u) {\n");
            for i in count+1 {
                if i<count { format(code,"    case ",i,": "); }
                else { code.append("    default: "); }
                let distance=if i<count { m.u32_pool[wdec::pool_start(ins)+i] } else { ins.b };
                let target=level-(distance as i64);
                c_jump(code,labels[target],target);
                code.push('\n');
            }
            code.append("    }\n");
        } else if op==0x0f { code.append("    goto done;\n"); }
        else if op==0x10 || op==0x11 { c_call(code,m,ins); }
        else if op==0x25 || op==0x26 {
            if op==0x26 { code.append("    b=s[--sp].u;\n"); }
            format(code,"    a=s[sp-1].u; if (a>=",m.tables[ins.a].ty.limits.min,"ULL) return 3;\n    WT_SPEC_BARRIER(); ");
            if op==0x26 { format(code,"WT_TABLE",ins.a,"(a)=b; --sp;\n"); }
            else { format(code,"s[sp-1].u=WT_TABLE",ins.a,"(a);\n"); }
        }
        else if op==0xfc10 { format(code,"    s[sp++].u=",m.tables[ins.a].ty.limits.min,"ULL;\n"); }
        else if !c_basic(code,ins,wide) { return c_instruction_error(op); }
        ip+=1;
    }
    if sub!=0 { format(out,"#include \"f",id,"_st.h\"\n"); }
    format(out,"static NOINLINE uint8_t body",id,"(Ctx *ctx,V *args) {\n");
    if sub!=0 { format(out,"    Frame",id," frame; V *l=frame.l,*s=frame.s;\n"); }
    else { format(out,"    V l[",locals,"],s[",capacity,"];\n"); }
    format(out,"    size_t base[",depth,"],sp=0;\n",C_TEMPS);
    if ft.len1>0 { format(out,"    memcpy(l,args,",ft.len1,"*sizeof(V));\n"); }
    if body.locals_len>0 { format(out,"    memset(l+",ft.len1,",0,",body.locals_len,"*sizeof(V));\n"); }
    out.append(code);
    out.append("done:\n");
    if ft.len2>0 { format(out,"    memmove(args,s+sp-",ft.len2,",",ft.len2,"*sizeof(V));\n"); }
    format(out,"    return 0;\n}\nNOINLINE uint8_t f",id,"(Ctx *ctx,V *args) {\n",
        "    if (!room(ctx,",bytes,")) return 8;\n    return body",id,"(ctx,args);\n}\n");
    return wtype::err_ok();
}
