namespace wcapi;

import std;
import types.error;
import component.binary;
import wasi.context;
import wasi.filesystem;
import wasi.http_server;
import wasi.http_workers;
import wasi.http_wire;
import wasi.native;
import wasi.sockets;
import wasi.resolver;
import runtime.store;
import c_api.components;
import c_api.errors;
import c_api.native;
import c_api.handles;
import c_api.wasi_config;

let HTTP_ADDR: u64 = 0;
let HTTP_WORKERS: u64 = 8;
let HTTP_FUEL: u64 = 16;
let HTTP_TIMEOUT: u64 = 24;
let HTTP_DRAIN: u64 = 32;
let HTTP_H2: u64 = 40;
let HTTP_WASI: u64 = 48;
let HTTP_SIZE: u64 = 56;
let NO_HTTP = "null wtime_http_config_t handle";

export fn wtime_http_config_new() -> u64 {
    let c = alloc(HTTP_SIZE);
    if c == 0 { return 0; }
    save(c+HTTP_WORKERS,1);
    save(c+HTTP_DRAIN,30000);
    save(c+HTTP_H2,1);
    return c;
}

export fn wtime_http_config_delete(c: u64) {
    if c == 0 { return; }
    release(load(c+HTTP_ADDR));
    wtime_wasi_config_delete(load(c+HTTP_WASI));
    release(c);
}

export fn wtime_http_config_set_bind_addr(c: u64, ptr: u64) -> u64 {
    if c == 0 { return error(NO_HTTP); }
    var name: u8[>..] = [];
    let e = read_string(ptr,"addr_utf8",name);
    if e != 0 { return e; }
    if name.len == 0 { return error("bind address must not be empty"); }
    return set_option(c,HTTP_ADDR,name);
}

export fn wtime_http_config_set_workers(c: u64, n: u64) {
    if c != 0 { save(c+HTTP_WORKERS,n); }
}

export fn wtime_http_config_set_max_fuel(c: u64, n: u64) {
    if c != 0 { save(c+HTTP_FUEL,n); }
}

export fn wtime_http_config_set_epoch_timeout_ms(c: u64, n: u64) {
    if c != 0 { save(c+HTTP_TIMEOUT,n); }
}

export fn wtime_http_config_set_shutdown_timeout_ms(c: u64, n: u64) {
    if c != 0 { save(c+HTTP_DRAIN,n); }
}

export fn wtime_http_config_set_enable_http2(c: u64, enable: u32) {
    if c != 0 { save(c+HTTP_H2,enable&1); }
}

export fn wtime_http_config_set_wasi(c: u64, wasi: u64) -> u64 {
    if c == 0 { return error(NO_HTTP); }
    var copy: u64 = 0;
    if wasi != 0 {
        copy = wtime_wasi_config_new();
        if copy == 0 { return error("failed to copy WASI configuration"); }
        native_copy(copy+INHERIT_IN,wasi+INHERIT_IN,WASI_SIZE-INHERIT_IN);
        for i in 4 {
            let at = 8*(i as u64);
            var data: u8[>..] = [];
            read_option(wasi,at,data);
            let e = set_option(copy,at,data);
            if e != 0 { wtime_wasi_config_delete(copy); return e; }
        }
    }
    wtime_wasi_config_delete(load(c+HTTP_WASI));
    save(c+HTTP_WASI,copy);
    return 0;
}

// Native thread state. The first word is set at clone and cleared
// by the kernel on exit. The listener only writes its exit status.
let TID: u64 = 0;
let STATUS: u64 = 8;
let SOCKET: u64 = 16;
let PORT: u64 = 24;
let STOP_FD: u64 = 32;
let SETTINGS: u64 = 40;
let BUNDLE: u64 = 48;
let BUNDLE_SIZE: u64 = 56;
let THREAD_STACK: u64 = 64;
let THREAD_CTX: u64 = 72;
let EPOCH_FLAG: u64 = 80;
let HTTP_INTERRUPT: u64 = 88;
let METERED: u64 = 96;
let HTTP_POOL_ENGINE: u64 = 104;
let SERVER_SIZE: u64 = 112;
let STACK_SIZE: u64 = 16777216;

fn free_server(s: u64) {
    wwasi::close_file(load(s+SOCKET) as! i64);
    wwasi::close_file(load(s+STOP_FD) as! i64);
    wtime_http_config_delete(load(s+SETTINGS));
    wtime_engine_delete(load(s+HTTP_POOL_ENGINE));
    release(load(s+BUNDLE));
    release(load(s+THREAD_CTX));
    let stack = load(s+THREAD_STACK);
    if stack != 0 { let _ = unmap(stack,STACK_SIZE+4096); }
    release(s);
}

fn timeout_ns(ms: u64) -> i64 {
    return if ms > 9223372036854 { 9223372036854775807 } else { (ms*1000000) as i64 };
}

