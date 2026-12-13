namespace wconf;

import std;
import binary;
import conformance.sexpr;

// Pure-Goose WAT -> WebAssembly binary encoder

fn write_uleb32(out: u8[>..]&, val: u32) {
    var v = val;
    while true {
        var b = (v & 0x7F) as! u8;
        v >>= 7;
        if v != 0 { b |= 0x80; }
        out.push(b);
        if v == 0 { break; }
    }
}

fn write_uleb64(out: u8[>..]&, val: u64) {
    var v = val;
    while true {
        var b = (v & 0x7F) as! u8;
        v >>= 7;
        if v != 0 { b |= 0x80; }
        out.push(b);
        if v == 0 { break; }
    }
}

fn write_sleb64(out: u8[>..]&, val: i64) {
    var v = val;
    while true {
        var b = (v & 0x7F) as! u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        if !done { b |= 0x80; }
        out.push(b);
        if done { break; }
    }
}

fn write_section(out: u8[>..]&, id: u8, payload: const u8[:]) {
    if payload.len == 0 { return; }
    out.push(id);
    write_uleb32(out, payload.len as u32);
    out.append(payload);
}

fn write_name(out: u8[>..]&, s: const u8[:]) {
    write_uleb32(out, s.len as u32);
    out.append(s);
}

fn parse_wat_i64(s: const u8[:]) -> i64, bool {
    var clean: u8[>..] = [];
    for b in s { if b != '_' { clean.push(b); } }
    if clean.len == 0 { return 0, false; }
    var neg = false;
    var start: i64 = 0;
    if clean[0] == '-' { neg = true; start = 1; }
    else if clean[0] == '+' { start = 1; }
    if start + 2 <= clean.len && clean[start] == '0' && (clean[start + 1] == 'x' || clean[start + 1] == 'X') {
        var v: u64 = 0;
        for i in start + 2..clean.len {
            let d = hex_nibble(clean[i]);
            if d < 0 { return 0, false; }
            v = (v << 4) | (d as u64);
        }
        return if neg { ((0 as u64) - v) as! i64 } else { v as! i64 }, true;
    }
    if neg {
        let u, ok = parse_uint(clean[start..]);
        if !ok { return 0, false; }
        return ((0 as u64) - u) as! i64, true;
    }
    let u, ok = parse_uint(clean[start..]);
    if !ok { return 0, false; }
    return u as! i64, true;
}

fn parse_wat_f64_bits(s: const u8[:]) -> u64, bool {
    if s == "nan" || s == "+nan" || s == "nan:canonical" || s == "nan:arithmetic" { return 0x7FF8000000000000, true; }
    if s == "-nan" { return 0xFFF8000000000000, true; }
    if s == "inf" || s == "+inf" { return 0x7FF0000000000000, true; }
    if s == "-inf" { return 0xFFF0000000000000, true; }
    let v, ok = parse_flt(s);
    if !ok { return 0, false; }
    return binary::bits_of_f64(v), true;
}

fn parse_wat_f32_bits(s: const u8[:]) -> u32, bool {
    if s == "nan" || s == "+nan" || s == "nan:canonical" || s == "nan:arithmetic" { return 0x7FC00000, true; }
    if s == "-nan" { return 0xFFC00000, true; }
    if s == "inf" || s == "+inf" { return 0x7F800000, true; }
    if s == "-inf" { return 0xFF800000, true; }
    let v, ok = parse_flt(s);
    if !ok { return 0, false; }
    return binary::bits_of_f32(v as! f32), true;
}

fn encode_valtype_atom(s: const u8[:]) -> u8, bool {
    if s == "i32" { return 0x7F, true; }
    if s == "i64" { return 0x7E, true; }
    if s == "f32" { return 0x7D, true; }
    if s == "f64" { return 0x7C, true; }
    if s == "v128" { return 0x7B, true; }
    if s == "funcref" { return 0x70, true; }
    if s == "externref" { return 0x6F, true; }
    if s == "anyref" { return 0x6E, true; }
    if s == "eqref" { return 0x6D, true; }
    if s == "i31ref" { return 0x6C, true; }
    if s == "structref" { return 0x6B, true; }
    if s == "arrayref" { return 0x6A, true; }
    if s == "exnref" { return 0x69, true; }
    return 0, false;
}

struct NameEntry {
    name_start: i64 = 0,
    name_len: i64 = 0,
    idx: u32 = 0,
}

struct WatTypeRec {
    params_start: i64 = 0,
    params_len: i64 = 0,
    results_start: i64 = 0,
    results_len: i64 = 0,
}

struct WatExportRec {
    name_start: i64 = 0,
    name_len: i64 = 0,
    kind: u8 = 0,
    idx: u32 = 0,
}

root struct WatBuilder {
    names: u8[>..] = [],
    type_names: NameEntry[>..] = [],
    func_names: NameEntry[>..] = [],
    global_names: NameEntry[>..] = [],
    mem_names: NameEntry[>..] = [],
    table_names: NameEntry[>..] = [],
    tag_names: NameEntry[>..] = [],

    types: WatTypeRec[>..] = [],
    type_vts: u8[>..] = [],

    import_bytes: u8[>..] = [],
    import_count: u32 = 0,
    imported_funcs: u32 = 0,
    imported_tables: u32 = 0,
    imported_mems: u32 = 0,
    imported_globals: u32 = 0,
    imported_tags: u32 = 0,

    func_type_indices: u32[>..] = [],
    func_nodes: i64[>..] = [],

    table_bytes: u8[>..] = [],
    table_count: u32 = 0,

    mem_bytes: u8[>..] = [],
    mem_count: u32 = 0,
    mem0_is64: bool = false,

    tag_bytes: u8[>..] = [],
    tag_count: u32 = 0,

    global_bytes: u8[>..] = [],
    global_count: u32 = 0,

    exports: WatExportRec[>..] = [],
    has_start: bool = false,
    start_idx: u32 = 0,

    elem_bytes: u8[>..] = [],
    elem_count: u32 = 0,

    data_bytes: u8[>..] = [],
    data_count: u32 = 0,
}

fn wb_add_name(wb: WatBuilder&, list: NameEntry[>..]&, name: const u8[:], idx: u32) {
    let st = wb.names.len;
    wb.names.append(name);
    list.push(NameEntry { name_start: st, name_len: name.len, idx: idx });
}

fn wb_find_name(wb: const WatBuilder&, list: const NameEntry[:], s: const u8[:]) -> u32, bool {
    if s.len > 0 && s[0] == '$' {
        for e in list {
            if wb.names[e.name_start..e.name_start + e.name_len] == s {
                return e.idx, true;
            }
        }
        return 0, false;
    }
    let v, ok = parse_wat_i64(s);
    if !ok || v < 0 { return 0, false; }
    return v as u32, true;
}

fn wb_intern_func_type(wb: WatBuilder&, params: const u8[:], results: const u8[:]) -> u32 {
    for i in wb.types.len {
        let t = wb.types[i];
        if t.params_len == params.len && t.results_len == results.len {
            if wb.type_vts[t.params_start..t.params_start + t.params_len] == params
                && wb.type_vts[t.results_start..t.results_start + t.results_len] == results {
                return i as u32;
            }
        }
    }
    let tidx = wb.types.len as u32;
    let ps = wb.type_vts.len;
    wb.type_vts.append(params);
    let rs = wb.type_vts.len;
    wb.type_vts.append(results);
    wb.types.push(WatTypeRec { params_start: ps, params_len: params.len, results_start: rs, results_len: results.len });
    return tidx;
}

