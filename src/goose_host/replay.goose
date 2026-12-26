namespace wdebug;

import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.reader;
import decode.module;
import runtime.store;
import runtime.exec;

// A separate, closed host for small single-threaded Goose workers. No
// delegation to the normal Goose or WASI import resolvers, even on failure.
enum Mode { Normal, Record, Replay }
enum Op { Disabled, Point, Input, Clock, Random, Dispatch }

struct Local {
    name: wtype::Span,
    slot: u32,
}
struct Point {
    file: wtype::Span,
    line: u32,
    function: u32,
    first: i64,
    count: i64,
}
struct Event {
    op: Op,
    value: i64,
}
struct Stop {
    point: u32,
    first: i64,
    event_count: i64,
}
root struct Session {
    bindings: Op[>..] = [],
    points: Point[>..] = [],
    locals: Local[>..] = [],
    // The following arrays belong to one successful recording only.
    events: Event[>..] = [],
    stops: Stop[>..] = [],
    values: i64[>..] = [],
    memory_bytes: u64 = 0,
    pages: wrt::SparsePage[>..] = [],
    memory: u8[>..] = [],
    dense: u32[>..] = [],
    globals: u64[>..] = [],
    complete: bool = false,
}
struct Run {
    mode: Mode,
    input: i64,
    until: i64 = -1,
    event: i64 = 0,
    stop: i64 = 0,
    paused: bool = false,
    dispatched: bool = false,
    worker: i64 = -1,
}

fn failure(msg: const u8[:]) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host, msg);
}

fn safe_text(bytes: const u8[:]) -> bool {
    if bytes.len == 0 || bytes.len > 512 { return false; }
    for b in bytes { if b < 32 || b > 126 { return false; } }
    return true;
}

fn read_map(eng: const wrt::Engine&, d: Session&, span: wtype::Span) -> wtype::Error {
    var r = wdec::reader_new(wrt::eng_mod_slice(eng, 0, span), eng.config.features);
    r.base = span.start;
    while wdec::r_remaining(r) > 0 {
        let file, ef = wdec::r_name_span(r);
        let line, el = wdec::r_u32(r);
        let func, ei = wdec::r_u32(r);
        if !wtype::err_is_ok(ef) || !wtype::err_is_ok(el) || !wtype::err_is_ok(ei) ||
            !safe_text(wrt::eng_mod_slice(eng, 0, file)) || line == 0 ||
            func < eng.pool.imported_funcs || func >= eng.pool.imported_funcs + eng.pool.functions.len ||
            d.points.len >= 4096 { return failure("invalid debug map row"); }
        let first = d.locals.len;
        loop {
            let slot, es = wdec::r_u32(r);
            if !wtype::err_is_ok(es) { return failure("invalid debug map slot"); }
            if slot == 0 { break; }
            let name, en = wdec::r_name_span(r);
            if !wtype::err_is_ok(en) || !safe_text(wrt::eng_mod_slice(eng, 0, name)) ||
                d.locals.len - first >= 64 { return failure("invalid debug map local"); }
            d.locals.push(Local { name, slot - 1 });
        }
        d.points.push(Point { file, line, func, first, d.locals.len - first });
    }
    return wtype::err_ok();
}

fn binding(module: const u8[:], name: const u8[:]) -> Op, bool {
    if module == "env" {
        if name == "worker_input" { return Op.Input, true; }
        if name == "gs_os_clock_ns" { return Op.Clock, true; }
        if name == "gs_os_random_u64" { return Op.Random, true; }
        if name == "worker_dispatch" { return Op.Dispatch, true; }
    } else if module == "goose" {
        if name == "debug_point" { return Op.Point, true; }
        // goosew declares all nine even when none are called.
        if name == "write" || name == "print_i64" || name == "print_u64" ||
            name == "print_f64" || name == "print_f32" || name == "print_bool" ||
            name == "newline" || name == "abort" || name == "exit" { return Op.Disabled, true; }
    }
    return Op.Disabled, false;
}

