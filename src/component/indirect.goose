namespace wcomp;

import std;
import types.types;
import types.error;
import runtime.store;
import component.linker;
import component.error;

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
    if length > (inst.limits.max_list_elements as u64) {
        return ComponentVal {}, component_error(ComponentErrorKind.LimitExceeded, "list length exceeds limit");
    }
    let range = check_range(s, mem, ptr, length, 1);
    if range.kind != ComponentErrorKind.None { return ComponentVal {}, range; }
    let start = inst.bytes.len;
    let err = wrt::mem_read_slice(s, mem as u32, ptr, length, inst.bytes);
    if !wtype::err_is_ok(err) { return ComponentVal {}, canon_error(err.msg); }
    return ComponentVal { ty: ty, bits: start as u64, length: length as i64 }, ComponentError {};
}

fn byte_contents(inst: const ComponentInstance&, val: ComponentVal) -> const u8[:] {
    return inst.bytes[(val.bits as i64)..(val.bits as i64)+val.length];
}

// A result or variant can require an indirect return area even when the
// selected case is empty. Validate the entire layout before writing its tag.
fn store_empty_case(s: wrt::Store&, l: const ComponentLinker&, mem: i64, ptr: u64, val: ComponentVal) -> ComponentError {
    let layout = abi_layout(l, val.ty);
    let count = discriminants(l, val.ty);
    if count == 0 || val.bits >= (count as u64) { return canon_error("invalid variant discriminant"); }
    let t = l.types[val.ty-128];
    let index = if t.tag == 0x6b { (val.bits as i64)-1 } else { val.bits as i64 };
    if index >= 0 && l.fields[t.first+index].ty != 0 { return canon_error("missing variant payload"); }
    let range = check_range(s, mem, ptr, layout.size as u64, layout.alignment);
    if range.kind != ComponentErrorKind.None { return range; }
    for i in discriminant_size(count) {
        wrt::mem_write_u8(s, mem as u32, ptr+(i as u64), (val.bits >> ((i*8) as u64)) as! u8);
    }
    return ComponentError {};
}
