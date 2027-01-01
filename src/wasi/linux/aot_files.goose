namespace wpath;

import std;
import os;
import binary;
import wasi.cli_error;

let SEPARATOR: u8 = '/';
let DESKTOP = false;
let NATIVE_HOST = true;

extern fn host_cpu_mask() -> i64 = "wt_store_cpu";
extern fn sha256_blocks_native(state: u8[:], src: const u8[:]) -> i64 = "wt_sha256_blocks";
extern fn aot_read_native(path: const u8[:], meta: u8[:], limit: i64, out: u8[>..]&) -> i64 = "wt_aot_read";
extern fn aot_write_native(path: const u8[:], data: const u8[:]) -> i64 = "wt_aot_write";
extern fn aot_cache_dir_native(path: const u8[:], out: u8[>..]&, info: u8[:]) -> i64 = "wt_aot_cache_dir";
extern fn aot_cache_hit_native(dir: const u8[:], key: const u8[:], name: const u8[:],
                               sha: u8[>..]&, art: u8[>..]&) -> i64 = "wt_aot_cache_hit";
extern fn aot_cache_leaves_native(dir: const u8[:], key: const u8[:], name: const u8[:],
                                  slot: i64, lanes: i64, out: u8[>..]&) -> i64 = "wt_aot_cache_leaves";
extern fn aot_cache_publish_native(dir: const u8[:], out: u8[>..]&, info: u8[:], name: const u8[:],
                                   art: const u8[:], sha: const u8[:]) -> i64 = "wt_aot_cache_publish";

fn host_sha256_blocks(state: u8[:], src: const u8[:]) -> bool {
    return sha256_blocks_native(state, src) == 1;
}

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

fn append_octal(out: u8[>..]&, v: u64) {
    if v == 0 { out.push('0'); return; }
    var digits: u8[24] = [0; 24];
    var n: i64 = 0;
    var x = v;
    while x > 0 { digits[n] = '0' + ((x & 7) as u8); x >>= 3; n += 1; }
    while n > 0 { n -= 1; out.push(digits[n]); }
}

fn ensure_cache_dir(path: const u8[:], resolved: u8[>..]&, msg: u8[>..]&) -> bool {
    var info: u8[24] = [0; 24];
    let rc = aot_cache_dir_native(path, resolved, info);
    return cache_result(rc,path,resolved,info,msg);
}

fn cache_result(rc: i64, path: const u8[:], resolved: const u8[:], info: const u8[:], msg: u8[>..]&) -> bool {
    if rc == 0 { return true; }
    let uid = binary::u64le(info, 0);
    let euid = binary::u64le(info, 8);
    let mode = binary::u64le(info, 16);
    if rc == -20001 { format(msg, path, ": empty cache path"); }
    else if rc == -20002 { format(msg, path, ": cache path must not contain '..' components"); }
    else if rc == -20003 { format(msg, path, ": refusing to use filesystem root as cache directory"); }
    else if rc == -20004 { format(msg, path, ": cache hierarchy traverses non-root symlink ", resolved); }
    else if rc == -20005 { format(msg, path, ": cache path must be a real directory (not a symlink)"); }
    else if rc == -20006 { format(msg, path, ": cache path component ", resolved, " is not a directory"); }
    else if rc == -20007 {
        format(msg, path, ": cache ancestor ", resolved, " is owned by untrusted uid ", uid, " (expected 0 or ", euid, ")");
    } else if rc == -20008 {
        format(msg, path, ": cache ancestor ", resolved, " is writable without sticky bit (remediation: run `chmod 700` or pass `--cache` to an owner-private directory)");
    } else if rc == -20009 {
        format(msg, path, ": cache directory owner uid ", uid, " does not match effective uid ", euid);
    } else if rc == -20010 {
        format(msg, path, ": refusing pre-existing group/world-writable cache directory (mode ");
        append_octal(msg, mode);
        msg.push(')');
    } else if rc == -20011 {
        format(msg, if resolved.len > 0 { resolved[..] } else { path }, ": cache directory failed 0700 ownership/mode checks");
    } else {
        format(msg, if resolved.len > 0 { resolved[..] } else { path }, ": ");
        wwasi::cli_os_error(msg, rc);
    }
    return false;
}

fn read_cache_entry(dir: const u8[:], key: const u8[:], name: const u8[:],
                    sha: u8[>..]&, art: u8[>..]&) -> i64 {
    return aot_cache_hit_native(dir, key, name, sha, art);
}

// Appends the digests of one lane's share of the 256 KiB leaves of an entry, or with no lanes its sidecar.
// Returns the size of the artifact, or -1.
fn cache_entry_leaves(dir: const u8[:], key: const u8[:], name: const u8[:], slot: i64, lanes: i64, out: u8[>..]&) -> i64 {
    return aot_cache_leaves_native(dir, key, name, slot, lanes, out);
}

fn publish_cache_entry(dir: const u8[:], key: const u8[:], name: const u8[:],
                       art: const u8[:], sha: const u8[:], msg: u8[>..]&) -> bool {
    var path: u8[>..] = [];
    format(path,dir,"/",key);
    var resolved: u8[>..] = [];
    var info: u8[24] = [0; 24];
    let rc = aot_cache_publish_native(path,resolved,info,name,art,sha);
    return cache_result(rc,path,resolved,info,msg);
}
