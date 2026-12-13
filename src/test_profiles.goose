// Port of wtime-runtime/tests/feature_profiles.rs (t162 cases 01–28).
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;

fn disabled(name: const u8[:]) -> wtype::FeatureSet {
    var p = wtype::features_all_phase3_core();
    if name == "mutable_globals" { p.mutable_globals = false; }
    else if name == "saturating_float_to_int" { p.saturating_float_to_int = false; }
    else if name == "sign_extension" { p.sign_extension = false; }
    else if name == "multi_value" { p.multi_value = false; }
    else if name == "reference_types" || name == "function_references" {
        if name == "reference_types" { p.reference_types = false; }
        p.function_references = false;
        p.gc = false;
        p.custom_descriptors = false;
        p.stack_switching = false;
    }
    else if name == "bulk_memory" { p.bulk_memory = false; }
    else if name == "simd" { p.simd128 = false; p.relaxed_simd = false; }
    else if name == "tail_call" { p.tail_call = false; }
    else if name == "extended_const" { p.extended_const = false; }
    else if name == "gc" { p.gc = false; p.custom_descriptors = false; }
    else if name == "multi_memory" { p.multi_memory = false; }
    else if name == "relaxed_simd" { p.relaxed_simd = false; }
    else if name == "exception_handling" { p.exception_handling = false; p.stack_switching = false; }
    else if name == "memory64" { p.memory64 = false; }
    else if name == "threads" { p.threads = false; }
    else if name == "compact_imports" { p.compact_imports = false; }
    else if name == "wide_arithmetic" { p.wide_arithmetic = false; }
    else if name == "stack_switching" { p.stack_switching = false; }
    else if name == "custom_page_sizes" { p.custom_page_sizes = false; }
    else if name == "custom_descriptors" { p.custom_descriptors = false; }
    else if name == "branch_hinting" { p.branch_hinting = false; }
    else { print("unknown feature ", name); exit(2); }
    return p;
}

fn increment(s: wrt::Store&, kind: u32, id: u32) -> wtype::Error {
    if kind != 1 || id != 2 || s.stack.len < 1 || s.stack[s.stack.len - 1].kind != wtype::ValKind.I32 {
        return wtype::err_new(wtype::ErrorKind.Host, "unexpected host call");
    }
    let n = wtype::val_as_i32(s.stack.pop());
    s.stack.push(wtype::val_i32(n + 1));
    return wtype::err_ok();
}

fn check(name: const u8[:], features: wtype::FeatureSet, reject: bool = false, invoke: bool = false) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let init = wrt::engine_init(eng, wtype::Config { features: features, .. });
    if name == "" {
        if init.kind != wtype::ErrorKind.DisabledFeature { print("accepted inconsistent feature set"); exit(1); }
        return;
    }
    if !wtype::err_is_ok(init) { print("unexpected engine error ", init.msg); exit(1); }
    var path: u8[>..] = [];
    format(path, "tests/fixtures/feature_profiles/", name, ".wasm");
    var bytes: u8[>..] = [];
    if !read_file(path, bytes) { print("missing fixture ", path); exit(2); }
    let mid, err = wrt::engine_compile_single(eng, bytes);
    let expected = if reject { wtype::ErrorKind.DisabledFeature } else { wtype::ErrorKind.None };
    if err.kind != expected {
        print(name, " expected ", expected, " got ", err.kind, " ", err.msg);
        exit(1);
    }
    if !invoke { return; }
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    if name == "baseline_host" {
        let sig: wtype::ValType[1] = [wtype::vt_i32()];
        let host = wrt::store_add_host_func(eng, s, "m", "f", 1, 2, sig, sig);
        if !wtype::err_is_ok(host) { print(name, " host error ", host.msg); exit(1); }
    }
    let inst, ei = wrt::instantiate_module(eng, s, mid);
    if !wtype::err_is_ok(ei) { print(name, " link error ", ei.msg); exit(1); }
    let f, found = wrt::store_instance_export(s, inst, "run");
    if !found || f.kind != wtype::ExternalKind.Func { print(name, " missing run"); exit(1); }
    let empty: wtype::Value[>..] = [];
    let out = wrt::invoke_func_with_host(eng, s, f.addr, empty) { k, id => increment(s, k, id) };
    if out.kind != wrt::OutcomeKind.Returned || out.results_len != 1 || s.last_results[out.results_start] != wtype::val_i32(7) {
        print(name, " expected i32 7, got ", out.kind, " ", out.err.msg);
        exit(1);
    }
}

fn gate(name: const u8[:], feature: const u8[:] = "") {
    let p = disabled(if feature.len == 0 { name } else { feature });
    check(name, wtype::features_all_phase3_core());
    check(name, p, true);
    check("baseline_host", p);
}

fn main() {
    gate("custom_descriptors");
    gate("custom_page_sizes");
    gate("custom_descriptors_type", "custom_descriptors");
    gate("stack_switching");
    gate("mutable_globals");
    gate("saturating_float_to_int");
    gate("sign_extension");
    gate("multi_value");
    gate("reference_types");
    gate("bulk_memory");
    gate("simd");
    gate("tail_call");
    gate("extended_const");
    gate("function_references");
    gate("gc");
    gate("multi_memory");
    gate("relaxed_simd");
    gate("exception_handling");
    gate("memory64");
    gate("threads");
    gate("compact_imports");
    gate("wide_arithmetic");
    gate("gc_initializer", "gc");
    gate("function_reference_initializer", "function_references");
    gate("bulk_memory_passive", "bulk_memory");
    gate("atomic_opcode", "threads");
    gate("simd_opcode", "simd");
    gate("memory64_table", "memory64");

    let stable = wtype::features_stable_core();
    let all = wtype::features_all_phase3_core();
    check("threads", stable, true);
    check("compact_imports", stable, true);
    check("wide_arithmetic", stable, true);
    check("stack_switching", stable, true);
    check("custom_page_sizes", stable, true);
    check("custom_descriptors", stable, true);
    check("custom_descriptors_type", stable, true);
    check("simd", stable);
    check("gc", stable);
    check("", wtype::FeatureSet { reference_types: false, .. });
    check("", wtype::FeatureSet { function_references: false, .. });
    check("", wtype::FeatureSet { gc: false, .. });
    check("", wtype::FeatureSet { simd128: false, .. });
    check("", wtype::FeatureSet { exception_handling: false, .. });
    check("baseline_host", wtype::features_mvp(), false, true);
    check("baseline_host", stable, false, true);
    check("baseline_host", all, false, true);
    check("baseline_host", disabled("simd"), false, true);
    check("baseline_host", disabled("gc"), false, true);
    check("branch_hinting", disabled("branch_hinting"));
    check("branch_hinting", all);
    gate("mutable_global_import", "mutable_globals");
    gate("custom_exact_heap", "custom_descriptors");
    gate("multi_value_block", "multi_value");
    gate("custom_default_page_syntax", "custom_page_sizes");
    gate("typed_call_indirect", "function_references");
    check("typed_call_indirect", stable, false, true);
}