fn wb_add_export(wb: WatBuilder&, name: const u8[:], kind: u8, idx: u32) {
    let st = wb.names.len;
    wb.names.append(name);
    wb.exports.push(WatExportRec { name_start: st, name_len: name.len, kind: kind, idx: idx });
}

fn lookup_simple_opcode(op: const u8[:]) -> u16, bool {
    if op == "unreachable" { return 0x00, true; }
    if op == "nop" { return 0x01, true; }
    if op == "return" { return 0x0F, true; }
    if op == "drop" { return 0x1A, true; }
    if op == "select" { return 0x1B, true; }
    if op == "i32.eqz" { return 0x45, true; }
    if op == "i32.eq" { return 0x46, true; }
    if op == "i32.ne" { return 0x47, true; }
    if op == "i32.lt_s" { return 0x48, true; }
    if op == "i32.lt_u" { return 0x49, true; }
    if op == "i32.gt_s" { return 0x4A, true; }
    if op == "i32.gt_u" { return 0x4B, true; }
    if op == "i32.le_s" { return 0x4C, true; }
    if op == "i32.le_u" { return 0x4D, true; }
    if op == "i32.ge_s" { return 0x4E, true; }
    if op == "i32.ge_u" { return 0x4F, true; }
    if op == "i64.eqz" { return 0x50, true; }
    if op == "i64.eq" { return 0x51, true; }
    if op == "i64.ne" { return 0x52, true; }
    if op == "i64.lt_s" { return 0x53, true; }
    if op == "i64.lt_u" { return 0x54, true; }
    if op == "i64.gt_s" { return 0x55, true; }
    if op == "i64.gt_u" { return 0x56, true; }
    if op == "i64.le_s" { return 0x57, true; }
    if op == "i64.le_u" { return 0x58, true; }
    if op == "i64.ge_s" { return 0x59, true; }
    if op == "i64.ge_u" { return 0x5A, true; }
    if op == "f32.eq" { return 0x5B, true; }
    if op == "f32.ne" { return 0x5C, true; }
    if op == "f32.lt" { return 0x5D, true; }
    if op == "f32.gt" { return 0x5E, true; }
    if op == "f32.le" { return 0x5F, true; }
    if op == "f32.ge" { return 0x60, true; }
    if op == "f64.eq" { return 0x61, true; }
    if op == "f64.ne" { return 0x62, true; }
    if op == "f64.lt" { return 0x63, true; }
    if op == "f64.gt" { return 0x64, true; }
    if op == "f64.le" { return 0x65, true; }
    if op == "f64.ge" { return 0x66, true; }
    if op == "i32.clz" { return 0x67, true; }
    if op == "i32.ctz" { return 0x68, true; }
    if op == "i32.popcnt" { return 0x69, true; }
    if op == "i32.add" { return 0x6A, true; }
    if op == "i32.sub" { return 0x6B, true; }
    if op == "i32.mul" { return 0x6C, true; }
    if op == "i32.div_s" { return 0x6D, true; }
    if op == "i32.div_u" { return 0x6E, true; }
    if op == "i32.rem_s" { return 0x6F, true; }
    if op == "i32.rem_u" { return 0x70, true; }
    if op == "i32.and" { return 0x71, true; }
    if op == "i32.or" { return 0x72, true; }
    if op == "i32.xor" { return 0x73, true; }
    if op == "i32.shl" { return 0x74, true; }
    if op == "i32.shr_s" { return 0x75, true; }
    if op == "i32.shr_u" { return 0x76, true; }
    if op == "i32.rotl" { return 0x77, true; }
    if op == "i32.rotr" { return 0x78, true; }
    if op == "i64.clz" { return 0x79, true; }
    if op == "i64.ctz" { return 0x7A, true; }
    if op == "i64.popcnt" { return 0x7B, true; }
    if op == "i64.add" { return 0x7C, true; }
    if op == "i64.sub" { return 0x7D, true; }
    if op == "i64.mul" { return 0x7E, true; }
    if op == "i64.div_s" { return 0x7F, true; }
    if op == "i64.div_u" { return 0x80, true; }
    if op == "i64.rem_s" { return 0x81, true; }
    if op == "i64.rem_u" { return 0x82, true; }
    if op == "i64.and" { return 0x83, true; }
    if op == "i64.or" { return 0x84, true; }
    if op == "i64.xor" { return 0x85, true; }
    if op == "i64.shl" { return 0x86, true; }
    if op == "i64.shr_s" { return 0x87, true; }
    if op == "i64.shr_u" { return 0x88, true; }
    if op == "i64.rotl" { return 0x89, true; }
    if op == "i64.rotr" { return 0x8A, true; }
    if op == "f32.abs" { return 0x8B, true; }
    if op == "f32.neg" { return 0x8C, true; }
    if op == "f32.ceil" { return 0x8D, true; }
    if op == "f32.floor" { return 0x8E, true; }
    if op == "f32.trunc" { return 0x8F, true; }
    if op == "f32.nearest" { return 0x90, true; }
    if op == "f32.sqrt" { return 0x91, true; }
    if op == "f32.add" { return 0x92, true; }
    if op == "f32.sub" { return 0x93, true; }
    if op == "f32.mul" { return 0x94, true; }
    if op == "f32.div" { return 0x95, true; }
    if op == "f32.min" { return 0x96, true; }
    if op == "f32.max" { return 0x97, true; }
    if op == "f32.copysign" { return 0x98, true; }
    if op == "f64.abs" { return 0x99, true; }
    if op == "f64.neg" { return 0x9A, true; }
    if op == "f64.ceil" { return 0x9B, true; }
    if op == "f64.floor" { return 0x9C, true; }
    if op == "f64.trunc" { return 0x9D, true; }
    if op == "f64.nearest" { return 0x9E, true; }
    if op == "f64.sqrt" { return 0x9F, true; }
    if op == "f64.add" { return 0xA0, true; }
    if op == "f64.sub" { return 0xA1, true; }
    if op == "f64.mul" { return 0xA2, true; }
    if op == "f64.div" { return 0xA3, true; }
    if op == "f64.min" { return 0xA4, true; }
    if op == "f64.max" { return 0xA5, true; }
    if op == "f64.copysign" { return 0xA6, true; }
    if op == "i32.wrap_i64" { return 0xA7, true; }
    if op == "i32.trunc_f32_s" { return 0xA8, true; }
    if op == "i32.trunc_f32_u" { return 0xA9, true; }
    if op == "i32.trunc_f64_s" { return 0xAA, true; }
    if op == "i32.trunc_f64_u" { return 0xAB, true; }
    if op == "i64.extend_i32_s" { return 0xAC, true; }
    if op == "i64.extend_i32_u" { return 0xAD, true; }
    if op == "i64.trunc_f32_s" { return 0xAE, true; }
    if op == "i64.trunc_f32_u" { return 0xAF, true; }
    if op == "i64.trunc_f64_s" { return 0xB0, true; }
    if op == "i64.trunc_f64_u" { return 0xB1, true; }
    if op == "f32.convert_i32_s" { return 0xB2, true; }
    if op == "f32.convert_i32_u" { return 0xB3, true; }
    if op == "f32.convert_i64_s" { return 0xB4, true; }
    if op == "f32.convert_i64_u" { return 0xB5, true; }
    if op == "f32.demote_f64" { return 0xB6, true; }
    if op == "f64.convert_i32_s" { return 0xB7, true; }
    if op == "f64.convert_i32_u" { return 0xB8, true; }
    if op == "f64.convert_i64_s" { return 0xB9, true; }
    if op == "f64.convert_i64_u" { return 0xBA, true; }
    if op == "f64.promote_f32" { return 0xBB, true; }
    if op == "i32.reinterpret_f32" { return 0xBC, true; }
    if op == "i64.reinterpret_f64" { return 0xBD, true; }
    if op == "f32.reinterpret_i32" { return 0xBE, true; }
    if op == "f64.reinterpret_i64" { return 0xBF, true; }
    if op == "i32.extend8_s" { return 0xC0, true; }
    if op == "i32.extend16_s" { return 0xC1, true; }
    if op == "i64.extend8_s" { return 0xC2, true; }
    if op == "i64.extend16_s" { return 0xC3, true; }
    if op == "i64.extend32_s" { return 0xC4, true; }
    if op == "ref.is_null" { return 0xD1, true; }
    if op == "ref.eq" { return 0xD3, true; }
    if op == "ref.as_non_null" { return 0xD4, true; }
    if op == "throw_ref" { return 0x0A, true; }
    if op == "i32.trunc_sat_f32_s" { return 0xFC00, true; }
    if op == "i32.trunc_sat_f32_u" { return 0xFC01, true; }
    if op == "i32.trunc_sat_f64_s" { return 0xFC02, true; }
    if op == "i32.trunc_sat_f64_u" { return 0xFC03, true; }
    if op == "i64.trunc_sat_f32_s" { return 0xFC04, true; }
    if op == "i64.trunc_sat_f32_u" { return 0xFC05, true; }
    if op == "i64.trunc_sat_f64_s" { return 0xFC06, true; }
    if op == "i64.trunc_sat_f64_u" { return 0xFC07, true; }
    if op == "i64.add128" { return 0xFC13, true; }
    if op == "i64.sub128" { return 0xFC14, true; }
    if op == "i64.mul_wide_s" { return 0xFC15, true; }
    if op == "i64.mul_wide_u" { return 0xFC16, true; }
    if op == "i32x4.add" { return 0xFDAE, true; }
    if op == "i32x4.sub" { return 0xFDB1, true; }
    if op == "i32x4.mul" { return 0xFDB5, true; }
    if op == "i32x4.splat" { return 0xFD11, true; }
    if op == "i64x2.add" { return 0xFDCE, true; }
    if op == "f32x4.add" { return 0xFDE4, true; }
    if op == "f64x2.add" { return 0xFDF0, true; }
    if op == "v128.and" { return 0xFD4E, true; }
    if op == "v128.or" { return 0xFD50, true; }
    if op == "v128.xor" { return 0xFD51, true; }
    if op == "v128.not" { return 0xFD4D, true; }
    return 0, false;
}

