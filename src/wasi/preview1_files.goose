namespace wwasi;

import std;
import binary;
import dictionary;
import types.types;
import types.error;
import decode.reader;
import runtime.store;
import wasi.native;
import wasi.host_system;
import wasi.directory;
import wasi.clock;
import wasi.errors;
import wasi.preview1;

// Guest numbers are independent of Linux fds. Keep positional I/O on the
// original open file description even when FD_APPEND is toggled on and off.
struct P1File {
    fd: i64 = -1,
    append_fd: i64 = -1,
    write_through: bool = false,
    stdio: i64 = -1,
    base: u64 = 0,
    inherit: u64 = 0,
    flags: u64 = 0,
    cursor: u64 = 0,
    directory_cookie: u64 = 2,
    directory_offset: i64 = 0,
    directory: bool = false,
    writable: bool = false,
    name: i64 = -1,
    length: i64 = 0,
}

root struct Preview1Files {
    standalone: bool = false,
    table: dictionary<u32, P1File> = dictionary<u32, P1File> {},
    names: u8[>..] = [],
    next: u32 = 3,
    initialized: bool = false,
}

fn p1_file_rights(write: bool) -> u64 {
    // READ, SEEK, TELL, ADVISE, FILESTAT_GET, POLL plus optional write rights.
    let read: u64 = 0xa6 | (1 << 21) | (1 << 27);
    return if write { read | 0x159 | (3 << 22) } else { read };
}

fn p1_dir_rights(write: bool) -> u64 {
    // OPEN, READDIR, READLINK, PATH_FILESTAT_GET, FD_FILESTAT_GET.
    let read: u64 = 0xe000 | (1 << 18) | (1 << 21);
    return if write { read | 0x1e00 | (3 << 16) | (3 << 19) | (15 << 23) } else { read };
}

fn p1_close(f: P1File) {
    if f.fd >= 0 { let _ = native_ctl(f.fd, 0, 0); }
    if f.append_fd >= 0 { let _ = native_ctl(f.append_fd, 0, 0); }
}

fn p1_close_all(files: Preview1Files&) {
    files.table.each() { id, f => let _ = id; p1_close(f); };
    files.table.clear();
    files.names.clear();
    files.next = 3;
    files.initialized = false;
}

// Standard streams live in the same guest table as files so that dropping,
// moving and narrowing them never changes the runner's own descriptors.
fn p1_init(files: Preview1Files&) {
    if files.initialized { return; }
    for i in 3 {
        let rights: u64 = (1 << 21) | (1 << 27) | (if i == 0 { 2 } else { 64 });
        let _ = files.table.insert(i as u32, P1File { stdio: i, base: rights, .. });
    }
    files.initialized = true;
}

fn p1_insert(files: Preview1Files&, f: P1File) -> u32 {
    p1_init(files);
    if files.table.count >= 4096 { p1_close(f); return 0; }
    while files.table.contains(files.next) && files.next < 0xffffffff { files.next += 1; }
    let id = files.next;
    if files.table.contains(id) { p1_close(f); return 0; }
    let _ = files.table.insert(id, f);
    if id < 0xffffffff { files.next += 1; }
    return id;
}

fn p1_preopen(files: Preview1Files&, fd: i64, name: const u8[:], write: bool) -> bool {
    if fd < 0 { return false; }
    let base = p1_dir_rights(write);
    let id = p1_insert(files, P1File { fd: fd, base: base, inherit: base | p1_file_rights(write),
        directory: true, writable: write, name: files.names.len, length: name.len, .. });
    if id == 0 { return false; }
    files.names.append(name);
    return true;
}

fn p1_mount(files: Preview1Files&, host: const u8[:], guest: const u8[:], write: bool) -> bool {
    return p1_preopen(files, native_preopen(host), guest, write);
}

fn p1_errno(rc: i64) -> u32 {
    if rc >= 0 { return 0; }
    // Linux errno -> wasi_snapshot_preview1 errno.
    if rc == -1 { return ERRNO_NOTCAPABLE; }
    if rc == -2 { return ERRNO_NOENT; }
    if rc == -9 { return ERRNO_BADF; }
    if rc == -11 { return 6; }
    if rc == -13 { return 2; }
    if rc == -16 { return 10; }
    if rc == -17 { return ERRNO_EXIST; }
    if rc == -18 { return 75; }
    if rc == -20 { return 54; }
    if rc == -21 { return 31; }
    if rc == -22 { return ERRNO_INVAL; }
    if rc == -24 { return 33; }
    if rc == -27 { return 22; }
    if rc == -28 { return ERRNO_NOSPC; }
    if rc == -30 { return 69; }
    if rc == -36 { return ERRNO_NAMETOOLONG; }
    if rc == -38 { return ERRNO_NOSYS; }
    if rc == -39 { return 55; }
    if rc == -40 { return 32; }
    if rc == -75 { return 61; }
    if rc == -95 { return 58; }
    return ERRNO_IO;
}

