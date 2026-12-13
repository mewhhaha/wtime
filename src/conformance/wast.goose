namespace wconf;

import std;
import decode.module;
import binary;
import types.error;
import types.features;
import types.types;
import runtime.store;
import runtime.exec;
import conformance.sexpr;
import conformance.wat;

// Spectest host module setup
fn register_spectest(s: wrt::Store&) {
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

    let _ = wrt::store_add_host_func(s, "spectest", "print", wrt::HOST_SPECTEST, 0, p0, r0);
    let _ = wrt::store_add_host_func(s, "spectest", "print_i32", wrt::HOST_SPECTEST, 1, p_i32, r0);
    let _ = wrt::store_add_host_func(s, "spectest", "print_i64", wrt::HOST_SPECTEST, 2, p_i64, r0);
    let _ = wrt::store_add_host_func(s, "spectest", "print_f32", wrt::HOST_SPECTEST, 3, p_f32, r0);
    let _ = wrt::store_add_host_func(s, "spectest", "print_f64", wrt::HOST_SPECTEST, 4, p_f64, r0);
    let _ = wrt::store_add_host_func(s, "spectest", "print_i32_f32", wrt::HOST_SPECTEST, 5, p_if, r0);
    let _ = wrt::store_add_host_func(s, "spectest", "print_f64_f64", wrt::HOST_SPECTEST, 6, p_ff, r0);

    let g0 = s.globals.len as u32;
    s.globals.push(wrt::GlobalInst { ty: wtype::GlobalType { value: i32_t, mutable: false }, val: wtype::val_i32(666) });
    wrt::store_define_link(s, "spectest", "global_i32", wrt::ExternVal { kind: wtype::ExternalKind.Global, addr: g0 });
    let g1 = s.globals.len as u32;
    s.globals.push(wrt::GlobalInst { ty: wtype::GlobalType { value: i64_t, mutable: false }, val: wtype::val_i64(666) });
    wrt::store_define_link(s, "spectest", "global_i64", wrt::ExternVal { kind: wtype::ExternalKind.Global, addr: g1 });
    let g2 = s.globals.len as u32;
    s.globals.push(wrt::GlobalInst { ty: wtype::GlobalType { value: f32_t, mutable: false }, val: wtype::val_f32_bits(binary::bits_of_f32(666.6)) });
    wrt::store_define_link(s, "spectest", "global_f32", wrt::ExternVal { kind: wtype::ExternalKind.Global, addr: g2 });
    let g3 = s.globals.len as u32;
    s.globals.push(wrt::GlobalInst { ty: wtype::GlobalType { value: f64_t, mutable: false }, val: wtype::val_f64_bits(binary::bits_of_f64(666.6)) });
    wrt::store_define_link(s, "spectest", "global_f64", wrt::ExternVal { kind: wtype::ExternalKind.Global, addr: g3 });

    let tt = wtype::TableType { limits: wtype::Limits { min: 10, has_max: true, max: 20 }, index_type: wtype::IndexType.I32, element: wtype::ref_funcref() };
    let taddr, _ = wrt::table_alloc(s, tt, wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.Func)));
    wrt::store_define_link(s, "spectest", "table", wrt::ExternVal { kind: wtype::ExternalKind.Table, addr: taddr });

    let mt = wtype::MemoryType { limits: wtype::Limits { min: 1, has_max: true, max: 2 }, index_type: wtype::IndexType.I32, shared: false, page_size_log2: 16 };
    let maddr, _ = wrt::mem_alloc(s, mt);
    wrt::store_define_link(s, "spectest", "memory", wrt::ExternVal { kind: wtype::ExternalKind.Memory, addr: maddr });
}

fn spectest_dispatch(s: wrt::Store&, host_kind: u32, host_id: u32) -> wtype::Error {
    let _ = host_kind;
    if host_id == 1 || host_id == 2 || host_id == 3 || host_id == 4 { let _ = s.stack.pop(); }
    else if host_id == 5 || host_id == 6 { let _ = s.stack.pop(); let _ = s.stack.pop(); }
    return wtype::err_ok();
}

struct WastResult {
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
        let v, ok = parse_wat_i64(s);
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
    if op == "ref.null" {
        return wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.Func))), true;
    }
    return wtype::Value {}, false;
}

