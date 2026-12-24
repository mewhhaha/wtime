// Pre-initialized images, forked workers and file identities for Linux x64
// standalone executables. docs/wtime-aot/x64-abi.md describes the imports.
extern fn store_address(offset: i64) -> i64;
extern fn guest_size() -> i64;
extern fn guest_resize(size: i64);
extern fn guest_pages() -> i64; // address of the current page count
extern fn guest_globals() -> i64;
extern fn guest_globals_size() -> i64;
extern fn guest_region_meta() -> i64; // guest offset of goosew's region table, or -1
extern fn guest_region_count() -> i64;
extern fn snapshot_slot() -> i64; // address of the image descriptor in .rodata
extern fn fork_state() -> i64; // address of a word, see child_entry()
extern fn output_left() -> i64; // bytes that --output-limit still permits
extern fn send_buffer(fd: i64, buf: i64, size: i64) -> i64; // a socket write without SIGPIPE
extern fn sys_map(addr: i64, size: i64, prot: i64, flags: i64, fd: i64, offset: i64) -> i64;
extern fn store_protect(addr: i64, size: i64, prot: i64) -> i64;
extern fn sys_sendfile(to: i64, from: i64, offset: i64, size: i64) -> i64;
extern fn write_buffer(fd: i64, buf: i64, size: i64) -> i64;
extern fn sys_pwrite(fd: i64, data: const u8[:], offset: i64) -> i64;
extern fn sys_preadv(fd: i64, vectors: i64[2048]&, count: i64, offset: i64) -> i64;
extern fn sys_lseek(fd: i64, offset: i64, whence: i64) -> i64;
extern fn sys_getpid() -> i64;
extern fn sys_getppid() -> i64;
extern fn sys_exit_group(code: i64) -> i64;
extern fn sys_socketpair(family: i64, kind: i64, protocol: i64, fds: u8[8]&) -> i64;
extern fn sys_dup3(from: i64, to: i64, flags: i64) -> i64;
extern fn sys_clone(flags: i64, stack: i64, parent: i64, child: i64, tls: i64) -> i64;
extern fn sys_wait4(pid: i64, status: u8[8]&, flags: i64, usage: i64) -> i64;
extern fn sys_prctl(option: i64, value: i64, c: i64, d: i64, e: i64) -> i64;

// The image is appended to a copy of the running executable, page aligned:
//   header: guest size, page count, globals size, small runs, large runs, 3 spare words
//   globals, then one { guest offset, bytes } pair for each run
//   the contents of the small runs, then those of the large runs, in order.
// The descriptor holds the header's file offset and its size with the runs.
// Small runs are read together and large runs are mapped copy-on-write.
let IMAGE_WORDS: i64 = 8;
let PAGE: i64 = 4096;
let SMALL_RUN: i64 = 16384;
let MAX_RUNS: i64 = 30000; // below the kernel's default limit on mappings
let READ_VECTORS: i64 = 1024;

fn open_system(path: const u8[:], flags: i64) -> i64 {
    var name: u8[256] = [0; 256];
    for i in path.len { name[i] = path[i]; }
    return sys_openat(-100, name, flags | 0x80000, 0); // O_CLOEXEC
}

fn page_used(addr: i64) -> bool {
    var at = addr;
    while at < addr + PAGE {
        if buffer_get(at) != 0 { return true; }
        at += 8;
    }
    return false;
}

// Appends the nonzero pages of [start, end) to the run table.
fn find_runs(runs: i64, count: i64, start: i64, end: i64, page_limit: i64) -> i64 {
    var n = count;
    let base = store_address(0);
    var at = start & -PAGE;
    if n > 0 {
        let last = runs + (n - 1) * 16;
        let done = buffer_get(last) + buffer_get(last + 8);
        if at < done { at = done; }
    }
    while at < end && at < page_limit {
        if !page_used(base + at) { at += PAGE; continue; }
        let last = runs + (n - 1) * 16;
        if n > 0 && buffer_get(last) + buffer_get(last + 8) == at {
            buffer_set(last + 8, buffer_get(last + 8) + PAGE);
        } else {
            if n == MAX_RUNS { return -1; }
            buffer_set(runs + n * 16, at);
            buffer_set(runs + n * 16 + 8, PAGE);
            n += 1;
        }
        at += PAGE;
    }
    return n;
}

fn write_buffers(fd: i64, start: i64, size: i64) -> bool {
    var pos: i64 = 0;
    while pos < size {
        let n = write_buffer(fd, start + pos, size - pos);
        if n == -4 { continue; }
        if n <= 0 { return false; }
        pos += n;
    }
    return true;
}

