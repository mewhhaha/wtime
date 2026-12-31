// The runtime of a compiled program: what goosew's programs import, on raw
// Linux system calls. It is compiled by this compiler too and has a memory of
// its own. Addresses of the program are offsets in its memory, at BASE. The
// program isn't trusted: each address is checked, and it reaches only the files
// and variables that the options in front of its arguments allow.
import std;
import decimal;

const BASE: i64 = 1 << 42;
const MOST: i64 = 1 << 42; // what lies past the memory's end faults

// Primitives, a few instructions each (elf.goose).
extern fn sys(n: i64, a: i64, b: i64 = 0, c: i64 = 0, d: i64 = 0, e: i64 = 0, f: i64 = 0) -> i64;
extern fn here(x: const u8[:]) -> i64; // the address of our own data
extern fn own_base() -> i64;
extern fn get(address: i64) -> i64;
extern fn get8(address: i64) -> i64;
extern fn put(address: i64, v: i64);
extern fn move(to: i64, from: i64, n: i64);
extern fn cas(address: i64, old: i64, new: i64) -> i64;
extern fn call_guest(f: i64, a: i64, b: i64) -> i64;
extern fn bits_of(v: f64) -> u64 = "gs_f64_to_bits";
extern fn f64_of(v: u64) -> f64 = "gs_f64_from_bits";

var args_at: i64 = 0;
var reserve_fn: i64 = 0;
var stack_low: i64 = 0;
var chunk: u8[65536] = [0; 65536];

// Options of the program, as with wtime-aot.
var first_arg: i64 = 1;
var grants: i64[32] = [0; 32]; var ngrants: i64 = 0; // directories
var keys: i64[56] = [0; 56]; var nkeys: i64 = 0;     // variables
var trusted = false;                                  // may do everything and has no options
var may_fork = false;
var clock_step: i64 = 0;                              // -1 for no clock
var limit: i64 = 268435456;                           // bytes read at once or written to files
var written: i64 = 0;

// Input that can't be used.
fn refuse() { let s = "Host: host failure\n"; let _ = sys(1, 2, here(s), s.len); quit(1); }
fn fault() { let s = "Trap: out of bounds\n"; let _ = sys(1, 2, here(s), s.len); quit(1); }
// The address of a part of the program's memory.
fn part(ptr: i64, n: i64) -> i64 {
    if ptr < 0 || n < 0 || ptr > MOST || n > MOST - ptr { fault(); }
    return BASE + ptr;
}
fn close(fd: i64) { let _ = sys(3, fd); }

fn show(fd: i64, s: const u8[:]) { write_all(fd, here(s), s.len); }
fn write_all(fd: i64, from: i64, n: i64) -> bool {
    var pos: i64 = 0;
    while pos < n {
        let k = sys(1, fd, from + pos, n - pos);
        if k == -4 { continue; }
        if k == -14 { fault(); }
        if k <= 0 { return false; }
        pos += k;
    }
    return true;
}
fn quit(code: i64) { let _ = sys(231, code); }

