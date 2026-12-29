namespace wconf;

import std;
import decode.reader;
import binary;
import conformance.sexpr;
import conformance.literals;
import conformance.vectors;
import validate.validator;
import types.types;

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

fn wat_abstract_heap(s: const u8[:]) -> wtype::HeapKind, bool {
    if s == "func" { return wtype::HeapKind.Func, true; }
    if s == "extern" { return wtype::HeapKind.Extern, true; }
    if s == "any" { return wtype::HeapKind.Any, true; }
    if s == "eq" { return wtype::HeapKind.Eq, true; }
    if s == "i31" { return wtype::HeapKind.I31, true; }
    if s == "struct" { return wtype::HeapKind.Struct, true; }
    if s == "array" { return wtype::HeapKind.Array, true; }
    if s == "exn" { return wtype::HeapKind.Exn, true; }
    if s == "cont" { return wtype::HeapKind.Cont, true; }
    if s == "none" { return wtype::HeapKind.None, true; }
    if s == "noextern" { return wtype::HeapKind.NoExtern, true; }
    if s == "nofunc" { return wtype::HeapKind.NoFunc, true; }
    if s == "noexn" { return wtype::HeapKind.NoExn, true; }
    if s == "nocont" { return wtype::HeapKind.NoCont, true; }
    return wtype::HeapKind.None, false;
}

fn wat_heap_byte(kind: wtype::HeapKind) -> u8 {
    match kind {
        Func => 0x70,
        Extern => 0x6F,
        Any => 0x6E,
        Eq => 0x6D,
        I31 => 0x6C,
        Struct => 0x6B,
        Array => 0x6A,
        Exn => 0x69,
        Cont => 0x68,
        None => 0x71,
        NoExtern => 0x72,
        NoFunc => 0x73,
        NoExn => 0x74,
        NoCont => 0x75,
        _ => 0,
    }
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
    if s == "contref" { return 0x68, true; }
    if s == "nullcontref" { return 0x75, true; }
    if s == "nullref" { return 0x71, true; }
    if s == "nullexternref" { return 0x72, true; }
    if s == "nullfuncref" { return 0x73, true; }
    if s == "nullexnref" { return 0x74, true; }
    return 0, false;
}

struct NameEntry {
    name_start: i64 = 0,
    name_len: i64 = 0,
    idx: u32 = 0,
    attr: i64 = -1,
}

