// The runtime of a shared library: the functions of wtime's C interface (ABI 8,
// docs/wtime-aot/x64-abi.md), behind small wrappers from shared.goose. It works
// on raw addresses only, because it has no memory of its own: numbers in
// variables, `get` and `put`. Every function gets the address of the
// library's description first.
//
// An instance is one mapping: the stack of the guest, its words and globals,
// its memory, from low to high addresses. A handle is the address of the memory.
import std;

extern fn sys(n: i64, a: i64, b: i64 = 0, c: i64 = 0, d: i64 = 0, e: i64 = 0, f: i64 = 0) -> i64;
extern fn get(address: i64) -> i64;
extern fn get8(address: i64) -> i64;
extern fn put(address: i64, v: i64);
extern fn store8(address: i64, v: i64);
extern fn store32(address: i64, v: i64);
extern fn move(to: i64, from: i64, n: i64);
extern fn cas(address: i64, old: i64, new: i64) -> i64;
extern fn call_code(f: i64, a: i64, b: i64, c: i64) -> i64;

// The words of an instance, below its handle.
const PAGES: i64 = -8;     // of the memory now
const LIMIT: i64 = -16;    // addresses above are never in the memory
const MEMORY: i64 = -24;   // where the memory is. A worker uses that of another instance
const STATE: i64 = -32;    // 0 idle, 1 in the guest, 2 in a function of the host
const HOST_SP: i64 = -40;  // the stack to go back to
const FLOOR: i64 = -48;    // where the stack of the guest ends
const GROWS: i64 = -56;     // pages that the memory can grow to
const USER: i64 = -64;
const CALLBACK: i64 = -72;
const DEPTH: i64 = -80;    // calls from functions of the host
const ARGS: i64 = -112;    // four arguments, and the result in the first or, for floats, the second

// The words of the description. Places are offsets from its start.
const I_FIRST: i64 = 0; const I_END: i64 = 8;   // the code of the guest
const I_ENTER: i64 = 16; const I_LANDING: i64 = 24;
const I_HANDLER: i64 = 32; const I_RESTORER: i64 = 40;
const I_STATE: i64 = 48;     // the actions for signals before ours, then whether ours are set
const I_WORDS: i64 = 56;     // bytes of the words and globals
const I_MIN: i64 = 64; const I_CAP: i64 = 72; const I_USUAL: i64 = 80; const I_SHIFT: i64 = 88; // of the memory
const I_START: i64 = 96;     // the start function
const I_SEEDS: i64 = 104;    // what is in the memory at the start: to, length, from
const I_FUNCS: i64 = 112;    // lists begin with their length
const I_GLOBALS: i64 = 120;
const I_ALLOCATE: i64 = 128; const I_RESET: i64 = 136; const I_FINISH: i64 = 144;
const I_IMPORTS: i64 = 152; const I_TRAPS: i64 = 160;
const I_VIEWS: i64 = 168;    // memory, may be written, most bytes, its words
const I_TABLE: i64 = 176;    // of what workers can call: the function, or 0, and the size of a number

const STACK: i64 = 8388608;
const SPARE: i64 = 65536;    // of the stack, for signals and functions that call none
const ROOM: i64 = (1 << 34) + (1 << 31) + 131072; // no access can reach further
const T_BOUNDS: i64 = 2; const T_TABLE: i64 = 3; const T_TYPE: i64 = 4; const T_DEPTH: i64 = 8;
const T_LARGE: i64 = 9; const T_LIMIT: i64 = 11; const T_MAPPING: i64 = 12; const T_HOST: i64 = 19; const T_CPU: i64 = 22;

fn put_to(at: i64, v: i64) { if at != 0 { put(at, v); } }
fn trapped(at: i64, code: i64) -> i64 {
    if at != 0 { store8(at, code); }
    return if code == T_HOST { 2 } else { 1 };
}
fn list(info: i64, at: i64) -> i64 { return info + get(info + at); }

