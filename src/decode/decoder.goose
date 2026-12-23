namespace wdec;

import std;
import binary;
import types.error;
import types.features;
import types.types;
import decode.reader;
import decode.module;

fn decode_heap_type(r: Reader&) -> wtype::HeapType, wtype::Error {
    let p, e0 = r_peek(r);
    if !wtype::err_is_ok(e0) { return wtype::HeapType {}, e0; }
    if p == 0x62 {
        let ef = r_feature(r, r.features.custom_descriptors, "exact heap types");
        if !wtype::err_is_ok(ef) { return wtype::HeapType {}, ef; }
        let _, _ = r_byte(r);
        let idx, e1 = r_u32(r);
        if !wtype::err_is_ok(e1) { return wtype::HeapType {}, e1; }
        return wtype::heap_exact(idx), wtype::err_ok();
    }
    let n, e1 = r_signed(r, 33);
    if !wtype::err_is_ok(e1) { return wtype::HeapType {}, e1; }
    if n >= 0 {
        return wtype::heap_defined(n as u32), wtype::err_ok();
    }
    if n == -16 { return wtype::heap_abstract(wtype::HeapKind.Func), wtype::err_ok(); }
    if n == -17 { return wtype::heap_abstract(wtype::HeapKind.Extern), wtype::err_ok(); }
    if n == -18 { return wtype::heap_abstract(wtype::HeapKind.Any), wtype::err_ok(); }
    if n == -19 { return wtype::heap_abstract(wtype::HeapKind.Eq), wtype::err_ok(); }
    if n == -20 { return wtype::heap_abstract(wtype::HeapKind.I31), wtype::err_ok(); }
    if n == -21 { return wtype::heap_abstract(wtype::HeapKind.Struct), wtype::err_ok(); }
    if n == -22 { return wtype::heap_abstract(wtype::HeapKind.Array), wtype::err_ok(); }
    if n == -15 { return wtype::heap_abstract(wtype::HeapKind.None), wtype::err_ok(); }
    if n == -13 { return wtype::heap_abstract(wtype::HeapKind.NoFunc), wtype::err_ok(); }
    if n == -14 { return wtype::heap_abstract(wtype::HeapKind.NoExtern), wtype::err_ok(); }
    if n == -23 { return wtype::heap_abstract(wtype::HeapKind.Exn), wtype::err_ok(); }
    if n == -12 { return wtype::heap_abstract(wtype::HeapKind.NoExn), wtype::err_ok(); }
    if n == -24 { return wtype::heap_abstract(wtype::HeapKind.Cont), wtype::err_ok(); }
    if n == -11 { return wtype::heap_abstract(wtype::HeapKind.NoCont), wtype::err_ok(); }
    return wtype::HeapType {}, r_err(r, "invalid heap type");
}

fn decode_val_type(r: Reader&) -> wtype::ValType, wtype::Error {
    let p, e0 = r_peek(r);
    if !wtype::err_is_ok(e0) { return wtype::ValType {}, e0; }
    if (p >= 0x68 && p <= 0x6E) || (p >= 0x71 && p <= 0x75) {
        let h, eh = decode_heap_type(r);
        if !wtype::err_is_ok(eh) { return wtype::ValType {}, eh; }
        return wtype::vt_ref(wtype::RefType { nullable: true, heap: h }), wtype::err_ok();
    }
    let b, _ = r_byte(r);
    if b == 0x7F { return wtype::vt_i32(), wtype::err_ok(); }
    if b == 0x7E { return wtype::vt_i64(), wtype::err_ok(); }
    if b == 0x7D { return wtype::vt_f32(), wtype::err_ok(); }
    if b == 0x7C { return wtype::vt_f64(), wtype::err_ok(); }
    if b == 0x7B { return wtype::vt_v128(), wtype::err_ok(); }
    if b == 0x70 { return wtype::vt_funcref(), wtype::err_ok(); }
    if b == 0x6F { return wtype::vt_externref(), wtype::err_ok(); }
    if b == 0x63 {
        let h, eh = decode_heap_type(r);
        if !wtype::err_is_ok(eh) { return wtype::ValType {}, eh; }
        return wtype::vt_ref(wtype::RefType { nullable: true, heap: h }), wtype::err_ok();
    }
    if b == 0x64 {
        let h, eh = decode_heap_type(r);
        if !wtype::err_is_ok(eh) { return wtype::ValType {}, eh; }
        return wtype::vt_ref(wtype::RefType { nullable: false, heap: h }), wtype::err_ok();
    }
    return wtype::ValType {}, r_err(r, "invalid value type");
}

fn decode_field_type(r: Reader&) -> wtype::FieldType, wtype::Error {
    let p, e0 = r_peek(r);
    if !wtype::err_is_ok(e0) { return wtype::FieldType {}, e0; }
    var storage = wtype::StorageType {};
    if p == 0x78 {
        let _, _ = r_byte(r);
        storage = wtype::StorageType { kind: wtype::StorageKind.I8, .. };
    } else if p == 0x77 {
        let _, _ = r_byte(r);
        storage = wtype::StorageType { kind: wtype::StorageKind.I16, .. };
    } else {
        let vt, ev = decode_val_type(r);
        if !wtype::err_is_ok(ev) { return wtype::FieldType {}, ev; }
        storage = wtype::StorageType { kind: wtype::StorageKind.Val, val_type: vt };
    }
    let mut_flag, em = r_bool(r);
    if !wtype::err_is_ok(em) { return wtype::FieldType {}, em; }
    return wtype::FieldType { storage: storage, mutable: mut_flag }, wtype::err_ok();
}

fn decode_limits(r: Reader&, is_memory: bool) -> wtype::Limits, wtype::IndexType, bool, u8, wtype::Error {
    let f_byte, e0 = r_byte(r);
    if !wtype::err_is_ok(e0) {
        return wtype::Limits {}, wtype::IndexType.I32, false, 16, e0;
    }
    let f: u32 = f_byte;
    let mask: u32 = if is_memory { 15 } else { 5 };
    if (f & ~mask) != 0 {
        return wtype::Limits {}, wtype::IndexType.I32, false, 16, r_err(r, "invalid limits flags");
    }
    let wide = (f & 4) != 0;
    let min_v, e1 = r_memory_offset(r);
    if !wtype::err_is_ok(e1) {
        return wtype::Limits {}, wtype::IndexType.I32, false, 16, e1;
    }
    var has_max = false;
    var max_v: u64 = 0;
    if (f & 1) != 0 {
        let mv, e2 = r_memory_offset(r);
        if !wtype::err_is_ok(e2) {
            return wtype::Limits {}, wtype::IndexType.I32, false, 16, e2;
        }
        has_max = true;
        max_v = mv;
    }
    var page: u8 = 16;
    if (f & 8) != 0 {
        let p, e3 = r_u32(r);
        if !wtype::err_is_ok(e3) {
            return wtype::Limits {}, wtype::IndexType.I32, false, 16, e3;
        }
        if p >= 64 {
            return wtype::Limits {}, wtype::IndexType.I32, false, 16, r_err(r, "custom page size overflows u64");
        }
        page = p as u8;
    }
    let ef1 = r_feature(r, !wide || r.features.memory64, "memory64");
    if !wtype::err_is_ok(ef1) {
        return wtype::Limits {}, wtype::IndexType.I32, false, 16, ef1;
    }
    let ef2 = r_feature(r, (f & 8) == 0 || r.features.custom_page_sizes, "custom page sizes");
    if !wtype::err_is_ok(ef2) {
        return wtype::Limits {}, wtype::IndexType.I32, false, 16, ef2;
    }
    let idx_ty = if wide { wtype::IndexType.I64 } else { wtype::IndexType.I32 };
    let shared = (f & 2) != 0;
    return wtype::Limits { min: min_v, has_max: has_max, max: max_v }, idx_ty, shared, page, wtype::err_ok();
}

fn decode_table_type(r: Reader&) -> wtype::TableType, wtype::Error {
    let vt, e0 = decode_val_type(r);
    if !wtype::err_is_ok(e0) { return wtype::TableType {}, e0; }
    if vt.kind != wtype::ValKind.Ref {
        return wtype::TableType {}, r_err(r, "table element must be reference type");
    }
    let lim, idx_ty, _, _, e1 = decode_limits(r, false);
    if !wtype::err_is_ok(e1) { return wtype::TableType {}, e1; }
    return wtype::TableType { limits: lim, index_type: idx_ty, element: vt.ref_type }, wtype::err_ok();
}

fn decode_memory_type(r: Reader&) -> wtype::MemoryType, wtype::Error {
    let lim, idx_ty, shared, page, e0 = decode_limits(r, true);
    if !wtype::err_is_ok(e0) { return wtype::MemoryType {}, e0; }
    return wtype::MemoryType { limits: lim, index_type: idx_ty, shared: shared, page_size_log2: page }, wtype::err_ok();
}

fn decode_global_type(r: Reader&) -> wtype::GlobalType, wtype::Error {
    let vt, e0 = decode_val_type(r);
    if !wtype::err_is_ok(e0) { return wtype::GlobalType {}, e0; }
    let mut_flag, e1 = r_bool(r);
    if !wtype::err_is_ok(e1) { return wtype::GlobalType {}, e1; }
    return wtype::GlobalType { value: vt, mutable: mut_flag }, wtype::err_ok();
}