// Called first, with the stack Linux gave us and the addresses of the signal
// handler, its return and the program's goose.reserve.
export fn begin(stack: i64, handler: i64, back: i64, reserve: i64, low: i64, trust: i64) {
    args_at = stack; reserve_fn = reserve; stack_low = low;
    // The handler needs a stack of its own, for stack overflows.
    var alt: i64[3] = [low - 81920, 0, 65536];
    let _ = sys(131, here(bytes_of(alt)), 0);
    // SIGINFO, ONSTACK, RESTORER, NODEFER
    var act: i64[4] = [handler, 0x4c000004, back, 0];
    for s in [4, 5, 7, 8, 11] { let _ = sys(13, s, here(bytes_of(act)), 0, 8); }
    trusted = trust != 0;
    if trusted {
        may_fork = true;
        grants[0] = sys(2, here("/\0"), 0x90000); ngrants = 1;
        keys[0] = here("*\0"); nkeys = 1;
    } else { options(); }
    clock_start = clock(1);
}
fn text_is(at: i64, s: const u8[:]) -> bool {
    for c, i in s { if get8(at + i) != c { return false; } }
    return get8(at + s.len) == 0;
}
fn number(at: i64) -> i64 {
    var v: i64 = 0; var i: i64 = 0;
    while get8(at + i) != 0 {
        let c = get8(at + i) - 48;
        if c < 0 || c > 9 || v > (0x7fffffffffffffff - c) / 10 { quit(2); }
        v = v * 10 + c;
        i += 1;
    }
    if i == 0 { quit(2); }
    return v;
}
fn options() {
    let count = get(args_at);
    while first_arg < count {
        let at = get(args_at + 8 + first_arg * 8);
        let next = get(args_at + 16 + first_arg * 8);
        if text_is(at, "--") { first_arg += 1; return; }
        if text_is(at, "--allow-fork") { may_fork = true; first_arg += 1; continue; }
        if text_is(at, "--no-clock") { clock_step = -1; first_arg += 1; continue; }
        let files = text_is(at, "--allow-files"); let env = text_is(at, "--allow-env");
        let coarse = text_is(at, "--clock-coarsen-ns"); let out = text_is(at, "--output-limit");
        // Limits of time and stack are for a launcher.
        if !files && !env && !coarse && !out && !text_is(at, "--time-limit") && !text_is(at, "--stack-limit-mib") { return; }
        first_arg += 2;
        if next == 0 { quit(2); }
        if files {
            let fd = sys(2, next, 0x90000);
            if fd < 0 || ngrants == grants.len { quit(2); }
            grants[ngrants] = fd; ngrants += 1;
        }
        if env { if nkeys == keys.len { quit(2); } keys[nkeys] = next; nkeys += 1; }
        if coarse { clock_step = number(next); if clock_step == 0 { quit(2); } }
        if out { limit = number(next); }
    }
}
// Whether the division at an address has a divisor that isn't zero.
fn overflows(at: i64, registers: i64) -> bool {
    let rex = if get8(at) >> 4 == 4 { get8(at) } else { 0 };
    let r = (get8(at + (if rex != 0 { 2 } else { 1 })) & 7) | ((rex & 1) << 3);
    let places: u8[16] = [13, 14, 12, 11, 15, 10, 9, 8, 0, 1, 2, 3, 4, 5, 6, 7];
    let v = get(registers + places[r] * 8);
    return (if (rex & 8) != 0 { v } else { v & 0xffffffff }) != 0;
}
export fn trap(signal: i64, address: i64, context: i64) {
    let registers = context + 40; let at = get(registers + 128);
    let kind = if signal == 5 { get8(at) } else { 0 };
    if signal == 4 { show(2, "Trap: unreachable\n"); }
    else if kind == 6 { show(2, "Trap: table out of bounds\n"); }
    else if kind == 8 { show(2, "Host: host failure\n"); }
    else if kind == 7 { show(2, "Trap: indirect call type mismatch\n"); }
    else if signal == 5 { show(2, "Trap: invalid integer conversion\n"); }
    else if signal == 8 { show(2, if overflows(at, registers) { "Trap: integer overflow\n" } else { "Trap: integer divide by zero\n" }); }
    else if address < stack_low && address > stack_low - 65536 { show(2, "Trap: call stack exhausted\n"); }
    else { show(2, "Trap: out of bounds\n"); }
    quit(1);
}