export fn lib_abi_version(info: i64) -> i64 { return 1; }
export fn lib_import_count(info: i64) -> i64 { return get(list(info, I_IMPORTS)); }
fn text(info: i64, entry: i64, at: i64, n: i64) { put_to(at, info + get(entry)); put_to(n, get(entry + 8)); }
export fn lib_import_name(info: i64, i: i64, module: i64, module_len: i64, name: i64, name_len: i64) -> i64 {
    let all = list(info, I_IMPORTS); let k = i & 0xffffffff;
    if k >= get(all) { return 1; }
    text(info, all + 8 + k * 32, module, module_len);
    text(info, all + 24 + k * 32, name, name_len);
    return 0;
}
export fn lib_trap_message(info: i64, code: i64, at: i64, n: i64) -> i64 {
    let k = (code & 255) - 1; let all = list(info, I_TRAPS);
    if k < 0 || k >= get(all) { return 1; }
    text(info, all + 8 + k * 16, at, n);
    return 0;
}

// Runs a function on the stack below sp. Its arguments are in the instance.
fn enter(info: i64, h: i64, f: i64, sp: i64, to: i64, bytes: i64, float: bool, trap: i64) -> i64 {
    let before = get(h + STATE);
    put(h + STATE, 1);
    let code = call_code(info + get(info + I_ENTER), h, sp & -16, info + f);
    put(h + STATE, before);
    if code != 0 { return trapped(trap, code); }
    if to != 0 {
        let v = get(h + ARGS + (if float { 8 } else { 0 }));
        if bytes == 8 { put(to, v); } else { store32(to, v); }
    }
    return 0;
}
fn top(info: i64, h: i64) -> i64 { return h - get(info + I_WORDS); }
fn stack_room(info: i64) -> i64 { return STACK + get(info + I_WORDS); }
fn map(at: i64, n: i64, how: i64, flags: i64) -> i64 { return sys(9, at, n, how, flags, -1, 0); }

export fn lib_new(info: i64, user: i64, callback: i64, pages: i64, trap: i64) -> i64 {
    if !install(info) { let _ = trapped(trap, T_MAPPING); return 0; }
    let least = get(info + I_MIN); let cap = get(info + I_CAP);
    var most = if pages == 0 { get(info + I_USUAL) } else { pages };
    if most >= 0 && most < least { let _ = trapped(trap, T_LIMIT); return 0; }
    if least > cap { let _ = trapped(trap, T_LARGE); return 0; }
    if most < 0 || most > cap { most = cap; }
    let below = stack_room(info);
    let from = map(0, SPARE + below + ROOM, 0, 0x4022);
    let size = least << get(info + I_SHIFT);
    if from < 0 { let _ = trapped(trap, T_MAPPING); return 0; }
    let h = from + SPARE + below;
    if sys(10, from + SPARE, below + size, 3) != 0 { release(info, h); let _ = trapped(trap, T_MAPPING); return 0; }
    let seeds = list(info, I_SEEDS);
    for i in get(seeds) {
        let s = seeds + 8 + i * 24;
        move(h + get(s), info + get(s + 16), get(s + 8));
    }
    put(h + PAGES, least); put(h + LIMIT, 1 << 33); put(h + MEMORY, h); put(h + GROWS, most);
    put(h + FLOOR, from + SPARE * 2); put(h + USER, user); put(h + CALLBACK, callback);
    let start = get(info + I_START);
    if start != 0 && enter(info, h, start, top(info, h), 0, 0, false, trap) != 0 { release(info, h); return 0; }
    return h;
}
fn release(info: i64, h: i64) { let below = stack_room(info); let _ = sys(11, h - below - SPARE, SPARE + below + ROOM); }
export fn lib_drop(info: i64, h: i64) { if h != 0 && get(h + STATE) == 0 { release(info, h); } }

