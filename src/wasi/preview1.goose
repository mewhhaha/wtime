namespace wwasi;

import std;
import wasi.host_system;
import os;
import types.error;
import types.types;
import runtime.store;
import wasi.clock;
import wasi.errors;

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
let WASI_FD_TELL: u32 = 23;
let WASI_THREAD_SPAWN: u32 = 24;
// Unsupported functions still participate in import type checking. Their
// dispatch IDs encode how many operands to consume before returning ENOSYS.
let WASI_NOSYS_BASE: u32 = 100;

// Extended file imports encode arity in the last digit for the bootstrap
// fallback and for extracting all operands before touching guest memory.
let WASI_FD_FILESTAT_SET_TIMES: u32 = 204;
let WASI_FD_RENUMBER: u32 = 212;
let WASI_PATH_LINK: u32 = 227;
let WASI_PATH_READLINK: u32 = 236;
let WASI_PATH_SYMLINK: u32 = 245;
let WASI_FD_PREAD: u32 = 255;
let WASI_FD_PWRITE: u32 = 265;
let WASI_FD_FDSTAT_SET_FLAGS: u32 = 272;
let WASI_FD_FDSTAT_SET_RIGHTS: u32 = 283;
let WASI_FD_FILESTAT_GET: u32 = 292;
let WASI_FD_FILESTAT_SET_SIZE: u32 = 302;
let WASI_FD_READDIR: u32 = 315;
let WASI_FD_ADVISE: u32 = 324;
let WASI_FD_ALLOCATE: u32 = 333;
let WASI_PATH_OPEN: u32 = 349;
let WASI_PATH_FILESTAT_GET: u32 = 355;
let WASI_PATH_FILESTAT_SET_TIMES: u32 = 367;
let WASI_FD_DATASYNC: u32 = 371;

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

