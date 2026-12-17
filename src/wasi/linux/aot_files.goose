namespace wpath;

import std;
import os;
import binary;
import wasi.cli_error;

let SEPARATOR: u8 = '/';
let DESKTOP = false;
let NATIVE_HOST = true;

extern fn host_cpu_mask() -> i64 = "wt_store_cpu";
extern fn aot_read_native(path: const u8[:], meta: u8[:], limit: i64, out: u8[>..]&) -> i64 = "wt_aot_read";
extern fn aot_write_native(path: const u8[:], data: const u8[:]) -> i64 = "wt_aot_write";

fn list_names(path: const u8[:], out: u8[>..]&) -> bool {
    if !list_dir(path,out) { return false; }
    for i in out.len { if out[i] == 10 { out[i] = 0; } }
    return true;
}

fn file_error(path: const u8[:], out: u8[>..]&) {
    if is_dir(path) { out.append("Is a directory (os error 21)"); }
    else { out.append("No such file or directory (os error 2)"); }
}

fn replace_file(path: const u8[:], data: const u8[:], executable: bool = false) -> bool {
    let _ = executable;
    return write_file_atomic(path,data);
}

fn canonical_directory(path: const u8[:], out: u8[>..]&) -> bool {
    out.append(path);
    return true;
}

fn write_output(path: const u8[:], data: const u8[:], msg: u8[>..]&) -> bool {
    let rc = aot_write_native(path,data);
    if rc == 0 { return true; }
    format(msg,path,": ");
    wwasi::cli_os_error(msg,rc);
    return false;
}

fn read_regular(path: const u8[:], limit: u64, out: u8[>..]&, size: u64&) -> i64 {
    var meta: u8[8] = [0; 8];
    let rc = aot_read_native(path,meta,limit as i64,out);
    size = binary::u64le(meta,0);
    return rc;
}
