// The runtime of a compiled program: what goosew's programs import, on raw
// Linux system calls. It is compiled by this compiler too and has a memory of
// its own. Addresses of the program are offsets in its memory, at BASE.
import std;
import decimal;

const BASE: i64 = 1 << 40;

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

fn show(fd: i64, s: const u8[:]) { write_all(fd, here(s), s.len); }
fn write_all(fd: i64, from: i64, n: i64) -> bool {
    var pos: i64 = 0;
    while pos < n {
        let k = sys(1, fd, from + pos, n - pos);
        if k == -4 { continue; }
        if k <= 0 { return false; }
        pos += k;
    }
    return true;
}
fn quit(code: i64) { let _ = sys(231, code); }

// Called first, with the stack Linux gave us and the addresses of the signal
// handler, its return and the program's goose.reserve.
export fn begin(stack: i64, handler: i64, back: i64, reserve: i64, low: i64) {
    args_at = stack; reserve_fn = reserve; stack_low = low;
    // The handler needs a stack of its own, for stack overflows.
    var alt: i64[3] = [low - 81920, 0, 65536];
    let _ = sys(131, here(bytes_of(alt)), 0);
    // SIGINFO, ONSTACK, RESTORER, NODEFER
    var act: i64[4] = [handler, 0x4c000004, back, 0];
    for s in [4, 5, 7, 8, 11] { let _ = sys(13, s, here(bytes_of(act)), 0, 8); }
}
export fn trap(signal: i64, address: i64) {
    if signal == 4 { show(2, "Trap: unreachable\n"); }
    else if signal == 5 { show(2, "Trap: invalid conversion or indirect call\n"); }
    else if signal == 8 { show(2, "Trap: integer divide by zero\n"); }
    else if address < stack_low && address > stack_low - 65536 { show(2, "Trap: call stack exhausted\n"); }
    else { show(2, "Trap: out of bounds\n"); }
    quit(1);
}

