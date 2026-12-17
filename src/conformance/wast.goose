namespace wconf;

import std;
import json;
import decode.module;
import binary;
import types.error;
import types.features;
import types.types;
import runtime.store;
import runtime.backtrace;
import runtime.exec;
import runtime.host;
import runtime.externals;
import conformance.sexpr;
import conformance.workers;
import conformance.compatibility;
import conformance.literals;
import conformance.vectors;
import conformance.wat;

// Spectest host module setup
fn register_spectest(eng: wrt::Engine&, s: wrt::Store&, memory64: bool) -> wtype::Error {
    let i32_t = wtype::vt_i32();
    let i64_t = wtype::vt_i64();
    let f32_t = wtype::vt_f32();
    let f64_t = wtype::vt_f64();
    let p0: wtype::ValType[>..] = [];
    let p_i32: wtype::ValType[>..] = [i32_t];
    let p_i64: wtype::ValType[>..] = [i64_t];
    let p_f32: wtype::ValType[>..] = [f32_t];
    let p_f64: wtype::ValType[>..] = [f64_t];
    let p_if: wtype::ValType[>..] = [i32_t, f32_t];
    let p_ff: wtype::ValType[>..] = [f64_t, f64_t];
    let r0: wtype::ValType[>..] = [];

    fn bind(name: const u8[:], id: u32, params: const wtype::ValType[:], results: const wtype::ValType[:]) {
        let err = wrt::store_add_host_func(eng, s, "spectest", name, wrt::HOST_SPECTEST, id, params, results);
        if !wtype::err_is_ok(err) { return err from register_spectest; }
    }
    bind("print", 0, p0, r0);
    bind("print_i32", 1, p_i32, r0);
    bind("print_i64", 2, p_i64, r0);
    bind("print_f32", 3, p_f32, r0);
    bind("print_f64", 4, p_f64, r0);
    bind("print_i32_f32", 5, p_if, r0);
    bind("print_f64_f64", 6, p_ff, r0);

    fn bind_global(name: const u8[:], ty: wtype::ValType, v: wtype::Value) {
        let addr, err = wrt::store_create_global(eng, s, wtype::GlobalType { value: ty, mutable: false }, v);
        if !wtype::err_is_ok(err) { return err from register_spectest; }
        wrt::store_define_link(s, "spectest", name, wrt::ExternVal { kind: wtype::ExternalKind.Global, addr: addr.addr });
    }
    bind_global("global_i32", i32_t, wtype::val_i32(666));
    bind_global("global_i64", i64_t, wtype::val_i64(666));
    bind_global("global_f32", f32_t, wtype::val_f32_bits(binary::bits_of_f32(666.6)));
    bind_global("global_f64", f64_t, wtype::val_f64_bits(binary::bits_of_f64(666.6)));

    let tt = wtype::TableType { limits: wtype::Limits { min: 10, has_max: true, max: 20 }, index_type: wtype::IndexType.I32, element: wtype::ref_funcref() };
    let taddr, e_taddr = wrt::store_create_table(s, tt);
    if !wtype::err_is_ok(e_taddr) { return e_taddr; }
    wrt::store_define_link(s, "spectest", "table", wrt::ExternVal { kind: wtype::ExternalKind.Table, addr: taddr.addr });

    if memory64 {
        var tt64 = tt;
        tt64.index_type = wtype::IndexType.I64;
        let t64, e_t64 = wrt::store_create_table(s, tt64);
        if !wtype::err_is_ok(e_t64) { return e_t64; }
        wrt::store_define_link(s, "spectest", "table64", wrt::ExternVal { kind: wtype::ExternalKind.Table, addr: t64.addr });
    }
    let mt = wtype::MemoryType { limits: wtype::Limits { min: 1, has_max: true, max: 2 }, index_type: wtype::IndexType.I32, shared: false, page_size_log2: 16 };
    let maddr, e_maddr = wrt::store_create_memory(s, mt);
    if !wtype::err_is_ok(e_maddr) { return e_maddr; }
    wrt::store_define_link(s, "spectest", "memory", wrt::ExternVal { kind: wtype::ExternalKind.Memory, addr: maddr.addr });
    return wtype::err_ok();
}

// A caller may retain the main adapter's spectest.print* calls. CLI runs
// leave the sink unset. Worker adapters have their own host registrations.
root struct SpectestPrints {
    values: wtype::Value[>..] = [],
    ends: i64[>..] = [],
}

fn spectest_dispatch(s: wrt::Store&, host_kind: u32, host_id: u32, prints: SpectestPrints&? = null) -> wtype::Error {
    let _ = host_kind;
    let arity = if host_id == 0 { 0 } else if host_id <= 4 { 1 } else { 2 };
    if prints {
        if s.scope == 0 {
            for i in arity { prints.values.push(s.stack[s.stack.len - arity + i]); }
            prints.ends.push(prints.values.len);
        }
    }
    for i in arity { let _ = s.stack.pop(); }
    return wtype::err_ok();
}

struct ScriptEvents {
    coverage: bool = false,
    counters: bool = false,
    observed: bool = false,
    overflow: bool = false,
    dispatches: u64 = 0,
    compiled: u64 = 0,
    opcodes: u64[1024] = [0;1024],
}

