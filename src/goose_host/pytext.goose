namespace wgoose;

import std;
import binary;
import conformance.literals;

// Goose's benchmark input uses Python-style decimal tokens read as Latin-1.
fn skip_byte(b: u8) -> bool { b == 32 || (b >= 9 && b <= 13) }
fn digit(b: u8) -> bool { b >= '0' && b <= '9' }

fn refused(token: const u8[:], floating: bool, msg: u8[>..]&) {
    msg.append(if floating { "could not convert string to float: " } else { "invalid literal for int() with base 10: " });
    var single = false;
    var double = false;
    for c in token {
        if c == 39 { single = true; }
        if c == 34 { double = true; }
    }
    let quote: u8 = if single && !double { 34 } else { 39 };
    let hex = "0123456789abcdef";
    var repr: u8[>..] = [];
    repr.push(quote);
    for c in token {
        if c == quote || c == 92 { repr.push(92); repr.push(c); }
        else if c < 32 || (c >= 127 && c <= 160) || c == 173 {
            repr.append("\\x");
            repr.push(hex[c >> 4]);
            repr.push(hex[c & 15]);
        } else { push_utf8(repr, c); }
    }
    repr.push(quote);
    // int() shows at most 200 characters, including the opening quote.
    var chars: i64 = 0;
    for c in repr {
        if (c & 192) != 128 {
            if !floating && chars == 200 { break; }
            chars += 1;
        }
        msg.push(c);
    }
}

fn input_bits(token: const u8[:], floating: bool, msg: u8[>..]&) -> u64 {
    var start: i64 = 0;
    var end = token.len;
    while start < end && (token[start] == 133 || token[start] == 160) { start += 1; }
    while end > start && (token[end - 1] == 133 || token[end - 1] == 160) { end -= 1; }
    var text: u8[>..] = [];
    for i in start..end {
        if token[i] != '_' { text.push(token[i]); }
        else if i == start || i + 1 == end || !digit(token[i - 1]) || !digit(token[i + 1]) {
            refused(token, floating, msg);
            return 0;
        }
    }
    if floating {
        let bits, ok = wconf::parse_decimal_float(text, 52, 1023);
        if !ok { refused(token, true, msg); }
        return bits;
    }
    let negative = text.len > 0 && text[0] == '-';
    let skip: i64 = if negative || (text.len > 0 && text[0] == '+') { 1 } else { 0 };
    if text.len == skip { refused(token, false, msg); return 0; }
    for c in text[skip..] {
        if !digit(c) { refused(token, false, msg); return 0; }
    }
    if text.len - skip > 4300 {
        format(msg, "Exceeds the limit (4300 digits) for integer string conversion: value has ", text.len - skip,
            " digits; use sys.set_int_max_str_digits() to increase the limit");
        return 0;
    }
    var n: u64 = 0;
    let limit: u64 = if negative { 0x8000000000000000 } else { 0x7fffffffffffffff };
    for c in text[skip..] {
        let d = (c - '0') as u64;
        if n > (limit - d) / 10 { msg.append("host input exceeds i64"); return 0; }
        n = n * 10 + d;
    }
    return if negative { (0 as u64) - n } else { n };
}
