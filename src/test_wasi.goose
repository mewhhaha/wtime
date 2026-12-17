// Port of the non-filesystem cases from wtime-wasi/tests/wasi_preview1.rs.
// Run through actual imported functions re-exported by Rust's test module.
import std;
import os;
import types.types;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import wasi.preview1;
import wasi.clock;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}

fn main() {
    var bytes: u8[>..] = [];
    let argv = args();
    check(read_file(argv[1], bytes), "fixture");
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let hosts = wwasi::wasi_register_imports(eng, s);
    check(wtype::err_is_ok(hosts), "bindings");
    let mod_id, ed = wrt::engine_compile_single(eng, bytes);
    check(wtype::err_is_ok(ed), "compile");
    let inst, ei = wrt::instantiate_module_with_host(eng, s, mod_id) { k, id => wwasi::wasi_dispatch(s, k, id) };
    check(wtype::err_is_ok(ei), "link all 36 imports");
    fn call(name: const u8[:], args32: const u32[:]) -> wrt::RunOutcome {
        let f, found = wrt::store_instance_export(s, inst, name);
        check(found, name);
        var vals: wtype::Value[>..] = [];
        for i in args32.len {
            if i == 1 && (name == "clock_time_get" || name == "fd_seek") { vals.push(wtype::val_u64(args32[i])); }
            else { vals.push(wtype::val_u32(args32[i])); }
        }
        return wrt::invoke_func_with_host(eng, s, f.addr, vals) { k, id => wwasi::wasi_dispatch(s, k, id) };
    }
    fn expect(name: const u8[:], a: const u32[:], code: u32) {
        let out = call(name, a);
        check(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1
              && wtype::val_as_u32(s.last_results[out.results_start]) == code, name);
    }
    fn word(ptr: u64) -> u32 { let n, _ = wrt::mem_load_u32(s, 0, ptr); return n; }
    fn wide(ptr: u64) -> u64 { let n, _ = wrt::mem_load_u64(s, 0, ptr); return n; }
    fn put(ptr: u64, n: u32) { let _ = wrt::mem_store_u32(s, 0, ptr, n); }
    fn read(ptr: u64, n: u64) -> u8[>..] {
        var b: u8[>..] = [];
        let _ = wrt::mem_read_slice(s, 0, ptr, n, b);
        return b;
    }
    let missing = call("args_sizes_get", [0, 4]);
    check(missing.kind == wrt::OutcomeKind.Error && missing.err.kind == wtype::ErrorKind.Host, "unattached memory");
    let attached = wwasi::wasi_attach_instance(s, inst);
    check(wtype::err_is_ok(attached), "attach");
    wwasi::wasi_add_arg(s, "prog");
    wwasi::wasi_add_arg(s, "--flag");
    wwasi::wasi_add_arg(s, "hello world");
    wwasi::wasi_add_arg(s, "");
    wwasi::wasi_add_env(s, "MODE", "sandbox");
    wwasi::wasi_add_env(s, "EMPTY", "");
    wwasi::wasi_add_env(s, "UTF8", "λ=42");
    expect("args_sizes_get", [0, 4], 0);
    check(word(0) == 4 && word(4) == 25, "argv size");
    expect("args_get", [256, 512], 0);
    check(word(256) == 512 && word(260) == 517 && word(264) == 524 && word(268) == 536
          && read(512, 25) == "prog\0--flag\0hello world\0\0", "argv layout");
    expect("environ_sizes_get", [16, 20], 0);
    check(word(16) == 3 && word(20) == 31, "env size");
    expect("environ_get", [768, 1024], 0);
    check(word(768) == 1024 && word(772) == 1037 && word(776) == 1044
          && read(1024, 31) == "MODE=sandbox\0EMPTY=\0UTF8=λ=42\0", "env layout");
    expect("args_sizes_get", [0, 131071], 21);

    s.host_capture_stdio = true;
    s.wasi_stderr_limit = 8;
    let _ = wrt::mem_write_slice(s, 0, 256, "first-");
    let _ = wrt::mem_write_slice(s, 0, 288, "second\n");
    put(512, 256); put(516, 6); put(520, 288); put(524, 7);
    put(520, 131070);
    expect("fd_write", [1, 512, 2, 640], 21);
    check(s.host_stdout.len == 0, "check all iovecs before write");
    put(520, 288);
    expect("fd_write", [1, 512, 2, 640], 0);
    check(s.host_stdout == "first-second\n" && word(640) == 13, "stdout");
    let _ = wrt::mem_write_slice(s, 0, 256, "err!");
    put(516, 4);
    expect("fd_write", [2, 512, 1, 640], 0);
    put(516, 5);
    expect("fd_write", [2, 512, 1, 640], 51);
    check(s.host_stderr == "err!", "stderr cap");
    put(524, 32);
    wwasi::wasi_stdin_bytes(s, "hello from stdin!");
    expect("fd_read", [0, 512, 2, 640], 0);
    check(word(640) == 17 && read(256, 5) == "hello" && read(288, 12) == " from stdin!", "gather");
    expect("fd_read", [0, 512, 1, 640], 0);
    check(word(640) == 0, "EOF");
    expect("fd_seek", [0, 0, 0, 640], 70);
    expect("fd_write", [0, 512, 1, 640], 76);
    expect("fd_read", [1, 512, 1, 640], 76);

    expect("clock_time_get", [0, 0, 0], 0);
    check(wide(0) > 1500000000000000000, "wall clock");
    expect("random_get", [512, 64], 0);
    check(wide(512) != 0 || wide(520) != 0, "OS randomness");
    wwasi::wasi_deterministic_clock(s, 1700000000000000000, 50000, 500, 100);
    expect("clock_res_get", [0, 0], 0);
    check(wide(0) == 500, "resolution");
    expect("clock_res_get", [99, 0], 28);
    expect("clock_time_get", [99, 0, 0], 28);
    expect("clock_time_get", [0, 1, 8], 0);
    expect("clock_time_get", [1, 1, 16], 0);
    wwasi::wasi_advance(s, 1000000);
    expect("clock_time_get", [1, 1, 24], 0);
    check(wide(8) == 1700000000000000000 && wide(16) == 50100 && wide(24) == 1050200, "clock step");
    wwasi::wasi_deterministic_random(s, 0xdeadbeefcafebabe);
    expect("random_get", [256, 32], 0);
    wwasi::wasi_deterministic_random(s, 0xdeadbeefcafebabe);
    expect("random_get", [512, 32], 0);
    check(wide(256) == 0x0d7d93560d1929d2 && read(256, 32) == read(512, 32), "seeded random");

    wwasi::wasi_deterministic_clock(s, 10000, 1000, 1, 0);
    put(2048, 0x11112222); put(2064, 1); put(2072, 5000000);
    expect("poll_oneoff", [2048, 2304, 1, 2560], 0);
    check(word(2560) == 1 && wide(2304) == 0x11112222 && wide(2312) == 0 && s.wasi_monotonic == 5001000, "clock poll");
    put(2048, 100); put(2056, 1); put(2064, 0);
    put(2096, 200); put(2104, 2); put(2112, 1);
    wwasi::wasi_stdin_bytes(s, "abc");
    expect("poll_oneoff", [2048, 2304, 2, 2560], 0);
    check(word(2560) == 2 && wide(2304) == 100 && word(2312) == 65536 && wide(2320) == 3
          && wide(2336) == 200 && word(2344) == 131072 && wide(2352) == 65536, "pipe events");
    wwasi::wasi_stdin_bytes(s, "");
    expect("poll_oneoff", [2048, 2304, 1, 2560], 0);
    check(wide(2320) == 0 && wide(2328) == 1, "hangup");
    s.wasi_inherit_stdin = true;
    expect("poll_oneoff", [2048, 2304, 2, 2560], 0);
    check(word(2312) == 65536 + 52 && word(2560) == 2 && wide(2320) == 0, "inherited stdin");
    expect("poll_oneoff", [2048, 2304, 0, 2560], 28);
    let _ = wrt::mem_write_slice(s, 0, 3000, "child");
    expect("path_create_directory", [3, 3000, 5], 8);
    wwasi::wasi_add_preopen(s, argv[2]);
    expect("fd_prestat_get", [3, 3072], 0);
    check(word(3072) == 0 && word(3076) == argv[2].len, "preopen size");
    expect("fd_prestat_dir_name", [3, 3100, 1], 37);
    expect("fd_prestat_dir_name", [3, 3100, argv[2].len as u32], 0);
    check(read(3100, argv[2].len as u64) == argv[2], "preopen name");
    expect("path_create_directory", [3, 3000, 5], 0);
    expect("path_create_directory", [3, 3000, 5], 20);
    expect("path_remove_directory", [3, 3000, 5], 0);
    let empty: u32[0] = [];
    expect("sched_yield", empty, 0);
    let out = call("proc_exit", [42]);
    check(out.kind == wrt::OutcomeKind.Error && out.err.trap_code == wtype::TrapCode.Other
          && out.err.msg == "wasi proc_exit: 42" && s.wasi_exited && s.wasi_exit_code == 42, "proc exit");
    s.wasi_exited = false;
    s.cancelled = true;
    let cancelled = call("sched_yield", empty);
    check(cancelled.kind == wrt::OutcomeKind.Error, "cancelled yield");
}
