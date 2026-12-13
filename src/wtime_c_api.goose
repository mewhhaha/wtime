import std;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import runtime.store;
import runtime.exec;

// C99 / Wasm cdylib embedding ABI exports for wtime
// Uses scalar numeric ABI so it compiles identically to Wasm32/Wasm64, wtime-aot --cdylib, and native C.

var module_pool = wdec::Module {};
var g_engine = wrt::Engine { pool: module_pool, .. };
var g_store = wrt::Store {};
var g_initialized = false;
var g_wasm_buf: u8[>..] = [];
var g_name_buf: u8[>..] = [];

export fn wtime_abi_version() -> i32 {
    return 1;
}

export fn wtime_engine_init_default() -> i32 {
    let e = wrt::engine_init(g_engine, wtype::config_all_phase3());
    if !wtype::err_is_ok(e) { return wtype::cli_exit_code(e.kind); }
    wrt::store_init(g_store, g_engine);
    g_initialized = true;
    return 0;
}

export fn wtime_buf_clear() {
    g_wasm_buf.clear();
}

export fn wtime_buf_push(b: u32) {
    g_wasm_buf.push(b as! u8);
}

export fn wtime_buf_len() -> i64 {
    return g_wasm_buf.len;
}

export fn wtime_name_clear() {
    g_name_buf.clear();
}

export fn wtime_name_push(b: u32) {
    g_name_buf.push(b as! u8);
}

export fn wtime_module_validate() -> i32 {
    let f = wtype::features_all_phase3_core();
    let lim = wtype::limits_default();
    var m = wdec::Module {};
    let ed = wdec::decode_module(g_wasm_buf, f, lim, m);
    if !wtype::err_is_ok(ed) { return wtype::cli_exit_code(ed.kind); }
    let ev = wval::validate_module(m, f, lim);
    if !wtype::err_is_ok(ev) { return wtype::cli_exit_code(ev.kind); }
    return 0;
}

export fn wtime_module_compile() -> i64 {
    if !g_initialized { let _ = wtime_engine_init_default(); }
    let mid, e = wrt::engine_compile_module(g_engine, g_wasm_buf);
    if !wtype::err_is_ok(e) { return -1; }
    return mid;
}

export fn wtime_instance_new(mod_id: i64) -> i64 {
    if !g_initialized || mod_id < 0 { return -1; }
    let iid, e = wrt::instantiate_module(g_engine, g_store, mod_id);
    if !wtype::err_is_ok(e) { return -1; }
    return iid;
}

export fn wtime_call_i32_2(inst_id: i64, a: i32, b: i32) -> i32 {
    if !g_initialized || inst_id < 0 { return 0; }
    let ext, found = wrt::store_instance_export(g_store, inst_id, g_name_buf);
    if !found || ext.kind != wtype::ExternalKind.Func { return 0; }
    let args: wtype::Value[>..] = [wtype::val_i32(a), wtype::val_i32(b)];
    let out = wrt::invoke_func(g_engine, g_store, ext.addr, args);
    if out.kind == wrt::OutcomeKind.Returned && out.results_len >= 1 {
        return wtype::val_as_i32(g_store.last_results[out.results_start]);
    }
    return 0;
}

fn main() {
    let _ = wtime_engine_init_default();
}
