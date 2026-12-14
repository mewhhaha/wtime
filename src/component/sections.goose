namespace wcomp;

import std;
import types.error;
import types.types;
import component.reader;

// Sections and declarations use preorder storage. Following "next" skips
// all descendants of a nested component or type. Field lists are contiguous.
struct CompSection {
    id: u8,
    span: wtype::Span,
    name: CompName = CompName {},
    first: i64,
    end: i64 = 0,
    next: i64 = 0,
}

struct CompField {
    name: CompName = CompName {},
    sort: u8 = 0,
    value: i64 = NO_VALUE,
    refines: i64 = -1,
}

struct CompDescriptor {
    sort: u8 = 0,
    index: i64 = -1,
    flags: u8 = 0,
    element: u8 = 0,
    minimum: u64 = 0,
    maximum: u64 = 0,
}

struct CompItem {
    decl: u8 = 0,
    tag: u8 = 0,
    sort: u8 = 0,
    name: CompName = CompName {},
    module_name: CompName = CompName {},
    desc: CompDescriptor = CompDescriptor {},
    index: i64 = -1,
    aux: i64 = -1,
    first: i64 = 0,
    results: i64 = 0,
    named_results: bool = false,
    options: i64 = 0,
    end: i64 = 0,
    next: i64 = 0,
}

// Source modules in depth-first order, just like native bundle entries.
// Counts including imports are checked per declaration. Only definitions
// consume shared pool capacity when a module is instantiated.
struct ModuleResources {
    memories: i64,
    tables: i64,
    total_memories: u32,
    total_tables: u32,
}

root struct Component {
    module_resources: ModuleResources[>..] = [],
    bytes: u8[>..] = [],
    sections: CompSection[>..] = [],
    items: CompItem[>..] = [],
    fields: CompField[>..] = [],
    core_modules: wtype::Span[>..] = [],
    section_count: i64 = 0,
    import_count: i64 = 0,
    export_count: i64 = 0,
    canon_count: i64 = 0,
    alias_count: i64 = 0,
    type_count: i64 = 0,
    instance_count: i64 = 0,
    core_instance_count: i64 = 0,
}

fn comp_name(c: const Component&, name: CompName) -> const u8[:] {
    return c.bytes[name.span.start..name.span.end];
}

fn c_desc(r: CompReader&) -> CompDescriptor {
    let pos = r.pos;
    var d = CompDescriptor { sort: c_byte(r), .. };
    if d.sort == 0 {
        let kind = c_byte(r);
        if kind != 0x11 { bad_tag(r, pos, "expected core module sort 0x11 in externdesc, got ", kind); }
        d.sort = CORE_MODULE;
        d.index = c_index(r);
    } else if d.sort == 2 || d.sort == 3 {
        d.flags = c_byte(r);
        if d.flags == 0 { d.index = c_index(r); }
        else if d.sort == 2 {
            if d.flags == 1 { d.index = c_value(r); }
            else { bad_tag(r, pos, "invalid value bound discriminator ", d.flags); }
        } else if d.flags != 1 { bad_tag(r, pos, "invalid type bound ", d.flags); }
    } else if d.sort <= 5 { d.index = c_index(r); }
    else { bad_tag(r, pos, "invalid extern descriptor ", d.sort); }
    return d;
}

fn c_core_desc(r: CompReader&) -> CompDescriptor {
    let pos = r.pos;
    let kind = c_byte(r);
    var d = CompDescriptor { sort: 128 | kind, .. };
    if kind == 0 || kind == 4 {
        if kind == 4 {
            let attr = c_byte(r);
            if attr != 0 { bad_tag(r, pos, "invalid core tag attribute ", attr); }
        }
        d.index = c_index(r);
    } else if kind == 1 || kind == 2 {
        if kind == 1 {
            d.element = c_byte(r);
            if d.element != 0x70 && d.element != 0x6f { bad_tag(r, pos, "unsupported core table elemtype ", d.element); }
        }
        d.flags = c_byte(r);
        if d.flags > 7 { bad_tag(r, r.pos-1, "invalid core limits flags ", d.flags); }
        let wide = (d.flags & 4) != 0;
        d.minimum = c_unsigned(r, wide);
        if (d.flags & 1) != 0 { d.maximum = c_unsigned(r, wide); }
    } else if kind == 3 {
        d.element = c_core_value(r);
        d.flags = c_byte(r);
        if d.flags > 1 { bad_tag(r, pos, "invalid global mutability ", d.flags); }
    } else { bad_tag(r, pos, "invalid core import/export desc ", kind); }
    return d;
}

fn c_alias(r: CompReader&, it: CompItem&) {
    let start = r.pos;
    it.sort = c_sort(r);
    it.tag = c_byte(r);
    if it.tag == 0 && it.sort >= 128 { fail_at(r, start, "instance export alias cannot have core sort", wtype::ErrorKind.Validation); }
    if it.tag == 1 && it.sort < 128 { fail_at(r, start, "core instance export alias must have core sort", wtype::ErrorKind.Validation); }
    if it.tag > 2 { bad_tag(r, start, "invalid alias target ", it.tag); }
    it.index = c_index(r);
    if it.tag == 2 { it.aux = c_index(r); }
    else { it.name = c_name(r); }
}

