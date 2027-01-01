// Linux x64 standalone host. All scratch arrays live in this helper's own
// memory. Guest pointers cross the boundary only via the checked primitives.
extern fn guest_copy(offset: i64, data: u8[:]);
extern fn guest_store(offset: i64, data: const u8[:]);
extern fn guest_append(control: i64, data: const u8[:]);
extern fn guest_check(offset: i64, size: i64);
extern fn host_fail();
extern fn output_limit() -> i64;
extern fn grant_fd(index: i64) -> i64;
extern fn sys_read(fd: i64, data: u8[:]) -> i64;
extern fn sys_close(fd: i64) -> i64;
extern fn sys_random(data: u8[:], flags: i64) -> i64;
extern fn sys_sleep(request: i64[2]&, remaining: i64[2]&) -> i64;
extern fn sys_cwd(buf: u8[:]) -> i64;
extern fn sys_openat2(fd: i64, path: u8[4096]&, how: i64[3]&, size: i64) -> i64;
extern fn sys_unlinkat(fd: i64, name: u8[256]&, flags: i64) -> i64;
extern fn sys_renameat(fd: i64, name: u8[256]&, dest: i64, new_name: u8[256]&) -> i64;

extern fn read_guest_stdin(dst: i64, size: i64) -> i64;
extern fn sys_poll(fds: u64[3]&, count: i64, timeout: i64) -> i64;
extern fn sys_tcgets(fd: i64, request: i64, termios: u8[64]&) -> i64;

export fn gs_os_is_terminal(fd: i64) -> i32 {
    if fd < 0 || fd > 2 { return 0; }
    var termios: u8[64] = [0; 64];
    return if sys_tcgets(fd, 0x5401, termios) == 0 { 1 } else { 0 };
}

// Linux pollfd is { i32 fd, i16 events, i16 revents }. Restrict the guest
// interface to stdin (POLLIN) and stdout/stderr (POLLOUT).
export fn gs_os_poll_stdio(mask: i64, timeout: i64) -> i64 {
    if mask < 0 || mask > 7 || timeout < 0 || timeout > 2147483647 { return -22; }
    var fds: u64[3] = [0xffffffff; 3];
    for i in 3 {
        if (mask & (1 << i)) != 0 {
            let events: u64 = if i == 0 { 1 } else { 4 };
            fds[i] = (i as u64) | (events << 32);
        }
    }
    let count = sys_poll(fds, 3, timeout);
    if count <= 0 { return count; }
    var ready: i64 = 0;
    for i in 3 {
        let flags = fds[i] >> 48;
        if flags != 0 { ready |= 1 << i; }
        if (flags & 0x38) != 0 { ready |= 8 << i; }
    }
    return ready;
}

// Read only once after readiness. Filling a larger buffer with a second
// blocking read would hang on a pipe whose writer is still open.
export fn gs_os_read_available(dst: i64, size: i64) -> i64 {
    guest_check(dst, size);
    if size == 0 { return 0; }
    let ready = gs_os_poll_stdio(1, 0);
    if ready < 0 { return ready; }
    if ready == 0 { return -11; }
    return read_guest_stdin(dst, if size > 65536 { 65536 } else { size });
}

fn random_fill(buf: u8[:]) -> bool {
    var pos: i64 = 0;
    while pos < buf.len {
        let n = sys_random(buf[pos..], 0);
        if n == -4 { continue; }
        if n <= 0 { return false; }
        pos += n;
    }
    return true;
}

export fn gs_os_random_u64() -> u64 {
    var buf: u8[8] = [0; 8];
    if !random_fill(buf) { return 0; }
    var n: u64 = 0;
    for i in 8 { n |= (buf[i] as u64) << ((i * 8) as u32); }
    return n;
}

export fn gs_os_random_bytes(dst: i64, size: i64) -> i32 {
    guest_check(dst, size);
    var buf: u8[4096] = [0; 4096];
    var pos: i64 = 0;
    while pos < size {
        let n = if size - pos < buf.len { size - pos } else { buf.len };
        if !random_fill(buf[..n]) { return 0; }
        guest_store(dst + pos, buf[..n]);
        pos += n;
    }
    return 1;
}