fn lookup_mem_opcode(op: const u8[:]) -> u8, u32, bool {
    if op == "i32.load" { return 0x28, 2, true; }
    if op == "i64.load" { return 0x29, 3, true; }
    if op == "f32.load" { return 0x2A, 2, true; }
    if op == "f64.load" { return 0x2B, 3, true; }
    if op == "i32.load8_s" { return 0x2C, 0, true; }
    if op == "i32.load8_u" { return 0x2D, 0, true; }
    if op == "i32.load16_s" { return 0x2E, 1, true; }
    if op == "i32.load16_u" { return 0x2F, 1, true; }
    if op == "i64.load8_s" { return 0x30, 0, true; }
    if op == "i64.load8_u" { return 0x31, 0, true; }
    if op == "i64.load16_s" { return 0x32, 1, true; }
    if op == "i64.load16_u" { return 0x33, 1, true; }
    if op == "i64.load32_s" { return 0x34, 2, true; }
    if op == "i64.load32_u" { return 0x35, 2, true; }
    if op == "i32.store" { return 0x36, 2, true; }
    if op == "i64.store" { return 0x37, 3, true; }
    if op == "f32.store" { return 0x38, 2, true; }
    if op == "f64.store" { return 0x39, 3, true; }
    if op == "i32.store8" { return 0x3A, 0, true; }
    if op == "i32.store16" { return 0x3B, 1, true; }
    if op == "i64.store8" { return 0x3C, 0, true; }
    if op == "i64.store16" { return 0x3D, 1, true; }
    if op == "i64.store32" { return 0x3E, 2, true; }
    return 0, 0, false;
}

fn find_local_idx(names: const u8[:], entries: const NameEntry[:], s: const u8[:]) -> u32, bool {
    if s.len > 0 && s[0] == '$' {
        for e in entries {
            if names[e.name_start..e.name_start + e.name_len] == s { return e.idx, true; }
        }
        return 0, false;
    }
    let v, ok = parse_wat_i64(s);
    if !ok || v < 0 { return 0, false; }
    return v as u32, true;
}

fn find_label_depth(lbl_names: const u8[:], lbl_starts: const i64[:], lbl_lens: const i64[:], s: const u8[:]) -> u32, bool {
    if s.len > 0 && s[0] == '$' {
        var i = lbl_starts.len - 1;
        var depth: u32 = 0;
        while i >= 0 {
            if lbl_lens[i] > 0 && lbl_names[lbl_starts[i]..lbl_starts[i] + lbl_lens[i]] == s {
                return depth, true;
            }
            depth += 1;
            i -= 1;
        }
        return 0, false;
    }
    let v, ok = parse_wat_i64(s);
    if !ok || v < 0 { return 0, false; }
    return v as u32, true;
}

fn emit_opcode_u16(out: u8[>..]&, op: u16) {
    if op <= 0xFF {
        out.push(op as! u8);
    } else {
        out.push((op >> 8) as! u8);
        write_uleb32(out, op & 0xFF);
    }
}

