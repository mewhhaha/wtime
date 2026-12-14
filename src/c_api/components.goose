namespace wcapi;

import std;
import types.types;
import types.features;
import types.error;
import decode.module;
import runtime.store;
import component.binary;
import component.compile;
import component.error;
import component.instance;
import component.linker;
import wasi.store_component;
import wasi.context;
import wasi.filesystem;
import wasi.command;
import c_api.native;
import c_api.errors;
import c_api.handles;
import c_api.layout;
import c_api.modules;
import c_api.wasi_config;
import c_api.commands;

// A component owns a native bundle and an Engine reference. Each
// command gets fresh Store, instance, resource table and I/O buffers.
let COMP_ENGINE: u64 = 0;
let COMP_SIZE: u64 = 8;
let COMP_DATA: u64 = 16;

fn component_handle(eng: u64, data: const u8[:], err: u64) -> u64 {
    let n = data.len as u64;
    let handle = alloc(COMP_DATA+n);
    if handle == 0 { return fail(err,"failed to allocate component"); }
    retain_engine(eng);
    save(handle+COMP_ENGINE,eng);
    save(handle+COMP_SIZE,n);
    copy_out(handle+COMP_DATA,data);
    return handle;
}

export fn wtime_component_new(eng: u64, ptr: u64, n: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if eng == 0 { return fail(err,"null wtime_engine_t handle"); }
    var raw: u8[>..] = [];
    let e = read_slice(ptr,n,"component_bytes",raw);
    if e != 0 { return propagate(err,e); }
    if n == 0 { return fail(err,"empty WebAssembly component buffer"); }
    if load(eng+COMPILER) == 0 { return fail(err,"cannot compile Wasm module: compiler is disabled on this Engine"); }
    if !wcomp::is_component_binary(raw) { return fail(err,"expected WebAssembly component binary"); }
    var msg: u8[>..] = [];
    var bundle: u8[>..] = [];
    var cache: u8[>..] = [];
    engine_cache(eng,cache);
    if !wcomp::compile_artifact(raw,profile(eng),bundle,msg,cache,true,load(eng+POOL) != 0) { return fail(err,msg); }
    return component_handle(eng,bundle,err);
}

export fn wtime_component_delete(handle: u64) {
    if handle == 0 { return; }
    wtime_engine_delete(load(handle+COMP_ENGINE));
    release(handle);
}

export fn wtime_component_serialize(handle: u64, out: u64) -> u64 {
    if out != 0 { save(out,0); save(out+8,0); }
    if handle == 0 { return error("null wtime_component_t handle"); }
    if out == 0 { return error("null bytes_out pointer"); }
    let n = load(handle+COMP_SIZE);
    let ptr = alloc(n);
    if ptr == 0 { return error("failed to allocate component bytes"); }
    native_copy(ptr,handle+COMP_DATA,n);
    save(out,ptr);
    save(out+8,n);
    return 0;
}

// Accept only trusted native images. Verify the envelope and nested
// source identities before publishing a handle to the caller.
export fn wtime_component_deserialize(eng: u64, ptr: u64, n: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if eng == 0 { return fail(err,"null wtime_engine_t handle"); }
    var raw: u8[>..] = [];
    let e = read_slice(ptr,n,"cwasm_bytes",raw);
    if e != 0 { return propagate(err,e); }
    if n == 0 { return fail(err,"empty precompiled component buffer"); }
    var pool = wdec::Module {};
    var runtime = wrt::Engine { pool: pool,.. };
    let init = wrt::engine_init(runtime,wtype::config_all_phase3());
    if !wtype::err_is_ok(init) { return fail(err,init.msg); }
    var c = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c,host: host,.. };
    var msg: u8[>..] = [];
    var limits = wrt::ExecutionLimits { has_fuel: load(eng+FUEL) != 0,.. };
    if load(eng+EPOCH) != 0 { limits.interrupt_word = eng+INTERRUPT; }
    if !wwasi::load_trusted_component(runtime,raw,limits,false,plan,msg) { return fail(err,msg); }
    if load(eng+POOL) != 0 {
        let problem = wcomp::pool_module_error(c);
        if problem.len != 0 { return fail(err,problem); }
    }
    return component_handle(eng,raw,err);
}

