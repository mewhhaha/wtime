import types.decimal;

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

// Match standalone bench_input_f64: keep the first 18 digits, then scale
// with individual binary64 operations. Stop when further scaling is inert.
export fn number_decimal() -> f64 {
    var c = first_byte();
    let negative = c == '-';
    if negative || c == '+' { c = read_byte(); }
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
