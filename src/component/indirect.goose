namespace wcomp;

import std;
import types.types;
import types.error;
import runtime.store;
import component.linker;
import component.error;
import component.transfers;

fn scalar_bits(ty: i64, bits: u64) -> u64 {
    if ty == BOOL { return if bits == 0 { 0 } else { 1 }; }
    if ty == U8 || ty == S8 { return bits & 255; }
    if ty == U16 || ty == S16 { return bits & 65535; }
    if ty == U64 || ty == S64 || ty == F64 { return bits; }
    return bits & 4294967295;
}

fn valid_char(bits: u64) -> bool {
    return bits <= 0x10ffff && (bits < 0xd800 || bits > 0xdfff);
}

fn lifted_bits(ty: i64, bits: u64) -> u64 {
    if ty == F32 && (bits & 0x7fffffff) > 0x7f800000 { return 0x7fc00000; }
    if ty == F64 && (bits & 0x7fffffffffffffff) > 0x7ff0000000000000 { return 0x7ff8000000000000; }
    return scalar_bits(ty, bits);
}

fn append_address(out: u8[>..]&, value: u64) {
    var width: i64 = 1;
    var n = value;
    while n > 15 { n >>= 4; width += 1; }
    out.append("0x");
    wtype::append_hex_padded(out, value, width);
}

fn check_range(s: const wrt::Store&, mem: i64, ptr: u64, size: u64, alignment: i64) -> ComponentError {
    if mem < 0 || mem >= s.mems.len { return canon_error("missing memory canonical option"); }
    var msg: u8[>..] = [];
    if ptr % (alignment as u64) != 0 {
        msg.append("unaligned Canonical ABI pointer ");
        append_address(msg, ptr);
        format(msg, " (required alignment ", alignment, ")");
        return canon_error(msg);
    }
    if !wrt::mem_check_range(s, mem as u32, ptr, size) {
        msg.append("memory range [");
        append_address(msg, ptr);
        msg.append(", ");
        append_address(msg, ptr+size);
        msg.append(") out of bounds (memory size ");
        append_address(msg, s.mems[mem].byte_len);
        msg.push(')');
        return canon_error(msg);
    }
    return ComponentError {};
}

fn lift_bytes(inst: ComponentInstance&, s: const wrt::Store&, mem: i64, ty: i64,
    ptr: u64, length: u64) -> ComponentVal, ComponentError {
    if mem < 0 { return ComponentVal {}, canon_error("list requires a memory canonical option"); }
    let limit = if ty == STRING { inst.limits.max_string_bytes } else { inst.limits.max_list_elements };
    if length > (limit as u64) {
        return ComponentVal {}, component_error(ComponentErrorKind.LimitExceeded, "list length exceeds limit");
    }
    let range = check_range(s, mem, ptr, length, 1);
    if range.kind != ComponentErrorKind.None { return ComponentVal {}, range; }
    let start = inst.bytes.len;
    let err = wrt::mem_read_slice(s, mem as u32, ptr, length, inst.bytes);
    if !wtype::err_is_ok(err) { return ComponentVal {}, canon_error(err.msg); }
    return ComponentVal { ty: ty, bits: start as u64, length: length as i64, .. }, ComponentError {};
}

fn byte_contents(inst: const ComponentInstance&, val: ComponentVal) -> const u8[:] {
    return inst.bytes[(val.bits as i64)..(val.bits as i64)+val.length];
}

fn list_element(l: const ComponentLinker&, ty: i64) -> i64 {
    if ty < 128 || ty-128 >= l.types.len { return 0; }
    let rt = l.types[ty-128];
    if rt.tag != 0x70 || rt.end != rt.first+1 { return 0; }
    return l.fields[rt.first].ty;
}

fn variant_value(inst: ComponentInstance&, ty: i64, tag: u64, payload: ComponentVal) -> ComponentVal {
    let index = inst.children.len;
    inst.children.push(payload);
    return ComponentVal { ty: ty, bits: tag, first: index, .. };
}