fn p1_get(files: Preview1Files&, id: u32) -> P1File {
    let entry = files.table.get(id);
    if entry { return entry; }
    return P1File {};
}

fn p1_put(s: wrt::Store&, mem: u32, ptr: u64, bytes: const u8[:]) -> u32 {
    let e = wrt::mem_write_slice(s, mem, ptr, bytes);
    return if wtype::err_is_ok(e) { 0 } else { ERRNO_FAULT };
}

fn p1_word(s: wrt::Store&, mem: u32, ptr: u64, n: u32) -> u32 {
    let e = wrt::mem_store_u32(s, mem, ptr, n);
    return if wtype::err_is_ok(e) { 0 } else { ERRNO_FAULT };
}

fn p1_path(s: const wrt::Store&, mem: u32, ptr: u64, n: u64, path: u8[>..]&, literal: bool) -> u32 {
    if n > 65536 { return ERRNO_NAMETOOLONG; }
    let e = wrt::mem_read_slice(s, mem, ptr, n, path);
    if !wtype::err_is_ok(e) { return ERRNO_FAULT; }
    if !wdec::is_valid_utf8(path) { return 25; }
    if WINDOWS_PATHS {
        for i in path.len { if path[i] == 92 { path[i] = '/'; } }
        if path.len >= 2 && path[1] == ':' &&
            ((path[0] >= 'a' && path[0] <= 'z') || (path[0] >= 'A' && path[0] <= 'Z')) { return ERRNO_NOTCAPABLE; }
    }
    if literal { return 0; }
    if path.len == 0 { return ERRNO_NOENT; }
    if path[0] == '/' { return ERRNO_NOTCAPABLE; }
    // Rust diagnoses a lexical escape even if an earlier component is
    // missing. The native lookup still checks the resolved path independently.
    var depth: i64 = 0;
    var start: i64 = 0;
    for i in path.len+1 {
        if i < path.len && path[i] == 0 { return ERRNO_INVAL; }
        if i < path.len && path[i] == 92 { return ERRNO_NOTCAPABLE; }
        if i == path.len || path[i] == '/' {
            let part = path[start..i];
            if part == ".." {
                if depth == 0 { return ERRNO_NOTCAPABLE; }
                depth -= 1;
            } else if part.len > 0 && part != "." { depth += 1; }
            start = i+1;
        }
    }
    return 0;
}

fn p1_kind(mode: u64) -> u8 {
    let kinds: u8[16] = [0,0,2,0,3,0,1,0,4,0,7,0,6,0,0,0];
    return kinds[mode & 15];
}

fn p1_stat(fd: i64, fields: u64[18]&) -> u32 {
    var buf: u8[144] = [0; 144];
    let rc = native_read(buf, fd, 0, 3);
    if rc < 0 { return p1_errno(rc); }
    for i in 18 {
        let v, _ = binary::read_u64le(buf, 8*i);
        fields[i] = v;
    }
    return 0;
}

fn p1_flags(f: P1File&, flags: u64) -> u32 {
    if flags > 31 { return ERRNO_INVAL; }
    if f.stdio < 0 && !SUPPORTS_RSYNC && (flags & 8) != 0 { return 58; }
    // A Windows handle opened with FILE_WRITE_THROUGH cannot turn it
    // off. Validate before mutating the flags or making an append copy.
    if f.write_through && (flags & 18) == 0 { return 58; }
    if (flags & 1) != 0 && (f.base & 64) != 0 && f.append_fd < 0 {
        let fd = native_ctl(f.fd, 5, 0);
        if fd < 0 { return p1_errno(fd); }
        f.append_fd = fd;
    }
    f.flags = flags;
    return 0;
}