fn c_instance(r: CompReader&, c: Component&, it: CompItem&, core: bool) {
    it.tag = c_byte(r);
    if it.tag > 1 { bad_tag(r, r.pos-1, if core { "invalid core instance kind " } else { "invalid component instance kind " }, it.tag); }
    if it.tag == 0 { it.index = c_index(r); }
    let count = c_count(r);
    for i in count {
        if failed(r) { return; }
        var f = CompField { name: c_name(r, !core && it.tag == 1), .. };
        if core && it.tag == 0 {
            let kind = c_byte(r);
            if kind != 0x12 { bad_tag(r, r.pos, "expected core instance arg sort 0x12, got ", kind); }
            f.sort = CORE_INSTANCE;
        } else { f.sort = c_sort(r, core); }
        f.value = c_index(r);
        c.fields.push(f);
    }
}

fn c_results(r: CompReader&, c: Component&, it: CompItem&) {
    it.results = c.fields.len;
    let kind = c_byte(r);
    if kind == 0 {
        c.fields.push(CompField { value: c_value(r), .. });
    } else if kind == 1 {
        it.named_results = true;
        let n = c_count(r);
        for i in n {
            if failed(r) { return; }
            let name = c_name(r);
            c.fields.push(CompField { name: name, value: c_value(r), .. });
        }
    } else { bad_tag(r, r.pos, "invalid resultlist tag ", kind); }
}

fn c_type_fields(r: CompReader&, c: Component&, it: CompItem&, core: bool) {
    let tag = it.tag;
    if core {
        if tag != 0x60 { bad_tag(r, r.pos-1, "invalid core type opcode ", tag); return; }
        for side in 2 {
            if side == 1 { it.results = c.fields.len; }
            let n = c_count(r);
            for j in n {
                if failed(r) { return; }
                c.fields.push(CompField { value: c_core_value(r) as i64, .. });
            }
        }
    } else if primitive_opcode(tag) { return; }
    else if tag == 0x3f {
        it.sort = c_core_value(r);
        let option = c_byte(r);
        if option == 1 { it.index = c_index(r); }
        else if option > 1 { bad_tag(r, r.pos, "invalid resource dtor tag ", option); }
    } else if tag == 0x68 || tag == 0x69 { it.index = c_index(r); }
    else if tag == 0x70 || tag == 0x6b { c.fields.push(CompField { value: c_value(r), .. }); }
    else if tag == 0x65 || tag == 0x66 || tag == 0x6a {
        c.fields.push(CompField { value: c_optional(r), .. });
        if tag == 0x6a { c.fields.push(CompField { value: c_optional(r), .. }); }
    } else if tag == 0x40 || tag == 0x43 || (tag >= 0x6d && tag <= 0x72) {
        let n = c_count(r);
        for i in n {
            if failed(r) { return; }
            var f = CompField {};
            if tag != 0x6f { f.name = c_name(r); }
            if tag == 0x71 {
                f.value = c_optional(r);
                let opt = c_byte(r);
                if opt == 1 { f.refines = c_index(r); }
                else if opt > 1 { bad_tag(r, r.pos, "invalid variant refines tag ", opt); }
            } else if tag != 0x6d && tag != 0x6e { f.value = c_value(r); }
            c.fields.push(f);
        }
        if tag == 0x40 || tag == 0x43 { c_results(r, c, it); }
    } else { bad_tag(r, r.pos-1, "invalid component type opcode ", tag); }
}

// A type declaration may contain nested core or component type declarations.
recursive fn c_type(r: CompReader&, c: Component&, id: i64, core: bool, depth: i64) {
    if depth > r.limits.max_type_depth {
        fail_at(r, r.pos, if core { "core type nesting depth exceeded" } else { "component type nesting depth exceeded" }, wtype::ErrorKind.ResourceLimit);
        return;
    }
    var it = c.items[id];
    let tag = c_byte(r);
    it.tag = tag;
    if (core && tag == 0x50) || (!core && (tag == 0x41 || tag == 0x42)) {
        let n = c_count(r);
        for i in n {
            if failed(r) { return; }
            let pos = r.pos;
            let decl = c_byte(r);
            let child = c.items.len;
            var d = CompItem { decl: decl, first: c.fields.len, next: child+1, .. };
            if decl == 1 || (!core && decl == 0) {
                c.items.push(d);
                c_type(r, c, child, core || decl == 0, depth+1);
                continue;
            }
            if core {
                if decl == 0 || decl == 3 {
                    if decl == 0 { d.module_name = c_name(r); }
                    d.name = c_name(r);
                    d.desc = c_core_desc(r);
                } else if decl == 2 {
                    d.sort = c_sort(r, true);
                    let target = c_byte(r);
                    if target != 1 { bad_tag(r, pos, "invalid core module alias target ", target); }
                    d.index = c_index(r);
                    d.aux = c_index(r);
                } else { bad_tag(r, pos, "invalid core module decl ", decl); }
            } else if decl == 2 { c_alias(r, d); }
            else if decl == 4 || (decl == 3 && tag == 0x41) {
                d.name = c_name(r, true);
                d.desc = c_desc(r);
            } else { bad_tag(r, pos, if tag == 0x41 { "invalid component type decl " } else { "invalid instance type decl " }, decl); }
            d.end = c.fields.len;
            c.items.push(d);
        }
    } else { c_type_fields(r, c, it, core); }
    it.next = c.items.len;
    it.end = c.fields.len;
    c.items[id] = it;
}