export fn gs_os_sleep_ms(ms: i64) {
    if ms <= 0 { return; }
    var request: i64[2] = [ms / 1000, (ms % 1000) * 1000000];
    var remaining: i64[2] = [0; 2];
    while sys_sleep(request, remaining) == -4 { request = remaining; }
}

export fn gs_trim_memory() -> i32 { return 0; }

export fn gs_os_read_line(control: i64) -> i32 {
    var buf: u8[4096] = [0; 4096];
    var pos: i64 = 0;
    var total: i64 = 0;
    let limit = output_limit();
    while true {
        let n = sys_read(0, buf[pos..pos + 1]);
        if n == -4 { continue; }
        if n <= 0 && total == 0 { return 0; }
        if n <= 0 || buf[pos] == 10 { break; }
        if total >= limit { host_fail(); }
        total += 1;
        pos += 1;
        if pos == buf.len {
            // Keep a possible CR until we have seen the next byte.
            let keep = buf[pos - 1] == 13;
            if keep { pos -= 1; }
            guest_append(control, buf[..pos]);
            pos = if keep { 1 } else { 0 };
            if keep { buf[0] = 13; }
        }
    }
    if pos > 0 && buf[pos - 1] == 13 { pos -= 1; }
    if pos > 0 { guest_append(control, buf[..pos]); }
    return 1;
}

// Kept outside the call stack, because clearing it for every read would cost
// more than the copy. On x64 it shares one 64 KiB page with that stack, and
// the output helpers of the trusted tools need about 42 KiB of it.
// Reading a small file uses it too, for the same reason.
var input_chunk: u8[8192] = [0; 8192];

export fn gs_os_read_stdin_max(control: i64, maximum: i64) -> i32 {
    var total: i64 = 0;
    let limit = output_limit();
    while total < maximum {
        let size = if maximum - total < input_chunk.len { maximum - total } else { input_chunk.len };
        let n = sys_read(0, input_chunk[..size]);
        if n == -4 { continue; }
        if n <= 0 { break; }
        total += n;
        if total > limit { host_fail(); }
        guest_append(control, input_chunk[..n]);
    }
    return if total > 0 { 1 } else { 0 };
}

export fn gs_os_read_stdin(control: i64) {
    let _ = gs_os_read_stdin_max(control, 0x7fffffffffffffff);
}

fn normalize(ptr: i64, len: i64, directory: bool, path: u8[4096]&) -> i64 {
    guest_check(ptr, len);
    if len <= 0 || len >= path.len { return -1; }
    var raw: u8[4096] = [0; 4096];
    guest_copy(ptr, raw[..len]);
    if !directory && raw[len - 1] == '/' { return -1; }
    var pos: i64 = 1;
    path[0] = '/';
    if raw[0] != '/' {
        pos = sys_cwd(path) - 1;
        if pos <= 0 || pos >= path.len { return -1; }
    }
    var i: i64 = 0;
    while i < len {
        if raw[i] == '/' { i += 1; continue; }
        let start = i;
        while i < len && raw[i] != '/' {
            if raw[i] == 0 { host_fail(); }
            i += 1;
        }
        let size = i - start;
        if size == 1 && raw[start] == '.' { continue; }
        if size == 2 && raw[start] == '.' && raw[start + 1] == '.' { return -1; }
        if size > 255 || pos + size + 1 >= path.len { return -1; }
        if pos > 1 { path[pos] = '/'; pos += 1; }
        for j in size { path[pos + j] = raw[start + j]; }
        pos += size;
    }
    path[pos] = 0;
    return pos;
}

extern fn root_cache() -> i64; // address of a word that starts as zero, or 0 where there is none