fn decode_tag_type(r: Reader&) -> wtype::TagType, wtype::Error {
    let attr, e0 = r_byte(r);
    if !wtype::err_is_ok(e0) { return wtype::TagType {}, e0; }
    if attr != 0 { return wtype::TagType {}, r_err(r, "invalid tag attribute"); }
    let fn_ty, e1 = r_u32(r);
    if !wtype::err_is_ok(e1) { return wtype::TagType {}, e1; }
    return wtype::TagType { function: fn_ty }, wtype::err_ok();
}

fn decode_ext_kind(r: Reader&) -> wtype::ExternalKind, wtype::Error {
    let b, e = r_byte(r);
    if !wtype::err_is_ok(e) { return wtype::ExternalKind.Func, e; }
    if b == 0 { return wtype::ExternalKind.Func, wtype::err_ok(); }
    if b == 1 { return wtype::ExternalKind.Table, wtype::err_ok(); }
    if b == 2 { return wtype::ExternalKind.Memory, wtype::err_ok(); }
    if b == 3 { return wtype::ExternalKind.Global, wtype::err_ok(); }
    if b == 4 { return wtype::ExternalKind.Tag, wtype::err_ok(); }
    return wtype::ExternalKind.Func, r_err(r, "invalid external kind");
}

fn decode_import_desc(r: Reader&, imp: ImportRec&) -> wtype::Error {
    let p, e0 = r_peek(r);
    if !wtype::err_is_ok(e0) { return e0; }
    if p == 0x20 {
        let ef = r_feature(r, r.features.custom_descriptors, "exact function imports");
        if !wtype::err_is_ok(ef) { return ef; }
        let _, _ = r_byte(r);
        let idx, e1 = r_u32(r);
        if !wtype::err_is_ok(e1) { return e1; }
        imp.kind = ImportKindTag.ExactFunc;
        imp.type_idx = idx;
        return wtype::err_ok();
    }
    let ek, e1 = decode_ext_kind(r);
    if !wtype::err_is_ok(e1) { return e1; }
    match ek {
        Func => {
            let idx, e2 = r_u32(r);
            if !wtype::err_is_ok(e2) { return e2; }
            imp.kind = ImportKindTag.Func;
            imp.type_idx = idx;
        },
        Table => {
            let tt, e2 = decode_table_type(r);
            if !wtype::err_is_ok(e2) { return e2; }
            imp.kind = ImportKindTag.Table;
            imp.table_type = tt;
        },
        Memory => {
            let mt, e2 = decode_memory_type(r);
            if !wtype::err_is_ok(e2) { return e2; }
            imp.kind = ImportKindTag.Memory;
            imp.mem_type = mt;
        },
        Global => {
            let gt, e2 = decode_global_type(r);
            if !wtype::err_is_ok(e2) { return e2; }
            imp.kind = ImportKindTag.Global;
            imp.global_type = gt;
        },
        Tag => {
            let tg, e2 = decode_tag_type(r);
            if !wtype::err_is_ok(e2) { return e2; }
            imp.kind = ImportKindTag.Tag;
            imp.tag_type = tg;
        },
    }
    return wtype::err_ok();
}

fn decode_memarg(r: Reader&, ins: Instruction&) -> wtype::Error {
    let flags, e0 = r_u32(r);
    if !wtype::err_is_ok(e0) { return e0; }
    if (flags & ~127) != 0 {
        return r_err(r, "invalid memory alignment flags");
    }
    let ef = r_feature(r, (flags & 64) == 0 || r.features.multi_memory, "explicit memory index");
    if !wtype::err_is_ok(ef) { return ef; }
    var mem: u32 = 0;
    if (flags & 64) != 0 {
        let mi, e1 = r_u32(r);
        if !wtype::err_is_ok(e1) { return e1; }
        mem = mi;
    }
    let off, e2 = r_memory_offset(r);
    if !wtype::err_is_ok(e2) { return e2; }
    ins.imm_kind = IMM_MEMARG;
    ins.a = flags & 63;
    ins.b = mem;
    ins.u64_val = off;
    return wtype::err_ok();
}

fn is_reserved_simd(sub: u32) -> bool {
    if sub > 0x113 { return true; }
    match sub {
        154, 162, 165, 166, 175, 176, 178, 179, 180, 187,
        194, 197, 198, 207, 208, 210, 211, 212, 226, 238 => true,
        _ => false,
    }
}

fn account(b: DecodeBudget&, insns: i64, immediates: i64, limit: i64) -> bool {
    b.instructions += insns;
    b.immediates += immediates;
    if b.instructions > limit || b.immediates > limit { b.over_instructions = true; }
    return !b.over_instructions && !b.over_declarations && !b.over_group && !b.over_locals && !b.over_total_locals;
}

fn budget_error(b: const DecodeBudget&) -> wtype::Error {
    if b.over_group { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "recursion group limit"); }
    if b.over_locals { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "local limit"); }
    if b.over_total_locals { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "module total local limit"); }
    if b.over_instructions { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "module instruction limit"); }
    if b.over_declarations { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "module declaration limit"); }
    return wtype::err_ok();
}

// An exception from the callee must not reach a handler in the caller, so
// modules with tags keep the tail call.
fn splits_host_tail(m: const Module&, func: u32) -> bool {
    return m.split_host_tail && func < m.imported_funcs && m.tags.len == 0 && m.imported_tags == 0;
}

