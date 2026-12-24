// A --host module for Apple silicon, used by scripts/check_standalone_host.py.
// It exercises every primitive that wtime-aot offers a host there.
extern fn guest_check(offset: i64, size: i64);
extern fn guest_address(offset: i64) -> i64;
extern fn host_address(data: u8[:]) -> i64;
extern fn host_symbol(name: i64) -> i64;
extern fn host_call(function: i64, a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64;
extern fn host_copy(dst: i64, src: i64, size: i64);
extern fn host_load32(at: i64) -> i64;
extern fn host_load64(at: i64) -> i64;
extern fn host_store32(at: i64, value: i64);
extern fn host_store64(at: i64, value: i64);
extern fn host_swap32(at: i64, value: i64) -> i64;
extern fn host_add32(at: i64, value: i64) -> i64;
extern fn host_cas32(at: i64, expected: i64, value: i64) -> i64;

fn symbol(name: const u8[:]) -> i64 {
    var text: u8[64] = [0; 64];
    for b, i in name { text[i] = b; }
    return host_symbol(host_address(text[..]));
}
// An int result leaves the upper half of its register undefined.
fn call(name: const u8[:], a: i64 = 0, b: i64 = 0, c: i64 = 0, d: i64 = 0, e: i64 = 0, f: i64 = 0) -> i64 {
    return host_call(symbol(name), a, b, c, d, e, f) << 32 >> 32;
}
fn errno() -> i64 { return host_load32(host_call(symbol("__error"), 0, 0, 0, 0, 0, 0)); }

var calls: i64 = 0;

// Leaves a line at ptr and returns zero when everything behaved.
export fn mac_check(ptr: i64, len: i64) -> i64 {
    guest_check(ptr, len);
    calls += 1;
    if calls != 1 { return 100 + calls; }
    if symbol("no_such_function") != 0 || symbol("getpid") == 0 { return 1; }
    if call("getpid") <= 0 { return 2; }
    if call("close", 0 - 1) != 0 - 1 || errno() != 9 { return 3; }

    // Six arguments: a shared page.
    let at = host_call(symbol("mmap"), 0, 16384, 3, 0x1001, 0 - 1, 0);
    if at == 0 - 1 { return 4; }
    host_store64(at, 0x1122334455667788);
    if host_load32(at) != 0x55667788 || host_load32(at + 4) != 0x11223344 { return 5; }
    host_store32(at, 0xffffffff);
    if host_load64(at) != 0x11223344ffffffff { return 6; }
    if host_swap32(at, 5) != 0xffffffff || host_add32(at, 0xfffffffe) != 5 { return 7; }
    if host_cas32(at, 9, 1) != 3 || host_cas32(at, 3, 8) != 3 || host_load32(at) != 8 { return 8; }

    // Variadic: fcntl(fd, F_DUPFD, 40) and open(path, flags, mode).
    let copy = call("fcntl", 1, 0, 40);
    if copy < 40 || call("close", copy) != 0 { return 9; }
    var path: u8[64] = [0; 64];
    for b, i in "host-module-file" { path[i] = b; }
    let name = host_address(path[..]);
    let fd = call("open", name, 0xa02, 0x180); // O_RDWR | O_CREAT | O_EXCL, 0600
    if fd < 0 { return 10; }
    if call("fchmod", fd, 0x180) != 0 || call("unlink", name) != 0 { return 11; }
    if call("write", fd, name, 16) != 16 || call("pread", fd, at, 11, 5) != 11 { return 12; }
    if call("close", fd) != 0 { return 13; }
    if len != 11 { return 14; }
    host_copy(guest_address(ptr), at, len);
    if call("munmap", at, 16384) != 0 { return 15; }
    return 0;
}