export fn goose_write(ptr: i64, n: i64) { let _ = write_all(1, part(ptr, n), n); }
export fn goose_exit(code: i64) { quit(code & 255); }
export fn goose_abort(ptr: i64, n: i64, line: i64) {
    show(2, "goose runtime error: ");
    let _ = write_all(2, part(ptr, n), n);
    var s: u8[>..] = [];
    format(s, " (line ", line, ")\n");
    show(2, s);
    quit(1);
}
// Of the runtime itself, whose memory is not at BASE.
export fn own_abort(ptr: i64, n: i64, line: i64) {
    show(2, "runtime fault: ");
    let _ = write_all(2, own_base() + ptr, n);
    show(2, "\n");
    quit(1);
}
// WASI, for programs with a memory of 32 bits. The results are its error numbers.
fn u32_at(ptr: i64) -> i64 { return (get(part(ptr, 4) - 4) >> 32) & 0xffffffff; }
fn vectors(fd: i64, list: i64, n: i64, done: i64, write: bool) -> i64 {
    var total: i64 = 0;
    for i in n {
        let to = u32_at(list + i * 8); let k = u32_at(list + i * 8 + 4);
        var pos: i64 = 0;
        while pos < k {
            let r = sys(if write { 1 } else { 0 }, fd, part(to, k) + pos, k - pos);
            if r == -4 { continue; }
            if r == -14 { return 21; }
            if r > 0 { pos += r; total += r; }
            if r <= 0 || !write { put32(done, total); return 0; }
        }
    }
    put32(done, total);
    return 0;
}
export fn wasi_snapshot_preview1_fd_write(fd: i64, list: i64, n: i64, done: i64) -> i64 { return if fd != 1 && fd != 2 { 8 } else { vectors(fd, list, n, done, true) }; }
export fn wasi_snapshot_preview1_fd_read(fd: i64, list: i64, n: i64, done: i64) -> i64 { return if fd != 0 { 8 } else { vectors(fd, list, n, done, false) }; }
export fn wasi_snapshot_preview1_proc_exit(code: i64) { quit(code & 255); }
export fn wasi_snapshot_preview1_clock_time_get(id: i64, precision: i64, to: i64) -> i64 {
    if clock_step < 0 { return 2; }
    if id != 0 && id != 1 { return 28; }
    put(part(to, 8), told(id));
    return 0;
}
export fn wasi_snapshot_preview1_args_sizes_get(count: i64, size: i64) -> i64 {
    var n: i64 = 0;
    for i in env_gs_os_arg_count() { n += text_len(arg_at(i)) + 1; }
    put32(count, env_gs_os_arg_count()); put32(size, n);
    return 0;
}
export fn wasi_snapshot_preview1_args_get(list: i64, texts: i64) -> i64 {
    var to = texts;
    for i in env_gs_os_arg_count() {
        let n = text_len(arg_at(i)) + 1;
        put32(list + i * 4, to);
        move(part(to, n), arg_at(i), n);
        to += n;
    }
    return 0;
}
export fn goose_newline() { show(1, "\n"); }
export fn goose_print_i64(v: i64) { var s: u8[>..] = []; format(s, v); show(1, s); }
export fn goose_print_u64(v: u64) { var s: u8[>..] = []; format(s, v); show(1, s); }
export fn goose_print_bool(v: i64) { show(1, if v != 0 { "true" } else { "false" }); }
fn render(v: u64, mode: i64, to: u8[32]&) -> i64 {
    return decimal::render(v, mode) { i, c => to[i] = c as! u8; };
}
extern fn f32_bits(v: f32) -> u32 = "gs_f32_to_bits";
export fn goose_print_f64(v: f64) { var s: u8[32] = [0; 32]; let n = render(bits_of(v), 1, s); show(1, s[..n]); }
export fn goose_print_f32(v: f32) { var s: u8[32] = [0; 32]; let n = render(f32_bits(v) as u64, 0, s); show(1, s[..n]); }
export fn goose_format_f64(ptr: i64, v: f64) -> i64 {
    var s: u8[32] = [0; 32];
    let n = render(bits_of(v), 1, s);
    move(part(ptr, n), here(s), n);
    return n;
}
export fn goose_format_f32(ptr: i64, v: f32) -> i64 {
    var s: u8[32] = [0; 32];
    let n = render(f32_bits(v) as u64, 0, s);
    move(part(ptr, n), here(s), n);
    return n;
}

// The digits of a number without a point, and where the point goes.
export fn env_gs_f64_digits(v: f64, ptr: i64, n: i64, point: i64) -> i64 {
    var s: u8[32] = [0; 32];
    let r = render(bits_of(v), 2, s);
    let k = min(r & 255, n);
    if r != 0 { move(part(ptr, n), here(s), k); put(part(point, 8), r >> 8); }
    return k;
}

export fn env_frexp(v: f64, ptr: i64) -> f64 {
    var bits = bits_of(v);
    var e = (bits >> 52) & 2047;
    var shift: i64 = 0;
    if e == 2047 || (bits << 1) == 0 { put32(ptr, 0); return v; }
    if e == 0 { bits = bits_of(v * 18014398509481984.0); e = (bits >> 52) & 2047; shift = -54; }
    put32(ptr, (e as i64) - 1022 + shift);
    return f64_of((bits & 0x800fffffffffffff) | 0x3fe0000000000000);
}
fn put32(ptr: i64, v: i64) { var q: i32[1] = [v as i32]; move(part(ptr, 4), here(bytes_of(q)), 4); }
export fn env_ldexp(v: f64, power: i32) -> f64 {
    let e = (bits_of(v) >> 52) & 2047;
    if e == 2047 || v == 0.0 { return v; }
    var n: i32 = max(min(power, 4096), -4096);
    var x = v;
    while n > 1023 { x *= f64_of(0x7fe0000000000000); n -= 1023; }
    // 53 bits of room, so that a small number is rounded once.
    while n < -1022 { x *= f64_of(0x0360000000000000); n += 969; }
    return x * f64_of(((n + 1023) as u64) << 52);
}

