namespace wpath;

import std;
import os;
import wasi.cli_io;

let SEPARATOR: u8 = '/';

fn list_names(path: const u8[:], out: u8[>..]&) -> bool {
    if !list_dir(path,out) { return false; }
    for i in out.len { if out[i] == 10 { out[i] = 0; } }
    return true;
}

fn file_error(path: const u8[:], out: u8[>..]&) {
    if is_dir(path) { out.append("Is a directory (os error 21)"); }
    else { out.append("No such file or directory (os error 2)"); }
}

let DESKTOP = false;
let NATIVE_HOST = false;

fn host_cpu_mask() -> i64 { return -1; }

fn replace_file(path: const u8[:], data: const u8[:], executable: bool = false) -> bool {
    let _ = executable;
    return write_file_atomic(path,data);
}

fn canonical_directory(path: const u8[:], out: u8[>..]&) -> bool {
    out.append(path);
    return true;
}

fn write_output(path: const u8[:], data: const u8[:], msg: u8[>..]&) -> bool {
    let _ = msg;
    return replace_file(path,data,true);
}

fn read_regular(path: const u8[:], limit: u64, out: u8[>..]&, size: u64&) -> i64 {
    let rc = wwasi::cli_input(path,limit as i64,out);
    size = out.len as u64;
    return rc;
}