fn flag_mask(remaining: i64) -> u64 {
    if remaining >= 32 { return 0xffffffff; }
    return ((1 as u64) << (remaining as u64))-1;
}

// A host can supply fewer or more words than the declared flags type.
// Zero-extend missing words and ignore trailing words and padding bits.
fn flag_word(inst: const ComponentInstance&, value: ComponentVal, count: i64, i: i64) -> u64, ComponentError {
    if count <= 32 { return value.bits & flag_mask(count), ComponentError {}; }
    if i >= value.length { return 0, ComponentError {}; }
    if value.first < 0 || value.first > inst.children.len-value.length {
        return 0, canon_error("invalid flags word range");
    }
    let word = inst.children[value.first+i];
    if word.ty != U32 { return 0, canon_error("expected u32 flags word"); }
    return word.bits & flag_mask(count-i*32), ComponentError {};
}

// Follow the selected cases only. The entire result area must still be
// valid even when the selected payload is empty.
fn store_payload(s: wrt::Store&, inst: ComponentInstance&, mem: i64, ptr: u64, val: ComponentVal, scope: i64) ->
    ComponentVal, u64, ComponentError {
    let l = &inst.bindings;
    let layout = abi_layout(l, val.ty);
    let range = check_range(s, mem, ptr, layout.size as u64, layout.alignment);
    if range.kind != ComponentErrorKind.None { return ComponentVal {}, 0, range; }
    var cursor = ptr;
    var current = val;
    loop {
        let count = discriminants(l, current.ty);
        if count == 0 { break; }
        if current.bits >= (count as u64) { return ComponentVal {}, 0, canon_error("invalid variant discriminant"); }
        let t = l.types[current.ty-128];
        let index = if t.tag == 0x6b { (current.bits as i64)-1 } else { current.bits as i64 };
        for i in discriminant_size(count) {
            wrt::mem_write_u8(s, mem as u32, cursor+(i as u64), (current.bits >> ((i*8) as u64)) as! u8);
        }
        if index < 0 || l.fields[t.first+index].ty == 0 {
            if current.first >= 0 { return ComponentVal {}, 0, canon_error("unexpected variant payload"); }
            return ComponentVal {}, 0, ComponentError {};
        }
        if current.first < 0 || current.first >= inst.children.len { return ComponentVal {}, 0, canon_error("missing variant payload"); }
        cursor += abi_layout(l, current.ty).payload as u64;
        current = inst.children[current.first];
        if current.ty != l.fields[t.first+index].ty { return ComponentVal {}, 0, canon_error("variant payload type mismatch"); }
    }
    if current.ty == STRING || list_element(l, current.ty) != 0 { return current, cursor, ComponentError {}; }
    if current.ty >= 128 {
        let tag = l.types[current.ty-128].tag;
        if tag == 0x6f || tag == 0x72 { return current, cursor, ComponentError {}; }
    }
    var bits = current.bits;
    let flags = flag_count(l, current.ty);
    if flags > 32 {
        for i in (flags+31)/32 {
            let word, e = flag_word(inst, current, flags, i);
            if e.kind != ComponentErrorKind.None { return ComponentVal {}, 0, e; }
            let _ = wrt::mem_store_u32(s, mem as u32, cursor+((i*4) as u64), word as u32);
        }
        return ComponentVal {}, 0, ComponentError {};
    }
    if flags > 0 { bits &= flag_mask(flags); }
    else if current.ty == ERROR_CONTEXT || handle_kind(l, current.ty) != 0 {
        let handle, e = pass_handle(inst, current.ty, bits as! u32, true, scope);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, 0, e; }
        bits = handle as u64;
    } else if !channel_type(l, current.ty) && (current.ty < CHAR || current.ty > BOOL) { return ComponentVal {}, 0, canon_error("unsupported indirect payload"); }
    for i in abi_layout(l, current.ty).size {
        wrt::mem_write_u8(s, mem as u32, cursor+(i as u64), (bits >> ((i*8) as u64)) as! u8);
    }
    return ComponentVal {}, 0, ComponentError {};
}