fn p1_open(files: Preview1Files&, s: wrt::Store&, mem: u32, parent: P1File, a: const u64[:]) -> u32 {
    let flags = a[4];
    let base = a[5];
    if flags > 65535 || a[7] > 31 { return ERRNO_INVAL; }
    var path: u8[>..] = [];
    let err = p1_path(s, mem, a[2], a[3], path, false);
    if err != 0 { return err; }
    let dir = (flags & 2) != 0;
    if dir && (flags & 13) != 0 { return ERRNO_INVAL; }
    if !parent.directory { return 54; }
    if (parent.base & (1 << 13)) == 0 { return ERRNO_NOTCAPABLE; }
    if (flags & 1) != 0 && (parent.base & (1 << 10)) == 0 { return ERRNO_NOTCAPABLE; }
    if (flags & 8) != 0 && (parent.base & (1 << 19)) == 0 { return ERRNO_NOTCAPABLE; }
    let write = !dir && ((base & 0xc00151) != 0 || (flags & 9) != 0);
    if write && !parent.writable { return ERRNO_NOTCAPABLE; }
    if !wrt::mem_check_range(s, mem, a[8], 4) { return ERRNO_FAULT; }
    // Check RSYNC before opening, creating or truncating the path.
    if !SUPPORTS_RSYNC && (a[7] & 8) != 0 { return 58; }
    let write_through = WINDOWS_PATHS && (a[7] & 18) != 0;
    var mode: i64 = 0x800;
    if write_through { mode |= 0x1000; }
    if (a[1] & 1) == 0 { mode |= 0x20000; }
    if dir { mode |= 65536; }
    if write { mode |= if (base & 2) != 0 { 2 } else { 1 }; }
    if (flags & 1) != 0 {
        mode |= 64;
        if (flags & 4) != 0 { mode |= 128; }
    }
    if (flags & 8) != 0 { mode |= 512; }
    let fd = native_open(path, parent.fd, mode);
    if (fd == -40 || fd == -17) && (a[1] & 1) == 0 {
        // Distinguish an escaping link from an internal link without opening for write.
        let check = native_open(path, parent.fd, 0x200000);
        if check == -1 { return ERRNO_NOTCAPABLE; }
        if check >= 0 { let _ = native_ctl(check, 0, 0); }
    }
    if fd < 0 { return p1_errno(fd); }
    var stat: u64[18] = [0; 18];
    let status = p1_stat(fd, stat);
    if status != 0 { let _ = native_ctl(fd, 0, 0); return status; }
    let directory = p1_kind(stat[3] >> 12) == 3;
    let allowed = if directory { p1_dir_rights(parent.writable) } else { p1_file_rights(parent.writable) };
    var f = P1File { fd: fd, write_through: write_through,
        base: base & parent.inherit & allowed, inherit: a[6] & parent.inherit, directory: directory, writable: parent.writable, .. };
    let code = p1_flags(f, a[7]);
    if code != 0 { p1_close(f); return code; }
    let id = p1_insert(files, f);
    if id == 0 { return 33; }
    return p1_word(s, mem, a[8], id);
}

fn p1_io(s: wrt::Store&, mem: u32, f: P1File&, op: u32, a: const u64[:]) -> u32 {
    let write = op == WASI_FD_WRITE || op == WASI_FD_PWRITE;
    let positional = op == WASI_FD_PREAD || op == WASI_FD_PWRITE;
    let append = op == WASI_FD_WRITE && (f.flags & 1) != 0;
    let fd = if append { f.append_fd } else { f.fd };
    var iovs: IoVec[>..] = [];
    if !read_iovecs(s, mem, a[1], a[2] as u32, iovs) { return ERRNO_FAULT; }
    if (f.base & (if write { 64 } else { 2 })) == 0 { return ERRNO_NOTCAPABLE; }
    if positional && (f.base & 4) == 0 { return ERRNO_NOTCAPABLE; }
    var offset = if positional { a[3] } else { f.cursor };
    var count: u32 = 0;
    var buf: u8[>..] = [];
    var done = false;
    for iov in iovs {
        var ptr: u64 = iov.ptr;
        var left: i64 = iov.len;
        while left > 0 && !done {
            let step = if left > 4096 { 4096 } else { left };
            buf.clear();
            var n: i64 = 0;
            if write {
                let _ = wrt::mem_read_slice(s, mem, ptr, step as u64, buf);
                n = native_write(buf, fd, offset as! i64, if append { 1 } else { 0 });
            } else {
                buf.resize(step, 0);
                n = native_read(buf, fd, offset as! i64, 0);
                if n > 0 { let _ = wrt::mem_write_slice(s, mem, ptr, buf[..n]); }
            }
            if n == -4 { continue; }
            if n < 0 { return p1_errno(n); }
            count += n as u32;
            ptr += n as u64;
            offset += n as u64;
            left -= n;
            if n < step { done = true; }
        }
        if done { break; }
    }
    if !positional {
        if append && count != 0 {
            let pos = native_ctl(fd, 6, 0);
            if pos >= 0 { offset = pos as u64; }
        }
        f.cursor = offset;
    }
    if write && !f.write_through && (f.flags & 18) != 0 {
        let rc = native_ctl(fd, if (f.flags & 16) != 0 { 3 } else { 4 }, 0);
        if rc < 0 { return p1_errno(rc); }
    }
    return p1_word(s, mem, a[if positional { 4 } else { 3 }], count);
}