fn write_image(fd: i64, table: i64, capacity: i64) -> bool {
    let size = guest_size();
    let globals = guest_globals_size();
    let runs = table + IMAGE_WORDS * 8 + globals;
    var count: i64 = 0;
    let meta = guest_region_meta();
    if meta >= 0 {
        // goosew's sparse layout: { cursor, limit, base, high water } for each region.
        let entries = store_address(meta);
        let regions = guest_region_count();
        if regions <= 0 || meta + regions * 32 > size { return false; }
        count = find_runs(runs, 0, 0, buffer_get(entries + 16), size);
        for i in regions {
            let entry = entries + i * 32;
            let used = buffer_get(entry);
            let high = buffer_get(entry + 24);
            if count >= 0 { count = find_runs(runs, count, buffer_get(entry + 16), if used > high { used } else { high }, size); }
        }
    } else { count = find_runs(runs, 0, 0, size, size); }
    if count < 0 { return false; }
    var small: i64 = 0;
    var total: i64 = 0;
    for i in count {
        let bytes = buffer_get(runs + i * 16 + 8);
        total += bytes;
        if bytes < SMALL_RUN { small += 1; }
    }
    // Sort the table: small runs first. The spare half of the buffer holds the result.
    let sorted = runs + count * 16;
    var at = sorted;
    for pass in 2 {
        for i in count {
            let bytes = buffer_get(runs + i * 16 + 8);
            if (bytes < SMALL_RUN) != (pass == 0) { continue; }
            buffer_set(at, buffer_get(runs + i * 16));
            buffer_set(at + 8, bytes);
            at += 16;
        }
    }
    for i in count * 2 { buffer_set(runs + i * 8, buffer_get(sorted + i * 8)); }

    let slot = snapshot_slot();
    let source = open_system("/proc/self/exe", 0);
    if source < 0 { return false; }
    var stat: i64[18] = [0; 18];
    let _ = sys_fstat(source, stat);
    // Replace the image when the running executable already has one.
    let exe = if buffer_get(slot) != 0 { buffer_get(slot) } else { stat[6] };
    let start = (exe + PAGE - 1) & -PAGE;
    let header = (IMAGE_WORDS * 8 + globals + count * 16 + PAGE - 1) & -PAGE;
    if start + header + total > output_left() { let _ = sys_close(source); return false; }
    charge_output(start + header + total);
    var copied: i64 = 0;
    while copied < exe {
        let n = sys_sendfile(fd, source, 0, exe - copied);
        if n == -4 { continue; }
        if n <= 0 { break; }
        copied += n;
    }
    let _ = sys_close(source);
    if copied != exe || sys_lseek(fd, start, 0) != start { return false; }
    buffer_set(table, size);
    buffer_set(table + 8, buffer_get(guest_pages()));
    buffer_set(table + 16, globals);
    buffer_set(table + 24, small);
    buffer_set(table + 32, count - small);
    let values = guest_globals();
    for i in globals / 8 { buffer_set(table + IMAGE_WORDS * 8 + i * 8, buffer_get(values + i * 8)); }
    if !write_buffers(fd, table, header) { return false; }
    for i in count {
        let run = runs + i * 16;
        if !write_buffers(fd, store_address(buffer_get(run)), buffer_get(run + 8)) { return false; }
    }
    // Publish the image last. File offsets follow addresses in this format.
    var words: u8[16] = [0; 16];
    for i in 8 {
        words[i] = (start >> ((i * 8) as u32)) as u8;
        words[i + 8] = (header >> ((i * 8) as u32)) as u8;
    }
    return sys_pwrite(fd, words, slot - 0x400000) == 16;
}

// Writes an executable that starts from the current memory and globals by
// calling the wt_resume export. Returns 1, or 0 if the file could not be written.
// An older file of that name stays until the new one is complete.
export fn wt_snapshot(ptr: i64, len: i64) -> i32 {
    guest_check(ptr, len);
    var name: u8[256] = [0; 256];
    var tmp: u8[256] = [0; 256];
    let dir = parent_fd(ptr, len, false, name);
    if dir < 0 { return 0; }
    let fd = create_beside(dir, name, tmp, 493);
    if fd < 0 { let _ = sys_close(dir); return 0; }
    // The run table can need twice MAX_RUNS entries while it is sorted.
    let capacity = (IMAGE_WORDS * 8 + guest_globals_size() + MAX_RUNS * 32 + PAGE - 1) & -PAGE;
    let table = alloc_buffer(capacity);
    var ok = table > 0;
    if ok {
        ok = write_image(fd, table, capacity);
        let _ = free_buffer(table, capacity);
    }
    if sys_close(fd) != 0 { ok = false; }
    if ok { ok = sys_renameat(dir, tmp, dir, name) == 0; }
    if !ok { let _ = sys_unlinkat(dir, tmp, 0); }
    let _ = sys_close(dir);
    return if ok { 1 } else { 0 };
}