fn merge_events(events: ScriptEvents&, s: const wrt::Store&, compiled: u64) {
    events.observed = true;
    if events.coverage {
        for i in s.opcode_words.len { events.opcodes[i] |= s.opcode_words[i]; }
    }
    if events.counters {
        let count = wrt::performance_counters(s).source_dispatches;
        let limit: u64 = 0xffffffffffffffff;
        if count > limit - events.dispatches || compiled > limit - events.compiled {
            events.overflow = true;
            return;
        }
        events.dispatches += count;
        events.compiled += compiled;
    }
}

struct WastResult {
    selected: i64 = 0,
    workers: i64 = 0,
    text_errors: i64 = 0,
    compatibility: i64 = 0,
    setup: i64 = 0,
    unsupported: i64 = 0,
    passed: i64 = 0,
    failed: i64 = 0,
}

fn parse_wast_const(doc: const SExprDoc&, node: i64) -> wtype::Value, bool {
    if doc.nodes[node].kind != SNodeKind.List { return wtype::Value {}, false; }
    let h = doc.nodes[node].first_child;
    if h < 0 { return wtype::Value {}, false; }
    let op = snode_text(doc, h);
    let a = doc.nodes[h].next_sibling;
    if a < 0 { return wtype::Value {}, false; }
    let s = snode_text(doc, a);
    if op == "i32.const" {
        let v, ok = parse_wat_int(s, 32);
        return wtype::val_i32(v as! i32), ok;
    }
    if op == "i64.const" {
        let v, ok = parse_wat_i64(s);
        return wtype::val_i64(v), ok;
    }
    if op == "f32.const" {
        let b, ok = parse_wat_f32_bits(s);
        return wtype::val_f32_bits(b), ok;
    }
    if op == "f64.const" {
        let b, ok = parse_wat_f64_bits(s);
        return wtype::val_f64_bits(b), ok;
    }
    if op == "v128.const" {
        let v, next, ok = vector_literal(doc, a, false);
        return wtype::val_v128(v.lo, v.hi), ok && next < 0;
    }
    if op == "ref.extern" || op == "ref.host" {
        let id, ok = parse_wat_int(s, 32);
        if !ok || s[0] == '-' || s[0] == '+' { return wtype::Value {}, false; }
        var rv = wtype::ref_extern(id as u32);
        rv.external = op == "ref.extern";
        return wtype::val_ref(rv), true;
    }
    if op == "ref.null" {
        let heap, ok = wat_abstract_heap(s);
        return wtype::val_ref(wtype::ref_null(wtype::heap_abstract(heap))), ok;
    }
    return wtype::Value {}, false;
}

fn nan_matches(actual: wtype::Value, canonical: bool) -> bool {
    if actual.kind == wtype::ValKind.F32 {
        let bits = wtype::val_as_f32_bits(actual) & 0x7FFFFFFF;
        return if canonical { bits == 0x7FC00000 } else { bits >= 0x7FC00000 };
    }
    if actual.kind == wtype::ValKind.F64 {
        let bits = wtype::val_as_f64_bits(actual) & 0x7FFFFFFFFFFFFFFF;
        return if canonical { bits == 0x7FF8000000000000 } else { bits >= 0x7FF8000000000000 };
    }
    return false;
}

recursive fn wast_val_matches(s: const wrt::Store&, doc: const SExprDoc&, expected_node: i64, actual: wtype::Value) -> bool {
    if doc.nodes[expected_node].kind != SNodeKind.List { return false; }
    let h = doc.nodes[expected_node].first_child;
    if h < 0 { return false; }
    let op = snode_text(doc, h);
    let a = doc.nodes[h].next_sibling;
    if actual.kind == wtype::ValKind.Ref {
        let kind = actual.ref_val.kind;
        if op == "ref.null" { return kind == wtype::RefKind.Null; }
        if op == "ref.extern" && a < 0 { return kind != wtype::RefKind.Null && actual.ref_val.external; }
        if op == "ref.any" { return !actual.ref_val.external && (kind == wtype::RefKind.Extern || kind == wtype::RefKind.Struct || kind == wtype::RefKind.Array || kind == wtype::RefKind.I31); }
        if actual.ref_val.external && op != "ref.extern" && op != "either" { return false; }
        if op == "ref.func" && a < 0 { return kind == wtype::RefKind.Func; }
        if op == "ref.i31" { return kind == wtype::RefKind.I31; }
        if op == "ref.struct" { return kind == wtype::RefKind.Struct; }
        if op == "ref.array" { return kind == wtype::RefKind.Array; }
        if op == "ref.eq" { return kind == wtype::RefKind.I31 || kind == wtype::RefKind.Struct || kind == wtype::RefKind.Array; }
    }
    if op == "either" {
        var alt = a;
        while alt >= 0 {
            if wast_val_matches(s, doc, alt, actual) { return true; }
            alt = doc.nodes[alt].next_sibling;
        }
        return false;
    }
    if op == "v128.const" {
        if actual.kind != wtype::ValKind.V128 { return false; }
        let v, next, ok = vector_literal(doc, a, true);
        return ok && next < 0 && (actual.lo & v.mask_lo) == v.lo && (actual.hi & v.mask_hi) == v.hi;
    }
    if a >= 0 {
        let s = snode_text(doc, a);
        if s == "nan:canonical" || s == "nan:arithmetic" {
            return ((op == "f32.const" && actual.kind == wtype::ValKind.F32)
                || (op == "f64.const" && actual.kind == wtype::ValKind.F64))
                && nan_matches(actual, s == "nan:canonical");
        }
    }
    let exp, ok = parse_wast_const(doc, expected_node);
    if !ok { return false; }
    if exp.kind != actual.kind { return false; }
    if exp.kind == wtype::ValKind.Ref && exp.ref_val.kind == wtype::RefKind.Extern {
        let id, found, err = wrt::extern_identity(s, actual);
        return wtype::err_is_ok(err) && found && id == exp.ref_val.idx && exp.ref_val.external == actual.ref_val.external;
    }
    return exp.lo == actual.lo && exp.hi == actual.hi && exp.ref_val.kind == actual.ref_val.kind
        && exp.ref_val.idx == actual.ref_val.idx && exp.ref_val.gen == actual.ref_val.gen
        && exp.ref_val.external == actual.ref_val.external;
}