// Private child entry. The temporary linker omits this symbol from
// the ELF export directory. No borrowed pointers into the caller's
// Wasm instance cross into the new thread.
export fn wt_c_listener(s: u64) -> i32 {
    let cfg = load(s+SETTINGS);
    let wasi = load(cfg+HTTP_WASI);
    if load(cfg+HTTP_FUEL) > 0 && load(s+METERED) == 0 { return 2; }
    if load(cfg+HTTP_TIMEOUT) > 0 && load(s+EPOCH_FLAG) == 0 { return 3; }
    var env = wrt::Store {};
    apply_options(wasi,env);
    var ctx = wwasi::Preview2 {};
    let e = component_options(wasi,ctx);
    if e != 0 { wtime_error_delete(e); return 1; }
    var data: u8[>..] = [];
    data.resize(load(s+BUNDLE_SIZE) as i64,0);
    copy_in(load(s+BUNDLE),data);
    var options = wwasi::HttpServerConfig {
        trusted_bundle: true, enable_http2: load(cfg+HTTP_H2) != 0, workers: load(cfg+HTTP_WORKERS),
        shutdown_fd: load(s+STOP_FD) as i64, shutdown_timeout_ns: timeout_ns(load(cfg+HTTP_DRAIN)),..
    };
    options.shared_pool = engine_pool(load(s+HTTP_POOL_ENGINE));
    options.pooling_max_instances = options.shared_pool.limit as u32;
    options.limits.has_fuel = load(s+METERED) != 0;
    options.limits.fuel = load(cfg+HTTP_FUEL);
    if load(cfg+HTTP_TIMEOUT) > 0 { options.limits.timeout_ns = timeout_ns(load(cfg+HTTP_TIMEOUT)); }
    if load(s+EPOCH_FLAG) != 0 { options.limits.interrupt_word = s+HTTP_INTERRUPT; }
    let status = wwasi::serve_http_with_options(load(s+SOCKET) as i64,data,ctx,env,options);
    wwasi::close_files(ctx);
    return status;
}

fn bind_http(s: u64, name: const u8[:]) -> u64 {
    var split = name.len;
    while split > 0 && name[split-1] != ':' { split -= 1; }
    let port = wwasi::http_number(name[split..],10);
    if split == 0 || port < 0 || port > 65535 {
        return error(str("failed to bind '",name,"': invalid socket address"));
    }
    let host = name[..split-1];
    var addr: u8[28] = [0;28];
    if host == "localhost" { addr[0] = 2; addr[4] = 127; addr[7] = 1; }
    else if wwasi::numeric_ipv4(host,addr[4..8]) { addr[0] = 2; }
    else if host.len > 2 && host[0] == '[' && host[host.len-1] == ']' &&
        wwasi::numeric_ipv6(host[1..host.len-1],addr[8..24]) { addr[0] = 10; }
    else { return error(str("failed to bind '",name,"': invalid socket address")); }
    addr[2] = (port>>8) as u8;
    addr[3] = port as! u8;
    let fd = wwasi::native_socket(0,addr[0],1,addr);
    if fd < 0 { return error("unable to create HTTP socket"); }
    save(s+SOCKET,fd as u64);
    let rc = wwasi::native_socket(1,fd,0,addr);
    if rc == -98 { return error(str("failed to bind '",name,"': Address already in use (os error 98)")); }
    if rc < 0 || wwasi::native_socket(3,fd,128,addr) < 0 || wwasi::native_socket(5,fd,0,addr) < 0 {
        return error(str("failed to bind '",name,"'"));
    }
    save(s+PORT,(addr[2] as u64)*256+(addr[3] as u64));
    return 0;
}

fn prepare_server(s: u64, eng: u64, comp: u64, cfg: u64) -> u64 {
    save(s+SOCKET,0xffffffffffffffff);
    save(s+STOP_FD,0xffffffffffffffff);
    save(s+STATUS,1);
    if eng == 0 { return error("null wtime_engine_t handle"); }
    if comp == 0 { return error("null wtime_component_t handle"); }
    if load(comp+COMP_ENGINE) != eng { return error("component and store belong to different engines"); }
    let data = comp+COMP_DATA;
    let n = load(comp+COMP_SIZE);
    // Component handles contain only checked version 1 bundles.
    if n < 96 || load(data+84) > n-96 { return error("invalid component bundle"); }
    var raw: u8[>..] = [];
    raw.resize(load(data+84) as i64,0);
    copy_in(data+96,raw);
    var component = wcomp::Component {};
    let decoded = wcomp::decode_and_validate(raw,component);
    if !wtype::err_is_ok(decoded) { return error(decoded.msg); }
    if wwasi::http_handler_export(component) == 0 {
        return error("component does not export 'wasi:http/incoming-handler@0.2.0' (0.2.x) or 'wasi:http/handler@0.3.0' (0.3.x)");
    }
    let config = wtime_http_config_new();
    if config == 0 { return error("unable to allocate HTTP config"); }
    save(s+SETTINGS,config);
    if cfg != 0 {
        native_copy(config+HTTP_WORKERS,cfg+HTTP_WORKERS,HTTP_WASI-HTTP_WORKERS);
        let copied = wtime_http_config_set_wasi(config,load(cfg+HTTP_WASI));
        if copied != 0 { return copied; }
        var context = wwasi::Preview2 {};
        let e = component_options(load(config+HTTP_WASI),context);
        if e != 0 { return e; }
        wwasi::close_files(context);
    }
    var name: u8[>..] = [];
    read_option(cfg,HTTP_ADDR,name);
    if name.len == 0 { name.append("127.0.0.1:8080"); }
    let bound = bind_http(s,name);
    if bound != 0 { return bound; }
    let copy = alloc(n);
    if copy == 0 { return error("unable to retain component"); }
    native_copy(copy,data,n);
    save(s+BUNDLE,copy);
    save(s+BUNDLE_SIZE,n);
    save(s+EPOCH_FLAG,load(eng+EPOCH));
    save(s+METERED,load(eng+FUEL));
    if load(eng+POOL) != 0 {
        retain_engine(eng);
        save(s+HTTP_POOL_ENGINE,eng);
    }
    return 0;
}