fn p1_seek(s: wrt::Store&, mem: u32, f: P1File&, op: u32, a: const u64[:]) -> u32 {
    let seek = op == WASI_FD_SEEK;
    if (f.base & (if seek { 4 } else { 32 })) == 0 { return ERRNO_NOTCAPABLE; }
    if seek {
        var base: u64 = 0;
        if a[2] == 1 { base = f.cursor; }
        else if a[2] == 2 {
            var fields: u64[18] = [0; 18];
            let e = p1_stat(f.fd, fields);
            if e != 0 { return e; }
            base = fields[6];
        } else if a[2] != 0 { return ERRNO_INVAL; }
        let pos = base+a[1];
        if pos > 0x7fffffffffffffff { return ERRNO_INVAL; }
        f.cursor = pos;
    }
    let status = wrt::mem_store_u64(s, mem, a[if seek { 3 } else { 1 }], f.cursor);
    return if wtype::err_is_ok(status) { 0 } else { ERRNO_FAULT };
}

fn p1_metadata(s: wrt::Store&, mem: u32, fd: i64, ptr: u64) -> u32 {
    var fields: u64[18] = [0; 18];
    let e = p1_stat(fd, fields);
    if e != 0 { return e; }
    var buf: u8[>..] = [];
    binary::write_u64le(buf, fields[0]);
    binary::write_u64le(buf, fields[1]);
    binary::write_u64le(buf, p1_kind(fields[3] >> 12));
    binary::write_u64le(buf, fields[2]);
    binary::write_u64le(buf, fields[6]);
    for i in [9,11,13] {
        let sec = fields[i];
        let time: u64 = if sec > 0x7fffffffffffffff { 0 } else if sec > 18446744073 { 0xffffffffffffffff }
                        else { advance_ns(sec*1000000000, fields[i+1]) };
        binary::write_u64le(buf, time);
    }
    return p1_put(s, mem, ptr, buf);
}

fn p1_times(s: const wrt::Store&, fd: i64, a: const u64[:]) -> u32 {
    if a[2] > 15 { return ERRNO_INVAL; }
    var buf: u8[>..] = [];
    let now = wasi_peek_time(s, 0);
    for i in 2 {
        let flag = (a[2] >> (2*i)) & 3;
        if flag == 3 { return ERRNO_INVAL; }
        let ns = if flag == 2 { now } else { a[i] };
        binary::write_u64le(buf, ns/1000000000);
        binary::write_u64le(buf, if flag == 0 { 1073741822 } else { ns%1000000000 });
    }
    return p1_errno(native_write(buf, fd, 0, 2));
}