// Startup of an executable with an image. Memory is reserved but empty.
export fn snapshot_restore() {
    let slot = snapshot_slot();
    let start = buffer_get(slot);
    let header = buffer_get(slot + 8);
    let fd = open_system("/proc/self/exe", 0);
    if fd < 0 { host_fail(); }
    // Shared, read-only pages of the file: no copy.
    let table = sys_map(0, header, 1, 0x8001, fd, start);
    if table < 0 && table > -4096 { host_fail(); }
    let size = buffer_get(table);
    let base = store_address(0);
    if size > guest_size() && store_protect(base + guest_size(), size - guest_size(), 3) != 0 { host_fail(); }
    guest_resize(size);
    buffer_set(guest_pages(), buffer_get(table + 8));
    let globals = buffer_get(table + 16);
    let small = buffer_get(table + 24);
    let count = small + buffer_get(table + 32);
    let values = guest_globals();
    for i in globals / 8 { buffer_set(values + i * 8, buffer_get(table + IMAGE_WORDS * 8 + i * 8)); }
    let runs = table + IMAGE_WORDS * 8 + globals;
    var offset = start + header;
    if small > 0 {
        var vectors: i64[2048] = [0; 2048];
        var at: i64 = 0;
        while at < small {
            var n: i64 = 0;
            var bytes: i64 = 0;
            while n < READ_VECTORS && at < small {
                vectors[n * 2] = base + buffer_get(runs + at * 16);
                vectors[n * 2 + 1] = buffer_get(runs + at * 16 + 8);
                bytes += vectors[n * 2 + 1];
                n += 1;
                at += 1;
            }
            if sys_preadv(fd, vectors, n, offset) != bytes { host_fail(); }
            offset += bytes;
        }
    }
    for i in small..count {
        let bytes = buffer_get(runs + i * 16 + 8);
        let addr = base + buffer_get(runs + i * 16);
        if sys_map(addr, bytes, 3, 0x12, fd, offset) != addr { host_fail(); } // MAP_PRIVATE | MAP_FIXED
        offset += bytes;
    }
    let _ = free_buffer(table, header);
    let _ = sys_close(fd);
}

// Memory of this module does not survive a call. The word at fork_state() is 0
// without --allow-fork, 1 before the first fork, and then the address of a
// table: whether this process is a child, and for each handle the child that
// was not waited for, as pid << 24 | descriptor, or 0. A program can therefore
// not name other processes and descriptors.
let MAX_CHILDREN: i64 = 64;

fn child_entry(handle: i64) -> i64 { return buffer_get(fork_state()) + handle * 8; }

// The descriptor for a handle, or -1.
fn fork_fd(handle: i64) -> i64 {
    if buffer_get(fork_state()) < 2 || handle < 0 || handle > MAX_CHILDREN { return -1; }
    let entry = buffer_get(child_entry(handle));
    if entry == 0 { return -1; }
    return if handle == 0 { 0 } else { entry & 0xffffff };
}

// Returns 0 in a new child process and a handle for the child in the parent,
// or a negative number without --allow-fork, when the system refuses or while
// there are MAX_CHILDREN. The
// two are connected by a socket: handle 0 is the parent, and replaces the
// child's standard input. They share standard output and file grants.
export fn wt_fork() -> i64 {
    if buffer_get(fork_state()) == 0 { return -1; }
    if buffer_get(fork_state()) == 1 {
        let table = alloc_buffer(PAGE); // cleared
        if table <= 0 { return -1; }
        buffer_set(fork_state(), table);
    }
    var handle: i64 = 1;
    while handle <= MAX_CHILDREN && buffer_get(child_entry(handle)) != 0 { handle += 1; }
    if handle > MAX_CHILDREN { return -1; }
    var pair: u8[8] = [0; 8];
    if sys_socketpair(1, 0x80001, 0, pair) != 0 { return -1; }
    let ours = (pair[0] as i64) | ((pair[1] as i64) << 8) | ((pair[2] as i64) << 16);
    let theirs = (pair[4] as i64) | ((pair[5] as i64) << 8) | ((pair[6] as i64) << 16);
    let parent = sys_getpid();
    let pid = sys_clone(17, 0, 0, 0, 0);
    if pid == 0 {
        // Do not outlive the parent, also when it ended before this call.
        let _ = sys_prctl(1, 9, 0, 0, 0);
        if sys_getppid() != parent { let _ = sys_exit_group(1); }
        if sys_dup3(theirs, 0, 0) != 0 { host_fail(); }
        let _ = sys_close(ours);
        let _ = sys_close(theirs);
        // A copy of the parent's side would keep an older child's connection open.
        for i in 1..MAX_CHILDREN + 1 {
            let entry = child_entry(i);
            if buffer_get(entry) != 0 { let _ = sys_close(buffer_get(entry) & 0xffffff); }
            buffer_set(entry, 0);
        }
        buffer_set(child_entry(0), 1);
        return 0;
    }
    let _ = sys_close(theirs);
    if pid < 0 { let _ = sys_close(ours); return -1; }
    buffer_set(child_entry(handle), (pid << 24) | ours);
    return handle;
}