recursive fn encode_wat_instr_seq(
    doc: const SExprDoc&,
    wb: const WatBuilder&,
    first_node: i64,
    loc_names: const u8[:],
    loc_entries: const NameEntry[:],
    lbl_names: u8[>..]&,
    lbl_starts: i64[>..<]&,
    lbl_lens: i64[>..<]&,
    out: u8[>..]&,
) -> bool {
    var cur = first_node;
    while cur >= 0 {
        let node = doc.nodes[cur];
        if node.kind == SNodeKind.List {
            // Folded instruction: (op [imms] [operands...])
            let head = node.first_child;
            if head < 0 { cur = node.next_sibling; continue; }
            let op = snode_text(doc, head);
            if op == "block" || op == "loop" {
                out.push(if op == "block" { 0x02 } else { 0x03 });
                var arg = doc.nodes[head].next_sibling;
                let ls = lbl_names.len;
                var ll: i64 = 0;
                if arg >= 0 && doc.nodes[arg].kind == SNodeKind.Atom && snode_text(doc, arg).len > 0 && snode_text(doc, arg)[0] == '$' {
                    let ln = snode_text(doc, arg);
                    lbl_names.append(ln);
                    ll = ln.len;
                    arg = doc.nodes[arg].next_sibling;
                }
                var bt: u8 = 0x40;
                if arg >= 0 && snode_head_atom(doc, arg, "result") {
                    let rc = doc.nodes[arg].first_child;
                    let r1 = doc.nodes[rc].next_sibling;
                    if r1 >= 0 {
                        let vt, ok = encode_valtype_atom(snode_text(doc, r1));
                        if ok { bt = vt; }
                    }
                    arg = doc.nodes[arg].next_sibling;
                }
                out.push(bt);
                lbl_starts.push(ls);
                lbl_lens.push(ll);
                let ok = encode_wat_instr_seq(doc, wb, arg, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
                let _ = lbl_starts.pop();
                let _ = lbl_lens.pop();
                if !ok { return false; }
                out.push(0x0B);
            } else if op == "if" {
                // Folded if: (if (result T)? cond (then ...) (else ...)?)
                var arg = doc.nodes[head].next_sibling;
                let ls = lbl_names.len;
                var ll: i64 = 0;
                if arg >= 0 && doc.nodes[arg].kind == SNodeKind.Atom && snode_text(doc, arg).len > 0 && snode_text(doc, arg)[0] == '$' {
                    let ln = snode_text(doc, arg);
                    lbl_names.append(ln);
                    ll = ln.len;
                    arg = doc.nodes[arg].next_sibling;
                }
                var bt: u8 = 0x40;
                if arg >= 0 && snode_head_atom(doc, arg, "result") {
                    let r1 = doc.nodes[doc.nodes[arg].first_child].next_sibling;
                    if r1 >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, r1)); if ok { bt = vt; } }
                    arg = doc.nodes[arg].next_sibling;
                }
                var then_node: i64 = -1;
                var else_node: i64 = -1;
                // Emit condition expressions before (then ...)
                while arg >= 0 {
                    if snode_head_atom(doc, arg, "then") { then_node = arg; }
                    else if snode_head_atom(doc, arg, "else") { else_node = arg; }
                    else {
                        let saved_next = doc.nodes[arg].next_sibling;
                        // Encode single folded operand by passing a tiny list? Simpler: encode single folded node
                        let ok = encode_single_folded(doc, wb, arg, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
                        if !ok { return false; }
                        let _ = saved_next;
                    }
                    arg = doc.nodes[arg].next_sibling;
                }
                out.push(0x04);
                out.push(bt);
                lbl_starts.push(ls);
                lbl_lens.push(ll);
                if then_node >= 0 {
                    let th_body = doc.nodes[doc.nodes[then_node].first_child].next_sibling;
                    if !encode_wat_instr_seq(doc, wb, th_body, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out) { return false; }
                }
                if else_node >= 0 {
                    out.push(0x05);
                    let el_body = doc.nodes[doc.nodes[else_node].first_child].next_sibling;
                    if !encode_wat_instr_seq(doc, wb, el_body, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out) { return false; }
                }
                let _ = lbl_starts.pop();
                let _ = lbl_lens.pop();
                out.push(0x0B);
            } else {
                // General folded op: emit any nested List children (operands) first, then op + atom immediates
                if !encode_single_folded(doc, wb, cur, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out) {
                    return false;
                }
            }
            cur = node.next_sibling;
            continue;
        }
        // Flat instruction atom
        let op = snode_text(doc, cur);
        cur = node.next_sibling;
        let next_cur, ok = encode_flat_op(doc, wb, op, cur, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
        if !ok { return false; }
        cur = next_cur;
    }
    return true;
}