fn p1_path_op(files: Preview1Files&, s: wrt::Store&, mem: u32, f: P1File, op: u32, a: const u64[:]) -> u32 {
    let link = op == WASI_PATH_LINK;
    let sym = op == WASI_PATH_SYMLINK;
    let at = op == WASI_PATH_FILESTAT_GET || op == WASI_PATH_FILESTAT_SET_TIMES;
    let i: i64 = if sym { 0 } else if at || link { 2 } else { 1 };
    var path: u8[>..] = [];
    let e = p1_path(s, mem, a[i], a[i+1], path, sym);
    if e != 0 { return e; }
    if !f.directory { return 54; }
    if at || op == WASI_PATH_READLINK {
        let times = op == WASI_PATH_FILESTAT_SET_TIMES;
        let need: u64 = if times { 1 << 20 } else if at { 1 << 18 } else { 1 << 15 };
        if (f.base & need) == 0 { return ERRNO_NOTCAPABLE; }
        let follow = at && (a[1] & 1) != 0;
        let fd = native_open(path, f.fd, if follow { 0x200000 } else { 0x220000 });
        if fd < 0 { return p1_errno(fd); }
        var code: u32 = 0;
        if times {
            var fields: u64[18] = [0; 18];
            code = p1_stat(fd, fields);
            if code == 0 {
                // The standalone Preview 1 API rejects nofollow symlink timestamps.
                if files.standalone && p1_kind(fields[3] >> 12) == 7 { code = 58; }
                else { code = p1_times(s, fd, a[4..]); }
            }
        } else if at { code = p1_metadata(s, mem, fd, a[4]); }
        else {
            var buf: u8[4096] = [0; 4096];
            let size = native_readlink(f.fd,path,fd,buf);
            if !wrt::mem_check_range(s, mem, a[3], a[4]) { code = ERRNO_FAULT; }
            else if size < 0 { code = p1_errno(size); }
            else if buf[0] == '/' { code = ERRNO_NOTCAPABLE; }
            else {
                let n = if size < (a[4] as i64) { size } else { a[4] as i64 };
                code = p1_put(s, mem, a[3], buf[..n]);
                if code == 0 { code = p1_word(s, mem, a[5], n as u32); }
            }
        }
        let _ = native_ctl(fd, 0, 0);
        return code;
    }
    if link || sym || op == WASI_PATH_RENAME {
        let j: i64 = if link { 4 } else if sym { 2 } else { 3 };
        var dest: u8[>..] = [];
        let err = p1_path(s, mem, a[j+1], a[j+2], dest, false);
        if err != 0 { return err; }
        let other = p1_get(files, a[j] as u32);
        if other.fd < 0 && other.stdio < 0 { return ERRNO_BADF; }
        if !other.directory { return 54; }
        let source: u64 = if link { 1 << 11 } else if sym { 1 << 24 } else { 1 << 16 };
        let target = if sym { source } else { source << 1 };
        if (f.base & source) == 0 || (other.base & target) == 0 { return ERRNO_NOTCAPABLE; }
        let action: i64 = if sym { 6 } else if !link { 3 } else if (a[1] & 1) != 0 { 5 } else { 4 };
        return p1_errno(native_mutate(path, dest, f.fd, other.fd, action));
    }
    let create = op == WASI_PATH_CREATE_DIR;
    let remove = op == WASI_PATH_REMOVE_DIR;
    let need: u64 = if create { 1 << 9 } else if remove { 1 << 25 } else { 1 << 26 };
    if (f.base & need) == 0 { return ERRNO_NOTCAPABLE; }
    if path == "." { return if create { ERRNO_EXIST } else if remove { 10 } else { 31 }; }
    return p1_errno(native_mutate(path, "", f.fd, -1, if create { 0 } else if remove { 1 } else { 2 }));
}

fn p1_control(s: wrt::Store&, mem: u32, f: P1File&, op: u32, a: const u64[:]) -> u32 {
    if op == WASI_FD_FDSTAT_GET {
        var buf: u8[>..] = [];
        binary::write_u16le(buf, if f.stdio >= 0 { 2 } else if f.directory { 3 } else { 4 });
        binary::write_u16le(buf, f.flags as u16);
        binary::write_u32le(buf, 0);
        binary::write_u64le(buf, f.base);
        binary::write_u64le(buf, f.inherit);
        return p1_put(s, mem, a[1], buf);
    }
    if op == WASI_FD_FDSTAT_SET_RIGHTS {
        if (a[1] & f.base) != a[1] || (a[2] & f.inherit) != a[2] { return ERRNO_NOTCAPABLE; }
        f.base = a[1];
        f.inherit = a[2];
        return 0;
    }
    if op == WASI_FD_FDSTAT_SET_FLAGS {
        if f.directory { return 31; }
        if (f.base & 8) == 0 { return ERRNO_NOTCAPABLE; }
        return p1_flags(f, a[1]);
    }
    if op == WASI_FD_FILESTAT_GET {
        if (f.base & (1 << 21)) == 0 { return ERRNO_NOTCAPABLE; }
        if f.stdio >= 0 {
            var stat: u8[64] = [0; 64];
            stat[16] = 2;
            stat[24] = 1;
            return p1_put(s, mem, a[1], stat);
        }
        return p1_metadata(s, mem, f.fd, a[1]);
    }
    if op == WASI_FD_FILESTAT_SET_TIMES {
        if (f.base & (1 << 23)) == 0 { return ERRNO_NOTCAPABLE; }
        return p1_times(s, f.fd, a[1..]);
    }
    if op == WASI_FD_FILESTAT_SET_SIZE {
        if (f.base & (1 << 22)) == 0 { return ERRNO_NOTCAPABLE; }
        return p1_errno(native_ctl(f.fd, 2, a[1] as! i64));
    }
    if op == WASI_FD_ALLOCATE {
        let end = a[1]+a[2];
        if end < a[1] { return 22; }
        if (f.base & 256) == 0 { return ERRNO_NOTCAPABLE; }
        var fields: u64[18] = [0; 18];
        let code = p1_stat(f.fd, fields);
        if code != 0 || end <= fields[6] { return code; }
        return p1_errno(native_ctl(f.fd, 2, end as! i64));
    }
    if op == WASI_FD_ADVISE {
        if a[3] > 5 { return ERRNO_INVAL; }
        return if (f.base & 128) == 0 { ERRNO_NOTCAPABLE } else { 0 };
    }
    if op == WASI_FD_SYNC || op == WASI_FD_DATASYNC {
        let full = op == WASI_FD_SYNC;
        if (f.base & (if full { 16 } else { 1 })) == 0 { return ERRNO_NOTCAPABLE; }
        return p1_errno(native_ctl(f.fd, if full { 3 } else { 4 }, 0));
    }
    return ERRNO_NOSYS;
}

