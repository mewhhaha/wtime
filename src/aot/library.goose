namespace waot;

import std;
import types.types;
import types.error;
import decode.module;

// Library Protocol v1 uses one-based trap codes on every target.
let LIBRARY_TRAPS: const u8[:][22] = [
    "Trap: unreachable",
    "Trap: out of bounds",
    "Trap: table out of bounds",
    "Trap: indirect call type mismatch",
    "Trap: integer divide by zero",
    "Trap: integer overflow",
    "Trap: invalid integer conversion",
    "ResourceLimit: call depth exhausted",
    "ResourceLimit: memory too large",
    "ResourceLimit: memory allocation overflow",
    "ResourceLimit: memory limit",
    "ResourceLimit: memory allocation failed",
    "module does not export _start",
    "Host: function value count mismatch",
    "'_start' is not a function",
    "Host: argument type mismatch",
    "host import result does not fit its declared type",
    "callback produced results when it shouldn't",
    "Host: host failure",
    "program exit",
    "Host: generator raised StopIteration",
    "Unsupported CPU ISA",
];

fn library_narrow(k: wtype::ValKind) -> bool {
    return k == wtype::ValKind.I32 || k == wtype::ValKind.F32;
}

fn callback_code(k: wtype::ValKind) -> u8 {
    if k == wtype::ValKind.I32 { return 'i'; }
    if k == wtype::ValKind.I64 { return 'I'; }
    if k == wtype::ValKind.F32 { return 'f'; }
    if k == wtype::ValKind.F64 { return 'F'; }
    return 0;
}

// A legacy callback receives an optional reference token, a scalar payload
// and at most one result.
fn callback_mismatch(m: const wdec::Module&, imp: wdec::ImportRec, typed: bool = false) -> const u8[:] {
    let ft=m.subtypes[imp.type_idx];
    if typed {
        if ft.len1 > 64 { return "params"; }
        for i in ft.len1 {
            if callback_code(m.val_types[ft.start1+i].kind) == 0 { return "params"; }
        }
        if ft.len2 > 1 || (ft.len2 == 1 && callback_code(m.val_types[ft.start2].kind) == 0) { return "results"; }
        return "";
    }
    if ft.len1>2 || (ft.len1==2 && m.val_types[ft.start1].kind!=wtype::ValKind.Ref) { return "params"; }
    if ft.len1!=0 {
        let k=m.val_types[ft.start1+ft.len1-1].kind;
        if k==wtype::ValKind.V128 {
            return "params";
        }
    }
    if ft.len2>1 || (ft.len2==1 && m.val_types[ft.start2].kind==wtype::ValKind.V128) { return "results"; }
    return "";
}

// A module can also give `squid:` in place of `wtime:`, as Squid does. The name with `wtime:` counts if it has both.
fn library_fixed_target(m: const wdec::Module&, funcs: const i64[:], name: const u8[:], arg: bool) -> i64 {
    let target = library_named_target(m,funcs,name,arg);
    if target >= 0 { return target; }
    if name == "wtime:allocate" { return library_named_target(m,funcs,"squid:allocate",arg); }
    if name == "wtime:reset" { return library_named_target(m,funcs,"squid:reset",arg); }
    if name == "wtime:finish_invocation" { return library_named_target(m,funcs,"squid:finish_invocation",arg); }
    return -1;
}
fn library_named_target(m: const wdec::Module&, funcs: const i64[:], name: const u8[:], arg: bool) -> i64 {
    var target: i64 = -1;
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != name { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if name == "goose.reserve" {
            if ex.index >= m.imported_funcs && ty.len1 == 2 && ty.len2 == 1 &&
                m.val_types[ty.start1].kind == wtype::ValKind.I64 && m.val_types[ty.start1+1].kind == wtype::ValKind.I64 &&
                m.val_types[ty.start2].kind == wtype::ValKind.I64 { return funcs[ex.index]; }
            return -1;
        }
        if ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.I32 &&
            ty.len1 == (if arg { 1 } else { 0 }) && (!arg || m.val_types[ty.start1].kind == wtype::ValKind.I32) {
            target = funcs[ex.index];
        }
    }
    return target;
}

// Host view roles are properties of the memory index, including when
// the same memory has several exported names.
let VIEW_RO: u8 = 1;
let VIEW_RW: u8 = 2;

fn library_role(name: const u8[:]) -> u8 {
    if name.len < 13 || (name.len > 13 && name[13] != '_') { return 0; }
    if name[..13] == "squid:host_ro" { return VIEW_RO; }
    if name[..13] == "squid:host_rw" { return VIEW_RW; }
    return 0;
}