fn trap_category(msg: const u8[:]) -> const u8[:] {
    if find(msg, "unreachable") >= 0 { return "unreachable"; }
    if find(msg, "divide by zero") >= 0 { return "division"; }
    if find(msg, "integer overflow") >= 0 { return "overflow"; }
    if find(msg, "conversion") >= 0 { return "conversion"; }
    if find(msg, "shared memory") >= 0 && find(msg, "out of bounds") < 0 { return "shared"; }
    if find(msg, "unaligned") >= 0 { return "unaligned"; }
    if find(msg, "indirect call type") >= 0 || find(msg, "call_ref type") >= 0 || msg == "indirect call" { return "indirect"; }
    if find(msg, "uninitialized") >= 0 || find(msg, "null indirect") >= 0 { return "uninitialized"; }
    if find(msg, "undefined element") >= 0 || msg == "undefined" || find(msg, "table out of bounds") >= 0 || find(msg, "out of bounds table") >= 0 { return "table"; }
    if find(msg, "out of bounds array") >= 0 || msg == "array out of bounds" { return "array"; }
    if find(msg, "out of bounds") >= 0 || find(msg, "address overflow") >= 0 { return "memory"; }
    if find(msg, "null") >= 0 { return "null"; }
    if find(msg, "cast") >= 0 { return "cast"; }
    return msg;
}

fn trap_matches(err: const wtype::Error&, message: const u8[:]) -> bool {
    if err.kind != wtype::ErrorKind.Trap { return false; }
    let category = if err.array_bounds { "array" } else { trap_category(err.msg) };
    return category == trap_category(message);
}

fn run_wast_invoke(
    doc: const SExprDoc&,
    eng: wrt::Engine&,
    s: wrt::Store&,
    inv_node: i64,
    sc: Script&,
    prints: SpectestPrints&? = null,
) -> wrt::RunOutcome {
    if sc.workers[s.scope].stack.frame_count > 0 {
        restore_worker(sc, s);
        s.quantum = 2048;
        let result = wrt::run_active_frames(eng, s, 0, 0, 0, 0) { hk, hid => wrt::stack_result(spectest_dispatch(s, hk, hid, prints)) };
        s.quantum = 0;
        return result;
    }
    if !snode_head_atom(doc, inv_node, "invoke") && !snode_head_atom(doc, inv_node, "get") {
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Host, "unsupported action"), .. };
    }
    var a = snode_child(doc, inv_node, 1);
    var target_inst = sc.workers[s.scope].last_inst;
    if a >= 0 && doc.nodes[a].kind == SNodeKind.Atom && starts_with(snode_text(doc, a), "$") {
        target_inst = lookup_binding(doc, sc, s.scope, a, false);
        a = doc.nodes[a].next_sibling;
    }
    if target_inst < 0 {
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Link, "unknown script module"), .. };
    }
    if a < 0 {
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Host, "invalid invoke target"), .. };
    }
    let exp_name = snode_text(doc, a);
    a = doc.nodes[a].next_sibling;
    var args: wtype::Value[>..] = [];
    while a >= 0 {
        let v, ok = parse_wast_const(doc, a);
        if !ok {
            return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Host, "invalid invoke argument"), .. };
        }
        if v.kind == wtype::ValKind.Ref && v.ref_val.kind == wtype::RefKind.Extern {
            var host, err = wrt::create_extern_ref(s, v.ref_val.idx);
            if !wtype::err_is_ok(err) { return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: err, .. }; }
            host.ref_val.external = v.ref_val.external;
            args.push(host);
        } else { args.push(v); }
        a = doc.nodes[a].next_sibling;
    }
    let ext, found = wrt::store_instance_export(s, target_inst, exp_name);
    if found && ext.kind == wtype::ExternalKind.Global && snode_head_atom(doc, inv_node, "get") && args.len == 0 {
        let start = s.last_results.len;
        s.last_results.push(s.globals[ext.addr].val);
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Returned, results_start: start, results_len: 1, .. };
    }
    if !found || ext.kind != wtype::ExternalKind.Func || !snode_head_atom(doc, inv_node, "invoke") {
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Link,
            if !found { "unknown export" } else if snode_head_atom(doc, inv_node, "get") { "export is not global" }
            else { "export is not function" }), .. };
    }
    if sc.workers.len > 1 { s.quantum = 2048; }
    let result = wrt::invoke_func_with_host(eng, s, ext.addr, args) { hk, hid => spectest_dispatch(s, hk, hid, prints) };
    s.quantum = 0;
    return result;
}