fn decode_one_insn(r: Reader&, m: Module&, depth: i64&, max_insns: i64) -> Instruction, wtype::Error {
    var ins = Instruction {};
    let first, e0 = r_byte(r);
    if !wtype::err_is_ok(e0) { return ins, e0; }
    ins.opcode = first;

    // Zero-immediate instructions
    if first == 0x00 || first == 0x01 || first == 0x05 || first == 0x0A || first == 0x0F
        || first == 0x1A || first == 0x1B || first == 0xD1 || first == 0xD3 || first == 0xD4
        || (first >= 0x45 && first <= 0xC4) {
        ins.imm_kind = IMM_NONE;
        return ins, wtype::err_ok();
    }
    if first == 0x0B {
        depth -= 1;
        ins.imm_kind = IMM_NONE;
        return ins, wtype::err_ok();
    }
    if first == 0x41 {
        let v, e = r_signed(r, 32);
        if !wtype::err_is_ok(e) { return ins, e; }
        ins.imm_kind = IMM_I32;
        ins.a = (v as! i32) as! u32;
        return ins, wtype::err_ok();
    }
    if first == 0x42 {
        let v, e = r_signed(r, 64);
        if !wtype::err_is_ok(e) { return ins, e; }
        ins.imm_kind = IMM_I64;
        ins.u64_val = v as! u64;
        return ins, wtype::err_ok();
    }
    if first == 0x43 {
        let v, e = r_u32le(r);
        if !wtype::err_is_ok(e) { return ins, e; }
        ins.imm_kind = IMM_F32;
        ins.a = v;
        return ins, wtype::err_ok();
    }
    if first == 0x44 {
        let v, e = r_u64le(r);
        if !wtype::err_is_ok(e) { return ins, e; }
        ins.imm_kind = IMM_F64;
        ins.u64_val = v;
        return ins, wtype::err_ok();
    }
    // Single u32 index
    if first == 0x08 || first == 0x0C || first == 0x0D || first == 0x10 || first == 0x12
        || first == 0x14 || first == 0x15 || (first >= 0x20 && first <= 0x26)
        || first == 0x3F || first == 0x40 || first == 0xD2 || first == 0xD5 || first == 0xD6
        || first == 0xE0 || first == 0xE2 {
        let idx, e = r_u32(r);
        if !wtype::err_is_ok(e) { return ins, e; }
        if first == 0xE0 || first == 0xE2 { m.saw_cont_op = true; }
        else if (first == 0x12 && idx < m.imported_funcs && !splits_host_tail(m, idx)) || first == 0x15 { m.saw_host_tail = true; }
        ins.imm_kind = IMM_INDEX;
        ins.a = idx;
        return ins, wtype::err_ok();
    }
    // Pair of u32 indices
    if first == 0x11 || first == 0x13 || first == 0xE1 || first == 0xE6 {
        let a, e1 = r_u32(r);
        if !wtype::err_is_ok(e1) { return ins, e1; }
        let b, e2 = r_u32(r);
        if !wtype::err_is_ok(e2) { return ins, e2; }
        if first == 0xE1 || first == 0xE6 { m.saw_cont_op = true; }
        else if first == 0x13 { m.saw_host_tail = true; }
        ins.imm_kind = IMM_PAIR;
        ins.a = a;
        ins.b = b;
        return ins, wtype::err_ok();
    }
    // Loads and stores
    if first >= 0x28 && first <= 0x3E {
        let e = decode_memarg(r, ins);
        return ins, e;
    }
    // Block / Loop / If
    if first >= 0x02 && first <= 0x04 {
        depth += 1;
        let p, ep = r_peek(r);
        if !wtype::err_is_ok(ep) { return ins, ep; }
        if p == 0x63 || p == 0x64 {
            let vt, ev = decode_val_type(r);
            if !wtype::err_is_ok(ev) { return ins, ev; }
            if vt.ref_type.heap.kind == wtype::HeapKind.Cont || vt.ref_type.heap.kind == wtype::HeapKind.NoCont {
                m.saw_cont_op = true;
            }
            ins.imm_kind = IMM_BLOCK_TYPE;
            set_block_ref(ins, vt.ref_type);
        } else {
            let bt, eb = r_signed(r, 33);
            if !wtype::err_is_ok(eb) { return ins, eb; }
            if bt == -24 || bt == -11 { m.saw_cont_op = true; }
            ins.imm_kind = IMM_BLOCK;
            ins.u64_val = bt as! u64;
        }
        return ins, wtype::err_ok();
    }
    // ref.null
    if first == 0xD0 {
        let h, eh = decode_heap_type(r);
        if !wtype::err_is_ok(eh) { return ins, eh; }
        if h.kind == wtype::HeapKind.Cont || h.kind == wtype::HeapKind.NoCont { m.saw_cont_op = true; }
        ins.imm_kind = IMM_HEAP;
        set_heap(ins, h);
        return ins, wtype::err_ok();
    }
    // br_table
    if first == 0x0E {
        let n, en = r_count(r);
        if !wtype::err_is_ok(en) { return ins, en; }
        let retain = account(m.budget, 0, n, max_insns);
        let start = m.u32_pool.len;
        for _ in 0..n {
            let lbl, el = r_u32(r);
            if !wtype::err_is_ok(el) { return ins, el; }
            if retain { m.u32_pool.push(lbl); }
        }
        let def, ed = r_u32(r);
        if !wtype::err_is_ok(ed) { return ins, ed; }
        ins.imm_kind = IMM_BR_TABLE;
        set_pool(ins,start,n);
        ins.b = def;
        return ins, wtype::err_ok();
    }
    // typed select
    if first == 0x1C {
        let n, en = r_count(r);
        if !wtype::err_is_ok(en) { return ins, en; }
        let retain = account(m.budget, 0, n, max_insns);
        let start = m.val_types.len;
        for _ in 0..n {
            let vt, ev = decode_val_type(r);
            if !wtype::err_is_ok(ev) { return ins, ev; }
            if retain { m.val_types.push(vt); }
        }
        ins.imm_kind = IMM_TYPES;
        set_pool(ins,start,n);
        return ins, wtype::err_ok();
    }
    // try_table
    if first == 0x1F {
        depth += 1;
        let p, ep = r_peek(r);
        if !wtype::err_is_ok(ep) { return ins, ep; }
        if p == 0x63 || p == 0x64 {
            let vt, ev = decode_val_type(r);
            if !wtype::err_is_ok(ev) { return ins, ev; }
            if vt.ref_type.heap.kind == wtype::HeapKind.Cont || vt.ref_type.heap.kind == wtype::HeapKind.NoCont {
                m.saw_cont_op = true;
            }
            ins.aux = 1;
            set_block_ref(ins, vt.ref_type);
        } else {
            let bt, eb = r_signed(r, 33);
            if !wtype::err_is_ok(eb) { return ins, eb; }
            if bt == -24 || bt == -11 { m.saw_cont_op = true; }
            ins.aux = 0;
            ins.u64_val = bt as! u64;
        }
        let n, en = r_count(r);
        if !wtype::err_is_ok(en) { return ins, en; }
        let retain = account(m.budget, 0, n, max_insns);
        let start = m.catches.len;
        for _ in 0..n {
            let kind, ek = r_byte(r);
            if !wtype::err_is_ok(ek) { return ins, ek; }
            if kind > 3 { return ins, r_err(r, "invalid catch kind"); }
            var c = CatchRec { kind: kind, .. };
            if kind < 2 {
                let tg, et = r_u32(r);
                if !wtype::err_is_ok(et) { return ins, et; }
                c.has_tag = true;
                c.tag = tg;
            }
            let lbl, el = r_u32(r);
            if !wtype::err_is_ok(el) { return ins, el; }
            c.label = lbl;
            if retain { m.catches.push(c); }
        }
        ins.imm_kind = IMM_TRY_TABLE;
        set_pool(ins,start,n);
        return ins, wtype::err_ok();
    }
    // resume / resume_throw / resume_throw_ref (0xe3..0xe5)
    if first >= 0xE3 && first <= 0xE5 {
        m.saw_cont_op = true;
        let ty, ety = r_u32(r);
        if !wtype::err_is_ok(ety) { return ins, ety; }
        var has_tag: u8 = 0;
        var tag_idx: u32 = 0;
        if first == 0xE4 {
            let tg, etg = r_u32(r);
            if !wtype::err_is_ok(etg) { return ins, etg; }
            has_tag = 1;
            tag_idx = tg;
        }
        let n, en = r_count(r);
        if !wtype::err_is_ok(en) { return ins, en; }
        let retain = account(m.budget, 0, n, max_insns);
        let start = m.resume_handlers.len;
        for _ in 0..n {
            let sw, esw = r_byte(r);
            if !wtype::err_is_ok(esw) { return ins, esw; }
            if sw > 1 { return ins, r_err(r, "invalid continuation handler"); }
            let tg, etg = r_u32(r);
            if !wtype::err_is_ok(etg) { return ins, etg; }
            var lbl: u32 = 0;
            if sw == 0 {
                let l, el = r_u32(r);
                if !wtype::err_is_ok(el) { return ins, el; }
                lbl = l;
            }
            if retain { m.resume_handlers.push(ResumeHandlerRec { tag: tg, is_switch: sw == 1, label: lbl }); }
        }
        ins.imm_kind = IMM_RESUME;
        ins.a = ty;
        ins.aux = has_tag;
        ins.b = tag_idx;
        set_pool(ins,start,n);
        return ins, wtype::err_ok();
    }
    // 0xfc miscellaneous / bulk / saturating / wide arithmetic
    if first == 0xFC {
        let sub, es = r_u32(r);
        if !wtype::err_is_ok(es) { return ins, es; }
        if sub > 22 || sub == 18 {
            return ins, r_err(r, "unknown miscellaneous opcode");
        }
        ins.opcode = 0xFC00 | (sub as u16);
        if sub == 8 || sub == 9 {
            m.saw_data_count_op = true;
        }
        if sub <= 7 || (sub >= 19 && sub <= 22) {
            ins.imm_kind = IMM_NONE;
        } else if sub == 8 || sub == 10 || sub == 12 || sub == 14 {
            let a, e1 = r_u32(r);
            if !wtype::err_is_ok(e1) { return ins, e1; }
            let b, e2 = r_u32(r);
            if !wtype::err_is_ok(e2) { return ins, e2; }
            ins.imm_kind = IMM_PAIR;
            ins.a = a;
            ins.b = b;
        } else {
            let a, e1 = r_u32(r);
            if !wtype::err_is_ok(e1) { return ins, e1; }
            ins.imm_kind = IMM_INDEX;
            ins.a = a;
        }
        return ins, wtype::err_ok();
    }
    // 0xfb GC & custom descriptors
    if first == 0xFB {
        let sub, es = r_u32(r);
        if !wtype::err_is_ok(es) { return ins, es; }
        if sub > 38 || sub == 31 {
            return ins, r_err(r, "unknown GC opcode");
        }
        m.saw_gc_op = true;
        ins.opcode = 0xFB00 | (sub as u16);
        if sub == 0 || sub == 1 || sub == 6 || sub == 7 || (sub >= 11 && sub <= 14) || sub == 16 || (sub >= 32 && sub <= 34) {
            let a, e1 = r_u32(r);
            if !wtype::err_is_ok(e1) { return ins, e1; }
            ins.imm_kind = IMM_INDEX;
            ins.a = a;
        } else if (sub >= 2 && sub <= 5) || (sub >= 8 && sub <= 10) || (sub >= 17 && sub <= 19) {
            let a, e1 = r_u32(r);
            if !wtype::err_is_ok(e1) { return ins, e1; }
            let b, e2 = r_u32(r);
            if !wtype::err_is_ok(e2) { return ins, e2; }
            ins.imm_kind = IMM_PAIR;
            ins.a = a;
            ins.b = b;
        } else if (sub >= 20 && sub <= 23) || sub == 35 || sub == 36 {
            let h, eh = decode_heap_type(r);
            if !wtype::err_is_ok(eh) { return ins, eh; }
            if h.kind == wtype::HeapKind.Cont || h.kind == wtype::HeapKind.NoCont { m.saw_cont_op = true; }
            ins.imm_kind = IMM_HEAP;
            set_heap(ins, h);
        } else if sub == 24 || sub == 25 || sub == 37 || sub == 38 {
            let flags, ef = r_byte(r);
            if !wtype::err_is_ok(ef) { return ins, ef; }
            if flags > 3 { return ins, r_err(r, "invalid cast flags"); }
            let lbl, el = r_u32(r);
            if !wtype::err_is_ok(el) { return ins, el; }
            let h1, eh1 = decode_heap_type(r);
            if !wtype::err_is_ok(eh1) { return ins, eh1; }
            let h2, eh2 = decode_heap_type(r);
            if !wtype::err_is_ok(eh2) { return ins, eh2; }
            if h1.kind == wtype::HeapKind.Cont || h1.kind == wtype::HeapKind.NoCont
                || h2.kind == wtype::HeapKind.Cont || h2.kind == wtype::HeapKind.NoCont {
                m.saw_cont_op = true;
            }
            ins.imm_kind = IMM_CAST;
            ins.aux = flags;
            ins.a = lbl;
            set_heap(ins, h1);
            set_cast_target(ins, h2);
        } else if sub == 15 || (sub >= 26 && sub <= 30) {
            ins.imm_kind = IMM_NONE;
        } else {
            return ins, r_err(r, "unknown GC opcode");
        }
        return ins, wtype::err_ok();
    }
    // 0xfd SIMD & relaxed SIMD
    if first == 0xFD {
        let sub, es = r_u32(r);
        if !wtype::err_is_ok(es) { return ins, es; }
        if is_reserved_simd(sub) {
            return ins, r_err(r, "unsupported SIMD opcode");
        }
        if sub >= 256 {
            ins.opcode = 0xFA00 | ((sub - 256) as u16);
        } else {
            ins.opcode = 0xFD00 | (sub as u16);
        }
        if sub <= 11 || sub == 92 || sub == 93 {
            let e = decode_memarg(r, ins);
            return ins, e;
        } else if sub == 12 || sub == 13 {
            // The immediate is a single operand. A short read points to its start.
            var imm, err = r_child(r, 16);
            if !wtype::err_is_ok(err) { return ins, err; }
            let lo, _ = r_u64le(imm);
            let hi, _ = r_u64le(imm);
            ins.imm_kind = IMM_BYTES16;
            ins.u64_val = lo;
            ins.u64_val2 = hi;
        } else if sub >= 21 && sub <= 34 {
            let lane, el = r_byte(r);
            if !wtype::err_is_ok(el) { return ins, el; }
            ins.imm_kind = IMM_INDEX;
            ins.a = lane;
        } else if sub >= 84 && sub <= 91 {
            let e = decode_memarg(r, ins);
            if !wtype::err_is_ok(e) { return ins, e; }
            let lane, el = r_byte(r);
            if !wtype::err_is_ok(el) { return ins, el; }
            ins.imm_kind = IMM_MEMLANE;
            ins.aux = lane;
        } else {
            ins.imm_kind = IMM_NONE;
        }
        return ins, wtype::err_ok();
    }
    // 0xfe Atomics
    if first == 0xFE {
        let sub, es = r_u32(r);
        if !wtype::err_is_ok(es) { return ins, es; }
        ins.opcode = 0xFE00 | (sub as u16);
        if sub <= 2 || (sub >= 16 && sub <= 78) {
            let e = decode_memarg(r, ins);
            return ins, e;
        } else if sub == 3 {
            let z, ez = r_byte(r);
            if !wtype::err_is_ok(ez) { return ins, ez; }
            if z != 0 { return ins, r_err(r, "invalid atomic fence immediate"); }
            ins.imm_kind = IMM_NONE;
            return ins, wtype::err_ok();
        }
        return ins, r_err(r, "unknown atomic opcode");
    }

    return ins, r_err(r, "unknown opcode");
}

