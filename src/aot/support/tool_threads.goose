
// Threads for the Mac and Windows tools. A worker runs its own instance of the program, see ../a64_threads.goose and
// x64_view_worker in ../x64_codegen.goose, and hands results over through a control page. The functions that depend on the
// platform are in threads_darwin.goose and threads_windows.goose.
extern fn buffer_cas(addr: i64, old: u64, next: u64) -> u64;
extern fn view_control() -> i64;
extern fn view_entry(control: i64) -> i64;

// Apple's pages have 16 KiB. In the control page: 8 is the result, 16 to 40 the
// job, 48 and 56 the memory that the worker leaves to free, and from 512 on what
// the compilers use, with a copy of the context. The rest is for the calls to the platform.
const THREAD_BYTES: i64 = 16384;
const THREAD_PRIVATE: i64 = 512;
const THREAD_STACK: i64 = 8388608; // of a program for x64, one for ARM64 maps its own
const THREAD_HANDLE: i64 = 2048;
const THREAD_SCRATCH: i64 = 2064; // 240 bytes
const THREAD_ARGS: i64 = 2304;

// The arguments go to the platform by address, so they can't be in this module's memory.
fn thread_call(control: i64, slot: i64, a: i64, b: i64, c: i64, d: i64) -> i64 {
    let args = control+THREAD_ARGS;
    buffer_set(args,a);
    buffer_set(args+8,b);
    buffer_set(args+16,c);
    buffer_set(args+24,d);
    return host_tool_call(slot,args);
}

export fn wt_parallelism() -> i64 {
    let page = alloc_buffer(THREAD_BYTES);
    if page <= 0 { return 1; }
    let cpus = thread_cpus(page);
    let _ = free_buffer(page,THREAD_BYTES);
    return if cpus > 0 { cpus } else { 1 };
}

// What a worker may ask about itself, the same as in runner.goose.
export fn wt_view(op: i64, base: i64, n: i64, arg: i64) -> i64 {
    if op != 13 { return -38; }
    let control = view_control();
    if control == 0 { return 0; }
    if n == 0 { return 1; }
    if n > 0 && n <= 4 { return buffer_get(control+8+8*n); }
    if n == 5 { buffer_set(control+8,arg); return 1; }
    if n == 8 { buffer_set(control+THREAD_PRIVATE,1); return 1; }
    return -22;
}

export fn wt_view_spawn(job: i64, lane: i64, first: i64, second: i64) -> i64 {
    let control = alloc_buffer(THREAD_BYTES);
    if control <= 0 { return control; }
    buffer_set(control+8,-1);
    buffer_set(control+16,job);
    buffer_set(control+24,lane);
    buffer_set(control+32,first);
    buffer_set(control+40,second);
    if !thread_start(control,view_entry(control)) {
        let _ = free_buffer(control,THREAD_BYTES);
        return -12;
    }
    return control;
}

export fn wt_view_join(control: i64) -> i64 {
    if control <= 0 { return -22; }
    if !thread_join(control) { return -1; }
    let result = buffer_get(control+8);
    if buffer_get(control+48) != 0 { let _ = free_buffer(buffer_get(control+48),buffer_get(control+56)); }
    let _ = free_buffer(control,THREAD_BYTES);
    return result;
}
