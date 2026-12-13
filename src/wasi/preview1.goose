namespace wwasi;

import std;
import os;
import types.error;
import types.types;
import runtime.store;

// WASI Preview 1 errno constants
let ERRNO_SUCCESS: u32 = 0;
let ERRNO_BADF: u32 = 8;
let ERRNO_FAULT: u32 = 21;
let ERRNO_INVAL: u32 = 28;
let ERRNO_IO: u32 = 29;
let ERRNO_NOENT: u32 = 44;
let ERRNO_NOSYS: u32 = 52;

// Host function IDs for WASI Preview 1
let WASI_ARGS_GET: u32 = 1;
let WASI_ARGS_SIZES_GET: u32 = 2;
let WASI_ENVIRON_GET: u32 = 3;
let WASI_ENVIRON_SIZES_GET: u32 = 4;
let WASI_CLOCK_RES_GET: u32 = 5;
let WASI_CLOCK_TIME_GET: u32 = 6;
let WASI_FD_CLOSE: u32 = 7;
let WASI_FD_FDSTAT_GET: u32 = 8;
let WASI_FD_PRESTAT_GET: u32 = 9;
let WASI_FD_PRESTAT_DIR_NAME: u32 = 10;
let WASI_FD_READ: u32 = 11;
let WASI_FD_WRITE: u32 = 12;
let WASI_FD_SEEK: u32 = 13;
let WASI_FD_SYNC: u32 = 14;
let WASI_PATH_CREATE_DIR: u32 = 15;
let WASI_PATH_UNLINK_FILE: u32 = 16;
let WASI_PATH_REMOVE_DIR: u32 = 17;
let WASI_PATH_RENAME: u32 = 18;
let WASI_POLL_ONEOFF: u32 = 19;
let WASI_PROC_EXIT: u32 = 20;
let WASI_RANDOM_GET: u32 = 21;
let WASI_SCHED_YIELD: u32 = 22;

fn wasi_add_arg(s: wrt::Store&, a: const u8[:]) {
    let start = s.host_args_bytes.len;
    s.host_args_bytes.append(a);
    s.host_args_starts.push(start);
    s.host_args_lens.push(a.len);
}

fn wasi_add_preopen(s: wrt::Store&, dir: const u8[:]) {
    let start = s.host_preopen_bytes.len;
    s.host_preopen_bytes.append(dir);
    s.host_preopen_starts.push(start);
    s.host_preopen_lens.push(dir.len);
}

