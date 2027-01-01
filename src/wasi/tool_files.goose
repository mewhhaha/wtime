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
fn host_sha256_blocks(state: u8[:], src: const u8[:]) -> bool { let _ = state; let _ = src; return false; }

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

fn ensure_cache_dir(path: const u8[:], resolved: u8[>..]&, msg: u8[>..]&) -> bool {
    let _ = path; let _ = resolved; let _ = msg;
    return false;
}

fn read_cache_entry(dir: const u8[:], key: const u8[:], name: const u8[:],
                    sha: u8[>..]&, art: u8[>..]&) -> i64 {
    let _ = dir; let _ = key; let _ = name; let _ = sha; let _ = art;
    return 0;
}

fn cache_entry_leaves(dir: const u8[:], key: const u8[:], name: const u8[:], slot: i64, lanes: i64, out: u8[>..]&) -> i64 {
    let _ = dir; let _ = key; let _ = name; let _ = slot; let _ = lanes; let _ = out;
    return -1;
}

fn publish_cache_entry(dir: const u8[:], key: const u8[:], name: const u8[:],
                       art: const u8[:], sha: const u8[:], msg: u8[>..]&) -> bool {
    let _ = dir; let _ = key; let _ = name; let _ = art; let _ = sha; let _ = msg;
    return false;
}