recursive fn encode_single_folded(
    doc: const SExprDoc&,
    wb: const WatBuilder&,
    list_node: i64,
    loc_names: const u8[:],
    loc_entries: const NameEntry[:],
    lbl_names: u8[>..]&,
    lbl_starts: i64[>..<]&,
    lbl_lens: i64[>..<]&,
    out: u8[>..]&,
) -> bool {
    let head = doc.nodes[list_node].first_child;
    if head < 0 { return true; }
    let op = snode_text(doc, head);
    // First emit all child List operands
    var c = doc.nodes[head].next_sibling;
    var first_list: i64 = -1;
    while c >= 0 {
        if doc.nodes[c].kind == SNodeKind.List {
            if first_list < 0 { first_list = c; }
            if !encode_single_folded(doc, wb, c, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out) {
                return false;
            }
        }
        c = doc.nodes[c].next_sibling;
    }
    let imm_start = doc.nodes[head].next_sibling;
    let _, ok = encode_flat_op(doc, wb, op, imm_start, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
    return ok;
}

recursive fn encode_flat_op(
    doc: const SExprDoc&,
    wb: const WatBuilder&,
    op: const u8[:],
    arg: i64,
    loc_names: const u8[:],
    loc_entries: const NameEntry[:],
    lbl_names: u8[>..]&,
    lbl_starts: i64[>..<]&,
    lbl_lens: i64[>..<]&,
    out: u8[>..]&,
) -> i64, bool {
    var cur = arg;
    let sop, is_simple = lookup_simple_opcode(op);
    if is_simple {
        emit_opcode_u16(out, sop);
        return cur, true;
    }
    if op == "block" || op == "loop" || op == "if" {
        out.push(if op == "block" { 0x02 } else if op == "loop" { 0x03 } else { 0x04 });
        let ls = lbl_names.len;
        var ll: i64 = 0;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && snode_text(doc, cur).len > 0 && snode_text(doc, cur)[0] == '$' {
            let ln = snode_text(doc, cur);
            lbl_names.append(ln);
            ll = ln.len;
            cur = doc.nodes[cur].next_sibling;
        }
        var bt: u8 = 0x40;
        if cur >= 0 && snode_head_atom(doc, cur, "result") {
            let r1 = doc.nodes[doc.nodes[cur].first_child].next_sibling;
            if r1 >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, r1)); if ok { bt = vt; } }
            cur = doc.nodes[cur].next_sibling;
        }
        out.push(bt);
        lbl_starts.push(ls);
        lbl_lens.push(ll);
        return cur, true;
    }
    if op == "else" { out.push(0x05); return cur, true; }
    if op == "end" {
        out.push(0x0B);
        if lbl_starts.len > 0 { let _ = lbl_starts.pop(); let _ = lbl_lens.pop(); }
        return cur, true;
    }
    if op == "i32.const" {
        if cur < 0 { return cur, false; }
        let v, ok = parse_wat_i64(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x41);
        write_sleb64(out, (v as! i32));
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "i64.const" {
        if cur < 0 { return cur, false; }
        let v, ok = parse_wat_i64(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x42);
        write_sleb64(out, v);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "f32.const" {
        if cur < 0 { return cur, false; }
        let b, ok = parse_wat_f32_bits(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x43);
        binary::write_u32le(out, b);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "f64.const" {
        if cur < 0 { return cur, false; }
        let b, ok = parse_wat_f64_bits(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x44);
        binary::write_u64le(out, b);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "local.get" || op == "local.set" || op == "local.tee" {
        if cur < 0 { return cur, false; }
        let idx, ok = find_local_idx(loc_names, loc_entries, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "local.get" { 0x20 } else if op == "local.set" { 0x21 } else { 0x22 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "global.get" || op == "global.set" {
        if cur < 0 { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.global_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "global.get" { 0x23 } else { 0x24 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "call" || op == "return_call" || op == "ref.func" {
        if cur < 0 { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.func_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "call" { 0x10 } else if op == "return_call" { 0x12 } else { 0xD2 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "br" || op == "br_if" {
        if cur < 0 { return cur, false; }
        let d, ok = find_label_depth(lbl_names, lbl_starts, lbl_lens, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "br" { 0x0C } else { 0x0D });
        write_uleb32(out, d);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "br_table" {
        var targets: u32[>..] = [];
        while cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let d, ok = find_label_depth(lbl_names, lbl_starts, lbl_lens, snode_text(doc, cur));
            if !ok { break; }
            targets.push(d);
            cur = doc.nodes[cur].next_sibling;
        }
        if targets.len == 0 { return cur, false; }
        out.push(0x0E);
        write_uleb32(out, (targets.len - 1) as u32);
        for t in targets { write_uleb32(out, t); }
        return cur, true;
    }
    if op == "throw" {
        if cur < 0 { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.tag_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x08);
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "memory.size" || op == "memory.grow" {
        out.push(if op == "memory.size" { 0x3F } else { 0x40 });
        out.push(0);
        return cur, true;
    }
    if op == "memory.fill" { out.push(0xFC); write_uleb32(out, 11); out.push(0); return cur, true; }
    if op == "memory.copy" { out.push(0xFC); write_uleb32(out, 10); out.push(0); out.push(0); return cur, true; }
    if op == "table.size" || op == "table.grow" || op == "table.fill" || op == "table.get" || op == "table.set" {
        var tidx: u32 = 0;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let t, ok = wb_find_name(wb, wb.table_names, snode_text(doc, cur));
            if ok { tidx = t; cur = doc.nodes[cur].next_sibling; }
        }
        if op == "table.get" { out.push(0x25); write_uleb32(out, tidx); }
        else if op == "table.set" { out.push(0x26); write_uleb32(out, tidx); }
        else if op == "table.grow" { out.push(0xFC); write_uleb32(out, 15); write_uleb32(out, tidx); }
        else if op == "table.size" { out.push(0xFC); write_uleb32(out, 16); write_uleb32(out, tidx); }
        else { out.push(0xFC); write_uleb32(out, 17); write_uleb32(out, tidx); }
        return cur, true;
    }
    if op == "ref.null" {
        out.push(0xD0);
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let ht = snode_text(doc, cur);
            if ht == "extern" { out.push(0x6F); }
            else if ht == "any" { out.push(0x6E); }
            else { out.push(0x70); }
            cur = doc.nodes[cur].next_sibling;
        } else {
            out.push(0x70);
        }
        return cur, true;
    }
    // Memory load/store with optional offset=N align=N
    let mop, nat_align, is_mem = lookup_mem_opcode(op);
    if is_mem {
        var align: u32 = nat_align;
        var offset: u64 = 0;
        while cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let tok = snode_text(doc, cur);
            if starts_with(tok, "offset=") {
                let v, ok = parse_wat_i64(tok[7..]);
                if ok { offset = v as! u64; }
                cur = doc.nodes[cur].next_sibling;
            } else if starts_with(tok, "align=") {
                let v, ok = parse_wat_i64(tok[6..]);
                if ok && v > 0 {
                    var lg: u32 = 0;
                    var p: i64 = 1;
                    while p < v { p <<= 1; lg += 1; }
                    align = lg;
                }
                cur = doc.nodes[cur].next_sibling;
            } else {
                break;
            }
        }
        out.push(mop);
        write_uleb32(out, align);
        if wb.mem0_is64 { write_uleb64(out, offset); } else { write_uleb32(out, offset as! u32); }
        return cur, true;
    }
    return cur, false;
}

fn encode_wat_module_node_inner(doc: const SExprDoc&, mod_node: i64, out: u8[>..]&, err: u8[>..]&) -> bool {
    if !snode_head_atom(doc, mod_node, "module") {
        err.append("expected (module ...)");
        return false;
    }
    var cur = doc.nodes[doc.nodes[mod_node].first_child].next_sibling;
    // Skip optional module $id
    if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && snode_text(doc, cur).len > 0 && snode_text(doc, cur)[0] == '$' {
        cur = doc.nodes[cur].next_sibling;
    }
    // Support `(module binary "...")`
    if cur >= 0 && snode_is_atom(doc, cur, "binary") {
        var s = doc.nodes[cur].next_sibling;
        while s >= 0 {
            if doc.nodes[s].kind == SNodeKind.Str {
                out.append(snode_text(doc, s));
            }
            s = doc.nodes[s].next_sibling;
        }
        return true;
    }
    // Support `(module quote "...")` (parsed by caller in encode_wat_module_node)
    if cur >= 0 && snode_is_atom(doc, cur, "quote") {
        err.append("nested module quote unsupported");
        return false;
    }

    var wb = WatBuilder {};
    var def_func_idx: u32 = 0;

    // Pass 1: types, imports, and declarations
    var c = cur;
    while c >= 0 {
        if doc.nodes[c].kind == SNodeKind.List {
            if snode_head_atom(doc, c, "type") {
                var a = doc.nodes[doc.nodes[c].first_child].next_sibling;
                var tname_node: i64 = -1;
                if a >= 0 && doc.nodes[a].kind == SNodeKind.Atom && snode_text(doc, a).len > 0 && snode_text(doc, a)[0] == '$' {
                    tname_node = a;
                    a = doc.nodes[a].next_sibling;
                }
                if a >= 0 && snode_head_atom(doc, a, "func") {
                    var params: u8[>..] = [];
                    var results: u8[>..] = [];
                    var fc = doc.nodes[doc.nodes[a].first_child].next_sibling;
                    while fc >= 0 {
                        if snode_head_atom(doc, fc, "param") {
                            var pc = doc.nodes[doc.nodes[fc].first_child].next_sibling;
                            while pc >= 0 {
                                let t = snode_text(doc, pc);
                                if t.len > 0 && t[0] != '$' { let vt, ok = encode_valtype_atom(t); if ok { params.push(vt); } }
                                pc = doc.nodes[pc].next_sibling;
                            }
                        } else if snode_head_atom(doc, fc, "result") {
                            var rc = doc.nodes[doc.nodes[fc].first_child].next_sibling;
                            while rc >= 0 {
                                let vt, ok = encode_valtype_atom(snode_text(doc, rc));
                                if ok { results.push(vt); }
                                rc = doc.nodes[rc].next_sibling;
                            }
                        }
                        fc = doc.nodes[fc].next_sibling;
                    }
                    let tidx = wb.types.len as u32;
                    let ps = wb.type_vts.len; wb.type_vts.append(params);
                    let rs = wb.type_vts.len; wb.type_vts.append(results);
                    wb.types.push(WatTypeRec { params_start: ps, params_len: params.len, results_start: rs, results_len: results.len });
                    if tname_node >= 0 { wb_add_name(wb, wb.type_names, snode_text(doc, tname_node), tidx); }
                }
            } else if snode_head_atom(doc, c, "import") {
                let mnode = doc.nodes[doc.nodes[c].first_child].next_sibling;
                let nnode = if mnode >= 0 { doc.nodes[mnode].next_sibling } else { -1 };
                let dnode = if nnode >= 0 { doc.nodes[nnode].next_sibling } else { -1 };
                if mnode >= 0 && nnode >= 0 && dnode >= 0 {
                    write_name(wb.import_bytes, snode_text(doc, mnode));
                    write_name(wb.import_bytes, snode_text(doc, nnode));
                    wb.import_count += 1;
                    if snode_head_atom(doc, dnode, "func") {
                        var fa = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
                        if fa >= 0 && doc.nodes[fa].kind == SNodeKind.Atom && snode_text(doc, fa).len > 0 && snode_text(doc, fa)[0] == '$' {
                            wb_add_name(wb, wb.func_names, snode_text(doc, fa), wb.imported_funcs);
                            fa = doc.nodes[fa].next_sibling;
                        }
                        var params: u8[>..] = [];
                        var results: u8[>..] = [];
                        var has_type_ref = false;
                        var tidx: u32 = 0;
                        while fa >= 0 {
                            if snode_head_atom(doc, fa, "type") {
                                let tn = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                                if tn >= 0 { let t, ok = wb_find_name(wb, wb.type_names, snode_text(doc, tn)); if ok { tidx = t; has_type_ref = true; } }
                            } else if snode_head_atom(doc, fa, "param") {
                                var pc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                                while pc >= 0 { let t = snode_text(doc, pc); if t.len > 0 && t[0] != '$' { let vt, ok = encode_valtype_atom(t); if ok { params.push(vt); } } pc = doc.nodes[pc].next_sibling; }
                            } else if snode_head_atom(doc, fa, "result") {
                                var rc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                                while rc >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, rc)); if ok { results.push(vt); } rc = doc.nodes[rc].next_sibling; }
                            }
                            fa = doc.nodes[fa].next_sibling;
                        }
                        if !has_type_ref { tidx = wb_intern_func_type(wb, params, results); }
                        wb.import_bytes.push(0x00);
                        write_uleb32(wb.import_bytes, tidx);
                        wb.imported_funcs += 1;
                    } else if snode_head_atom(doc, dnode, "memory") {
                        var ma = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
                        if ma >= 0 && doc.nodes[ma].kind == SNodeKind.Atom && snode_text(doc, ma)[0] == '$' {
                            wb_add_name(wb, wb.mem_names, snode_text(doc, ma), wb.imported_mems);
                            ma = doc.nodes[ma].next_sibling;
                        }
                        var is64 = false;
                        if ma >= 0 && snode_is_atom(doc, ma, "i64") { is64 = true; wb.mem0_is64 = true; ma = doc.nodes[ma].next_sibling; }
                        else if ma >= 0 && snode_is_atom(doc, ma, "i32") { ma = doc.nodes[ma].next_sibling; }
                        var min_p: u64 = 0; var has_max = false; var max_p: u64 = 0; var shared = false;
                        if ma >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ma)); if ok { min_p = v as! u64; ma = doc.nodes[ma].next_sibling; } }
                        if ma >= 0 && doc.nodes[ma].kind == SNodeKind.Atom && !snode_is_atom(doc, ma, "shared") {
                            let v, ok = parse_wat_i64(snode_text(doc, ma)); if ok { has_max = true; max_p = v as! u64; ma = doc.nodes[ma].next_sibling; }
                        }
                        if ma >= 0 && snode_is_atom(doc, ma, "shared") { shared = true; }
                        wb.import_bytes.push(0x02);
                        var flags: u8 = 0;
                        if has_max { flags |= 1; }
                        if shared { flags |= 2; }
                        if is64 { flags |= 4; }
                        wb.import_bytes.push(flags);
                        if is64 { write_uleb64(wb.import_bytes, min_p); } else { write_uleb32(wb.import_bytes, min_p as! u32); }
                        if has_max { if is64 { write_uleb64(wb.import_bytes, max_p); } else { write_uleb32(wb.import_bytes, max_p as! u32); } }
                        wb.imported_mems += 1;
                    } else if snode_head_atom(doc, dnode, "table") {
                        var ta = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
                        if ta >= 0 && doc.nodes[ta].kind == SNodeKind.Atom && snode_text(doc, ta)[0] == '$' {
                            wb_add_name(wb, wb.table_names, snode_text(doc, ta), wb.imported_tables);
                            ta = doc.nodes[ta].next_sibling;
                        }
                        var min_t: u64 = 0; var has_max = false; var max_t: u64 = 0; var elem_t: u8 = 0x70;
                        if ta >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ta)); if ok { min_t = v as! u64; ta = doc.nodes[ta].next_sibling; } }
                        if ta >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ta)); if ok { has_max = true; max_t = v as! u64; ta = doc.nodes[ta].next_sibling; } }
                        if ta >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, ta)); if ok { elem_t = vt; } }
                        wb.import_bytes.push(0x01);
                        wb.import_bytes.push(elem_t);
                        wb.import_bytes.push(if has_max { 1 } else { 0 });
                        write_uleb32(wb.import_bytes, min_t as! u32);
                        if has_max { write_uleb32(wb.import_bytes, max_t as! u32); }
                        wb.imported_tables += 1;
                    } else if snode_head_atom(doc, dnode, "global") {
                        var ga = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
                        if ga >= 0 && doc.nodes[ga].kind == SNodeKind.Atom && snode_text(doc, ga)[0] == '$' {
                            wb_add_name(wb, wb.global_names, snode_text(doc, ga), wb.imported_globals);
                            ga = doc.nodes[ga].next_sibling;
                        }
                        var is_mut = false; var gvt: u8 = 0x7F;
                        if ga >= 0 && snode_head_atom(doc, ga, "mut") {
                            is_mut = true;
                            let vnode = doc.nodes[doc.nodes[ga].first_child].next_sibling;
                            if vnode >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, vnode)); if ok { gvt = vt; } }
                        } else if ga >= 0 {
                            let vt, ok = encode_valtype_atom(snode_text(doc, ga)); if ok { gvt = vt; }
                        }
                        wb.import_bytes.push(0x03);
                        wb.import_bytes.push(gvt);
                        wb.import_bytes.push(if is_mut { 1 } else { 0 });
                        wb.imported_globals += 1;
                    }
                }
            }
        }
        c = doc.nodes[c].next_sibling;
    }

    // Pass 2: defined funcs, memories, tables, globals, tags, exports, start, data, elem
    c = cur;
    while c >= 0 {
        if doc.nodes[c].kind == SNodeKind.List {
            if snode_head_atom(doc, c, "func") {
                let fidx = wb.imported_funcs + def_func_idx;
                def_func_idx += 1;
                var fa = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if fa >= 0 && doc.nodes[fa].kind == SNodeKind.Atom && snode_text(doc, fa).len > 0 && snode_text(doc, fa)[0] == '$' {
                    wb_add_name(wb, wb.func_names, snode_text(doc, fa), fidx);
                    fa = doc.nodes[fa].next_sibling;
                }
                var params: u8[>..] = [];
                var results: u8[>..] = [];
                var has_type_ref = false;
                var tidx: u32 = 0;
                while fa >= 0 {
                    if snode_head_atom(doc, fa, "export") {
                        let en = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        if en >= 0 { wb_add_export(wb, snode_text(doc, en), 0, fidx); }
                    } else if snode_head_atom(doc, fa, "type") {
                        let tn = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        if tn >= 0 { let t, ok = wb_find_name(wb, wb.type_names, snode_text(doc, tn)); if ok { tidx = t; has_type_ref = true; } }
                    } else if snode_head_atom(doc, fa, "param") {
                        var pc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        while pc >= 0 { let t = snode_text(doc, pc); if t.len > 0 && t[0] != '$' { let vt, ok = encode_valtype_atom(t); if ok { params.push(vt); } } pc = doc.nodes[pc].next_sibling; }
                    } else if snode_head_atom(doc, fa, "result") {
                        var rc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        while rc >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, rc)); if ok { results.push(vt); } rc = doc.nodes[rc].next_sibling; }
                    } else {
                        break;
                    }
                    fa = doc.nodes[fa].next_sibling;
                }
                if !has_type_ref { tidx = wb_intern_func_type(wb, params, results); }
                wb.func_type_indices.push(tidx);
                wb.func_nodes.push(c);
            } else if snode_head_atom(doc, c, "memory") {
                let midx = wb.imported_mems + wb.mem_count;
                var ma = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ma >= 0 && doc.nodes[ma].kind == SNodeKind.Atom && snode_text(doc, ma)[0] == '$' {
                    wb_add_name(wb, wb.mem_names, snode_text(doc, ma), midx);
                    ma = doc.nodes[ma].next_sibling;
                }
                while ma >= 0 && snode_head_atom(doc, ma, "export") {
                    let en = doc.nodes[doc.nodes[ma].first_child].next_sibling;
                    if en >= 0 { wb_add_export(wb, snode_text(doc, en), 2, midx); }
                    ma = doc.nodes[ma].next_sibling;
                }
                var is64 = false;
                if ma >= 0 && snode_is_atom(doc, ma, "i64") { is64 = true; if midx == 0 { wb.mem0_is64 = true; } ma = doc.nodes[ma].next_sibling; }
                else if ma >= 0 && snode_is_atom(doc, ma, "i32") { ma = doc.nodes[ma].next_sibling; }
                var min_p: u64 = 0; var has_max = false; var max_p: u64 = 0; var shared = false;
                if ma >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ma)); if ok { min_p = v as! u64; ma = doc.nodes[ma].next_sibling; } }
                if ma >= 0 && doc.nodes[ma].kind == SNodeKind.Atom && !snode_is_atom(doc, ma, "shared") {
                    let v, ok = parse_wat_i64(snode_text(doc, ma)); if ok { has_max = true; max_p = v as! u64; ma = doc.nodes[ma].next_sibling; }
                }
                if ma >= 0 && snode_is_atom(doc, ma, "shared") { shared = true; }
                var flags: u8 = 0;
                if has_max { flags |= 1; }
                if shared { flags |= 2; }
                if is64 { flags |= 4; }
                wb.mem_bytes.push(flags);
                if is64 { write_uleb64(wb.mem_bytes, min_p); } else { write_uleb32(wb.mem_bytes, min_p as! u32); }
                if has_max { if is64 { write_uleb64(wb.mem_bytes, max_p); } else { write_uleb32(wb.mem_bytes, max_p as! u32); } }
                wb.mem_count += 1;
            } else if snode_head_atom(doc, c, "table") {
                let tidx = wb.imported_tables + wb.table_count;
                var ta = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ta >= 0 && doc.nodes[ta].kind == SNodeKind.Atom && snode_text(doc, ta)[0] == '$' {
                    wb_add_name(wb, wb.table_names, snode_text(doc, ta), tidx);
                    ta = doc.nodes[ta].next_sibling;
                }
                while ta >= 0 && snode_head_atom(doc, ta, "export") {
                    let en = doc.nodes[doc.nodes[ta].first_child].next_sibling;
                    if en >= 0 { wb_add_export(wb, snode_text(doc, en), 1, tidx); }
                    ta = doc.nodes[ta].next_sibling;
                }
                var is64 = false;
                if ta >= 0 && snode_is_atom(doc, ta, "i64") { is64 = true; ta = doc.nodes[ta].next_sibling; }
                else if ta >= 0 && snode_is_atom(doc, ta, "i32") { ta = doc.nodes[ta].next_sibling; }
                var min_t: u64 = 0; var has_max = false; var max_t: u64 = 0; var elem_t: u8 = 0x70;
                if ta >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ta)); if ok { min_t = v as! u64; ta = doc.nodes[ta].next_sibling; } }
                if ta >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ta)); if ok { has_max = true; max_t = v as! u64; ta = doc.nodes[ta].next_sibling; } }
                if ta >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, ta)); if ok { elem_t = vt; } }
                wb.table_bytes.push(elem_t);
                var flags: u8 = 0;
                if has_max { flags |= 1; }
                if is64 { flags |= 4; }
                wb.table_bytes.push(flags);
                if is64 { write_uleb64(wb.table_bytes, min_t); } else { write_uleb32(wb.table_bytes, min_t as! u32); }
                if has_max { if is64 { write_uleb64(wb.table_bytes, max_t); } else { write_uleb32(wb.table_bytes, max_t as! u32); } }
                wb.table_count += 1;
            } else if snode_head_atom(doc, c, "tag") {
                let tgidx = wb.imported_tags + wb.tag_count;
                var ta = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ta >= 0 && doc.nodes[ta].kind == SNodeKind.Atom && snode_text(doc, ta)[0] == '$' {
                    wb_add_name(wb, wb.tag_names, snode_text(doc, ta), tgidx);
                    ta = doc.nodes[ta].next_sibling;
                }
                var params: u8[>..] = [];
                var results: u8[>..] = [];
                while ta >= 0 {
                    if snode_head_atom(doc, ta, "param") {
                        var pc = doc.nodes[doc.nodes[ta].first_child].next_sibling;
                        while pc >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, pc)); if ok { params.push(vt); } pc = doc.nodes[pc].next_sibling; }
                    }
                    ta = doc.nodes[ta].next_sibling;
                }
                let fti = wb_intern_func_type(wb, params, results);
                wb.tag_bytes.push(0);
                write_uleb32(wb.tag_bytes, fti);
                wb.tag_count += 1;
            } else if snode_head_atom(doc, c, "global") {
                let gidx = wb.imported_globals + wb.global_count;
                var ga = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ga >= 0 && doc.nodes[ga].kind == SNodeKind.Atom && snode_text(doc, ga)[0] == '$' {
                    wb_add_name(wb, wb.global_names, snode_text(doc, ga), gidx);
                    ga = doc.nodes[ga].next_sibling;
                }
                while ga >= 0 && snode_head_atom(doc, ga, "export") {
                    let en = doc.nodes[doc.nodes[ga].first_child].next_sibling;
                    if en >= 0 { wb_add_export(wb, snode_text(doc, en), 3, gidx); }
                    ga = doc.nodes[ga].next_sibling;
                }
                var is_mut = false; var gvt: u8 = 0x7F;
                if ga >= 0 && snode_head_atom(doc, ga, "mut") {
                    is_mut = true;
                    let vnode = doc.nodes[doc.nodes[ga].first_child].next_sibling;
                    if vnode >= 0 { let vt, ok = encode_valtype_atom(snode_text(doc, vnode)); if ok { gvt = vt; } }
                    ga = doc.nodes[ga].next_sibling;
                } else if ga >= 0 {
                    let vt, ok = encode_valtype_atom(snode_text(doc, ga)); if ok { gvt = vt; }
                    ga = doc.nodes[ga].next_sibling;
                }
                wb.global_bytes.push(gvt);
                wb.global_bytes.push(if is_mut { 1 } else { 0 });
                var empty_names: u8[>..] = [];
                var empty_entries: NameEntry[>..] = [];
                var ln: u8[>..] = [];
                var ls: i64[>..<] = [];
                var ll: i64[>..<] = [];
                let _ = encode_wat_instr_seq(doc, wb, ga, empty_names, empty_entries, ln, ls, ll, wb.global_bytes);
                wb.global_bytes.push(0x0B);
                wb.global_count += 1;
            } else if snode_head_atom(doc, c, "export") {
                let nnode = doc.nodes[doc.nodes[c].first_child].next_sibling;
                let dnode = if nnode >= 0 { doc.nodes[nnode].next_sibling } else { -1 };
                if nnode >= 0 && dnode >= 0 && doc.nodes[dnode].kind == SNodeKind.List {
                    let dk = snode_text(doc, doc.nodes[dnode].first_child);
                    let idx_n = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
                    if idx_n >= 0 {
                        let s = snode_text(doc, idx_n);
                        if dk == "func" { let idx, ok = wb_find_name(wb, wb.func_names, s); if ok { wb_add_export(wb, snode_text(doc, nnode), 0, idx); } }
                        else if dk == "table" { let idx, ok = wb_find_name(wb, wb.table_names, s); if ok { wb_add_export(wb, snode_text(doc, nnode), 1, idx); } }
                        else if dk == "memory" { let idx, ok = wb_find_name(wb, wb.mem_names, s); if ok { wb_add_export(wb, snode_text(doc, nnode), 2, idx); } }
                        else if dk == "global" { let idx, ok = wb_find_name(wb, wb.global_names, s); if ok { wb_add_export(wb, snode_text(doc, nnode), 3, idx); } }
                    }
                }
            } else if snode_head_atom(doc, c, "start") {
                let sn = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if sn >= 0 {
                    let idx, ok = wb_find_name(wb, wb.func_names, snode_text(doc, sn));
                    if ok { wb.has_start = true; wb.start_idx = idx; }
                }
            } else if snode_head_atom(doc, c, "data") {
                var da = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if da >= 0 && doc.nodes[da].kind == SNodeKind.Atom && snode_text(doc, da)[0] == '$' {
                    da = doc.nodes[da].next_sibling;
                }
                if da >= 0 && doc.nodes[da].kind == SNodeKind.List {
                    // Active data segment: (data (offset ...) "bytes"...) or (data (i32.const ...) "bytes"...)
                    wb.data_bytes.push(0); // flags = 0 (active mem 0)
                    var expr_node = da;
                    if snode_head_atom(doc, da, "offset") {
                        expr_node = doc.nodes[doc.nodes[da].first_child].next_sibling;
                    }
                    var empty_names: u8[>..] = [];
                    var empty_entries: NameEntry[>..] = [];
                    var ln: u8[>..] = [];
                    var ls: i64[>..<] = [];
                    var ll: i64[>..<] = [];
                    let _ = encode_single_folded(doc, wb, expr_node, empty_names, empty_entries, ln, ls, ll, wb.data_bytes);
                    wb.data_bytes.push(0x0B);
                    da = doc.nodes[da].next_sibling;
                    var payload: u8[>..] = [];
                    while da >= 0 {
                        if doc.nodes[da].kind == SNodeKind.Str { payload.append(snode_text(doc, da)); }
                        da = doc.nodes[da].next_sibling;
                    }
                    write_uleb32(wb.data_bytes, payload.len as u32);
                    wb.data_bytes.append(payload);
                    wb.data_count += 1;
                }
            }
        }
        c = doc.nodes[c].next_sibling;
    }

    // Emit final Wasm binary
    out.push(0x00); out.push(0x61); out.push(0x73); out.push(0x6D);
    out.push(0x01); out.push(0x00); out.push(0x00); out.push(0x00);

    // 1. Type section
    if wb.types.len > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.types.len as u32);
        for t in wb.types {
            sec.push(0x60);
            write_uleb32(sec, t.params_len as u32);
            sec.append(wb.type_vts[t.params_start..t.params_start + t.params_len]);
            write_uleb32(sec, t.results_len as u32);
            sec.append(wb.type_vts[t.results_start..t.results_start + t.results_len]);
        }
        write_section(out, 1, sec);
    }
    // 2. Import section
    if wb.import_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.import_count);
        sec.append(wb.import_bytes);
        write_section(out, 2, sec);
    }
    // 3. Function section
    if wb.func_type_indices.len > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.func_type_indices.len as u32);
        for ti in wb.func_type_indices { write_uleb32(sec, ti); }
        write_section(out, 3, sec);
    }
    // 4. Table section
    if wb.table_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.table_count);
        sec.append(wb.table_bytes);
        write_section(out, 4, sec);
    }
    // 5. Memory section
    if wb.mem_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.mem_count);
        sec.append(wb.mem_bytes);
        write_section(out, 5, sec);
    }
    // 13. Tag section
    if wb.tag_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.tag_count);
        sec.append(wb.tag_bytes);
        write_section(out, 13, sec);
    }
    // 6. Global section
    if wb.global_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.global_count);
        sec.append(wb.global_bytes);
        write_section(out, 6, sec);
    }
    // 7. Export section
    if wb.exports.len > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.exports.len as u32);
        for ex in wb.exports {
            write_name(sec, wb.names[ex.name_start..ex.name_start + ex.name_len]);
            sec.push(ex.kind);
            write_uleb32(sec, ex.idx);
        }
        write_section(out, 7, sec);
    }
    // 8. Start section
    if wb.has_start {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.start_idx);
        write_section(out, 8, sec);
    }
    // 10. Code section
    if wb.func_nodes.len > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.func_nodes.len as u32);
        for fnode in wb.func_nodes {
            var loc_names: u8[>..] = [];
            var loc_entries: NameEntry[>..] = [];
            var decl_locals: u8[>..] = [];
            var local_idx: u32 = 0;

            var fa = doc.nodes[doc.nodes[fnode].first_child].next_sibling;
            if fa >= 0 && doc.nodes[fa].kind == SNodeKind.Atom && snode_text(doc, fa)[0] == '$' {
                fa = doc.nodes[fa].next_sibling;
            }
            while fa >= 0 {
                if snode_head_atom(doc, fa, "export") || snode_head_atom(doc, fa, "type") || snode_head_atom(doc, fa, "result") {
                    fa = doc.nodes[fa].next_sibling;
                } else if snode_head_atom(doc, fa, "param") {
                    var pc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                    while pc >= 0 {
                        let t = snode_text(doc, pc);
                        if t.len > 0 && t[0] == '$' {
                            let st = loc_names.len; loc_names.append(t);
                            loc_entries.push(NameEntry { name_start: st, name_len: t.len, idx: local_idx });
                        } else {
                            local_idx += 1;
                        }
                        pc = doc.nodes[pc].next_sibling;
                    }
                    fa = doc.nodes[fa].next_sibling;
                } else if snode_head_atom(doc, fa, "local") {
                    var lc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                    while lc >= 0 {
                        let t = snode_text(doc, lc);
                        if t.len > 0 && t[0] == '$' {
                            let st = loc_names.len; loc_names.append(t);
                            loc_entries.push(NameEntry { name_start: st, name_len: t.len, idx: local_idx });
                        } else {
                            let vt, ok = encode_valtype_atom(t);
                            if ok { decl_locals.push(vt); local_idx += 1; }
                        }
                        lc = doc.nodes[lc].next_sibling;
                    }
                    fa = doc.nodes[fa].next_sibling;
                } else {
                    break;
                }
            }

            var body_bytes: u8[>..] = [];
            write_uleb32(body_bytes, decl_locals.len as u32);
            for lt in decl_locals {
                write_uleb32(body_bytes, 1);
                body_bytes.push(lt);
            }
            var lbl_names: u8[>..] = [];
            var lbl_starts: i64[>..<] = [];
            var lbl_lens: i64[>..<] = [];
            let ok_body = encode_wat_instr_seq(doc, wb, fa, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, body_bytes);
            if !ok_body {
                err.append("failed to encode function body");
                return false;
            }
            body_bytes.push(0x0B);
            write_uleb32(sec, body_bytes.len as u32);
            sec.append(body_bytes);
        }
        write_section(out, 10, sec);
    }
    // 11. Data section
    if wb.data_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.data_count);
        sec.append(wb.data_bytes);
        write_section(out, 11, sec);
    }
    return true;
}