fn wasi_register_imports(eng: wrt::Engine&, s: wrt::Store&) -> wtype::Error {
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

    s.wasi_clock_origin = clock_ns() as! u64;
    let p_io: wtype::ValType[5] = [i32_t, i32_t, i32_t, i64_t, i32_t];
    let p_pair: wtype::ValType[3] = [i32_t, i64_t, i64_t];
    let p_size: wtype::ValType[2] = [i32_t, i64_t];
    let p_hint: wtype::ValType[4] = [i32_t, i64_t, i64_t, i32_t];
    let p_open: wtype::ValType[9] = [i32_t, i32_t, i32_t, i32_t, i32_t, i64_t, i64_t, i32_t, i32_t];
    let p_stat: wtype::ValType[5] = [i32_t, i32_t, i32_t, i32_t, i32_t];
    let p_times: wtype::ValType[7] = [i32_t, i32_t, i32_t, i32_t, i64_t, i64_t, i32_t];
    let modn: const u8[:] = "wasi_snapshot_preview1";
    // The first failure is kept and stops later registrations.
    var failed = wtype::err_ok();
    fn bind(name: const u8[:], id: u32, params: const wtype::ValType[:], results: const wtype::ValType[:]) {
        if !wtype::err_is_ok(failed) { return; }
        failed = wrt::store_add_host_func(eng, s, modn, name, wrt::HOST_WASI, id, params, results);
    }
    let p_link: wtype::ValType[7] = [i32_t, i32_t, i32_t, i32_t, i32_t, i32_t, i32_t];
    bind("proc_raise", WASI_NOSYS_BASE + 1, p1, r1);
    bind("sock_accept", WASI_NOSYS_BASE + 3, p3, r1);
    bind("sock_recv", WASI_NOSYS_BASE + 6, p_ren, r1);
    bind("sock_send", WASI_NOSYS_BASE + 5, p_stat, r1);
    bind("sock_shutdown", WASI_NOSYS_BASE + 2, p2, r1);
    bind("fd_filestat_set_times", WASI_FD_FILESTAT_SET_TIMES, p_hint, r1);
    bind("fd_renumber", WASI_FD_RENUMBER, p2, r1);
    bind("path_link", WASI_PATH_LINK, p_link, r1);
    bind("path_readlink", WASI_PATH_READLINK, p_ren, r1);
    bind("path_symlink", WASI_PATH_SYMLINK, p_stat, r1);
    bind("args_get", WASI_ARGS_GET, p2, r1);
    bind("args_sizes_get", WASI_ARGS_SIZES_GET, p2, r1);
    bind("environ_get", WASI_ENVIRON_GET, p2, r1);
    bind("environ_sizes_get", WASI_ENVIRON_SIZES_GET, p2, r1);
    bind("clock_res_get", WASI_CLOCK_RES_GET, p2, r1);
    bind("clock_time_get", WASI_CLOCK_TIME_GET, p_clk, r1);
    bind("fd_close", WASI_FD_CLOSE, p1, r1);
    bind("fd_fdstat_get", WASI_FD_FDSTAT_GET, p2, r1);
    bind("fd_prestat_get", WASI_FD_PRESTAT_GET, p2, r1);
    bind("fd_prestat_dir_name", WASI_FD_PRESTAT_DIR_NAME, p3, r1);
    bind("fd_read", WASI_FD_READ, p4, r1);
    bind("fd_write", WASI_FD_WRITE, p4, r1);
    bind("fd_pread", WASI_FD_PREAD, p_io, r1);
    bind("fd_pwrite", WASI_FD_PWRITE, p_io, r1);
    bind("fd_tell", WASI_FD_TELL, p2, r1);
    bind("fd_fdstat_set_flags", WASI_FD_FDSTAT_SET_FLAGS, p2, r1);
    bind("fd_fdstat_set_rights", WASI_FD_FDSTAT_SET_RIGHTS, p_pair, r1);
    bind("fd_filestat_get", WASI_FD_FILESTAT_GET, p2, r1);
    bind("fd_filestat_set_size", WASI_FD_FILESTAT_SET_SIZE, p_size, r1);
    bind("fd_readdir", WASI_FD_READDIR, p_io, r1);
    bind("fd_advise", WASI_FD_ADVISE, p_hint, r1);
    bind("fd_allocate", WASI_FD_ALLOCATE, p_pair, r1);
    bind("path_open", WASI_PATH_OPEN, p_open, r1);
    bind("path_filestat_get", WASI_PATH_FILESTAT_GET, p_stat, r1);
    bind("path_filestat_set_times", WASI_PATH_FILESTAT_SET_TIMES, p_times, r1);
    bind("fd_seek", WASI_FD_SEEK, p_seek, r1);
    bind("fd_sync", WASI_FD_SYNC, p1, r1);
    bind("fd_datasync", WASI_FD_DATASYNC, p1, r1);
    bind("path_create_directory", WASI_PATH_CREATE_DIR, p3, r1);
    bind("path_unlink_file", WASI_PATH_UNLINK_FILE, p3, r1);
    bind("path_remove_directory", WASI_PATH_REMOVE_DIR, p3, r1);
    bind("path_rename", WASI_PATH_RENAME, p_ren, r1);
    bind("poll_oneoff", WASI_POLL_ONEOFF, p4, r1);
    bind("proc_exit", WASI_PROC_EXIT, p1, r0);
    bind("random_get", WASI_RANDOM_GET, p2, r1);
    bind("sched_yield", WASI_SCHED_YIELD, p0, r1);
    return failed;
}

fn wasi_attach_instance(s: wrt::Store&, inst_id: i64) -> wtype::Error {
    let exported, found = wrt::store_instance_export(s, inst_id, "memory");
    if !found || exported.kind != wtype::ExternalKind.Memory {
        return wtype::err_new(wtype::ErrorKind.Link, "WASI instance export 'memory' is not a linear memory");
    }
    s.wasi_memory = exported.addr;
    return wtype::err_ok();
}

fn wasi_add_env(s: wrt::Store&, key: const u8[:], value: const u8[:]) {
    s.wasi_env_starts.push(s.wasi_env.len);
    s.wasi_env.append(key);
    s.wasi_env.push('=');
    s.wasi_env.append(value);
    s.wasi_env.push(0);
}

