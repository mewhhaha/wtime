namespace wdec;

import std;
import binary;
import types.error;
import types.features;
import types.types;

struct Reader {
    data: const u8[:],
    pos: i64 = 0,
    base: i64 = 0,
    features: wtype::FeatureSet = wtype::FeatureSet {},
}

fn reader_new(data: const u8[:], features: wtype::FeatureSet) -> Reader {
    Reader { data: data, pos: 0, base: 0, features: features }
}

fn r_offset(r: const Reader&) -> i64 {
    r.base + r.pos
}

fn r_remaining(r: const Reader&) -> i64 {
    r.data.len - r.pos
}

fn r_err(r: const Reader&, msg: const u8[:]) -> wtype::Error {
    wtype::err_at(wtype::ErrorKind.Decode, msg, r_offset(r))
}

fn r_feature(r: const Reader&, enabled: bool, msg: const u8[:]) -> wtype::Error {
    if !enabled {
        var reason: u8[>..] = [];
        reason.append(msg);
        reason.append(" disabled");
        return wtype::err_at(wtype::ErrorKind.DisabledFeature, reason, r_offset(r));
    }
    return wtype::err_ok();
}

fn r_peek(r: const Reader&) -> u8, wtype::Error {
    if r.pos >= r.data.len {
        return 0, r_err(r, "unexpected end of input");
    }
    return r.data[r.pos], wtype::err_ok();
}

fn r_byte(r: Reader&) -> u8, wtype::Error {
    if r.pos >= r.data.len {
        return 0, r_err(r, "unexpected end of input");
    }
    let b = r.data[r.pos];
    r.pos += 1;
    return b, wtype::err_ok();
}

fn r_take(r: Reader&, n: i64) -> const u8[:], wtype::Error {
    if n < 0 || n > r_remaining(r) {
        return r.data[..0], r_err(r, "length exceeds input");
    }
    let start = r.pos;
    r.pos += n;
    return r.data[start..start + n], wtype::err_ok();
}

fn r_child(r: Reader&, n: i64) -> Reader, wtype::Error {
    let start_abs = r_offset(r);
    let slice, e = r_take(r, n);
    if !wtype::err_is_ok(e) {
        return Reader { data: r.data[..0], pos: 0, base: start_abs, features: r.features }, e;
    }
    return Reader { data: slice, pos: 0, base: start_abs, features: r.features }, wtype::err_ok();
}

fn r_finish(r: const Reader&) -> wtype::Error {
    if r.pos != r.data.len {
        return r_err(r, "trailing bytes");
    }
    return wtype::err_ok();
}

fn r_u32(r: Reader&) -> u32, wtype::Error {
    if r.pos < r.data.len {
        let b = r.data[r.pos];
        if b < 0x80 {
            r.pos += 1;
            return b as u32, wtype::err_ok();
        }
    }
    let v, e = r_unsigned(r, 32);
    return v as u32, e;
}

fn r_u64(r: Reader&) -> u64, wtype::Error {
    if r.pos < r.data.len {
        let b = r.data[r.pos];
        if b < 0x80 {
            r.pos += 1;
            return b as u64, wtype::err_ok();
        }
    }
    return r_unsigned(r, 64);
}

fn r_unsigned(r: Reader&, bits: u32) -> u64, wtype::Error {
    if bits == 0 || bits > 64 { return 0, r_err(r, "unsupported integer width"); }
    if r.pos < r.data.len {
        let b = r.data[r.pos];
        if b < 0x80 && (bits >= 7 || (b >> bits) == 0) {
            r.pos += 1;
            return b as u64, wtype::err_ok();
        }
    }
    var result: u64 = 0;
    var shift: u32 = 0;
    while shift < bits {
        let b, e = r_byte(r);
        if !wtype::err_is_ok(e) { return 0, e; }
        let low: u64 = b & 0x7F;
        if shift + 7 > bits && (low >> (bits - shift)) != 0 {
            return 0, r_err(r, "unsigned LEB overflow");
        }
        result |= low << shift;
        if (b & 0x80) == 0 { return result, wtype::err_ok(); }
        shift += 7;
    }
    return 0, r_err(r, "unterminated LEB");
}

fn r_signed(r: Reader&, bits: u32) -> i64, wtype::Error {
    if bits == 0 || bits > 64 { return 0, r_err(r, "unsupported integer width"); }
    if bits >= 7 && r.pos < r.data.len {
        let b = r.data[r.pos];
        if b < 0x80 {
            r.pos += 1;
            return if b < 0x40 { b as i64 } else { (b as i64) - 128 }, wtype::err_ok();
        }
    }
    var result: u64 = 0;
    var shift: u32 = 0;
    var b: u8 = 0;
    while true {
        let byte_val, e = r_byte(r);
        if !wtype::err_is_ok(e) { return 0, e; }
        b = byte_val;
        let low: u64 = b & 0x7F;
        if shift + 7 >= bits {
            let rem_bits = bits - shift;
            let sign_bit: u8 = (1 as u8) << (rem_bits - 1);
            let mask: u8 = (0x7F as u8) & ~(((1 as u8) << rem_bits) - 1);
            if (b & sign_bit) != 0 {
                if (b & mask) != mask {
                    return 0, r_err(r, "signed LEB overflow");
                }
            } else {
                if (b & mask) != 0 {
                    return 0, r_err(r, "signed LEB overflow");
                }
            }
            if (b & 0x80) != 0 { return 0, r_err(r, "unterminated LEB"); }
        }
        if shift < 64 {
            result |= low << shift;
        }
        shift += 7;
        if (b & 0x80) == 0 {
            break;
        }
    }
    if shift < 64 && (b & 0x40) != 0 {
        result |= (~(0 as u64)) << shift;
    }
    return result as! i64, wtype::err_ok();
}