struct WatTypeRec {
    internable: bool = true,
    aggregate_node: i64 = -1,
    field_start: i64 = 0,
    field_len: i64 = 0,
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

struct WatElement {
    node: i64 = -1,
    table_idx: i64 = -1,
    is64: bool = false,
    element_type: i64 = -1,
}

root struct WatBuilder {
    customs: WatCustom[>..] = [],
    explicit_names: bool = false,
    labels: NameEntry[>..] = [],
    label_index: u32 = 0,
    hint_count: u32 = 0,
    hints: u8[>..] = [],
    hinted_funcs: u32 = 0,
    hint_maps: u8[>..] = [],
    label_name_count: u32 = 0,
    label_name_maps: u8[>..] = [],
    param_name_count: u32 = 0,
    param_name_maps: u8[>..] = [],
    tag_param_count: u32 = 0,
    tag_param_maps: u8[>..] = [],
    local_name_count: u32 = 0,
    local_name_maps: u8[>..] = [],
    duplicate_decl: i64 = -1,
    failed_op: i64 = -1,
    failed_arg: i64 = -1,
    failed_list: i64 = -1,
    folded: u8[>..] = [],
    names: u8[>..] = [],
    type_names: NameEntry[>..] = [],
    field_names: NameEntry[>..] = [],
    func_names: NameEntry[>..] = [],
    global_names: NameEntry[>..] = [],
    mem_names: NameEntry[>..] = [],
    table_names: NameEntry[>..] = [],
    tag_names: NameEntry[>..] = [],

    types: WatTypeRec[>..] = [],
    group_sizes: i64[>..] = [],
    type_vts: u8[>..] = [],

    import_bytes: u8[>..] = [],
    import_count: u32 = 0,
    imported_funcs: u32 = 0,
    imported_tables: u32 = 0,
    imported_mems: u32 = 0,
    imported_globals: u32 = 0,
    imported_tags: u32 = 0,

    func_type_indices: u32[>..] = [],

    table_bytes: u8[>..] = [],
    table_count: u32 = 0,

    mem_bytes: u8[>..] = [],
    mem_count: u32 = 0,

    tag_bytes: u8[>..] = [],
    tag_count: u32 = 0,

    global_bytes: u8[>..] = [],
    global_count: u32 = 0,

    exports: WatExportRec[>..] = [],
    starts: u32[>..] = [],

    elem_names: NameEntry[>..] = [],
    elements: WatElement[>..] = [],
    elem_bytes: u8[>..] = [],
    elem_count: u32 = 0,

    data_names: NameEntry[>..] = [],
    data_bytes: u8[>..] = [],
    data_count: u32 = 0,
    needs_data_count: bool = false,
}

// A custom field can target a section even when it is absent. Negative
// section numbers denote "before", positive numbers "after".
const MODULE_EDGE: i64 = 14;

struct WatCustom {
    position: i64,
    name: i64,
    data: i64,
}

fn custom_anchor(keyword: const u8[:]) -> i64 {
    if keyword == "type" { return 1; }
    if keyword == "import" { return 2; }
    if keyword == "func" { return 3; }
    if keyword == "table" { return 4; }
    if keyword == "memory" { return 5; }
    if keyword == "global" { return 6; }
    if keyword == "export" { return 7; }
    if keyword == "start" { return 8; }
    if keyword == "elem" { return 9; }
    if keyword == "code" { return 10; }
    if keyword == "data" { return 11; }
    if keyword == "tag" { return 13; }
    return 0;
}

// A syntax error invalidates the whole WAST script. Resolution errors
// belong to a directive. Keep that distinction without parsing messages.
struct WatSource {
    bytes: const u8[:],
    syntax_error: bool = false,
}

fn text_error(src: WatSource&, offset: i64, reason: const u8[:], err: u8[>..]&) -> bool {
    src.syntax_error = true;
    return text_error(src.bytes, offset, reason, err);
}

fn read_custom(doc: const SExprDoc&, wb: WatBuilder&, node: i64, src: WatSource&, err: u8[>..]&) -> bool {
    let name = snode_child(doc,node,1);
    if name < 0 || doc.nodes[name].kind != SNodeKind.Str {
        return text_error(src,token_offset(doc,node,name),"expected a string",err);
    }
    var data = doc.nodes[name].next_sibling;
    if !wdec::is_valid_utf8(snode_text(doc,name)) {
        return text_error(src,token_offset(doc,node,data),"malformed UTF-8 encoding",err);
    }
    var position = MODULE_EDGE;
    if data >= 0 && doc.nodes[data].kind == SNodeKind.List {
        let before = snode_head_atom(doc,data,"before");
        if !before && !snode_head_atom(doc,data,"after") {
            return text_error(src,token_offset(doc,data,doc.nodes[data].first_child),"unexpected token, expected `before` or `after`",err);
        }
        let anchor = snode_child(doc,data,1);
        if anchor < 0 || doc.nodes[anchor].kind != SNodeKind.Atom {
            return text_error(src,token_offset(doc,data,anchor),"expected a valid section name",err);
        }
        let keyword = snode_text(doc,anchor);
        if !((before && keyword == "first") || (!before && keyword == "last")) {
            position = custom_anchor(keyword);
            if position == 0 { return text_error(src,doc.nodes[anchor].source_offset,"expected a valid section name",err); }
        }
        let extra = doc.nodes[anchor].next_sibling;
        if extra >= 0 { return text_error(src,doc.nodes[extra].source_offset,"expected `)`",err); }
        if before { position = -position; }
        data = doc.nodes[data].next_sibling;
    }
    var part = data;
    while part >= 0 {
        if doc.nodes[part].kind != SNodeKind.Str { return text_error(src,doc.nodes[part].source_offset,"expected a string",err); }
        part = doc.nodes[part].next_sibling;
    }
    if snode_text(doc,name) == "name" { wb.explicit_names = true; }
    wb.customs.push(WatCustom { position: position, name: name, data: data });
    return true;
}

fn emit_customs(doc: const SExprDoc&, wb: const WatBuilder&, position: i64, out: u8[>..]&) {
    for entry in wb.customs {
        if entry.position != position { continue; }
        var section: u8[>..] = [];
        write_name(section,snode_text(doc,entry.name));
        var part = entry.data;
        while part >= 0 {
            section.append(snode_text(doc,part));
            part = doc.nodes[part].next_sibling;
        }
        write_section(out,0,section);
    }
}

// Resolution always uses the source identifier. A separate display name
// may replace it or name a declaration which has no identifier.
fn wb_add_decl(doc: const SExprDoc&, wb: WatBuilder&, list: NameEntry[>..]&, node: i64, idx: u32) {
    let id = snode_child(doc,node,1);
    let attr = doc.nodes[node].debug_name;
    let start = wb.names.len;
    if id >= 0 && doc.nodes[id].kind == SNodeKind.Atom && starts_with(snode_text(doc,id),"$") {
        let name = snode_text(doc,id);
        let _, duplicate = wb_find_name(wb,list,name);
        if duplicate { if wb.duplicate_decl < 0 { wb.duplicate_decl = node; } return; }
        wb.names.append(name);
    } else if attr < 0 { return; }
    list.push(NameEntry { name_start: start, name_len: wb.names.len-start, idx: idx, attr: attr });
}

fn write_name_map(doc: const SExprDoc&, names: const u8[:], entries: const NameEntry[:], out: u8[>..]&) {
    write_uleb32(out,entries.len as u32);
    for entry in entries {
        write_uleb32(out,entry.idx);
        if entry.attr >= 0 {
            write_name(out,snode_text(doc,snode_child(doc,entry.attr,1)));
        } else {
            write_name(out,names[entry.name_start+1..entry.name_start+entry.name_len]);
        }
    }
}

fn name_subsection(doc: const SExprDoc&, wb: const WatBuilder&, id: u8, entries: const NameEntry[:], out: u8[>..]&) {
    if entries.len == 0 { return; }
    var payload: u8[>..] = [];
    write_name_map(doc,wb.names,entries,payload);
    write_section(out,id,payload);
}

// Imported functions, explicit function types and tags preserve parameter
// names independently of how their signature is interned.
fn parameter_names(doc: const SExprDoc&, first: i64, base: u32, count: u32, maps: u8[>..]&) -> u32 {
    var part = first;
    var index: u32 = 0;
    var names: u8[>..] = [];
    var n: u32 = 0;
    while part >= 0 {
        if snode_head_atom(doc,part,"param") {
            let value = snode_child(doc,part,1);
            let named = value >= 0 && starts_with(snode_text(doc,value),"$");
            let attr = doc.nodes[part].debug_name;
            if named || attr >= 0 {
                write_uleb32(names,index);
                if attr >= 0 { write_name(names,snode_text(doc,snode_child(doc,attr,1))); }
                else { write_name(names,snode_text(doc,value)[1..]); }
                n += 1;
            }
            index += (snode_child_count(doc,part) - (if named { 2 } else { 1 })) as u32;
        }
        part = doc.nodes[part].next_sibling;
    }
    if n == 0 { return 0; }
    for i in count {
        write_uleb32(maps,base + (i as u32));
        write_uleb32(maps,n);
        maps.append(names);
    }
    return count;
}

fn indirect_names(id: u8, count: u32, maps: const u8[:], sec: u8[>..]&) {
    if count == 0 { return; }
    var payload: u8[>..] = [];
    write_uleb32(payload,count);
    payload.append(maps);
    write_section(sec,id,payload);
}

// Label indices count all control instructions in binary emission order.
// Folded if conditions can themselves introduce labels before the if.
fn record_label(doc: const SExprDoc&, wb: WatBuilder&, head: i64) {
    let id = doc.nodes[head].next_sibling;
    let attr = doc.nodes[head].debug_name;
    let start = wb.names.len;
    if id >= 0 && starts_with(snode_text(doc,id),"$") { wb.names.append(snode_text(doc,id)); }
    if attr >= 0 || wb.names.len > start {
        wb.labels.push(NameEntry { name_start: start, name_len: wb.names.len-start, idx: wb.label_index, attr: attr });
    }
    wb.label_index += 1;
}

fn emit_names(doc: const SExprDoc&, wb: const WatBuilder&, module: i64, out: u8[>..]&) {
    if wb.explicit_names { return; }
    var sec: u8[>..] = [];
    write_name(sec,"name");
    let attr = doc.nodes[module].debug_name;
    let id = snode_child(doc,module,1);
    var mod_name: u8[>..] = [];
    if attr >= 0 { write_name(mod_name,snode_text(doc,snode_child(doc,attr,1))); }
    else if id >= 0 && starts_with(snode_text(doc,id),"$") { write_name(mod_name,snode_text(doc,id)[1..]); }
    write_section(sec,0,mod_name);
    name_subsection(doc,wb,1,wb.func_names,sec);
    indirect_names(2,wb.local_name_count,wb.local_name_maps,sec);
    indirect_names(3,wb.label_name_count,wb.label_name_maps,sec);
    name_subsection(doc,wb,4,wb.type_names,sec);
    name_subsection(doc,wb,5,wb.table_names,sec);
    name_subsection(doc,wb,6,wb.mem_names,sec);
    name_subsection(doc,wb,7,wb.global_names,sec);
    name_subsection(doc,wb,8,wb.elem_names,sec);
    name_subsection(doc,wb,9,wb.data_names,sec);
    if wb.field_names.len > 0 {
        var count: u32 = 0;
        for t in wb.types { if t.field_len > 0 { count += 1; } }
        var fields: u8[>..] = [];
        write_uleb32(fields,count);
        for i in wb.types.len {
            let t = wb.types[i];
            if t.field_len == 0 { continue; }
            write_uleb32(fields,i as u32);
            write_name_map(doc,wb.names,wb.field_names[t.field_start..t.field_start+t.field_len],fields);
        }
        write_section(sec,10,fields);
    }
    name_subsection(doc,wb,11,wb.tag_names,sec);
    indirect_names(12,wb.param_name_count,wb.param_name_maps,sec);
    indirect_names(13,wb.tag_param_count,wb.tag_param_maps,sec);
    if sec.len > 5 { write_section(out,0,sec); }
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
    if !ok || s[0] == '-' || v < 0 || v > 0xFFFFFFFF { return 0, false; }
    return v as u32, true;
}

fn write_heap_type(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, out: u8[>..]&) -> bool {
    if snode_head_atom(doc, node, "exact") {
        if snode_child_count(doc, node) != 2 { return false; }
        let idx, found = wb_find_name(wb, wb.type_names, snode_text(doc, snode_child(doc, node, 1)));
        if !found { return false; }
        out.push(0x62);
        write_uleb32(out, idx);
        return true;
    }
    let s = snode_text(doc, node);
    let heap, abstract = wat_abstract_heap(s);
    if abstract { out.push(wat_heap_byte(heap)); return true; }
    let idx, ok = wb_find_name(wb, wb.type_names, s);
    if !ok { return false; }
    write_sleb64(out, idx);
    return true;
}

fn write_value_type(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, out: u8[>..]&) -> bool {
    if node < 0 { return false; }
    if snode_head_atom(doc, node, "ref") {
        var ht = snode_child(doc, node, 1);
        if ht < 0 { return false; }
        let nullable = snode_is_atom(doc, ht, "null");
        if nullable { ht = doc.nodes[ht].next_sibling; }
        if ht < 0 || doc.nodes[ht].next_sibling >= 0 { return false; }
        out.push(if nullable { 0x63 } else { 0x64 });
        return write_heap_type(doc, wb, ht, out);
    }
    let vt, ok = encode_valtype_atom(snode_text(doc, node));
    if ok { out.push(vt); }
    return ok;
}

// Count value types in a sequence emitted by write_value_type. A typed
// reference includes its signed LEB heap type after the nullability tag.
fn type_count(bytes: const u8[:]) -> u32 {
    var count: u32 = 0;
    var pos: i64 = 0;
    while pos < bytes.len {
        let tag = bytes[pos];
        pos += 1;
        if tag == 0x63 || tag == 0x64 {
            if pos < bytes.len && bytes[pos] == 0x62 { pos += 1; }
            while pos < bytes.len && bytes[pos] >= 128 { pos += 1; }
            pos += 1;
        }
        count += 1;
    }
    return count;
}

// Cast instructions encode nullability in the opcode or a flags byte,
// followed by the heap type without a value-type prefix.
fn write_cast_type(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, out: u8[>..]&) -> bool, bool {
    var ty: u8[>..] = [];
    if !write_value_type(doc, wb, node, ty) { return false, false; }
    if ty[0] == 0x63 || ty[0] == 0x64 {
        out.append(ty[1..]);
        return ty[0] == 0x63, true;
    }
    if ty[0] < 0x68 || ty[0] > 0x75 { return false, false; }
    out.push(ty[0]);
    return true, true;
}

fn write_field_type(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, out: u8[>..]&) -> bool {
    if node < 0 { return false; }
    let mut = snode_head_atom(doc, node, "mut");
    let ty = if mut { snode_child(doc, node, 1) } else { node };
    if ty < 0 { return false; }
    if snode_is_atom(doc, ty, "i8") { out.push(0x78); }
    else if snode_is_atom(doc, ty, "i16") { out.push(0x77); }
    else if !write_value_type(doc, wb, ty, out) { return false; }
    out.push(if mut { 1 } else { 0 });
    return true;
}

fn function_signature(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, params: u8[>..]&, results: u8[>..]&) -> bool {
    var part = snode_child(doc, node, 1);
    var seen_result = false;
    while part >= 0 {
        let result = snode_head_atom(doc, part, "result");
        if !result && (seen_result || !snode_head_atom(doc, part, "param")) { return false; }
        seen_result = result;
        var ty = snode_child(doc, part, 1);
        if !result && ty >= 0 && starts_with(snode_text(doc, ty), "$") {
            if snode_child_count(doc, part) != 3 { return false; }
            ty = doc.nodes[ty].next_sibling;
        }
        while ty >= 0 {
            if result {
                if !write_value_type(doc, wb, ty, results) { return false; }
            } else if !write_value_type(doc, wb, ty, params) { return false; }
            ty = doc.nodes[ty].next_sibling;
        }
        part = doc.nodes[part].next_sibling;
    }
    return true;
}

// Collect every explicit type name before resolving signatures. A recursive
// group contributes one entry to the type section and one index per member.
fn declare_types(doc: const SExprDoc&, wb: WatBuilder&, first: i64) -> bool {
    var field = first;
    while field >= 0 {
        let group = snode_head_atom(doc, field, "rec");
        if group || snode_head_atom(doc, field, "type") {
            let count = if group { snode_child_count(doc, field) - 1 } else { 1 };
            wb.group_sizes.push(if group { count } else { -1 });
            var member = if group { snode_child(doc, field, 1) } else { field };
            for i in count {
                if !snode_head_atom(doc, member, "type") { return false; }
                var ty = snode_child(doc, member, 1);
                wb_add_decl(doc,wb,wb.type_names,member,wb.types.len as u32);
                if wb.duplicate_decl >= 0 { return false; }
                if ty >= 0 && starts_with(snode_text(doc, ty), "$") {
                    ty = doc.nodes[ty].next_sibling;
                }
                if ty < 0 { return false; }
                wb.types.push(WatTypeRec { aggregate_node: ty, internable: !group, .. });
                member = doc.nodes[member].next_sibling;
            }
        }
        field = doc.nodes[field].next_sibling;
    }
    for i in wb.types.len {
        let node = wb.types[i].aggregate_node;
        // A field name belongs to its enclosing struct, including when
        // the struct appears inside a subtype declaration.
        var composite = node;
        if snode_head_atom(doc, node, "sub") {
            composite = snode_child(doc, node, 1);
            while composite >= 0 && doc.nodes[composite].kind == SNodeKind.Atom {
                composite = doc.nodes[composite].next_sibling;
            }
        }
        if composite >= 0 && snode_head_atom(doc, composite, "shared") {
            if doc.nodes[composite].next_sibling >= 0 { return false; }
            composite = snode_child(doc, composite, 1);
        }
        if composite >= 0 && snode_head_atom(doc, composite, "describes") { composite = doc.nodes[composite].next_sibling; }
        if composite >= 0 && snode_head_atom(doc, composite, "descriptor") { composite = doc.nodes[composite].next_sibling; }
        if composite < 0 || doc.nodes[composite].next_sibling >= 0
            || (snode_head_atom(doc, node, "sub") && doc.nodes[node].next_sibling >= 0) { return false; }
        if snode_head_atom(doc,composite,"func") {
            wb.param_name_count += parameter_names(doc,snode_child(doc,composite,1),i as u32,1,wb.param_name_maps);
        }
        if snode_head_atom(doc, composite, "struct") {
            let start = wb.field_names.len;
            wb.types[i].field_start = start;
            var index: u32 = 0;
            var field = snode_child(doc, composite, 1);
            while field >= 0 {
                let part = snode_child(doc, field, 1);
                if part >= 0 && starts_with(snode_text(doc, part), "$") {
                    let name = snode_text(doc, part);
                    let _, duplicate = wb_find_name(wb, wb.field_names[start..], name);
                    if duplicate || snode_child_count(doc, field) != 3 { return false; }
                    wb.field_names.push(NameEntry { name_start: wb.names.len, name_len: name.len, idx: index, attr: doc.nodes[field].debug_name });
                    wb.names.append(name);
                    index += 1;
                } else {
                    if !snode_head_atom(doc, field, "field") { return false; }
                    if doc.nodes[field].debug_name >= 0 {
                        wb.field_names.push(NameEntry { idx: index, attr: doc.nodes[field].debug_name, .. });
                    }
                    index += (snode_child_count(doc, field) - 1) as u32;
                }
                field = doc.nodes[field].next_sibling;
            }
            wb.types[i].field_len = wb.field_names.len - start;
        }
        // Preserve the outer nominal type for emission. Parameters and
        // inline annotations must still match its inner function signature.
        if !snode_head_atom(doc, composite, "func") { wb.types[i].internable = false; continue; }
        var params: u8[>..] = [];
        var results: u8[>..] = [];
        if !function_signature(doc, wb, composite, params, results) { return false; }
        if node == composite { wb.types[i].aggregate_node = -1; }
        wb.types[i].params_start = wb.type_vts.len;
        wb.types[i].params_len = params.len;
        wb.type_vts.append(params);
        wb.types[i].results_start = wb.type_vts.len;
        wb.types[i].results_len = results.len;
        wb.type_vts.append(results);
    }
    return true;
}

fn write_aggregate_type(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, out: u8[>..]&) -> bool {
    var ty = node;
    if snode_head_atom(doc, ty, "sub") {
        ty = snode_child(doc, ty, 1);
        if ty < 0 { return false; }
        let is_final = snode_is_atom(doc, ty, "final");
        if is_final { ty = doc.nodes[ty].next_sibling; }
        out.push(if is_final { 0x4F } else { 0x50 });
        var supers: u32[>..] = [];
        while ty >= 0 && doc.nodes[ty].kind == SNodeKind.Atom {
            let idx, ok = wb_find_name(wb, wb.type_names, snode_text(doc, ty));
            if !ok { return false; }
            supers.push(idx);
            ty = doc.nodes[ty].next_sibling;
        }
        write_uleb32(out, supers.len as u32);
        for idx in supers { write_uleb32(out, idx); }
        if ty < 0 { return false; }
    }
    // Preserve the shared composite prefix. Core feature admission belongs
    // to the binary decoder, including when a script expects rejection.
    if snode_head_atom(doc, ty, "shared") {
        out.push(0x65);
        ty = snode_child(doc, ty, 1);
        if ty < 0 { return false; }
    }
    while snode_head_atom(doc, ty, "describes") || snode_head_atom(doc, ty, "descriptor") {
        if snode_child_count(doc, ty) != 2 { return false; }
        let idx, found = wb_find_name(wb, wb.type_names, snode_text(doc, snode_child(doc, ty, 1)));
        if !found { return false; }
        out.push(if snode_head_atom(doc, ty, "describes") { 0x4C } else { 0x4D });
        write_uleb32(out, idx);
        ty = doc.nodes[ty].next_sibling;
        if ty < 0 { return false; }
    }
    if snode_head_atom(doc, ty, "cont") {
        if snode_child_count(doc, ty) != 2 { return false; }
        let idx, found = wb_find_name(wb, wb.type_names, snode_text(doc, snode_child(doc, ty, 1)));
        if !found { return false; }
        out.push(0x5D);
        write_sleb64(out, idx);
        return true;
    }
    if snode_head_atom(doc, ty, "array") {
        out.push(0x5E);
        return snode_child_count(doc, ty) == 2 && write_field_type(doc, wb, snode_child(doc, ty, 1), out);
    }
    if snode_head_atom(doc, ty, "func") {
        var params: u8[>..] = [];
        var results: u8[>..] = [];
        if !function_signature(doc, wb, ty, params, results) { return false; }
        out.push(0x60);
        write_uleb32(out, type_count(params));
        out.append(params);
        write_uleb32(out, type_count(results));
        out.append(results);
        return true;
    }
    if !snode_head_atom(doc, ty, "struct") { return false; }
    out.push(0x5F);
    var field = snode_child(doc, ty, 1);
    var fields: u8[>..] = [];
    var count: u32 = 0;
    while field >= 0 {
        if !snode_head_atom(doc, field, "field") { return false; }
        var part = snode_child(doc, field, 1);
        if part >= 0 && starts_with(snode_text(doc, part), "$") { part = doc.nodes[part].next_sibling; }
        while part >= 0 {
            if !write_field_type(doc, wb, part, fields) { return false; }
            count += 1;
            part = doc.nodes[part].next_sibling;
        }
        field = doc.nodes[field].next_sibling;
    }
    write_uleb32(out, count);
    out.append(fields);
    return true;
}

fn wb_intern_func_type(wb: WatBuilder&, params: const u8[:], results: const u8[:]) -> u32 {
    for i in wb.types.len {
        let t = wb.types[i];
        if t.internable && t.params_len == params.len && t.results_len == results.len {
            if wb.type_vts[t.params_start..t.params_start + t.params_len] == params
                && wb.type_vts[t.results_start..t.results_start + t.results_len] == results {
                return i as u32;
            }
        }
    }
    let tidx = wb.types.len as u32;
    wb.group_sizes.push(-1);
    let ps = wb.type_vts.len;
    wb.type_vts.append(params);
    let rs = wb.type_vts.len;
    wb.type_vts.append(results);
    wb.types.push(WatTypeRec { params_start: ps, params_len: params.len, results_start: rs, results_len: results.len, .. });
    return tidx;
}

fn duplicate_error(doc: const SExprDoc&, node: i64, err: u8[>..]&) -> bool {
    format(err,"duplicate ",snode_text(doc,doc.nodes[node].first_child)," identifier at byte offset ",
        doc.nodes[snode_child(doc,node,1)].source_offset);
    return false;
}

let EXPECT_VALUE = "unexpected token, expected one of: `i32`, `i64`, `f32`, `f64`, `v128`, `funcref`, `externref`, `exnref`, `contref`, `anyref`, `eqref`, `structref`, `arrayref`, `i31ref`, `nullfuncref`, `nullexternref`, `nullexnref`, `nullcontref`, `nullref`, lparen";
let EXPECT_REFERENCE = "unexpected token, expected one of: `funcref`, `externref`, `exnref`, `contref`, `anyref`, `eqref`, `structref`, `arrayref`, `i31ref`, `nullfuncref`, `nullexternref`, `nullexnref`, `nullcontref`, `nullref`, lparen";
let EXPECT_INDEX = "unexpected token, expected an index or an identifier";
let EXPECT_EXTERNAL = "unexpected token, expected one of: `func`, `table`, `memory`, `global`, `tag`";

fn unknown_name(doc: const SExprDoc&, node: i64, kind: const u8[:], err: u8[>..]&) -> bool {
    format(err,"unknown ",kind,": failed to find name `",snode_text(doc,node),"` at byte offset ",doc.nodes[node].source_offset);
    return false;
}

// All declarations have been indexed before exports and starts are
// resolved. Numeric references are checked later by binary validation.
fn external_index(doc: const SExprDoc&, wb: const WatBuilder&, node: i64, kind: const u8[:],
                  names: const NameEntry[:], src: WatSource&, err: u8[>..]&) -> u32, bool {
    let n = snode_child(doc,node,1);
    if n < 0 || doc.nodes[n].kind != SNodeKind.Atom {
        return 0,text_error(src,token_offset(doc,node,n),EXPECT_INDEX,err);
    }
    let word = snode_text(doc,n);
    let idx,ok = wb_find_name(wb,names,word);
    if !ok {
        if starts_with(word,"$") { return 0,unknown_name(doc,n,kind,err); }
        let reason = if integer_token(word) { "invalid u32 number: constant out of range" } else { EXPECT_INDEX };
        return 0,text_error(src,doc.nodes[n].source_offset,reason,err);
    }
    let extra = doc.nodes[n].next_sibling;
    if extra >= 0 { return 0,text_error(src,doc.nodes[extra].source_offset,"expected `)`",err); }
    return idx,true;
}

fn explicit_export(doc: const SExprDoc&, wb: WatBuilder&, node: i64, src: WatSource&, err: u8[>..]&) -> bool {
    let name = snode_child(doc,node,1);
    if name < 0 || doc.nodes[name].kind != SNodeKind.Str {
        return text_error(src,token_offset(doc,node,name),"expected a string",err);
    }
    let d = doc.nodes[name].next_sibling;
    if !wdec::is_valid_utf8(snode_text(doc,name)) {
        return text_error(src,doc.nodes[name].close_offset,"malformed UTF-8 encoding",err);
    }
    if d < 0 || doc.nodes[d].kind != SNodeKind.List {
        return text_error(src,token_offset(doc,node,d),"expected `(`",err);
    }
    let head = doc.nodes[d].first_child;
    fn add(kind: u8, names: const NameEntry[:]) -> bool {
        let idx,ok = external_index(doc,wb,d,snode_text(doc,head),names,src,err);
        if !ok { return false; }
        let extra = doc.nodes[d].next_sibling;
        if extra >= 0 { return text_error(src,doc.nodes[extra].source_offset,"expected `)`",err); }
        wb_add_export(wb,snode_text(doc,name),kind,idx);
        return true;
    }
    if head >= 0 {
        if snode_is_atom(doc,head,"func") { return add(0,wb.func_names); }
        if snode_is_atom(doc,head,"table") { return add(1,wb.table_names); }
        if snode_is_atom(doc,head,"memory") { return add(2,wb.mem_names); }
        if snode_is_atom(doc,head,"global") { return add(3,wb.global_names); }
        if snode_is_atom(doc,head,"tag") { return add(4,wb.tag_names); }
    }
    return text_error(src,token_offset(doc,d,head),EXPECT_EXTERNAL,err);
}

fn wb_add_export(wb: WatBuilder&, name: const u8[:], kind: u8, idx: u32) {
    let st = wb.names.len;
    wb.names.append(name);
    wb.exports.push(WatExportRec { name_start: st, name_len: name.len, kind: kind, idx: idx });
}

fn aggregate_opcode(op: const u8[:]) -> i64 {
    if op == "struct.new" { return 0; }
    if op == "struct.new_default" { return 1; }
    if op == "struct.get" { return 2; }
    if op == "struct.get_s" { return 3; }
    if op == "struct.get_u" { return 4; }
    if op == "struct.set" { return 5; }
    if op == "array.new" { return 6; }
    if op == "array.new_default" { return 7; }
    if op == "array.new_fixed" { return 8; }
    if op == "array.new_data" { return 9; }
    if op == "array.new_elem" { return 10; }
    if op == "array.get" { return 11; }
    if op == "array.get_s" { return 12; }
    if op == "array.get_u" { return 13; }
    if op == "array.set" { return 14; }
    if op == "array.len" { return 15; }
    if op == "array.fill" { return 16; }
    if op == "array.copy" { return 17; }
    if op == "array.init_data" { return 18; }
    if op == "array.init_elem" { return 19; }
    if op == "struct.new_desc" { return 32; }
    if op == "struct.new_default_desc" { return 33; }
    if op == "ref.get_desc" { return 34; }
    return -1;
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
    if op == "ref.i31" { return 0xFB1C, true; }
    if op == "i31.get_s" { return 0xFB1D, true; }
    if op == "i31.get_u" { return 0xFB1E, true; }
    if op == "any.convert_extern" { return 0xFB1A, true; }
    if op == "extern.convert_any" { return 0xFB1B, true; }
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
    return 0, false;
}

// Atomic families share the same seven width variants in the binary format.
fn atomic_opcode(op: const u8[:]) -> i64 {
    if op == "memory.atomic.notify" { return 0; }
    if op == "memory.atomic.wait32" { return 1; }
    if op == "memory.atomic.wait64" { return 2; }
    if op == "atomic.fence" { return 3; }
    let wide = starts_with(op, "i64.atomic.");
    if !wide && !starts_with(op, "i32.atomic.") { return -1; }
    let body = op[11..];
    if body == "load" { return if wide { 17 } else { 16 }; }
    if body == "load8_u" { return if wide { 20 } else { 18 }; }
    if body == "load16_u" { return if wide { 21 } else { 19 }; }
    if wide && body == "load32_u" { return 22; }
    if body == "store" { return if wide { 24 } else { 23 }; }
    if body == "store8" { return if wide { 27 } else { 25 }; }
    if body == "store16" { return if wide { 28 } else { 26 }; }
    if wide && body == "store32" { return 29; }
    var variant: i64 = 0;
    if starts_with(body, "rmw.") { variant = if wide { 1 } else { 0 }; }
    else if starts_with(body, "rmw8.") { variant = if wide { 4 } else { 2 }; }
    else if starts_with(body, "rmw16.") { variant = if wide { 5 } else { 3 }; }
    else if wide && starts_with(body, "rmw32.") { variant = 6; }
    else { return -1; }
    let start = find(body, ".") + 1;
    var end = body.len;
    if variant >= 2 {
        if end < start + 2 || body[end-2..] != "_u" { return -1; }
        end -= 2;
    }
    let name = body[start..end];
    if name == "add" { return 30 + variant; }
    if name == "sub" { return 37 + variant; }
    if name == "and" { return 44 + variant; }
    if name == "or" { return 51 + variant; }
    if name == "xor" { return 58 + variant; }
    if name == "xchg" { return 65 + variant; }
    if name == "cmpxchg" { return 72 + variant; }
    return -1;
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
    if !ok || s[0] == '-' || v < 0 || v > 0xFFFFFFFF { return 0, false; }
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
    if !ok || s[0] == '-' || v < 0 || v > 0xFFFFFFFF { return 0, false; }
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

// Blocks and indirect calls accept the same type-use syntax. Blocks use
// a signed index or a compact empty/single-result type.
fn encode_type_use(doc: const SExprDoc&, wb: WatBuilder&, first: i64, block_type: bool, out: u8[>..]&, tag_params: bool = false) -> i64, bool {
    var cur = first;
    var explicit = false;
    var tidx: u32 = 0;
    if cur >= 0 && snode_head_atom(doc, cur, "type") {
        let name = snode_child(doc, cur, 1);
        if name < 0 { return cur, false; }
        let t, ok = wb_find_name(wb, wb.type_names, snode_text(doc, name));
        if !ok { return cur, false; }
        tidx = t;
        explicit = true;
        cur = doc.nodes[cur].next_sibling;
    }
    var params: u8[>..] = [];
    var results: u8[>..] = [];
    var seen_result = false;
    while cur >= 0 && (snode_head_atom(doc, cur, "param") || snode_head_atom(doc, cur, "result")) {
        let result = snode_head_atom(doc, cur, "result");
        if seen_result && !result { return cur, false; }
        seen_result = result;
        var ty = snode_child(doc, cur, 1);
        if tag_params && !result && ty >= 0 && starts_with(snode_text(doc,ty),"$") {
            ty = doc.nodes[ty].next_sibling;
            if ty < 0 || doc.nodes[ty].next_sibling >= 0 { return cur, false; }
        }
        while ty >= 0 {
            if result {
                if !write_value_type(doc, wb, ty, results) { return cur, false; }
            } else if !write_value_type(doc, wb, ty, params) { return cur, false; }
            ty = doc.nodes[ty].next_sibling;
        }
        cur = doc.nodes[cur].next_sibling;
    }
    if cur >= 0 && snode_head_atom(doc, cur, "type") { return cur, false; }
    if block_type && !explicit && params.len == 0 && type_count(results) <= 1 {
        if results.len == 0 { out.push(0x40); } else { out.append(results); }
        return cur, true;
    }
    if !explicit { tidx = wb_intern_func_type(wb, params, results); }
    else if tidx < wb.types.len && (params.len != 0 || results.len != 0) {
        let t = wb.types[tidx];
        if wb.type_vts[t.params_start..t.params_start+t.params_len] != params
            || wb.type_vts[t.results_start..t.results_start+t.results_len] != results { return cur, false; }
    }
    if block_type { write_sleb64(out, tidx); } else { write_uleb32(out, tidx); }
    return cur, true;
}

// Handlers branch to labels outside the try_table. Resolve their depths
// before adding the try_table's own label to the control stack.
fn encode_catches(
    doc: const SExprDoc&, wb: const WatBuilder&, first: i64,
    names: const u8[:], starts: const i64[:], lens: const i64[:], out: u8[>..]&,
) -> i64, bool {
    var cur = first;
    var clauses: u8[>..] = [];
    var count: u32 = 0;
    while cur >= 0 {
        var kind: u8 = 0;
        if snode_head_atom(doc, cur, "catch") { kind = 0; }
        else if snode_head_atom(doc, cur, "catch_ref") { kind = 1; }
        else if snode_head_atom(doc, cur, "catch_all") { kind = 2; }
        else if snode_head_atom(doc, cur, "catch_all_ref") { kind = 3; }
        else { break; }
        clauses.push(kind);
        var arg = snode_child(doc, cur, 1);
        if kind < 2 {
            if arg < 0 { return cur, false; }
            let tag, found = wb_find_name(wb, wb.tag_names, snode_text(doc, arg));
            if !found { return cur, false; }
            write_uleb32(clauses, tag);
            arg = doc.nodes[arg].next_sibling;
        }
        if arg < 0 || doc.nodes[arg].next_sibling >= 0 { return cur, false; }
        let depth, ok = find_label_depth(names, starts, lens, snode_text(doc, arg));
        if !ok { return cur, false; }
        write_uleb32(clauses, depth);
        count += 1;
        cur = doc.nodes[cur].next_sibling;
    }
    write_uleb32(out, count);
    out.append(clauses);
    return cur, true;
}

// The encoder already knows which token failed. Keep its index and the
// enclosing list for missing immediates, including nested folded forms.
fn instruction_failure(wb: WatBuilder&, op: i64, arg: i64, list: i64 = -1) -> bool {
    wb.failed_op = op;
    wb.failed_arg = arg;
    wb.failed_list = list;
    return false;
}

fn instruction_error(doc: const SExprDoc&, wb: const WatBuilder&, func: i64,
                     src: WatSource&, err: u8[>..]&) -> bool {
    let head = wb.failed_op;
    if head < 0 { err.append("failed to encode function body"); return false; }
    let op = snode_text(doc,head);
    let list = if wb.failed_list >= 0 { wb.failed_list } else { func };
    let arg = wb.failed_arg;
    let pos = token_offset(doc,list,arg);
    let word = if arg < 0 || doc.nodes[arg].kind != SNodeKind.Atom { "" } else { snode_text(doc,arg) };
    if op == "@metadata.code.branch_hint" {
        let item = doc.nodes[head].next_sibling;
        if item < 0 || doc.nodes[item].kind != SNodeKind.Str {
            return text_error(src,token_offset(doc,list,item),"expected a string",err);
        }
        let next = doc.nodes[item].next_sibling;
        let offset = token_offset(doc,list,next);
        let bytes = snode_text(doc,item);
        if bytes.len != 1 || bytes[0] > 1 { return text_error(src,offset,"invalid value for branch hint",err); }
        if next >= 0 { return text_error(src,offset,"expected an instruction",err); }
        if arg >= 0 {
            return text_error(src,offset,"@metadata.code.branch_hint annotation: duplicate annotation",err);
        }
        return text_error(src,doc.nodes[list].close_offset+1,
            "@metadata.code.branch_hint annotation: must precede an instruction",err);
    }
    if op == "end" || op == "else" {
        format(err,"mismatching labels between end and block at byte offset ",pos);
        return false;
    }
    var kind: const u8[:] = "";
    if op == "local.get" || op == "local.set" || op == "local.tee" { kind = "local"; }
    else if op == "global.get" || op == "global.set" { kind = "global"; }
    else if op == "call" || op == "return_call" || op == "ref.func" { kind = "func"; }
    else if op == "call_ref" || op == "return_call_ref" { kind = "type"; }
    else if op == "br" || op == "br_if" || op == "br_on_null" || op == "br_on_non_null" { kind = "label"; }
    if kind.len != 0 {
        if starts_with(word,"$") { return unknown_name(doc,arg,kind,err); }
        return text_error(src,pos,if integer_token(word) { "invalid u32 number: constant out of range" } else { EXPECT_INDEX },err);
    }
    if op == "v128.const" {
        let shape = doc.nodes[head].next_sibling;
        if arg == shape {
            return text_error(src,pos,"unexpected token, expected one of: `i8x16`, `i16x8`, `i32x4`, `i64x2`, `f32x4`, `f64x2`",err);
        }
        let name = snode_text(doc,shape);
        kind = if name == "i8x16" { "i8" } else if name == "i16x8" { "i16" }
            else if name == "i32x4" { "i32" } else if name == "i64x2" { "i64" } else { "float" };
    } else if op == "i32.const" || op == "i64.const" || op == "f32.const" || op == "f64.const" {
        kind = if op == "i32.const" { "i32" } else if op == "i64.const" { "i64" } else { "float" };
    }
    if kind.len != 0 {
        if kind[0] == 'f' {
            let _,overflow = parse_wat_float(word,52,1023,true);
            let unsigned = if starts_with(word,"+") || starts_with(word,"-") { word[1..] } else { word };
            let range = overflow || (starts_with(unsigned,"nan:0x") && integer_token(unsigned[4..]));
            return text_error(src,pos,if range { "invalid float value: constant out of range" } else { "expected a float" },err);
        }
        if integer_token(word) { return text_error(src,pos,str("invalid ",kind," number: constant out of range"),err); }
        return text_error(src,pos,str("expected a ",kind),err);
    }
    if starts_with(word,"align=") || starts_with(word,"offset=") {
        let align = word[0] == 'a';
        let number = word[if align { 6 } else { 7 }..];
        if !integer_token(number) { return text_error(src,pos,"expected u64 integer constant",err); }
        let _,valid = parse_wat_i64(number);
        if !valid || number[0] == '-' { return text_error(src,pos,"u64 constant out of range",err); }
        if align { return text_error(src,token_offset(doc,list,doc.nodes[arg].next_sibling),"alignment must be a power of two",err); }
    }
    let reason = if integer_token(op) || doc.nodes[head].kind != SNodeKind.Atom { "expected an instruction" }
        else { "unknown operator or unexpected token" };
    return text_error(src,doc.nodes[head].source_offset,reason,err);
}

// A hint targets the opcode after its folded operands, at a byte
// offset from the locals vector at the start of this function body.
fn record_hint(wb: WatBuilder&, offset: i64, hint: i64) {
    if hint < 0 { return; }
    wb.hint_count += 1;
    write_uleb32(wb.hints,offset as u32);
    wb.hints.push(1);
    wb.hints.push(hint as u8);
}

recursive fn encode_wat_instr_seq(
    doc: const SExprDoc&,
    wb: WatBuilder&,
    first_node: i64,
    loc_names: const u8[:],
    loc_entries: const NameEntry[:],
    lbl_names: u8[>..]&,
    lbl_starts: i64[>..<]&,
    lbl_lens: i64[>..<]&,
    out: u8[>..]&,
    parent: i64 = -1,
) -> bool {
    var cur = first_node;
    while cur >= 0 {
        var hint: i64 = -1;
        while snode_head_atom(doc,cur,"@metadata.code.branch_hint") {
            let item = snode_child(doc,cur,1);
            let next = doc.nodes[cur].next_sibling;
            if hint >= 0 || next < 0 || item < 0 || doc.nodes[item].kind != SNodeKind.Str || doc.nodes[item].next_sibling >= 0 {
                return instruction_failure(wb,doc.nodes[cur].first_child,if hint >= 0 { cur } else { -1 },cur);
            }
            let bytes = snode_text(doc,item);
            if bytes.len != 1 || bytes[0] > 1 {
                return instruction_failure(wb,doc.nodes[cur].first_child,-1,cur);
            }
            hint = bytes[0];
            cur = next;
        }
        let node = doc.nodes[cur];
        if node.kind == SNodeKind.List {
            if !encode_single_folded(doc, wb, cur, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out,hint) {
                return false;
            }
            cur = node.next_sibling;
            continue;
        }
        record_hint(wb,out.len,hint);
        // Flat instruction atom
        let head = cur;
        let op = snode_text(doc, cur);
        if op == "block" || op == "loop" || op == "if" || op == "try_table" { record_label(doc,wb,cur); }
        cur = node.next_sibling;
        let next_cur, ok = encode_flat_op(doc, wb, op, cur, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
        if !ok { return instruction_failure(wb,head,next_cur,parent); }
        cur = next_cur;
    }
    return true;
}

recursive fn encode_single_folded(
    doc: const SExprDoc&,
    wb: WatBuilder&,
    list_node: i64,
    loc_names: const u8[:],
    loc_entries: const NameEntry[:],
    lbl_names: u8[>..]&,
    lbl_starts: i64[>..<]&,
    lbl_lens: i64[>..<]&,
    out: u8[>..]&,
    hint: i64 = -1,
) -> bool {
    let head = doc.nodes[list_node].first_child;
    if head < 0 || doc.nodes[head].kind != SNodeKind.Atom { return false; }
    let op = snode_text(doc, head);
    if op == "block" || op == "loop" || op == "try_table" {
        record_hint(wb,out.len,hint);
        record_label(doc,wb,head);
        let arg, valid = encode_flat_op(doc, wb, op, doc.nodes[head].next_sibling, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
        if !valid { return false; }
        let ok = encode_wat_instr_seq(doc, wb, arg, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out, list_node);
        if lbl_starts.len > 0 {
            let _ = lbl_starts.pop();
            let _ = lbl_lens.pop();
        }
        if !ok { return false; }
        out.push(0x0B);
        return true;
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
        let saved = wb.folded.len;
        let next, valid = encode_type_use(doc, wb, arg, true, wb.folded);
        if !valid { return false; }
        arg = next;
        var then_node: i64 = -1;
        var else_node: i64 = -1;
        // Emit condition expressions before (then ...)
        while arg >= 0 {
            if snode_head_atom(doc, arg, "then") {
                if then_node >= 0 { return false; }
                then_node = arg;
            } else if snode_head_atom(doc, arg, "else") {
                if then_node < 0 || else_node >= 0 { return false; }
                else_node = arg;
            } else {
                if then_node >= 0 || doc.nodes[arg].kind != SNodeKind.List { return false; }
                let ok = encode_single_folded(doc, wb, arg, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out);
                if !ok { return false; }
            }
            arg = doc.nodes[arg].next_sibling;
        }
        if then_node < 0 { return false; }
        record_hint(wb,out.len,hint);
        record_label(doc,wb,head);
        out.push(0x04);
        out.append(wb.folded[saved..]);
        wb.folded.resize(saved, 0);
        lbl_starts.push(ls);
        lbl_lens.push(ll);
        if then_node >= 0 {
            let th_body = doc.nodes[doc.nodes[then_node].first_child].next_sibling;
            if !encode_wat_instr_seq(doc, wb, th_body, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out, then_node) { return false; }
        }
        if else_node >= 0 {
            out.push(0x05);
            let el_body = doc.nodes[doc.nodes[else_node].first_child].next_sibling;
            if !encode_wat_instr_seq(doc, wb, el_body, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out, else_node) { return false; }
        }
        if lbl_starts.len > 0 {
            let _ = lbl_starts.pop();
            let _ = lbl_lens.pop();
        }
        out.push(0x0B);
        return true;
    }
    // Parse the immediate before the operands, but emit it after them.
    let imm_start = doc.nodes[head].next_sibling;
    let start = wb.folded.len;
    let rest, ok = encode_flat_op(doc, wb, op, imm_start, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, wb.folded);
    if !ok { return instruction_failure(wb,head,rest,list_node); }
    var operand = rest;
    while operand >= 0 {
        if doc.nodes[operand].kind != SNodeKind.List { return instruction_failure(wb,operand,-1,list_node); }
        if !encode_single_folded(doc, wb, operand, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, out) { return false; }
        operand = doc.nodes[operand].next_sibling;
    }
    record_hint(wb,out.len,hint);
    out.append(wb.folded[start..]);
    wb.folded.resize(start, 0);
    return true;
}

recursive fn encode_flat_op(
    doc: const SExprDoc&,
    wb: WatBuilder&,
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
    if op == "select" && cur >= 0 && snode_head_atom(doc, cur, "result") {
        var types: u8[>..] = [];
        while cur >= 0 && snode_head_atom(doc, cur, "result") {
            var ty = snode_child(doc, cur, 1);
            while ty >= 0 {
                if !write_value_type(doc, wb, ty, types) { return cur, false; }
                ty = doc.nodes[ty].next_sibling;
            }
            cur = doc.nodes[cur].next_sibling;
        }
        out.push(0x1C);
        write_uleb32(out, type_count(types));
        out.append(types);
        return cur, true;
    }
    let sop, is_simple = lookup_simple_opcode(op);
    if is_simple {
        emit_opcode_u16(out, sop);
        return cur, true;
    }
    if op == "block" || op == "loop" || op == "if" || op == "try_table" {
        out.push(if op == "block" { 0x02 } else if op == "loop" { 0x03 } else if op == "if" { 0x04 } else { 0x1F });
        let ls = lbl_names.len;
        var ll: i64 = 0;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && snode_text(doc, cur).len > 0 && snode_text(doc, cur)[0] == '$' {
            let ln = snode_text(doc, cur);
            lbl_names.append(ln);
            ll = ln.len;
            cur = doc.nodes[cur].next_sibling;
        }
        let next, valid = encode_type_use(doc, wb, cur, true, out);
        if !valid { return cur, false; }
        cur = next;
        if op == "try_table" {
            let body, ok = encode_catches(doc, wb, cur, lbl_names, lbl_starts, lbl_lens, out);
            if !ok { return cur, false; }
            cur = body;
        }
        lbl_starts.push(ls);
        lbl_lens.push(ll);
        return cur, true;
    }
    if op == "else" || op == "end" {
        // Preserve unbalanced control tokens for the binary decoder.
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && starts_with(snode_text(doc, cur), "$") {
            let depth, ok = find_label_depth(lbl_names, lbl_starts, lbl_lens, snode_text(doc, cur));
            if lbl_starts.len != 0 && (!ok || depth != 0) { return cur, false; }
            cur = doc.nodes[cur].next_sibling;
        }
        if op == "else" { out.push(0x05); return cur, true; }
        out.push(0x0B);
        if lbl_starts.len == 0 { return cur,true; }
        let _ = lbl_starts.pop();
        let _ = lbl_lens.pop();
        return cur, true;
    }
    if op == "i32.const" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let v, ok = parse_wat_int(snode_text(doc, cur), 32);
        if !ok { return cur, false; }
        out.push(0x41);
        write_sleb64(out, (v as! i32));
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "i64.const" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let v, ok = parse_wat_i64(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x42);
        write_sleb64(out, v);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "f32.const" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let b, ok = parse_wat_f32_bits(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x43);
        binary::write_u32le(out, b);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "f64.const" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let b, ok = parse_wat_f64_bits(snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0x44);
        binary::write_u64le(out, b);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "local.get" || op == "local.set" || op == "local.tee" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let idx, ok = find_local_idx(loc_names, loc_entries, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "local.get" { 0x20 } else if op == "local.set" { 0x21 } else { 0x22 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "global.get" || op == "global.set" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.global_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "global.get" { 0x23 } else { 0x24 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "call" || op == "return_call" || op == "ref.func" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.func_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "call" { 0x10 } else if op == "return_call" { 0x12 } else { 0xD2 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "call_ref" || op == "return_call_ref" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.type_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "call_ref" { 0x14 } else { 0x15 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "br" || op == "br_if" || op == "br_on_null" || op == "br_on_non_null" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let d, ok = find_label_depth(lbl_names, lbl_starts, lbl_lens, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "br" { 0x0C } else if op == "br_if" { 0x0D } else if op == "br_on_null" { 0xD5 } else { 0xD6 });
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
    if op == "cont.new" || op == "cont.bind" || op == "resume" || op == "resume_throw"
        || op == "resume_throw_ref" || op == "switch" {
        if cur < 0 { return cur, false; }
        let ty, found = wb_find_name(wb, wb.type_names, snode_text(doc, cur));
        if !found { return cur, false; }
        let opcode: u8 = if op == "cont.new" { 0xE0 } else if op == "cont.bind" { 0xE1 }
            else if op == "resume" { 0xE3 } else if op == "resume_throw" { 0xE4 }
            else if op == "resume_throw_ref" { 0xE5 } else { 0xE6 };
        out.push(opcode);
        write_uleb32(out, ty);
        cur = doc.nodes[cur].next_sibling;
        if opcode == 0xE1 || opcode == 0xE4 || opcode == 0xE6 {
            if cur < 0 { return cur, false; }
            let name = snode_text(doc, cur);
            if opcode == 0xE1 {
                let idx, ok = wb_find_name(wb, wb.type_names, name);
                if !ok { return cur, false; }
                write_uleb32(out, idx);
            } else {
                let idx, ok = wb_find_name(wb, wb.tag_names, name);
                if !ok { return cur, false; }
                write_uleb32(out, idx);
            }
            cur = doc.nodes[cur].next_sibling;
        }
        if opcode >= 0xE3 && opcode <= 0xE5 {
            var handlers: u8[>..] = [];
            var n: u32 = 0;
            while cur >= 0 && snode_head_atom(doc, cur, "on") {
                if snode_child_count(doc, cur) != 3 { return cur, false; }
                let tag, ok = wb_find_name(wb, wb.tag_names, snode_text(doc, snode_child(doc, cur, 1)));
                if !ok { return cur, false; }
                let target = snode_child(doc, cur, 2);
                let switching = snode_is_atom(doc, target, "switch");
                handlers.push(if switching { 1 } else { 0 });
                write_uleb32(handlers, tag);
                if !switching {
                    let label, valid = find_label_depth(lbl_names, lbl_starts, lbl_lens, snode_text(doc, target));
                    if !valid { return cur, false; }
                    write_uleb32(handlers, label);
                }
                n += 1;
                cur = doc.nodes[cur].next_sibling;
            }
            write_uleb32(out, n);
            out.append(handlers);
        }
        return cur, true;
    }
    if op == "throw" || op == "suspend" {
        if cur < 0 { return cur, false; }
        let idx, ok = wb_find_name(wb, wb.tag_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(if op == "throw" { 0x08 } else { 0xE2 });
        write_uleb32(out, idx);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "memory.init" || op == "data.drop" {
        wb.needs_data_count = true;
        if cur < 0 { return cur, false; }
        var mem: u32 = 0;
        let next = doc.nodes[cur].next_sibling;
        if op == "memory.init" && next >= 0 && doc.nodes[next].kind == SNodeKind.Atom {
            let _, has_data = wb_find_name(wb, wb.data_names, snode_text(doc, next));
            if has_data {
                let m, ok = wb_find_name(wb, wb.mem_names, snode_text(doc, cur));
                if !ok { return cur, false; }
                mem = m;
                cur = next;
            }
        }
        let idx, ok = wb_find_name(wb, wb.data_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0xFC);
        out.push(if op == "memory.init" { 8 } else { 9 });
        write_uleb32(out, idx);
        if op == "memory.init" { write_uleb32(out, mem); }
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "memory.size" || op == "memory.grow" || op == "memory.fill" || op == "memory.copy" {
        if op == "memory.grow" || op == "memory.size" {
            out.push(if op == "memory.size" { 0x3F } else { 0x40 });
        } else {
            out.push(0xFC);
            out.push(if op == "memory.fill" { 11 } else { 10 });
        }
        let count: i64 = if op == "memory.copy" { 2 } else { 1 };
        for _ in count {
            var mem: u32 = 0;
            if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
                let m, ok = wb_find_name(wb, wb.mem_names, snode_text(doc, cur));
                if ok { mem = m; cur = doc.nodes[cur].next_sibling; }
            }
            write_uleb32(out, mem);
        }
        return cur, true;
    }
    if op == "call_indirect" || op == "return_call_indirect" {
        var table: u32 = 0;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let t, ok = wb_find_name(wb, wb.table_names, snode_text(doc, cur));
            if ok { table = t; cur = doc.nodes[cur].next_sibling; }
        }
        out.push(if op == "call_indirect" { 0x11 } else { 0x13 });
        let next, ok = encode_type_use(doc, wb, cur, false, out);
        if !ok { return cur, false; }
        cur = next;
        write_uleb32(out, table);
        return cur, true;
    }
    if op == "table.init" || op == "elem.drop" {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        var table: u32 = 0;
        let next = doc.nodes[cur].next_sibling;
        if op == "table.init" && next >= 0 && doc.nodes[next].kind == SNodeKind.Atom {
            let _, second = wb_find_name(wb, wb.elem_names, snode_text(doc, next));
            if second {
                let t, ok = wb_find_name(wb, wb.table_names, snode_text(doc, cur));
                if !ok { return cur, false; }
                table = t;
                cur = next;
            }
        }
        let idx, ok = wb_find_name(wb, wb.elem_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        out.push(0xFC);
        out.push(if op == "table.init" { 12 } else { 13 });
        write_uleb32(out, idx);
        if op == "table.init" { write_uleb32(out, table); }
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "table.copy" {
        var dst: u32 = 0;
        var src: u32 = 0;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let d, has_dst = wb_find_name(wb, wb.table_names, snode_text(doc, cur));
            if has_dst {
                cur = doc.nodes[cur].next_sibling;
                if cur < 0 { return cur, false; }
                let t, ok = wb_find_name(wb, wb.table_names, snode_text(doc, cur));
                if !ok { return cur, false; }
                dst = d;
                src = t;
                cur = doc.nodes[cur].next_sibling;
            }
        }
        out.push(0xFC);
        out.push(14);
        write_uleb32(out, dst);
        write_uleb32(out, src);
        return cur, true;
    }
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
    if starts_with(op, "struct.") || starts_with(op, "array.") || op == "ref.get_desc" {
        let gc = aggregate_opcode(op);
        if gc < 0 { return cur, false; }
        out.push(0xFB);
        out.push(gc as u8);
        if gc == 15 { return cur, true; }
        if cur < 0 { return cur, false; }
        let ty, ok = wb_find_name(wb, wb.type_names, snode_text(doc, cur));
        if !ok { return cur, false; }
        write_uleb32(out, ty);
        cur = doc.nodes[cur].next_sibling;
        if (gc >= 2 && gc <= 5) || (gc >= 8 && gc <= 10) || (gc >= 17 && gc <= 19) {
            if cur < 0 { return cur, false; }
            let name = snode_text(doc, cur);
            var second: u32 = 0;
            if gc == 9 || gc == 18 {
                let idx, found = wb_find_name(wb, wb.data_names, name);
                if !found { return cur, false; }
                wb.needs_data_count = true;
                second = idx;
            } else if gc == 10 || gc == 19 {
                let idx, found = wb_find_name(wb, wb.elem_names, name);
                if !found { return cur, false; }
                second = idx;
            } else if gc >= 2 && gc <= 5 && starts_with(name, "$") {
                if ty >= wb.types.len { return cur, false; }
                let t = wb.types[ty];
                let idx, found = wb_find_name(wb, wb.field_names[t.field_start..t.field_start + t.field_len], name);
                if !found { return cur, false; }
                second = idx;
            } else if gc == 17 {
                let idx, found = wb_find_name(wb, wb.type_names, name);
                if !found { return cur, false; }
                second = idx;
            } else {
                let idx, valid = parse_wat_int(name, 32);
                if !valid || idx < 0 { return cur, false; }
                second = idx as u32;
            }
            write_uleb32(out, second);
            cur = doc.nodes[cur].next_sibling;
        }
        return cur, true;
    }
    if op == "ref.test" || op == "ref.cast" || op == "ref.cast_desc_eq" {
        var ht: u8[>..] = [];
        let nullable, ok = write_cast_type(doc, wb, cur, ht);
        if !ok { return cur, false; }
        var code: u8 = if op == "ref.test" { 20 } else if op == "ref.cast" { 22 } else { 35 };
        if nullable { code += 1; }
        out.push(0xFB);
        out.push(code);
        out.append(ht);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "br_on_cast" || op == "br_on_cast_fail" || op == "br_on_cast_desc_eq" || op == "br_on_cast_desc_eq_fail" {
        if cur < 0 { return cur, false; }
        let depth, found = find_label_depth(lbl_names, lbl_starts, lbl_lens, snode_text(doc, cur));
        if !found { return cur, false; }
        var ht: u8[>..] = [];
        cur = doc.nodes[cur].next_sibling;
        let src_null, ok1 = write_cast_type(doc, wb, cur, ht);
        if !ok1 { return cur, false; }
        cur = doc.nodes[cur].next_sibling;
        let dst_null, ok2 = write_cast_type(doc, wb, cur, ht);
        if !ok2 { return cur, false; }
        var flags: u8 = if src_null { 1 } else { 0 };
        if dst_null { flags |= 2; }
        out.push(0xFB);
        out.push(if op == "br_on_cast" { 24 } else if op == "br_on_cast_fail" { 25 } else if op == "br_on_cast_desc_eq" { 37 } else { 38 });
        out.push(flags);
        write_uleb32(out, depth);
        out.append(ht);
        return doc.nodes[cur].next_sibling, true;
    }
    if op == "ref.null" {
        out.push(0xD0);
        if cur < 0 || !write_heap_type(doc, wb, cur, out) { return cur, false; }
        return doc.nodes[cur].next_sibling, true;
    }
    let sub = simd_opcode(op);
    let lane_mem = sub >= 84 && sub <= 91;
    let vector_mem = (sub >= 0 && sub <= 11) || lane_mem || sub == 92 || sub == 93;
    if sub >= 0 {
        out.push(0xFD);
        write_uleb32(out, sub as u32);
        if sub == 12 {
            let v, next, ok = vector_literal(doc, cur, false);
            if !ok { return next, false; }
            binary::write_u64le(out, v.lo);
            binary::write_u64le(out, v.hi);
            return next, true;
        }
        if sub == 13 { return write_lane_indices(doc, cur, 16, out); }
        if sub >= 21 && sub <= 34 { return write_lane_indices(doc, cur, 1, out); }
        if !vector_mem { return cur, true; }
    }
    // Memory load/store with optional offset=N align=N
    let mop, nat_align, is_mem = lookup_mem_opcode(op);
    let atomic = atomic_opcode(op);
    if atomic >= 0 {
        out.push(0xFE);
        write_uleb32(out, atomic as u32);
        if atomic == 3 { out.push(0); return cur, true; }
    }
    if is_mem || vector_mem || atomic >= 0 {
        var mem: u32 = 0;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let m, ok = wb_find_name(wb, wb.mem_names, snode_text(doc, cur));
            // A lone numeric immediate on a lane load/store is the lane.
            let next = doc.nodes[cur].next_sibling;
            var has_lane = false;
            if lane_mem && next >= 0 && doc.nodes[next].kind == SNodeKind.Atom {
                let t = snode_text(doc, next);
                has_lane = starts_with(t, "offset=") || starts_with(t, "align=") || (t.len > 0 && t[0] >= '0' && t[0] <= '9');
            }
            if ok && (!lane_mem || has_lane) { mem = m; cur = next; }
        }
        var align: u32 = nat_align;
        if atomic >= 0 { align = wval::natural_align_log2(0xFE00 | (atomic as u16)); }
        if vector_mem { align = wval::natural_align_log2(0xFD00 | (sub as u16)); }
        var offset: u64 = 0;
        while cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let tok = snode_text(doc, cur);
            if starts_with(tok, "offset=") {
                let v, ok = parse_wat_i64(tok[7..]);
                if !ok || tok[7] == '-' { return cur, false; }
                offset = v as! u64;
                cur = doc.nodes[cur].next_sibling;
            } else if starts_with(tok, "align=") {
                let v, ok = parse_wat_i64(tok[6..]);
                var p = v as! u64;
                if !ok || tok[6] == '-' || p == 0 || (p & (p - 1)) != 0 { return cur, false; }
                align = 0;
                while p > 1 { p >>= 1; align += 1; }
                cur = doc.nodes[cur].next_sibling;
            } else {
                break;
            }
        }
        if is_mem { out.push(mop); }
        if mem != 0 { align |= 0x40; }
        write_uleb32(out, align);
        if mem != 0 { write_uleb32(out, mem); }
        write_uleb64(out, offset);
        if lane_mem { return write_lane_indices(doc, cur, 1, out); }
        return cur, true;
    }
    return cur, false;
}

// Resolve elements after all declarations, since a table can refer to
// functions defined later in the module.
fn encode_element(doc: const SExprDoc&, wb: WatBuilder&, node: i64, inline_table: i64, is64: bool, inline_type: i64) -> bool {
    var cur = snode_child(doc, node, 1);
    var mode: u8 = 1;
    var table: u32 = 0;
    var offset: i64 = -1;
    var elem_type: u8 = 0x70;
    var expressions = false;
    var typed_element: i64 = -1;
    if inline_table >= 0 {
        table = inline_table as u32;
        mode = if table == 0 { 0 } else { 2 };
        expressions = cur >= 0 && doc.nodes[cur].kind == SNodeKind.List;
        if snode_head_atom(doc, inline_type, "ref") {
            typed_element = inline_type;
        } else {
            let vt, ok = encode_valtype_atom(snode_text(doc, inline_type));
            if !ok { return false; }
            elem_type = vt;
        }
        if typed_element >= 0 || elem_type != 0x70 { expressions = true; }
    } else {
        if doc.legacy_segments && cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
            let idx, found = wb_find_name(wb, wb.table_names, snode_text(doc, cur));
            if !found { return false; }
            table = idx;
            cur = doc.nodes[cur].next_sibling;
        } else if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && starts_with(snode_text(doc, cur), "$") {
            cur = doc.nodes[cur].next_sibling;
        }
        if cur >= 0 && snode_is_atom(doc, cur, "declare") {
            mode = 3;
            cur = doc.nodes[cur].next_sibling;
        } else {
            if cur >= 0 && snode_head_atom(doc, cur, "table") {
                let name = snode_child(doc, cur, 1);
                if name < 0 { return false; }
                let t, ok = wb_find_name(wb, wb.table_names, snode_text(doc, name));
                if !ok { return false; }
                table = t;
                // An explicit table use keeps its index even for table zero.
                mode = 2;
                cur = doc.nodes[cur].next_sibling;
                if cur < 0 || doc.nodes[cur].kind != SNodeKind.List { return false; }
            }
            if cur >= 0 && doc.nodes[cur].kind == SNodeKind.List && !snode_head_atom(doc, cur, "ref") {
                offset = cur;
                if mode != 2 { mode = if table == 0 { 0 } else { 2 }; }
                cur = doc.nodes[cur].next_sibling;
            }
        }
        if cur >= 0 && snode_is_atom(doc, cur, "func") {
            cur = doc.nodes[cur].next_sibling;
        } else if cur >= 0 && snode_head_atom(doc, cur, "ref") {
            typed_element = cur;
            expressions = true;
            cur = doc.nodes[cur].next_sibling;
        } else if cur >= 0 {
            let vt, ok = encode_valtype_atom(snode_text(doc, cur));
            if ok && vt <= 0x70 {
                expressions = true;
                elem_type = vt;
                cur = doc.nodes[cur].next_sibling;
            }
        }
    }
    if mode == 0 && (elem_type != 0x70 || typed_element >= 0) { mode = 2; }
    wb.elem_bytes.push(if expressions { mode | 4 } else { mode });
    if mode == 2 { write_uleb32(wb.elem_bytes, table); }
    var empty_names: u8[>..] = [];
    var empty_entries: NameEntry[>..] = [];
    var ln: u8[>..] = [];
    var ls: i64[>..<] = [];
    var ll: i64[>..<] = [];
    if inline_table >= 0 {
        wb.elem_bytes.push(if is64 { 0x42 } else { 0x41 });
        wb.elem_bytes.push(0);
        wb.elem_bytes.push(0x0B);
    } else if offset >= 0 {
        if snode_head_atom(doc, offset, "offset") {
            if !encode_wat_instr_seq(doc, wb, snode_child(doc, offset, 1), empty_names, empty_entries, ln, ls, ll, wb.elem_bytes) { return false; }
        } else if !encode_single_folded(doc, wb, offset, empty_names, empty_entries, ln, ls, ll, wb.elem_bytes) { return false; }
        wb.elem_bytes.push(0x0B);
    }
    if typed_element >= 0 {
        if !write_value_type(doc, wb, typed_element, wb.elem_bytes) { return false; }
    } else if mode != 0 { wb.elem_bytes.push(if expressions { elem_type } else { 0 }); }
    var n: u32 = 0;
    var item = cur;
    while item >= 0 { n += 1; item = doc.nodes[item].next_sibling; }
    write_uleb32(wb.elem_bytes, n);
    while cur >= 0 {
        if expressions {
            if inline_table >= 0 && doc.nodes[cur].kind == SNodeKind.Atom {
                let idx, ok = wb_find_name(wb, wb.func_names, snode_text(doc, cur));
                if !ok { return false; }
                wb.elem_bytes.push(0xD2);
                write_uleb32(wb.elem_bytes, idx);
            } else if snode_head_atom(doc, cur, "item") {
                if !encode_wat_instr_seq(doc, wb, snode_child(doc, cur, 1), empty_names, empty_entries, ln, ls, ll, wb.elem_bytes) { return false; }
            } else if !encode_single_folded(doc, wb, cur, empty_names, empty_entries, ln, ls, ll, wb.elem_bytes) { return false; }
            wb.elem_bytes.push(0x0B);
        } else {
            let idx, ok = wb_find_name(wb, wb.func_names, snode_text(doc, cur));
            if !ok { return false; }
            write_uleb32(wb.elem_bytes, idx);
        }
        cur = doc.nodes[cur].next_sibling;
    }
    wb.elem_count += 1;
    return true;
}

fn write_data_strings(doc: const SExprDoc&, first: i64, wb: WatBuilder&) -> i64 {
    var payload: u8[>..] = [];
    var cur = first;
    while cur >= 0 {
        if doc.nodes[cur].kind != SNodeKind.Str { return -1; }
        payload.append(snode_text(doc, cur));
        cur = doc.nodes[cur].next_sibling;
    }
    write_uleb32(wb.data_bytes, payload.len as u32);
    wb.data_bytes.append(payload);
    wb.data_count += 1;
    return payload.len;
}

fn write_data_target(wb: WatBuilder&, mem: u32) {
    if mem == 0 { wb.data_bytes.push(0); }
    else { wb.data_bytes.push(2); write_uleb32(wb.data_bytes, mem); }
}

fn wat_natural(doc: const SExprDoc&, node: i64) -> u64, bool {
    if node < 0 || doc.nodes[node].kind != SNodeKind.Atom { return 0, false; }
    let text = snode_text(doc, node);
    if text.len == 0 || text[0] == '-' || text[0] == '+' { return 0, false; }
    let n, ok = parse_wat_i64(text);
    return n as! u64, ok;
}

// Imported and defined memories use the same limits and page-size flags.
// A negative memory index denotes an import, which cannot have inline data.
fn write_memory_type(doc: const SExprDoc&, wb: WatBuilder&, first: i64, memory: i64, out: u8[>..]&) -> bool {
    var cur = first;
    let wide = cur >= 0 && snode_is_atom(doc, cur, "i64");
    if wide || (cur >= 0 && snode_is_atom(doc, cur, "i32")) { cur = doc.nodes[cur].next_sibling; }
    var flags: u8 = if wide { 4 } else { 0 };
    var min: u64 = 0;
    var max: u64 = 0;
    let inline_data = cur >= 0 && doc.nodes[cur].kind == SNodeKind.List;
    if !inline_data {
        let n, valid = wat_natural(doc, cur);
        if !valid { return false; }
        min = n;
        cur = doc.nodes[cur].next_sibling;
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && !snode_is_atom(doc, cur, "shared") {
            let m, ok = wat_natural(doc, cur);
            if !ok { return false; }
            max = m;
            flags |= 1;
            cur = doc.nodes[cur].next_sibling;
        }
        if cur >= 0 && snode_is_atom(doc, cur, "shared") {
            flags |= 2;
            cur = doc.nodes[cur].next_sibling;
        }
    }
    var log2: u32 = 16;
    if cur >= 0 && snode_head_atom(doc, cur, "pagesize") {
        let bytes, ok = wat_natural(doc, snode_child(doc, cur, 1));
        if !ok || snode_child_count(doc, cur) != 2 || bytes == 0 || (bytes & (bytes - 1)) != 0 { return false; }
        log2 = 0;
        while ((1 as u64) << log2) != bytes { log2 += 1; }
        flags |= 8;
        cur = doc.nodes[cur].next_sibling;
    }
    if inline_data {
        if memory < 0 || cur < 0 || !snode_head_atom(doc, cur, "data") { return false; }
        write_data_target(wb, memory as u32);
        wb.data_bytes.push(if wide { 0x42 } else { 0x41 });
        wb.data_bytes.push(0);
        wb.data_bytes.push(0x0B);
        let size = write_data_strings(doc, snode_child(doc, cur, 1), wb);
        if size < 0 { return false; }
        min = if size == 0 { 0 } else { 1 + (((size - 1) as u64) >> log2) };
        max = min;
        flags |= 1;
        cur = doc.nodes[cur].next_sibling;
    }
    if cur >= 0 { return false; }
    out.push(flags);
    write_uleb64(out, min);
    if (flags & 1) != 0 { write_uleb64(out, max); }
    if (flags & 8) != 0 { write_uleb32(out, log2); }
    return true;
}

// Inline imports use the same descriptor encoder as explicit imports.
// An inline export is recognized only for (export "name"). Otherwise
// the enclosing field parser diagnoses the unexpected list in its own grammar.
fn check_inline_exports(doc: const SExprDoc&, field: i64, src: WatSource&, err: u8[>..]&) -> bool {
    var n = snode_child(doc,field,1);
    if n >= 0 && doc.nodes[n].kind == SNodeKind.Atom && starts_with(snode_text(doc,n),"$") {
        n = doc.nodes[n].next_sibling;
    }
    while n >= 0 && snode_head_atom(doc,n,"export") {
        let name = snode_child(doc,n,1);
        if name < 0 || doc.nodes[name].kind != SNodeKind.Str || doc.nodes[name].next_sibling != -1 {
            let at = doc.nodes[n].source_offset;
            let head = doc.nodes[doc.nodes[n].first_child].source_offset;
            if snode_head_atom(doc,field,"table") {
                return text_error(src,at,"unexpected token, expected one of: `shared`, `i32`, `i64`, reftype, u64",err);
            }
            if snode_head_atom(doc,field,"memory") { return text_error(src,head,"expected keyword `data`",err); }
            if snode_head_atom(doc,field,"global") { return text_error(src,head,"unexpected token, expected `ref` or `shared`",err); }
            if snode_head_atom(doc,field,"tag") { return text_error(src,at,"expected `)`",err); }
            return text_error(src,head,"unknown operator or unexpected token",err);
        }
        if !wdec::is_valid_utf8(snode_text(doc,name)) {
            return text_error(src,doc.nodes[name].close_offset,"malformed UTF-8 encoding",err);
        }
        n = doc.nodes[n].next_sibling;
    }
    return true;
}

fn inline_import(doc: const SExprDoc&, field: i64) -> i64 {
    if !snode_head_atom(doc, field, "func") && !snode_head_atom(doc, field, "global")
        && !snode_head_atom(doc, field, "memory") && !snode_head_atom(doc, field, "table")
        && !snode_head_atom(doc, field, "tag") { return -1; }
    var n = snode_child(doc, field, 1);
    if n >= 0 && doc.nodes[n].kind == SNodeKind.Atom && starts_with(snode_text(doc, n), "$") {
        n = doc.nodes[n].next_sibling;
    }
    while n >= 0 && snode_head_atom(doc, n, "export") { n = doc.nodes[n].next_sibling; }
    if n >= 0 && snode_head_atom(doc, n, "import") { return n; }
    return -1;
}

// A shared descriptor introduces one index per item. Even an empty group
// contributes its implicit function type to the module's type section.
fn write_import_descriptor(src: WatSource&, doc: const SExprDoc&, wb: WatBuilder&, dnode: i64, abbrev: i64, count: u32, err: u8[>..]&) -> bool {
    if snode_head_atom(doc, dnode, "func") {
        var fa = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
        wb_add_decl(doc,wb,wb.func_names,dnode,wb.imported_funcs);
        if fa >= 0 && doc.nodes[fa].kind == SNodeKind.Atom && snode_text(doc, fa).len > 0 && snode_text(doc, fa)[0] == '$' {
            fa = doc.nodes[fa].next_sibling;
        }
        if abbrev >= 0 { fa = doc.nodes[abbrev].next_sibling; }
        let exact = fa >= 0 && snode_head_atom(doc, fa, "exact");
        if exact {
            if doc.nodes[fa].next_sibling >= 0 { return false; }
            fa = snode_child(doc, fa, 1);
        }
        var params: u8[>..] = [];
        var results: u8[>..] = [];
        var has_type_ref = false;
        var tidx: u32 = 0;
        wb.local_name_count += parameter_names(doc,fa,wb.imported_funcs,count,wb.local_name_maps);
        while fa >= 0 {
            if snode_head_atom(doc, fa, "type") {
                let tn = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                if tn >= 0 { let t, ok = wb_find_name(wb, wb.type_names, snode_text(doc, tn)); if ok { tidx = t; has_type_ref = true; } }
            } else if snode_head_atom(doc, fa, "param") {
                var pc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                while pc >= 0 { let t = snode_text(doc, pc); if !starts_with(t, "$") && !write_value_type(doc, wb, pc, params) { return text_error(src,doc.nodes[pc].source_offset,EXPECT_VALUE,err); } pc = doc.nodes[pc].next_sibling; }
            } else if snode_head_atom(doc, fa, "result") {
                var rc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                while rc >= 0 { if !write_value_type(doc, wb, rc, results) { return text_error(src,doc.nodes[rc].source_offset,EXPECT_VALUE,err); } rc = doc.nodes[rc].next_sibling; }
            }
            fa = doc.nodes[fa].next_sibling;
        }
        if !has_type_ref { tidx = wb_intern_func_type(wb, params, results); }
        wb.import_bytes.push(if exact { 0x20 } else { 0x00 });
        write_uleb32(wb.import_bytes, tidx);
        wb.imported_funcs += count;
    } else if snode_head_atom(doc, dnode, "tag") {
        var ta = snode_child(doc, dnode, 1);
        wb_add_decl(doc,wb,wb.tag_names,dnode,wb.imported_tags);
        if ta >= 0 && starts_with(snode_text(doc, ta), "$") {
            ta = doc.nodes[ta].next_sibling;
        }
        if abbrev >= 0 { ta = doc.nodes[abbrev].next_sibling; }
        wb.import_bytes.push(4);
        wb.import_bytes.push(0);
        let rest, valid = encode_type_use(doc, wb, ta, false, wb.import_bytes, true);
        if !valid || rest >= 0 { err.append("invalid imported tag signature"); return false; }
        wb.imported_tags += count;
    } else if snode_head_atom(doc, dnode, "memory") {
        var ma = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
        wb_add_decl(doc,wb,wb.mem_names,dnode,wb.imported_mems);
        if ma >= 0 && doc.nodes[ma].kind == SNodeKind.Atom && snode_text(doc, ma)[0] == '$' {
            ma = doc.nodes[ma].next_sibling;
        }
        if abbrev >= 0 { ma = doc.nodes[abbrev].next_sibling; }
        wb.import_bytes.push(0x02);
        if !write_memory_type(doc, wb, ma, -1, wb.import_bytes) {
            err.append("invalid imported memory type"); return false;
        }
        wb.imported_mems += count;
    } else if snode_head_atom(doc, dnode, "table") {
        var ta = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
        wb_add_decl(doc,wb,wb.table_names,dnode,wb.imported_tables);
        if ta >= 0 && doc.nodes[ta].kind == SNodeKind.Atom && snode_text(doc, ta)[0] == '$' {
            ta = doc.nodes[ta].next_sibling;
        }
        if abbrev >= 0 { ta = doc.nodes[abbrev].next_sibling; }
        let is64 = ta >= 0 && snode_is_atom(doc, ta, "i64");
        if is64 || (ta >= 0 && snode_is_atom(doc, ta, "i32")) { ta = doc.nodes[ta].next_sibling; }
        if ta < 0 { err.append("missing table limits"); return false; }
        let min_t, valid = parse_wat_i64(snode_text(doc, ta));
        if !valid { err.append("invalid table minimum"); return false; }
        ta = doc.nodes[ta].next_sibling;
        var has_max = false;
        var max_t: u64 = 0;
        if ta >= 0 {
            let v, ok = parse_wat_i64(snode_text(doc, ta));
            if ok { has_max = true; max_t = v as! u64; ta = doc.nodes[ta].next_sibling; }
        }
        wb.import_bytes.push(0x01);
        if !write_value_type(doc, wb, ta, wb.import_bytes) { err.append("invalid table type"); return false; }
        var flags: u8 = if is64 { 4 } else { 0 };
        if has_max { flags |= 1; }
        wb.import_bytes.push(flags);
        write_uleb64(wb.import_bytes, min_t as! u64);
        if has_max { write_uleb64(wb.import_bytes, max_t); }
        wb.imported_tables += count;
    } else if snode_head_atom(doc, dnode, "global") {
        var ga = doc.nodes[doc.nodes[dnode].first_child].next_sibling;
        wb_add_decl(doc,wb,wb.global_names,dnode,wb.imported_globals);
        if ga >= 0 && doc.nodes[ga].kind == SNodeKind.Atom && snode_text(doc, ga)[0] == '$' {
            ga = doc.nodes[ga].next_sibling;
        }
        if abbrev >= 0 { ga = doc.nodes[abbrev].next_sibling; }
        wb.import_bytes.push(0x03);
        let is_mut = ga >= 0 && snode_head_atom(doc, ga, "mut");
        let vnode = if is_mut { snode_child(doc, ga, 1) } else { ga };
        if !write_value_type(doc, wb, vnode, wb.import_bytes) {
            return text_error(src,token_offset(doc,if is_mut { ga } else { dnode },vnode),EXPECT_VALUE,err);
        }
        wb.import_bytes.push(if is_mut { 1 } else { 0 });
        wb.imported_globals += count;
    } else { return text_error(src,token_offset(doc,dnode,doc.nodes[dnode].first_child),EXPECT_EXTERNAL,err); }
    return true;
}

fn write_compact_imports(src: WatSource&, doc: const SExprDoc&, wb: WatBuilder&, first: i64, err: u8[>..]&) -> bool {
    var shared = first;
    var count: u32 = 0;
    while shared >= 0 && snode_head_atom(doc, shared, "item") {
        count += 1;
        shared = doc.nodes[shared].next_sibling;
    }
    wb.import_bytes.push(0); // empty field name introduces the group
    if shared >= 0 {
        if doc.nodes[shared].next_sibling >= 0 { return false; }
        let id = snode_child(doc, shared, 1);
        if id >= 0 && starts_with(snode_text(doc, id), "$") { return false; }
        wb.import_bytes.push(0x7E);
        if !write_import_descriptor(src, doc, wb, shared, -1, count, err) { return false; }
    } else { wb.import_bytes.push(0x7F); }
    write_uleb32(wb.import_bytes, count);
    var item = first;
    while item != shared {
        let name = snode_child(doc, item, 1);
        if name < 0 || doc.nodes[name].kind != SNodeKind.Str { return false; }
        write_name(wb.import_bytes, snode_text(doc, name));
        let desc = doc.nodes[name].next_sibling;
        if shared >= 0 {
            if desc >= 0 { return false; }
        } else {
            if desc < 0 || doc.nodes[desc].next_sibling >= 0 { return false; }
            if !write_import_descriptor(src, doc, wb, desc, -1, 1, err) { return false; }
        }
        item = doc.nodes[item].next_sibling;
    }
    return true;
}

// Encode each body immediately after its signature. An implicit block
// or indirect-call type precedes the next function's implicit signature.
fn encode_func_body(doc: const SExprDoc&, wb: WatBuilder&, fnode: i64, type_idx: u32, fidx: u32,
                    code: u8[>..]&, err: u8[>..]&, src: WatSource&) -> bool {
    var loc_names: u8[>..] = [];
    var loc_entries: NameEntry[>..] = [];
    var decl_locals: u8[>..] = [];
    var local_count: u32 = 0;
    var run_length: u32 = 0;
    var run_type: u8[>..] = [];
    var current_type: u8[>..] = [];
    var local_idx: u32 = 0;
    var saw_local = false;

    var fa = doc.nodes[doc.nodes[fnode].first_child].next_sibling;
    if fa >= 0 && doc.nodes[fa].kind == SNodeKind.Atom && snode_text(doc, fa)[0] == '$' {
        fa = doc.nodes[fa].next_sibling;
    }
    while fa >= 0 {
        if saw_local && (snode_head_atom(doc, fa, "param") || snode_head_atom(doc, fa, "result")
            || snode_head_atom(doc, fa, "type") || snode_head_atom(doc, fa, "export")) {
            err.append("signature after local declaration"); return false;
        }
        if snode_head_atom(doc, fa, "export") || snode_head_atom(doc, fa, "type") || snode_head_atom(doc, fa, "result") {
            fa = doc.nodes[fa].next_sibling;
        } else if snode_head_atom(doc, fa, "param") {
            var pc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
            if doc.nodes[fa].debug_name >= 0 && pc >= 0 && !starts_with(snode_text(doc,pc),"$") {
                loc_entries.push(NameEntry { idx: local_idx, attr: doc.nodes[fa].debug_name, .. });
            }
            while pc >= 0 {
                let t = snode_text(doc, pc);
                if t.len > 0 && t[0] == '$' {
                    let _, duplicate = find_local_idx(loc_names, loc_entries, t);
                    if duplicate { format(err,"duplicate local identifier at byte offset ",doc.nodes[pc].source_offset); return false; }
                    let st = loc_names.len; loc_names.append(t);
                    loc_entries.push(NameEntry { name_start: st, name_len: t.len, idx: local_idx, attr: doc.nodes[fa].debug_name });
                } else {
                    local_idx += 1;
                }
                pc = doc.nodes[pc].next_sibling;
            }
            fa = doc.nodes[fa].next_sibling;
        } else if snode_head_atom(doc, fa, "local") {
            if !saw_local && local_idx == 0 && type_idx < wb.types.len {
                let sig = wb.types[type_idx];
                local_idx = type_count(wb.type_vts[sig.params_start..sig.params_start + sig.params_len]);
            }
            saw_local = true;
            var lc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
            if doc.nodes[fa].debug_name >= 0 && lc >= 0 && !starts_with(snode_text(doc,lc),"$") {
                loc_entries.push(NameEntry { idx: local_idx, attr: doc.nodes[fa].debug_name, .. });
            }
            while lc >= 0 {
                let t = snode_text(doc, lc);
                if t.len > 0 && t[0] == '$' {
                    let _, duplicate = find_local_idx(loc_names, loc_entries, t);
                    if duplicate { format(err,"duplicate local identifier at byte offset ",doc.nodes[lc].source_offset); return false; }
                    let st = loc_names.len; loc_names.append(t);
                    loc_entries.push(NameEntry { name_start: st, name_len: t.len, idx: local_idx, attr: doc.nodes[fa].debug_name });
                } else {
                    current_type.clear();
                    if !write_value_type(doc, wb, lc, current_type) { return text_error(src,doc.nodes[lc].source_offset,EXPECT_VALUE,err); }
                    // The local vector counts runs, including across named
                    // local groups. A reference type may span several bytes.
                    if run_type != current_type {
                        if run_length > 0 {
                            write_uleb32(decl_locals,run_length);
                            decl_locals.append(run_type);
                        }
                        run_type.clear();
                        run_type.append(current_type);
                        run_length = 0;
                        local_count += 1;
                    }
                    run_length += 1;
                    local_idx += 1;
                }
                lc = doc.nodes[lc].next_sibling;
            }
            fa = doc.nodes[fa].next_sibling;
        } else {
            break;
        }
    }

    if loc_entries.len > 0 && type_idx < wb.types.len {
        wb.local_name_count += 1;
        write_uleb32(wb.local_name_maps,fidx);
        write_name_map(doc,loc_names,loc_entries,wb.local_name_maps);
    }
    var body_bytes: u8[>..] = [];
    write_uleb32(body_bytes, local_count);
    body_bytes.append(decl_locals);
    if run_length > 0 {
        write_uleb32(body_bytes,run_length);
        body_bytes.append(run_type);
    }
    var lbl_names: u8[>..] = [];
    var lbl_starts: i64[>..<] = [];
    var lbl_lens: i64[>..<] = [];
    wb.hints.resize(0,0);
    wb.hint_count = 0;
    wb.label_index = 0;
    wb.labels.resize(0,NameEntry {});
    let ok_body = encode_wat_instr_seq(doc, wb, fa, loc_names, loc_entries, lbl_names, lbl_starts, lbl_lens, body_bytes);
    if wb.labels.len > 0 {
        wb.label_name_count += 1;
        write_uleb32(wb.label_name_maps,fidx);
        write_name_map(doc,wb.names,wb.labels,wb.label_name_maps);
    }
    if !ok_body { return instruction_error(doc,wb,fnode,src,err); }
    if wb.hint_count > 0 {
        wb.hinted_funcs += 1;
        write_uleb32(wb.hint_maps,fidx);
        write_uleb32(wb.hint_maps,wb.hint_count);
        wb.hint_maps.append(wb.hints);
    }
    body_bytes.push(0x0B);
    write_uleb32(code, body_bytes.len as u32);
    code.append(body_bytes);
    return true;
}

fn encode_module_source(doc: const SExprDoc&, mod_node: i64, out: u8[>..]&, err: u8[>..]&, src: WatSource&) -> bool {
    let component = snode_head_atom(doc, mod_node, "component");
    if !component && !snode_head_atom(doc, mod_node, "module") {
        err.append("expected (module ...)");
        return false;
    }
    var cur = doc.nodes[doc.nodes[mod_node].first_child].next_sibling;
    if cur >= 0 && snode_is_atom(doc, cur, "definition") { cur = doc.nodes[cur].next_sibling; }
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
    if component {
        if cur >= 0 { err.append("unsupported: component text fields"); return false; }
        let header: u8[8] = [0, 97, 115, 109, 13, 0, 1, 0];
        out.append(header);
        return true;
    }
    // Support `(module quote "...")` (parsed by caller in encode_wat_module_node)
    if cur >= 0 && snode_is_atom(doc, cur, "quote") {
        err.append("nested module quote unsupported");
        return false;
    }

    var wb = WatBuilder {};
    var def_func_idx: u32 = 0;

    if !declare_types(doc, wb, cur) {
        if wb.duplicate_decl >= 0 { return duplicate_error(doc,wb.duplicate_decl,err); }
        err.append("invalid type declaration");
        return false;
    }
    var c = cur;
    var definition: i64 = -1;
    while c >= 0 {
        if doc.nodes[c].kind == SNodeKind.List {
            if !module_field(doc,c) {
                return text_error(src,token_offset(doc,c,doc.nodes[c].first_child),"expected valid module field",err);
            }
            if snode_head_atom(doc,c,"@custom") && !read_custom(doc,wb,c,src,err) { return false; }
            let abbrev = inline_import(doc, c);
            if snode_head_atom(doc,c,"func") || snode_head_atom(doc,c,"table") || snode_head_atom(doc,c,"memory")
                || snode_head_atom(doc,c,"global") || snode_head_atom(doc,c,"tag") {
                if !check_inline_exports(doc,c,src,err) { return false; }
                if abbrev < 0 && !snode_head_atom(doc,c,"tag") { definition = c; }
            }
            if snode_head_atom(doc, c, "import") || abbrev >= 0 {
                if definition >= 0 {
                    let kind = snode_text(doc,doc.nodes[definition].first_child);
                    format(err,"import after ",if kind == "func" { "function" } else { kind },
                        " at byte offset ",doc.nodes[doc.nodes[c].first_child].source_offset);
                    return false;
                }
                let header = if abbrev >= 0 { abbrev } else { c };
                let mnode = snode_child(doc, header, 1);
                let nnode = snode_child(doc, header, 2);
                let dnode = if abbrev >= 0 { c } else { snode_child(doc, header, 3) };
                if abbrev >= 0 {
                    var ex = snode_child(doc, c, 1);
                    while ex >= 0 && ex != abbrev {
                        if snode_head_atom(doc, ex, "export") {
                            let name = snode_child(doc, ex, 1);
                            if name < 0 { err.append("missing export name"); return false; }
                            let en = snode_text(doc, name);
                            if snode_head_atom(doc, c, "func") { wb_add_export(wb, en, 0, wb.imported_funcs); }
                            else if snode_head_atom(doc, c, "table") { wb_add_export(wb, en, 1, wb.imported_tables); }
                            else if snode_head_atom(doc, c, "memory") { wb_add_export(wb, en, 2, wb.imported_mems); }
                            else if snode_head_atom(doc, c, "tag") { wb_add_export(wb, en, 4, wb.imported_tags); }
                            else { wb_add_export(wb, en, 3, wb.imported_globals); }
                        }
                        ex = doc.nodes[ex].next_sibling;
                    }
                }
                if mnode < 0 || doc.nodes[mnode].kind != SNodeKind.Str { err.append("missing import module"); return false; }
                write_name(wb.import_bytes, snode_text(doc, mnode));
                wb.import_count += 1;
                if abbrev < 0 && (nnode < 0 || doc.nodes[nnode].kind == SNodeKind.List) {
                    if !write_compact_imports(src, doc, wb, nnode, err) {
                        if nnode >= 0 && snode_head_atom(doc,nnode,"item") && snode_child_count(doc,nnode) == 2 {
                            return text_error(src,doc.nodes[header].close_offset,"expected `(`",err);
                        }
                        err.append("invalid compact import"); return false;
                    }
                } else {
                    if nnode < 0 || doc.nodes[nnode].kind != SNodeKind.Str || dnode < 0 { err.append("invalid import"); return false; }
                    write_name(wb.import_bytes, snode_text(doc, nnode));
                    if !write_import_descriptor(src, doc, wb, dnode, abbrev, 1, err) { return false; }
                }
            }
        } else {
            return text_error(src,doc.nodes[c].source_offset,"expected `(`",err);
        }
        c = doc.nodes[c].next_sibling;
    }

    // Exports and initializers may precede the definitions they name.
    var next_func = wb.imported_funcs;
    var next_global = wb.imported_globals;
    var next_table = wb.imported_tables;
    var next_memory = wb.imported_mems;
    var next_tag = wb.imported_tags;
    var next_elem: u32 = 0;
    var next_data: u32 = 0;
    c = cur;
    while c >= 0 {
        if inline_import(doc, c) < 0 {
            let name = snode_child(doc, c, 1);
            if snode_head_atom(doc, c, "func") {
                wb_add_decl(doc,wb,wb.func_names,c,next_func);
                next_func += 1;
            } else if snode_head_atom(doc, c, "global") {
                wb_add_decl(doc,wb,wb.global_names,c,next_global);
                next_global += 1;
            } else if snode_head_atom(doc, c, "table") {
                wb_add_decl(doc,wb,wb.table_names,c,next_table);
                next_table += 1;
            } else if snode_head_atom(doc, c, "memory") {
                wb_add_decl(doc,wb,wb.mem_names,c,next_memory);
                next_memory += 1;
            } else if snode_head_atom(doc, c, "tag") {
                wb_add_decl(doc,wb,wb.tag_names,c,next_tag);
                next_tag += 1;
            } else if snode_head_atom(doc, c, "elem") {
                if !doc.legacy_segments { wb_add_decl(doc,wb,wb.elem_names,c,next_elem); }
                next_elem += 1;
            } else if snode_head_atom(doc, c, "data") {
                if !doc.legacy_segments { wb_add_decl(doc,wb,wb.data_names,c,next_data); }
                next_data += 1;
            }
            // Abbreviated tables and memories introduce anonymous segments.
            if snode_head_atom(doc, c, "memory") || snode_head_atom(doc, c, "table") {
                var item = name;
                while item >= 0 {
                    if snode_head_atom(doc, item, "elem") { next_elem += 1; }
                    if snode_head_atom(doc, item, "data") { next_data += 1; }
                    item = doc.nodes[item].next_sibling;
                }
            }
        }
        c = doc.nodes[c].next_sibling;
    }

    var code: u8[>..] = [];
    if next_func > wb.imported_funcs { write_uleb32(code,next_func-wb.imported_funcs); }

    // Pass 2: defined funcs, memories, tables, globals, tags, exports, start, data, elem
    c = cur;
    while c >= 0 {
        if doc.nodes[c].kind == SNodeKind.List {
            if inline_import(doc, c) >= 0 { c = doc.nodes[c].next_sibling; continue; }
            if snode_head_atom(doc, c, "func") {
                let fidx = wb.imported_funcs + def_func_idx;
                def_func_idx += 1;
                var fa = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if fa >= 0 && doc.nodes[fa].kind == SNodeKind.Atom && snode_text(doc, fa).len > 0 && snode_text(doc, fa)[0] == '$' {
                    fa = doc.nodes[fa].next_sibling;
                }
                var params: u8[>..] = [];
                var results: u8[>..] = [];
                var type_node: i64 = -1;
                var has_type_ref = false;
                var saw_param = false;
                var saw_result = false;
                var tidx: u32 = 0;
                while fa >= 0 {
                    if snode_head_atom(doc, fa, "export") {
                        let en = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        if en >= 0 { wb_add_export(wb, snode_text(doc, en), 0, fidx); }
                    } else if snode_head_atom(doc, fa, "type") {
                        if has_type_ref || saw_param || saw_result { err.append("misplaced type use"); return false; }
                        let tn = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        if tn >= 0 { let t, ok = wb_find_name(wb, wb.type_names, snode_text(doc, tn)); if ok { tidx = t; has_type_ref = true; } }
                        if !has_type_ref {
                            if tn >= 0 && starts_with(snode_text(doc,tn),"$") { return unknown_name(doc,tn,"type",err); }
                            return text_error(src,token_offset(doc,fa,tn),EXPECT_INDEX,err);
                        }
                        type_node = tn;
                    } else if snode_head_atom(doc, fa, "param") {
                        if saw_result {
                            return text_error(src,doc.nodes[doc.nodes[fa].first_child].source_offset,
                                "result before parameter (or unexpected token): cannot list params after results",err);
                        }
                        saw_param = true;
                        var pc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        while pc >= 0 { let t = snode_text(doc, pc); if !starts_with(t, "$") && !write_value_type(doc, wb, pc, params) { return text_error(src,doc.nodes[pc].source_offset,EXPECT_VALUE,err); } pc = doc.nodes[pc].next_sibling; }
                    } else if snode_head_atom(doc, fa, "result") {
                        saw_result = true;
                        var rc = doc.nodes[doc.nodes[fa].first_child].next_sibling;
                        while rc >= 0 { if !write_value_type(doc, wb, rc, results) { return text_error(src,doc.nodes[rc].source_offset,EXPECT_VALUE,err); } rc = doc.nodes[rc].next_sibling; }
                    } else {
                        break;
                    }
                    fa = doc.nodes[fa].next_sibling;
                }
                if !has_type_ref { tidx = wb_intern_func_type(wb, params, results); }
                else if params.len > 0 || results.len > 0 {
                    if tidx >= wb.types.len { err.append("unknown inline function type"); return false; }
                    let sig = wb.types[tidx];
                    if wb.type_vts[sig.params_start..sig.params_start + sig.params_len] != params
                        || wb.type_vts[sig.results_start..sig.results_start + sig.results_len] != results {
                        format(err,"inline function type doesn't match type reference at byte offset ",doc.nodes[type_node].source_offset);
                        return false;
                    }
                }
                wb.func_type_indices.push(tidx);
                if !encode_func_body(doc,wb,c,tidx,fidx,code,err,src) { return false; }
            } else if snode_head_atom(doc, c, "memory") {
                let midx = wb.imported_mems + wb.mem_count;
                var ma = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ma >= 0 && doc.nodes[ma].kind == SNodeKind.Atom && snode_text(doc, ma)[0] == '$' {
                    ma = doc.nodes[ma].next_sibling;
                }
                while ma >= 0 && snode_head_atom(doc, ma, "export") {
                    let en = doc.nodes[doc.nodes[ma].first_child].next_sibling;
                    if en >= 0 { wb_add_export(wb, snode_text(doc, en), 2, midx); }
                    ma = doc.nodes[ma].next_sibling;
                }
                if !write_memory_type(doc, wb, ma, midx, wb.mem_bytes) {
                    if ma < 0 {
                        return text_error(src,doc.nodes[c].close_offset,"unexpected token, expected one of: left paren, u32, `i32`, `i64`",err);
                    }
                    if starts_with(snode_text(doc,ma),"-") {
                        return text_error(src,doc.nodes[ma].source_offset,"invalid u64 number: constant out of range",err);
                    }
                    err.append("invalid memory type"); return false;
                }
                wb.mem_count += 1;
            } else if snode_head_atom(doc, c, "table") {
                let tidx = wb.imported_tables + wb.table_count;
                var ta = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ta >= 0 && doc.nodes[ta].kind == SNodeKind.Atom && snode_text(doc, ta)[0] == '$' {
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
                var min_t: u64 = 0; var has_max = false; var max_t: u64 = 0;
                if ta >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ta)); if ok { min_t = v as! u64; ta = doc.nodes[ta].next_sibling; } }
                if ta >= 0 { let v, ok = parse_wat_i64(snode_text(doc, ta)); if ok { has_max = true; max_t = v as! u64; ta = doc.nodes[ta].next_sibling; } }
                var initializer: i64 = -1;
                if ta >= 0 {
                    let init = doc.nodes[ta].next_sibling;
                    if init >= 0 && snode_head_atom(doc, init, "elem") {
                        min_t = (snode_child_count(doc, init) - 1) as u64;
                        has_max = true;
                        max_t = min_t;
                        wb.elements.push(WatElement { node: init, table_idx: tidx, is64: is64, element_type: ta });
                    } else if init >= 0 {
                        initializer = init;
                        wb.table_bytes.push(0x40);
                        wb.table_bytes.push(0);
                    }
                }
                if ta < 0 || !write_value_type(doc, wb, ta, wb.table_bytes) {
                    return text_error(src,token_offset(doc,c,ta),EXPECT_REFERENCE,err);
                }
                var flags: u8 = 0;
                if has_max { flags |= 1; }
                if is64 { flags |= 4; }
                wb.table_bytes.push(flags);
                write_uleb64(wb.table_bytes, min_t);
                if has_max { write_uleb64(wb.table_bytes, max_t); }
                if initializer >= 0 {
                    var empty_names: u8[>..] = [];
                    var empty_entries: NameEntry[>..] = [];
                    var ln: u8[>..] = [];
                    var ls: i64[>..<] = [];
                    var ll: i64[>..<] = [];
                    if !encode_wat_instr_seq(doc, wb, initializer, empty_names, empty_entries, ln, ls, ll, wb.table_bytes) {
                        err.append("invalid table initializer");
                        return false;
                    }
                    wb.table_bytes.push(0x0B);
                }
                wb.table_count += 1;
            } else if snode_head_atom(doc, c, "tag") {
                let tgidx = wb.imported_tags + wb.tag_count;
                var ta = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ta >= 0 && doc.nodes[ta].kind == SNodeKind.Atom && snode_text(doc, ta)[0] == '$' {
                    ta = doc.nodes[ta].next_sibling;
                }
                while ta >= 0 && snode_head_atom(doc, ta, "export") {
                    let en = snode_child(doc, ta, 1);
                    if en < 0 { err.append("missing tag export name"); return false; }
                    wb_add_export(wb, snode_text(doc, en), 4, tgidx);
                    ta = doc.nodes[ta].next_sibling;
                }
                wb.tag_param_count += parameter_names(doc,ta,tgidx,1,wb.tag_param_maps);
                wb.tag_bytes.push(0);
                let rest, valid = encode_type_use(doc, wb, ta, false, wb.tag_bytes, true);
                if !valid || rest >= 0 { err.append("invalid tag signature"); return false; }
                wb.tag_count += 1;
            } else if snode_head_atom(doc, c, "global") {
                let gidx = wb.imported_globals + wb.global_count;
                var ga = doc.nodes[doc.nodes[c].first_child].next_sibling;
                if ga >= 0 && doc.nodes[ga].kind == SNodeKind.Atom && snode_text(doc, ga)[0] == '$' {
                    ga = doc.nodes[ga].next_sibling;
                }
                while ga >= 0 && snode_head_atom(doc, ga, "export") {
                    let en = doc.nodes[doc.nodes[ga].first_child].next_sibling;
                    if en >= 0 { wb_add_export(wb, snode_text(doc, en), 3, gidx); }
                    ga = doc.nodes[ga].next_sibling;
                }
                let is_mut = ga >= 0 && snode_head_atom(doc, ga, "mut");
                let vnode = if is_mut { snode_child(doc, ga, 1) } else { ga };
                if vnode < 0 || !write_value_type(doc, wb, vnode, wb.global_bytes) {
                    return text_error(src,token_offset(doc,if is_mut { ga } else { c },vnode),EXPECT_VALUE,err);
                }
                wb.global_bytes.push(if is_mut { 1 } else { 0 });
                ga = doc.nodes[ga].next_sibling;
                var empty_names: u8[>..] = [];
                var empty_entries: NameEntry[>..] = [];
                var ln: u8[>..] = [];
                var ls: i64[>..<] = [];
                var ll: i64[>..<] = [];
                if !encode_wat_instr_seq(doc, wb, ga, empty_names, empty_entries, ln, ls, ll, wb.global_bytes) {
                    err.append("invalid global initializer");
                    return false;
                }
                wb.global_bytes.push(0x0B);
                wb.global_count += 1;
            } else if snode_head_atom(doc, c, "export") {
                if !explicit_export(doc,wb,c,src,err) { return false; }
            } else if snode_head_atom(doc, c, "start") {
                let idx,ok = external_index(doc,wb,c,"func",wb.func_names,src,err);
                if !ok { return false; }
                wb.starts.push(idx);
            } else if snode_head_atom(doc, c, "elem") {
                wb.elements.push(WatElement { node: c, .. });
            } else if snode_head_atom(doc, c, "data") {
                var da = doc.nodes[doc.nodes[c].first_child].next_sibling;
                var mem: u32 = 0;
                if doc.legacy_segments && da >= 0 && doc.nodes[da].kind == SNodeKind.Atom {
                    let idx, found = wb_find_name(wb, wb.mem_names, snode_text(doc, da));
                    if !found { err.append("unknown memory"); return false; }
                    mem = idx;
                    da = doc.nodes[da].next_sibling;
                } else if da >= 0 && doc.nodes[da].kind == SNodeKind.Atom && snode_text(doc, da)[0] == '$' {
                    da = doc.nodes[da].next_sibling;
                }
                if da >= 0 && doc.nodes[da].kind == SNodeKind.List {
                    if snode_head_atom(doc, da, "memory") {
                        let mn = snode_child(doc, da, 1);
                        if mn < 0 { err.append("missing memory index"); return false; }
                        let idx, found = wb_find_name(wb, wb.mem_names, snode_text(doc, mn));
                        if !found { err.append("unknown memory"); return false; }
                        mem = idx;
                        da = doc.nodes[da].next_sibling;
                        if da < 0 { err.append("missing data offset"); return false; }
                    }
                    write_data_target(wb, mem);
                    var empty_names: u8[>..] = [];
                    var empty_entries: NameEntry[>..] = [];
                    var ln: u8[>..] = [];
                    var ls: i64[>..<] = [];
                    var ll: i64[>..<] = [];
                    var ok = false;
                    if snode_head_atom(doc, da, "offset") {
                        ok = encode_wat_instr_seq(doc, wb, snode_child(doc, da, 1), empty_names, empty_entries, ln, ls, ll, wb.data_bytes);
                    } else if doc.nodes[da].kind == SNodeKind.List {
                        ok = encode_single_folded(doc, wb, da, empty_names, empty_entries, ln, ls, ll, wb.data_bytes);
                    }
                    if !ok { err.append("invalid data offset"); return false; }
                    wb.data_bytes.push(0x0B);
                    da = doc.nodes[da].next_sibling;
                } else { wb.data_bytes.push(1); }
                if write_data_strings(doc, da, wb) < 0 { err.append("invalid data payload"); return false; }
            }
        }
        c = doc.nodes[c].next_sibling;
    }

    for el in wb.elements {
        if !encode_element(doc, wb, el.node, el.table_idx, el.is64, el.element_type) {
            err.append("invalid element segment");
            return false;
        }
    }

    if wb.duplicate_decl >= 0 { return duplicate_error(doc,wb.duplicate_decl,err); }
    // Emit final Wasm binary
    out.push(0x00); out.push(0x61); out.push(0x73); out.push(0x6D);
    out.push(0x01); out.push(0x00); out.push(0x00); out.push(0x00);

    emit_customs(doc,wb,-MODULE_EDGE,out);
    // 1. Type section
    emit_customs(doc,wb,-1,out);
    if wb.group_sizes.len > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.group_sizes.len as u32);
        var idx: i64 = 0;
        for size in wb.group_sizes {
            if size >= 0 {
                sec.push(0x4E);
                write_uleb32(sec, size as u32);
            }
            let members: i64 = if size < 0 { 1 } else { size };
            for i in members {
                let t = wb.types[idx];
                idx += 1;
                if t.aggregate_node >= 0 {
                    if !write_aggregate_type(doc, wb, t.aggregate_node, sec) {
                        err.append("invalid aggregate type");
                        return false;
                    }
                    continue;
                }
                sec.push(0x60);
                let params = wb.type_vts[t.params_start..t.params_start + t.params_len];
                write_uleb32(sec, type_count(params));
                sec.append(params);
                let results = wb.type_vts[t.results_start..t.results_start + t.results_len];
                write_uleb32(sec, type_count(results));
                sec.append(results);
            }
        }
        write_section(out, 1, sec);
    }
    emit_customs(doc,wb,1,out);
    // 2. Import section
    emit_customs(doc,wb,-2,out);
    if wb.import_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.import_count);
        sec.append(wb.import_bytes);
        write_section(out, 2, sec);
    }
    emit_customs(doc,wb,2,out);
    // 3. Function section
    emit_customs(doc,wb,-3,out);
    if wb.func_type_indices.len > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.func_type_indices.len as u32);
        for ti in wb.func_type_indices { write_uleb32(sec, ti); }
        write_section(out, 3, sec);
    }
    emit_customs(doc,wb,3,out);
    // 4. Table section
    emit_customs(doc,wb,-4,out);
    if wb.table_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.table_count);
        sec.append(wb.table_bytes);
        write_section(out, 4, sec);
    }
    emit_customs(doc,wb,4,out);
    // 5. Memory section
    emit_customs(doc,wb,-5,out);
    if wb.mem_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.mem_count);
        sec.append(wb.mem_bytes);
        write_section(out, 5, sec);
    }
    emit_customs(doc,wb,5,out);
    // 13. Tag section
    emit_customs(doc,wb,-13,out);
    if wb.tag_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.tag_count);
        sec.append(wb.tag_bytes);
        write_section(out, 13, sec);
    }
    emit_customs(doc,wb,13,out);
    // 6. Global section
    emit_customs(doc,wb,-6,out);
    if wb.global_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.global_count);
        sec.append(wb.global_bytes);
        write_section(out, 6, sec);
    }
    emit_customs(doc,wb,6,out);
    // 7. Export section
    emit_customs(doc,wb,-7,out);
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
    emit_customs(doc,wb,7,out);
    // 8. Start section
    emit_customs(doc,wb,-8,out);
    // The WAT encoder preserves duplicate starts for malformed-module tests.
    for idx in wb.starts {
        var sec: u8[>..] = [];
        write_uleb32(sec, idx);
        write_section(out, 8, sec);
    }
    emit_customs(doc,wb,8,out);
    emit_customs(doc,wb,-9,out);
    if wb.elem_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.elem_count);
        sec.append(wb.elem_bytes);
        write_section(out, 9, sec);
    }
    emit_customs(doc,wb,9,out);
    if wb.func_type_indices.len > 0 {
        // Data indices require an explicit count, even when it is zero.
        if wb.needs_data_count {
            var count: u8[>..] = [];
            write_uleb32(count, wb.data_count);
            write_section(out, 12, count);
        }
    }
    emit_customs(doc,wb,-10,out);
    if wb.hinted_funcs > 0 {
        var sec: u8[>..] = [];
        write_name(sec,"metadata.code.branch_hint");
        write_uleb32(sec,wb.hinted_funcs);
        sec.append(wb.hint_maps);
        write_section(out,0,sec);
    }
    write_section(out, 10, code);
    emit_customs(doc,wb,10,out);
    // 11. Data section
    emit_customs(doc,wb,-11,out);
    if wb.data_count > 0 {
        var sec: u8[>..] = [];
        write_uleb32(sec, wb.data_count);
        sec.append(wb.data_bytes);
        write_section(out, 11, sec);
    }
    emit_customs(doc,wb,11,out);
    emit_customs(doc,wb,MODULE_EDGE,out);
    emit_names(doc,wb,mod_node,out);
    return true;
}