fn p1_dispatch(files: Preview1Files&, s: wrt::Store&, mem: u32, op: u32, a: const u64[:]) -> u32 {
    let fd = a[if op == WASI_PATH_SYMLINK { 2 } else { 0 }] as u32;
    var f = p1_get(files, fd);
    if f.fd < 0 && f.stdio < 0 { return ERRNO_BADF; }
    if op == WASI_FD_CLOSE {
        let _ = files.table.remove(fd);
        p1_close(f);
        return 0;
    }
    if op == WASI_FD_RENUMBER {
        let to = a[1] as u32;
        if to == fd { return 0; }
        p1_close(p1_get(files, to));
        let _ = files.table.remove(fd);
        let _ = files.table.insert(to, f);
        return 0;
    }
    if op == WASI_FD_PRESTAT_GET || op == WASI_FD_PRESTAT_DIR_NAME {
        if f.name < 0 { return ERRNO_BADF; }
        if op == WASI_FD_PRESTAT_GET {
            let e = wrt::mem_store_u64(s, mem, a[1], (f.length as u64) << 32);
            return if wtype::err_is_ok(e) { 0 } else { ERRNO_FAULT };
        }
        if a[2] < (f.length as u64) { return ERRNO_NAMETOOLONG; }
        return p1_put(s, mem, a[1], files.names[f.name..f.name+f.length]);
    }
    if op == WASI_FD_READDIR {
        let status = p1_readdir(s,mem,f,a,files.standalone);
        let _ = files.table.insert(fd,f);
        return status;
    }
    if op == WASI_PATH_OPEN { return p1_open(files, s, mem, f, a); }
    if (op >= WASI_PATH_CREATE_DIR && op <= WASI_PATH_RENAME)
        || op == WASI_PATH_LINK || op == WASI_PATH_SYMLINK || op == WASI_PATH_READLINK
        || op == WASI_PATH_FILESTAT_GET || op == WASI_PATH_FILESTAT_SET_TIMES {
        return p1_path_op(files, s, mem, f, op, a);
    }
    var code: u32 = 0;
    if op == WASI_FD_READ || op == WASI_FD_WRITE || op == WASI_FD_PREAD || op == WASI_FD_PWRITE {
        if f.stdio >= 0 { return ERRNO_SPIPE; }
        code = p1_io(s, mem, f, op, a);
    } else if op == WASI_FD_SEEK || op == WASI_FD_TELL {
        if f.stdio >= 0 { return ERRNO_SPIPE; }
        code = p1_seek(s, mem, f, op, a);
    } else { code = p1_control(s, mem, f, op, a); }
    let _ = files.table.insert(fd, f);
    return code;
}

fn p1_event(files: Preview1Files&, s: const wrt::Store&, event: PollEvent, id: u32) -> PollEvent {
    let f = p1_get(files, id);
    var ev = event;
    let need: u64 = (1 << 27) | (if ev.tag == 1 { 2 } else { 64 });
    if f.fd < 0 && f.stdio < 0 { ev.error = ERRNO_BADF; }
    else if (f.base & need) != need { ev.error = ERRNO_NOTCAPABLE; }
    else if f.stdio >= 0 {
        let mode = if f.stdio == 1 { s.wasi_stdout_mode } else { s.wasi_stderr_mode };
        let inherited = if f.stdio == 0 { s.wasi_inherit_stdin } else { !s.host_capture_stdio || mode == 2 };
        if !files.standalone && inherited && native_store_cpu() >= 0 { ev.fd = f.stdio; }
        else { return stdio_event(s, ev, f.stdio as u32); }
    }
    else if ev.tag == 2 { ev.nbytes = 65536; }
    else {
        var stat: u64[18] = [0; 18];
        if p1_stat(f.fd, stat) == 0 && stat[6] > f.cursor { ev.nbytes = stat[6]-f.cursor; }
        else { ev.flags = 1; }
    }
    return ev;
}

