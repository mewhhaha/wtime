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
import goose_host.history;
import goose_host.schedule_abi;

// A separate, closed host for single-threaded Goose workers. No delegation
// to the regular Goose or WASI import resolvers, even on failure.
fn failure(msg: const u8[:]) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host, msg);
}

fn safe_text(bytes: const u8[:]) -> bool {
    if bytes.len == 0 || bytes.len > 512 { return false; }
    for b in bytes { if b < 32 || b > 126 { return false; } }
    return true;
}

fn read_map(eng: const wrt::Engine&, d: Session&, span: wtype::Span, v2: bool) -> wtype::Error {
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
        var label = wtype::Span {};
        var source = wtype::Span {};
        var entry = false;
        if v2 {
            let name, en = wdec::r_name_span(r);
            let flags, eb = wdec::r_u32(r);
            let text, et = wdec::r_name_span(r);
            if !wtype::err_is_ok(en) || !wtype::err_is_ok(eb) || !wtype::err_is_ok(et) || flags > 1 ||
                !safe_text(wrt::eng_mod_slice(eng, 0, name)) || wtype::span_len(text) > 240 ||
                (text.end > text.start && !safe_text(wrt::eng_mod_slice(eng, 0, text))) {
                return failure("invalid debug map source");
            }
            label = name; source = text; entry = flags == 1;
        }
        let first = d.locals.len;
        loop {
            let slot, es = wdec::r_u32(r);
            if !wtype::err_is_ok(es) { return failure("invalid debug map slot"); }
            if slot == 0 { break; }
            let name, en = wdec::r_name_span(r);
            if !wtype::err_is_ok(en) || !safe_text(wrt::eng_mod_slice(eng, 0, name)) ||
                d.locals.len - first >= 64 { return failure("invalid debug map local"); }
            var scalar: u32 = 5; // Legacy maps describe i64 only.
            var symbol = slot;
            if v2 {
                let tag, ek = wdec::r_u32(r);
                let key, eid = wdec::r_u32(r);
                if !wtype::err_is_ok(ek) || !wtype::err_is_ok(eid) || tag < 1 || tag > 11 || key == 0 {
                    return failure("invalid debug map type or symbol");
                }
                scalar = tag; symbol = key;
            }
            for j in first..d.locals.len {
                if d.locals[j].symbol == symbol { return failure("duplicate debug map symbol"); }
            }
            d.locals.push(Local { name, slot - 1, scalar, symbol });
        }
        d.points.push(Point { file, line, func, first, d.locals.len - first, label, source, entry });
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
        if name == "abort" { return Op.Abort, true; }
        // goosew declares all nine even when none are called.
        if name == "write" || name == "print_i64" || name == "print_u64" ||
            name == "print_f64" || name == "print_f32" || name == "print_bool" ||
            name == "newline" || name == "exit" { return Op.Disabled, true; }
    }
    return Op.Disabled, false;
}