fn wast_val_matches(doc: const SExprDoc&, expected_node: i64, actual: wtype::Value) -> bool {
    if doc.nodes[expected_node].kind != SNodeKind.List { return false; }
    let h = doc.nodes[expected_node].first_child;
    if h < 0 { return false; }
    let op = snode_text(doc, h);
    let a = doc.nodes[h].next_sibling;
    if a >= 0 {
        let s = snode_text(doc, a);
        if op == "f32.const" && (s == "nan:canonical" || s == "nan:arithmetic" || s == "nan") {
            return actual.kind == wtype::ValKind.F32 && ((wtype::val_as_f32_bits(actual) & 0x7F800000) == 0x7F800000) && ((wtype::val_as_f32_bits(actual) & 0x007FFFFF) != 0);
        }
        if op == "f64.const" && (s == "nan:canonical" || s == "nan:arithmetic" || s == "nan") {
            return actual.kind == wtype::ValKind.F64 && ((wtype::val_as_f64_bits(actual) & 0x7FF0000000000000) == 0x7FF0000000000000) && ((wtype::val_as_f64_bits(actual) & 0x000FFFFFFFFFFFFF) != 0);
        }
    }
    let exp, ok = parse_wast_const(doc, expected_node);
    if !ok { return false; }
    if exp.kind != actual.kind { return false; }
    return exp.lo == actual.lo && exp.hi == actual.hi && exp.ref_val.kind == actual.ref_val.kind;
}

fn run_wast_invoke(
    doc: const SExprDoc&,
    eng: const wrt::Engine&,
    s: wrt::Store&,
    inv_node: i64,
    last_inst: i64,
    named_bytes: const u8[:],
    named_starts: const i64[:],
    named_lens: const i64[:],
    named_insts: const i64[:],
) -> wrt::RunOutcome {
    var a = doc.nodes[doc.nodes[inv_node].first_child].next_sibling;
    var target_inst = last_inst;
    if a >= 0 && doc.nodes[a].kind == SNodeKind.Atom && snode_text(doc, a)[0] == '$' {
        let mname = snode_text(doc, a);
        for i in named_insts.len {
            if named_bytes[named_starts[i]..named_starts[i] + named_lens[i]] == mname {
                target_inst = named_insts[i];
                break;
            }
        }
        a = doc.nodes[a].next_sibling;
    }
    if a < 0 || target_inst < 0 {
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
        args.push(v);
        a = doc.nodes[a].next_sibling;
    }
    let ext, found = wrt::store_instance_export(s, target_inst, exp_name);
    if !found || ext.kind != wtype::ExternalKind.Func {
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: wtype::err_new(wtype::ErrorKind.Link, "export not found"), .. };
    }
    return wrt::invoke_func_with_host(eng, s, ext.addr, args) { hk, hid => spectest_dispatch(s, hk, hid) };
}