fn wasi_register_imports(s: wrt::Store&) {
    let i32_t = wtype::vt_i32();
    let i64_t = wtype::vt_i64();
    let p0: wtype::ValType[>..] = [];
    let p1: wtype::ValType[>..] = [i32_t];
    let p2: wtype::ValType[>..] = [i32_t, i32_t];
    let p3: wtype::ValType[>..] = [i32_t, i32_t, i32_t];
    let p4: wtype::ValType[>..] = [i32_t, i32_t, i32_t, i32_t];
    let p_clk: wtype::ValType[>..] = [i32_t, i64_t, i32_t];
    let p_seek: wtype::ValType[>..] = [i32_t, i64_t, i32_t, i32_t];
    let p_ren: wtype::ValType[>..] = [i32_t, i32_t, i32_t, i32_t, i32_t, i32_t];
    let r0: wtype::ValType[>..] = [];
    let r1: wtype::ValType[>..] = [i32_t];

    let modn: const u8[:] = "wasi_snapshot_preview1";
    let _ = wrt::store_add_host_func(s, modn, "args_get", wrt::HOST_WASI, WASI_ARGS_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "args_sizes_get", wrt::HOST_WASI, WASI_ARGS_SIZES_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "environ_get", wrt::HOST_WASI, WASI_ENVIRON_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "environ_sizes_get", wrt::HOST_WASI, WASI_ENVIRON_SIZES_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "clock_res_get", wrt::HOST_WASI, WASI_CLOCK_RES_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "clock_time_get", wrt::HOST_WASI, WASI_CLOCK_TIME_GET, p_clk, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_close", wrt::HOST_WASI, WASI_FD_CLOSE, p1, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_fdstat_get", wrt::HOST_WASI, WASI_FD_FDSTAT_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_prestat_get", wrt::HOST_WASI, WASI_FD_PRESTAT_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_prestat_dir_name", wrt::HOST_WASI, WASI_FD_PRESTAT_DIR_NAME, p3, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_read", wrt::HOST_WASI, WASI_FD_READ, p4, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_write", wrt::HOST_WASI, WASI_FD_WRITE, p4, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_seek", wrt::HOST_WASI, WASI_FD_SEEK, p_seek, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_sync", wrt::HOST_WASI, WASI_FD_SYNC, p1, r1);
    let _ = wrt::store_add_host_func(s, modn, "fd_datasync", wrt::HOST_WASI, WASI_FD_SYNC, p1, r1);
    let _ = wrt::store_add_host_func(s, modn, "path_create_directory", wrt::HOST_WASI, WASI_PATH_CREATE_DIR, p3, r1);
    let _ = wrt::store_add_host_func(s, modn, "path_unlink_file", wrt::HOST_WASI, WASI_PATH_UNLINK_FILE, p3, r1);
    let _ = wrt::store_add_host_func(s, modn, "path_remove_directory", wrt::HOST_WASI, WASI_PATH_REMOVE_DIR, p3, r1);
    let _ = wrt::store_add_host_func(s, modn, "path_rename", wrt::HOST_WASI, WASI_PATH_RENAME, p_ren, r1);
    let _ = wrt::store_add_host_func(s, modn, "poll_oneoff", wrt::HOST_WASI, WASI_POLL_ONEOFF, p4, r1);
    let _ = wrt::store_add_host_func(s, modn, "proc_exit", wrt::HOST_WASI, WASI_PROC_EXIT, p1, r0);
    let _ = wrt::store_add_host_func(s, modn, "random_get", wrt::HOST_WASI, WASI_RANDOM_GET, p2, r1);
    let _ = wrt::store_add_host_func(s, modn, "sched_yield", wrt::HOST_WASI, WASI_SCHED_YIELD, p0, r1);
}

fn wasi_mem_addr(s: const wrt::Store&) -> u32, bool {
    if s.mems.len == 0 { return 0, false; }
    return 0, true;
}

