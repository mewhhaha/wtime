// Pre-initialized images, forked workers and file identities for Linux x64
// standalone executables. docs/wtime-aot/x64-abi.md describes the imports.
extern fn guest_size() -> i64;
extern fn guest_resize(size: i64);
extern fn guest_pages() -> i64; // address of the current page count
extern fn guest_globals() -> i64;
extern fn guest_globals_size() -> i64;
extern fn guest_region_meta() -> i64; // guest offset of goosew's region table, or -1
extern fn guest_region_count() -> i64;
extern fn find_word(start: i64, end: i64, low: i64, size: i64) -> i64;
extern fn snapshot_slot() -> i64; // address of the image descriptor in .rodata
extern fn fork_state() -> i64; // address of a word, see child_entry()
extern fn output_left() -> i64; // bytes that --output-limit still permits
extern fn send_buffer(fd: i64, buf: i64, size: i64) -> i64; // a socket write without SIGPIPE
extern fn sys_map(addr: i64, size: i64, prot: i64, flags: i64, fd: i64, offset: i64) -> i64;
extern fn store_protect(addr: i64, size: i64, prot: i64) -> i64;
extern fn sys_sendfile(to: i64, from: i64, offset: i64, size: i64) -> i64;
extern fn write_buffer(fd: i64, buf: i64, size: i64) -> i64;
extern fn sys_pwrite(fd: i64, data: const u8[:], offset: i64) -> i64;
extern fn huge_pages() -> i64; // whether the program was built with --huge-pages
extern fn stat_names(table: i64, helpers: i64);
extern fn sys_preadv(fd: i64, vectors: i64[2048]&, count: i64, offset: i64) -> i64;
extern fn sys_lseek(fd: i64, offset: i64, whence: i64) -> i64;
extern fn sys_madvise(addr: i64, size: i64, advice: i64) -> i64;
extern fn sys_mincore(addr: i64, size: i64, out: u8[8]&) -> i64;
extern fn sys_poll_children(fds: i64[64]&, count: i64, timeout: i64) -> i64;
extern fn sys_memfd(name: u8[8]&, flags: i64) -> i64;
extern fn sys_truncate(fd: i64, size: i64) -> i64;
extern fn sys_getpid() -> i64;
extern fn sys_affinity(pid: i64, size: i64, mask: u8[1024]&) -> i64;
extern fn sys_getppid() -> i64;
extern fn sys_exit_group(code: i64) -> i64;
extern fn sys_socketpair(family: i64, kind: i64, protocol: i64, fds: u8[8]&) -> i64;
extern fn sys_dup3(from: i64, to: i64, flags: i64) -> i64;
extern fn sys_clone(flags: i64, stack: i64, parent: i64, child: i64, tls: i64) -> i64;
extern fn sys_wait4(pid: i64, status: u8[8]&, flags: i64, usage: i64) -> i64;
extern fn sys_prctl(option: i64, value: i64, c: i64, d: i64, e: i64) -> i64;
extern fn sys_close_range(first: i64, last: i64, flags: i64) -> i64;
extern fn view_futex(addr: i64, operation: i64, expected: i64, timeout: i64[2]&) -> i64;
extern fn sys_getattr(pid: i64, attr: i64[6]&, size: i64, flags: i64) -> i64;
extern fn sys_setattr(pid: i64, attr: i64[6]&, flags: i64) -> i64;

// The image is appended to a copy of the running executable, page aligned:
//   header: guest size, page count, globals size, small runs, large runs, 3 spare words
//   globals, then one { guest offset, bytes } pair for each run
//   the contents of the small runs, then those of the large runs, in order.
// The descriptor holds the header's file offset and its size with the runs.
// Small runs are read together and large runs are mapped copy-on-write.
// Memory that lanes use follows the rest of its region in the table.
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