fn wasi_dispatch_files(files: Preview1Files&, s: wrt::Store&, kind: u32, op: u32) -> wtype::Error {
    if s.host_preopen_starts.len != 0 || kind != wrt::HOST_WASI || s.wasi_memory < 0 || s.wasi_memory >= s.mems.len {
        return wasi_dispatch(s, kind, op);
    }
    p1_init(files);
    if op == WASI_POLL_ONEOFF {
        return poll_with(s, s.wasi_memory as u32) { ev, id => p1_event(files, s, ev, id) };
    }
    var count: i64 = 0;
    if op >= 200 { count = op % 10; }
    else if op >= WASI_FD_CLOSE && op <= WASI_PATH_RENAME {
        let sizes: i64[12] = [1,2,2,3,4,4,4,1,3,3,3,6];
        count = sizes[op-WASI_FD_CLOSE];
    } else if op == WASI_FD_TELL { count = 2; }
    if count == 0 { return wasi_dispatch(s, kind, op); }
    if op == WASI_FD_READ || op == WASI_FD_WRITE {
        let index = s.stack.len-count;
        let f = p1_get(files, wtype::val_as_u32(s.stack[index]));
        if f.stdio >= 0 {
            let need: u64 = if op == WASI_FD_READ { 2 } else { 64 };
            if (f.base & need) == 0 {
                for _ in count { let _ = s.stack.pop(); }
                return errno(s, ERRNO_NOTCAPABLE);
            }
            s.stack[index] = wtype::val_u32(f.stdio as u32);
            return wasi_dispatch(s, kind, op);
        }
    }
    var a: u64[9] = [0; 9];
    for i in count { a[count-1-i] = wtype::val_as_u64(s.stack.pop()); }
    let code = p1_dispatch(files, s, s.wasi_memory as u32, op, a[..count]);
    return errno(s, code);
}

// Independent of the original guest descriptor after open. Pass the
// cursor by reference and close early if the caller stops before EOF.
struct DirReadCursor {
    fd: i64 = -1,
    stream: DirectoryCursor = DirectoryCursor {},
}

struct DirReadEntry {
    start: i64,
    end: i64,
    filetype: u8,
}

fn open_dir_cursor(files: Preview1Files&, id: u32, cursor: DirReadCursor&) -> u32 {
    if !files.table.contains(id) { return ERRNO_BADF; }
    let f = p1_get(files,id);
    if !f.directory { return 54; }
    if (f.base & (1 << 14)) == 0 { return ERRNO_NOTCAPABLE; }
    let fd = native_open(".",f.fd,65536);
    if fd < 0 { return p1_errno(fd); }
    close_dir_cursor(cursor);
    cursor.fd = fd;
    cursor.stream.pos = 0;
    cursor.stream.end = 0;
    return 0;
}

fn close_dir_cursor(cursor: DirReadCursor&) {
    if cursor.fd >= 0 { let _ = native_ctl(cursor.fd,0,0); }
    cursor.fd = -1;
}

// Each call replaces both output buffers. Charge 24 bytes of metadata
// and the original name length before checking the byte threshold.
// Even zero-sized limits admit one record so a caller can make progress.
fn read_batch(cursor: DirReadCursor&, max_entries: u64, max_bytes: u64,
    entries: DirReadEntry[>..]&, names: u8[>..]&) -> bool,u32 {
    entries.clear();
    names.clear();
    if cursor.fd < 0 { return true,0; }
    var used: u64 = 0;
    loop {
        let rec,rc = directory_next(cursor.stream,cursor.fd);
        if rc <= 0 {
            close_dir_cursor(cursor);
            if rc < 0 { entries.clear(); names.clear(); return false,p1_errno(rc); }
            return true,0;
        }
        let start = names.len;
        wdec::append_lossy_utf8(cursor.stream.data[rec.start..rec.end],names);
        entries.push(DirReadEntry { start,names.len,p1_kind(rec.mode) });
        used += 24+((rec.end-rec.start) as u64);
        if (entries.len as u64) >= max_entries || used >= max_bytes { return false,0; }
    }
}

struct P1Entry {
    ino: u64,
    kind: u8,
    start: i64,
    end: i64,
}

