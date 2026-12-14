namespace wconf;

import std;
import conformance.sexpr;

// Unsigned integers in base 2^32, least significant word first. Keep
// decimal literals exact until the final rounding to the requested width.
fn literal_mul_add(words: u32[>..]&, factor: u32, add: u32) {
    var carry: u64 = add;
    for i in words.len {
        let v = (words[i] as u64) * (factor as u64) + carry;
        words[i] = v as! u32;
        carry = v >> 32;
    }
    if carry != 0 { words.push(carry as! u32); }
}

fn literal_cmp(a: const u32[:], b: const u32[:]) -> i64 {
    if a.len != b.len { return a.len - b.len; }
    var i = a.len;
    while i > 0 {
        i -= 1;
        if a[i] != b[i] { return (a[i] as i64) - (b[i] as i64); }
    }
    return 0;
}

fn literal_sub(a: u32[>..]&, b: const u32[:]) {
    var borrow: u64 = 0;
    for i in a.len {
        let rhs: u64 = if i < b.len { b[i] } else { 0 };
        let v = (a[i] as u64) - rhs - borrow;
        a[i] = v as! u32;
        borrow = v >> 63;
    }
    while a.len > 0 && a[a.len - 1] == 0 { let _ = a.pop(); }
}

// Encode n/d * 2^scale. Normalize to [1,2), then divide only far enough
// to produce a significand and the remainder needed for ties-to-even.
fn literal_round(n: u32[>..]&, d: u32[>..]&, scale: i64, sticky: bool, width: i64, bias: i64) -> u64, bool {
    var exp = scale;
    if literal_cmp(n, d) < 0 {
        while literal_cmp(n, d) < 0 {
            literal_mul_add(n, 2, 0);
            exp -= 1;
        }
    } else {
        while literal_cmp(n, d) >= 0 {
            literal_mul_add(d, 2, 0);
            exp += 1;
        }
        literal_mul_add(n, 2, 0);
        exp -= 1;
    }
    if exp > bias { return ((2 * bias + 1) as u64) << (width as u32), false; }
    let base = if exp < 1 - bias { 1 - bias } else { exp };
    let bits = width + 1 + exp - base;
    if bits < 0 { return 0, true; }
    var mantissa: u64 = 0;
    for _ in bits {
        mantissa <<= 1;
        if literal_cmp(n, d) >= 0 {
            literal_sub(n, d);
            mantissa |= 1;
        }
        literal_mul_add(n, 2, 0);
    }
    let cmp = literal_cmp(n, d);
    if cmp > 0 || (cmp == 0 && (sticky || (mantissa & 1) != 0)) { mantissa += 1; }
    // Addition folds the implicit leading bit and rounding carry into the exponent.
    let encoded = (((base + bias - 1) as u64) << (width as u32)) + mantissa;
    return encoded, encoded < (((2 * bias + 1) as u64) << (width as u32));
}

fn literal_digit(b: u8, hex: bool) -> i64 {
    let v = hex_nibble(b);
    if !hex && v >= 10 { return -1; }
    return v;
}

// Classify a rejected literal independently of the destination width.
// A valid integer token can overflow u64 before the last digit.
fn integer_token(s: const u8[:]) -> bool {
    var i: i64 = if s.len > 0 && (s[0] == '-' || s[0] == '+') { 1 } else { 0 };
    let hex = i+2 <= s.len && s[i..i+2] == "0x";
    if hex { i += 2; }
    var digit = false;
    while i < s.len {
        if s[i] == '_' && digit { digit = false; }
        else if literal_digit(s[i],hex) >= 0 { digit = true; }
        else { return false; }
        i += 1;
    }
    return digit;
}

fn parse_wat_int(s: const u8[:], width: i64) -> i64, bool {
    if s.len == 0 { return 0, false; }
    let negative = s[0] == '-';
    var i: i64 = if negative || s[0] == '+' { 1 } else { 0 };
    let hex = i + 2 <= s.len && s[i..i+2] == "0x";
    if hex { i += 2; }
    let base: u64 = if hex { 16 } else { 10 };
    let top = (1 as u64) << ((width - 1) as u32);
    let limit = if negative { top } else { top | (top - 1) };
    var value: u64 = 0;
    var digit = false;
    while i < s.len {
        if s[i] == '_' && digit {
            digit = false;
        } else {
            let v = literal_digit(s[i], hex);
            if v < 0 || value > (limit - (v as u64)) / base { return 0, false; }
            value = value * base + (v as u64);
            digit = true;
        }
        i += 1;
    }
    if negative { value = (0 as u64) - value; }
    return value as! i64, digit;
}

fn parse_wat_i64(s: const u8[:]) -> i64, bool {
    parse_wat_int(s, 64)
}