// Makes room for n more items at the end of an array and returns its address.
fn reserve(array: i64, n: i64) -> i64 { if reserve_fn == 0 { fault(); } return part(call_guest(reserve_fn, array, n), n); }
fn append(array: i64, from: i64, n: i64) { if n > 0 { move(reserve(array, n), from, n); } }

export fn env_gs_os_write_stdout(ptr: i64, n: i64) -> i64 { return if write_all(1, part(ptr, n), n) { 0 } else { 1 }; }
export fn env_gs_os_write_stderr(ptr: i64, n: i64) -> i64 { return if write_all(2, part(ptr, n), n) { 0 } else { 1 }; }
export fn env_gs_os_flush_stdout() {}
export fn env_gs_trim_memory() -> i64 { return 0; }
export fn env_gs_os_is_terminal(fd: i64) -> i64 {
    var t: i64[8] = [0; 8];
    return if fd >= 0 && fd <= 2 && sys(16, fd, 0x5401, here(bytes_of(t))) == 0 { 1 } else { 0 };
}
fn read_some(fd: i64, array: i64, most: i64) -> i64 {
    var total: i64 = 0;
    while total < most {
        let n = sys(0, fd, here(chunk), min(most - total, chunk.len));
        if n == -4 { continue; }
        if n <= 0 { break; }
        total += n;
        if total > limit { fault(); }
        append(array, here(chunk), n);
    }
    return total;
}
export fn env_gs_os_read_stdin_max(array: i64, most: i64) -> i64 { return if read_some(0, array, most) > 0 { 1 } else { 0 }; }
export fn env_gs_os_read_stdin(array: i64) { let _ = read_some(0, array, 0x7fffffffffffffff); }
// One byte of the input, or -1 at its end.
fn read_byte() -> i64 {
    while true {
        let n = sys(0, 0, here(chunk), 1);
        if n == -4 { continue; }
        return if n <= 0 { -1 } else { chunk[0] };
    }
}
export fn env_gs_os_read_line(array: i64) -> i64 {
    var line: u8[>..] = [];
    var c = read_byte();
    if c < 0 { return 0; }
    while c >= 0 && c != 10 {
        if line.len == limit { fault(); }
        line.push(c as! u8);
        c = read_byte();
    }
    if line.len > 0 && line[line.len - 1] == 13 { line.pop_n(1); }
    append(array, here(line), line.len);
    return 1;
}

// What benchmarks of Goose use.
fn first_byte() -> i64 {
    var c = read_byte();
    while c == 32 || (c >= 9 && c <= 13) { c = read_byte(); }
    return c;
}
export fn env_bench_input() -> i64 {
    var c = first_byte();
    let negative = c == '-';
    if negative || c == '+' { c = read_byte(); }
    if c < '0' || c > '9' { refuse(); }
    var v: u64 = 0;
    while c >= '0' && c <= '9' { v = v * 10 + ((c - 48) as u64); c = read_byte(); }
    return (if negative { 0 - v } else { v }) as! i64;
}
// Keeps the first 18 digits.
export fn env_bench_input_f64() -> f64 {
    var c = first_byte();
    let negative = c == '-';
    if negative || c == '+' { c = read_byte(); }
    if (c | 32) == 'n' || (c | 32) == 'i' {
        let word = if (c | 32) == 'n' { "nan" } else { "infinity" };
        var k: i64 = 0;
        while k < word.len && (c | 32) == word[k] { k += 1; c = read_byte(); }
        if (k != 3 && k != word.len) || (c >= 0 && c != 32 && (c < 9 || c > 13)) { refuse(); }
        let x: u64 = if word.len == 3 { 0x7ff8000000000000 } else { 0x7ff0000000000000 };
        return f64_of(if negative { x + 0x8000000000000000 } else { x });
    }
    var n: i64 = 0; var count: i64 = 0; var power: i64 = 0; var dot = false;
    while true {
        if c == '.' && !dot { dot = true; }
        else if c < '0' || c > '9' { break; }
        else if count < 18 { n = n * 10 + c - 48; count += 1; if dot { power -= 1; } }
        else if !dot { power += 1; }
        c = read_byte();
    }
    if count == 0 { refuse(); }
    if c == 'e' || c == 'E' {
        c = read_byte();
        let minus = c == '-';
        if minus || c == '+' { c = read_byte(); }
        var e: i64 = 0;
        while c >= '0' && c <= '9' { e = e * 10 + c - 48; c = read_byte(); }
        power += if minus { 0 - e } else { e };
    }
    var x = n as f64;
    while power > 0 { let y = x * 10.0; if y == x { break; } x = y; power -= 1; }
    while power < 0 && x != 0.0 { x /= 10.0; power += 1; }
    return if negative { 0.0 - x } else { x };
}
export fn env_bench_barrier(v: i64) -> i64 { return v; }
export fn env_bench_sink(v: i64) {}

