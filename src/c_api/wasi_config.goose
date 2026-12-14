namespace wcapi;

import std;
import binary;
import runtime.store;
import wasi.preview1;
import c_api.errors;
import c_api.modules;
import c_api.handles;
import c_api.native;

// Length-prefixed owned buffers keep the configuration reusable after
// the caller releases argv, env, paths or binary stdin.
let ARGS: u64 = 0;
let ENV: u64 = 8;
let INPUT: u64 = 16;
let PREOPENS: u64 = 24;
let INHERIT_IN: u64 = 32;
let OUT_MODE: u64 = 40;
let ERR_MODE: u64 = 48;
let NETWORK: u64 = 56;
let HAS_BUDGET: u64 = 64;
let BUDGET: u64 = 72;
let HAS_TICKS: u64 = 80;
let EPOCH_TICKS: u64 = 88;
let WASI_SIZE: u64 = 96;
let CAPTURE: u64 = 0;
let DISCARD: u64 = 1;
let INHERIT: u64 = 2;
let NO_WASI = "null wtime_wasi_config_t handle";

export fn wtime_wasi_config_new() -> u64 { return alloc(WASI_SIZE); }

export fn wtime_wasi_config_delete(cfg: u64) {
    if cfg == 0 { return; }
    for i in 4 { release(load(cfg+8*(i as u64))); }
    release(cfg);
}

fn get_option(cfg: u64, offset: u64) -> u64 {
    return if cfg == 0 { 0 } else { load(cfg+offset) };
}

fn read_option(cfg: u64, offset: u64, buf: u8[>..]&) {
    let src = get_option(cfg,offset);
    if src != 0 {
        buf.resize(load(src) as i64,0);
        copy_in(src+8,buf);
    }
}

fn set_option(cfg: u64, offset: u64, buf: const u8[:]) -> u64 {
    let n = buf.len as u64;
    let ptr = alloc(8+n);
    if ptr == 0 { return error("failed to allocate WASI configuration"); }
    save(ptr,n);
    if n > 0 { copy_out(ptr+8,buf); }
    release(load(cfg+offset));
    save(cfg+offset,ptr);
    return 0;
}

fn read_field(ptr: u64, label: const u8[:], out: u8[>..]&) -> u64 {
    var field: u8[>..] = [];
    let e = read_string(ptr,label,field);
    if e != 0 { return e; }
    binary::write_u64le(out,field.len as u64);
    out.append(field);
    return 0;
}

fn set_vector(cfg: u64, keys: u64, vals: u64, count: u64, env: bool) -> u64 {
    if cfg == 0 { return error(NO_WASI); }
    let field = if env { "keys/vals" } else { "argv" };
    let max: u64 = 0x7fffffffffffffff;
    let stride: u64 = if env { 48 } else { 24 };
    if count > max/stride {
        let limit = if count > max/8 { max/8 } else { max/stride };
        return error(str("length ",count," passed for '",field,"' exceeds maximum supported count (",limit,")"));
    }
    if count > 0 && (keys == 0 || (env && vals == 0)) {
        if env { return error(str("null keys/vals pointer passed with count=",count)); }
        return error(str("null argv pointer passed with argc=",count));
    }
    var buf: u8[>..] = [];
    for i in count {
        let e = read_field(load(keys+i*8),if env { "keys[i]" } else { "argv[i]" },buf);
        if e != 0 { return e; }
        if env {
            let v = read_field(load(vals+i*8),"vals[i]",buf);
            if v != 0 { return v; }
        }
    }
    return set_option(cfg,if env { ENV } else { ARGS },buf);
}

export fn wtime_wasi_config_set_args(cfg: u64, argv: u64, count: u64) -> u64 {
    return set_vector(cfg,argv,0,count,false);
}

export fn wtime_wasi_config_set_env(cfg: u64, keys: u64, vals: u64, count: u64) -> u64 {
    return set_vector(cfg,keys,vals,count,true);
}

export fn wtime_wasi_config_inherit_stdio(cfg: u64) {
    if cfg == 0 { return; }
    release(load(cfg+INPUT));
    save(cfg+INPUT,0);
    save(cfg+INHERIT_IN,1);
    save(cfg+OUT_MODE,INHERIT);
    save(cfg+ERR_MODE,INHERIT);
}