fn fast_u32(data: const u8[:], pos: i64&) -> u32, bool {
    let p = pos;
    if p >= data.len { return 0, false; }
    let b0 = data[p];
    if b0 < 0x80 {
        pos = p + 1;
        return b0, true;
    }
    var result: u64 = (b0 & 0x7F);
    var shift: u32 = 7;
    var i = p + 1;
    while shift < 32 {
        if i >= data.len { return 0, false; }
        let b = data[i];
        i += 1;
        let low: u64 = b & 0x7F;
        if shift + 7 > 32 && (low >> (32 - shift)) != 0 { return 0, false; }
        result |= low << shift;
        if (b & 0x80) == 0 {
            pos = i;
            return result as u32, true;
        }
        shift += 7;
    }
    return 0, false;
}

fn fast_u64(data: const u8[:], pos: i64&) -> u64, bool {
    let p = pos;
    if p >= data.len { return 0, false; }
    let b0 = data[p];
    if b0 < 0x80 {
        pos = p + 1;
        return b0, true;
    }
    var result: u64 = (b0 & 0x7F);
    var shift: u32 = 7;
    var i = p + 1;
    while shift < 64 {
        if i >= data.len { return 0, false; }
        let b = data[i];
        i += 1;
        let low: u64 = b & 0x7F;
        if shift + 7 > 64 && (low >> (64 - shift)) != 0 { return 0, false; }
        result |= low << shift;
        if (b & 0x80) == 0 {
            pos = i;
            return result, true;
        }
        shift += 7;
    }
    return 0, false;
}

fn fast_i32(data: const u8[:], pos: i64&) -> u32, bool {
    let p = pos;
    if p >= data.len { return 0, false; }
    let b0 = data[p];
    if b0 < 0x80 {
        pos = p + 1;
        var v: i64 = b0;
        if (b0 & 0x40) != 0 { v -= 128; }
        return (v as! i32) as! u32, true;
    }
    var result: u64 = (b0 & 0x7F);
    var shift: u32 = 7;
    var i = p + 1;
    var b: u8 = b0;
    while true {
        if i >= data.len { return 0, false; }
        b = data[i];
        i += 1;
        let low: u64 = b & 0x7F;
        if shift + 7 >= 32 {
            let rem = 32 - shift;
            let sign_bit: u8 = (1 as u8) << (rem - 1);
            let mask: u8 = (0x7F as u8) & ~(((1 as u8) << rem) - 1);
            if (b & sign_bit) != 0 {
                if (b & mask) != mask { return 0, false; }
            } else {
                if (b & mask) != 0 { return 0, false; }
            }
            if (b & 0x80) != 0 { return 0, false; }
        }
        result |= low << shift;
        shift += 7;
        if (b & 0x80) == 0 { break; }
    }
    if shift < 64 && (b & 0x40) != 0 {
        result |= (~(0 as u64)) << shift;
    }
    pos = i;
    return ((result as! i64) as! i32) as! u32, true;
}

fn fast_i64(data: const u8[:], pos: i64&) -> u64, bool {
    let p = pos;
    if p >= data.len { return 0, false; }
    let b0 = data[p];
    if b0 < 0x80 {
        pos = p + 1;
        var v: i64 = b0;
        if (b0 & 0x40) != 0 { v -= 128; }
        return v as! u64, true;
    }
    var result: u64 = (b0 & 0x7F);
    var shift: u32 = 7;
    var i = p + 1;
    var b: u8 = b0;
    while true {
        if i >= data.len { return 0, false; }
        b = data[i];
        i += 1;
        let low: u64 = b & 0x7F;
        if shift + 7 >= 64 {
            let rem = 64 - shift;
            let sign_bit: u8 = (1 as u8) << (rem - 1);
            let mask: u8 = (0x7F as u8) & ~(((1 as u8) << rem) - 1);
            if (b & sign_bit) != 0 {
                if (b & mask) != mask { return 0, false; }
            } else {
                if (b & mask) != 0 { return 0, false; }
            }
            if (b & 0x80) != 0 { return 0, false; }
        }
        if shift < 64 {
            result |= low << shift;
        }
        shift += 7;
        if (b & 0x80) == 0 { break; }
    }
    if shift < 64 && (b & 0x40) != 0 {
        result |= (~(0 as u64)) << shift;
    }
    pos = i;
    return result, true;
}

// Keep the inline library readers outside decode_expr. Expanding them
// there overflows goosew’s native stack when compiling component_async.
fn fast_u32le(data: const u8[:], p: i64) -> u32 {
    return binary::u32le(data, p);
}

fn fast_u64le(data: const u8[:], p: i64) -> u64 {
    return binary::u64le(data, p);
}