fn text_len(at: i64) -> i64 { var n: i64 = 0; while get8(at + n) != 0 { n += 1; } return n; }
export fn env_gs_os_arg_count() -> i64 { return get(args_at) - first_arg + 1; }
fn arg_at(i: i64) -> i64 { return get(args_at + 8 + (if i == 0 { 0 } else { first_arg + i - 1 }) * 8); }
export fn env_gs_os_arg(i: i64, array: i64) {
    if i < 0 || i >= env_gs_os_arg_count() { return; }
    let at = arg_at(i);
    append(array, at, text_len(at));
}
// Whether the text at an address starts with the program's text, and then ends in c.
fn matches(at: i64, name: i64, n: i64, c: i64) -> bool {
    for i in n { if get8(at + i) != get8(name + i) || get8(at + i) == 0 || get8(at + i) == '=' { return false; } }
    return get8(at + n) == c;
}
export fn env_gs_os_getenv(ptr: i64, n: i64, array: i64) -> i64 {
    let name = part(ptr, n);
    var allowed = false;
    for k in keys[..nkeys] { if text_is(k, "*") || matches(k, name, n, 0) { allowed = true; } }
    if !allowed || n == 0 { return 0; }
    var slot = args_at + 16 + get(args_at) * 8;
    while get(slot) != 0 {
        let at = get(slot);
        if matches(at, name, n, '=') { append(array, at + n + 1, text_len(at + n + 1)); return 1; }
        slot += 8;
    }
    return 0;
}
export fn env_gs_os_resource_dir(array: i64) -> i64 { return 0; }
export fn env_system(ptr: i64) -> i64 { return 127; }

fn clock(id: i64) -> i64 {
    var t: i64[2] = [0; 2];
    let _ = sys(228, id, here(bytes_of(t)));
    return t[0] * 1000000000 + t[1];
}
var clock_start: i64 = 0;
fn told(id: i64) -> i64 {
    if clock_step < 0 { return 0; }
    let t = clock(id) - (if id == 1 { clock_start } else { 0 });
    return if clock_step > 1 { t - t % clock_step } else { t };
}
export fn env_gs_os_clock_ns() -> i64 { return told(1); }
export fn env_gs_os_time_ns() -> i64 { return told(0); }
export fn env_bench_clock() -> i64 { return told(1); }
export fn env_gs_os_sleep_ms(ms: i64) {
    var t: i64[2] = [ms / 1000, ms % 1000 * 1000000];
    while ms > 0 && sys(35, here(bytes_of(t)), here(bytes_of(t))) == -4 {}
}
export fn env_gs_os_random_bytes(ptr: i64, n: i64) -> i64 {
    let to = part(ptr, n);
    var pos: i64 = 0;
    while pos < n { let k = sys(318, to + pos, n - pos); if k == -14 { fault(); } if k > 0 { pos += k; } }
    return 1;
}
export fn env_gs_os_random_u64() -> i64 { var q: i64[1] = [0]; let _ = sys(318, here(bytes_of(q)), 8); return q[0]; }

// A file is found below an allowed directory. The kernel keeps links from
// leading out of it. The root directory allows everything.
var full: u8[4096] = [0; 4096];  // the whole path
var below: u8[4096] = [0; 4096]; // the part in the directory
var last: u8[256] = [0; 256];    // the last name
var other: u8[256] = [0; 256];
var place: u8[4096] = [0; 4096]; // of the directory
var stat: i64[18] = [0; 18];

