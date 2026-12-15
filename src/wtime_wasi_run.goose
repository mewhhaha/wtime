import std;
import os;
import wasi.store_machine;
import aot.serialized;
import aot.store_compile;
import aot.store_incremental;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.budget;
import wasi.cli_io;
import wasi.cli_error;
import wasi.preview1;
import wasi.preview1_files;
import wasi.store_host;
import wasi.command_threads;
import wasi.native;

fn usage() -> const u8[:] {
    return "Usage: wtime-wasi-run [OPTIONS] <module.wasm> [-- args...]\n\nRun a WASI Preview 1 WebAssembly command module natively via wtime-aot-host\nwith an OS handle-relative confined filesystem sandbox.\n\nOptions:\n  --dir HOST[::GUEST]     Preopen HOST directory read/write at GUEST (default: HOST)\n  --ro-dir HOST[::GUEST]  Preopen HOST directory read-only at GUEST (default: HOST)\n  --env K=V               Expose environment variable K=V to the guest\n  --spectre               Enable Spectre v1 bounds-clamping and speculation barriers\n  --fuel N                Enable Store fuel and supply N fuel units\n  --epoch-ms N            Interrupt guest execution after N milliseconds via epoch deadline\n  -h, --help              Print this help message\n  -V, --version           Print version information\n";
}

fn fail(msg: const u8[:], syntax: bool = false) {
    write_stderr("wtime-wasi-run: ");
    write_stderr(msg);
    write_stderr("\n");
    if syntax {
        write_stderr("\n");
        write_stderr(usage());
        write_stderr("\n");
        exit(2);
    }
    exit(1);
}

// Keep offsets into argv until compilation succeeds. Mounts are opened
// in command-line order, which determines the guest descriptor numbers.
struct Mount {
    index: i64,
    start: i64,
    end: i64,
    guest: i64,
    writable: bool,
}

fn parse(argv: u8[:][:], limits: wrt::ExecutionLimits&, mounts: Mount[>..]&, s: wrt::Store&) -> i64,bool {
    var msg: u8[>..] = [];
    var spectre = false;
    var i: i64 = 1;
    while i < argv.len {
        let arg = argv[i];
        if arg == "-h" || arg == "--help" { write_stdout(usage()); exit(0); }
        if arg == "-V" || arg == "--version" { write_stdout("wtime-wasi-run 0.15.0\n"); exit(0); }
        if arg == "--spectre" { spectre = true; i += 1; continue; }
        if arg == "--" {
            if i+1 == argv.len { fail("missing <module.wasm> after \x60--\x60",true); }
            return i+1,spectre;
        }
        if arg.len == 0 || arg[0] != '-' { return i,spectre; }
        var end: i64 = 0;
        while end < arg.len && arg[end] != '=' { end += 1; }
        let flag = arg[..end];
        if flag != "--dir" && flag != "--ro-dir" && flag != "--fuel" && flag != "--epoch-ms" && flag != "--env" {
            format(msg,"unknown option \x60",arg,"\x60");
            fail(msg,true);
        }
        var start = end+1;
        if end == arg.len {
            i += 1;
            if i == argv.len { format(msg,"missing value for ",flag); fail(msg,true); }
            start = 0;
        }
        let value = argv[i][start..];
        if flag == "--env" {
            var eq: i64 = 0;
            while eq < value.len && value[eq] != '=' { eq += 1; }
            if eq == value.len { format(msg,"expected KEY=VALUE for --env, got \x60",value,"\x60"); fail(msg,true); }
            if eq == 0 { format(msg,"empty variable name in --env \x60",value,"\x60"); fail(msg,true); }
            wwasi::wasi_add_env(s,value[..eq],value[eq+1..]);
        } else if flag == "--dir" || flag == "--ro-dir" {
            var split = value.len;
            for k in value.len {
                if value[k] == ':' && k+1 < value.len && value[k+1] == ':' { split = k; break; }
            }
            if split == 0 { format(msg,"empty host path in mount \x60",value,"\x60"); fail(msg,true); }
            if split+2 == value.len { format(msg,"empty guest path in mount \x60",value,"\x60"); fail(msg,true); }
            let guest = if split == value.len { start } else { start+split+2 };
            mounts.push(Mount { i,start,start+split,guest,flag == "--dir" });
        } else {
            let n,ok = parse_uint(value);
            if !ok { format(msg,"invalid integer \x60",value,"\x60 for ",flag); fail(msg,true); }
            if flag == "--fuel" { limits.has_fuel = true; limits.fuel = n; }
            else { limits.timeout_ns = if n > 9223372036854 { 9223372036854775807 } else { (n as i64)*1000000 }; }
        }
        i += 1;
    }
    fail("missing <module.wasm> argument",true);
    return 0,false;
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let argv = args();
    var mounts: Mount[>..] = [];
    var limits = wrt::ExecutionLimits {};
    let path,spectre = parse(argv,limits,mounts,s);
    var raw: u8[>..] = [];
    var msg: u8[>..] = [];
    let n = wwasi::cli_input(argv[path],0x7ffffffffffffffe,raw);
    if n < 0 {
        format(msg,"failed to read \x60",argv[path],"\x60: ");
        wwasi::cli_os_error(msg,n);
        fail(msg);
    }
    let profile = waot::StoreProfile { spectre: spectre,fuel: limits.has_fuel,epoch: limits.timeout_ns >= 0, .. };
    var image: u8[>..] = [];
    var error: u8[>..] = [];
    var session = waot::StoreSession {};
    let result = waot::try_store_compile(session,raw,profile,image,error,false,[],[],"");
    if result != waot::CompileOutcome.Compiled {
        format(msg,"failed to compile \x60",argv[path],"\x60: ",error);
        fail(msg);
    }
    let hosts = wwasi::wasi_register_imports(eng,s);
    if !wtype::err_is_ok(hosts) {
        format(msg,"failed to register WASI Preview 1 imports: ",hosts.msg);
        fail(msg);
    }
    wwasi::wasi_add_arg(s,argv[path]);
    var first = path+1;
    if first < argv.len && argv[first] == "--" { first += 1; }
    for i in first..argv.len { wwasi::wasi_add_arg(s,argv[i]); }
    var files = wwasi::Preview1Files {};
    for mount in mounts {
        let host = argv[mount.index][mount.start..mount.end];
        let guest = argv[mount.index][mount.guest..];
        let fd = wwasi::native_preopen(host);
        if fd < 0 {
            format(msg,"failed to preopen \x60",host,"\x60 as \x60",guest,"\x60: ");
            wwasi::cli_os_error(msg,fd);
            fail(msg);
        }
        if !wwasi::p1_preopen(files,fd,guest,mount.writable) { fail("too many directory mounts"); }
    }
    if profile.epoch {
        let word = wwasi::watch_native_store(-1,limits.timeout_ns);
        if word <= 0 { fail("cannot start native Store deadline watcher"); }
        limits.interrupt_word = word as u64;
    }
    let lane = wwasi::CommandLane { preview1_only: true, .. };
    let code = wwasi::run_core_image(eng,lane,image,files,s,limits,error);
    wwasi::p1_close_all(files);
    if error.len != 0 { fail(error); }
    exit(code & 255);
}
