namespace wcapi;

// These operations are resolved only by the private Linux embedding linker.
// Callers must uphold the pointer and lifetime requirements in wtime.h.
extern fn alloc(size: u64) -> u64 = "wt_c_alloc";
extern fn release(ptr: u64) = "wt_c_free";
extern fn load(ptr: u64) -> u64 = "wt_c_load";
extern fn save(ptr: u64, value: u64) = "wt_c_save";
extern fn save32(ptr: u64, value: u32) = "wt_c_save32";
extern fn strlen(ptr: u64) -> u64 = "wt_c_strlen";
extern fn copy_in(ptr: u64, data: u8[:]) = "wt_c_in";
extern fn copy_out(ptr: u64, data: const u8[:]) = "wt_c_out";
extern fn address(data: const u8[:]) -> u64 = "wt_c_address";
extern fn gate(eng: u64) = "wt_c_gate";
extern fn reserve(addr: u64, size: u64, prot: u64, flags: u64, fd: i64, pos: u64) -> i64 = "wt_c_map";
extern fn protect(addr: u64, size: u64, mode: u64) -> i64 = "wt_c_protect";
extern fn advise(addr: u64, size: u64, advice: u64) -> i64 = "wt_c_advise";
extern fn unmap(addr: u64, size: u64) -> i64 = "wt_c_unmap";
extern fn describe(entry: u64, desc: u64) = "wt_c_describe";
extern fn enter(frame: u64, resume: u64) -> i64 = "wt_c_enter";
extern fn cpu() -> i64 = "wt_c_cpu";
extern fn native_copy(dst: u64, src: u64, size: u64) = "wt_c_copy";
extern fn callback(func: u64, user: u64, params: u64, np: u64, results: u64, nr: u64) -> u64 = "wt_c_callback";
extern fn finalize(func: u64, user: u64) = "wt_c_finalize";
extern fn open_dir(fd: i64, path: u64, flags: i64, mode: i64) -> i64 = "wt_c_open_dir";
extern fn spawn_listener(server: u64, ctx: u64, top: u64) -> i64 = "wt_c_spawn";
extern fn join_wait(ptr: u64, op: u64, value: u64, timeout: u64) -> i64 = "wt_c_wait";
extern fn signal_mask(op: u64, set: u64, previous: u64, size: u64) -> i64 = "wt_c_signal_mask";
extern fn read_signal(fd: i64, buf: u64, n: u64) -> i64 = "wt_c_read_signal";

extern fn worker_allocate(flags: u64, access: u64) -> i64 = "wt_c_pkey_alloc";
extern fn worker_free(key: u64) -> i64 = "wt_c_pkey_free";
extern fn worker_protect(base: u64, size: u64, mode: u64, key: u64) -> i64 = "wt_c_pkey_protect";
extern fn worker_pku() -> i64 = "wt_c_pku";
extern fn worker_mask() -> u64 = "wt_c_read_pkru";
extern fn worker_set_mask(mask: u64) = "wt_c_write_pkru";

fn commit_memory(base: u64, size: u64, key: u64) -> i64 {
    if key == 0 { return protect(base,size,3); }
    return worker_protect(base,size,3,key);
}
