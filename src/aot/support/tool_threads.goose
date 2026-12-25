
// Threads for the Mac tools. A worker runs its own instance of the program,
// see ../a64_threads.goose, and hands results over through a control page.
extern fn buffer_cas(addr: i64, old: u64, next: u64) -> u64;
extern fn view_control() -> i64;
extern fn view_entry(control: i64) -> i64;

// Positions in the table of the platform's functions, see ../../platform/files.goose.
const TOOL_SYSCONF: i64 = 68;
const TOOL_PTHREAD_CREATE: i64 = 69;
const TOOL_PTHREAD_JOIN: i64 = 70;
const TOOL_PTHREAD_ATTR_INIT: i64 = 71;
const TOOL_PTHREAD_ATTR_SETSTACKSIZE: i64 = 72;

// Apple's pages have 16 KiB. In the control page: 8 is the result, 16 to 40 the
// job, 48 to 72 what the worker leaves to free, and from 512 on what
// ../a64_threads.goose uses. The rest is for the calls to the platform.
const THREAD_BYTES: i64 = 16384;
const THREAD_PRIVATE: i64 = 512;
const THREAD_HANDLE: i64 = 2048;
const THREAD_ATTR: i64 = 2064;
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
    let cpus = thread_call(page,TOOL_SYSCONF,58,0,0,0); // _SC_NPROCESSORS_ONLN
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
    let entry = view_entry(control);
    let attr = control+THREAD_ATTR;
    // The worker maps its own stack. This one only holds the call that enters it.
    var rc = thread_call(control,TOOL_PTHREAD_ATTR_INIT,attr,0,0,0);
    if rc == 0 { rc = thread_call(control,TOOL_PTHREAD_ATTR_SETSTACKSIZE,attr,1048576,0,0); }
    if rc == 0 { rc = thread_call(control,TOOL_PTHREAD_CREATE,control+THREAD_HANDLE,attr,entry,control); }
    if rc != 0 {
        let _ = free_buffer(control,THREAD_BYTES);
        return -12;
    }
    return control;
}

export fn wt_view_join(control: i64) -> i64 {
    if control <= 0 { return -22; }
    let rc = thread_call(control,TOOL_PTHREAD_JOIN,buffer_get(control+THREAD_HANDLE),0,0,0);
    let result = if rc == 0 { buffer_get(control+8) } else { -1 };
    if rc != 0 { return result; }
    if buffer_get(control+48) != 0 { let _ = free_buffer(buffer_get(control+48),buffer_get(control+56)); }
    let _ = free_buffer(control,THREAD_BYTES);
    return result;
}
