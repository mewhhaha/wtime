
// These trusted tools open their own input and output files. Preserve
// path bytes through to the host, including Windows drives and UNC paths.
fn open_path(ptr: i64, len: i64, directory: bool, flags: i64, mode: i64) -> i64 {
    var path: u8[4096] = [0; 4096];
    if len <= 0 || len >= path.len { return -1; }
    if flags != 0 && flags != 0x80000 && flags != 0x280000 && flags != 0xa0241 && flags != 0xa0441 { return -1; }
    guest_check(ptr, len);
    guest_copy(ptr, path[..len]);
    for i in len { if path[i] == 0 { return -1; } }
    var how: i64[3] = [flags, 0, 0];
    return sys_openat2(-100, path, how, 24);
}

fn cli_open(ptr: i64, len: i64) -> i64 {
    return open_path(ptr,len,false,0,0);
}

extern fn tool_message(code: i64, buf: u8[:]) -> i64;

export fn wt_cli_message(code: i64, control: i64) {
    var bytes: u8[4096] = [0; 4096];
    var n = tool_message(code,bytes);
    while n > 0 && (bytes[n-1] == 10 || bytes[n-1] == 13) { n -= 1; }
    if n > 0 { guest_append(control,bytes[..n]); }
}

extern fn tool_mkdir(path: u8[4096]&) -> i64;

export fn gs_os_make_dir(ptr: i64, len: i64) -> i32 {
    var path: u8[4096] = [0; 4096];
    if len <= 0 || len >= path.len { return 0; }
    guest_check(ptr,len);
    guest_copy(ptr,path[..len]);
    for i in len { if path[i] == 0 { return 0; } }
    return if tool_mkdir(path) == 0 { 1 } else { gs_os_is_dir(ptr,len) };
}

// Trusted tool helpers only. The installed AOT compiler never exports
// these primitives to the modules processed by the tools.
extern fn host_tool_address(offset: i64) -> i64;
extern fn host_tool_call(slot: i64, args: i64) -> i64;

export fn wt_tool_address(ptr: i64, size: i64) -> i64 {
    guest_check(ptr,size);
    return host_tool_address(ptr);
}

export fn wt_tool_call(slot: i64, ptr: i64) -> i64 {
    guest_check(ptr,96);
    return host_tool_call(slot,host_tool_address(ptr));
}