// The descriptor of a granted root directory, or -1. The answer is kept as
// descriptor + 2, or 1 for none, for the life of the process.
fn root_grant() -> i64 {
    let cache = root_cache();
    if cache == 0 { return -1; }
    if buffer_get(cache) == 0 {
        var name: u8[64] = [0; 64];
        var found: i64 = 1;
        for i in 32 {
            let fd = grant_fd(i);
            if fd < 0 { break; }
            if descriptor_path(fd, name) == 1 && name[0] == '/' { found = fd + 2; break; }
        }
        buffer_set(cache, found);
    }
    return buffer_get(cache) - 2;
}

// Static data is not cleared for each call, unlike a local array.
var QUICK: u8[4096] = [0; 4096];

// Marks the highest bit of each byte that is c. A mark above another one can be wrong.
inline fn marks_of(word: u64, c: u8) -> u64 {
    let w = word ^ ((c as u64) * 0x0101010101010101);
    return (w - 0x0101010101010101) & ~w & 0x8080808080808080;
}

// Puts an absolute path into QUICK as a name in a granted root directory, and
// returns the descriptor of that. Returns -2 when the general case has to
// decide: normalize() accepts or refuses the path by other rules, or no root is
// granted.
fn quick_name(ptr: i64, len: i64) -> i64 {
    if len < 2 || len >= QUICK.len { return -2; }
    let root = root_grant();
    if root < 0 { return -2; }
    // The first byte only has to be a slash. The name starts after it.
    guest_copy(ptr, QUICK[..1]);
    if QUICK[0] != '/' { return -2; }
    let n = len - 1;
    guest_copy(ptr + 1, QUICK[..n]);
    if QUICK[n - 1] == '/' { return -2; }
    // A component that starts with a dot can be a parent. Take eight bytes at
    // a time while none is zero, and no slash has a slash or a dot after it.
    var i: i64 = 0;
    var before: u64 = 0x80; // marks a slash before the next byte
    while i < n {
        if i + 8 <= n {
            let word = buffer_get(store_address(ptr) + 1 + i) as! u64;
            let slashes = marks_of(word, '/');
            let ends = slashes | marks_of(word, '.');
            if (marks_of(word, 0) | (((slashes << 8) | before) & ends)) == 0 {
                before = slashes >> 56;
                i += 8;
                continue;
            }
        }
        let stop = if i + 8 < n { i + 8 } else { n };
        while i < stop {
            let c = QUICK[i];
            if c == 0 || (before != 0 && (c == '/' || (c == '.' && (i + 1 == n || QUICK[i + 1] == '.' || QUICK[i + 1] == '/')))) { return -2; }
            before = if c == '/' { 0x80 } else { 0 };
            i += 1;
        }
    }
    QUICK[n] = 0;
    return root;
}

// Opens a path below a granted root directory in one call, or returns -2.
fn open_quick(ptr: i64, len: i64, flags: i64, mode: i64) -> i64 {
    let root = quick_name(ptr, len);
    if root < 0 { return -2; }
    // RESOLVE_IN_ROOT: an absolute link stays below this grant.
    var how: i64[3] = [flags, mode, 16];
    for _ in 8 {
        let opened = sys_openat2(root, QUICK, how, 24);
        if opened >= 0 { return opened; }
        if opened != -11 { break; }
    }
    return -1; // any other grant reaches no more names
}

// Set relative to the part of the path, or of its parent, below one grant.
fn below_grant(fd: i64, path: const u8[4096]&, length: i64, parent: bool, relative: u8[4096]&) -> bool {
    var root: u8[4096] = [0; 4096];
    let n = descriptor_path(fd, root);
    if n <= 0 || length < n { return false; }
    for j in n { if root[j] != path[j] { return false; } }
    if length > n && n > 1 && path[n] != '/' { return false; }
    var start = n;
    if length > n && path[n] == '/' { start += 1; }
    var end = length;
    if parent {
        if start == length { return false; }
        while end > start && path[end - 1] != '/' { end -= 1; }
        if end > start { end -= 1; }
    }
    if start == end {
        relative[0] = '.';
        relative[1] = 0;
    } else {
        for j in end - start { relative[j] = path[start + j]; }
        relative[end - start] = 0;
    }
    return true;
}

