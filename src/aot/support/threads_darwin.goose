
// The part of tool_threads.goose for macOS. These are positions in the table of the platform's functions, see
// ../../platform/files.goose.
const TOOL_SYSCONF: i64 = 68;
const TOOL_PTHREAD_CREATE: i64 = 69;
const TOOL_PTHREAD_JOIN: i64 = 70;
const TOOL_PTHREAD_ATTR_INIT: i64 = 71;
const TOOL_PTHREAD_ATTR_SETSTACKSIZE: i64 = 72;

fn thread_cpus(page: i64) -> i64 {
    return thread_call(page,TOOL_SYSCONF,58,0,0,0); // _SC_NPROCESSORS_ONLN
}

fn thread_start(control: i64, entry: i64) -> bool {
    let attr = control+THREAD_SCRATCH;
    return thread_call(control,TOOL_PTHREAD_ATTR_INIT,attr,0,0,0) == 0
        && thread_call(control,TOOL_PTHREAD_ATTR_SETSTACKSIZE,attr,THREAD_STACK,0,0) == 0
        && thread_call(control,TOOL_PTHREAD_CREATE,control+THREAD_HANDLE,attr,entry,control) == 0;
}

fn thread_join(control: i64) -> bool {
    return thread_call(control,TOOL_PTHREAD_JOIN,buffer_get(control+THREAD_HANDLE),0,0,0) == 0;
}