// Entries are sorted by length, then by bytes: name, its length, and two or
// three words more.
fn find(info: i64, at: i64, name: i64, n: i64) -> i64 {
    let all = list(info, at);
    var lo: i64 = 0; var hi = get(all);
    while lo < hi {
        let m = (lo + hi) / 2; let x = all + 8 + m * 40;
        var c = n - get(x + 8);
        if c == 0 && n > 0 {
            if name == 0 { return 0; }
            let own = info + get(x);
            var i: i64 = 0;
            while i < n - 1 && get8(name + i) == get8(own + i) { i += 1; }
            c = get8(name + i) - get8(own + i);
        }
        if c == 0 { return x; }
        if c < 0 { hi = m; } else { lo = m + 1; }
    }
    return 0;
}
const NARROW: i64 = 0xffffffff;
export fn lib_call_export(info: i64, h: i64, name: i64, n: i64, payload: i64, to: i64, trap: i64) -> i64 {
    if h == 0 { return 3; }
    if get(h + STATE) != 0 { return trapped(trap, T_HOST); }
    let x = find(info, I_FUNCS, name, n);
    if x == 0 { return 3; }
    // Of the types: 1 a narrow parameter, 2 a narrow result, 4 a float, 8 no result.
    let kind = get(x + 24);
    put(h + ARGS, if (kind & 1) != 0 { payload & NARROW } else { payload });
    let code = enter(info, h, get(x + 16), top(info, h), 0, 0, false, trap);
    if code == 0 && to != 0 {
        let v = get(h + ARGS + (if (kind & 4) != 0 { 8 } else { 0 }));
        put(to, if (kind & 8) != 0 { 0 } else if (kind & 2) != 0 { v & NARROW } else { v });
    }
    return code;
}
fn call_fixed(info: i64, h: i64, at: i64, arg: i64, to: i64, trap: i64) -> i64 {
    if get(info + at) == 0 { return 3; }
    if h == 0 || get(h + STATE) != 0 { return trapped(trap, T_HOST); }
    put(h + ARGS, arg & NARROW);
    return enter(info, h, get(info + at), top(info, h), to, 4, false, trap);
}
export fn lib_call_allocate(info: i64, h: i64, arg: i64, to: i64, trap: i64) -> i64 { return call_fixed(info, h, I_ALLOCATE, arg, to, trap); }
export fn lib_call_reset(info: i64, h: i64, arg: i64, to: i64, trap: i64) -> i64 { return call_fixed(info, h, I_RESET, arg, to, trap); }
export fn lib_call_finish_invocation(info: i64, h: i64, to: i64, trap: i64) -> i64 { return call_fixed(info, h, I_FINISH, 0, to, trap); }

// A function of the host gets an active call: the instance, its memory, a result, the guest's stack.
fn active(call: i64) -> i64 {
    if call == 0 { return 0; }
    let h = get(call);
    return if h != 0 && get(h + STATE) == 2 { h } else { 0 };
}
fn active_fixed(info: i64, call: i64, at: i64, arg: i64, to: i64, trap: i64) -> i64 {
    if get(info + at) == 0 { return 3; }
    let h = active(call);
    if h == 0 { return trapped(trap, T_HOST); }
    let depth = get(h + DEPTH);
    if depth >= 16 { return trapped(trap, T_DEPTH); }
    put(h + DEPTH, depth + 1);
    put(h + ARGS, arg & NARROW);
    let code = enter(info, h, get(info + at), get(call + 24) - 128, to, 4, false, trap);
    put(h + DEPTH, depth);
    return code;
}
export fn lib_active_allocate(info: i64, call: i64, arg: i64, to: i64, trap: i64) -> i64 { return active_fixed(info, call, I_ALLOCATE, arg, to, trap); }
export fn lib_active_reset(info: i64, call: i64, arg: i64, to: i64, trap: i64) -> i64 { return active_fixed(info, call, I_RESET, arg, to, trap); }