fn start_listener(s: u64) -> u64 {
    let fd = wwasi::native_pool(-1,0);
    if fd < 0 { return error("failed to create shutdown event"); }
    save(s+STOP_FD,fd as u64);
    let ctx = alloc(16384);
    if ctx == 0 { return error("failed to allocate HTTP context"); }
    save(s+THREAD_CTX,ctx);
    let base = reserve(0,STACK_SIZE+4096,0,0x22,-1,0);
    if base <= 0 { return error("failed to reserve HTTP stack"); }
    let stack = base as u64;
    save(s+THREAD_STACK,stack);
    if protect(stack+4096,STACK_SIZE,3) != 0 { return error("failed to allocate HTTP stack"); }
    // The listener has no libc TLS. Keep process signal handlers on
    // embedder threads and immediately restore the caller's mask.
    var masks: u8[16] = [255;16];
    let mask = address(masks);
    if signal_mask(0,mask,mask+8,8) != 0 { return error("failed to set listener signal mask"); }
    let tid = spawn_listener(s,ctx,stack+4096+STACK_SIZE);
    let _ = signal_mask(2,mask+8,0,8);
    if tid < 0 { return error("failed to start HTTP server thread"); }
    return 0;
}

export fn wtime_http_server_start(eng: u64, comp: u64, cfg: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    let s = alloc(SERVER_SIZE);
    if s == 0 { return fail(err,"failed to allocate HTTP server"); }
    var e = prepare_server(s,eng,comp,cfg);
    if e == 0 { e = start_listener(s); }
    if e != 0 { free_server(s); return propagate(err,e); }
    return s;
}

export fn wtime_http_server_port(s: u64) -> u32 {
    if s == 0 { return 0; }
    return load(s+PORT) as u32;
}

fn listener_result(status: u64) -> u64 {
    if status == 2 { return error("CanonicalAbi: HttpServerConfig::max_fuel requires Config::consume_fuel(true) on the Engine"); }
    if status == 3 { return error("CanonicalAbi: HttpServerConfig::epoch_timeout requires Config::epoch_interruption(true) on the Engine"); }
    if status != 0 { return error("HTTP server failed"); }
    return 0;
}

export fn wtime_http_server_shutdown(s: u64) -> u64 {
    if s == 0 { return error("null wtime_http_server_t handle"); }
    let fd = load(s+STOP_FD) as! i64;
    if fd < 0 { return 0; }
    let _ = wwasi::native_pool(fd,1);
    loop {
        let tid = load(s+TID)&0xffffffff;
        if tid == 0 { break; }
        let _ = join_wait(s+TID,0,tid,0);
    }
    wwasi::close_file(fd);
    wwasi::close_file(load(s+SOCKET) as i64);
    save(s+SOCKET,0xffffffffffffffff);
    save(s+STOP_FD,0xffffffffffffffff);
    return listener_result(load(s+STATUS));
}

export fn wtime_http_server_delete(s: u64) {
    if s == 0 { return; }
    wtime_error_delete(wtime_http_server_shutdown(s));
    free_server(s);
}

export fn wtime_serve_wasi_http(eng: u64, comp: u64, cfg: u64) -> u64 {
    let s = alloc(SERVER_SIZE);
    if s == 0 { return error("failed to allocate HTTP server"); }
    let e = prepare_server(s,eng,comp,cfg);
    if e != 0 { free_server(s); return e; }
    var mask: u8[8] = [0;8];
    let saved = address(mask);
    let _ = signal_mask(0,0,saved,8);
    let fd = wwasi::native_shutdown_fd();
    if fd < 0 { free_server(s); return error("failed to install shutdown signal"); }
    save(s+STOP_FD,fd as u64);
    let status = wt_c_listener(s);
    // Consume pending shutdown signals before restoring the caller's mask.
    var info: u8[128] = [0;128];
    loop {
        let rc = read_signal(fd,address(info),128);
        if rc != -4 && rc <= 0 { break; }
    }
    let _ = signal_mask(2,saved,0,8);
    free_server(s);
    return listener_result(status as u64);
}
