namespace wwasi;

import std;
import dictionary;
import component.linker;
import component.resource;
import component.error;

let P2_RUN = "wasi:cli/run@0.2.0";
let P2_STDOUT: u32 = 1;
let P2_STDERR: u32 = 2;
let P2_WRITE_FLUSH: u32 = 3;
let P2_EXIT: u32 = 4;
let P2_EXIT_CODE: u32 = 5;

let P2_STDIN: u32 = 6;
let P2_CHECK_WRITE: u32 = 7;
let P2_WRITE: u32 = 8;
let P2_FLUSH: u32 = 9;
let P2_OUT_SUBSCRIBE: u32 = 10;
let P2_ENV: u32 = 11;
let P2_TERM_IN: u32 = 12;
let P2_TERM_OUT: u32 = 13;
let P2_TIMER: u32 = 14;
let P2_BLOCK: u32 = 15;
let P2_POLL: u32 = 16;
let P2_READY: u32 = 17;
let P2_NOW: u32 = 18;
let P2_INSTANT: u32 = 19;
let P2_ARGS: u32 = 20;
let P2_WALL: u32 = 21;
let P2_WALL_RES: u32 = 22;
let P2_MONO_RES: u32 = 23;
let P2_ZEROES: u32 = 24;
let P2_ZEROES_FLUSH: u32 = 25;
let P2_READ: u32 = 26;
let P2_BLOCK_READ: u32 = 27;
let P2_SKIP: u32 = 28;
let P2_BLOCK_SKIP: u32 = 29;
let P2_IN_SUBSCRIBE: u32 = 30;
let P2_TERM_ERR: u32 = 31;
let ZEROES_LIMIT: u64 = 16777216;

struct FileAccess {
    flags: u64,
    directory: bool,
    writable_mount: bool,
}

struct FileStream {
    fd: i64 = -1,
    offset: u64 = 0,
    append: bool = false,
    denied: i64 = 0,
}

struct DirectoryCursor {
    data: u8[4096] = [0; 4096],
    pos: i64 = 0,
    end: i64 = 0,
}

struct Mount {
    fd: i64,
    flags: u64,
    start: i64,
    end: i64,
}

struct Output {
    file: FileStream = FileStream {},
    stream: u32,
    permit: u64 = 0,
}

root struct Preview2 {
    mounts: Mount[>..] = [],
    mount_names: u8[>..] = [],
    descriptors: dictionary<u64, FileAccess> = dictionary<u64, FileAccess> {},
    directories: dictionary<u64, DirectoryCursor> = dictionary<u64, DirectoryCursor> {},
    file_inputs: dictionary<u64, FileStream> = dictionary<u64, FileStream> {},
    descriptor: u32 = 0,
    dir_stream: u32 = 0,
    fs_results: i64[28] = [0; 28],
    fs_error_option: i64 = 0,
    input: u32 = 0,
    own_input: i64 = 0,
    next_input: u64 = 0,
    closed_inputs: dictionary<u64, bool> = dictionary<u64, bool> {},
    error_id: u32 = 0,
    own_error: i64 = 0,
    stream_error: i64 = 0,
    bytes_ty: i64 = 0,
    seed_ty: i64 = 0,
    detect_terminals: bool = false,
    terminal_overrides: i64[3] = [-1; 3],
    read_result: i64 = 0,
    output: u32 = 0,
    own_output: i64 = 0,
    next_output: u64 = 0,
    outputs: dictionary<u64, Output> = dictionary<u64, Output> {},
    pollable: u32 = 0,
    own_poll: i64 = 0,
    indices: i64 = 0,
    environment: i64 = 0,
    arguments: i64 = 0,
    datetime: i64 = 0,
    terminal_in_id: u32 = 0,
    terminal_out_id: u32 = 0,
    terminal_in: i64 = 0,
    terminal_out: i64 = 0,
    check_result: i64 = 0,
    write_result: i64 = 0,
    unit_result: i64 = 0,
    exited: bool = false,
    code: i32 = 0,
}

fn result_type(l: wcomp::ComponentLinker&, ok: i64, err: i64) -> i64 {
    let first = l.fields.len;
    l.fields.push(wcomp::TypeField { ty: ok, .. });
    l.fields.push(wcomp::TypeField { ty: err, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6a, first: first, end: l.fields.len, .. });
}

fn unary_type(l: wcomp::ComponentLinker&, tag: u8, elem: i64) -> i64 {
    l.fields.push(wcomp::TypeField { ty: elem, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: tag, first: l.fields.len-1, end: l.fields.len, .. });
}

fn p2_handle(inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&, id: u32, own: i64, data: u64) -> wcomp::ComponentError {
    let h, err = wcomp::new_host_own(inst.resources, id, id, data);
    if err.kind != wcomp::ComponentErrorKind.None { return err; }
    result.ty = own;
    result.bits = h.table_id as u64;
    return wcomp::ComponentError {};
}

fn p2_string(inst: wcomp::ComponentInstance&, value: const u8[:]) {
    let start = inst.bytes.len;
    inst.bytes.append(value);
    inst.children.push(wcomp::ComponentVal { ty: wcomp::STRING, bits: start as u64, length: value.len, .. });
}