export fn goose_write(ptr: i64, n: i64) { let _ = write_all(1, BASE + ptr, n); }
export fn goose_exit(code: i64) { quit(code & 255); }
export fn goose_abort(ptr: i64, n: i64, line: i64) {
    show(2, "goose runtime error: ");
    let _ = write_all(2, BASE + ptr, n);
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
    move(BASE + ptr, here(s), n);
    return n;
}
export fn goose_format_f32(ptr: i64, v: f32) -> i64 {
    var s: u8[32] = [0; 32];
    let n = render(f32_bits(v) as u64, 0, s);
    move(BASE + ptr, here(s), n);
    return n;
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
fn put32(ptr: i64, v: i64) { var q: i32[1] = [v as i32]; move(BASE + ptr, here(bytes_of(q)), 4); }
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
fn reserve(array: i64, n: i64) -> i64 { return BASE + call_guest(reserve_fn, array, n); }
fn append(array: i64, from: i64, n: i64) { if n > 0 { move(reserve(array, n), from, n); } }

export fn env_gs_os_write_stdout(ptr: i64, n: i64) { let _ = write_all(1, BASE + ptr, n); }
export fn env_gs_os_write_stderr(ptr: i64, n: i64) { let _ = write_all(2, BASE + ptr, n); }
export fn env_gs_os_flush_stdout() {}
fn read_some(fd: i64, array: i64, most: i64) -> i64 {
    var total: i64 = 0;
    while total < most {
        let n = sys(0, fd, here(chunk), min(most - total, chunk.len));
        if n == -4 { continue; }
        if n <= 0 { break; }
        append(array, here(chunk), n);
        total += n;
    }
    return total;
}
export fn env_gs_os_read_stdin_max(array: i64, most: i64) -> i64 { return if read_some(0, array, most) > 0 { 1 } else { 0 }; }
export fn env_gs_os_read_stdin(array: i64) { let _ = read_some(0, array, 0x7fffffffffffffff); }
export fn env_gs_os_read_line(array: i64) -> i64 {
    var line: u8[>..] = [];
    var any = false;
    while true {
        let n = sys(0, 0, here(chunk), 1);
        if n == -4 { continue; }
        if n <= 0 { break; }
        any = true;
        if chunk[0] == 10 { break; }
        line.push(chunk[0]);
    }
    if line.len > 0 && line[line.len - 1] == 13 { line.pop_n(1); }
    append(array, here(line), line.len);
    return if any { 1 } else { 0 };
}

fn text_len(at: i64) -> i64 { var n: i64 = 0; while get8(at + n) != 0 { n += 1; } return n; }
export fn env_gs_os_arg_count() -> i64 { return get(args_at); }
export fn env_gs_os_arg(i: i64, array: i64) {
    if i < 0 || i >= get(args_at) { return; }
    let at = get(args_at + 8 + i * 8);
    append(array, at, text_len(at));
}
export fn env_gs_os_getenv(ptr: i64, n: i64, array: i64) -> i64 {
    var slot = args_at + 16 + get(args_at) * 8;
    while get(slot) != 0 {
        let at = get(slot);
        var i: i64 = 0;
        while i < n && get8(at + i) == get8(BASE + ptr + i) { i += 1; }
        if i == n && get8(at + n) == '=' { append(array, at + n + 1, text_len(at + n + 1)); return 1; }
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
export fn env_gs_os_clock_ns() -> i64 { return clock(1); }
export fn env_gs_os_time_ns() -> i64 { return clock(0); }
export fn env_bench_clock() -> i64 { return clock(1); }
export fn env_gs_os_sleep_ms(ms: i64) {
    var t: i64[2] = [ms / 1000, ms % 1000 * 1000000];
    while ms > 0 && sys(35, here(bytes_of(t)), here(bytes_of(t))) == -4 {}
}
export fn env_gs_os_random_bytes(ptr: i64, n: i64) -> i64 {
    var pos: i64 = 0;
    while pos < n { let k = sys(318, BASE + ptr + pos, n - pos); if k > 0 { pos += k; } }
    return 1;
}
export fn env_gs_os_random_u64() -> i64 { var q: i64[1] = [0]; let _ = sys(318, here(bytes_of(q)), 8); return q[0]; }

var paths: u8[8192] = [0; 8192];
fn path(ptr: i64, n: i64, which: i64 = 0) -> i64 {
    if n >= 4096 { return 0; }
    let at = here(paths) + which * 4096;
    move(at, BASE + ptr, n);
    paths[which * 4096 + n] = 0;
    return at;
}
fn open(ptr: i64, n: i64, flags: i64, mode: i64 = 0) -> i64 { return sys(2, path(ptr, n), flags | 0x80000, mode); }
fn kind(ptr: i64, n: i64) -> i64 {
    var st: i64[18] = [0; 18];
    if sys(4, path(ptr, n), here(bytes_of(st))) != 0 { return 0; }
    return (st[3] >> 12) & 15;
}
export fn env_gs_os_file_exists(ptr: i64, n: i64) -> i64 { let k = kind(ptr, n); return if k != 0 && k != 4 { 1 } else { 0 }; }
export fn env_gs_os_is_dir(ptr: i64, n: i64) -> i64 { return if kind(ptr, n) == 4 { 1 } else { 0 }; }
export fn env_gs_os_make_dir(ptr: i64, n: i64) -> i64 {
    let _ = sys(83, path(ptr, n), 511);
    return env_gs_os_is_dir(ptr, n);
}
export fn env_gs_os_remove_file(ptr: i64, n: i64) -> i64 { return if sys(87, path(ptr, n)) == 0 { 1 } else { 0 }; }
export fn env_gs_os_remove_dir(ptr: i64, n: i64) -> i64 { return if sys(84, path(ptr, n)) == 0 { 1 } else { 0 }; }
export fn env_gs_os_rename_file(a: i64, an: i64, b: i64, bn: i64) -> i64 {
    return if sys(82, path(a, an), path(b, bn, 1)) == 0 { 1 } else { 0 };
}
export fn env_gs_os_read_file(ptr: i64, n: i64, array: i64) -> i64 {
    let fd = open(ptr, n, 0);
    if fd < 0 { return 0; }
    var st: i64[18] = [0; 18];
    let _ = sys(5, fd, here(bytes_of(st)));
    let size = st[6];
    if ((st[3] >> 12) & 15) == 4 { let _ = sys(3, fd); return 0; }
    if size > 0 {
        let to = reserve(array, size);
        var pos: i64 = 0;
        while pos < size {
            let k = sys(0, fd, to + pos, size - pos);
            if k == -4 { continue; }
            if k <= 0 { let _ = sys(3, fd); return 0; }
            pos += k;
        }
    } else { let _ = read_some(fd, array, 0x7fffffffffffffff); }
    let _ = sys(3, fd);
    return 1;
}
fn write_to(ptr: i64, n: i64, from: i64, size: i64, flags: i64) -> i64 {
    // Compiled programs may be run.
    let elf = size > 4 && (get(BASE + from) & 0xffffffff) == 0x464c457f;
    let fd = open(ptr, n, flags, if elf { 493 } else { 420 });
    if fd < 0 { return 0; }
    let ok = write_all(fd, BASE + from, size);
    let _ = sys(3, fd);
    return if ok { 1 } else { 0 };
}
export fn env_gs_os_write_file(ptr: i64, n: i64, from: i64, size: i64) -> i64 { return write_to(ptr, n, from, size, 0x241); }
export fn env_gs_os_append_file(ptr: i64, n: i64, from: i64, size: i64) -> i64 { return write_to(ptr, n, from, size, 0x441); }
export fn env_gs_os_write_file_atomic(ptr: i64, n: i64, from: i64, size: i64) -> i64 {
    if n > 4000 { return 0; }
    let to = path(ptr, n, 1);
    let at = path(ptr, n);
    let end = ".new";
    for i in 5 { paths[n + i] = if i < 4 { end[i] } else { 0 }; }
    let fd = sys(2, at, 0x80241, 420);
    if fd < 0 { return 0; }
    let ok = write_all(fd, BASE + from, size);
    let _ = sys(3, fd);
    return if ok && sys(82, at, to) == 0 { 1 } else { 0 };
}

export fn env_gs_find_pair(ptr: i64, n: i64, first: i64, distance: i64, second: i64) -> i64 {
    var a: u8[256] = [0; 256];
    var b: u8[256] = [0; 256];
    move(here(a), BASE + first, 256);
    move(here(b), BASE + second, 256);
    var x: u8[4096] = [0; 4096];
    var y: u8[4096] = [0; 4096];
    var pos: i64 = 0;
    let end = n - distance;
    while pos < end {
        let k = min(end - pos, x.len);
        move(here(x), BASE + ptr + pos, k);
        move(here(y), BASE + ptr + pos + distance, k);
        for i in k { if a[x[i]] != 0 && b[y[i]] != 0 { return pos + i; } }
        pos += k;
    }
    return -1;
}

// Processes that share chosen arrays, for programs that compile in parallel.
var children: i64[256] = [0; 256];
export fn env_wt_fork() -> i64 {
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
    let from = (BASE + ptr + 4095) & -4096;
    let to = (BASE + ptr + count * size) & -4096;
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
export fn env_wt_word_cas(ptr: i64, count: i64, old: i64, new: i64) -> i64 { return cas(BASE + ptr, old, new); }