fn open_granted(path: const u8[4096]&, length: i64, flags: i64, mode: i64, parent: bool) -> i64 {
    var relative: u8[4096] = [0; 4096];
    var how: i64[3] = [flags, mode, 8]; // RESOLVE_BENEATH
    for i in 32 {
        let fd = grant_fd(i);
        if fd < 0 { break; }
        if !below_grant(fd, path, length, parent, relative) { continue; }
        let opened = open_beneath(fd, relative, how);
        if opened >= 0 { return opened; }
    }
    return -1;
}

fn parent_fd(ptr: i64, len: i64, directory: bool, name: u8[256]&) -> i64 {
    var path: u8[4096] = [0; 4096];
    let n = normalize(ptr, len, directory, path);
    if n <= 1 { return -1; }
    var start = n;
    while start > 0 && path[start - 1] != '/' { start -= 1; }
    if n - start >= 256 { return -1; }
    for i in n - start { name[i] = path[start + i]; }
    name[n - start] = 0;
    return open_granted(path, n, 0x290000, 0, true); // O_PATH | O_DIRECTORY | O_CLOEXEC
}

fn remove(ptr: i64, len: i64, directory: bool) -> i32 {
    var name: u8[256] = [0; 256];
    let dir = parent_fd(ptr, len, directory, name);
    if dir < 0 { return 0; }
    let result = sys_unlinkat(dir, name, if directory { 512 } else { 0 });
    let _ = sys_close(dir);
    return if result == 0 { 1 } else { 0 };
}

export fn gs_os_remove_file(ptr: i64, len: i64) -> i32 { return remove(ptr, len, false); }
export fn gs_os_remove_dir(ptr: i64, len: i64) -> i32 { return remove(ptr, len, true); }

export fn gs_os_rename_file(from: i64, len: i64, dest: i64, size: i64) -> i32 {
    var name: u8[256] = [0; 256];
    var target: u8[256] = [0; 256];
    let src = parent_fd(from, len, false, name);
    if src < 0 { return 0; }
    let dst = parent_fd(dest, size, false, target);
    var result: i64 = -1;
    if dst >= 0 {
        result = sys_renameat(src, name, dst, target);
        let _ = sys_close(dst);
    }
    let _ = sys_close(src);
    return if result == 0 { 1 } else { 0 };
}

// These are private bindings. No native pointer is ever supplied by a guest.
// Each buffer comes from alloc_buffer or a NUL-terminated process string.
extern fn alloc_buffer(size: i64) -> i64;
extern fn free_buffer(buf: i64, size: i64) -> i64;
extern fn read_buffer(fd: i64, buf: i64, size: i64) -> i64;
extern fn append_buffer(control: i64, buf: i64, size: i64);
extern fn reserve_guest(control: i64, size: i64) -> i64;
extern fn buffer_get(addr: i64) -> i64;
extern fn store_address(offset: i64) -> i64;
extern fn buffer_set(addr: i64, value: i64);
extern fn buffer_byte(addr: i64) -> u8;
extern fn buffer_put(addr: i64, value: u8);
extern fn charge_output(size: i64);
extern fn sys_write(fd: i64, data: const u8[:]) -> i64;
extern fn sys_mkdirat(fd: i64, name: u8[256]&, mode: i64) -> i64;
extern fn sys_openat(fd: i64, name: u8[256]&, flags: i64, mode: i64) -> i64;
extern fn sys_fstat(fd: i64, stat: i64[18]&) -> i64;
extern fn sys_fsync(fd: i64) -> i64;
extern fn sys_getdents(fd: i64, data: u8[:]) -> i64;

fn check_kind(ptr: i64, len: i64, directory: bool) -> i32 {
    let mode = path_mode(ptr, len, directory);
    let kind: i64 = if directory { 0x4000 } else { 0x8000 };
    return if mode >= 0 && (mode & 0xf000) == kind { 1 } else { 0 };
}

