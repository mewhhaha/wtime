namespace wwasi;

import platform.call;
import platform.files;

fn native_pool(fd: i64, op: i64) -> i64 {
    if fd < 0 {
        if op < 0 || op > 2147483647 { return -1; }
        let h = wosapi::call(wosapi::WINDOWS_CreateSemaphoreW,0,op,2147483647,0);
        return if h == 0 { -1 } else { h };
    }
    if op != 0 {
        let ok = wosapi::call(wosapi::WINDOWS_ReleaseSemaphore,fd,1,0);
        return if ok == 0 { -1 } else { 0 };
    }
    let status = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,fd,0);
    if status == 258 { return -11; } // WAIT_TIMEOUT
    return if status == 0 { 0 } else { -1 };
}

fn close_native_pool(fd: i64) -> i64 {
    return if wosapi::call(wosapi::WINDOWS_CloseHandle,fd) == 0 { -1 } else { 0 };
}