fn encode_wat_module_node_inner(doc: const SExprDoc&, mod_node: i64, out: u8[>..]&, err: u8[>..]&, src: const u8[:]) -> bool {
    var source = WatSource { bytes: src, .. };
    return encode_module_source(doc, mod_node, out, err, source);
}

fn encode_wat_module_node(doc: const SExprDoc&, mod_node: i64, out: u8[>..]&) -> bool, u8[>..] {
    var source = WatSource { bytes: "", .. };
    return encode_wat_module_node(doc, mod_node, out, source);
}

fn encode_wat_module_node(doc: const SExprDoc&, mod_node: i64, out: u8[>..]&, source: WatSource&) -> bool, u8[>..] {
    var err: u8[>..] = [];
    if snode_head_atom(doc, mod_node, "module") {
        var cur = doc.nodes[doc.nodes[mod_node].first_child].next_sibling;
        if cur >= 0 && snode_is_atom(doc, cur, "definition") { cur = doc.nodes[cur].next_sibling; }
        if cur >= 0 && doc.nodes[cur].kind == SNodeKind.Atom && snode_text(doc, cur).len > 0 && snode_text(doc, cur)[0] == '$' {
            cur = doc.nodes[cur].next_sibling;
        }
        if cur >= 0 && snode_is_atom(doc, cur, "quote") {
            var qsrc: u8[>..] = [];
            var s = doc.nodes[cur].next_sibling;
            while s >= 0 {
                if doc.nodes[s].kind == SNodeKind.Str {
                    qsrc.append(snode_text(doc, s));
                    qsrc.push(' ');
                }
                s = doc.nodes[s].next_sibling;
            }
            // The quote is a separate WAT source, with its own positions.
            return encode_wat_text(qsrc, out);
        }
    }
    let ok = encode_module_source(doc, mod_node, out, err, source);
    return ok, err;
}

