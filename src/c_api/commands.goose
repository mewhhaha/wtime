namespace wcapi;

import std;
import types.types;
import types.features;
import types.error;
import decode.module;
import runtime.store;
import wasi.store_host;
import wasi.preview1_files;
import wasi.preview1;
import aot.store_metadata;
import aot.store_elf;
import c_api.native;
import c_api.errors;
import c_api.layout;
import c_api.handles;
import c_api.instances;
import c_api.modules;
import c_api.wasi_config;

fn command_budget(eng: u64, cfg: u64, limits: wrt::ExecutionLimits&) -> u64 {
    if load(eng+EPOCH) != 0 { limits.interrupt_word = eng+INTERRUPT; }
    limits.has_fuel = load(eng+FUEL) != 0;
    limits.fuel = get_option(cfg,BUDGET);
    if !limits.has_fuel && get_option(cfg,HAS_BUDGET) != 0 { return error(NO_FUEL); }
    let store = wtime_store_new(eng,0);
    if store == 0 { return error("failed to allocate store"); }
    if get_option(cfg,HAS_TICKS) != 0 {
        let _ = wtime_store_set_epoch_deadline(store,get_option(cfg,EPOCH_TICKS));
    }
    let expired = arm_epoch(eng,store);
    wtime_store_delete(store);
    if expired { return error("execution interrupted"); }
    // Commands use a temporary Store and cannot reenter the C linker.
    // The library serializes these calls, so outstanding reservations
    // remain stable throughout the command.
    if load(eng+POOL) != 0 {
        let n = load(eng+POOL_LIMIT);
        if load(eng+ACTIVE_STORES) >= n { return error(str("maximum concurrent stores limit of ",n," reached")); }
        if load(eng+ACTIVE_INSTANCES) >= n { return error(str("maximum concurrent core instances limit of ",n," reached")); }
    }
    return 0;
}

// Only paths explicitly supplied by the embedder can become preopens.
// Guest-relative operations continue to use the normal WASI file table.
fn host_dir(path: const u8[:]) -> i64 {
    var name: u8[>..] = [];
    name.append(path);
    name.push(0);
    return open_dir(-100,address(name),0x90000,0);
}

fn p1_configure(cfg: u64, files: wwasi::Preview1Files&) -> u64 {
    var dirs: u8[>..] = [];
    read_option(cfg,PREOPENS,dirs);
    var at: i64 = 0;
    while at < dirs.len {
        let guest = field_end(dirs,at);
        let end = field_end(dirs,guest);
        let host = dirs[at+8..guest];
        if !wwasi::p1_preopen(files,host_dir(host),dirs[guest+8..end],dirs[end] == 0) {
            wwasi::p1_close_all(files);
            return error(str("failed to preopen '",host,"'"));
        }
        at = end+1;
    }
    return 0;
}

export fn wtime_run_wasi_p1(eng: u64, mod: u64, cfg: u64, out: u64) -> u64 {
    clear_result(out);
    if eng == 0 { return error("null wtime_engine_t handle"); }
    if mod == 0 { return error("null wtime_module_t handle"); }
    if out == 0 { return error("null result_out pointer"); }
    if eng != load(mod+MOD_ENGINE) { return error("module and store belong to different engines"); }
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    var raw: u8[>..] = [];
    raw.resize(load(mod+RAW_SIZE) as i64,0);
    copy_in(load(mod+IMAGE)+load(mod+RAW_START),raw);
    if !descriptor(mod,raw,m,meta,code) { return error("invalid native Store descriptor"); }
    var pool = wdec::Module {};
    var runtime = wrt::Engine { pool: pool,.. };
    let init = wrt::engine_init(runtime,wtype::config_all_phase3());
    if !wtype::err_is_ok(init) { return error(init.msg); }
    var s = wrt::Store {};
    wrt::store_init(s,runtime);
    let hosts = wwasi::wasi_register_imports(runtime,s);
    if !wtype::err_is_ok(hosts) { return error(hosts.msg); }
    apply_options(cfg,s);
    var files = wwasi::Preview1Files {};
    let preopen = p1_configure(cfg,files);
    if preopen != 0 { return preopen; }
    var limits = wrt::ExecutionLimits {};
    let e = command_budget(eng,cfg,limits);
    if e != 0 { wwasi::p1_close_all(files); return e; }
    let resources = check_resources(eng,mod);
    if resources != 0 { wwasi::p1_close_all(files); return resources; }
    var msg: u8[>..] = [];
    let status = wwasi::native_instance(m,meta,code,files,s,limits,msg,eng+INTERRUPT);
    wwasi::p1_close_all(files);
    if msg.len != 0 {
        // The CLI adds phase prefixes and guest backtraces.
        let run = "WASI Preview 1 execution failed: ";
        let link = "failed to instantiate core module: ";
        var pos: i64 = 0;
        if starts_with(msg,run) { pos = run.len; }
        else if starts_with(msg,link) { pos = link.len; }
        var end = pos;
        while end < msg.len && msg[end] != 10 { end += 1; }
        return error(msg[pos..end]);
    }
    return wasi_result(cfg,out,status,s.host_stdout,s.host_stderr);
}