// Writes all the bytes to a child, or to the parent for handle 0.
export fn wt_fork_send(handle: i64, ptr: i64, len: i64) -> i32 {
    guest_check(ptr, len);
    let fd = fork_fd(handle);
    if fd < 0 { return 0; }
    var pos: i64 = 0;
    while pos < len {
        let n = send_buffer(fd, store_address(ptr) + pos, len - pos);
        if n == -4 { continue; }
        if n <= 0 { return 0; }
        pos += n;
    }
    return 1;
}

// Appends exactly size bytes from the other side to a Goose array. Returns
// 0 without appending when the other side ends first.
export fn wt_fork_receive(handle: i64, control: i64, size: i64) -> i32 {
    let fd = fork_fd(handle);
    if fd < 0 || size < 0 || size > output_limit() { return 0; }
    if size == 0 { append_buffer(control, 0, 0); return 1; }
    let buf = alloc_buffer(size);
    if buf <= 0 { return 0; }
    var pos: i64 = 0;
    while pos < size {
        let n = read_buffer(fd, buf + pos, size - pos);
        if n == -4 { continue; }
        if n <= 0 { break; }
        pos += n;
    }
    if pos == size { append_buffer(control, buf, size); }
    let _ = free_buffer(buf, size);
    return if pos == size { 1 } else { 0 };
}

// Closes the connection and waits for a child to end. Returns its exit code,
// 256 plus the signal that ended it, or -1 for a bad handle.
export fn wt_fork_wait(handle: i64) -> i64 {
    let fd = fork_fd(handle);
    if fd < 0 || handle == 0 { return -1; }
    let _ = sys_close(fd);
    let pid = buffer_get(child_entry(handle)) >> 24;
    buffer_set(child_entry(handle), 0);
    var status: u8[8] = [0; 8];
    while true {
        let rc = sys_wait4(pid, status, 0, 0);
        if rc == -4 { continue; }
        if rc < 0 { return -1; }
        break;
    }
    let ended = (status[0] & 127) as i64;
    return if ended != 0 { 256 + ended } else { status[1] as i64 };
}

// Lets a child go on after its parent ended, without the parent's standard
// output and error. Returns 0 outside a child and when that is not possible.
export fn wt_fork_detach() -> i32 {
    if fork_fd(0) < 0 { return 0; }
    let sink = open_system("/dev/null", 2);
    if sink < 0 { return 0; }
    let ok = sys_dup3(sink, 1, 0) == 1 && sys_dup3(sink, 2, 0) == 2 && sys_prctl(1, 0, 0, 0, 0) == 0;
    let _ = sys_close(sink);
    return if ok { 1 } else { 0 };
}

// Stores { mode, bytes, mtime ns, ctime ns, inode, device } for a path.
export fn wt_stat(ptr: i64, len: i64, out: i64) -> i32 {
    guest_check(out, 48);
    let fd = open_path(ptr, len, true, 0x280000, 0);
    if fd < 0 { return 0; }
    var stat: i64[18] = [0; 18];
    let rc = sys_fstat(fd, stat);
    let _ = sys_close(fd);
    if rc != 0 { return 0; }
    let fields: i64[6] = [stat[3] & 0xffffffff, stat[6], stat[11] * 1000000000 + stat[12],
                          stat[13] * 1000000000 + stat[14], stat[1], stat[0]];
    var bytes: u8[48] = [0; 48];
    for i in 48 { bytes[i] = (fields[i / 8] >> (((i % 8) * 8) as u32)) as u8; }
    guest_store(out, bytes);
    return 1;
}