fn whole_path(ptr: i64, n: i64, directory: bool) -> i64 {
    let from = part(ptr, n);
    if n <= 0 || n >= 4096 || (!directory && get8(from + n - 1) == '/') { return -1; }
    var len: i64 = 1;
    full[0] = '/';
    if get8(from) != '/' {
        len = sys(79, here(full), 4096) - 1;
        if len <= 0 || full[0] != '/' { return -1; }
    }
    var i: i64 = 0;
    while i < n {
        if get8(from + i) == '/' { i += 1; continue; }
        let start = i;
        while i < n && get8(from + i) != '/' { if get8(from + i) == 0 { refuse(); } i += 1; }
        let size = i - start;
        if get8(from + start) == '.' && size == 1 { continue; }
        if get8(from + start) == '.' && size == 2 && get8(from + start + 1) == '.' { return -1; }
        if size > 255 || len + size + 1 >= 4096 { return -1; }
        if len > 1 { full[len] = '/'; len += 1; }
        move(here(full) + len, from + start, size);
        len += size;
    }
    return len;
}
fn place_of(fd: i64) -> i64 {
    var link: u8[>..] = [];
    format(link, "/proc/self/fd/", fd, "\0");
    let k = sys(89, here(link), here(place), 4096);
    return if k >= 4096 { -1 } else { k };
}
fn open_full(len: i64, flags: i64, mode: i64) -> i64 {
    for fd in grants[..ngrants] {
        let k = place_of(fd);
        if k <= 0 || len < k || full[..k] != place[..k] || (k > 1 && len > k && full[k] != '/') { continue; }
        let from = if len > k && full[k] == '/' { k + 1 } else { k };
        copy_from(below[..len - from], full[from..len]);
        below[len - from] = 0;
        if len == from { below[0] = '.'; below[1] = 0; }
        // Links stay below the directory, or start again from it if that is the root.
        var how: i64[3] = [flags | 0x80000, mode, if k == 1 { 16 } else { 8 }];
        var got: i64 = -11;
        for _ in 8 { got = sys(437, fd, here(below), here(bytes_of(how)), 24); if got != -11 { break; } }
        if got >= 0 { return got; }
    }
    return -1;
}
fn open(ptr: i64, n: i64, directory: bool, flags: i64, mode: i64 = 0) -> i64 {
    let len = whole_path(ptr, n, directory);
    return if len < 0 { -1 } else { open_full(len, flags, mode) };
}
// Opens the directory that a path is in, and puts the path's last name in name.
fn open_parent(ptr: i64, n: i64, directory: bool, name: u8[256]&) -> i64 {
    let len = whole_path(ptr, n, directory);
    if len <= 1 { return -1; }
    var from = len;
    while full[from - 1] != '/' { from -= 1; }
    copy_from(name[..len - from], full[from..len]);
    name[len - from] = 0;
    return open_full(max(from - 1, 1), 0x210000, 0);
}
// The mode of a file, or 0. Fills in stat.
fn look(ptr: i64, n: i64, directory: bool) -> i64 {
    let fd = open(ptr, n, directory, 0x200000);
    if fd < 0 { return 0; }
    let ok = sys(5, fd, here(bytes_of(stat))) == 0;
    close(fd);
    return if ok { stat[3] & 0xffffffff } else { 0 };
}
fn yes(x: bool) -> i64 { return if x { 1 } else { 0 }; }
export fn env_gs_os_file_exists(ptr: i64, n: i64) -> i64 { return yes((look(ptr, n, false) >> 12) == 8); }
export fn env_gs_os_is_dir(ptr: i64, n: i64) -> i64 { return yes((look(ptr, n, true) >> 12) == 4); }
export fn env_wt_path_kind(ptr: i64, n: i64) -> i64 {
    let k = look(ptr, n, true) >> 12;
    return if k == 8 { 'f' } else if k == 4 { 'd' } else { 0 };
}
export fn env_wt_stat(ptr: i64, n: i64, out: i64) -> i64 {
    let to = part(out, 48);
    let mode = look(ptr, n, true);
    if mode == 0 { return 0; }
    for v, i in [mode, stat[6], stat[11] * 1000000000 + stat[12], stat[13] * 1000000000 + stat[14], stat[1], stat[0]] { put(to + i * 8, v); }
    return 1;
}
export fn env_gs_os_make_dir(ptr: i64, n: i64) -> i64 {
    let dir = open_parent(ptr, n, true, last);
    if dir >= 0 { let _ = sys(258, dir, here(last), 511); close(dir); }
    return env_gs_os_is_dir(ptr, n);
}
fn remove(ptr: i64, n: i64, directory: bool) -> i64 {
    let dir = open_parent(ptr, n, directory, last);
    if dir < 0 { return 0; }
    let r = sys(263, dir, here(last), if directory { 512 } else { 0 });
    close(dir);
    return yes(r == 0);
}
export fn env_gs_os_remove_file(ptr: i64, n: i64) -> i64 { return remove(ptr, n, false); }
export fn env_gs_os_remove_dir(ptr: i64, n: i64) -> i64 { return remove(ptr, n, true); }
export fn env_gs_os_rename_file(a: i64, an: i64, b: i64, bn: i64) -> i64 {
    let from = open_parent(a, an, false, last);
    if from < 0 { return 0; }
    let to = open_parent(b, bn, false, other);
    let r = if to < 0 { -1 } else { sys(264, from, here(last), to, here(other)) };
    close(from);
    if to >= 0 { close(to); }
    return yes(r == 0);
}
export fn env_getcwd(ptr: i64, n: i64) -> i64 {
    let len = sys(79, here(full), 4096);
    if ptr == 0 || len <= 1 || len > n || full[0] != '/' { return 0; }
    let fd = open_full(len - 1, 0x210000, 0);
    if fd < 0 { return 0; }
    close(fd);
    move(part(ptr, len), here(full), len);
    return ptr;
}
export fn env_gs_os_realpath(ptr: i64, n: i64, out: i64, size: i64) -> i64 {
    let fd = open(ptr, n, true, 0x200000);
    if fd < 0 { return -1; }
    let k = place_of(fd);
    close(fd);
    if k <= 0 || k > size { return -1; }
    move(part(out, k), here(place), k);
    return k;
}
export fn env_gs_os_read_file(ptr: i64, n: i64, array: i64) -> i64 {
    let fd = open(ptr, n, false, 0);
    if fd < 0 { return 0; }
    let ok = sys(5, fd, here(bytes_of(stat))) == 0 && ((stat[3] >> 12) & 15) != 4 && stat[6] <= limit;
    let size = if ok { stat[6] } else { 0 };
    let to = if size > 0 { reserve(array, size) } else { 0 };
    var pos: i64 = 0;
    while pos < size {
        let k = sys(0, fd, to + pos, size - pos);
        if k == -4 { continue; }
        if k == -14 { fault(); }
        if k <= 0 { break; }
        pos += k;
    }
    close(fd);
    return yes(ok && pos == size);
}
// Names of a directory's entries. Those with a newline are left out.
fn list(fd: i64, lines: u8[>..]&, starts: i64[>..]&, kinds: bool) -> bool {
    while true {
        let n = sys(217, fd, here(chunk), chunk.len);
        if n == -4 { continue; }
        if n < 0 { return false; }
        if n == 0 { return true; }
        var pos: i64 = 0;
        while pos < n {
            let from = pos + 19;
            var end = from;
            while chunk[end] != 0 && chunk[end] != 10 { end += 1; }
            let size = end - from;
            let dots = (size == 1 || (size == 2 && chunk[from + 1] == '.')) && chunk[from] == '.';
            if chunk[end] == 0 && !dots {
                starts.push(lines.len);
                if kinds { let t = chunk[pos + 18]; lines.push(if t == 8 { 'f' } else if t == 4 { 'd' } else { '?' }); }
                lines.append(chunk[from..end]);
                lines.push(10);
            }
            pos += chunk[pos + 16] + (chunk[pos + 17] as i64) * 256;
        }
    }
}
export fn env_gs_os_list_dir(ptr: i64, n: i64, array: i64) -> i64 {
    let fd = open(ptr, n, true, 0x10000);
    if fd < 0 { return 0; }
    var lines: u8[>..] = [];
    var starts: i64[>..] = [];
    let ok = list(fd, lines, starts, false);
    close(fd);
    if !ok || lines.len > limit { return 0; }
    sort(starts) { a, b =>
        var i: i64 = 0;
        while lines[a + i] == lines[b + i] && lines[a + i] != 10 { i += 1; }
        lines[b + i] != 10 && (lines[a + i] == 10 || lines[a + i] < lines[b + i])
    };
    var to = if lines.len > 0 { reserve(array, lines.len) } else { 0 };
    for at in starts {
        var end = at;
        while lines[end] != 10 { end += 1; }
        move(to, here(lines) + at, end + 1 - at);
        to += end + 1 - at;
    }
    return 1;
}
export fn env_wt_list_kinds(ptr: i64, n: i64, out: i64, size: i64) -> i64 {
    let to = part(out, size);
    let fd = open(ptr, n, true, 0x10000);
    if fd < 0 { return -1; }
    var lines: u8[>..] = [];
    var starts: i64[>..] = [];
    let ok = list(fd, lines, starts, true);
    close(fd);
    if !ok || lines.len > size { return -1; }
    move(to, here(lines), lines.len);
    return lines.len;
}
fn write_to(fd: i64, from: i64, size: i64) -> i64 {
    if fd < 0 { return 0; }
    let ok = write_all(fd, from, size);
    return yes(sys(3, fd) == 0 && ok);
}
fn charge(ptr: i64, n: i64) -> i64 {
    let from = part(ptr, n);
    written += n;
    if written > limit { fault(); }
    return from;
}
export fn env_gs_os_write_file(ptr: i64, n: i64, from: i64, size: i64) -> i64 {
    let data = charge(from, size);
    // What a compiler writes may be run.
    let run = trusted && size > 4 && (get(data) & 0xffffffff) == 0x464c457f;
    return write_to(open(ptr, n, false, 0x20241, if run { 493 } else { 420 }), data, size);
}
export fn env_gs_os_append_file(ptr: i64, n: i64, from: i64, size: i64) -> i64 {
    let data = charge(from, size);
    return write_to(open(ptr, n, false, 0x20441, 420), data, size);
}
// Writes a new file beside the old one, which then takes its name.
export fn env_gs_os_write_file_atomic(ptr: i64, n: i64, from: i64, size: i64) -> i64 {
    let data = charge(from, size);
    let dir = open_parent(ptr, n, false, last);
    if dir < 0 { return 0; }
    var name: u8[>..] = [];
    format(name, ".goose-tmp-", env_gs_os_random_u64() & 0x7fffffffffffffff, "\0");
    let fd = sys(257, dir, here(name), 0xa00c1, 384);
    var ok = fd >= 0 && write_all(fd, data, size) && sys(74, fd) == 0;
    if fd >= 0 { close(fd); }
    ok = ok && sys(264, dir, here(name), dir, here(last)) == 0;
    if fd >= 0 && !ok { let _ = sys(263, dir, here(name), 0); }
    close(dir);
    return yes(ok);
}

