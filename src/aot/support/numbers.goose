// Compiled separately by goosew, then linked by wtime-aot into programs
// importing numeric I/O. Only these three primitives cross into native code.
extern fn put(index: i64, byte: i32) = "number_put";
extern fn read_byte() -> i32 = "number_read";
extern fn input_error() = "number_error";

// Exact integer arithmetic for the Dragon4 shortest-decimal algorithm.
// The smallest lower boundary needs a denominator of 2^1076. 36 words
// leave room for normalization and one decimal digit of carry.
struct Nat {
    words: u32[36] = [0; 36],
    used: i64 = 1,
}

fn scale(n: Nat&, factor: u32) {
    var carry: u64 = 0;
    for i in n.used {
        let v = (n.words[i] as u64) * (factor as u64) + carry;
        n.words[i] = v as! u32;
        carry = v >> 32;
    }
    if carry != 0 {
        n.words[n.used] = carry as u32;
        n.used += 1;
    }
}

fn shift(n: Nat&, bits: i64) {
    var left = bits;
    while left >= 31 {
        scale(n, 0x80000000);
        left -= 31;
    }
    if left > 0 { scale(n, (1 as u32) << (left as u32)); }
}

fn cmp(x: const Nat&, y: const Nat&) -> i64 {
    if x.used != y.used { return x.used - y.used; }
    var i = x.used;
    while i > 0 {
        i -= 1;
        if x.words[i] != y.words[i] { return (x.words[i] as i64) - (y.words[i] as i64); }
    }
    return 0;
}

fn subtract(x: Nat&, y: const Nat&) {
    var borrow: u64 = 0;
    for i in x.used {
        let part: u64 = if i < y.used { y.words[i] } else { 0 };
        let v = (x.words[i] as u64) - part - borrow;
        x.words[i] = v as! u32;
        borrow = v >> 63;
    }
    while x.used > 1 && x.words[x.used - 1] == 0 { x.used -= 1; }
}

fn shortest(m: u64, exponent: i64, narrow_lower: bool, digits: u8[17]&) -> i64, i64 {
    // At binary powers above the normal/subnormal boundary the predecessor
    // is half as far away as the successor. Endpoints belong to even m.
    var n = Nat {};
    var d = Nat {};
    var lower = Nat {};
    var upper = Nat {};
    n.words[0] = (m << 2) as! u32;
    n.words[1] = (m >> 30) as u32;
    if n.words[1] != 0 { n.used = 2; }
    d.words[0] = 1;
    lower.words[0] = if narrow_lower { 1 } else { 2 };
    upper.words[0] = 2;
    if exponent < 2 {
        shift(d, 2 - exponent);
    } else {
        shift(n, exponent - 2);
        shift(lower, exponent - 2);
        shift(upper, exponent - 2);
    }
    var first: i64 = 0;
    while cmp(n, d) >= 0 { scale(d, 10); first += 1; }
    while cmp(n, d) < 0 {
        scale(n, 10);
        scale(lower, 10);
        scale(upper, 10);
        first -= 1;
    }
    let inclusive = (m & 1) == 0;
    var count: i64 = 0;
    while count < 17 {
        var digit: u8 = 0;
        while cmp(n, d) >= 0 { subtract(n, d); digit += 1; }
        digits[count] = digit;
        count += 1;
        var gap = d;
        subtract(gap, n);
        let low = cmp(n, lower);
        let high = cmp(gap, upper);
        let down = low < 0 || (inclusive && low == 0);
        let up = high < 0 || (inclusive && high == 0);
        if up || down {
            let side = cmp(n, gap);
            if up && (!down || side > 0 || (side == 0 && (digit & 1) != 0)) {
                while count > 0 && digits[count - 1] == 9 { count -= 1; }
                if count == 0 {
                    first += 1;
                    digits[0] = 1;
                    count = 1;
                } else { digits[count - 1] += 1; }
            }
            break;
        }
        scale(n, 10);
        scale(lower, 10);
        scale(upper, 10);
    }
    while count > 1 && digits[count - 1] == 0 { count -= 1; }
    return count, first;
}

// Mode 0 is f32, 1 is f64 and 2 returns raw digits with the signed decimal
// point position in the upper bits and the length in the low byte.
export fn number_format(bits: u64, mode: i64) -> i64 {
    let width: i64 = if mode == 0 { 23 } else { 52 };
    let bias: i64 = if mode == 0 { 127 } else { 1023 };
    let sign = if mode == 0 { (bits >> 31) & 1 } else { bits >> 63 };
    let unit = (1 as u64) << (width as u32);
    let exp = ((bits >> (width as u32)) & ((2 * bias + 1) as u64)) as i64;
    let fraction = bits & (unit - 1);
    let special = exp == 2 * bias + 1;
    let zero = exp == 0 && fraction == 0;
    if mode == 2 && (special || zero) { return 0; }
    if special && fraction != 0 {
        put(0, 'n'); put(1, 'a'); put(2, 'n');
        return 3;
    }
    var pos: i64 = 0;
    if sign != 0 && mode != 2 { put(pos, '-'); pos += 1; }
    if special {
        put(pos, 'i'); put(pos + 1, 'n'); put(pos + 2, 'f');
        return pos + 3;
    }
    if zero {
        put(pos, '0'); put(pos + 1, '.'); put(pos + 2, '0');
        return pos + 3;
    }
    let m = if exp == 0 { fraction } else { fraction | unit };
    let exponent = (if exp == 0 { 1 } else { exp }) - bias - width;
    var digits: u8[17] = [0; 17];
    let count, first = shortest(m, exponent, exp > 1 && fraction == 0, digits);
    if mode == 2 {
        for i in count { put(i, 48 + (digits[i] as i32)); }
        return ((first + 1) << 8) | count;
    }
    if first < -4 || (first >= 15 && first >= count) {
        for i in count {
            if i == 1 { put(pos, '.'); pos += 1; }
            put(pos, 48 + (digits[i] as i32)); pos += 1;
        }
        put(pos, 'e'); pos += 1;
        put(pos, if first < 0 { '-' } else { '+' }); pos += 1;
        let magnitude = (if first < 0 { -first } else { first }) as i32;
        if magnitude >= 100 { put(pos, 48 + magnitude / 100); pos += 1; }
        put(pos, 48 + (magnitude / 10) % 10);
        put(pos + 1, 48 + magnitude % 10);
        return pos + 2;
    }
    if first < 0 { put(pos, '0'); pos += 1; }
    var i: i64 = 0;
    while i <= first {
        put(pos, if i < count { 48 + (digits[i] as i32) } else { 48 });
        pos += 1;
        i += 1;
    }
    put(pos, '.'); pos += 1;
    if i >= count { put(pos, '0'); return pos + 1; }
    var zeroes = -first - 1;
    while zeroes > 0 { put(pos, '0'); pos += 1; zeroes -= 1; }
    while i < count { put(pos, 48 + (digits[i] as i32)); pos += 1; i += 1; }
    return pos;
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