export fn gs_os_file_exists(ptr: i64, len: i64) -> i32 { return check_kind(ptr, len, false); }
export fn gs_os_is_dir(ptr: i64, len: i64) -> i32 { return check_kind(ptr, len, true); }
export fn wt_path_kind(ptr: i64, len: i64) -> i32 {
    let mode = path_mode(ptr, len, true);
    if mode < 0 { return 0; }
    let kind = mode & 0xf000;
    if kind == 0x8000 { return 102; } // 'f'
    if kind == 0x4000 { return 100; } // 'd'
    return 0;
}

// getcwd returns the guest buffer pointer and includes the terminating NUL.
export fn getcwd(dst: i64, size: i64) -> i64 {
    if dst == 0 || size <= 0 { return 0; }
    var path: u8[4096] = [0; 4096];
    let n = sys_cwd(path);
    if n <= 1 || n > path.len || n > size { return 0; }
    let fd = open_granted(path, n - 1, 0x290000, 0, false);
    if fd < 0 { return 0; }
    let _ = sys_close(fd);
    guest_store(dst, path[..n]);
    return dst;
}

// Resolve through a granted descriptor, using the same policy as read_file.
export fn gs_os_realpath(ptr: i64, len: i64, dst: i64, size: i64) -> i64 {
    let fd = open_path(ptr, len, true, 0x280000, 0);
    if fd < 0 { return -1; }
    let n = descriptor_path(fd, QUICK);
    let _ = sys_close(fd);
    if n <= 0 || n > size { return -1; }
    guest_store(dst, QUICK[..n]);
    return n;
}

// The address of a word that starts as zero, or as -1 in a thread that must not keep a buffer. 0 where there is none.
extern fn file_buffer() -> i64;

let FILE_BUFFER_SIZE: i64 = 1 << 20;

// A buffer for the contents of a file. One for files of up to 1 MiB is kept for the life of the process, because a new
// mapping and its page faults would cost more than reading the file.
fn take_file_buffer(size: i64) -> i64 {
    let kept = file_buffer();
    if kept == 0 || buffer_get(kept) < 0 || size > FILE_BUFFER_SIZE { return alloc_buffer(size); }
    if buffer_get(kept) == 0 {
        let made = alloc_buffer(FILE_BUFFER_SIZE);
        if made <= 0 { return made; }
        buffer_set(kept, made);
    }
    return buffer_get(kept);
}

fn free_file_buffer(buf: i64, size: i64) {
    let kept = file_buffer();
    if kept == 0 || buffer_get(kept) != buf { let _ = free_buffer(buf, size); }
}

// Give back the last bytes that reserve_guest added.
fn drop_reserved(control: i64, size: i64) {
    let ctrl = store_address(control);
    let reg = store_address(buffer_get(ctrl + 16));
    buffer_set(ctrl + 8, buffer_get(ctrl + 8) - size);
    buffer_set(reg, buffer_get(reg) - size);
}

export fn gs_os_read_file(ptr: i64, len: i64, control: i64) -> i32 {
    let fd = open_path(ptr, len, false, 0x80000, 0);
    if fd < 0 { return 0; }
    var stat: i64[18] = [0; 18];
    let limit = output_limit();
    if sys_fstat(fd, stat) != 0 || (stat[3] & 0xf000) == 0x4000 ||
        stat[6] < 0 || stat[6] > limit || stat[6] > 0x7fffffffffffEfff {
        let _ = sys_close(fd);
        return 0;
    }
    if stat[6] == 0 {
        let _ = sys_close(fd);
        append_buffer(control, 0, 0);
        return 1;
    }
    if (stat[3] & 0xf000) == 0x8000 {
        let dst = reserve_guest(control, stat[6]);
        if dst > 0 {
            var pos: i64 = 0;
            var ok = true;
            while pos < stat[6] {
                let n = read_buffer(fd, dst + pos, stat[6] - pos);
                if n == -4 { continue; }
                if n < 0 { ok = false; break; }
                if n == 0 { break; }
                pos += n;
            }
            let _ = sys_close(fd);
            if !ok || pos < stat[6] {
                drop_reserved(control, if ok { stat[6] - pos } else { stat[6] });
            }
            return if ok { 1 } else { 0 };
        }
    }
    if stat[6] <= input_chunk.len && (stat[3] & 0xf000) == 0x8000 {
        // Most files fit in private memory, which costs no mapping.
        var pos: i64 = 0;
        while pos < stat[6] {
            let n = sys_read(fd, input_chunk[pos..stat[6]]);
            if n == -4 { continue; }
            if n < 0 { let _ = sys_close(fd); return 0; }
            if n == 0 { break; }
            pos += n;
        }
        let _ = sys_close(fd);
        guest_append(control, input_chunk[..pos]);
        return 1;
    }
    let capacity = (stat[6] + 4096) & -4096;
    let buf = take_file_buffer(capacity);
    if buf <= 0 { let _ = sys_close(fd); return 0; }
    var size: i64 = 0;
    var ok = false;
    while size < capacity {
        let n = read_buffer(fd, buf + size, capacity - size);
        if n == -4 { continue; }
        if n <= 0 { ok = n == 0; break; }
        size += n;
        if size > limit { break; }
    }
    let _ = sys_close(fd);
    if ok { append_buffer(control, buf, size); }
    free_file_buffer(buf, capacity);
    return if ok { 1 } else { 0 };
}