fn decode_expr(r: Reader&, m: Module&, max_insns: i64, record_offsets: bool = true) -> ExprSpan, wtype::Error {
    let start = m.insns.len;
    let data = r.data;
    let len = data.len;
    let base = r.base;
    let mem64 = r.features.memory64;
    var pos = r.pos;
    var depth: i64 = 1;
    var budget_over = m.budget.over_instructions || m.budget.over_declarations || m.budget.over_group || m.budget.over_locals || m.budget.over_total_locals;
    while depth > 0 {
        m.budget.instructions += 1;
        if !budget_over && m.budget.instructions > max_insns {
            m.budget.over_instructions = true;
            budget_over = true;
        }
        let pos0 = pos;
        let off = (base + pos0) as u32;
        var ins = Instruction {};
        var fast_ok = false;
        if pos < len {
            let first = data[pos];
            pos += 1;
            ins.opcode = first;
            if (first >= 0x45 && first <= 0xC4) || first == 0x05 || first == 0x1A
                || first == 0x00 || first == 0x01 || first == 0x0F || first == 0x1B
                || first == 0x0A || first == 0xD1 || first == 0xD3 || first == 0xD4 {
                ins.imm_kind = IMM_NONE;
                fast_ok = true;
            } else if first == 0x0B {
                depth -= 1;
                ins.imm_kind = IMM_NONE;
                fast_ok = true;
            } else if (first >= 0x20 && first <= 0x26) || first == 0x0C || first == 0x0D
                || first == 0x10 || first == 0x3F || first == 0x40 || first == 0x08
                || first == 0x12 || first == 0x14 || first == 0x15
                || first == 0xD2 || first == 0xD5 || first == 0xD6
                || first == 0xE0 || first == 0xE2 {
                if pos < len && data[pos] < 0x80 {
                    let idx: u32 = data[pos];
                    pos += 1;
                    if first == 0xE0 || first == 0xE2 { m.saw_cont_op = true; }
                    else if (first == 0x12 && idx < m.imported_funcs && !splits_host_tail(m, idx)) || first == 0x15 { m.saw_host_tail = true; }
                    ins.imm_kind = IMM_INDEX;
                    ins.a = idx;
                    fast_ok = true;
                } else {
                    let idx, ok = fast_u32(data, pos);
                    if ok {
                        if first == 0xE0 || first == 0xE2 { m.saw_cont_op = true; }
                        else if (first == 0x12 && idx < m.imported_funcs && !splits_host_tail(m, idx)) || first == 0x15 { m.saw_host_tail = true; }
                        ins.imm_kind = IMM_INDEX;
                        ins.a = idx;
                        fast_ok = true;
                    }
                }
            } else if first == 0x41 {
                if pos < len && data[pos] < 0x80 {
                    let b0 = data[pos];
                    pos += 1;
                    var v: i32 = b0;
                    if (b0 & 0x40) != 0 { v -= 128; }
                    ins.imm_kind = IMM_I32;
                    ins.a = v as! u32;
                    fast_ok = true;
                } else {
                    let v, ok = fast_i32(data, pos);
                    if ok {
                        ins.imm_kind = IMM_I32;
                        ins.a = v;
                        fast_ok = true;
                    }
                }
            } else if first == 0x42 {
                if pos < len && data[pos] < 0x80 {
                    let b0 = data[pos];
                    pos += 1;
                    var v: i64 = b0;
                    if (b0 & 0x40) != 0 { v -= 128; }
                    ins.imm_kind = IMM_I64;
                    ins.u64_val = v as! u64;
                    fast_ok = true;
                } else {
                    let v, ok = fast_i64(data, pos);
                    if ok {
                        ins.imm_kind = IMM_I64;
                        ins.u64_val = v;
                        fast_ok = true;
                    }
                }
            } else if first >= 0x28 && first <= 0x3E {
                if pos + 1 < len && data[pos] < 64 && data[pos + 1] < 0x80 {
                    ins.imm_kind = IMM_MEMARG;
                    ins.a = data[pos];
                    ins.b = 0;
                    ins.u64_val = data[pos + 1];
                    pos += 2;
                    fast_ok = true;
                } else {
                    let flags, ok1 = fast_u32(data, pos);
                    if ok1 && flags < 64 {
                        var off_v: u64 = 0;
                        var ok2 = false;
                        if mem64 {
                            let o64, o = fast_u64(data, pos);
                            off_v = o64;
                            ok2 = o;
                        } else {
                            let o32, o = fast_u32(data, pos);
                            off_v = o32;
                            ok2 = o;
                        }
                        if ok2 {
                            ins.imm_kind = IMM_MEMARG;
                            ins.a = flags;
                            ins.b = 0;
                            ins.u64_val = off_v;
                            fast_ok = true;
                        }
                    }
                }
            } else if first >= 0x02 && first <= 0x04 {
                if pos < len {
                    let b = data[pos];
                    if b < 0x80 && b != 0x63 && b != 0x64 {
                        pos += 1;
                        depth += 1;
                        var bt: i64 = b;
                        if (b & 0x40) != 0 { bt -= 128; }
                        if bt == -24 || bt == -11 { m.saw_cont_op = true; }
                        ins.imm_kind = IMM_BLOCK;
                        ins.u64_val = bt as! u64;
                        fast_ok = true;
                    }
                }
            } else if first == 0xFD {
                let sub, ok1 = fast_u32(data, pos);
                if ok1 && !is_reserved_simd(sub) {
                    ins.opcode = if sub >= 256 { 0xFA00 | ((sub - 256) as u16) } else { 0xFD00 | (sub as u16) };
                    if sub <= 11 || sub == 92 || sub == 93 {
                        let flags, ok2 = fast_u32(data, pos);
                        if ok2 && flags < 64 {
                            var off_v: u64 = 0;
                            var ok3 = false;
                            if mem64 {
                                let o64, o = fast_u64(data, pos);
                                off_v = o64;
                                ok3 = o;
                            } else {
                                let o32, o = fast_u32(data, pos);
                                off_v = o32;
                                ok3 = o;
                            }
                            if ok3 {
                                ins.imm_kind = IMM_MEMARG;
                                ins.a = flags;
                                ins.b = 0;
                                ins.u64_val = off_v;
                                fast_ok = true;
                            }
                        }
                    } else if sub == 12 || sub == 13 {
                        if pos + 16 <= len {
                            ins.imm_kind = IMM_BYTES16;
                            ins.u64_val = fast_u64le(data, pos);
                            ins.u64_val2 = fast_u64le(data, pos + 8);
                            pos += 16;
                            fast_ok = true;
                        }
                    } else if sub >= 21 && sub <= 34 {
                        if pos < len {
                            ins.imm_kind = IMM_INDEX;
                            ins.a = data[pos];
                            pos += 1;
                            fast_ok = true;
                        }
                    } else if !(sub >= 84 && sub <= 91) {
                        ins.imm_kind = IMM_NONE;
                        fast_ok = true;
                    }
                }
            } else if first == 0xFC {
                let sub, ok1 = fast_u32(data, pos);
                if ok1 && sub <= 22 && sub != 18 && sub != 8 && sub != 9 {
                    ins.opcode = 0xFC00 | (sub as u16);
                    if sub <= 7 || (sub >= 19 && sub <= 22) {
                        ins.imm_kind = IMM_NONE;
                        fast_ok = true;
                    } else if sub == 10 || sub == 12 || sub == 14 {
                        let a, ok2 = fast_u32(data, pos);
                        if ok2 {
                            let b, ok3 = fast_u32(data, pos);
                            if ok3 {
                                ins.imm_kind = IMM_PAIR;
                                ins.a = a;
                                ins.b = b;
                                fast_ok = true;
                            }
                        }
                    } else {
                        let a, ok2 = fast_u32(data, pos);
                        if ok2 {
                            ins.imm_kind = IMM_INDEX;
                            ins.a = a;
                            fast_ok = true;
                        }
                    }
                }
            } else if first == 0x11 {
                let a, ok1 = fast_u32(data, pos);
                if ok1 {
                    let b, ok2 = fast_u32(data, pos);
                    if ok2 {
                        ins.imm_kind = IMM_PAIR;
                        ins.a = a;
                        ins.b = b;
                        fast_ok = true;
                    }
                }
            } else if first == 0x43 {
                if pos + 4 <= len {
                    ins.imm_kind = IMM_F32;
                    ins.a = fast_u32le(data, pos);
                    pos += 4;
                    fast_ok = true;
                }
            } else if first == 0x44 {
                if pos + 8 <= len {
                    ins.imm_kind = IMM_F64;
                    ins.u64_val = fast_u64le(data, pos);
                    pos += 8;
                    fast_ok = true;
                }
            }
        }
        if !fast_ok {
            r.pos = pos0;
            let slow_ins, e = decode_one_insn(r, m, depth, max_insns);
            if !wtype::err_is_ok(e) { return ExprSpan {}, e; }
            ins = slow_ins;
            pos = r.pos;
            if m.budget.over_instructions { budget_over = true; }
        }
        if !budget_over && ins.opcode == 0x12 && splits_host_tail(m, ins.a) {
            m.insns.push(Instruction { opcode: 0x10, imm_kind: IMM_INDEX, a: ins.a, .. });
            m.insns.push(Instruction { opcode: 0x0F, imm_kind: IMM_NONE, .. });
            if record_offsets { m.insn_offsets.push(off); m.insn_offsets.push(off); }
        } else if !budget_over {
            m.insns.push(ins);
            if record_offsets { m.insn_offsets.push(off); }
        }
    }
    r.pos = pos;
    return ExprSpan { start: start, len: m.insns.len - start }, wtype::err_ok();
}