fn p1_sorted(fd: i64, f: P1File, cookie: u64, cap: i64, buf: u8[>..]&) -> u32 {
    var stat: u64[18] = [0; 18];
    let e = p1_stat(f.fd, stat);
    if e != 0 { return e; }
    // Both special names describe the guest root. Do not expose the host
    // parent's inode. Subsequent cookies index the sorted byte names.
    var entries: P1Entry[>..] = [];
    var names: u8[>..] = "...";
    for i in 2 { entries.push(P1Entry { ino: stat[1], kind: 3, start: i, end: 2*i+1 }); }
    var cursor = DirectoryCursor {};
    loop {
        let rec,rc = directory_next(cursor,fd);
        if rc < 0 { return p1_errno(rc); }
        if rc == 0 { break; }
        let start = names.len;
        names.append(cursor.data[rec.start..rec.end]);
        entries.push(P1Entry { rec.ino,p1_kind(rec.mode),start,names.len });
    }
    // Shell sort avoids pulling a generic std::sort instantiation into WASI hosts.
    var gap = (entries.len - 2) / 2;
    while gap > 0 {
        for i in 2 + gap..entries.len {
            let item = entries[i];
            var j = i;
            while j >= 2 + gap && compare(names[entries[j - gap].start..entries[j - gap].end], names[item.start..item.end]) > 0 {
                entries[j] = entries[j - gap];
                j -= gap;
            }
            entries[j] = item;
        }
        gap /= 2;
    }
    var index = cookie;
    while index < (entries.len as u64) && buf.len < cap {
        let entry = entries[index as i64];
        index += 1;
        binary::write_u64le(buf, index);
        binary::write_u64le(buf, entry.ino);
        binary::write_u32le(buf, (entry.end-entry.start) as u32);
        binary::write_u32le(buf, entry.kind);
        buf.append(names[entry.start..entry.end]);
    }
    return 0;
}

// The guest cookie counts complete records. Linux d_off is an opaque
// position in this directory, so save it separately and resume only
// after a fully returned or explicitly skipped entry. A rewind starts
// a new traversal. The state travels with the descriptor on renumber.
fn p1_stream(fd: i64, f: P1File&, cookie: u64, cap: i64, buf: u8[>..]&) -> u32 {
    if cookie < f.directory_cookie {
        f.directory_cookie = 2;
        f.directory_offset = 0;
    }
    if cookie < 2 {
        var stat: u64[18] = [0;18];
        let status = p1_stat(f.fd,stat);
        if status != 0 { return status; }
        for i in (cookie as i64)..2 {
            binary::write_u64le(buf,(i+1) as u64);
            binary::write_u64le(buf,stat[1]);
            binary::write_u32le(buf,(i+1) as u32);
            binary::write_u32le(buf,3);
            buf.append(if i == 0 { "." } else { ".." });
            if buf.len >= cap { return 0; }
        }
    }
    if f.directory_offset != 0 {
        let seek = native_ctl(fd,7,f.directory_offset);
        if seek < 0 { return p1_errno(seek); }
    }
    var cursor = DirectoryCursor {};
    loop {
        let rec,rc = directory_next(cursor,fd);
        if rc <= 0 { return p1_errno(rc); }
        if f.directory_cookie >= cookie {
            binary::write_u64le(buf,f.directory_cookie+1);
            binary::write_u64le(buf,rec.ino);
            binary::write_u32le(buf,(rec.end-rec.start) as u32);
            binary::write_u32le(buf,p1_kind(rec.mode));
            buf.append(cursor.data[rec.start..rec.end]);
            if buf.len > cap { return 0; }
        }
        f.directory_cookie += 1;
        f.directory_offset = rec.next;
        if buf.len == cap { return 0; }
    }
}

fn p1_readdir(s: wrt::Store&, mem: u32, f: P1File&, a: const u64[:], standalone: bool) -> u32 {
    if !wrt::mem_check_range(s, mem, a[1], a[2]) { return ERRNO_FAULT; }
    if !f.directory { return 54; }
    if (f.base & (1 << 14)) == 0 { return ERRNO_NOTCAPABLE; }
    if a[2] == 0 { return p1_word(s,mem,a[4],0); }
    let fd = native_open(".", f.fd, 65536);
    if fd < 0 { return p1_errno(fd); }
    let cap = a[2] as i64;
    var buf: u8[>..] = [];
    let err = if standalone { p1_sorted(fd,f,a[3],cap,buf) } else { p1_stream(fd,f,a[3],cap,buf) };
    let _ = native_ctl(fd,0,0);
    if err != 0 { return err; }
    if buf.len > cap { buf.resize(cap,0); }
    let code = p1_put(s, mem, a[1], buf);
    if code != 0 { return code; }
    return p1_word(s, mem, a[4], buf.len as u32);
}