// Use one fresh Engine and Session per module. No cache or native images.
fn prepare(eng: wrt::Engine&, d: Session&, raw: const u8[:]) -> wtype::Error {
    var cfg = wtype::config_untrusted_worker();
    cfg.features.relaxed_simd = false;
    cfg.features.gc = false;
    cfg.features.function_references = false;
    cfg.features.tail_call = false;
    cfg.limits.max_memories = 1;
    cfg.limits.max_tables = 1;
    cfg.limits.max_table_elements = 0;
    cfg.limits.max_store_table_elements = 0;
    cfg.limits.max_module_bytes = 1048576;
    let init = wrt::engine_init(eng, cfg);
    if !wtype::err_is_ok(init) { return init; }
    let _, ec = wrt::engine_compile_single(eng, raw);
    if !wtype::err_is_ok(ec) { return ec; }
    if eng.pool.has_start { return failure("start sections are unsupported"); }
    var seen = false;
    for c in eng.pool.customs {
        if wrt::eng_mod_slice(eng, 0, c.name) != "goose.debug.v1" { continue; }
        if seen { return failure("duplicate debug map"); }
        seen = true;
        let err = read_map(eng, d, c.data);
        if !wtype::err_is_ok(err) { return err; }
    }
    var probe = false;
    for imp in eng.pool.imports {
        if imp.kind != wdec::ImportKindTag.Func { return failure("only function imports are supported"); }
        let op, ok = binding(wrt::eng_mod_slice(eng, 0, imp.module_span), wrt::eng_mod_slice(eng, 0, imp.name_span));
        if !ok { return failure("unsupported host import in deterministic worker"); }
        let ty = wrt::eng_subtype(eng, 0, imp.type_idx);
        if op == Op.Point || op == Op.Dispatch {
            let kind = if op == Op.Point { wtype::ValKind.I32 } else { wtype::ValKind.I64 };
            if ty.len1 != 1 || ty.len2 != 0 || eng.pool.val_types[ty.start1].kind != kind {
                return failure("invalid probe or dispatch signature");
            }
            if op == Op.Point { probe = true; }
        } else if op != Op.Disabled {
            if ty.len1 != 0 || ty.len2 != 1 || eng.pool.val_types[ty.start2].kind != wtype::ValKind.I64 {
                return failure("invalid observation signature");
            }
        }
        d.bindings.push(op);
    }
    if probe != seen || (seen && d.points.len == 0) { return failure("missing or empty debug map"); }
    return wtype::err_ok();
}

fn observe(s: wrt::Store&, d: Session&, run: Run&) -> wtype::Error {
    let id = wtype::val_as_i32(s.stack.pop()) as! u32;
    if id >= d.points.len || s.frames.len == 0 { return failure("invalid debug point"); }
    if run.mode == Mode.Normal { return wtype::err_ok(); }
    let frame = s.frames[s.frames.len - 1];
    let row = d.points[id];
    if s.funcs[frame.func_addr].local_idx + d.bindings.len != row.function {
        return failure("debug point in wrong function");
    }
    if run.stop >= 1024 { return failure("stop limit exceeded"); }
    let recording = run.mode == Mode.Record;
    if recording {
        d.stops.push(Stop { id, d.values.len, run.event });
    } else if run.stop >= d.stops.len || d.stops[run.stop].point != id ||
        d.stops[run.stop].event_count != run.event { return failure("source replay diverged"); }
    let first = d.stops[run.stop].first;
    for i in row.count {
        let slot = d.locals[row.first + i].slot;
        if slot >= frame.locals_count { return failure("invalid local index"); }
        let v = s.locals[frame.locals_base + slot];
        if v.kind != wtype::ValKind.I64 { return failure("invalid local type"); }
        let value = wtype::val_as_i64(v);
        if recording { d.values.push(value); }
        else if d.values[first + i] != value { return failure("local replay diverged"); }
    }
    run.stop++;
    if run.stop - 1 == run.until {
        // Unwind the temporary Store. No guest instruction after this point runs.
        run.paused = true;
        return failure("paused");
    }
    return wtype::err_ok();
}

fn callback(s: wrt::Store&, d: Session&, run: Run&, id: u32) -> wtype::Error {
    let op = d.bindings[id];
    if op == Op.Disabled { return failure("unsupported Goose host call"); }
    if op == Op.Point { return observe(s, d, run); }
    if run.event >= 64 { return failure("host event limit exceeded"); }
    var value: i64 = 0;
    if op == Op.Dispatch {
        if run.dispatched { return failure("only one dispatch supported"); }
        value = wtype::val_as_i64(s.stack.pop());
        run.dispatched = true;
        run.worker = value;
    }
    if run.mode == Mode.Replay {
        if run.event >= d.events.len || d.events[run.event].op != op {
            return failure("host replay diverged");
        }
        let saved = d.events[run.event].value;
        if op == Op.Dispatch && saved != value { return failure("dispatch replay diverged"); }
        value = saved;
    } else {
        if op == Op.Input { value = run.input; }
        if op == Op.Clock { value = clock_ns(); }
        if op == Op.Random { value = random_seed() as! i64; }
        if run.mode == Mode.Record { d.events.push(Event { op, value }); }
    }
    run.event++;
    if op != Op.Dispatch { s.stack.push(wtype::val_i64(value)); }
    return wtype::err_ok();
}