fn decode_subtype(r: Reader&, m: Module&, group_idx: u32, member_idx: u32) -> wtype::Error {
    let retain = !m.budget.over_group && !m.budget.over_declarations;
    var st = wtype::SubTypeRec {
        final_: true,
        group_idx: group_idx,
        member_idx: member_idx,
        ..
    };
    let p0, ep0 = r_peek(r);
    if !wtype::err_is_ok(ep0) { return ep0; }
    if p0 == 0x4F || p0 == 0x50 {
        let b, _ = r_byte(r);
        st.final_ = b == 0x4F;
        let n, en = r_count(r);
        if !wtype::err_is_ok(en) { return en; }
        for _ in 0..n {
            let sup, es = r_u32(r);
            if !wtype::err_is_ok(es) { return es; }
            st.has_super = true;
            st.supertype = sup;
        }
        if n > 1 {
            return wtype::err_at(wtype::ErrorKind.Validation, "multiple supertypes", r_offset(r));
        }
    }
    let p1, ep1 = r_peek(r);
    if !wtype::err_is_ok(ep1) { return ep1; }
    if p1 == 0x4C {
        let ef = r_feature(r, r.features.custom_descriptors, "custom descriptors");
        if !wtype::err_is_ok(ef) { return ef; }
        let _, _ = r_byte(r);
        let d, ed = r_u32(r);
        if !wtype::err_is_ok(ed) { return ed; }
        st.has_describes = true;
        st.describes = d;
    }
    let p2, ep2 = r_peek(r);
    if !wtype::err_is_ok(ep2) { return ep2; }
    if p2 == 0x4D {
        let ef = r_feature(r, r.features.custom_descriptors, "custom descriptors");
        if !wtype::err_is_ok(ef) { return ef; }
        let _, _ = r_byte(r);
        let d, ed = r_u32(r);
        if !wtype::err_is_ok(ed) { return ed; }
        st.has_descriptor = true;
        st.descriptor = d;
    }
    let form, eform = r_byte(r);
    if !wtype::err_is_ok(eform) { return eform; }
    if form == 0x60 {
        st.comp_kind = wtype::CompositeKind.Func;
        let np, enp = r_count(r);
        if !wtype::err_is_ok(enp) { return enp; }
        st.start1 = m.val_types.len;
        st.len1 = np;
        for _ in 0..np {
            let vt, ev = decode_val_type(r);
            if !wtype::err_is_ok(ev) { return ev; }
            if retain { m.val_types.push(vt); }
        }
        let nr, enr = r_count(r);
        if !wtype::err_is_ok(enr) { return enr; }
        st.start2 = m.val_types.len;
        st.len2 = nr;
        for _ in 0..nr {
            let vt, ev = decode_val_type(r);
            if !wtype::err_is_ok(ev) { return ev; }
            if retain { m.val_types.push(vt); }
        }
    } else if form == 0x5F {
        st.comp_kind = wtype::CompositeKind.Struct;
        let nf, enf = r_count(r);
        if !wtype::err_is_ok(enf) { return enf; }
        st.start1 = m.fields.len;
        st.len1 = nf;
        for _ in 0..nf {
            let ft, eft = decode_field_type(r);
            if !wtype::err_is_ok(eft) { return eft; }
            if retain { m.fields.push(ft); }
        }
    } else if form == 0x5E {
        st.comp_kind = wtype::CompositeKind.Array;
        st.start1 = m.fields.len;
        st.len1 = 1;
        let ft, eft = decode_field_type(r);
        if !wtype::err_is_ok(eft) { return eft; }
        if retain { m.fields.push(ft); }
    } else if form == 0x5D {
        st.comp_kind = wtype::CompositeKind.Cont;
        let ft_s, eft = r_signed(r, 33);
        if !wtype::err_is_ok(eft) { return eft; }
        if ft_s < 0 { return r_err(r, "invalid continuation function type"); }
        st.cont_func = ft_s as u32;
    } else {
        return r_err(r, "unknown composite type");
    }
    if retain { m.subtypes.push(st); }
    return wtype::err_ok();
}

fn push_import(m: Module&, imp: ImportRec) {
    match imp.kind {
        Func => { m.imported_funcs += 1; },
        ExactFunc => { m.imported_funcs += 1; },
        Table => { m.imported_tables += 1; },
        Memory => { m.imported_memories += 1; },
        Global => { m.imported_globals += 1; },
        Tag => { m.imported_tags += 1; },
    }
    m.imports.push(imp);
}

fn decode_module(bytes: const u8[:], features: const wtype::FeatureSet&, limits: const wtype::ResourceLimits&, m: Module&) -> wtype::Error {
    return decode_module_opt(bytes, features, limits, m, false);
}

fn decode_single_body_into(
    bytes: const u8[:],
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    m: Module&,
    bi: i64,
    total_locals: i64&,
    record_offsets: bool = true,
) -> wtype::Error {
    let sp = m.bodies[bi].body_span;
    var b = Reader { data: bytes[sp.start..sp.end], pos: 0, base: sp.start, features: features };
    let el = decode_body_locals(b, limits, m, bi, total_locals);
    if !wtype::err_is_ok(el) { return el; }
    let expr_sp, eexpr = decode_expr(b, m, limits.max_instructions, record_offsets);
    if !wtype::err_is_ok(eexpr) { return eexpr; }
    let efin = r_finish(b);
    if !wtype::err_is_ok(efin) { return efin; }
    m.bodies[bi].insns_start = expr_sp.start;
    m.bodies[bi].insns_len = expr_sp.len;
    return wtype::err_ok();
}

fn decode_body_locals(b: Reader&, limits: const wtype::ResourceLimits&, m: Module&, bi: i64,
                      total_locals: i64&) -> wtype::Error {
    let n_local_decls, enld = r_count(b);
    if !wtype::err_is_ok(enld) { return enld; }
    let locs_start = m.local_types.len;
    var fn_locals: i64 = 0;
    for _ in 0..n_local_decls {
        let cnt_u32, ecnt = r_u32(b);
        if !wtype::err_is_ok(ecnt) { return ecnt; }
        let vt, evt = decode_val_type(b);
        if !wtype::err_is_ok(evt) { return evt; }
        let cnt: i64 = cnt_u32;
        fn_locals += cnt;
        // Check the binary format limit before reporting a runtime budget
        // error. Finish reading groups without expanding oversized runs.
        if fn_locals > 0xFFFFFFFF { return r_err(b, "local count overflow"); }
        total_locals += cnt;
        if fn_locals > limits.max_locals || total_locals > limits.max_total_locals { continue; }
        for _ in 0..cnt {
            m.local_types.push(vt);
        }
    }
    if fn_locals > limits.max_locals { m.budget.over_locals = true; }
    if total_locals > limits.max_total_locals { m.budget.over_total_locals = true; }
    m.bodies[bi].locals_start = locs_start;
    m.bodies[bi].locals_len = fn_locals;
    return wtype::err_ok();
}

// A cache hit precharges the body before its instructions are materialized.
// Counts are relative to one body and exclude the function parameters.
struct CachedBodyMetrics {
    hit: bool = false,
    total_locals: u32 = 0,
    insn_count: u32 = 0,
    imm_elems: u32 = 0,
    saw_data_count_op: bool = false,
}

let NO_BODY_CACHE: CachedBodyMetrics[0] = [];

fn decode_module_opt(
    bytes: const u8[:],
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    m: Module&,
    skip_code_insns: bool,
) -> wtype::Error {
    return decode_with_body_filter(bytes, features, limits, m, skip_code_insns, NO_BODY_CACHE);
}

