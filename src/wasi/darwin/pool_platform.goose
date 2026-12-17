namespace wwasi;

import platform.call;
import platform.files;

fn native_pool(fd: i64, op: i64) -> i64 {
    if fd < 0 {
        let handle = wosapi::call(wosapi::DARWIN_dispatch_semaphore_create,op);
        return if handle == 0 { -1 } else { handle };
    }
    if op != 0 {
        let _ = wosapi::call(wosapi::DARWIN_dispatch_semaphore_signal,fd);
        return 0;
    }
    // DISPATCH_TIME_NOW makes admission fail immediately when full.
    let busy = wosapi::call(wosapi::DARWIN_dispatch_semaphore_wait,fd,0);
    return if busy != 0 { -11 } else { 0 };
}

fn close_native_pool(fd: i64) -> i64 {
    let _ = wosapi::call(wosapi::DARWIN_dispatch_release,fd);
    return 0;
}