fn parse_wat_float(s: const u8[:], width: i64, bias: i64, allow_overflow: bool = false) -> u64, bool {
    if s.len == 0 { return 0, false; }
    var i: i64 = 0;
    let sign_bit: u64 = if width == 23 { 0x80000000 } else { 0x8000000000000000 };
    let sign: u64 = if s[0] == '-' { sign_bit } else { 0 };
    if s[0] == '-' || s[0] == '+' { i += 1; }
    let inf = ((2 * bias + 1) as u64) << (width as u32);
    let implicit = (1 as u64) << (width as u32);
    if s[i..] == "inf" { return sign | inf, true; }
    if s[i..] == "nan" { return sign | inf | (implicit >> 1), true; }
    if i + 6 <= s.len && s[i..i+6] == "nan:0x" {
        i += 6;
        var payload: u64 = 0;
        var digit = false;
        while i < s.len {
            if s[i] == '_' && digit {
                digit = false;
            } else {
                let v = hex_nibble(s[i]);
                if v < 0 { return 0, false; }
                payload = (payload << 4) | (v as u64);
                if payload >= implicit { return 0, false; }
                digit = true;
            }
            i += 1;
        }
        return sign | inf | payload, digit && payload != 0;
    }

    let hex = i + 2 <= s.len && s[i..i+2] == "0x";
    if hex { i += 2; }
    let radix: u32 = if hex { 16 } else { 10 };
    var n: u32[>..] = [];
    var scale: i64 = 0;
    var digits: i64 = 0;
    var dot = false;
    var sticky = false;
    if i >= s.len || literal_digit(s[i], hex) < 0 { return 0, false; }
    while i < s.len {
        let v = literal_digit(s[i], hex);
        if v >= 0 {
            // Binary64 rounding midpoints have at most 768 significant
            // decimal digits. Extra nonzero digits only break exact ties.
            if digits < 800 {
                literal_mul_add(n, radix, v as u32);
                if n.len != 0 { digits += 1; }
            } else {
                sticky = sticky || v != 0;
                scale += 1;
            }
            if dot { scale -= 1; }
        } else if s[i] == '.' && !dot {
            dot = true;
        } else if s[i] == '_' {
            if literal_digit(s[i-1], hex) < 0 || i + 1 >= s.len || literal_digit(s[i+1], hex) < 0 { return 0, false; }
        } else { break; }
        i += 1;
    }
    if hex { scale *= 4; }
    if i < s.len {
        if hex {
            if s[i] != 'p' && s[i] != 'P' { return 0, false; }
        } else if s[i] != 'e' && s[i] != 'E' { return 0, false; }
        i += 1;
        let negative = i < s.len && s[i] == '-';
        if negative || (i < s.len && s[i] == '+') { i += 1; }
        var exponent: i64 = 0;
        var digit = false;
        while i < s.len {
            if s[i] == '_' && digit {
                digit = false;
            } else {
                let v = literal_digit(s[i], false);
                if v < 0 { return 0, false; }
                if exponent <= 4 * s.len + 4096 { exponent = exponent * 10 + v; }
                digit = true;
            }
            i += 1;
        }
        if !digit { return 0, false; }
        scale += if negative { -exponent } else { exponent };
    }
    if n.len == 0 { return sign, true; }
    var d: u32[>..] = [1];
    if !hex {
        if digits + scale > 309 { return sign | inf, allow_overflow; }
        if digits + scale < -323 { return sign, true; }
        if scale > 0 {
            for _ in scale { literal_mul_add(n, 5, 0); }
        } else {
            for _ in 0..(0 - scale) { literal_mul_add(d, 5, 0); }
        }
    }
    let bits, ok = literal_round(n, d, scale, sticky, width, bias);
    return sign | bits, ok || (allow_overflow && bits == inf);
}

fn parse_wat_f64_bits(s: const u8[:]) -> u64, bool {
    parse_wat_float(s, 52, 1023)
}

fn parse_wat_f32_bits(s: const u8[:]) -> u32, bool {
    let bits, ok = parse_wat_float(s, 23, 127);
    return bits as! u32, ok;
}

// Decimal CLI and host syntax, including leading points and Infinity.
fn parse_decimal_float(s: const u8[:], width: i64, bias: i64) -> u64, bool {
    if s.len == 0 { return 0, false; }
    let first: i64 = if s[0] == '+' || s[0] == '-' { 1 } else { 0 };
    var normalized: u8[>..] = [];
    for i in s.len {
        let c = s[i];
        if c == '_' || c == ':' || c == 'x' || c == 'X' { return 0, false; }
        if i == first && c == '.' {
            if i + 1 >= s.len || s[i + 1] < '0' || s[i + 1] > '9' { return 0, false; }
            normalized.push('0');
        }
        normalized.push(if c >= 'A' && c <= 'Z' { c + 32 } else { c });
    }
    if normalized[first..] == "infinity" { normalized.resize(first + 3, 0); }
    return parse_wat_float(normalized, width, bias, true);
}