fn module_field(doc: const SExprDoc&, field: i64) -> bool {
    if doc.nodes[field].kind != SNodeKind.List { return false; }
    let head = doc.nodes[field].first_child;
    if head < 0 || doc.nodes[head].kind != SNodeKind.Atom { return false; }
    let word = snode_text(doc,head);
    return word == "@custom" || word == "type" || word == "rec" || word == "import"
        || word == "func" || word == "global" || word == "table" || word == "memory"
        || word == "tag" || word == "export" || word == "start" || word == "data" || word == "elem";
}

// WAT and WAST also permit a module written as a list of bare fields.
fn wrap_inline_module(doc: SExprDoc&) {
    // Unknown annotations may be the only fields of a valid inline module.
    // Empty and comment-only inputs still have no module.
    if doc.roots.len == 0 && !doc.skipped_annotation { return; }
    for field in doc.roots { if !module_field(doc,field) { return; } }
    for i in 1..doc.roots.len { doc.nodes[doc.roots[i - 1]].next_sibling = doc.roots[i]; }
    let head = doc.nodes.len;
    let first = if doc.roots.len > 0 { doc.roots[0] } else { -1 };
    doc.nodes.push(SNode { text_start: doc.text.len, text_len: 6, next_sibling: first, .. });
    doc.text.append("module");
    doc.nodes.push(SNode { kind: SNodeKind.List, first_child: head, .. });
    doc.roots.resize(1, 0);
    doc.roots[0] = head + 1;
}

