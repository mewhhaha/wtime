// A --host module for scripts/check_host_module.py. It exercises every
// primitive that wtime-aot offers a host. The check replaces the numbers of
// mmap, munmap, pread64, pwrite64 and close on arm64.
let MMAP: i64 = 9;
let MUNMAP: i64 = 11;
let PREAD: i64 = 17;
let PWRITE: i64 = 18;
let CLOSE: i64 = 3;

extern fn guest_check(offset: i64, size: i64);
extern fn guest_address(offset: i64) -> i64;
extern fn host_address(data: u8[:]) -> i64;
extern fn host_syscall(number: i64, a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64;
extern fn host_copy(dst: i64, src: i64, size: i64);
extern fn host_load32(at: i64) -> i64;
extern fn host_load64(at: i64) -> i64;
extern fn host_store32(at: i64, value: i64);
extern fn host_store64(at: i64, value: i64);
extern fn host_swap32(at: i64, value: i64) -> i64;
extern fn host_add32(at: i64, value: i64) -> i64;
extern fn host_cas32(at: i64, expected: i64, value: i64) -> i64;

// Map a shared page from an inherited descriptor.
export fn page_map(fd: i64) -> i64 { return host_syscall(MMAP, 0, 4096, 3, 1, fd, 0); }
export fn page_unmap(at: i64) -> i64 { return host_syscall(MUNMAP, at, 4096, 0, 0, 0, 0); }
export fn page_read(ptr: i64, len: i64, at: i64) {
    guest_check(ptr, len);
    host_copy(guest_address(ptr), at, len);
}
export fn page_add(at: i64, value: i64) -> i64 { return host_add32(at, value); }

// State lasts for the life of the program, and memory no data segment sets is
// zero even if the program used a lot of stack before.
var calls: i64 = 0;
var blank: i64[100] = [0; 100];
var list: i64[>..] = [];
export fn page_state() -> i64 {
    for b in blank { if b != 0 { return -1; } }
    for i in 300 { list.push(calls * 300 + i); }
    calls += 1;
    for v, i in list { if v != i { return -2; } }
    return list.len;
}

// Zero when every access and each argument register behaved.
export fn page_check(at: i64) -> i64 {
    host_store64(at, 0x1122334455667788);
    if host_load32(at) != 0x55667788 || host_load32(at + 4) != 0x11223344 { return 1; }
    host_store32(at, 0xffffffff);
    if host_load64(at) != 0x11223344ffffffff { return 2; }
    if host_swap32(at, 5) != 0xffffffff || host_add32(at, 0xfffffffe) != 5 { return 3; }
    if host_cas32(at, 9, 1) != 3 || host_cas32(at, 0x100000003, 3) != 3 || host_cas32(at, 3, 8) != 3 || host_load32(at) != 8 { return 4; }
    if host_load32(at + 4) != 0x11223344 { return 5; }
    // pwrite64 and pread64 through memory private to this module.
    var data: u8[8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let own = host_address(data[..]);
    if host_syscall(PWRITE, 3, own, 8, 64, 0, 0) != 8 || host_load64(at + 64) != 0x0807060504030201 { return 6; }
    if host_syscall(PREAD, 3, own, 4, 68, 0, 0) != 4 || data[0] != 5 || data[4] != 5 { return 7; }
    if host_syscall(CLOSE, 0 - 1, 0, 0, 0, 0, 0) != 0 - 9 { return 8; }
    return 0;
}