fn run_wast_script(src: const u8[:], report: u8[>..]&) -> WastResult {
    var res = WastResult {};
    var doc = SExprDoc {};
    let pok, perr = sexpr_parse(src, doc);
    if !pok {
        format(report, "FAIL parse: ", perr, "\n");
        res.failed += 1;
        return res;
    }

    var module_pool = wdec::Module {};
    var eng = wrt::Engine { pool: module_pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    register_spectest(s);

    var last_inst: i64 = -1;
    var named_bytes: u8[>..] = [];
    var named_starts: i64[>..] = [];
    var named_lens: i64[>..] = [];
    var named_insts: i64[>..] = [];

    for root in doc.roots {
        if snode_head_atom(doc, root, "module") {
            var mname_node: i64 = -1;
            let c1 = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if c1 >= 0 && doc.nodes[c1].kind == SNodeKind.Atom && snode_text(doc, c1)[0] == '$' {
                mname_node = c1;
            }
            var wasm: u8[>..] = [];
            let eok, eerr = encode_wat_module_node(doc, root, wasm);
            if !eok {
                format(report, "FAIL line ", doc.nodes[root].line, ": encode module: ", eerr, "\n");
                res.failed += 1;
                continue;
            }
            let mid, ec = wrt::engine_compile_module(eng, wasm);
            if !wtype::err_is_ok(ec) {
                format(report, "FAIL line ", doc.nodes[root].line, ": compile module: ");
                wtype::format_error(report, ec);
                report.push('\n');
                res.failed += 1;
                continue;
            }
            let iid, ei = wrt::instantiate_module_with_host(eng, s, mid) { hk, hid => spectest_dispatch(s, hk, hid) };
            if !wtype::err_is_ok(ei) {
                format(report, "FAIL line ", doc.nodes[root].line, ": instantiate module: ");
                wtype::format_error(report, ei);
                report.push('\n');
                res.failed += 1;
                continue;
            }
            last_inst = iid;
            if mname_node >= 0 {
                let mname = snode_text(doc, mname_node);
                let ns = named_bytes.len; named_bytes.append(mname);
                named_starts.push(ns); named_lens.push(mname.len); named_insts.push(iid);
            }
            res.passed += 1;
        } else if snode_head_atom(doc, root, "register") {
            let n1 = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if n1 >= 0 && last_inst >= 0 {
                wrt::store_register_instance(s, last_inst, snode_text(doc, n1));
                res.passed += 1;
            }
        } else if snode_head_atom(doc, root, "invoke") {
            let out = run_wast_invoke(doc, eng, s, root, last_inst, named_bytes, named_starts, named_lens, named_insts);
            if out.kind == wrt::OutcomeKind.Returned { res.passed += 1; }
            else {
                format(report, "FAIL line ", doc.nodes[root].line, ": invoke failed\n");
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "assert_return") {
            let act = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if act < 0 { continue; }
            let out = run_wast_invoke(doc, eng, s, act, last_inst, named_bytes, named_starts, named_lens, named_insts);
            if out.kind != wrt::OutcomeKind.Returned {
                format(report, "FAIL line ", doc.nodes[root].line, ": assert_return trapped/errored: ");
                wtype::format_error(report, out.err);
                report.push('\n');
                res.failed += 1;
                continue;
            }
            var exp_n = doc.nodes[act].next_sibling;
            var ri: i64 = 0;
            var all_ok = true;
            while exp_n >= 0 {
                if ri >= out.results_len || !wast_val_matches(doc, exp_n, s.last_results[out.results_start + ri]) {
                    all_ok = false;
                    break;
                }
                ri += 1;
                exp_n = doc.nodes[exp_n].next_sibling;
            }
            if all_ok && ri == out.results_len {
                res.passed += 1;
            } else {
                format(report, "FAIL line ", doc.nodes[root].line, ": assert_return value mismatch\n");
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "assert_trap") || snode_head_atom(doc, root, "assert_exhaustion") {
            let act = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if act < 0 { continue; }
            if snode_head_atom(doc, act, "module") {
                var wasm: u8[>..] = [];
                let eok, _ = encode_wat_module_node(doc, act, wasm);
                var trapped = false;
                if eok {
                    let mid, ec = wrt::engine_compile_module(eng, wasm);
                    if wtype::err_is_ok(ec) {
                        let _, ei = wrt::instantiate_module_with_host(eng, s, mid) { hk, hid => spectest_dispatch(s, hk, hid) };
                        if ei.kind == wtype::ErrorKind.Trap { trapped = true; }
                    }
                }
                if trapped { res.passed += 1; } else {
                    format(report, "FAIL line ", doc.nodes[root].line, ": expected trap on module\n");
                    res.failed += 1;
                }
            } else {
                let out = run_wast_invoke(doc, eng, s, act, last_inst, named_bytes, named_starts, named_lens, named_insts);
                if out.kind == wrt::OutcomeKind.Error && (out.err.kind == wtype::ErrorKind.Trap || out.err.kind == wtype::ErrorKind.ResourceLimit) {
                    res.passed += 1;
                } else {
                    format(report, "FAIL line ", doc.nodes[root].line, ": expected trap\n");
                    res.failed += 1;
                }
            }
        } else if snode_head_atom(doc, root, "assert_invalid") || snode_head_atom(doc, root, "assert_malformed") {
            let mod_n = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if mod_n < 0 { continue; }
            var wasm: u8[>..] = [];
            let eok, _ = encode_wat_module_node(doc, mod_n, wasm);
            if !eok {
                res.passed += 1;
            } else {
                let _, ec = wrt::engine_compile_module(eng, wasm);
                if !wtype::err_is_ok(ec) { res.passed += 1; }
                else {
                    format(report, "FAIL line ", doc.nodes[root].line, ": expected invalid/malformed module\n");
                    res.failed += 1;
                }
            }
        } else if snode_head_atom(doc, root, "assert_unlinkable") {
            let mod_n = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if mod_n < 0 { continue; }
            var wasm: u8[>..] = [];
            let eok, _ = encode_wat_module_node(doc, mod_n, wasm);
            var unlinkable = false;
            if eok {
                let mid, ec = wrt::engine_compile_module(eng, wasm);
                if wtype::err_is_ok(ec) {
                    let _, ei = wrt::instantiate_module_with_host(eng, s, mid) { hk, hid => spectest_dispatch(s, hk, hid) };
                    if ei.kind == wtype::ErrorKind.Link { unlinkable = true; }
                }
            }
            if unlinkable { res.passed += 1; }
            else {
                format(report, "FAIL line ", doc.nodes[root].line, ": expected unlinkable\n");
                res.failed += 1;
            }
        } else if snode_head_atom(doc, root, "assert_exception") {
            let act = doc.nodes[doc.nodes[root].first_child].next_sibling;
            if act < 0 { continue; }
            let out = run_wast_invoke(doc, eng, s, act, last_inst, named_bytes, named_starts, named_lens, named_insts);
            if out.kind == wrt::OutcomeKind.Exception { res.passed += 1; }
            else {
                format(report, "FAIL line ", doc.nodes[root].line, ": expected uncaught exception\n");
                res.failed += 1;
            }
        }
    }
    return res;
}