fn set_capture(cfg: u64, offset: u64, capture: u32) {
    if cfg == 0 { return; }
    if (capture&1) != 0 { save(cfg+offset,CAPTURE); }
    else if load(cfg+offset) != INHERIT { save(cfg+offset,DISCARD); }
}

export fn wtime_wasi_config_capture_stdout(cfg: u64, capture: u32) { set_capture(cfg,OUT_MODE,capture); }
export fn wtime_wasi_config_capture_stderr(cfg: u64, capture: u32) { set_capture(cfg,ERR_MODE,capture); }

export fn wtime_wasi_config_set_stdin(cfg: u64, ptr: u64, n: u64) -> u64 {
    if cfg == 0 { return error(NO_WASI); }
    var buf: u8[>..] = [];
    let e = read_slice(ptr,n,"data",buf);
    if e != 0 { return e; }
    let result = set_option(cfg,INPUT,buf);
    if result == 0 { save(cfg+INHERIT_IN,0); }
    return result;
}

export fn wtime_wasi_config_set_fuel(cfg: u64, fuel: u64) {
    if cfg != 0 { save(cfg+HAS_BUDGET,1); save(cfg+BUDGET,fuel); }
}

export fn wtime_wasi_config_set_epoch_deadline(cfg: u64, ticks: u64) {
    if cfg != 0 { save(cfg+HAS_TICKS,1); save(cfg+EPOCH_TICKS,ticks); }
}

export fn wtime_wasi_config_allow_loopback(cfg: u64, allow: u32) {
    if cfg != 0 { save(cfg+NETWORK,allow&1); }
}

export fn wtime_wasi_config_allow_all_hosts(cfg: u64, allow: u32) {
    if cfg != 0 { save(cfg+NETWORK,(allow&1)*2); }
}

export fn wtime_wasi_config_preopen_dir(cfg: u64, host: u64, guest: u64, read_only: u32) -> u64 {
    if cfg == 0 { return error(NO_WASI); }
    var dirs: u8[>..] = [];
    read_option(cfg,PREOPENS,dirs);
    let at = dirs.len;
    let a = read_field(host,"host_path",dirs);
    if a != 0 { return a; }
    let next = dirs.len;
    let b = read_field(guest,"guest_path",dirs);
    if b != 0 { return b; }
    if next == at+8 || dirs.len == next+8 { return error("host_path and guest_path must not be empty"); }
    dirs.push((read_only&1) as u8);
    return set_option(cfg,PREOPENS,dirs);
}

fn field_end(data: const u8[:], start: i64) -> i64 {
    return start+8+(binary::u64le(data,start) as i64);
}

fn apply_options(cfg: u64, s: wrt::Store&) {
    var argv: u8[>..] = [];
    var env: u8[>..] = [];
    read_option(cfg,ARGS,argv);
    read_option(cfg,ENV,env);
    var at: i64 = 0;
    while at < argv.len {
        let end = field_end(argv,at);
        wwasi::wasi_add_arg(s,argv[at+8..end]);
        at = end;
    }
    at = 0;
    while at < env.len {
        let value = field_end(env,at);
        let end = field_end(env,value);
        wwasi::wasi_add_env(s,env[at+8..value],env[value+8..end]);
        at = end;
    }
    s.wasi_inherit_stdin = get_option(cfg,INHERIT_IN) != 0;
    read_option(cfg,INPUT,s.wasi_stdin);
    s.host_capture_stdio = true;
    s.wasi_stdout_mode = get_option(cfg,OUT_MODE);
    s.wasi_stderr_mode = get_option(cfg,ERR_MODE);
}

fn clear_result(out: u64) {
    if out != 0 {
        for i in 5 { save(out+8*(i as u64),0); }
    }
}

fn captured(out: u64, data: const u8[:]) -> bool {
    if data.len == 0 { return true; }
    let ptr = alloc(data.len as u64);
    if ptr == 0 { return false; }
    copy_out(ptr,data);
    save(out,ptr);
    save(out+8,data.len as u64);
    return true;
}

fn wasi_result(cfg: u64, out: u64, status: i32, stdout: const u8[:], stderr: const u8[:]) -> u64 {
    if (get_option(cfg,OUT_MODE) == CAPTURE && !captured(out+8,stdout)) ||
        (get_option(cfg,ERR_MODE) == CAPTURE && !captured(out+24,stderr)) {
        wtime_wasi_result_delete(out);
        return error("failed to allocate WASI output");
    }
    save32(out,status as! u32);
    return 0;
}