fn decode_with_body_filter(
    bytes: const u8[:],
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    m: Module&,
    skip_code_insns: bool,
    cache: const CachedBodyMetrics[:],
) -> wtype::Error {
    if bytes.len > limits.max_module_bytes {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "module exceeds max_module_bytes");
    }
    // Streaming callers retain the input and use absolute name spans.
    if !skip_code_insns { m.bytes.append(bytes); }
    var r = reader_new(bytes, features);

    let header, eh = r_take(r, 8);
    if !wtype::err_is_ok(eh) { return r_err(r, "length exceeds input"); }
    if header[0] != 0x00 || header[1] != 0x61 || header[2] != 0x73 || header[3] != 0x6D
        || header[4] != 0x01 || header[5] != 0x00 || header[6] != 0x00 || header[7] != 0x00 {
        return r_err(r, "invalid WebAssembly magic or version");
    }

    var last_rank: u32 = 0;
    var seen_mask: u32 = 0;
    var total_locals: i64 = 0;
    var functions: i64 = 0;
    var bodies: i64 = 0;
    var segments: i64 = 0;

    while r_remaining(r) > 0 {
        let id, eid = r_byte(r);
        if !wtype::err_is_ok(eid) { return eid; }
        let sec_len_u32, elen = r_u32(r);
        if !wtype::err_is_ok(elen) { return elen; }
        let sec_len: i64 = sec_len_u32;
        var s, ec = r_child(r, sec_len);
        if !wtype::err_is_ok(ec) { return ec; }

        if id == 0 {
            let name_sp, en = r_name_span(s);
            if !wtype::err_is_ok(en) { return en; }
            let dstart = r_offset(s);
            let _, _ = r_take(s, r_remaining(s));
            let dend = r_offset(s);
            m.customs.push(CustomSectionRec {
                name: name_sp,
                data: wtype::Span { start: dstart, end: dend },
            });
            continue;
        }

        var rank: u32 = 0;
        if id >= 1 && id <= 5 { rank = id; }
        else if id == 13 { rank = 6; }
        else if id >= 6 && id <= 9 { rank = id + 1; }
        else if id == 12 { rank = 11; }
        else if id == 10 { rank = 12; }
        else if id == 11 { rank = 13; }
        else { return r_err(s, "unknown section"); }

        let bit: u32 = (1 as u32) << id;
        if rank < last_rank || (seen_mask & bit) != 0 {
            return r_err(s, "duplicate or out-of-order section");
        }
        last_rank = rank;
        seen_mask |= bit;

        if id == 1 {
            // Type section
            let n_groups, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            for _ in 0..n_groups {
                let p, ep = r_peek(s);
                if !wtype::err_is_ok(ep) { return ep; }
                let explicit = p == 0x4E;
                var cnt: i64 = 1;
                if explicit {
                    let ef = r_feature(s, s.features.gc, "recursive type groups");
                    if !wtype::err_is_ok(ef) { return ef; }
                    let _, _ = r_byte(s);
                    let c, ecnt = r_count(s);
                    if !wtype::err_is_ok(ecnt) { return ecnt; }
                    cnt = c;
                }
                if cnt > limits.max_rec_group_size { m.budget.over_group = true; }
                let gidx = m.type_groups.len as u32;
                let gstart = m.subtypes.len;
                if m.subtypes.len + cnt > limits.max_types || n_groups > limits.max_types {
                    m.budget.over_declarations = true;
                }
                for mi in 0..cnt {
                    let es = decode_subtype(s, m, gidx, mi as u32);
                    if !wtype::err_is_ok(es) { return es; }
                }
                if !m.budget.over_declarations && !m.budget.over_group {
                    m.type_groups.push(wtype::TypeGroupRec { explicit: explicit, start: gstart, len: cnt });
                }
            }
        } else if id == 2 {
            // Import section (with compact imports)
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            for _ in 0..n {
                let mod_sp, em = r_name_span(s);
                if !wtype::err_is_ok(em) { return em; }
                let name_sp, enm = r_name_span(s);
                if !wtype::err_is_ok(enm) { return enm; }
                let p, ep = r_peek(s);
                if !wtype::err_is_ok(ep) { return ep; }
                if wtype::span_len(name_sp) == 0 && (p == 0x7E || p == 0x7F) {
                    let mode, _ = r_byte(s);
                    if !features.compact_imports {
                        return wtype::err_new(wtype::ErrorKind.DisabledFeature, "compact imports disabled");
                    }
                    if mode == 0x7F {
                        let cnt, ecnt = r_count(s);
                        if !wtype::err_is_ok(ecnt) { return ecnt; }
                        for _ in 0..cnt {
                            let item_sp, ei = r_name_span(s);
                            if !wtype::err_is_ok(ei) { return ei; }
                            var imp = ImportRec { module_span: mod_sp, name_span: item_sp, .. };
                            let ed = decode_import_desc(s, imp);
                            if !wtype::err_is_ok(ed) { return ed; }
                            push_import(m, imp);
                        }
                    } else {
                        var tpl = ImportRec { module_span: mod_sp, .. };
                        let ed = decode_import_desc(s, tpl);
                        if !wtype::err_is_ok(ed) { return ed; }
                        let cnt, ecnt = r_count(s);
                        if !wtype::err_is_ok(ecnt) { return ecnt; }
                        for _ in 0..cnt {
                            let item_sp, ei = r_name_span(s);
                            if !wtype::err_is_ok(ei) { return ei; }
                            var imp = tpl;
                            imp.name_span = item_sp;
                            push_import(m, imp);
                        }
                    }
                } else {
                    var imp = ImportRec { module_span: mod_sp, name_span: name_sp, .. };
                    let ed = decode_import_desc(s, imp);
                    if !wtype::err_is_ok(ed) { return ed; }
                    push_import(m, imp);
                }
            }
            index_imports(m);
        } else if id == 3 {
            // Function section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            functions = n;
            if n > limits.max_functions { m.budget.over_declarations = true; }
            for _ in 0..n {
                let tidx, et = r_u32(s);
                if !wtype::err_is_ok(et) { return et; }
                if !m.budget.over_declarations { m.functions.push(tidx); }
            }
        } else if id == 4 {
            // Table section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            if n > limits.max_tables { m.budget.over_declarations = true; }
            for _ in 0..n {
                let p, ep = r_peek(s);
                if !wtype::err_is_ok(ep) { return ep; }
                let has_init = p == 0x40;
                if has_init {
                    let ef = r_feature(s, s.features.function_references, "table initializer");
                    if !wtype::err_is_ok(ef) { return ef; }
                    let _, _ = r_byte(s);
                    let z, ez = r_byte(s);
                    if !wtype::err_is_ok(ez) { return ez; }
                    if z != 0 { return r_err(s, "invalid table initializer prefix"); }
                }
                let tt, ett = decode_table_type(s);
                if !wtype::err_is_ok(ett) { return ett; }
                var init_sp = ExprSpan {};
                if has_init {
                    let sp, esp = decode_expr(s, m, limits.max_instructions);
                    if !wtype::err_is_ok(esp) { return esp; }
                    init_sp = sp;
                }
                if !m.budget.over_declarations { m.tables.push(TableDefRec { ty: tt, has_init: has_init, init: init_sp }); }
            }
        } else if id == 5 {
            // Memory section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            if n > limits.max_memories { m.budget.over_declarations = true; }
            for _ in 0..n {
                let mt, emt = decode_memory_type(s);
                if !wtype::err_is_ok(emt) { return emt; }
                if !m.budget.over_declarations { m.memories.push(mt); }
            }
        } else if id == 13 {
            // Tag section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            if n > limits.max_tags { m.budget.over_declarations = true; }
            for _ in 0..n {
                let tg, etg = decode_tag_type(s);
                if !wtype::err_is_ok(etg) { return etg; }
                if !m.budget.over_declarations { m.tags.push(tg); }
            }
        } else if id == 6 {
            // Global section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            if n > limits.max_globals { m.budget.over_declarations = true; }
            for _ in 0..n {
                let gt, egt = decode_global_type(s);
                if !wtype::err_is_ok(egt) { return egt; }
                let sp, esp = decode_expr(s, m, limits.max_instructions);
                if !wtype::err_is_ok(esp) { return esp; }
                if !m.budget.over_declarations { m.globals.push(GlobalDefRec { ty: gt, init: sp }); }
            }
        } else if id == 7 {
            // Export section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            for _ in 0..n {
                let nm, enm = r_name_span(s);
                if !wtype::err_is_ok(enm) { return enm; }
                let ek, eek = decode_ext_kind(s);
                if !wtype::err_is_ok(eek) { return eek; }
                let idx, ei = r_u32(s);
                if !wtype::err_is_ok(ei) { return ei; }
                m.exports.push(ExportRec { name: nm, kind: ek, index: idx });
            }
        } else if id == 8 {
            // Start section
            let idx, ei = r_u32(s);
            if !wtype::err_is_ok(ei) { return ei; }
            m.has_start = true;
            m.start_func = idx;
        } else if id == 9 {
            // Element section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            if n > limits.max_elements { m.budget.over_declarations = true; }
            for _ in 0..n {
                let _ = account(m.budget, 1, 0, limits.max_instructions);
                let f, ef0 = r_u32(s);
                if !wtype::err_is_ok(ef0) { return ef0; }
                if f > 7 { return r_err(s, "invalid element flags"); }
                let ef1 = r_feature(s, (f & 4) == 0 || s.features.reference_types, "expression element segments");
                if !wtype::err_is_ok(ef1) { return ef1; }
                let ef2 = r_feature(s, (f & 3) == 0 || s.features.bulk_memory, "bulk element segments");
                if !wtype::err_is_ok(ef2) { return ef2; }
                var el = ElementRec { ref_type: wtype::ref_funcref(), .. };
                let mode_bits = f & 3;
                if mode_bits == 0 {
                    el.mode = SegmentModeKind.Active;
                    el.table_idx = 0;
                    let off_sp, eoff = decode_expr(s, m, limits.max_instructions);
                    if !wtype::err_is_ok(eoff) { return eoff; }
                    el.offset_expr = off_sp;
                } else if mode_bits == 1 {
                    el.mode = SegmentModeKind.Passive;
                } else if mode_bits == 2 {
                    el.mode = SegmentModeKind.Active;
                    let tidx, et = r_u32(s);
                    if !wtype::err_is_ok(et) { return et; }
                    el.table_idx = tidx;
                    let off_sp, eoff = decode_expr(s, m, limits.max_instructions);
                    if !wtype::err_is_ok(eoff) { return eoff; }
                    el.offset_expr = off_sp;
                } else {
                    el.mode = SegmentModeKind.Declarative;
                }
                if (f & 4) != 0 {
                    if (f & 3) != 0 {
                        let vt, ev = decode_val_type(s);
                        if !wtype::err_is_ok(ev) { return ev; }
                        if vt.kind != wtype::ValKind.Ref {
                            return r_err(s, "invalid element type");
                        }
                        el.ref_type = vt.ref_type;
                    }
                    let cnt, ecnt = r_count(s);
                    if !wtype::err_is_ok(ecnt) { return ecnt; }
                    m.budget.element_items += cnt as u64;
                    if m.budget.element_items > limits.max_table_elements { m.budget.over_instructions = true; }
                    let synthetic = if el.function_indices { 2 * cnt } else { 0 };
                    let keep = account(m.budget, synthetic, 4 * cnt, limits.max_instructions);
                    el.items_start = m.elem_exprs.len;
                    el.items_len = cnt;
                    for _ in 0..cnt {
                        let sp, esp = decode_expr(s, m, limits.max_instructions);
                        if !wtype::err_is_ok(esp) { return esp; }
                        if keep && !m.budget.over_instructions { m.elem_exprs.push(sp); }
                    }
                } else {
                    el.function_indices = true;
                    // Index-form elements are all ref.func, so none can be
                    // null when typed function references are available.
                    if s.features.function_references { el.ref_type.nullable = false; }
                    if (f & 3) != 0 {
                        let ek, eek = r_byte(s);
                        if !wtype::err_is_ok(eek) { return eek; }
                        if ek != 0 { return r_err(s, "invalid element kind"); }
                    }
                    let cnt, ecnt = r_count(s);
                    if !wtype::err_is_ok(ecnt) { return ecnt; }
                    m.budget.element_items += cnt as u64;
                    if m.budget.element_items > limits.max_table_elements { m.budget.over_instructions = true; }
                    let synthetic = if el.function_indices { 2 * cnt } else { 0 };
                    let keep = account(m.budget, synthetic, 4 * cnt, limits.max_instructions);
                    el.items_start = m.elem_exprs.len;
                    el.items_len = cnt;
                    for _ in 0..cnt {
                        let fidx, efi = r_u32(s);
                        if !wtype::err_is_ok(efi) { return efi; }
                        if !keep { continue; }
                        let istart = m.insns.len;
                        m.insns.push(Instruction { opcode: 0xD2, imm_kind: IMM_INDEX, a: fidx, .. });
                        m.insn_offsets.push(0);
                        m.insns.push(Instruction { opcode: 0x0B, imm_kind: IMM_NONE, .. });
                        m.insn_offsets.push(0);
                        m.elem_exprs.push(ExprSpan { start: istart, len: 2 });
                    }
                }
                if !m.budget.over_declarations { m.elements.push(el); }
            }
        } else if id == 12 {
            // Data count section
            let ef = r_feature(s, s.features.bulk_memory, "data count section");
            if !wtype::err_is_ok(ef) { return ef; }
            let dc, edc = r_u32(s);
            if !wtype::err_is_ok(edc) { return edc; }
            m.has_data_count = true;
            m.data_count = dc;
        } else if id == 10 {
            // Code section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            bodies = n;
            if n > limits.max_functions { m.budget.over_declarations = true; }
            for bi in 0..n {
                let body_len_u32, ebl = r_u32(s);
                if !wtype::err_is_ok(ebl) { return ebl; }
                let body_start = r_offset(s);
                let _, ebc = r_take(s, body_len_u32);
                if !wtype::err_is_ok(ebc) { return ebc; }
                m.bodies.push(FunctionBodyRec {
                    body_span: wtype::Span { start: body_start, end: body_start + body_len_u32 },
                    ..
                });
                if bi < cache.len && cache[bi].hit {
                    let cost = cache[bi];
                    total_locals += cost.total_locals;
                    if cost.total_locals > limits.max_locals { m.budget.over_locals = true; }
                    if total_locals > limits.max_total_locals { m.budget.over_total_locals = true; }
                    let _ = account(m.budget, cost.insn_count, cost.imm_elems, limits.max_instructions);
                    if cost.saw_data_count_op { m.saw_data_count_op = true; }
                } else if !skip_code_insns {
                    let eb = decode_single_body_into(bytes, features, limits, m, m.bodies.len - 1, total_locals);
                    if !wtype::err_is_ok(eb) { return eb; }
                }
                if m.budget.over_declarations { let _ = m.bodies.pop(); }
            }
        } else if id == 11 {
            // Data section
            let n, en = r_count(s);
            if !wtype::err_is_ok(en) { return en; }
            segments = n;
            if n > limits.max_data_segments { m.budget.over_declarations = true; }
            for _ in 0..n {
                let _ = account(m.budget, 1, 0, limits.max_instructions);
                let f, ef0 = r_u32(s);
                if !wtype::err_is_ok(ef0) { return ef0; }
                if f > 2 { return r_err(s, "invalid data flags"); }
                let ef1 = r_feature(s, f == 0 || s.features.bulk_memory, "bulk data segments");
                if !wtype::err_is_ok(ef1) { return ef1; }
                var d = DataRec {};
                if f == 0 {
                    d.mode = SegmentModeKind.Active;
                    d.mem_idx = 0;
                    let off_sp, eoff = decode_expr(s, m, limits.max_instructions);
                    if !wtype::err_is_ok(eoff) { return eoff; }
                    d.offset_expr = off_sp;
                } else if f == 1 {
                    d.mode = SegmentModeKind.Passive;
                } else {
                    d.mode = SegmentModeKind.Active;
                    let midx, em = r_u32(s);
                    if !wtype::err_is_ok(em) { return em; }
                    d.mem_idx = midx;
                    let off_sp, eoff = decode_expr(s, m, limits.max_instructions);
                    if !wtype::err_is_ok(eoff) { return eoff; }
                    d.offset_expr = off_sp;
                }
                let blen_u32, ebl = r_u32(s);
                if !wtype::err_is_ok(ebl) { return ebl; }
                let dstart = r_offset(s);
                let _, et = r_take(s, blen_u32);
                if !wtype::err_is_ok(et) { return et; }
                d.bytes = wtype::Span { start: dstart, end: dstart + blen_u32 };
                if !m.budget.over_declarations { m.data.push(d); }
            }
        }

        let efin = r_finish(s);
        if !wtype::err_is_ok(efin) { return efin; }
    }

    if functions != bodies {
        return r_err(r, "function/code count mismatch");
    }
    if m.saw_data_count_op && !m.has_data_count {
        return r_err(r, "data count section required");
    }
    if m.has_data_count && (segments as u32) != m.data_count {
        return r_err(r, "data count mismatch");
    }
    return budget_error(m.budget);
}

