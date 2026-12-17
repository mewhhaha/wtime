// Pipe adapter for the original wasi_preview1.rs guest harness.
import std;
import os;
import binary;
import types.types;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import wasi.preview1;
import wasi.preview1_files;
import wasi.clock;

fn require(ok: bool, label: const u8[:]) {
    if !ok { write_stderr(label); write_stderr("\n"); exit(1); }
}

fn main() {
    var bytes: u8[>..] = [];
    let argv = args();
    require(read_file(argv[1], bytes), "fixture");
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let host = argv.len > 2 && argv[2] == "--host";
    var files = wwasi::Preview1Files { standalone: !host, .. };
    var index: i64 = if host { 3 } else { 2 };
    while index < argv.len {
        require(wwasi::p1_mount(files, argv[index], argv[index+1], argv[index+2] == "rw"), "mount");
        index += 3;
    }
    require(wwasi::wasi_register_imports(eng, s).kind == wtype::ErrorKind.None, "register");
    let mod_id, ed = wrt::engine_compile_single(eng, bytes);
    require(wtype::err_is_ok(ed), "compile");
    let inst, ei = wrt::instantiate_module_with_host(eng, s, mod_id) { k, id => wwasi::wasi_dispatch_files(files, s, k, id) };
    require(wtype::err_is_ok(ei), "link");
    require(wwasi::wasi_attach_instance(s, inst).kind == wtype::ErrorKind.None, "memory");
    let mem = s.wasi_memory as u32;
    var header: u8[>..] = [];
    var out: u8[>..] = [];
    while true {
        header.clear();
        if !read_stdin(header, 16) { break; }
        require(header.len == 16, "partial frame");
        let op, _ = binary::read_u32le(header, 0);
        let addr, _ = binary::read_u32le(header, 4);
        let n, _ = binary::read_u32le(header, 8);
        let len, _ = binary::read_u32le(header, 12);
        bytes.clear();
        if n != 0 { require(read_stdin(bytes, n) && bytes.len == n, "partial data"); }
        out.clear();
        if op == 0 {
            let f, found = wrt::store_instance_export(s, inst, bytes[..addr]);
            require(found, "missing export");
            var vals: wtype::Value[>..] = [];
            var pos: i64 = addr;
            while pos < bytes.len {
                let v, ok = binary::read_u64le(bytes, pos+1);
                require(ok, "argument");
                if bytes[pos] == 0 { vals.push(wtype::val_u32(v as u32)); }
                else { vals.push(wtype::val_u64(v)); }
                pos += 9;
            }
            let r = wrt::invoke_func_with_host(eng, s, f.addr, vals) { k, id => wwasi::wasi_dispatch_files(files, s, k, id) };
            require(r.kind == wrt::OutcomeKind.Returned && r.results_len == 1, bytes[..addr]);
            binary::write_u32le(out, wtype::val_as_u32(s.last_results[r.results_start]));
            binary::write_u64le(out, s.wasi_monotonic);
        } else if op == 1 {
            require(wrt::mem_write_slice(s, mem, addr, bytes).kind == wtype::ErrorKind.None, "write");
        } else if op == 2 {
            require(wrt::mem_read_slice(s, mem, addr, len, out).kind == wtype::ErrorKind.None, "read");
        } else if op == 3 {
            let real, _ = binary::read_u64le(bytes, 0);
            let mono, _ = binary::read_u64le(bytes, 8);
            let resolution = if n == 32 { binary::u64le(bytes,16) } else { 1 as u64 };
            let step = if n == 32 { binary::u64le(bytes,24) } else { 0 as u64 };
            wwasi::wasi_deterministic_clock(s,real,mono,resolution,step);
        } else if op == 4 {
            s.host_capture_stdio = true;
            wwasi::wasi_stdin_bytes(s,bytes);
        } else if op == 5 {
            let at = addr as i64;
            wwasi::wasi_add_env(s,bytes[..at],bytes[at..]);
        } else if op == 6 {
            wwasi::wasi_add_arg(s,bytes);
        } else if op == 7 {
            wwasi::wasi_deterministic_random(s,binary::u64le(bytes,0));
        } else if op == 8 {
            if addr == 1 { out.append(s.host_stdout); }
            else { out.append(s.host_stderr); }
        } else if op == 9 {
            let f,found = wrt::store_instance_export(s,inst,bytes);
            require(found,"missing export");
            let empty: wtype::Value[0] = [];
            s.wasi_exited = false;
            let r = wrt::invoke_func_with_host(eng,s,f.addr,empty) { k,id => wwasi::wasi_dispatch_files(files,s,k,id) };
            require(r.kind == wrt::OutcomeKind.Error,"expected exit or trap");
            if s.wasi_exited && r.err.trap_code == wtype::TrapCode.Other {
                binary::write_u64le(out,s.wasi_exit_code as u64);
            } else {
                require(!s.wasi_exited && r.err.trap_code == wtype::TrapCode.Unreachable,"unexpected trap");
                binary::write_u64le(out,0xffffffffffffffff);
            }
        }
        require(out.len == len, "wrong response size");
        if out.len > 0 { write_stdout(out); }
    }
    wwasi::p1_close_all(files);
}