fn wasi_dispatch(s: wrt::Store&, host_kind: u32, host_id: u32) -> wtype::Error {
    if host_kind != wrt::HOST_WASI {
        return wtype::err_new(wtype::ErrorKind.Host, "unexpected host kind for WASI");
    }
    let maddr, has_mem = wasi_mem_addr(s);

    if host_id == WASI_PROC_EXIT {
        let code = wtype::val_as_i32(s.stack.pop());
        s.wasi_exited = true;
        s.wasi_exit_code = code;
        return wtype::err_ok();
    }
    if host_id == WASI_SCHED_YIELD {
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if !has_mem {
        return wtype::err_new(wtype::ErrorKind.Host, "WASI module has no linear memory");
    }

    if host_id == WASI_ARGS_SIZES_GET {
        let buf_sz_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let argc_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        var total: u32 = 0;
        for l in s.host_args_lens { total += (l as u32) + 1; }
        let e1 = wrt::mem_store_u32(s, maddr, argc_ptr, s.host_args_starts.len as u32);
        if !wtype::err_is_ok(e1) { return e1; }
        let e2 = wrt::mem_store_u32(s, maddr, buf_sz_ptr, total);
        if !wtype::err_is_ok(e2) { return e2; }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_ARGS_GET {
        var buf_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        var argv_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        for i in s.host_args_starts.len {
            let e1 = wrt::mem_store_u32(s, maddr, argv_ptr, buf_ptr as! u32);
            if !wtype::err_is_ok(e1) { return e1; }
            argv_ptr += 4;
            let st = s.host_args_starts[i];
            let ln = s.host_args_lens[i];
            for k in 0..ln {
                let ew = wrt::mem_store_u8(s, maddr, buf_ptr, s.host_args_bytes[st + k]);
                if !wtype::err_is_ok(ew) { return ew; }
                buf_ptr += 1;
            }
            let ez = wrt::mem_store_u8(s, maddr, buf_ptr, 0);
            if !wtype::err_is_ok(ez) { return ez; }
            buf_ptr += 1;
        }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_ENVIRON_SIZES_GET {
        let p2: u64 = wtype::val_as_u32(s.stack.pop());
        let p1: u64 = wtype::val_as_u32(s.stack.pop());
        let _ = wrt::mem_store_u32(s, maddr, p1, 0);
        let _ = wrt::mem_store_u32(s, maddr, p2, 0);
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_ENVIRON_GET {
        let _ = s.stack.pop();
        let _ = s.stack.pop();
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_CLOCK_RES_GET {
        let out_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let _clk = wtype::val_as_u32(s.stack.pop());
        let e = wrt::mem_store_u64(s, maddr, out_ptr, 1);
        if !wtype::err_is_ok(e) { return e; }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_CLOCK_TIME_GET {
        let out_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let _prec = wtype::val_as_u64(s.stack.pop());
        let clk_id = wtype::val_as_u32(s.stack.pop());
        let ns: u64 = if clk_id == 0 { time_ns() as! u64 } else { clock_ns() as! u64 };
        let e = wrt::mem_store_u64(s, maddr, out_ptr, ns);
        if !wtype::err_is_ok(e) { return e; }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_WRITE {
        let nwritten_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let iovs_len = wtype::val_as_u32(s.stack.pop());
        let iovs_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        if fd != 1 && fd != 2 {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        var total: u32 = 0;
        var buf: u8[>..] = [];
        for i in 0..(iovs_len as i64) {
            let base = iovs_ptr + ((i * 8) as u64);
            let ptr, e1 = wrt::mem_load_u32(s, maddr, base);
            if !wtype::err_is_ok(e1) { return e1; }
            let ln, e2 = wrt::mem_load_u32(s, maddr, base + 4);
            if !wtype::err_is_ok(e2) { return e2; }
            buf.clear();
            let er = wrt::mem_read_slice(s, maddr, ptr, ln, buf);
            if !wtype::err_is_ok(er) { return er; }
            if s.host_capture_stdio {
                if fd == 1 { s.host_stdout.append(buf); } else { s.host_stderr.append(buf); }
            } else {
                if fd == 1 { write_stdout(buf); } else { write_stderr(buf); }
            }
            total += ln;
        }
        let ew = wrt::mem_store_u32(s, maddr, nwritten_ptr, total);
        if !wtype::err_is_ok(ew) { return ew; }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_READ {
        let nread_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let iovs_len = wtype::val_as_u32(s.stack.pop());
        let iovs_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        if fd != 0 {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        var total: u32 = 0;
        var chunk: u8[>..] = [];
        for i in 0..(iovs_len as i64) {
            let base = iovs_ptr + ((i * 8) as u64);
            let ptr, e1 = wrt::mem_load_u32(s, maddr, base);
            if !wtype::err_is_ok(e1) { return e1; }
            let ln, e2 = wrt::mem_load_u32(s, maddr, base + 4);
            if !wtype::err_is_ok(e2) { return e2; }
            chunk.clear();
            if ln > 0 {
                let _ = read_stdin(chunk, ln);
                let ew = wrt::mem_write_slice(s, maddr, ptr, chunk);
                if !wtype::err_is_ok(ew) { return ew; }
                total += chunk.len as u32;
                if (chunk.len as u32) < ln { break; }
            }
        }
        let ew = wrt::mem_store_u32(s, maddr, nread_ptr, total);
        if !wtype::err_is_ok(ew) { return ew; }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_PRESTAT_GET {
        let out_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        if fd < 3 || ((fd - 3) as i64) >= s.host_preopen_starts.len {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        let idx = (fd - 3) as i64;
        let _ = wrt::mem_store_u8(s, maddr, out_ptr, 0); // PREOPENTYPE_DIR
        let _ = wrt::mem_store_u32(s, maddr, out_ptr + 4, s.host_preopen_lens[idx] as u32);
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_PRESTAT_DIR_NAME {
        let plen = wtype::val_as_u32(s.stack.pop());
        let pptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        if fd < 3 || ((fd - 3) as i64) >= s.host_preopen_starts.len {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        let idx = (fd - 3) as i64;
        let st = s.host_preopen_starts[idx];
        let ln = s.host_preopen_lens[idx];
        let copy_n = if (plen as i64) < ln { plen as i64 } else { ln };
        for k in 0..copy_n {
            let _ = wrt::mem_store_u8(s, maddr, pptr + (k as u64), s.host_preopen_bytes[st + k]);
        }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_FDSTAT_GET {
        let out_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        if fd > 2 && ((fd - 3) as i64) >= s.host_preopen_starts.len {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        for k in 0..24 { let _ = wrt::mem_store_u8(s, maddr, out_ptr + (k as u64), 0); }
        let ftype: u8 = if fd <= 2 { 2 } else { 3 }; // CHARACTER_DEVICE or DIRECTORY
        let _ = wrt::mem_store_u8(s, maddr, out_ptr, ftype);
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_RANDOM_GET {
        let ln = wtype::val_as_u32(s.stack.pop()) as i64;
        let ptr: u64 = wtype::val_as_u32(s.stack.pop());
        var buf: u8[>..] = [];
        buf.resize(ln, 0);
        if !random_bytes(buf) {
            var st: u64 = random_seed();
            if st == 0 { st = 0x9E3779B97F4A7C15; }
            for i in 0..ln {
                st ^= st << 13;
                st ^= st >> 7;
                st ^= st << 17;
                buf[i] = (st & 0xFF) as! u8;
            }
        }
        let ew = wrt::mem_write_slice(s, maddr, ptr, buf);
        if !wtype::err_is_ok(ew) { return ew; }
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_CLOSE || host_id == WASI_FD_SYNC {
        let _ = s.stack.pop();
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_SEEK {
        let _ = s.stack.pop(); let _ = s.stack.pop(); let _ = s.stack.pop(); let _ = s.stack.pop();
        s.stack.push(wtype::val_u32(ERRNO_NOSYS));
        return wtype::err_ok();
    }
    if host_id == WASI_PATH_CREATE_DIR || host_id == WASI_PATH_UNLINK_FILE || host_id == WASI_PATH_REMOVE_DIR {
        let plen = wtype::val_as_u32(s.stack.pop());
        let pptr: u64 = wtype::val_as_u32(s.stack.pop());
        let _fd = wtype::val_as_u32(s.stack.pop());
        var path: u8[>..] = [];
        let er = wrt::mem_read_slice(s, maddr, pptr, plen, path);
        if !wtype::err_is_ok(er) { return er; }
        var ok = false;
        if host_id == WASI_PATH_CREATE_DIR { ok = make_dir(path); }
        else if host_id == WASI_PATH_UNLINK_FILE { ok = delete_file(path); }
        else { ok = delete_dir(path); }
        s.stack.push(wtype::val_u32(if ok { ERRNO_SUCCESS } else { ERRNO_IO }));
        return wtype::err_ok();
    }
    if host_id == WASI_PATH_RENAME {
        let nlen = wtype::val_as_u32(s.stack.pop());
        let nptr: u64 = wtype::val_as_u32(s.stack.pop());
        let _nfd = wtype::val_as_u32(s.stack.pop());
        let olen = wtype::val_as_u32(s.stack.pop());
        let optr: u64 = wtype::val_as_u32(s.stack.pop());
        let _ofd = wtype::val_as_u32(s.stack.pop());
        var old_p: u8[>..] = [];
        var new_p: u8[>..] = [];
        let e1 = wrt::mem_read_slice(s, maddr, optr, olen, old_p);
        if !wtype::err_is_ok(e1) { return e1; }
        let e2 = wrt::mem_read_slice(s, maddr, nptr, nlen, new_p);
        if !wtype::err_is_ok(e2) { return e2; }
        let ok = rename_file(old_p, new_p);
        s.stack.push(wtype::val_u32(if ok { ERRNO_SUCCESS } else { ERRNO_IO }));
        return wtype::err_ok();
    }
    if host_id == WASI_POLL_ONEOFF {
        let _ = s.stack.pop(); let _ = s.stack.pop(); let _ = s.stack.pop(); let _ = s.stack.pop();
        s.stack.push(wtype::val_u32(ERRNO_NOSYS));
        return wtype::err_ok();
    }
    return wtype::err_new(wtype::ErrorKind.Host, "unknown WASI function");
}