fn encode_wat_module_node(doc: const SExprDoc&, mod_node: i64, out: u8[>..]&) -> bool, u8[>..] {
    var err: u8[>..] = [];
    if snode_head_atom(doc, mod_node, "module") {
        var cur = doc.nodes[doc.nodes[mod_node].first_child].next_sibling;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && snode_text(doc, cur).len > 0 && snode_text(doc, cur)[0] == '$' {
            cur = doc.nodes[cur].next_sibling;
        }
        if cur >= 0 && snode_is_atom(doc, cur, "quote") {
            var qsrc: u8[>..] = [];
            var s = doc.nodes[cur].next_sibling;
            while s >= 0 {
                if doc.nodes[s].kind == SNodeKind.Str {
                    qsrc.append(snode_text(doc, s));
                    qsrc.push('\n');
                }
                s = doc.nodes[s].next_sibling;
            }
            var qdoc = SExprDoc {};
            let pok, perr = sexpr_parse(qsrc, qdoc);
            if !pok || qdoc.roots.len == 0 { return false, perr; }
            let ok = encode_wat_module_node_inner(qdoc, qdoc.roots[0], out, err);
            return ok, err;
        }
    }
    let ok = encode_wat_module_node_inner(doc, mod_node, out, err);
    return ok, err;
}

fn encode_wat_text(src: const u8[:], out: u8[>..]&) -> bool, u8[>..] {
    var doc = SExprDoc {};
    let ok, err = sexpr_parse(src, doc);
    if !ok { return false, err; }
    if doc.roots.len == 0 {
        var e: u8[>..] = [];
        e.append("empty WAT input");
        return false, e;
    }
    return encode_wat_module_node(doc, doc.roots[0], out);
}