fn component_options(cfg: u64, ctx: wwasi::Preview2&) -> u64 {
    ctx.stdout_mode = get_option(cfg,OUT_MODE);
    ctx.stderr_mode = get_option(cfg,ERR_MODE);
    ctx.allow_loopback = get_option(cfg,NETWORK) == 1;
    ctx.allow_net = get_option(cfg,NETWORK) == 2;
    var dirs: u8[>..] = [];
    read_option(cfg,PREOPENS,dirs);
    var at: i64 = 0;
    while at < dirs.len {
        let guest = field_end(dirs,at);
        let end = field_end(dirs,guest);
        let host = dirs[at+8..guest];
        let fd = host_dir(host);
        if fd < 0 {
            wwasi::close_files(ctx);
            return error(str("failed to preopen '",host,"'"));
        }
        let offset = ctx.mount_names.len;
        ctx.mount_names.append(dirs[guest+8..end]);
        ctx.mounts.push(wwasi::Mount { fd: fd, flags: if dirs[end] != 0 { 1 } else { 33 },
            start: offset, end: ctx.mount_names.len });
        at = end+1;
    }
    return 0;
}

fn component_command(eng: u64, handle: u64, cfg: u64, out: u64, preview: i64) -> u64 {
    clear_result(out);
    if eng == 0 { return error("null wtime_engine_t handle"); }
    if handle == 0 { return error("null wtime_component_t handle"); }
    if out == 0 { return error("null result_out pointer"); }
    if eng != load(handle+COMP_ENGINE) { return error("component and store belong to different engines"); }
    var pool = wdec::Module {};
    var runtime = wrt::Engine { pool: pool,.. };
    let init = wrt::engine_init(runtime,wtype::config_all_phase3());
    if !wtype::err_is_ok(init) { return error(init.msg); }
    var s = wrt::Store {};
    wrt::store_init(s,runtime);
    apply_options(cfg,s);
    var ctx = wwasi::Preview2 {};
    let preopen = component_options(cfg,ctx);
    if preopen != 0 { return preopen; }
    var bundle: u8[>..] = [];
    bundle.resize(load(handle+COMP_SIZE) as i64,0);
    copy_in(handle+COMP_DATA,bundle);
    var limits = wrt::ExecutionLimits {};
    let e = command_budget(eng,cfg,limits);
    if e != 0 { wwasi::close_files(ctx); return e; }
    if load(eng+POOL) != 0 {
        ctx.pool_limit = load(eng+POOL_LIMIT) as i64;
        ctx.pool_used = load(eng+ACTIVE_INSTANCES) as i64;
        ctx.pool_memories = load(eng+ACTIVE_MEMORIES) as i64;
        ctx.pool_tables = load(eng+ACTIVE_TABLES) as i64;
    }
    let status, linked, result = wwasi::run_component_command(runtime,s,bundle,ctx,limits,true,false,preview);
    wwasi::close_files(ctx);
    if result.kind != wcomp::ComponentErrorKind.None {
        // The C interface exposes the error's Display text. The CLI
        // prints the native backtrace separately.
        let trace = find(result.message,"\nwasm backtrace:\n");
        let text = result.message[..if trace < 0 { result.message.len } else { trace }];
        if result.kind == wcomp::ComponentErrorKind.Runtime { return error(text); }
        return error(str(wcomp::component_error_name(result.kind),": ",text));
    }
    return wasi_result(cfg,out,status,ctx.stdout,ctx.stderr);
}

export fn wtime_run_wasi_p2_command(eng: u64, handle: u64, cfg: u64, out: u64) -> u64 {
    return component_command(eng,handle,cfg,out,2);
}

export fn wtime_run_wasi_p3_command(eng: u64, handle: u64, cfg: u64, out: u64) -> u64 {
    return component_command(eng,handle,cfg,out,3);
}