// The first byte that is in a set and, for a pair, followed by one in another.
fn find(ptr: i64, n: i64, first: i64, distance: i64, second: i64) -> i64 {
    let a = part(first, 256); let b = part(second, 256); let from = part(ptr, n);
    if distance < 0 { fault(); }
    for i in max(n - distance, 0) { if get8(a + get8(from + i)) != 0 && get8(b + get8(from + i + distance)) != 0 { return i; } }
    return -1;
}
export fn env_gs_find_pair(ptr: i64, n: i64, first: i64, distance: i64, second: i64) -> i64 { return find(ptr, n, first, distance, second); }
export fn env_gs_find_any(ptr: i64, n: i64, set: i64) -> i64 { return find(ptr, n, set, 0, set); }

// Processes that share chosen arrays, for programs that compile in parallel.
var children: i64[256] = [0; 256];
export fn env_wt_fork() -> i64 {
    if !may_fork { return -1; }
    var h: i64 = 1;
    while h < children.len && children[h] != 0 { h += 1; }
    if h == children.len { return -1; }
    let pid = sys(57, 0);
    if pid == 0 { let _ = sys(157, 1, 9); return 0; }
    if pid < 0 { return -1; }
    children[h] = pid;
    return h;
}
export fn env_wt_fork_wait(h: i64) -> i64 {
    if h <= 0 || h >= children.len || children[h] == 0 { return -1; }
    var status: i64[1] = [0];
    while sys(61, children[h], here(bytes_of(status))) == -4 {}
    children[h] = 0;
    let s = status[0] & 0xffff;
    return if (s & 127) != 0 { 256 + (s & 127) } else { s >> 8 };
}
export fn env_wt_memory_share(ptr: i64, count: i64, size: i64) -> i64 {
    if size < 0 || size > 4096 || count < 0 || count > MOST { fault(); }
    let at = part(ptr, count * size);
    let from = (at + 4095) & -4096;
    let to = (at + count * size) & -4096;
    put(BASE - 16, 1);
    return if to > from && sys(9, from, to - from, 3, 0x4031, -1) == from { 1 } else { 0 };
}
export fn env_wt_processors() -> i64 {
    var mask: i64[128] = [0; 128];
    let _ = sys(204, 0, 1024, here(bytes_of(mask)));
    var n: i64 = 0;
    for m in mask { n += popcount(m as! u64) as i64; }
    return max(n, 1);
}
export fn env_wt_word_cas(ptr: i64, count: i64, old: i64, new: i64) -> i64 { if count < 1 { fault(); } return cas(part(ptr, 4), old, new); }