fn describe_result(out: u8[>..]&, v: wtype::Value) {
    match v.kind {
        I32 => { format(out, "I32(", wtype::val_as_i32(v), ")"); },
        I64 => { format(out, "I64(", wtype::val_as_i64(v), ")"); },
        F32 => { format(out, "F32(", v.lo, ")"); },
        F64 => { format(out, "F64(", v.lo, ")"); },
        V128 => {
            out.append("V128(V128([");
            for i in 16 {
                if i > 0 { out.append(", "); }
                let bits = if i < 8 { v.lo } else { v.hi };
                format(out, (bits >> ((i % 8 * 8) as u32)) & 255);
            }
            out.append("]))");
        },
        Ref => { format(out, v.ref_val.kind); },
    }
}

// Expected values preserve their pattern and lane type. Actual values
// are the Store's raw bit patterns, including the bytes of a v128.
fn describe_float(out: u8[>..]&, token: const u8[:], narrow: bool) -> bool {
    if token == "nan:canonical" { out.append("CanonicalNan"); return true; }
    if token == "nan:arithmetic" { out.append("ArithmeticNan"); return true; }
    if narrow {
        let bits, ok = parse_wat_f32_bits(token);
        if !ok { return false; }
        format(out, "Value(F32 { bits: ", bits, " })");
    } else {
        let bits, ok = parse_wat_f64_bits(token);
        if !ok { return false; }
        format(out, "Value(F64 { bits: ", bits, " })");
    }
    return true;
}

recursive fn describe_pattern(out: u8[>..]&, doc: const SExprDoc&, node: i64) -> bool {
    let head = doc.nodes[node].first_child;
    if head < 0 { return false; }
    let op = snode_text(doc, head);
    var arg = doc.nodes[head].next_sibling;
    if op == "either" {
        out.append("Either([");
        while arg >= 0 {
            if !describe_pattern(out, doc, arg) { return false; }
            arg = doc.nodes[arg].next_sibling;
            if arg >= 0 { out.append(", "); }
        }
        out.append("])");
        return true;
    }
    if arg < 0 { return false; }
    let token = snode_text(doc, arg);
    if op == "f32.const" || op == "f64.const" {
        let narrow = op == "f32.const";
        out.append(if narrow { "F32(" } else { "F64(" });
        if !describe_float(out, token, narrow) { return false; }
        out.push(')');
        return true;
    }
    if op == "v128.const" {
        let _, next, valid = vector_literal(doc, arg, true);
        if !valid || next >= 0 { return false; }
        let width = if token == "i8x16" { 8 } else if token == "i16x8" { 16 }
            else if token == "f32x4" || token == "i32x4" { 32 } else { 64 };
        format(out, "V128(", if token[0] == 'f' { "F" } else { "I" }, token[1..], "([");
        arg = doc.nodes[arg].next_sibling;
        while arg >= 0 {
            let lane = snode_text(doc, arg);
            if token[0] == 'f' {
                if !describe_float(out, lane, width == 32) { return false; }
            } else {
                let value, ok = parse_wat_int(lane, width);
                if !ok { return false; }
                let shift = (64 - width) as u32;
                format(out, ((value as! u64 << shift) as! i64) >> shift);
            }
            arg = doc.nodes[arg].next_sibling;
            if arg >= 0 { out.append(", "); }
        }
        out.append("]))");
        return true;
    }
    let want, ok = parse_wast_const(doc, node);
    if ok { describe_result(out, want); }
    return ok;
}

fn compatibility_note(res: WastResult&, notes: u8[>..]&, hash: const u8[:], offset: i64, reason: const u8[:]) {
    res.compatibility += 1;
    if notes.len > 0 { notes.push(','); }
    json::format_string(notes, str("source ", hash, " byte ", offset, ": ", reason));
}

fn run_wast_script(src: const u8[:], cfg: wtype::Config, legacy: bool, report: u8[>..]&, notes: u8[>..]&, watchdog_ms: i64 = WORKER_WATCHDOG_MS,
                   prints: SpectestPrints&? = null) -> WastResult {
    var ends: i64[>..] = [];
    return run_wast_script_logged(src, cfg, legacy, report, notes, ends, watchdog_ms, true, prints);
}