fn write_all(fd: i64, src: i64, size: i64) -> i64 {
    var buf: u8[4096] = [0; 4096];
    var pos: i64 = 0;
    while pos < size {
        let n = if size - pos < buf.len { size - pos } else { buf.len };
        guest_copy(src + pos, buf[..n]);
        let k = sys_write(fd, buf[..n]);
        if k == -4 { continue; }
        if k <= 0 { return if k == 0 { -5 } else { k }; }
        pos += k;
    }
    return 0;
}

fn write_file(ptr: i64, len: i64, src: i64, size: i64, flags: i64) -> i32 {
    guest_check(ptr, len);
    guest_check(src, size);
    charge_output(size);
    let fd = open_path(ptr, len, false, flags, 420);
    if fd < 0 { return 0; }
    let ok = write_all(fd, src, size) == 0;
    return if sys_close(fd) == 0 && ok { 1 } else { 0 };
}

export fn gs_os_write_file(ptr: i64, len: i64, src: i64, size: i64) -> i32 {
    return write_file(ptr, len, src, size, 0xa0241);
}
export fn gs_os_append_file(ptr: i64, len: i64, src: i64, size: i64) -> i32 {
    return write_file(ptr, len, src, size, 0xa0441);
}

extern fn sys_fchmod(fd: i64, mode: i64) -> i64;

// Zero means the destination was replaced. Preserve errno in the low
// twelve bits and distinguish create, write and commit for command tools.
// Creates a file with a random name beside another one. Returns its descriptor
// or a negative error number.
fn create_beside(dir: i64, name: u8[256]&, tmp: u8[256]&, mode: i64) -> i64 {
    let prefix = ".goose-tmp-";
    let digits = "0123456789abcdef";
    for i in prefix.len { tmp[i] = prefix[i]; }
    var bytes: u8[8] = [0; 8];
    for attempt in 64 {
        if !random_fill(bytes) { return -5; }
        for i in bytes.len {
            tmp[prefix.len + i * 2] = digits[bytes[i] >> 4];
            tmp[prefix.len + i * 2 + 1] = digits[bytes[i] & 15];
        }
        var same = true;
        for i in prefix.len + 17 {
            if tmp[i] != name[i] { same = false; break; }
        }
        if same { continue; }
        let fd = sys_openat(dir, tmp, 0xa00c1, mode); // exclusive, no following symlinks
        if fd != -17 { return fd; }
    }
    return -(0x3000 + 17); // exhausted exclusive temporary names
}

fn atomic_replace(dir: i64, name: u8[256]&, src: i64, size: i64, readonly: bool = false) -> i64 {
    var tmp: u8[256] = [0; 256];
    let fd = create_beside(dir, name, tmp, 384); // private
    if fd < 0 { return -fd; }
    var rc = write_all(fd, src, size);
    if rc == 0 {
        rc = sys_fsync(fd);
        while rc == -4 { rc = sys_fsync(fd); }
        if rc == 0 && readonly { rc = sys_fchmod(fd, 292); }
    }
    let closed = sys_close(fd);
    if rc == 0 { rc = closed; }
    var stage: i64 = 0x1000;
    if rc == 0 {
        stage = 0x2000;
        rc = sys_renameat(dir, tmp, dir, name);
        if rc == 0 { return 0; }
    }
    let _ = sys_unlinkat(dir, tmp, 0);
    return stage - rc;
}

