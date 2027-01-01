// onepass: compiles one Wasm module to one Linux x64 executable.
//   onepass program.wasm -o program [--host HOST.wasm] [--trust] [--jobs N] [--time] [--map]
// A program gets permissions from the options in front of its arguments, like
// those of wtime-aot, or for a trusted one here.
//   onepass program.wasm -o library.so --cdylib    a shared library instead
//   onepass --runtime host.wasm -o host.bin    the runtime, which is built in
import std;
import os;
import asm;
import wasm;
import scan;
import ir;
import build;
import alloc;
import emit;
import elf;
import shared;

extern fn wt_fork() -> i64;
extern fn wt_fork_wait(child: i64) -> i64;
// Clears the array and shares it with processes started later.
extern fn wt_memory_share(x: u8[:], size: i64) -> i32;
extern fn wt_memory_share(x: u32[:], size: i64) -> i32;
extern fn wt_word_cas(x: u32[:], old: i64, new: i64) -> i64;

struct Chunk { first: i64, count: i64, start: i64, end: i64, rel: i64 }
var chunks: Chunk[>..] = [];
const RESULTS: i64 = 8192;
var results: u32[RESULTS] = [0; RESULTS]; // the next chunk; then the code and calls of each

fn compile_chunk(c: Chunk) {
    at = c.start; rel_at = c.rel;
    for f in c.first..c.first + c.count {
        while (at & 15) != 0 { e(0xcc, 1); }
        fn_at[SHARED + f] = at as! u32;
        compile_function(f);
        if at > c.end { fail("the code is larger than expected in function", f); }
    }
}
fn work() {
    while true {
        var i: i64 = results[SHARED + 0];
        while true {
            if i >= chunks.len { return; }
            let seen: i64 = wt_word_cas(results[SHARED..], i, i + 1);
            if seen == i { break; }
            i = seen;
        }
        compile_chunk(chunks[i]);
        results[SHARED + 1 + i * 2] = (at - chunks[i].start) as! u32;
        results[SHARED + 2 + i * 2] = (rel_at - chunks[i].rel) as! u32;
    }
}
fn body_size(i: i64) -> i64 { return bodies[i].end - bodies[i].start; }
fn link_calls(from: i64, to: i64, moved: i64) {
    var i = from;
    while i < to {
        let pos = rel[i] - moved;
        let f: i64 = rel[i + 1];
        patch32(pos, (if f >= RT_SEGMENT { segment_at[f - RT_SEGMENT] } else if f >= RT { rt_at[f - RT] } else { fn_at[SHARED + f] as i64 }) - pos - 4);
        i += 2;
    }
}
// Compiles all functions, puts them next to each other, adds what they need of
// the runtime behind them, and links it all. Gives the program's start.
fn compile_all(jobs: i64, own: bool, trust: bool, module: const u8[:]) -> i64 {
    let nf = imports.len;
    if funcs.len > FN_CAP - 2 * SHARED { fail("too many functions"); }
    var total: i64 = 0;
    for i in bodies.len { total += body_size(i); }
    while (at & 15) != 0 { e(0xcc, 1); }
    let first_rel = rel_at;
    let first_at = at;
    let each = if jobs <= 1 { src.len } else { max(total / (jobs * 8), 8192) };
    // The first pages may not be shared, so the functions move there later.
    var i: i64 = 0; var where = if jobs <= 1 { at } else { max(at, 8192) }; var rels = rel_at;
    while i < bodies.len {
        var n: i64 = 0; var size: i64 = 0;
        while i + n < bodies.len && size < each { size += body_size(i + n); n += 1; }
        let end = if jobs <= 1 { OUT_CAP - (1 << 20) } else { (where + size * 8 + n * 64 + 4096) & -16 };
        chunks.push(Chunk { first: nf + i, count: n, start: where, end: end, rel: rels });
        where = end; rels += size + n * 8;
        i += n;
    }
    if where > OUT_CAP || rels > REL_CAP || chunks.len * 2 > RESULTS - 2 * SHARED { fail("the program is too large"); }
    var children: i64[>..] = [];
    for _ in min(jobs, chunks.len) - 1 {
        let child = wt_fork();
        if child == 0 { work(); exit(0); }
        if child > 0 { children.push(child); }
    }
    work();
    for x in children { if wt_fork_wait(x) != 0 { exit(1); } }
    at = first_at;
    for c, k in chunks {
        while (at & 15) != 0 { e(0xcc, 1); }
        let moved = c.start - at;
        let len: i64 = results[SHARED + 1 + k * 2];
        if moved > 0 { copy_within(out, c.start, at, len); }
        for f in c.first..c.first + c.count { fn_at[SHARED + f] -= moved as! u32; }
        at += len;
        rel_at = c.rel + results[SHARED + 2 + k * 2];
    }
    let last_rel = rel_at;
    var start: i64 = 0;
    if !own {
        for _ in imports { used.push(false); }
        for c, k in chunks { for q in results[SHARED + 2 + k * 2] / 2 { use_import(rel[c.rel + q * 2 + 1]); } }
        for f in table { use_import(f as i64 - 1); }
        use_import(start_fn);
        if library { for x in exports { if x.kind == 0 { use_import(x.index); } } }
        read_runtime(RUNTIME, "", HOST_BASE);
    }
    if library { library_code(); }
    else if !own {
        if module.len > 0 {
            if mem_shift != 16 { fail("a host module needs a program with pages of 64 KiB"); }
            read_runtime(module, "env_", USER_BASE);
        }
        copy_runtime();
        import_stubs(false, false);
        start = start_stub(trust);
    }
    // Calls go to functions in any chunk, so all places must be known.
    var to = first_at;
    for c, k in chunks {
        to = (to + 15) & -16;
        link_calls(c.rel, c.rel + results[SHARED + 2 + k * 2], c.start - to);
        to += results[SHARED + 1 + k * 2];
    }
    link_calls(SHARED, first_rel, 0);
    link_calls(last_rel, rel_at, 0);
    return start;
}
fn copy_within(b: u8[:], from: i64, to: i64, n: i64) {
    let k = min(from - to, n);
    var pos: i64 = 0;
    // Goose slices of one array may not overlap, so go in steps of the distance.
    while pos < n {
        let m = min(k, n - pos);
        copy_from(b[to + pos..to + pos + m], b[from + pos..from + pos + m]);
        pos += m;
    }
}