fn encode_wat_text(src: const u8[:], out: u8[>..]&) -> bool, u8[>..] {
    var doc = SExprDoc {};
    let ok, err = sexpr_parse(src, doc);
    if !ok { return false, err; }
    wrap_inline_module(doc);
    var reason: u8[>..] = [];
    if doc.roots.len == 0 {
        let _ = text_error(src,src.len,"expected at least one module field",reason);
        return false,reason;
    }
    let root = doc.roots[0];
    if doc.roots.len > 1 {
        let _ = text_error(src,doc.nodes[doc.roots[1]].source_offset,"extra tokens remaining after parse",reason);
        return false,reason;
    }
    if !snode_head_atom(doc, root, "module") && !snode_head_atom(doc, root, "component") {
        if doc.nodes[root].kind != SNodeKind.List {
            let _ = text_error(src,doc.nodes[root].source_offset,"expected `(`",reason);
        } else {
            let _ = text_error(src,token_offset(doc,root,doc.nodes[root].first_child),"expected valid module field",reason);
        }
        return false,reason;
    }
    // A quoted module belongs to a WAST assertion, outside the WAT grammar.
    var field = snode_child(doc,root,1);
    if field >= 0 && starts_with(snode_text(doc,field),"$") { field = doc.nodes[field].next_sibling; }
    if field >= 0 && snode_is_atom(doc,field,"quote") {
        let _ = text_error(src,doc.nodes[field].source_offset,"expected `(`",reason);
        return false,reason;
    }
    // Only unnamed parameters, locals and fields can group multiple types.
    for i in doc.nodes.len {
        if !snode_head_atom(doc,i,"param") && !snode_head_atom(doc,i,"local") && !snode_head_atom(doc,i,"field") { continue; }
        var ty = snode_child(doc,i,1);
        if ty >= 0 && starts_with(snode_text(doc,ty),"$") { ty = doc.nodes[ty].next_sibling; }
        else if doc.nodes[i].debug_name < 0 { continue; }
        if ty < 0 {
            let _ = text_error(src,doc.nodes[i].close_offset,EXPECT_VALUE,reason);
            return false,reason;
        }
        let extra = doc.nodes[ty].next_sibling;
        if extra >= 0 {
            let _ = text_error(src,doc.nodes[extra].source_offset,"expected `)`",reason);
            return false,reason;
        }
    }
    let valid = encode_wat_module_node_inner(doc,root,out,reason,src);
    return valid,reason;
}