fn wasi_stdin_bytes(s: wrt::Store&, data: const u8[:]) {
    s.wasi_inherit_stdin = false;
    s.wasi_stdin_pos = 0;
    s.wasi_stdin.clear();
    s.wasi_stdin.append(data);
}

// The bootstrap exposes path-based operations. Restrict mutations to
// direct children of the selected preopen until directory handles exist.
fn child_path(s: const wrt::Store&, fd: u32, leaf: const u8[:], out: u8[>..]&) -> u32 {
    if fd < 3 || fd - 3 >= s.host_preopen_starts.len { return ERRNO_BADF; }
    if leaf.len == 0 { return ERRNO_NOENT; }
    if leaf == "." || leaf == ".." { return ERRNO_NOTCAPABLE; }
    for b in leaf {
        if b == 0 { return ERRNO_INVAL; }
        if b == '/' || b == 92 { return ERRNO_NOTCAPABLE; }
    }
    let i = fd - 3;
    let start = s.host_preopen_starts[i];
    let len = s.host_preopen_lens[i];
    if len == 0 { return ERRNO_BADF; }
    out.append(s.host_preopen_bytes[start..start + len]);
    if out[len - 1] != '/' { out.push('/'); }
    out.append(leaf);
    return ERRNO_SUCCESS;
}

struct IoVec {
    ptr: u32,
    len: u32,
}

fn read_iovecs(s: const wrt::Store&, mem: u32, addr: u64, count: u32, out: IoVec[>..]&) -> bool {
    if !wrt::mem_check_range(s, mem, addr, (count as u64) * 8) { return false; }
    for i in count as i64 {
        let base = addr + ((i * 8) as u64);
        let ptr, _ = wrt::mem_load_u32(s, mem, base);
        let len, _ = wrt::mem_load_u32(s, mem, base + 4);
        if !wrt::mem_check_range(s, mem, ptr, len) { return false; }
        out.push(IoVec { ptr: ptr, len: len });
    }
    return true;
}

fn wasi_dispatch(s: wrt::Store&, host_kind: u32, host_id: u32) -> wtype::Error {
    let e = dispatch_preview1(s, host_kind, host_id);
    if e.kind == wtype::ErrorKind.Trap && e.trap_code == wtype::TrapCode.MemoryOutOfBounds {
        return errno(s, ERRNO_FAULT);
    }
    return e;
}