fn idle(h: i64) -> i64 { return if h != 0 && get(h + STATE) == 0 { h } else { 0 }; }
fn memory_of(info: i64, h: i64, at: i64, n: i64) {
    put_to(at, if h == 0 || get(info + I_CAP) == 0 { 0 } else { get(h + MEMORY) });
    put_to(n, if h == 0 { 0 } else { get(h + PAGES) << get(info + I_SHIFT) });
}
export fn lib_mem_data(info: i64, h: i64, at: i64, n: i64) { memory_of(info, idle(h), at, n); }
export fn lib_active_mem_data(info: i64, call: i64, at: i64, n: i64) { memory_of(info, active(call), at, n); }
export fn lib_mem_grow(info: i64, h: i64, more: i64) -> i64 {
    if idle(h) == 0 { return -1; }
    let have = get(h + PAGES);
    if more < 0 || more > get(h + GROWS) - have { return -1; }
    let shift = get(info + I_SHIFT);
    if more > 0 && sys(10, h + (have << shift), more << shift, 3) != 0 { return -1; }
    put(h + PAGES, have + more);
    return have;
}
fn global(info: i64, h: i64, name: i64, n: i64, to: i64, kind: i64) -> i64 {
    let x = if h == 0 { 0 } else { find(info, I_GLOBALS, name, n) };
    if x == 0 { return 1; }
    let sort = get(x + 24); let v = get(h + get(x + 16));
    put_to(to, if sort == 0 || sort == 2 { v & NARROW } else { v });
    if kind != 0 { store8(kind, sort); }
    return 0;
}
export fn lib_get_global(info: i64, h: i64, name: i64, n: i64, to: i64, kind: i64) -> i64 { return global(info, idle(h), name, n, to, kind); }
export fn lib_active_get_global(info: i64, call: i64, name: i64, n: i64, to: i64, kind: i64) -> i64 { return global(info, active(call), name, n, to, kind); }
export fn lib_set_global(info: i64, h: i64, name: i64, n: i64, v: i64) -> i64 {
    let x = if idle(h) == 0 { 0 } else { find(info, I_GLOBALS, name, n) };
    if x == 0 || get(x + 32) == 0 { return 1; }
    let kind = get(x + 24);
    put(h + get(x + 16), if kind == 0 || kind == 2 { v & NARROW } else { v });
    return 0;
}

// Memory of the host that the guest sees as another memory. Its words are where
// it is, counted from the guest's memory, its length, and whether it is bound.
fn apart(a: i64, n: i64, b: i64, m: i64) -> bool { return m == 0 || a + n <= b || b + m <= a; }
fn bind(info: i64, h: i64, i: i64, at: i64, n: i64, writes: i64, on: i64) -> i64 {
    if idle(h) == 0 { return 1; }
    let all = list(info, I_VIEWS); let count = get(all);
    var mine: i64 = 0;
    for k in count { let x = all + 8 + k * 32; if get(x) == (i & NARROW) && get(x + 8) == writes { mine = x; } }
    if mine == 0 { return 1; }
    if on != 0 && n != 0 {
        if n < 0 || n > get(mine + 16) || at <= 0 || at + n < 0 { return 1; }
        let from = h - stack_room(info) - SPARE;
        if !apart(at, n, from, h + ROOM - from) { return 1; }
        for k in count {
            let x = all + 8 + k * 32; let w = h + get(x + 24);
            if x != mine && writes + get(x + 8) != 0 && !apart(at, n, h + get(w), get(w - 8)) { return 1; }
        }
    }
    let w = h + get(mine + 24);
    put(w, if on != 0 { at - h } else { 0 });
    put(w - 8, if on != 0 { n } else { 0 });
    put(w - 16, on);
    return 0;
}
export fn lib_bind_ro_memory(info: i64, h: i64, i: i64, at: i64, n: i64) -> i64 { return bind(info, h, i, at, n, 0, 1); }
export fn lib_bind_rw_memory(info: i64, h: i64, i: i64, at: i64, n: i64) -> i64 { return bind(info, h, i, at, n, 1, 1); }
export fn lib_unbind_ro_memory(info: i64, h: i64, i: i64) -> i64 { return bind(info, h, i, 0, 0, 0, 0); }
export fn lib_unbind_rw_memory(info: i64, h: i64, i: i64) -> i64 { return bind(info, h, i, 0, 0, 1, 0); }

