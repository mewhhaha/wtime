
// The part of tool_threads.goose for Windows. These are positions in the table of the platform's functions, see
// ../../platform/files.goose.
const TOOL_CLOSE_HANDLE: i64 = 1;
const TOOL_WAIT_FOR_SINGLE_OBJECT: i64 = 24;
const TOOL_PROCESSOR_COUNT: i64 = 75;
const TOOL_CREATE_THREAD: i64 = 76;
const THREAD_START: i64 = 520; // also in ../windows.goose

fn thread_cpus(page: i64) -> i64 {
    return thread_call(page,TOOL_PROCESSOR_COUNT,0xffff,0,0,0) & 0xffffffff; // ALL_PROCESSOR_GROUPS
}

fn thread_start(control: i64, entry: i64) -> bool {
    buffer_set(control+THREAD_START,entry);
    // The linker puts its own function in the third place. It gets the control page and calls the entry.
    let handle = thread_call(control,TOOL_CREATE_THREAD,0,THREAD_STACK,0,control);
    buffer_set(control+THREAD_HANDLE,handle);
    return handle != 0;
}

fn thread_join(control: i64) -> bool {
    let handle = buffer_get(control+THREAD_HANDLE);
    if (thread_call(control,TOOL_WAIT_FOR_SINGLE_OBJECT,handle,0xffffffff,0,0) & 0xffffffff) != 0 { return false; }
    let _ = thread_call(control,TOOL_CLOSE_HANDLE,handle,0,0,0);
    return true;
}
