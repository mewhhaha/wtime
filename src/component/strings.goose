namespace wcomp;

import std;
import binary;
import runtime.store;
import decode.reader;
import component.linker;
import component.error;
import component.indirect;
import component.validation_canon;

// The Rust interpreter packs Latin-1 at byte alignment. The native host
// requires two-byte alignment for both forms of the compact encoding.
fn text_alignment(inst: const ComponentInstance&, latin: bool) -> i64 {
    return if latin && inst.native_modules.len == 0 { 1 } else { 2 };
}

// ComponentVal always holds UTF-8. Only the guest memory representation
// depends on the canonical option. Compact strings use bit 31 for UTF-16.
fn lift_text(inst: ComponentInstance&, s: const wrt::Store&, options: CanonOptions,
    ptr: u64, length: u64) -> ComponentVal, ComponentError {
    let mem = options.memory;
    if options.encoding == 0 {
        let v, e = lift_bytes(inst, s, mem, STRING, ptr, length);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        if !wdec::is_valid_utf8(byte_contents(inst, v)) {
            return ComponentVal {}, canon_error("invalid UTF-8 string in guest linear memory");
        }
        return v, ComponentError {};
    }
    let latin = options.encoding == 2 && length < 0x80000000;
    let units = if options.encoding == 2 { length & 0x7fffffff } else { length };
    if !latin && units >= 0x80000000 { return ComponentVal {}, canon_error("UTF-16 string byte length overflow"); }
    let size = if latin { units } else { units*2 };
    if size > (inst.limits.max_string_bytes as u64) {
        return ComponentVal {}, component_error(ComponentErrorKind.LimitExceeded, "string exceeds max_string_bytes");
    }
    let range = check_range(s, mem, ptr, size, text_alignment(inst, latin));
    if range.kind != ComponentErrorKind.None { return ComponentVal {}, range; }
    let start = inst.bytes.len;
    if latin {
        for i in (units as i64) { push_utf8(inst.bytes, wrt::mem_read_u8(s, mem as u32, ptr+(i as u64)) as i64); }
    } else {
        var high: i64 = 0;
        for i in (units as i64) {
            let code, _ = wrt::mem_load_u16(s, mem as u32, ptr+(i as u64)*2);
            let u = code as i64;
            if high != 0 && u >= 0xdc00 && u < 0xe000 {
                push_utf8(inst.bytes, 0x10000+((high-0xd800)<<10)+u-0xdc00);
                high = 0;
            } else if high != 0 || (u >= 0xdc00 && u < 0xe000) {
                return ComponentVal {}, canon_error("invalid UTF-16 string in guest linear memory");
            } else if u >= 0xd800 && u < 0xdc00 { high = u; }
            else { push_utf8(inst.bytes, u); }
        }
        if high != 0 { return ComponentVal {}, canon_error("invalid UTF-16 string in guest linear memory"); }
    }
    return ComponentVal { ty: STRING, bits: start as u64, length: inst.bytes.len-start, .. }, ComponentError {};
}

// Append temporary encoded bytes after the caller's text. The caller restores
// the arena after the copy, including when the guest allocator traps.
fn encode_text(inst: ComponentInstance&, value: ComponentVal, encoding: i64) -> u32, ComponentError {
    let start = value.bits as i64;
    let input = inst.bytes[start..start+value.length];
    if !wdec::is_valid_utf8(input) { return 0, canon_error("invalid UTF-8 string"); }
    var compact = encoding == 2;
    if compact { each_utf8(input) { cp => if cp > 255 { compact = false; } }; }
    var data: u8[>..] = [];
    each_utf8(input) { cp =>
        if compact { data.push(cp as u8); }
        else if cp <= 0xffff { binary::write_u16le(data, cp as u16); }
        else {
            binary::write_u16le(data, (0xd800+((cp-0x10000)>>10)) as u16);
            binary::write_u16le(data, (0xdc00+(cp & 1023)) as u16);
        }
    };
    if data.len > inst.limits.max_string_bytes {
        return 0, component_error(ComponentErrorKind.LimitExceeded, "string exceeds max_string_bytes");
    }
    inst.bytes.append(data);
    if compact { return data.len as u32, ComponentError {}; }
    let tag: u32 = if encoding == 2 { 0x80000000 } else { 0 };
    return ((data.len/2) as u32) | tag, ComponentError {};
}