// Runs a function of the table on another thread, while the guest waits for a
// function of the host. The worker has a stack and globals of its own.
export fn lib_call_pure_worker(info: i64, call: i64, slot: i64, args: i64, to: i64, trap: i64) -> i64 {
    let h = active(call);
    if h == 0 || args == 0 { return trapped(trap, T_HOST); }
    let views = list(info, I_VIEWS);
    for k in get(views) { if get(views + 16 + k * 32) != 0 && get(h + get(views + 32 + k * 32) - 16) != 0 { return trapped(trap, T_HOST); } }
    let all = list(info, I_TABLE); let k = slot & NARROW;
    if k >= get(all) { return trapped(trap, T_TABLE); }
    let f = get(all + 8 + k * 16); let size = get(all + 16 + k * 16);
    if f == 0 { return trapped(trap, T_TYPE); }
    let n = stack_room(info); let words = get(info + I_WORDS);
    let from = map(0, n, 3, 0x4022);
    if from < 0 { return trapped(trap, T_HOST); }
    let w = from + n;
    move(w - words, h - words, words);
    put(w + CALLBACK, 0); put(w + HOST_SP, 0); put(w + DEPTH, 0); put(w + STATE, 0);
    put(w + GROWS, get(h + PAGES)); put(w + FLOOR, from + SPARE);
    for i in 4 { let v = get(args + i * 8); put(w + ARGS + i * 8, if size == 4 { v & NARROW } else { v }); }
    let code = enter(info, w, f, w - words, 0, 0, false, trap);
    if code == 0 { let v = get(w + ARGS); put_to(to, if size == 4 { v & NARROW } else { v }); }
    let _ = sys(11, from, n);
    return code;
}

// Signals. The first instance sets the actions, and what isn't ours goes on to
// the ones before.
fn signal(i: i64) -> i64 { return if i == 0 { 11 } else if i == 1 { 4 } else if i == 2 { 5 } else { 8 }; }
fn install(info: i64) -> bool {
    let old = info + get(info + I_STATE); let lock = old + 128;
    while true {
        let was = cas(lock, 0, 1);
        if was == 0 { break; }
        if was == 2 { return true; }
        let _ = sys(24, 0); // another thread is at it
    }
    // The new action, in what the last signal of all doesn't use yet.
    let new = old + 136;
    put(new, info + get(info + I_HANDLER)); put(new + 8, 0x4c000004); put(new + 16, info + get(info + I_RESTORER)); put(new + 24, 0);
    var good = true;
    for i in 4 { if sys(13, signal(i), 0, old + i * 32, 8) != 0 { good = false; } }
    for i in 4 { if good && sys(13, signal(i), new, 0, 8) != 0 { good = false; } }
    store32(lock, if good { 2 } else { 0 });
    return good;
}
fn code_of(number: i64, at: i64, registers: i64) -> i64 {
    if number == 11 { return T_BOUNDS; }
    if number == 4 { return 1; }
    if number == 8 { return if overflows(at, registers) { 6 } else { 5 }; }
    let kind = get8(at);
    return if kind == 0x06 { T_TABLE } else if kind == 0x07 { T_TYPE } else if kind == 0x08 { T_HOST } else if kind == 0x16 { T_DEPTH } else if kind == 0x0e { 6 } else { 7 };
}
// Whether the division at an address got something else than zero to divide by.
fn overflows(at: i64, registers: i64) -> bool {
    let rex = if get8(at) >> 4 == 4 { get8(at) } else { 0 };
    let r = (get8(at + (if rex != 0 { 2 } else { 1 })) & 7) | ((rex & 1) << 3);
    // Where Linux saves RAX to RDI, four bits each. R8 to R15 are the first.
    let place = if r < 8 { (0x89afbced >> (r * 4)) & 15 } else { r - 8 };
    let v = get(registers + place * 8);
    return (if (rex & 8) != 0 { v } else { v & 0xffffffff }) != 0;
}
// Gives the handler to go on with, or 0.
export fn lib_signal(info: i64, number: i64, about: i64, context: i64) -> i64 {
    let registers = context + 40; let at = get(registers + 128); let sent = (get(about + 8) << 32) >> 32;
    if sent > 0 && at >= info + get(info + I_FIRST) && at <= info + get(info + I_END) {
        put(registers + 64, code_of(number, at, registers));
        put(registers + 128, info + get(info + I_LANDING));
        return 0;
    }
    var i: i64 = 0;
    while signal(i) != number { i += 1; }
    let old = info + get(info + I_STATE) + i * 32; let next = get(old);
    if next != 0 && next != 1 { return next; }
    if next == 1 && sent <= 0 { return 0; }
    // The default: what caused it happens again, or it is sent again.
    put(old, 0);
    let _ = sys(13, number, old, 0, 8);
    if sent <= 0 { let _ = sys(234, sys(39, 0), sys(186, 0), number); }
    return 0;
}