fn canon_name(tag: u8) -> const u8[:] {
    if tag == 0 { return "canon lift"; }
    if tag == 1 { return "canon lower"; }
    if tag == 2 { return "canon resource.new"; }
    if tag == 3 { return "canon resource.drop"; }
    if tag == 4 { return "canon resource.rep"; }
    if tag == 6 { return "canon subtask.cancel"; }
    if tag == 9 { return "canon task.return"; }
    if tag == 10 { return "canon context.get"; }
    if tag == 11 { return "canon context.set"; }
    if tag == 12 { return "canon thread.yield"; }
    if tag == 14 { return "canon stream.new"; }
    if tag == 15 { return "canon stream.read"; }
    if tag == 16 { return "canon stream.write"; }
    if tag == 17 { return "canon stream.cancel-read"; }
    if tag == 18 { return "canon stream.cancel-write"; }
    if tag == 19 { return "canon stream.drop-readable"; }
    if tag == 20 { return "canon stream.drop-writable"; }
    if tag == 21 { return "canon future.new"; }
    if tag == 22 { return "canon future.read"; }
    if tag == 23 { return "canon future.write"; }
    if tag == 24 { return "canon future.cancel-read"; }
    if tag == 25 { return "canon future.cancel-write"; }
    if tag == 26 { return "canon future.drop-readable"; }
    if tag == 27 { return "canon future.drop-writable"; }
    if tag == 28 { return "canon error-context.new"; }
    if tag == 29 { return "canon error-context.debug-message"; }
    if tag == 32 { return "canon waitable-set.wait"; }
    if tag == 33 { return "canon waitable-set.poll"; }
    return "canon";
}

fn c_flag(r: CompReader&, tag: u8, legacy: bool) -> i64 {
    let b = c_byte(r);
    if b == 0 || (!legacy && b == 1) { return b as i64; }
    var msg: u8[>..] = [];
    if !legacy {
        msg.append("invalid boolean flag ");
        hex_byte(msg, b);
        format(msg, " for ", canon_name(tag), " (expected 0x00 or 0x01)");
    } else if b == 1 {
        format(msg, "legacy cancellable flag 0x01 is not supported for ", canon_name(tag), " (expected 0x00)");
    } else {
        format(msg, "expected 0x00 byte for ", canon_name(tag), ", got ");
        hex_byte(msg, b);
    }
    fail_at(r, r.pos-1, msg);
    return 0;
}

fn c_canon(r: CompReader&, c: Component&, it: CompItem&) {
    let start = r.pos;
    let tag = c_byte(r);
    it.tag = tag;
    if tag < 2 {
        let sub = c_byte(r);
        if sub != 0 { bad_tag(r, start, if tag == 0 { "expected 0x00 after canon lift opcode, got " } else { "expected 0x00 after canon lower opcode, got " }, sub); }
        it.index = c_index(r);
    } else if (tag >= 2 && tag <= 4) || (tag >= 14 && tag <= 27) {
        it.index = c_index(r);
        if tag == 17 || tag == 18 || tag == 24 || tag == 25 { it.aux = c_flag(r, tag, false); }
    } else if tag == 6 { it.aux = c_flag(r, tag, false); }
    else if tag == 9 { c_results(r, c, it); }
    else if tag == 10 || tag == 11 { it.sort = c_core_value(r); it.index = c_index(r); }
    else if tag == 12 || tag == 32 || tag == 33 {
        let _ = c_flag(r, tag, true);
        if tag != 12 { it.index = c_index(r); }
    } else if tag == 7 || tag == 8 || tag > 37 { bad_tag(r, start, "invalid canonical function opcode ", tag); }
    it.options = c.fields.len;
    if tag < 2 || tag == 9 || tag == 15 || tag == 16 || tag == 22 || tag == 23 || tag == 28 || tag == 29 {
        let n = c_count(r);
        for i in n {
            if failed(r) { return; }
            let opt = c_byte(r);
            if opt > 7 { bad_tag(r, r.pos-1, "invalid canonical option ", opt); }
            var f = CompField { sort: opt, .. };
            if opt == 3 || opt == 4 || opt == 5 || opt == 7 { f.value = c_index(r); }
            c.fields.push(f);
        }
        if tag == 0 { it.aux = c_index(r); }
    }
}

fn pool_module_error(c: const Component&) -> const u8[:] {
    for module in c.module_resources {
        if module.total_memories > 4 { return "pool max_memories_per_module exceeded"; }
        if module.total_tables > 4 { return "pool max_tables_per_module exceeded"; }
    }
    return "";
}