// Like find_runs for the whole of what comes before goosew's regions, which has
// one large part that is mostly never touched. The kernel knows which pages are:
// 64 bits for each, where 0 means neither in memory nor swapped out. That says
// nothing about pages of a file, which are those of the large runs of the image
// that this process started from.
fn find_low_runs(runs: i64, end: i64) -> i64 {
    let fd = open_system("/proc/self/pagemap", 0);
    if fd < 0 { return find_runs(runs, 0, 0, end, end); }
    var mapped: i64 = 0; // the next large run
    var last: i64 = 0;
    let slot = snapshot_slot();
    let header = buffer_get(slot + 8);
    var table: i64 = 0;
    if buffer_get(slot) != 0 {
        let exe = open_system("/proc/self/exe", 0);
        if exe >= 0 {
            table = sys_map(0, header, 1, 2, exe, buffer_get(slot)); // MAP_PRIVATE
            let _ = sys_close(exe);
        }
        if table <= 0 { let _ = sys_close(fd); return find_runs(runs, 0, 0, end, end); }
        mapped = table + IMAGE_WORDS * 8 + buffer_get(table + 16) + buffer_get(table + 24) * 16;
        last = mapped + buffer_get(table + 32) * 16;
    }
    let map = alloc_buffer(65536);
    var count: i64 = if map > 0 { 0 } else { -1 };
    var at: i64 = 0;
    if count == 0 && sys_lseek(fd, store_address(0) / PAGE * 8, 0) < 0 { count = -1; }
    while at < end && count >= 0 {
        let n = read_buffer(fd, map, 65536);
        if n == -4 { continue; }
        if n <= 0 || n % 8 != 0 { count = -1; break; }
        for i in n / 8 {
            while mapped < last && buffer_get(mapped) + buffer_get(mapped + 8) <= at { mapped += 16; }
            let used = buffer_get(map + i * 8) != 0 || (mapped < last && buffer_get(mapped) <= at);
            if at < end && count >= 0 && used { count = find_runs(runs, count, at, at + PAGE, end); }
            at += PAGE;
        }
    }
    if map > 0 { let _ = free_buffer(map, 65536); }
    if table > 0 { let _ = free_buffer(table, header); }
    let _ = sys_close(fd);
    return count;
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

fn write_image(fd: i64, table: i64, capacity: i64, light: bool) -> bool {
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
        count = find_low_runs(runs, buffer_get(entries + 16));
        for i in regions {
            let entry = entries + i * 32;
            let used = buffer_get(entry);
            let high = buffer_get(entry + 24);
            if count >= 0 { count = find_runs(runs, count, buffer_get(entry + 16), if used > high { used } else { high }, size); }
            for lane in lane_count() {
                if count >= 0 { count = find_runs(runs, count, lane_start(i, lane), lane_used(i, lane), size); }
            }
        }
        if count >= 0 && lane_count() > 0 { count = find_runs(runs, count, lane_table() - store_address(0), size, size); }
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
    let kind: u8[1] = [if light { 1 } else { 0 }];
    return sys_pwrite(fd, kind, slot + 24 - 0x400000) == 1 && sys_pwrite(fd, words, slot - 0x400000) == 16;
}

// Writes an executable that starts from the current memory and globals by
// calling the wt_resume export. Returns 1, or 0 if the file could not be written.
// An older file of that name stays until the new one is complete.
export fn wt_snapshot(ptr: i64, len: i64) -> i32 { return snapshot(ptr, len, false); }

// The same for an executable that does little and should start fast. It leaves
// out the huge pages of --huge-pages, which take time to fill.
export fn wt_snapshot_light(ptr: i64, len: i64) -> i32 { return snapshot(ptr, len, true); }

fn snapshot(ptr: i64, len: i64, light: bool) -> i32 {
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
        ok = write_image(fd, table, capacity, light);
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
    // Reading a few pages into each region must not fill a huge page for each.
    let _ = sys_madvise(base, size, 15); // MADV_NOHUGEPAGE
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
    if buffer_get(slot + 24) == 0 && huge_pages() != 0 { let _ = sys_madvise(base, size, 14); }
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
        if buffer_get(child_entry(LANES_FD)) != 0 { let _ = sys_close(buffer_get(child_entry(LANES_FD))); }
        buffer_set(child_entry(LANES_FD), 0);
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
    var pos: i64 = 0;
    if size <= input_chunk.len {
        while pos < size {
            let n = sys_read(fd, input_chunk[pos..size]);
            if n == -4 { continue; }
            if n <= 0 { return 0; }
            pos += n;
        }
        guest_append(control, input_chunk[..size]);
        return 1;
    }
    let buf = alloc_buffer(size);
    if buf <= 0 { return 0; }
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

// Returns the handle of a child that sent something or ended, or 0 if there was
// none for some milliseconds. A negative time has no end, but without children
// the call returns at once.
export fn wt_fork_poll(timeout: i64) -> i64 {
    if buffer_get(fork_state()) < 2 { return 0; }
    // Eight bytes for each child: the descriptor, POLLIN, and the answer in the
    // high half.
    var fds: i64[64] = [0; 64];
    var handles: i64[64] = [0; 64];
    var count: i64 = 0;
    for i in 1..MAX_CHILDREN + 1 {
        if fork_fd(i) >= 0 {
            fds[count] = fork_fd(i) | (1 << 32);
            handles[count] = i;
            count += 1;
        }
    }
    var found: i64 = 0;
    while count > 0 && found == 0 {
        let n = sys_poll_children(fds, count, timeout);
        if n == -4 { continue; }
        if n <= 0 { break; }
        for i in count {
            if found == 0 && fds[i] >> 48 != 0 { found = handles[i]; }
        }
    }
    return found;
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

fn decimal(text: const u8[:], at: i64&) -> i64 {
    var value: i64 = 0;
    while at < text.len && text[at] >= '0' && text[at] <= '9' && value < 1 << 40 {
        value = value * 10 + (text[at] - '0');
        at += 1;
    }
    return value;
}

// How many processors the program may keep busy: those that it may run on, or
// fewer when its control group (version 2) limits the time. At least 1.
export fn wt_processors() -> i64 {
    var mask: u8[1024] = [0; 1024];
    let size = sys_affinity(0, 1024, mask);
    var count: i64 = 0;
    if size > 0 && size <= 1024 {
        for i in size {
            var b = mask[i];
            while b != 0 { b &= b - 1; count += 1; }
        }
    }
    let fd = open_system("/sys/fs/cgroup/cpu.max", 0);
    if fd >= 0 {
        var text: u8[64] = [0; 64]; // "QUOTA PERIOD" in microseconds, or "max PERIOD"
        let read = sys_read(fd, text);
        let _ = sys_close(fd);
        var at: i64 = 0;
        let quota = decimal(text, at);
        at += 1;
        let period = decimal(text, at);
        if read > 0 && quota > 0 && period > 0 {
            let whole = (quota + period - 1) / period;
            if whole < count { count = whole; }
        }
    }
    return if count > 0 { count } else { 1 };
}

// Lanes let children append to the program's growable arrays where the parent
// and each other can read it. The upper half of every goosew region belongs to
// them, in equal parts, and is shared memory while they run. The parent goes on
// in the lower half. So an element keeps its index in all processes, and no two
// processes add the same one.
//
// The end of the last region has a table, which is therefore part of an image:
// the number of lanes, the guest address of each region's array header, and for
// each region and lane the cursor that the child saved. Lanes are open if no region
// may grow up to there. A region without a header in static data belongs to local
// arrays, which stay private, or is empty.
let LANE_TABLE: i64 = 1 << 20;
let MAX_LANES: i64 = 32;
let HUGE_PAGE: i64 = 1 << 21;
let LANES_FD: i64 = 100; // where the fork table has the descriptor of the shared memory
let SHMEM_THP: i64 = 101; // 0 = unknown, 1 = native shmem THP (advise/always), 2 = needs MADV_COLLAPSE (never)
let HELPED: i64 = 102; // the address of the helper's table
let HELPER_PID: i64 = 103;

fn region_word(region: i64, word: i64) -> i64 { return buffer_get(store_address(guest_region_meta()) + region * 32 + word * 8); }

// The first region can start below its place, so that it is at a low address.
fn region_stride() -> i64 {
    let last = guest_region_count() - 1;
    return region_word(last, 2) - region_word(last - 1, 2);
}

// Half of a region without what goosew leaves free at its end.
fn region_half() -> i64 { return region_stride() / 2 - LANE_TABLE; }

// Where the lanes of a region start. Elements there have an index below 2^32,
// because programs store indexes in 32 bits.
fn lane_middle(region: i64) -> i64 { return buffer_get(lane_table() + 8 + (guest_region_count() + region) * 8); }

fn lane_middle_for(element: i64) -> i64 {
    let half = region_half();
    let limit = (element << 31) - LANE_TABLE;
    return if limit < half { limit } else { half };
}

fn lane_table() -> i64 { return store_address(region_word(guest_region_count() - 1, 2) + region_half() * 2 - LANE_TABLE); }

fn lane_count() -> i64 {
    let last = guest_region_count() - 1;
    if guest_region_meta() < 0 || last < 1 || region_stride() < 1 << 28 ||
        region_word(last, 1) - region_word(last, 2) >= region_half() * 2 { return 0; }
    return buffer_get(lane_table());
}

fn lane_header(region: i64) -> i64 { return lane_table() + 8 + region * 8; }

fn lane_end(region: i64, lane: i64) -> i64 {
    return lane_table() + 8 + (guest_region_count() * 2 + region * lane_count() + lane) * 8;
}

fn lane_size(region: i64) -> i64 { return (lane_middle(region) - LANE_TABLE) / lane_count() & -HUGE_PAGE; }

fn lane_start(region: i64, lane: i64) -> i64 { return region_word(region, 2) + lane_middle(region) + lane * lane_size(region); }

// A file in memory for lanes, or a negative number.
fn lane_memory(size: i64) -> i64 {
    var name: u8[8] = [0; 8];
    name[0] = 'l';
    let fd = sys_memfd(name, 1); // MFD_CLOEXEC
    if fd < 0 || sys_truncate(fd, size) == 0 { return fd; }
    let _ = sys_close(fd);
    return -1;
}

fn detect_shmem_thp() -> i64 {
    let fd = open_system("/sys/kernel/mm/transparent_hugepage/shmem_enabled", 0);
    if fd < 0 { return 0; }
    var text: u8[128] = [0; 128];
    let n = sys_read(fd, text);
    let _ = sys_close(fd);
    if n <= 0 { return 0; }
    // Format: "always within_size advise [never] deny force"
    var i: i64 = 0;
    while i + 2 < n {
        if text[i] == '[' {
            let c = text[i + 1];
            // 'a' = always/advise, 'w' = within_size, 'f' = force -> native shmem THP
            if c == 'a' || c == 'w' || c == 'f' { return 1; }
            // 'n' = never, 'd' = deny -> needs MADV_COLLAPSE
            if c == 'n' || c == 'd' { return 2; }
            return 0;
        }
        i += 1;
    }
    return 0;
}

// Notes where the headers in static data are whose arrays have elements, until none is missing. Returns how many still are.
fn find_headers(headers: i64, missing: i64, start: i64, end: i64) -> i64 {
    let meta = guest_region_meta();
    var left = missing;
    var at = store_address(start);
    while left > 0 {
        at = find_word(at, store_address(end), meta, guest_region_count() * 32);
        if at >= store_address(end) { break; }
        let entry = buffer_get(at);
        if (entry - meta) % 32 == 0 {
            let region = (entry - meta) / 32;
            let length = buffer_get(at - 8);
            let used = region_word(region, 0) - region_word(region, 2);
            if buffer_get(at - 16) == region_word(region, 2) && length > 0 && used >= length && used % length == 0 && used < lane_middle_for(used / length) &&
                buffer_get(headers + region * 8) == 0 {
                buffer_set(headers + region * 8, at - 16 - store_address(0));
                left -= 1;
            }
        }
        at += 8;
    }
    return left;
}

// Prepares lanes for children that are made later. Returns 0 if the program has
// no regions of at least 256 MiB, had lanes before, or may not fork.
export fn wt_lanes_open(count: i64) -> i32 {
    let meta = guest_region_meta();
    let regions = guest_region_count();
    if buffer_get(fork_state()) == 0 || meta < 0 || regions < 2 || count < 1 || count > MAX_LANES || lane_count() > 0 ||
        64 + regions * (count + 2) * 8 > LANE_TABLE / 2 || regions > MAX_RUNS / 4 { return 0; }
    let entries = store_address(meta);
    let stride = region_stride();
    if stride < 1 << 28 { return 0; }
    if buffer_get(fork_state()) == 1 {
        let table = alloc_buffer(PAGE); // cleared
        if table <= 0 { return 0; }
        buffer_set(fork_state(), table);
    }

    // The header of an array has the region's start, the length and the region's entry.
    let headers = alloc_buffer(regions * 8);
    if headers <= 0 { return 0; }
    // They lie at both ends of the static data, which can be megabytes, with unused memory after it. So look right
    // after the table first and stop when each array that has elements is there.
    var missing: i64 = 0;
    for i in regions { if region_word(i, 0) > region_word(i, 2) { missing += 1; } }
    let first = region_word(0, 2);
    let end = if meta + regions * 32 + LANE_TABLE < first { meta + regions * 32 + LANE_TABLE } else { first };
    let near = if meta + regions * 32 + PAGE < end { meta + regions * 32 + PAGE } else { end };
    missing = find_headers(headers, missing, meta, near);
    missing = find_headers(headers, missing, 16, meta);
    let _ = find_headers(headers, missing, near, end);
    let size = region_word(regions - 1, 2) + stride;
    let fd = lane_memory(size);
    if fd < 0 {
        let _ = free_buffer(headers, regions * 8);
        return 0;
    }
    if guest_size() < size {
        if store_protect(store_address(guest_size()), size - guest_size(), 3) != 0 { host_fail(); }
        guest_resize(size);
        buffer_set(guest_pages(), size >> 16);
    }
    let middles = alloc_buffer(regions * 8);
    if middles <= 0 { host_fail(); }
    for i in regions {
        var half = region_half();
        let header = buffer_get(headers + i * 8);
        if header != 0 { half = lane_middle_for((region_word(i, 0) - region_word(i, 2)) / buffer_get(store_address(header + 8))); }
        let middle = (region_word(i, 2) + half) & -HUGE_PAGE;
        half = middle - region_word(i, 2);
        buffer_set(middles + i * 8, half);
        buffer_set(entries + i * 32 + 8, middle);
        let shared = if i == regions - 1 { region_word(i, 2) + region_half() * 2 - middle } else { half & -HUGE_PAGE }; // with the table
        if sys_map(store_address(middle), shared, 3, 0x4011, fd, middle) != store_address(middle) {
            host_fail(); // MAP_SHARED | MAP_FIXED | MAP_NORESERVE
        }
        let _ = sys_madvise(store_address(middle), shared, 14); // MADV_HUGEPAGE on shared memfd lanes
        // A program that needs lanes makes large arrays. Huge pages for what only
        // those reach save most of the page faults.
        let large = (store_address(region_word(i, 0)) + HUGE_PAGE - 1) & -HUGE_PAGE;
        let end = store_address(middle) & -HUGE_PAGE;
        if large < end { let _ = sys_madvise(large, end - large, 14); } // MADV_HUGEPAGE
    }
    buffer_set(lane_table(), count);
    for i in regions {
        buffer_set(lane_header(i), buffer_get(headers + i * 8));
        buffer_set(lane_header(regions + i), buffer_get(middles + i * 8));
    }
    let _ = free_buffer(middles, regions * 8);
    let _ = free_buffer(headers, regions * 8);
    buffer_set(child_entry(LANES_FD), fd);
    buffer_set(child_entry(SHMEM_THP), detect_shmem_thp());
    if shmem_thp_mode() == 2 {
        let helped = alloc_buffer(regions * count * 8);
        if helped > 0 {
            buffer_set(child_entry(HELPED), helped);
            start_helper();
        }
    }
    return 1;
}

// MADV_COLLAPSE has every processor empty its queues of pages and waits for that, so a process that makes its own huge
// pages sleeps several times longer than the page takes, and the clearing of the page comes on top. A helper does both
// for all lanes while the programs go on. It sleeps until a lane has filled a quarter of its last page. If it comes too
// late, or there is none, the system uses small pages, or the processes make the pages themselves.
//
// It shares words in the second half of the lane table, which images leave out. They only matter for speed, so that
// it does no harm if processes miss what others store there.
let HELPER: i64 = LANE_TABLE / 2;
let HELPER_RUNS: i64 = HELPER; // 1 while there is one
let HELPER_SLEEPS: i64 = HELPER + 8;

fn helper_word(at: i64) -> i64 { return lane_table() + at; }

// How many pages a lane should have when it has so many bytes: always one more than it uses, and two from the first
// quarter of a page on.
fn pages_for(used: i64) -> i64 { return if used < 524288 { 0 } else { (used + HUGE_PAGE / 4 * 3) / HUGE_PAGE + 1 }; }

fn has_helper() -> bool { return buffer_get(helper_word(HELPER_RUNS)) == 1; }

fn wake_helper() {
    if buffer_get(helper_word(HELPER_SLEEPS)) == 0 { return; }
    buffer_set(helper_word(HELPER_SLEEPS), 0);
    var none: i64[2] = [0; 2];
    let _ = view_futex(helper_word(HELPER_SLEEPS), 1, 1, none); // FUTEX_WAKE
}

fn start_helper() {
    if wt_processors() < 2 { return; }
    let owner = sys_getpid();
    buffer_set(helper_word(HELPER_RUNS), 1);
    let pid = sys_clone(0, 0, 0, 0, 0);
    if pid < 0 { buffer_set(helper_word(HELPER_RUNS), 0); }
    if pid > 0 { buffer_set(child_entry(HELPER_PID), pid); }
    if pid != 0 { return; }
    // It ends with its owner, and holds no file or connection open.
    let _ = sys_prctl(1, 9, 0, 0, 0);
    if sys_getppid() != owner { let _ = sys_exit_group(0); }
    let _ = sys_close_range(0, 0xffffffff, 0);
    // It works for some microseconds at a time and then waits for the system. With a short slice, 0.1 ms, it starts at
    // once if all processors are busy, and not when one of the others has used up its own slice of some milliseconds.
    var attr: i64[6] = [0; 6];
    if sys_getattr(0, attr, 48, 0) == 0 {
        attr[3] = 100000;
        let _ = sys_setattr(0, attr, 0);
    }
    while has_helper() {
        buffer_set(helper_word(HELPER_SLEEPS), 1);
        if help_lanes() { continue; }
        var moment: i64[2] = [0, 20000000];
        let _ = view_futex(helper_word(HELPER_SLEEPS), 0, 1, moment); // FUTEX_WAIT
    }
    let _ = sys_exit_group(0);
}

fn stop_helper() {
    if lane_count() == 0 || !has_helper() { return; }
    buffer_set(helper_word(HELPER_RUNS), 0);
    wake_helper();
    var status: u8[8] = [0; 8];
    while sys_wait4(buffer_get(child_entry(HELPER_PID)), status, 0x40000000, 0) == -4 {} // __WALL: it ends without a signal
}

// Makes the next pages of all lanes that need them, and reports whether there was one.
fn help_lanes() -> bool {
    let lanes = lane_count();
    var found = false;
    for i in guest_region_count() {
        if buffer_get(lane_header(i)) == 0 { continue; }
        for lane in lanes {
            let used = buffer_get(lane_end(i, lane)) - lane_start(i, lane);
            if help_lane(i, lane, pages_for(used)) { found = true; }
        }
    }
    return found;
}

// Makes the first count pages of a lane, as far as they are missing. The helper's own table has how many it made.
fn help_lane(region: i64, lane: i64, count: i64) -> bool {
    let done = child_entry(HELPED) + (region * lane_count() + lane) * 8;
    var at = buffer_get(done);
    if at >= count { return false; }
    let first = (store_address(lane_start(region, lane)) + HUGE_PAGE - 1) & -HUGE_PAGE;
    let limit = store_address(lane_start(region, lane) + lane_size(region));
    let end = if count * HUGE_PAGE + first < limit { count * HUGE_PAGE + first } else { limit };
    buffer_set(done, if end >= limit { 1 << 40 } else { (end - first) / HUGE_PAGE });
    var page = first + at * HUGE_PAGE;
    while page < end {
        if is_warm(page) { page += HUGE_PAGE; continue; }
        var run = page;
        while run < end && (run == page || !is_warm(run)) {
            let _ = sys_madvise(run, 1, if shmem_thp_mode() == 1 { 23 } else { 22 }); // MADV_POPULATE_WRITE or _READ
            run += HUGE_PAGE;
        }
        if shmem_thp_mode() != 1 { let _ = sys_madvise(page, run - page, 25); } // MADV_COLLAPSE
        page = run;
    }
    return true;
}

// What this process appends to any array from now on goes to a lane of its own.
// The lengths of the arrays jump there.
export fn wt_lanes_enter(lane: i64) -> i32 {
    if lane < 0 || lane >= lane_count() { return 0; }
    let entries = store_address(guest_region_meta());
    for i in guest_region_count() {
        if buffer_get(lane_header(i)) == 0 { continue; }
        let entry = entries + i * 32;
        let header = store_address(buffer_get(lane_header(i)));
        let base = buffer_get(entry + 16);
        let element = (buffer_get(entry) - base) / buffer_get(header + 8);
        let start = lane_start(i, lane);
        let length = (start - base + element - 1) / element;
        buffer_set(header + 8, length);
        buffer_set(entry + 8, start + lane_size(i));
        buffer_set(entry, base + length * element);
        buffer_set(entry + 24, base + length * element);
    }
    return 1;
}

// Where the elements of a lane end, or its start if it has none.
fn lane_used(region: i64, lane: i64) -> i64 {
    let start = lane_start(region, lane);
    let end = buffer_get(lane_end(region, lane));
    return if end > start && end <= start + lane_size(region) && buffer_get(lane_header(region)) != 0 { end } else { start };
}

// Asks for a huge page where the lane goes on soon. The system does not use them
// for shared memory by itself when shmem_enabled=never, and small pages cost a fault each in the child
// and more in every process that reads the lane. Without support nothing changes.
// State is kept in the fork_state() table because support module linear memory does not survive calls.
fn shmem_thp_mode() -> i64 {
    if buffer_get(fork_state()) < 2 { return 0; }
    return buffer_get(child_entry(SHMEM_THP));
}

fn set_shmem_thp_mode(mode: i64) {
    if buffer_get(fork_state()) >= 2 { buffer_set(child_entry(SHMEM_THP), mode); }
}

fn lane_ahead(region: i64, lane: i64, end: i64) {
    let mode = shmem_thp_mode();
    if mode == 1 { return; }
    let page = store_address(end + HUGE_PAGE - 1) & -HUGE_PAGE;
    if page + HUGE_PAGE > store_address(lane_start(region, lane) + lane_size(region)) || is_warm(page) { return; }
    if mode == 0 {
        let _ = sys_madvise(page, 1, 23); // MADV_POPULATE_WRITE (non-destructive)
        if is_warm(page) { set_shmem_thp_mode(1); return; }
        set_shmem_thp_mode(2);
    } else {
        let _ = sys_madvise(page, 1, 22); // MADV_POPULATE_READ (non-destructive)
    }
    let _ = sys_madvise(page, HUGE_PAGE, 25); // MADV_COLLAPSE
}

fn is_warm(page: i64) -> bool {
    var found: u8[8] = [0; 8];
    return sys_mincore(page + HUGE_PAGE - PAGE, PAGE, found) == 0 && (found[0] & 1) == 1;
}

// Makes one huge page of a lane before the program gets there, so that a process that has nothing else to do saves
// another one the time. Pages count from 0. The lane is in the array of the elements at ptr. Returns 0 if there is no
// such page.
export fn wt_lanes_warm(ptr: i64, count: i64, lane: i64, number: i64) -> i32 {
    guest_check(ptr, count);
    if lane < 0 || lane >= lane_count() || number < 0 || number > 1 << 20 { return 0; }
    var region = guest_region_count() - 1;
    while region > 0 && ptr < region_word(region, 2) { region -= 1; }
    let start = lane_start(region, lane);
    let page = ((store_address(start) + HUGE_PAGE - 1) & -HUGE_PAGE) + number * HUGE_PAGE;
    if page + HUGE_PAGE > store_address(start + lane_size(region)) { return 0; }
    if is_warm(page) { return 1; }
    let mode = shmem_thp_mode();
    if mode == 1 {
        let _ = sys_madvise(page, 1, 23); // MADV_POPULATE_WRITE allocates a 2 MiB shmem folio under shmem_enabled=advise
        return 1;
    }
    if mode == 2 {
        let _ = sys_madvise(page, 1, 22); // MADV_POPULATE_READ maps zero page cheaply before MADV_COLLAPSE
        return if sys_madvise(page, HUGE_PAGE, 25) == 0 { 1 } else { 0 };
    }
    let _ = sys_madvise(page, 1, 23);
    if is_warm(page) { set_shmem_thp_mode(1); return 1; }
    set_shmem_thp_mode(2);
    return if sys_madvise(page, HUGE_PAGE, 25) == 0 { 1 } else { 0 }; // MADV_COLLAPSE
}

// Asks for huge pages for elements in a lane that the program will use in no order, so that the pages of a large table
// do not cost a fault each in every process. The elements keep their values, also those that others store meanwhile.
export fn wt_lanes_fill(ptr: i64, count: i64, size: i64) -> i32 {
    guest_check(ptr, count * size);
    var page = (store_address(ptr) + HUGE_PAGE - 1) & -HUGE_PAGE;
    let end = store_address(ptr) + count * size;
    var failed = false;
    var mode = shmem_thp_mode();
    while page + HUGE_PAGE <= end {
        if !is_warm(page) {
            if mode == 1 {
                let _ = sys_madvise(page, 1, 23);
            } else if mode == 2 {
                let run_start = page;
                var run_end = page + HUGE_PAGE;
                let _ = sys_madvise(page, 1, 22);
                var run_pages: i64 = 1;
                while run_pages < 16 && run_end + HUGE_PAGE <= end && !is_warm(run_end) {
                    let _ = sys_madvise(run_end, 1, 22);
                    run_end += HUGE_PAGE;
                    run_pages += 1;
                }
                if sys_madvise(run_start, run_end - run_start, 25) != 0 {
                    if run_pages > 1 {
                        var p = run_start;
                        while p < run_end {
                            if sys_madvise(p, HUGE_PAGE, 25) != 0 { failed = true; }
                            p += HUGE_PAGE;
                        }
                    } else {
                        failed = true;
                    }
                }
                page = run_end;
                continue;
            } else {
                let _ = sys_madvise(page, 1, 23);
                if is_warm(page) {
                    mode = 1;
                    set_shmem_thp_mode(1);
                } else {
                    mode = 2;
                    set_shmem_thp_mode(2);
                    if sys_madvise(page, HUGE_PAGE, 25) != 0 { failed = true; }
                }
            }
        }
        page += HUGE_PAGE;
    }
    return if failed { 0 } else { 1 };
}

fn lane_collapse_existing(region: i64, lane: i64) {
    let mode = shmem_thp_mode();
    if mode == 1 { return; }
    let start = lane_start(region, lane);
    let page = (store_address(start) + HUGE_PAGE - 1) & -HUGE_PAGE;
    if page + HUGE_PAGE > store_address(start + lane_size(region)) { return; }
    // Never infer mode == 1 from an already-warm page: parsers may have collapsed it via wt_lanes_warm.
    if is_warm(page) { return; }
    if mode == 0 {
        let _ = sys_madvise(page, 1, 23);
        if is_warm(page) { set_shmem_thp_mode(1); return; }
        set_shmem_thp_mode(2);
        let _ = sys_madvise(page, HUGE_PAGE, 25); // MADV_COLLAPSE
        return;
    }
    // Page 0 was already written with 4 KiB pages (shmem_enabled=never); collapse into a 2 MiB huge page.
    let _ = sys_madvise(page, 1, 22);
    let _ = sys_madvise(page, HUGE_PAGE, 25); // MADV_COLLAPSE
}

fn lane_ahead_page(region: i64, lane: i64, page: i64) {
    let mode = shmem_thp_mode();
    if mode == 1 { return; }
    let aligned = page & -HUGE_PAGE;
    if aligned + HUGE_PAGE > store_address(lane_start(region, lane) + lane_size(region)) || is_warm(aligned) { return; }
    if mode == 0 {
        let _ = sys_madvise(aligned, 1, 23); // MADV_POPULATE_WRITE (non-destructive)
        if is_warm(aligned) { set_shmem_thp_mode(1); return; }
        set_shmem_thp_mode(2);
    } else {
        let _ = sys_madvise(aligned, 1, 22); // MADV_POPULATE_READ (non-destructive)
    }
    let _ = sys_madvise(aligned, HUGE_PAGE, 25); // MADV_COLLAPSE
}

// Makes what this process appended so far part of the images and the memory
// that the parent keeps.
export fn wt_lanes_save(lane: i64) -> i32 {
    if lane < 0 || lane >= lane_count() { return 0; }
    // Programs call this often, so keep the loop short.
    let entries = store_address(guest_region_meta());
    let ends = lane_end(0, lane);
    let step = lane_count() * 8;
    let mode = shmem_thp_mode();
    let helper = mode == 2 && has_helper();
    var need = false;
    for i in guest_region_count() {
        let end = buffer_get(entries + i * 32);
        let before = buffer_get(ends + i * step);
        buffer_set(ends + i * step, end);
        if mode == 1 { continue; }
        let start = lane_start(i, lane);
        if helper {
            if pages_for(end - start) > pages_for(before - start) { need = true; }
            continue;
        }
        if before == 0 {
            if end - start >= 524288 {
                lane_collapse_existing(i, lane);
                if end - start >= HUGE_PAGE / 2 { lane_ahead(i, lane, end); }
            }
        } else {
            if before - start < 524288 && end - start >= 524288 { lane_collapse_existing(i, lane); }
            let p0 = (before + HUGE_PAGE / 2) / HUGE_PAGE;
            let p1 = (end + HUGE_PAGE / 2) / HUGE_PAGE;
            if p1 > p0 {
                if p1 - p0 <= 24 {
                    var k = p0 + 1;
                    while k <= p1 {
                        lane_ahead_page(i, lane, store_address(k * HUGE_PAGE));
                        k += 1;
                    }
                } else {
                    lane_ahead(i, lane, end);
                }
            }
        }
    }
    if need { wake_helper(); }
    return 1;
}

// Advances the length of a 4-byte-element array inside an already-mapped zero lane without zero-filling.
export fn wt_lanes_grow(ptr: i64, count: i64, new_len: i64) -> i32 {
    guest_check(ptr, count);
    if lane_count() == 0 || new_len < 0 { return 0; }
    var region = guest_region_count() - 1;
    while region > 0 && ptr < region_word(region, 2) { region -= 1; }
    let hdr_off = buffer_get(lane_header(region));
    if hdr_off == 0 { return 0; }
    let entry = store_address(guest_region_meta()) + region * 32;
    let header = store_address(hdr_off);
    let cur_len = buffer_get(header + 8);
    if new_len <= cur_len { return 1; }
    let base = buffer_get(entry + 16);
    if buffer_get(entry) - base != cur_len * 4 { return 0; }
    let limit = buffer_get(entry + 8);
    let new_end = base + new_len * 4;
    if new_end > limit { return 0; }
    buffer_set(header + 8, new_len);
    buffer_set(entry, new_end);
    buffer_set(entry + 24, new_end);
    return 1;
}

// In the parent: what the children saved becomes its own memory. They must not
// write to it any more, and what they did not save is lost.
export fn wt_lanes_close() -> i32 { return own_lanes(lane_count()); }

// The same for the lanes below count only. The others stay shared with the
// children that are made from now on, but what these save is only for their own
// images, so that a child can write an image while others go on.
export fn wt_lanes_settle(count: i64) -> i32 {
    if count < 1 || count >= lane_count() { return 0; }
    return own_lanes(count);
}

// Before a fork: the lanes from first on become empty memory that this process shares with the children made from now on,
// as after wt_lanes_settle(first). That is also possible in a program that started from an image. Returns 0 if there are
// no such lanes or they are still shared.
export fn wt_lanes_renew(first: i64) -> i32 {
    let count = lane_count();
    if buffer_get(fork_state()) == 0 || first < 0 || first >= count { return 0; }
    if buffer_get(fork_state()) >= 2 && buffer_get(child_entry(LANES_FD)) != 0 { return 0; }
    let last = guest_region_count() - 1;
    let fd = lane_memory(region_word(last, 2) + region_stride());
    if fd < 0 { return 0; }
    for i in last + 1 {
        let start = lane_start(i, first);
        let size = lane_size(i) * (count - first);
        if sys_map(store_address(start), size, 3, 0x4011, fd, start) != store_address(start) { host_fail(); }
        let _ = sys_madvise(store_address(start), size, 14); // MADV_HUGEPAGE
        for lane in first..count { buffer_set(lane_end(i, lane), 0); }
    }
    let _ = sys_close(fd);
    return 1;
}

fn own_lanes(count: i64) -> i32 {
    if buffer_get(fork_state()) < 2 || buffer_get(child_entry(LANES_FD)) == 0 { return 0; }
    stop_helper(); // this process gets a table of its own
    let fd = buffer_get(child_entry(LANES_FD));
    let regions = guest_region_count();
    for i in regions {
        var end: i64 = 0;
        for lane in count {
            let used = lane_used(i, lane);
            if used > lane_start(i, lane) { end = used; }
        }
        let start = lane_start(i, 0);
        own_memory(fd, start, (end + PAGE - 1) & -PAGE);
    }
    // The table too, with a copy of each page, because others can still write to the shared one.
    let table = lane_table() - store_address(0);
    let size = 8 + regions * (lane_count() + 2) * 8;
    own_memory(fd, table, (table + size + PAGE - 1) & -PAGE);
    var at: i64 = 0;
    while at < size {
        let word = store_address(table + at);
        buffer_set(word, buffer_get(word));
        at += PAGE;
    }
    let _ = sys_close(fd);
    buffer_set(child_entry(LANES_FD), 0);
    return 1;
}

fn own_memory(fd: i64, start: i64, end: i64) {
    // MAP_PRIVATE | MAP_FIXED | MAP_NORESERVE
    if end > start && sys_map(store_address(start), end - start, 3, 0x4012, fd, start) != store_address(start) { host_fail(); }
}

// Whether the bytes are in a lane that this process, which has had no parent, shares with its children.
fn in_open_lane(ptr: i64, size: i64) -> bool {
    if lane_count() == 0 || buffer_get(fork_state()) < 2 || buffer_get(child_entry(LANES_FD)) == 0 { return false; }
    var region = guest_region_count() - 1;
    while region > 0 && ptr < region_word(region, 2) { region -= 1; }
    return buffer_get(lane_header(region)) != 0 && ptr >= lane_start(region, 0) && ptr + size <= lane_start(region, 0) + lane_count() * lane_size(region);
}

// Before a fork: clears the pages that lie in count elements of size bytes and shares them with the children, so
// that each process reads what another one stores there.
export fn wt_memory_share(ptr: i64, count: i64, size: i64) -> i32 {
    guest_check(ptr, count * size);
    let start = (store_address(ptr) + PAGE - 1) & -PAGE;
    let end = (store_address(ptr) + count * size) & -PAGE;
    if in_open_lane(ptr, count * size) {
        // All processes have these already. A mapping of their own would split the huge page around them in each one.
        var at = start;
        while at < end {
            if buffer_get(at) != 0 { buffer_set(at, 0); }
            at += 8;
        }
        return if end > start { 1 } else { 0 };
    }
    // MAP_SHARED | MAP_FIXED | MAP_ANONYMOUS | MAP_NORESERVE
    return if end > start && sys_map(start, end - start, 3, 0x4031, -1, 0) == start { 1 } else { 0 };
}

// Stores a line for each name in a directory, in no order: what the entry is, then the name. f stands for a file, d for
// a directory and ? for a link or anything else, which the caller has to ask about. Like gs_os_list_dir it leaves out
// names with a newline. Returns the size of the lines, or -1 if the path cannot be read or the lines do not fit in size.
export fn wt_list_kinds(ptr: i64, len: i64, out_ptr: i64, size: i64) -> i64 {
    guest_check(out_ptr, size);
    let fd = open_path(ptr, len, true, 0x90000, 0);
    if fd < 0 { return -1; }
    var ok = false;
    var total: i64 = 0;
    while true {
        let n = sys_getdents(fd, input_chunk);
        if n == -4 { continue; }
        ok = n == 0;
        if n <= 0 { break; }
        // The lines go to the front of the same buffer, because a line is shorter than its entry.
        var out: i64 = 0;
        var pos: i64 = 0;
        while pos < n {
            let entry = if n - pos < 20 { 0 } else { (input_chunk[pos + 16] as i64) + (input_chunk[pos + 17] as i64) * 256 };
            if entry < 20 || entry > n - pos { break; }
            let kind = input_chunk[pos + DIRENT_NAME - 1];
            let line = out;
            var at = pos + DIRENT_NAME;
            pos += entry;
            input_chunk[out] = if kind == 8 { 'f' } else if kind == 4 { 'd' } else { '?' };
            out += 1;
            while at < pos && input_chunk[at] != 0 && input_chunk[at] != 10 {
                input_chunk[out] = input_chunk[at];
                out += 1;
                at += 1;
            }
            let name = out - line - 1;
            if name == 0 || at == pos || input_chunk[at] != 0 || (input_chunk[line + 1] == 46 && (name == 1 || (name == 2 && input_chunk[line + 2] == 46))) {
                out = line;
                continue;
            }
            input_chunk[out] = 10;
            out += 1;
        }
        if pos < n || out > size - total { break; }
        guest_store(out_ptr + total, input_chunk[..out]);
        total += out;
    }
    let _ = sys_close(fd);
    return if ok { total } else { -1 };
}

// Stores { mode, bytes, mtime ns, ctime ns, inode, device } for a path.
export fn wt_stat(ptr: i64, len: i64, out: i64) -> i32 {
    guest_check(out, 48);
    var stat: i64[18] = [0; 18];
    if !path_stat(ptr, len, true, stat) { return 0; }
    let fields: i64[6] = [stat[3] & 0xffffffff, stat[6], stat[11] * 1000000000 + stat[12],
                          stat[13] * 1000000000 + stat[14], stat[1], stat[0]];
    var bytes: u8[48] = [0; 48];
    for i in 48 { bytes[i] = (fields[i / 8] >> (((i % 8) * 8) as u32)) as u8; }
    guest_store(out, bytes);
    return 1;
}

// The same for count names at once, which several threads ask the kernel for.
// names has absolute paths, each with a zero byte after it, and starts the place
// of the second character of each. The fields of a path that names nothing are
// zero. Returns 0 without an answer when not the whole file system is granted.
export fn wt_stat_all(ptr: i64, len: i64, starts: i64, count: i64, out: i64) -> i32 {
    guest_check(ptr, len);
    if len < 1 || count < 0 || count > 1 << 24 || root_grant() < 0 { return 0; }
    guest_check(starts, count * 8);
    guest_check(out, count * 48);
    let base = store_address(ptr);
    if buffer_byte(base + len - 1) != 0 { return 0; }
    let size = (72 + count * 152 + PAGE - 1) & -PAGE;
    let table = alloc_buffer(size); // cleared
    if table <= 0 { return 0; }
    let names = table + 72;
    let stats = names + count * 8;
    for i in count {
        let start = buffer_get(store_address(starts) + i * 8);
        if start < 1 || start >= len || buffer_byte(base + start - 1) != '/' { let _ = free_buffer(table, size); return 0; }
        buffer_set(names + i * 8, base + start);
    }
    buffer_set(table + 8, count);
    buffer_set(table + 16, root_grant());
    buffer_set(table + 32, names);
    buffer_set(table + 40, stats);
    buffer_set(table + 56, -1);
    stat_names(table, if count < 768 { count / 256 } else { 3 });
    for i in count {
        let stat = stats + i * 144;
        let to = store_address(out) + i * 48;
        let ok = buffer_get(stat + 136) == 0;
        buffer_set(to, if ok { buffer_get(stat + 24) & 0xffffffff } else { 0 });
        buffer_set(to + 8, if ok { buffer_get(stat + 48) } else { 0 });
        buffer_set(to + 16, if ok { buffer_get(stat + 88) * 1000000000 + buffer_get(stat + 96) } else { 0 });
        buffer_set(to + 24, if ok { buffer_get(stat + 104) * 1000000000 + buffer_get(stat + 112) } else { 0 });
        buffer_set(to + 32, if ok { buffer_get(stat + 8) } else { 0 });
        buffer_set(to + 40, if ok { buffer_get(stat) } else { 0 });
    }
    let _ = free_buffer(table, size);
    return 1;
}