fn run_wast_script_logged(src: const u8[:], cfg: wtype::Config, legacy: bool, report: u8[>..]&,
                          notes: u8[>..]&, ends: i64[>..]&, watchdog_ms: i64 = WORKER_WATCHDOG_MS,
                          positional: bool = false, prints: SpectestPrints&? = null,
                          events: ScriptEvents&? = null) -> WastResult {
    var res = WastResult {};
    var source = WatSource { bytes: src, .. };
    let initial_notes = notes.len;
    let initial_report = report.len;
    fn parse_failure(reason: const u8[:]) -> WastResult {
        // The reference parses a whole file before evaluating assertions.
        // Discard any earlier entries for this file on a late syntax error.
        notes.resize(initial_notes, 0);
        report.resize(initial_report, 0);
        ends.clear();
        format(report, reason, "\n");
        return WastResult { text_errors: 1, failed: 1, .. };
    }
    fn syntax_at(pos: i64, message: const u8[:]) -> WastResult {
        var reason: u8[>..] = [];
        let _ = text_error(src, pos, message, reason);
        return parse_failure(reason);
    }
    var doc = SExprDoc { legacy_segments: legacy, .. };
    let pok, perr = sexpr_parse(src, doc);
    if !pok { return parse_failure(perr); }

    var module_pool = wdec::Module {};
    var eng = wrt::Engine { pool: module_pool, .. };
    let _ = wrt::engine_init(eng, cfg);
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let spec_err = register_spectest(eng, s, cfg.features.memory64);
    if !wtype::err_is_ok(spec_err) {
        format(report, "FAIL spectest: ", spec_err.msg, "\n");
        res.failed += 1;
        return res;
    }
    wrap_inline_module(doc);
    if events {
        if events.coverage { wrt::clear_opcode_coverage(s); }
        else if events.counters { wrt::reset_performance_counters(s); }
    }
    // Count successful adapter compilations even if instantiation fails.
    // Validation-only assertions and assert_unlinkable bypass the adapter.
    var compiled_modules: u64 = 0;
    if doc.roots.len == 0 {
        if events { merge_events(events, s, 0); }
        return res;
    }
    for i in 1..doc.roots.len { doc.nodes[doc.roots[i - 1]].next_sibling = doc.roots[i]; }
    var sc = Script { watchdog_ms: watchdog_ms, .. };
    sc.workers.push(Worker { next: doc.roots[0], .. });
    s.waiters.push(wrt::AtomicWaiter {});

    fn describe_error(e: wtype::Error) {
        wtype::format_error(report, e);
        if e.kind == wtype::ErrorKind.Trap && e.frames.len == 0 { wrt::format_backtrace(eng, s, report); }
    }

    // A module is also a valid action in assert_return and assert_trap.
    // Replace the current instance only after successful instantiation.
    var action_error: u8[>..] = [];
    fn execute(act: i64) -> wrt::RunOutcome {
        if !snode_head_atom(doc, act, "module") && !snode_head_atom(doc, act, "component") {
            return run_wast_invoke(doc, eng, s, act, sc, prints);
        }
        var bytes: u8[>..] = [];
        let encoded, reason = encode_wat_module_node(doc, act, bytes, source);
        if !encoded {
            if source.syntax_error { action_error.append(reason); }
            return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Decode, reason), .. };
        }
        let mid, ec = wrt::engine_compile_module(eng, bytes);
        if !wtype::err_is_ok(ec) { return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: ec, .. }; }
        compiled_modules += 1;
        let iid, ei = wrt::instantiate_module_with_host(eng, s, mid) { hk, hid => spectest_dispatch(s, hk, hid, prints) };
        if !wtype::err_is_ok(ei) { return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: ei, .. }; }
        sc.workers[s.scope].last_inst = iid;
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Returned, .. };
    }

    var hash: u8[>..] = [];
    if legacy || cfg.features.stack_switching { script_sha256(src, hash); }
    while true {
        // Preserve newlines inside source excerpts and Wasm backtraces.
        if report.len > initial_report && (ends.len == 0 || ends[ends.len - 1] != report.len) {
            ends.push(report.len);
        }
        let root = select_worker(sc, s);
        if root == -1 { break; }
        if root == -3 {
            let name = snode_text(doc, sc.workers[s.scope].name);
            format(report, "worker ", name[1..], " watchdog timeout after ", watchdog_ms, " ms; cancelled and joined\n");
            res.failed += 1;
            continue;
        }
        if root < 0 {
            format(report, "FAIL deadlock waiting for worker notification\n");
            res.failed += 1;
            break;
        }
        let scope = s.scope;
        sc.workers[scope].next = doc.nodes[root].next_sibling;
        if snode_head_atom(doc, root, "thread") {
            if !spawn_worker(doc, sc, s, root) {
                format(report, "FAIL line ", doc.nodes[root].line, ": invalid worker or shared module\n");
                res.failed += 1;
                continue;
            }
            res.workers += 1;
            s.scope = sc.workers.len - 1;
            let worker_err = register_spectest(eng, s, cfg.features.memory64);
            if !wtype::err_is_ok(worker_err) {
                format(report, "FAIL spectest: ", worker_err.msg, "\n");
                res.failed += 1;
                return res;
            }
            // Match the reference timer boundary. Preparing the child host
            // is setup work and must not consume the script watchdog.
            sc.workers[s.scope].deadline = clock_ns() + sc.watchdog_ms * 1000000;
            s.scope = scope;
            // All workers, including the parent, must yield even in an infinite loop.
            if !s.limits.has_fuel {
                s.limits.has_fuel = true;
                s.limits.fuel = 10000000;
            }
            res.setup += 1;
            continue;
        }
        if snode_head_atom(doc, root, "wait") {
            let name = snode_child(doc, root, 1);
            let child = if name < 0 { -1 } else { script_child(doc, sc, scope, name) };
            if child < 0 || snode_child_count(doc, root) != 2 {
                format(report, "FAIL line ", doc.nodes[root].line, ": unknown worker\n");
                res.failed += 1;
            } else {
                sc.workers[child].joined = true;
                sc.workers[scope].joining = child;
                res.setup += 1;
            }
            continue;
        }
        let head = doc.nodes[root].first_child;
        if doc.nodes[root].kind != SNodeKind.List { return syntax_at(doc.nodes[root].source_offset, "expected `(`"); }
        if head < 0 { return syntax_at(doc.nodes[root].close_offset, "expected valid module field"); }
        let directive = snode_text(doc, head);
        let module = directive == "module" || directive == "component";
        let first_arg = doc.nodes[head].next_sibling;
        var offset = doc.nodes[head].source_offset;
        if module && first_arg >= 0 && snode_is_atom(doc, first_arg, "quote") {
            offset = doc.nodes[first_arg].source_offset;
        }
        let exceptional = directive == "assert_exception" || directive == "assert_suspension";
        let custom = directive == "assert_invalid_custom" || directive == "assert_malformed_custom";
        let requires_message = directive == "assert_trap" || directive == "assert_exhaustion" ||
            directive == "assert_invalid" || directive == "assert_malformed" || directive == "assert_unlinkable" ||
            directive == "assert_suspension" || custom;
        // Legacy NaN directives are recognized by spelling in any script.
        // Only historical segment and feature rules depend on the suite path.
        let canonical_nan = directive == "assert_return_canonical_nan";
        let nan_assertion = canonical_nan || directive == "assert_return_arithmetic_nan";
        var action = root;
        if requires_message || exceptional || nan_assertion || directive == "assert_return" {
            action = first_arg;
            if action < 0 || doc.nodes[action].kind != SNodeKind.List {
                return syntax_at(token_offset(doc, root, action), "expected `(`");
            }
        }
        if nan_assertion && doc.nodes[action].next_sibling >= 0 {
            return syntax_at(doc.nodes[doc.nodes[action].next_sibling].source_offset, "expected `)`");
        }
        if requires_message || directive == "register" {
            let msg = if directive == "register" { first_arg } else { doc.nodes[action].next_sibling };
            if msg < 0 || doc.nodes[msg].kind != SNodeKind.Str {
                return syntax_at(token_offset(doc, root, msg), "expected a string");
            }
        }
        if action >= 0 && (snode_head_atom(doc, action, "invoke") || snode_head_atom(doc, action, "get")) {
            var name = snode_child(doc, action, 1);
            if name >= 0 && doc.nodes[name].kind == SNodeKind.Atom && starts_with(snode_text(doc, name), "$") {
                name = doc.nodes[name].next_sibling;
            }
            if name < 0 || doc.nodes[name].kind != SNodeKind.Str {
                return syntax_at(token_offset(doc, action, name), "expected a string");
            }
        }
        let expectation = current_expectation(hash, offset, legacy, cfg.features.stack_switching);
        // Count each action once, even when interrupted by a worker yield.
        if sc.workers[scope].stack.frame_count == 0 && !module && directive != "register" {
            res.selected += 1;
        }
        if custom || (exceptional && !snode_head_atom(doc, action, "invoke")) {
            format(report, "byte ", offset, ": unsupported: selected script directive\n");
            res.unsupported += 1;
        } else if expectation == Expectation.TableWrite || expectation == Expectation.MemoryWrite {
            let act = snode_child(doc, root, 1);
            let out = run_wast_invoke(doc, eng, s, act, sc, prints);
            if out.kind == wrt::OutcomeKind.Paused { park_worker(sc, s, root); continue; }
            let expected: u32 = if expectation == Expectation.TableWrite { 0 } else { 97 };
            if out.kind == wrt::OutcomeKind.Returned && out.results_len == 1
                && s.last_results[out.results_start].kind == wtype::ValKind.I32
                && wtype::val_as_u32(s.last_results[out.results_start]) == expected {
                compatibility_note(res, notes, hash, offset, str("current instantiation preserves earlier segment writes; expected successful return ", expected));
                res.passed += 1;
            } else {
                format(report, "FAIL line ", doc.nodes[root].line, ": segment side effect mismatch\n");
                res.failed += 1;
            }
        } else if module {
            let c1 = snode_child(doc, root, 1);
            let definition = c1 >= 0 && snode_is_atom(doc, c1, "definition");
            let instance = c1 >= 0 && snode_is_atom(doc, c1, "instance");
            let first = if definition || instance { doc.nodes[c1].next_sibling } else { c1 };
            var mname_node: i64 = -1;
            if first >= 0 && doc.nodes[first].kind == SNodeKind.Atom && starts_with(snode_text(doc, first), "$") {
                mname_node = first;
            }
            var mid: i64 = -1;
            if instance {
                let key = if mname_node >= 0 { doc.nodes[mname_node].next_sibling } else { first };
                if key < 0 {
                    mid = sc.workers[scope].last_definition;
                } else if doc.nodes[key].next_sibling < 0 {
                    mid = lookup_binding(doc, sc, scope, key, true);
                }
                if mid < 0 {
                    format(report, "byte ", offset, ": Link: unknown module definition\n");
                    res.failed += 1;
                    continue;
                }
            } else {
                var wasm: u8[>..] = [];
                let eok, eerr = encode_wat_module_node(doc, root, wasm, source);
                if !eok {
                    if source.syntax_error { return parse_failure(eerr); }
                    format(report, "byte ", offset, ": ", eerr, "\n");
                    res.failed += 1;
                    continue;
                }
                let compiled, ec = wrt::engine_compile_module(eng, wasm);
                if !wtype::err_is_ok(ec) {
                    if positional { format(report, "FAIL line ", doc.nodes[root].line, ": compile module: "); }
                    else { format(report, "byte ", offset, ": "); }
                    describe_error(ec);
                    report.push('\n');
                    res.failed += 1;
                    continue;
                }
                compiled_modules += 1;
                mid = compiled.index;
                if definition {
                    sc.workers[scope].last_definition = mid;
                    if mname_node >= 0 {
                        sc.bindings.push(ScriptBinding { scope: scope, name: mname_node, id: mid, definition: true });
                    }
                    res.setup += 1;
                    continue;
                }
            }
            let iid, ei = wrt::instantiate_module_with_host(eng, s, mid) { hk, hid => spectest_dispatch(s, hk, hid, prints) };
            if !wtype::err_is_ok(ei) {
                format(report, "byte ", offset, ": ");
                describe_error(ei);
                report.push('\n');
                res.failed += 1;
                continue;
            }
            sc.workers[scope].last_inst = iid;
            if mname_node >= 0 {
                sc.bindings.push(ScriptBinding { scope: scope, name: mname_node, id: iid, .. });
            }
            res.setup += 1;
        } else if snode_head_atom(doc, root, "register") {
            let n1 = snode_child(doc, root, 1);
            let name = snode_child(doc, root, 2);
            let id = if name < 0 { sc.workers[scope].last_inst } else { lookup_binding(doc, sc, scope, name, false) };
            if n1 >= 0 && id >= 0 {
                wrt::store_register_instance(s, id, snode_text(doc, n1));
                res.setup += 1;
            } else {
                format(report, "byte ", offset, ": Link: unknown script module\n");
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "invoke") {
            let out = run_wast_invoke(doc, eng, s, root, sc, prints);
            if out.kind == wrt::OutcomeKind.Paused { park_worker(sc, s, root); continue; }
            if out.kind == wrt::OutcomeKind.Returned { res.passed += 1; }
            else {
                format(report, "byte ", offset, ": ");
                describe_error(out.err);
                report.push('\n');
                res.failed += 1;
            }
        } else if directive == "assert_return" || nan_assertion {
            let out = execute(action);
            if source.syntax_error { return parse_failure(action_error); }
            if out.kind == wrt::OutcomeKind.Paused { park_worker(sc, s, root); continue; }
            if out.kind != wrt::OutcomeKind.Returned {
                format(report, "byte ", offset, ": ");
                describe_error(out.err);
                report.push('\n');
                res.failed += 1;
                continue;
            }
            var exp_n = doc.nodes[action].next_sibling;
            var ri: i64 = 0;
            var all_ok = true;
            if nan_assertion {
                all_ok = out.results_len == 1 && nan_matches(s.last_results[out.results_start], canonical_nan);
                ri = 1;
            }
            while exp_n >= 0 {
                if ri >= out.results_len || !wast_val_matches(s, doc, exp_n, s.last_results[out.results_start + ri]) {
                    all_ok = false;
                    break;
                }
                ri += 1;
                exp_n = doc.nodes[exp_n].next_sibling;
            }
            if all_ok && ri == out.results_len {
                res.passed += 1;
            } else {
                format(report, "byte ", offset, ": ");
                let arity = if nan_assertion { 1 } else { snode_child_count(doc, root) - 2 };
                if arity != out.results_len {
                    report.append("result arity mismatch");
                } else if nan_assertion {
                    let pattern = if canonical_nan { "CanonicalNan" } else { "ArithmeticNan" };
                    report.append("result mismatch: ");
                    describe_result(report, s.last_results[out.results_start]);
                    format(report, " versus Either([F32(", pattern, "), F64(", pattern, ")])");
                } else {
                    report.append("result mismatch");
                    if exp_n >= 0 && ri < out.results_len {
                        var pattern: u8[>..] = [];
                        if describe_pattern(pattern, doc, exp_n) {
                            report.append(": ");
                            describe_result(report, s.last_results[out.results_start + ri]);
                            report.append(" versus ");
                            report.append(pattern);
                        }
                    }
                }
                report.push('\n');
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "assert_trap") || snode_head_atom(doc, root, "assert_exhaustion") {
            let expected = snode_text(doc, doc.nodes[action].next_sibling);
            let out = execute(action);
            if source.syntax_error { return parse_failure(action_error); }
            if out.kind == wrt::OutcomeKind.Paused { park_worker(sc, s, root); continue; }
            let exhaustion = directive == "assert_exhaustion";
            let matches = if exhaustion { out.err.kind == wtype::ErrorKind.ResourceLimit } else { trap_matches(out.err, expected) };
            if out.kind == wrt::OutcomeKind.Error && matches {
                res.passed += 1;
            } else {
                format(report, "byte ", offset, ": expected ");
                if exhaustion { report.append("ResourceLimit"); }
                else { report.append("trap "); json::format_string(report, expected); }
                if out.kind == wrt::OutcomeKind.Error {
                    report.append(", got ");
                    describe_error(out.err);
                } else { report.append(", succeeded"); }
                report.push('\n');
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "assert_invalid") || snode_head_atom(doc, root, "assert_malformed") {
            let mod_n = action;
            var wasm: u8[>..] = [];
            let eok, reason = encode_wat_module_node(doc, mod_n, wasm, source);
            if source.syntax_error { return parse_failure(reason); }
            // Invalid modules must survive encoding and decoding. Otherwise
            // missing text support would look like successful validation tests.
            let malformed = snode_head_atom(doc, root, "assert_malformed");
            var rejected = wtype::err_ok();
            var matched = malformed && !eok && expectation == Expectation.Original;
            if eok {
                let _, ec = wrt::engine_compile_module(eng, wasm);
                rejected = ec;
                if expectation == Expectation.Compile { matched = wtype::err_is_ok(ec); }
                else if expectation == Expectation.Validation { matched = ec.kind == wtype::ErrorKind.Validation; }
                else if malformed { matched = ec.kind == wtype::ErrorKind.Decode; }
                else if legacy && ec.kind == wtype::ErrorKind.DisabledFeature {
                    matched = true;
                    compatibility_note(res, notes, hash, offset, "historical invalid syntax rejected by explicit MVP DisabledFeature policy");
                } else { matched = ec.kind == wtype::ErrorKind.Validation; }
            }
            if matched {
                if expectation == Expectation.Validation {
                    compatibility_note(res, notes, hash, offset, "historical reserved-byte Decode expectation revised to current index Validation rule");
                } else if expectation == Expectation.Compile {
                    compatibility_note(res, notes, hash, offset, if legacy {
                        "historical rejection expectation revised to successful compilation under current padded-u32 / unreachable-stack rules"
                    } else {
                        "stack-switching proposal Explainer control tags extend exception tags with result types; current expected successful compilation"
                    });
                }
                res.passed += 1;
            }
            else {
                if !eok && !malformed {
                    format(report, "byte ", offset, ": invalid assertion failed text encoding: ", reason, "\n");
                    res.failed += 1;
                    continue;
                }
                format(report, "byte ", offset, ": expected ", if malformed { "Decode" } else { "Validation" });
                if !eok { report.append(", text encoding failed"); }
                else if wtype::err_is_ok(rejected) { report.append(", succeeded"); }
                else {
                    report.append(", got ");
                    wtype::format_error(report, rejected);
                }
                report.push('\n');
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "assert_unlinkable") {
            let mod_n = action;
            var wasm: u8[>..] = [];
            let eok, reason = encode_wat_module_node(doc, mod_n, wasm, source);
            if source.syntax_error { return parse_failure(reason); }
            if !eok {
                format(report, "byte ", offset, ": ", reason, "\n");
                res.failed += 1;
                continue;
            }
            let mid, ec = wrt::engine_compile_module(eng, wasm);
            if !wtype::err_is_ok(ec) {
                format(report, "byte ", offset, ": ");
                describe_error(ec);
                report.push('\n');
                res.failed += 1;
                continue;
            }
            let _, ei = wrt::instantiate_module_with_host(eng, s, mid) { hk, hid => spectest_dispatch(s, hk, hid, prints) };
            let msg = snode_text(doc, doc.nodes[mod_n].next_sibling);
            var unlinkable = ei.kind == wtype::ErrorKind.Link;
            if legacy && (msg == "data segment does not fit" || msg == "elements segment does not fit") {
                unlinkable = trap_matches(ei, if msg == "data segment does not fit" { "out of bounds memory access" } else { "out of bounds table access" });
                if unlinkable { compatibility_note(res, notes, hash, offset, "historical segment failure Link expectation revised to current trapping instantiation"); }
            }
            if unlinkable { res.passed += 1; }
            else {
                format(report, "byte ", offset, ": expected Link");
                if wtype::err_is_ok(ei) { report.append(", succeeded"); }
                else { report.append(", got "); describe_error(ei); }
                report.push('\n');
                res.failed += 1;
            }
        } else if exceptional {
            let act = action;
            let out = run_wast_invoke(doc, eng, s, act, sc, prints);
            if out.kind == wrt::OutcomeKind.Paused { park_worker(sc, s, root); continue; }
            let kind = if snode_head_atom(doc, root, "assert_exception") { wrt::OutcomeKind.Exception } else { wrt::OutcomeKind.Suspended };
            if out.kind == kind { res.passed += 1; }
            else {
                format(report, "byte ", offset, ": ");
                if out.kind == wrt::OutcomeKind.Error { describe_error(out.err); }
                else if kind == wrt::OutcomeKind.Exception { report.append("expected guest exception"); }
                else { report.append("expected guest suspension"); }
                report.push('\n');
                res.failed += 1;
            }
        } else if positional {
            // Positional runs inventory unsupported directives alongside failures.
            format(report, "FAIL line ", doc.nodes[root].line, ": unsupported script directive\n");
            res.unsupported += 1;
        } else {
            if root == doc.roots[0] && !starts_with(directive, "assert_") { return syntax_at(offset, "expected valid module field"); }
            return syntax_at(offset, "unexpected token, expected one of: `module`, `component`, `assert_malformed`, `assert_malformed_custom`, `assert_invalid`, `assert_invalid_custom`, `register`, `invoke`, `assert_trap`, `assert_return`, `assert_exhaustion`, `assert_unlinkable`, `assert_exception`, `assert_suspension`, `thread`, `wait`");
        }
    }
    // Commit once per parsed file. Late syntax errors return before this
    // point, so they cannot publish events from earlier directives.
    if events { merge_events(events, s, compiled_modules); }
    return res;
}