fn library_views(m: const wdec::Module&, roles: u8[>..]&, source: bool = false) -> wtype::Error {
    var message: u8[>..] = [];
    roles.resize(m.memories.len,0);
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Memory { continue; }
        let role = library_role(wdec::mod_slice(m,ex.name));
        if role == 0 { continue; }
        if ex.index == 0 || ex.index >= roles.len {
            return wtype::err_new(wtype::ErrorKind.Link,"host view must target extra memory >= 1");
        }
        let mt = m.memories[ex.index];
        if mt.shared || mt.index_type != wtype::IndexType.I32 || mt.page_size_log2 != 16 ||
            mt.limits.min != 0 || !mt.limits.has_max {
            format(message,"host memory ",ex.index);
            if !source { message.append(" requires non-shared memory32, min 0 and an explicit max"); }
            else if !mt.limits.has_max { message.append(" requires an explicit max"); }
            else { message.append(" requires non-shared memory32 with 64 KiB pages and min 0"); }
            return wtype::err_new(wtype::ErrorKind.Link,message);
        }
        if roles[ex.index] != 0 && roles[ex.index] != role {
            format(message,"conflicting host memory roles on memory ",ex.index);
            return wtype::err_new(wtype::ErrorKind.Link,message);
        }
        roles[ex.index] = role;
    }
    for i in 1..roles.len {
        if source && roles[i] == 0 { return wtype::err_new(wtype::ErrorKind.Link,"more than one memory is not supported"); }
    }
    if roles.len <= 1 { return wtype::err_ok(); }
    for d in m.data {
        if d.mode == wdec::SegmentModeKind.Active && d.mem_idx != 0 && roles[d.mem_idx] != 0 {
            format(message,if source { "" } else { "x64: " },"active data segment cannot initialize host memory ",d.mem_idx);
            return wtype::err_new(wtype::ErrorKind.Link,message);
        }
    }
    for ins in m.insns {
        let op = ins.opcode;
        let fixed = op == 0x40 || op == 0xfc08;
        let store = (op >= 0x36 && op <= 0x3e) || op == 0xfd0b || (op >= 0xfd58 && op <= 0xfd5b);
        if !fixed && !store && op != 0xfc0a && op != 0xfc0b { continue; }
        let index = if store || op == 0xfc08 { ins.b } else { ins.a };
        if index == 0 || roles[index] == 0 { continue; }
        if roles[index] == VIEW_RO {
            format(message,if source { "" } else { "x64: " },"read-only host memory ",index," cannot be mutated");
            return wtype::err_new(wtype::ErrorKind.Link,message);
        }
        if fixed {
            format(message,"cannot grow or initialize host memory ",index);
            return wtype::err_new(wtype::ErrorKind.Link,message);
        }
    }
    return wtype::err_ok();
}

// Additional guest-owned memories reserve their own sparse byte ranges.
// Host views use the same descriptor slots but retain the host allocation.
fn extra_capacity(m: const wdec::Module&, index: i64) -> u64, bool {
    let mem = m.memories[index];
    let shift = mem.page_size_log2;
    let wide = mem.index_type == wtype::IndexType.I64;
    let hard: u64 = if wide { 1 << 44 } else if shift == 0 { 0xffffffff } else { 1 << 32 };
    if mem.limits.min > (hard>>shift) { return 0,false; }
    var cap = if wide { 8589934592 as u64 } else { hard };
    if (mem.limits.min<<shift) > cap { cap = mem.limits.min<<shift; }
    if mem.limits.has_max && mem.limits.max < (cap>>shift) { cap = mem.limits.max<<shift; }
    return cap,true;
}

// A parallel call may target only a defined function in a static table.
// A zero entry is null. Other entries hold a function index plus one.
fn library_workers(m: const wdec::Module&, slots: u32[>..]&) -> u64 {
    if m.tables.len == 0 || m.tables[0].ty.index_type == wtype::IndexType.I64 { return 0; }
    for ins in m.insns {
        if (ins.opcode == 0x26 || ins.opcode == 0xfc0e || ins.opcode == 0xfc0f ||
            ins.opcode == 0xfc11) && ins.a == 0 { return 0; }
        if ins.opcode == 0xfc0c && ins.b == 0 { return 0; }
    }
    let size = m.tables[0].ty.limits.min;
    if size > 65536 { return size; }
    slots.resize(size as i64,0);
    for el in m.elements {
        if el.mode != wdec::SegmentModeKind.Active || el.table_idx != 0 { continue; }
        let offset = m.insns[el.offset_expr.start];
        if el.offset_expr.len != 2 || offset.opcode != 0x41 ||
            (offset.a as u64)+(el.items_len as u64) > size { continue; }
        for i in el.items_len {
            let item = m.elem_exprs[el.items_start+i];
            let op = m.insns[item.start];
            slots[offset.a+i] = if item.len == 2 && op.opcode == 0xd2 { op.a+1 } else { 0 };
        }
    }
    return size;
}

fn library_worker_width(m: const wdec::Module&, entry: u32) -> u8 {
    if entry <= m.imported_funcs { return 0; }
    let ft = m.subtypes[m.functions[entry-1-m.imported_funcs]];
    if ft.len1 != 4 || ft.len2 != 1 { return 0; }
    let k = m.val_types[ft.start2].kind;
    if k != wtype::ValKind.I32 && k != wtype::ValKind.I64 { return 0; }
    for i in 4 { if m.val_types[ft.start1+i].kind != k { return 0; } }
    return if k == wtype::ValKind.I64 { 8 } else { 4 };
}