export fn gs_os_write_file_atomic(ptr: i64, len: i64, src: i64, size: i64) -> i32 {
    guest_check(ptr, len);
    guest_check(src, size);
    charge_output(size);
    var name: u8[256] = [0; 256];
    let dir = parent_fd(ptr, len, false, name);
    if dir < 0 { return 0; }
    let ok = atomic_replace(dir, name, src, size) == 0;
    let _ = sys_close(dir);
    return if ok { 1 } else { 0 };
}

// Store names as raw Linux bytes. The pointer heap permits sorting without
// moving variable-length names or requesting guest memory before success.
fn name_before(a: i64, b: i64) -> bool {
    var i: i64 = 0;
    while true {
        let x = buffer_byte(a + i);
        let y = buffer_byte(b + i);
        if x != y { return x < y; }
        if x == 0 { break; }
        i += 1;
    }
    return false;
}

fn heap_insert(heap: i64, count: i64, entry: i64) {
    var i = count;
    while i != 0 {
        let parent = (i - 1) / 2;
        let other = buffer_get(heap + parent * 8);
        if !name_before(entry, other) { break; }
        buffer_set(heap + i * 8, other);
        i = parent;
    }
    buffer_set(heap + i * 8, entry);
}

fn heap_take(heap: i64, count: i64) -> i64 {
    let entry = buffer_get(heap);
    let last = buffer_get(heap + (count - 1) * 8);
    var i: i64 = 0;
    while i * 2 + 1 < count - 1 {
        var child = i * 2 + 1;
        var next = buffer_get(heap + child * 8);
        if child + 1 < count - 1 {
            let other = buffer_get(heap + (child + 1) * 8);
            if name_before(other, next) { next = other; child += 1; }
        }
        if !name_before(next, last) { break; }
        buffer_set(heap + i * 8, next);
        i = child;
    }
    buffer_set(heap + i * 8, last);
    return entry;
}

fn list_files(fd: i64, buf: i64, limit: i64) -> i64 {
    let heap = buf + (limit + 1) * 2;
    var total: i64 = 0;
    var count: i64 = 0;
    while true {
        let n = sys_getdents(fd, input_chunk);
        if n == -4 { continue; }
        if n < 0 { return -1; }
        if n == 0 { break; }
        var pos: i64 = 0;
        while pos < n {
            if n - pos < 20 { return -1; }
            let size = (input_chunk[pos + 16] as i64) + (input_chunk[pos + 17] as i64) * 256;
            if size < 20 || size > n - pos { return -1; }
            let start = pos + DIRENT_NAME;
            pos += size;
            var end = start;
            var skip = false;
            while end < pos && input_chunk[end] != 0 {
                if input_chunk[end] == 10 { skip = true; }
                end += 1;
            }
            if end == pos { return -1; }
            let len = end - start;
            if skip || len == 0 { continue; }
            if input_chunk[start] == 46 && (len == 1 || (len == 2 && input_chunk[start + 1] == 46)) { continue; }
            if len + 1 > limit - total { return -1; }
            for i in len { buffer_put(buf + total + i, input_chunk[start + i]); }
            buffer_put(buf + total + len, 0);
            heap_insert(heap, count, buf + total);
            count += 1;
            total += len + 1;
        }
    }
    var out = buf + limit + 1;
    while count > 0 {
        var src = heap_take(heap, count);
        count -= 1;
        while buffer_byte(src) != 0 {
            buffer_put(out, buffer_byte(src));
            src += 1;
            out += 1;
        }
        buffer_put(out, 10);
        out += 1;
    }
    return total;
}