fn bh_add_diag(out: BranchHints&, msg: const u8[:]) {
    let start = out.diag_bytes.len;
    out.diag_bytes.append(msg);
    out.diag_starts.push(start);
    out.diag_ends.push(out.diag_bytes.len);
}

fn parse_branch_hint_section(m: const Module&, bodies: const FunctionBodyRec[:], imported: u32,
    offsets: const u32[:], first_insn: i64, payload: const u8[:], out: BranchHints&) -> wtype::Error {
    var r = reader_new(payload, wtype::features_all_phase3_core());
    let fn_cnt, e0 = r_count(r);
    if !wtype::err_is_ok(e0) { return e0; }
    var has_last_fn = false;
    var last_fn: u32 = 0;
    var parsed: BranchHintRec[>..] = [];
    for _ in 0..fn_cnt {
        let fidx, ef = r_u32(r);
        if !wtype::err_is_ok(ef) { return ef; }
        if has_last_fn && last_fn >= fidx {
            return wtype::err_new(wtype::ErrorKind.Decode, "hint functions must increase");
        }
        has_last_fn = true;
        last_fn = fidx;
        if fidx < imported {
            return wtype::err_new(wtype::ErrorKind.Decode, "hint targets imported function");
        }
        let local: i64 = fidx - imported;
        if local >= bodies.len {
            return wtype::err_new(wtype::ErrorKind.Decode, "hint function out of bounds");
        }
        let body = bodies[local];
        let h_cnt, eh = r_count(r);
        if !wtype::err_is_ok(eh) { return eh; }
        var has_last_off = false;
        var last_off: u32 = 0;
        for _ in 0..h_cnt {
            let off, eo = r_u32(r);
            if !wtype::err_is_ok(eo) { return eo; }
            if has_last_off && last_off >= off {
                return wtype::err_new(wtype::ErrorKind.Decode, "hint offsets must increase");
            }
            has_last_off = true;
            last_off = off;
            let sz, esz = r_u32(r);
            if !wtype::err_is_ok(esz) { return esz; }
            if sz != 1 {
                return wtype::err_new(wtype::ErrorKind.Decode, "unsupported branch hint payload size");
            }
            let cat, ecat = r_u32(r);
            if !wtype::err_is_ok(ecat) { return ecat; }
            if cat > 1 {
                return wtype::err_new(wtype::ErrorKind.Decode, "unknown branch hint category");
            }
            let abs_off = body.body_span.start + off;
            var matched = false;
            for i in body.insns_start..body.insns_start + body.insns_len {
                let ioff: i64 = offsets[i - first_insn];
                let op = m.insns[i].opcode;
                if ioff == abs_off && (op == 0x04 || op == 0x0D) {
                    matched = true;
                    break;
                }
            }
            if !matched {
                return wtype::err_new(wtype::ErrorKind.Decode, "hint does not target if or br_if");
            }
            parsed.push(BranchHintRec {
                function: fidx,
                instruction_offset: off,
                absolute_offset: abs_off,
                likely: cat == 1,
            });
        }
    }
    let efin = r_finish(r);
    if !wtype::err_is_ok(efin) { return efin; }
    for h in parsed {
        out.hints.push(h);
    }
    return wtype::err_ok();
}

fn inspect_branch_hints(m: const Module&, out: BranchHints&) {
    inspect_branch_hints_in(m,m.bytes,m.customs,m.bodies,m.imported_funcs,m.insn_offsets,0,out);
}

// In the engine pool instruction indices are relocated, while byte spans
// and function indices are still relative to the original module.
fn inspect_branch_hints_in(m: const Module&, raw: const u8[:], sections: const CustomSectionRec[:],
    bodies: const FunctionBodyRec[:], imported: u32, offsets: const u32[:], first_insn: i64, out: BranchHints&) {
    out.hints.clear();
    out.ignored_sections = 0;
    out.diag_bytes.clear();
    out.diag_starts.clear();
    out.diag_ends.clear();
    var matching: i64[>..] = [];
    for i in sections.len {
        let name = sections[i].name;
        let nm = raw[name.start..name.end];
        if nm == "metadata.code.branch_hint" {
            matching.push(i);
        }
    }
    if matching.len > 1 {
        out.ignored_sections = matching.len;
        bh_add_diag(out, "duplicate branch hint sections ignored");
        return;
    }
    for idx in matching {
        let sec = sections[idx];
        if bodies.len > 0 && sec.data.start > bodies[0].body_span.start {
            out.ignored_sections += 1;
            bh_add_diag(out, "Decode: branch hint section must precede code");
        } else {
            let e = parse_branch_hint_section(m,bodies,imported,offsets,first_insn,raw[sec.data.start..sec.data.end],out);
            if !wtype::err_is_ok(e) {
                out.ignored_sections += 1;
                var msg: u8[>..] = [];
                wtype::format_error(msg, e);
                bh_add_diag(out, msg);
            }
        }
    }
}