fn r_memory_offset(r: Reader&) -> u64, wtype::Error {
    if r.features.memory64 {
        return r_u64(r);
    }
    let v, e = r_u32(r);
    return v, e;
}

fn is_valid_utf8(s: const u8[:]) -> bool {
    var i: i64 = 0;
    while i < s.len {
        let b0 = s[i];
        if b0 < 0x80 {
            i += 1;
        } else if b0 >= 0xC2 && b0 <= 0xDF {
            if i + 1 >= s.len { return false; }
            let b1 = s[i + 1];
            if (b1 & 0xC0) != 0x80 { return false; }
            i += 2;
        } else if b0 >= 0xE0 && b0 <= 0xEF {
            if i + 2 >= s.len { return false; }
            let b1 = s[i + 1];
            let b2 = s[i + 2];
            if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 { return false; }
            if b0 == 0xE0 && b1 < 0xA0 { return false; }
            if b0 == 0xED && b1 >= 0xA0 { return false; }
            i += 3;
        } else if b0 >= 0xF0 && b0 <= 0xF4 {
            if i + 3 >= s.len { return false; }
            let b1 = s[i + 1];
            let b2 = s[i + 2];
            let b3 = s[i + 3];
            if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 || (b3 & 0xC0) != 0x80 { return false; }
            if b0 == 0xF0 && b1 < 0x90 { return false; }
            if b0 == 0xF4 && b1 >= 0x90 { return false; }
            i += 4;
        } else {
            return false;
        }
    }
    return true;
}

fn r_name_span(r: Reader&) -> wtype::Span, wtype::Error {
    let n, e0 = r_u32(r);
    if !wtype::err_is_ok(e0) { return wtype::Span {}, e0; }
    let n64: i64 = n;
    let start = r_offset(r);
    let slice, e1 = r_take(r, n64);
    if !wtype::err_is_ok(e1) { return wtype::Span {}, e1; }
    if !is_valid_utf8(slice) {
        return wtype::Span {}, r_err(r, "invalid UTF-8 name");
    }
    return wtype::Span { start: start, end: start + n64 }, wtype::err_ok();
}

fn r_count(r: Reader&) -> i64, wtype::Error {
    let n, e = r_u32(r);
    if !wtype::err_is_ok(e) { return 0, e; }
    let n64: i64 = n;
    if n64 > r_remaining(r) {
        return 0, r_err(r, "vector count exceeds remaining bytes");
    }
    return n64, wtype::err_ok();
}

fn r_bool(r: Reader&) -> bool, wtype::Error {
    let b, e = r_byte(r);
    if !wtype::err_is_ok(e) { return false, e; }
    if b == 0 { return false, wtype::err_ok(); }
    if b == 1 { return true, wtype::err_ok(); }
    return false, r_err(r, "invalid boolean");
}

fn r_u32le(r: Reader&) -> u32, wtype::Error {
    let s, e = r_take(r, 4);
    if !wtype::err_is_ok(e) { return 0, e; }
    return binary::u32le(s, 0), wtype::err_ok();
}

fn r_u64le(r: Reader&) -> u64, wtype::Error {
    let s, e = r_take(r, 8);
    if !wtype::err_is_ok(e) { return 0, e; }
    return binary::u64le(s, 0), wtype::err_ok();
}

// Replace one maximal invalid subsequence
// at a time. A non-continuation starts the next character.
fn append_lossy_utf8(bytes: const u8[:], out: u8[>..]&) {
    var i: i64 = 0;
    while i < bytes.len {
        let start = i;
        let c = bytes[i];
        i += 1;
        if c < 128 { out.push(c); continue; }
        var n: i64 = 0;
        if c >= 0xc2 && c <= 0xdf { n = 1; }
        if c >= 0xe0 && c <= 0xef { n = 2; }
        if c >= 0xf0 && c <= 0xf4 { n = 3; }
        while i <= start+n && i < bytes.len {
            let b = bytes[i];
            if b < 0x80 || b > 0xbf { break; }
            if i == start+1 && ((c == 0xe0 && b < 0xa0) || (c == 0xed && b > 0x9f)
                || (c == 0xf0 && b < 0x90) || (c == 0xf4 && b > 0x8f)) { break; }
            i += 1;
        }
        if n != 0 && i == start+n+1 { out.append(bytes[start..i]); }
        else { out.append("\xef\xbf\xbd"); }
    }
}
