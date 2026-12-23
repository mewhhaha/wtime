import types.decimal;
// These lower directly to Wasm reinterpret instructions. Importing the
// full binary module here would recursively pull in the numeric host.
extern fn f64_of_bits(bits: u64) -> f64 = "gs_f64_from_bits";
extern fn bits_of_f64(v: f64) -> u64 = "gs_f64_to_bits";

// Compiled separately by goosew, then linked by wtime-aot into programs
// importing numeric I/O. Only these three primitives cross into native code.
extern fn put(index: i64, byte: i32) = "number_put";
extern fn read_byte() -> i32 = "number_read";
extern fn input_error() = "number_error";

export fn number_format(bits: u64, mode: i64) -> i64 {
    return decimal::render(bits, mode) { index, byte => put(index, byte as i32) };
}

fn first_byte() -> i32 {
    var c = read_byte();
    while c == 32 || (c >= 9 && c <= 13) { c = read_byte(); }
    return c;
}

export fn number_integer() -> i64 {
    var c = first_byte();
    let negative = c == '-';
    if negative || c == '+' { c = read_byte(); }
    if c < '0' || c > '9' { input_error(); }
    var v: u64 = 0;
    while c >= '0' && c <= '9' {
        v = v * 10 + ((c - 48) as u64);
        c = read_byte();
    }
    return (if negative { 0 - v } else { v }) as! i64;
}

// Read a letter in either case. The linker drops this module's data, so
// compare single characters instead of string constants.
fn expect_letter(letter: i32) {
    if (read_byte() | 32) != letter { input_error(); }
}

fn end_of_token(c: i32) {
    if c >= 0 && c != 32 && (c < 9 || c > 13) { input_error(); }
}

// Match standalone bench_input_f64: keep the first 18 digits, then scale
// with individual binary64 operations. Stop when further scaling is inert.
// `nan`, `inf` and `infinity` are accepted in either case, as in the other hosts.
export fn number_decimal() -> f64 {
    var c = first_byte();
    let negative = c == '-';
    if negative || c == '+' { c = read_byte(); }
    let sign: u64 = if negative { 0x8000000000000000 } else { 0 };
    if (c | 32) == 'n' {
        expect_letter('a'); expect_letter('n');
        end_of_token(read_byte());
        return f64_of_bits(sign | 0x7ff8000000000000);
    }
    if (c | 32) == 'i' {
        expect_letter('n'); expect_letter('f');
        c = read_byte();
        if (c | 32) == 'i' {
            expect_letter('n'); expect_letter('i'); expect_letter('t'); expect_letter('y');
            c = read_byte();
        }
        end_of_token(c);
        return f64_of_bits(sign | 0x7ff0000000000000);
    }
    var n: i64 = 0;
    var count: i64 = 0;
    var power: i64 = 0;
    var dot = false;
    while true {
        if c == '.' && !dot {
            dot = true;
        } else if c >= '0' && c <= '9' {
            if count < 18 {
                n = n * 10 + ((c - 48) as i64);
                count += 1;
                if dot { power -= 1; }
            } else if !dot { power += 1; }
        } else { break; }
        c = read_byte();
    }
    if count == 0 { input_error(); }
    if c == 'e' || c == 'E' {
        c = read_byte();
        let minus = c == '-';
        if minus || c == '+' { c = read_byte(); }
        var e: i64 = 0;
        while c >= '0' && c <= '9' {
            e = e * 10 + ((c - 48) as i64);
            c = read_byte();
        }
        power += if minus { -e } else { e };
    }
    var x = n as f64;
    while power > 0 {
        let y = x * 10.0;
        if y == x { break; }
        x = y;
        power -= 1;
    }
    while power < 0 && x != 0.0 { x /= 10.0; power += 1; }
    return if negative { -x } else { x };
}

// Shared by the frexp and ldexp host adapters. Return bits verbatim for
// signed zero, infinity and NaNs, including the original NaN payload.
export fn number_scale(value: u64, power: i32, split: i32) -> u64 {
    var bits = value;
    var field = (bits>>52)&2047;
    let finite = field != 2047 && (bits<<1) != 0;
    if split != 0 {
        var exponent: i32 = 0;
        if finite {
            if field == 0 {
                bits = bits_of_f64(f64_of_bits(bits)*18014398509481984.0);
                field = (bits>>52)&2047;
                exponent = -54;
            }
            exponent += (field as i32)-1022;
            bits = (bits&0x800fffffffffffff)|0x3fe0000000000000;
        }
        // Send the four bytes to the private numeric scratch area. The
        // host validates the destination before copying them to the guest.
        for i in 4 { put(i,(exponent>>(i*8))&255); }
        return bits;
    }
    if !finite { return bits; }
    var n = power;
    if n > 4096 { n = 4096; }
    if n < -4096 { n = -4096; }
    var x = f64_of_bits(bits);
    while n > 1023 {
        x *= f64_of_bits(0x7fe0000000000000);
        n -= 1023;
    }
    // Leave 53 bits of headroom to avoid rounding a subnormal twice.
    while n < -1022 {
        x *= f64_of_bits(0x0360000000000000);
        n += 969;
    }
    return bits_of_f64(x*f64_of_bits(((n+1023) as u64)<<52));
}