// Compare the entire worker memory and all scalar globals, in addition to
// checking every observed local and ordered host event during re-execution.
fn finish(s: const wrt::Store&, d: Session&, run: const Run&) -> wtype::Error {
    if !run.dispatched { return failure("missing worker dispatch"); }
    if run.mode == Mode.Normal { return wtype::err_ok(); }
    if run.stop == 0 { return failure("no source stops"); }
    if run.event != d.events.len || run.stop != d.stops.len {
        return failure("incomplete replay");
    }
    // A private, single-memory Store has either dense words or sparse
    // chunks. Unallocated chunks are zero. Compare their addresses as well
    // as all allocated bytes, without materializing holes. Allocation order
    // must also match for this same-engine replay.
    let length = if s.mems.len == 1 { wrt::mem_byte_length(s, 0) } else { 0 };
    if run.mode == Mode.Record {
        d.memory_bytes = length;
        d.pages.append(s.mem_pages);
        d.memory.append(s.mem_chunks);
        d.dense.append(s.fast_mem0);
    } else {
        if length != d.memory_bytes || s.mem_pages.len != d.pages.len ||
            s.mem_chunks[..] != d.memory[..] || s.fast_mem0[..] != d.dense[..] {
            return failure("memory replay diverged");
        }
        for page, i in s.mem_pages {
            if page != d.pages[i] { return failure("sparse page replay diverged"); }
        }
    }
    for g, i in s.globals {
        if g.val.kind == wtype::ValKind.Ref || g.val.kind == wtype::ValKind.V128 {
            return failure("unsupported global type");
        }
        if run.mode == Mode.Record { d.globals.push(g.val.lo); }
        else if i >= d.globals.len || d.globals[i] != g.val.lo { return failure("global replay diverged"); }
    }
    if run.mode == Mode.Record {
        d.complete = true;
    } else if d.globals.len != s.globals.len {
        return failure("final state replay diverged");
    }
    return wtype::err_ok();
}

// Engine and decoded module survive. Every run, including a rewind, begins
// with new links, instance, memory, globals, stacks and fuel.
fn execute(eng: wrt::Engine&, d: Session&, run: Run&) -> wtype::Error {
    if run.mode == Mode.Replay && (!d.complete || run.until >= d.stops.len) {
        return failure("no recording at this stop");
    }
    if run.mode == Mode.Record {
        d.complete = false;
        d.events.clear(); d.stops.clear(); d.values.clear(); d.memory.clear(); d.globals.clear();
        d.pages.clear(); d.dense.clear();
        if d.points.len == 0 { return failure("recompile with --wasm-debug-map -O0"); }
    }
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    for imp, i in eng.pool.imports {
        let module = wrt::eng_mod_slice(eng, 0, imp.module_span);
        let name = wrt::eng_mod_slice(eng, 0, imp.name_span);
        let _, exists = wrt::store_lookup_link(s, module, name);
        if exists { return failure("duplicate host import"); }
        let addr, err = wrt::store_create_module_host_func(eng, s, 0, imp.type_idx, wrt::HOST_GOOSE, i as u32);
        if !wtype::err_is_ok(err) { return err; }
        wrt::store_define_link(s, module, name, wrt::ExternVal { kind: wtype::ExternalKind.Func, addr: addr });
    }
    let inst, ei = wrt::instantiate_module(eng, s, 0);
    if !wtype::err_is_ok(ei) { return ei; }
    let start, found = wrt::store_instance_export(s, inst, "_start");
    if !found || start.kind != wtype::ExternalKind.Func { return failure("missing _start"); }
    var args: wtype::Value[>..] = [];
    let out = wrt::invoke_func_with_host(eng, s, start.addr, args) { hk, hid =>
        callback(s, d, run, hid)
    };
    if run.paused { return wtype::err_ok(); }
    if out.kind == wrt::OutcomeKind.Error { return out.err; }
    if out.kind != wrt::OutcomeKind.Returned || run.until >= 0 { return failure("unexpected worker termination"); }
    return finish(s, d, run);
}