export fn gs_os_list_dir(ptr: i64, len: i64, control: i64) -> i32 {
    let limit = output_limit();
    if limit < 0 || limit >= 0x7fffffffffffffff / 6 { return 0; }
    let fd = open_path(ptr, len, true, 0x90000, 0);
    if fd < 0 { return 0; }
    // At least two bytes per name including the terminator. Reserve two
    // byte regions and at most one 8-byte pointer for every two bytes.
    let capacity = 6 * (limit + 1);
    let buf = alloc_buffer(capacity);
    if buf <= 0 { let _ = sys_close(fd); return 0; }
    let size = list_files(fd, buf, limit);
    let _ = sys_close(fd);
    if size >= 0 { append_buffer(control, buf + limit + 1, size); }
    let _ = free_buffer(buf, capacity);
    return if size >= 0 { 1 } else { 0 };
}

extern fn argc() -> i64;
extern fn arg_entry(index: i64) -> i64;
extern fn env_count() -> i64;
extern fn env_keys() -> i64;
extern fn envp() -> i64;

fn append_string(control: i64, data: i64) {
    var len: i64 = 0;
    while buffer_byte(data + len) != 0 { len += 1; }
    append_buffer(control, data, len);
}

export fn gs_os_arg_count() -> i64 { return argc() + 1; }
export fn gs_os_arg(index: i64, control: i64) {
    let data = arg_entry(index);
    if data != 0 { append_string(control, data); }
}

// Standalone executables have no bundled resource directory.
export fn gs_os_resource_dir(control: i64) -> i32 { return 0; }

fn key_matches(ptr: i64, len: i64, key: i64, end: u8) -> bool {
    var buf: u8[256] = [0; 256];
    var pos: i64 = 0;
    while pos < len {
        let n = if len - pos < buf.len { len - pos } else { buf.len };
        guest_copy(ptr + pos, buf[..n]);
        for i in n {
            if buf[i] == 0 || buf[i] == '=' || buf[i] != buffer_byte(key + pos + i) { return false; }
        }
        pos += n;
    }
    return buffer_byte(key + len) == end;
}

export fn gs_os_getenv(ptr: i64, len: i64, control: i64) -> i32 {
    guest_check(ptr, len);
    if len == 0 { return 0; }
    var allowed = false;
    let keys = env_keys();
    for i in env_count() {
        let key = buffer_get(keys + 8 * i);
        if (buffer_byte(key) == '*' && buffer_byte(key + 1) == 0) || key_matches(ptr, len, key, 0) {
            allowed = true;
            break;
        }
    }
    if !allowed { return 0; }
    var slot = envp();
    while true {
        let entry = buffer_get(slot);
        if entry == 0 { break; }
        if key_matches(ptr, len, entry, '=') {
            append_string(control, entry + len + 1);
            return 1;
        }
        slot += 8;
    }
    return 0;
}

fn search(ptr: i64, len: i64, first: i64, distance: i64, second: i64, pair: bool) -> i64 {
    var a: u8[256] = [0; 256];
    var b: u8[256] = [0; 256];
    guest_check(ptr, len);
    guest_copy(first, a);
    if pair { guest_copy(second, b); }
    if distance < 0 { host_fail(); }
    if distance >= len { return -1; }
    var x: u8[4096] = [0; 4096];
    var y: u8[4096] = [0; 4096];
    var pos: i64 = 0;
    let end = len - distance;
    while pos < end {
        let n = if end - pos < x.len { end - pos } else { x.len };
        guest_copy(ptr + pos, x[..n]);
        if pair { guest_copy(ptr + pos + distance, y[..n]); }
        for i in n {
            if a[x[i]] != 0 && (!pair || b[y[i]] != 0) { return pos + i; }
        }
        pos += n;
    }
    return -1;
}

export fn gs_find_any(ptr: i64, len: i64, set: i64) -> i64 {
    return search(ptr, len, set, 0, 0, false);
}

export fn gs_find_pair(ptr: i64, len: i64, first: i64, distance: i64, second: i64) -> i64 {
    return search(ptr, len, first, distance, second, true);
}