fn dispatch_preview1(s: wrt::Store&, host_kind: u32, host_id: u32) -> wtype::Error {
    if host_kind != wrt::HOST_WASI {
        return wtype::err_new(wtype::ErrorKind.Host, "unexpected host kind for WASI");
    }


    if host_id == WASI_PROC_EXIT {
        let code = wtype::val_as_i32(s.stack.pop());
        s.wasi_exited = true;
        s.wasi_exit_code = code;
        var msg: u8[>..] = [];
        format(msg, "wasi proc_exit: ", code);
        return wtype::err_trap(wtype::TrapCode.Other, msg);
    }
    if host_id == WASI_SCHED_YIELD {
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_FD_DATASYNC { let _ = s.stack.pop(); return errno(s, ERRNO_SUCCESS); }
    if host_id >= 200 {
        for _ in (host_id % 10) as i64 { let _ = s.stack.pop(); }
        return errno(s, ERRNO_NOSYS);
    }
    if host_id > WASI_NOSYS_BASE && host_id <= WASI_NOSYS_BASE + 9 {
        for _ in (host_id - WASI_NOSYS_BASE) as i64 { let _ = s.stack.pop(); }
        return errno(s, ERRNO_NOSYS);
    }
    if s.wasi_memory < 0 || s.wasi_memory >= s.mems.len {
        return wtype::err_new(wtype::ErrorKind.Host, "WASI guest memory not attached; call WasiCtx::attach_instance or WasiCtx::set_memory");
    }
    let maddr = s.wasi_memory as u32;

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
        let size_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let count_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let e = wrt::mem_store_u32(s, maddr, count_ptr, s.wasi_env_starts.len as u32);
        if !wtype::err_is_ok(e) { return e; }
        let ew = wrt::mem_store_u32(s, maddr, size_ptr, s.wasi_env.len as u32);
        if !wtype::err_is_ok(ew) { return ew; }
        return errno(s, ERRNO_SUCCESS);
    }
    if host_id == WASI_ENVIRON_GET {
        let buf: u64 = wtype::val_as_u32(s.stack.pop());
        var ptr: u64 = wtype::val_as_u32(s.stack.pop());
        for start in s.wasi_env_starts {
            let e = wrt::mem_store_u32(s, maddr, ptr, (buf + (start as u64)) as! u32);
            if !wtype::err_is_ok(e) { return e; }
            ptr += 4;
        }
        let ew = wrt::mem_write_slice(s, maddr, buf, s.wasi_env);
        if !wtype::err_is_ok(ew) { return ew; }
        return errno(s, ERRNO_SUCCESS);
    }
    if host_id == WASI_CLOCK_RES_GET || host_id == WASI_CLOCK_TIME_GET {
        let ptr: u64 = wtype::val_as_u32(s.stack.pop());
        if host_id == WASI_CLOCK_TIME_GET { let _ = s.stack.pop(); }
        let id = wtype::val_as_u32(s.stack.pop());
        if id > 3 { return errno(s, ERRNO_INVAL); }
        var ns = s.wasi_resolution;
        if !s.wasi_virtual_clock && host_id == WASI_CLOCK_RES_GET { ns = system_resolution_ns(id); }
        if host_id == WASI_CLOCK_TIME_GET {
            ns = wasi_peek_time(s, id);
            if s.wasi_virtual_clock { wasi_advance(s, s.wasi_auto_step); }
        }
        let e = wrt::mem_store_u64(s, maddr, ptr, ns);
        if !wtype::err_is_ok(e) { return e; }
        return errno(s, ERRNO_SUCCESS);
    }
    if host_id == WASI_FD_WRITE {
        let nwritten_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let iovs_len = wtype::val_as_u32(s.stack.pop());
        let iovs_ptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        var iovs: IoVec[>..] = [];
        if !read_iovecs(s, maddr, iovs_ptr, iovs_len, iovs) { return errno(s, ERRNO_FAULT); }
        if fd == 0 { return errno(s, ERRNO_NOTCAPABLE); }
        if fd != 1 && fd != 2 {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        var total: u32 = 0;
        var buf: u8[>..] = [];
        for iov in iovs {
            let ptr = iov.ptr;
            let ln = iov.len;
            buf.clear();
            let er = wrt::mem_read_slice(s, maddr, ptr, ln, buf);
            if !wtype::err_is_ok(er) { return er; }
            let mode = if fd == 1 { s.wasi_stdout_mode } else { s.wasi_stderr_mode };
            if s.host_capture_stdio && mode == 0 {
                let limit = if fd == 1 { s.wasi_stdout_limit } else { s.wasi_stderr_limit };
                let used = if fd == 1 { s.host_stdout.len } else { s.host_stderr.len };
                if limit >= 0 && buf.len > limit - used { return errno(s, ERRNO_NOSPC); }
                if fd == 1 { s.host_stdout.append(buf); } else { s.host_stderr.append(buf); }
            } else if !s.host_capture_stdio || mode == 2 {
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
        var iovs: IoVec[>..] = [];
        if !read_iovecs(s, maddr, iovs_ptr, iovs_len, iovs) { return errno(s, ERRNO_FAULT); }
        if fd == 1 || fd == 2 { return errno(s, ERRNO_NOTCAPABLE); }
        if fd != 0 {
            s.stack.push(wtype::val_u32(ERRNO_BADF));
            return wtype::err_ok();
        }
        var total: u32 = 0;
        var chunk: u8[>..] = [];
        for iov in iovs {
            let ptr = iov.ptr;
            let ln = iov.len;
            chunk.clear();
            if ln > 0 {
                if s.wasi_inherit_stdin {
                    let _ = read_stdin(chunk, ln);
                } else {
                    let left = s.wasi_stdin.len - s.wasi_stdin_pos;
                    let n = if ln < left { ln as i64 } else { left };
                    chunk.append(s.wasi_stdin[s.wasi_stdin_pos..s.wasi_stdin_pos + n]);
                    s.wasi_stdin_pos += n;
                }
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
        let e = wrt::mem_store_u64(s, maddr, out_ptr, (s.host_preopen_lens[idx] as u64) << 32);
        if !wtype::err_is_ok(e) { return e; }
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
        if plen < ln { return errno(s, ERRNO_NAMETOOLONG); }
        let e = wrt::mem_write_slice(s, maddr, pptr, s.host_preopen_bytes[st..st + ln]);
        if !wtype::err_is_ok(e) { return e; }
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
        if !wrt::mem_check_range(s, maddr, out_ptr, 24) { return errno(s, ERRNO_FAULT); }
        for k in 0..24 { let _ = wrt::mem_store_u8(s, maddr, out_ptr + (k as u64), 0); }
        let ftype: u8 = if fd <= 2 { 2 } else { 3 }; // CHARACTER_DEVICE or DIRECTORY
        let _ = wrt::mem_store_u8(s, maddr, out_ptr, ftype);
        s.stack.push(wtype::val_u32(ERRNO_SUCCESS));
        return wtype::err_ok();
    }
    if host_id == WASI_RANDOM_GET {
        let ln = wtype::val_as_u32(s.stack.pop()) as i64;
        let ptr: u64 = wtype::val_as_u32(s.stack.pop());
        if !wrt::mem_check_range(s, maddr, ptr, ln as u64) { return errno(s, ERRNO_FAULT); }
        var buf: u8[>..] = [];
        buf.resize(ln, 0);
        if !wasi_random_fill(s, buf) { return errno(s, ERRNO_IO); }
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
    if host_id == WASI_FD_SEEK || host_id == WASI_FD_TELL {
        let _ = s.stack.pop();
        if host_id == WASI_FD_SEEK { let _ = s.stack.pop(); let _ = s.stack.pop(); }
        let fd = wtype::val_as_u32(s.stack.pop());
        return errno(s, if fd < 3 { ERRNO_SPIPE } else { ERRNO_BADF });
    }
    if host_id == WASI_PATH_CREATE_DIR || host_id == WASI_PATH_UNLINK_FILE || host_id == WASI_PATH_REMOVE_DIR {
        let plen = wtype::val_as_u32(s.stack.pop());
        let pptr: u64 = wtype::val_as_u32(s.stack.pop());
        let fd = wtype::val_as_u32(s.stack.pop());
        var leaf: u8[>..] = [];
        let er = wrt::mem_read_slice(s, maddr, pptr, plen, leaf);
        if !wtype::err_is_ok(er) { return er; }
        var path: u8[>..] = [];
        let code = child_path(s, fd, leaf, path);
        if code != ERRNO_SUCCESS { return errno(s, code); }
        if host_id == WASI_PATH_CREATE_DIR && is_dir(path) { return errno(s, ERRNO_EXIST); }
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
        var src: u8[>..] = [];
        var dst: u8[>..] = [];
        let from_code = child_path(s, _ofd, old_p, src);
        if from_code != ERRNO_SUCCESS { return errno(s, from_code); }
        let to_code = child_path(s, _nfd, new_p, dst);
        if to_code != ERRNO_SUCCESS { return errno(s, to_code); }
        let ok = rename_file(src, dst);
        s.stack.push(wtype::val_u32(if ok { ERRNO_SUCCESS } else { ERRNO_IO }));
        return wtype::err_ok();
    }
    if host_id == WASI_POLL_ONEOFF { return poll_oneoff(s, maddr); }
    return wtype::err_new(wtype::ErrorKind.Host, "unknown WASI function");
}