// Use one fresh Engine and Session per module. No cache or native images.
fn prepare(eng: wrt::Engine&, d: Session&, raw: const u8[:], scheduled: bool = false) -> wtype::Error {
    if d.engine_id != 0 { return failure("expected a fresh worker session"); }
    var cfg = wtype::config_untrusted_worker();
    cfg.features.relaxed_simd = false;
    cfg.features.gc = false;
    cfg.features.function_references = false;
    cfg.features.tail_call = false;
    cfg.features.exception_handling = false;
    cfg.limits.max_memories = 1;
    cfg.limits.max_tables = 1;
    cfg.limits.max_table_elements = 0;
    cfg.limits.max_store_table_elements = 0;
    cfg.limits.max_module_bytes = 1048576;
    let init = wrt::engine_init(eng, cfg);
    if !wtype::err_is_ok(init) { return init; }
    d.engine_id = eng.engine_id;
    d.scheduled = scheduled;
    let _, ec = wrt::engine_compile_single(eng, raw);
    if !wtype::err_is_ok(ec) { return ec; }
    if eng.pool.has_start { return failure("start sections are unsupported"); }
    if scheduled && (eng.pool.memories.len != 1 || eng.pool.memories[0].index_type != wtype::IndexType.I32) {
        return failure("scheduled workers require one private wasm32 memory");
    }
    var seen = false;
    for c in eng.pool.customs {
        let name = wrt::eng_mod_slice(eng, 0, c.name);
        if name != "goose.debug.v1" && name != "goose.debug.v2" { continue; }
        if seen { return failure("duplicate debug map"); }
        if scheduled && name != "goose.debug.v2" { return failure("scheduled workers require goose.debug.v2"); }
        seen = true;
        let err = read_map(eng, d, c.data, name == "goose.debug.v2");
        if !wtype::err_is_ok(err) { return err; }
    }
    var probe = false;
    for imp in eng.pool.imports {
        if imp.kind != wdec::ImportKindTag.Func { return failure("only function imports are supported"); }
        let module = wrt::eng_mod_slice(eng, 0, imp.module_span);
        let name = wrt::eng_mod_slice(eng, 0, imp.name_span);
        let op, ok = binding(module, name);
        if scheduled && !ok {
            let code, args, result = scheduled_import(module, name);
            if result == 0 { return failure("unsupported scheduled worker import"); }
            if !schedule_signature(eng, imp.type_idx, args, result) {
                return failure("invalid scheduled worker signature");
            }
            d.bindings.push(code);
            continue;
        }
        if !ok { return failure("unsupported host import in deterministic worker"); }
        let ty = wrt::eng_subtype(eng, 0, imp.type_idx);
        if op == Op.Point || op == Op.Dispatch {
            let kind = if op == Op.Point { wtype::ValKind.I32 } else { wtype::ValKind.I64 };
            if ty.len1 != 1 || ty.len2 != 0 || eng.pool.val_types[ty.start1].kind != kind {
                return failure("invalid probe or dispatch signature");
            }
            if op == Op.Point { probe = true; }
        } else if op == Op.Abort {
            if ty.len1 != 3 || ty.len2 != 0 ||
                (eng.pool.val_types[ty.start1].kind != wtype::ValKind.I32 &&
                 eng.pool.val_types[ty.start1].kind != wtype::ValKind.I64) ||
                eng.pool.val_types[ty.start1 + 1].kind != wtype::ValKind.I32 ||
                eng.pool.val_types[ty.start1 + 2].kind != wtype::ValKind.I32 {
                return failure("invalid abort signature");
            }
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

fn wasm_kind(scalar: u32) -> wtype::ValKind {
    if scalar == 5 || scalar == 9 { return wtype::ValKind.I64; }
    if scalar == 10 { return wtype::ValKind.F32; }
    if scalar == 11 { return wtype::ValKind.F64; }
    return wtype::ValKind.I32;
}

fn visit(d: const Session&, id: u32, depth: i64, run: const Run&, tid: i64, last: i64) -> Stop {
    var caller = if tid < 0 { run.stop - 1 } else { last };
    var previous = -1;
    while caller >= 0 && d.stops[caller].depth > depth { caller = d.stops[caller].caller; }
    if caller >= 0 && d.stops[caller].depth == depth {
        if !d.points[id].entry && d.points[d.stops[caller].point].function == d.points[id].function {
            previous = caller;
        }
        caller = d.stops[caller].caller;
    }
    return Stop { id, d.values.len, run.event, depth, caller, previous, tid };
}

fn observe(s: wrt::Store&, d: Session&, run: Run&, tid: i64 = -1, last: i64 = -1) -> wtype::Error {
    let id = wtype::val_as_i32(s.stack.pop()) as! u32;
    if id >= d.points.len || s.frames.len == 0 { return failure("invalid debug point"); }
    if run.mode == Mode.Normal { return wtype::err_ok(); }
    let frame = s.frames[s.frames.len - 1];
    let row = d.points[id];
    if s.funcs[frame.func_addr].local_idx + d.bindings.len != row.function {
        return failure("debug point in wrong function");
    }
    if run.stop >= MAX_STOPS { return failure("stop limit exceeded"); }
    let recording = run.mode == Mode.Record;
    if recording {
        if d.values.len + row.count > MAX_VALUES { return failure("local value limit exceeded"); }
        let stop = visit(d, id, s.frames.len, run, tid, last);
        d.stops.push(stop);
    } else if run.stop >= d.stops.len || d.stops[run.stop].point != id ||
        d.stops[run.stop].tid != tid || d.stops[run.stop].depth != s.frames.len || d.stops[run.stop].event_count != run.event {
        return failure("source replay diverged");
    }
    let first = d.stops[run.stop].first;
    for i in row.count {
        let local = d.locals[row.first + i];
        if local.slot >= frame.locals_count { return failure("invalid local index"); }
        let v = s.locals[frame.locals_base + local.slot];
        if v.kind != wasm_kind(local.scalar) { return failure("invalid local type"); }
        // Preserve the exact bit pattern, including signed zero and NaNs.
        let value = v.lo as! i64;
        if recording { d.values.push(value); }
        else if d.values[first + i] != value { return failure("local replay diverged"); }
    }
    run.stop++;
    if run.stop - 1 == run.until {
        run.paused = true;
        return failure("paused");
    }
    if recording && tid < 0 && run.stop % CHECKPOINT_INTERVAL == 0 && d.checkpoint_bytes < CHECKPOINT_BUDGET {
        s.pause_after_host = true;
    }
    return wtype::err_ok();
}

// A checked Goose panic is a deterministic guest failure. Copy a bounded,
// terminal-safe message from private memory. Never call a host abort handler.
fn guest_abort(s: wrt::Store&) -> wtype::Error {
    let _ = s.stack.pop(); // diagnostic line
    let size = s.stack.pop().lo;
    let addr = s.stack.pop().lo;
    if s.mems.len != 1 || !wrt::mem_check_range(s, 0, addr, size) { return failure("invalid abort message"); }
    var msg: u8[>..] = [];
    msg.append("Goose abort");
    if size > 0 { msg.append(": "); }
    for i in min(size, 240) as i64 {
        let b = wrt::mem_read_u8(s, 0, addr + (i as u64));
        msg.push(if b >= 32 && b <= 126 { b } else { 63 });
    }
    return wtype::err_trap(wtype::TrapCode.Other, msg);
}

fn callback(s: wrt::Store&, d: Session&, run: Run&, id: u32) -> wtype::Error {
    if id >= d.bindings.len { return failure("invalid worker host binding"); }
    let op = d.bindings[id];
    if op == Op.Disabled { return failure("unsupported Goose host call"); }
    if op == Op.Point { return observe(s, d, run); }
    if op == Op.Abort { return guest_abort(s); }
    if run.event >= MAX_EVENTS { return failure("host event limit exceeded"); }
    var value: i64 = 0;
    if op == Op.Dispatch {
        value = wtype::val_as_i64(s.stack.pop());
        run.dispatched = true;
        run.dispatches++;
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
        if d.frozen && op != Op.Dispatch {
            if run.observation >= d.reads.len || d.reads[run.observation].op != op {
                return failure("recorded input sequence diverged");
            }
            value = d.reads[run.observation].value;
            run.observation++;
        } else {
            if op == Op.Input { value = run.input; }
            if op == Op.Clock { value = clock_ns(); }
            if op == Op.Random { value = random_seed() as! i64; }
        }
        if run.mode == Mode.Record { d.events.push(Event { op, value }); }
    }
    run.event++;
    if op != Op.Dispatch { s.stack.push(wtype::val_i64(value)); }
    return wtype::err_ok();
}

// Compare the entire worker memory and all scalar globals, in addition to
// checking every observed local and ordered host event during re-execution.
fn finish(s: const wrt::Store&, d: Session&, run: const Run&) -> wtype::Error {
    if run.mode == Mode.Normal { return wtype::err_ok(); }
    if run.mode == Mode.Record {
        if d.frozen && run.observation != d.reads.len { return failure("unused recorded inputs"); }
        d.trap = run.trap; d.reason = run.reason;
    } else if d.trap != run.trap || d.reason[..] != run.reason[..] {
        return failure("termination replay diverged");
    }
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

// Every run begins with fresh links and an instance. A seek may then
// restore an in-process checkpoint, including the remaining fuel allowance.
fn execute(eng: wrt::Engine&, d: Session&, run: Run&) -> wtype::Error {
    if d.scheduled { return failure("use the scheduling host for this session"); }
    if d.engine_id == 0 || eng.engine_id != d.engine_id { return failure("wrong engine for recording"); }
    if run.stop != 0 || run.event != 0 || run.observation != 0 || run.paused || run.dispatched ||
        run.trap != wtype::TrapCode.None || run.until < -1 || (run.mode != Mode.Replay && run.until >= 0) {
        return failure("expected a fresh worker run");
    }
    if run.mode != Mode.Replay && !d.frozen && (run.input < 0 || run.input > 1000000) {
        return failure("worker input out of range");
    }
    if run.mode == Mode.Replay && (!d.complete || run.until >= d.stops.len) {
        return failure("no recording at this stop");
    }
    if run.mode == Mode.Record {
        reset_history(d);
        if d.points.len == 0 { return failure("recompile with --wasm-debug-map -O0"); }
    }
    var s = wrt::Store {};
    var inst: i64 = 0;
    let err = link_worker(eng, s, d, inst);
    if !wtype::err_is_ok(err) { return err; }
    let start, found = wrt::store_instance_export(s, inst, "_start");
    if !found || start.kind != wtype::ExternalKind.Func { return failure("missing _start"); }
    var args: wtype::Value[>..] = [];
    var out = wrt::RunOutcome {};
    if restore_checkpoint(s, d, run) {
        out.kind = wrt::OutcomeKind.Paused;
    } else {
        out = wrt::invoke_func_with_host(eng, s, start.addr, args) { hk, hid =>
            callback(s, d, run, hid)
        };
    }
    while out.kind == wrt::OutcomeKind.Paused {
        if run.mode == Mode.Record { save_checkpoint(s, d, run); }
        out = wrt::run_active_frames(eng, s, 0, 0, 0, 0) { hk, hid =>
            wrt::stack_result(callback(s, d, run, hid))
        };
    }
    if run.paused { return wtype::err_ok(); }
    if out.kind == wrt::OutcomeKind.Error {
        if out.err.kind != wtype::ErrorKind.Trap || run.mode == Mode.Normal || run.stop == 0 {
            return out.err;
        }
        run.trap = out.err.trap_code; run.reason = out.err.msg;
    } else if out.kind != wrt::OutcomeKind.Returned { return failure("unexpected worker termination"); }
    if run.until >= 0 { return failure("worker ended before target stop"); }
    return finish(s, d, run);
}

fn link_worker(eng: wrt::Engine&, s: wrt::Store&, d: const Session&, instance: i64&, max_bytes: u64 = 67108864) -> wtype::Error {
    wrt::store_init(s, eng);
    s.limits.max_store_memory_bytes = min(s.limits.max_store_memory_bytes, max_bytes);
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
    instance = inst;
    return wtype::err_ok();
}