fn share_memory() {
    if wt_memory_share(out, 1) + wt_memory_share(rel, 4) + wt_memory_share(fn_at, 4) + wt_memory_share(results, 4) != 4 { fail("can't share memory"); }
}
// Compiles the functions of a runtime or a host module, to be linked later.
fn compile_runtime(input: const u8[:], base: i64) {
    if !read_file(input, src) { fail("can't read the input"); }
    read_module();
    // They would need places that are known only when it is linked.
    var fixed = table.len + tags.len;
    for d in passive { fixed += d.len; }
    if base == USER_BASE && fixed > 0 { fail("tables, passive data and tags are unsupported in a host module"); }
    if base == USER_BASE && start_fn >= 0 { fail("a start function is unsupported in a host module"); }
    init_sigs();
    at = HEADERS;
    rel_at = SHARED;
    stubs();
    import_stubs(true, base == USER_BASE);
    let _ = compile_all(1, true, false, []);
    write_runtime(base);
}
const PARCEL: i64 = 1 << 20; // where another process puts the compiled host module
fn compile_host(path: const u8[:], to: u8[>..]&) {
    let child = wt_fork();
    if child == 0 {
        compile_runtime(path, USER_BASE);
        copy_from(out[PARCEL..PARCEL + blob.len], blob);
        results[SHARED] = blob.len as! u32;
        exit(0);
    }
    if child < 0 || wt_fork_wait(child) != 0 { exit(1); }
    to.append(out[PARCEL..PARCEL + results[SHARED]]);
    results[SHARED] = 0;
}

fn finish(start: i64, code_end: i64, module: const u8[:]) {
    runtime_segments(RUNTIME, segments_at[0]);
    if module.len > 0 { runtime_segments(module, segments_at[1]); }
    image(BASE);
    write_headers(start, code_end);
}

fn main() {
    var input: u8[>..] = []; var output: u8[>..] = []; var host: u8[>..] = []; var module: u8[>..] = [];
    var jobs: i64 = 0; var own = false; var times = false; var map = false; var trust = false;
    var i: i64 = 1;
    while i < arg_count() {
        var a: u8[>..] = [];
        arg(i, a);
        i += 1;
        if a == "-o" { arg(i, output); i += 1; }
        else if a == "--host" { arg(i, host); i += 1; }
        else if a == "--jobs" {
            var n: u8[>..] = [];
            arg(i, n); i += 1;
            for c in n { jobs = jobs * 10 + c - 48; }
        }
        else if a == "--cdylib" { library = true; }
        else if a == "--trust" { trust = true; }
        else if a == "--runtime" { own = true; }
        else if a == "--time" { times = true; }
        else if a == "--map" { map = true; }
        else { input.append(a); }
    }
    if input.len == 0 || output.len == 0 { fail("usage: onepass program.wasm -o program [--host HOST.wasm] [--cdylib] [--trust] [--jobs N] [--time] [--map]"); }
    let t0 = clock_ns();
    if own {
        compile_runtime(input, HOST_BASE);
        if !write_file(output, blob) { fail("can't write the output"); }
        return;
    }
    if host.len > 0 { share_memory(); compile_host(host, module); }
    if !read_file(input, src) { fail("can't read the input"); }
    read_module();
    init_sigs();
    if library { library_setup(); }
    let t1 = clock_ns();
    if jobs == 0 { jobs = if src.len < 32768 { 1 } else { 4 }; }
    if jobs > 1 && host.len == 0 { share_memory(); }
    at = HEADERS;
    rel_at = SHARED;
    stubs();
    let start = compile_all(jobs, false, trust, module);
    let t2 = clock_ns();
    for f, k in table {
        if f == 0 { continue; }
        let g: i64 = f - 1;
        patch32(table_at + k * 8, fn_at[SHARED + g] - table_at);
        patch32(table_at + k * 8 + 4, canon[funcs[g]]);
    }
    let code_end = at;
    if library { library_file(); } else { finish(start, code_end, module); }
    if !write_file(output, out[..at]) { fail("can't write the output"); }
    if map { for i in funcs.len { print(i, " ", CODE_BASE + fn_at[SHARED + i]); } }
    if times {
        let t3 = clock_ns();
        print("read ", (t1 - t0) / 1000, " us, compile ", (t2 - t1) / 1000, " us, write ", (t3 - t2) / 1000, " us");
    }
}
