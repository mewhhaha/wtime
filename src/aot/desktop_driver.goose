namespace wbuild;

import std;
import os;
import binary;
import types.types;
import runtime.digest;
import wasi.tool_files;
import wasi.command_platform;
import wasi.cache_platform;
import wasi.directory;
import wasi.cli_error;
import aot.options;
import aot.cache;
import tool_process;

// The launcher is part of the trusted host. The generated module only
// supplies source data. Neither filenames nor flags pass through a shell.
root struct Toolchain {
    stage: u8[>..] = [],
    identity: u8[>..] = [],
    runtime: u8[>..] = [],
    root: u8[>..] = [],
    host: u8[>..] = [],
    compiler: u8[>..] = [],
    cargo: u8[>..] = [],
    vars: u8[>..] = [],
    log: u8[>..] = [],
    saved: u8[>..] = [],
    paths: u8[>..] = [],
    parent: i64 = -1,
    leaf: u8[>..] = [],
}

fn arg(packed: u8[>..]&, value: const u8[:]) {
    packed.append(value);
    packed.push(0);
}

fn join(out: u8[>..]&, dir: const u8[:], name: const u8[:]) {
    out.append(dir);
    if dir.len > 0 && dir[dir.len-1] != wpath::SEPARATOR { out.push(wpath::SEPARATOR); }
    out.append(name);
}

fn open_child(fd: i64, name: const u8[:]) -> i64 {
    var link: u8[>..] = [];
    return wwasi::platform_open(fd,name,0x30000,link);
}

recursive fn purge(fd: i64, left: i64) {
    if left == 0 { return; }
    var cursor = wwasi::DirectoryCursor {};
    loop {
        let rec,rc = wwasi::directory_next(cursor,fd);
        if rc != 1 { break; }
        let name = cursor.data[rec.start..rec.end];
        if rec.mode == 4 {
            let child = open_child(fd,name);
            if child >= 0 {
                purge(child,left-1);
                let _ = wwasi::native_ctl(child,0,0);
                let _ = wwasi::platform_mutate(fd,name,0,"",1);
            }
        } else {
            let _ = wwasi::platform_mutate(fd,name,0,"",2);
        }
    }
}

fn cleanup(s: Toolchain&) {
    if s.parent < 0 { return; }
    var link: u8[>..] = [];
    let fd = wwasi::platform_open(s.parent,s.leaf,0x30000,link);
    if fd >= 0 {
        purge(fd,64);
        let _ = wwasi::native_ctl(fd,0,0);
        let _ = wwasi::platform_mutate(s.parent,s.leaf,0,"",1);
    }
    let _ = wwasi::native_ctl(s.parent,0,0);
    s.parent = -1;
}

fn fail(s: Toolchain&, text: const u8[:]) {
    cleanup(s);
    waot::option_error(true,1,text);
}

fn preserved(out: u8[>..]&, key: const u8[:]) {
    var value: u8[>..] = [];
    if wproc::variable(key,value) {
        format(out,key,"=",value);
        out.push(0);
    }
}

// Use the identical absolute-only search path for probes and builds.
fn search(out: u8[>..]&) {
    var raw: u8[>..] = [];
    if !wproc::variable("PATH",raw) { return; }
    raw.push(wproc::PATH_SEPARATOR);
    var at: i64 = 0;
    for b,i in raw {
        if b != wproc::PATH_SEPARATOR { continue; }
        if wproc::absolute(raw[at..i]) {
            if out.len > 0 { out.push(b); }
            out.append(raw[at..i]);
        }
        at = i+1;
    }
}

fn lookup(paths: const u8[:], name: const u8[:], out: u8[>..]&) -> bool {
    var at: i64 = 0;
    for i in paths.len+1 {
        if i != paths.len && paths[i] != wproc::PATH_SEPARATOR { continue; }
        if i > at {
            join(out,paths[at..i],name);
            if wproc::executable(out) { return true; }
            out.clear();
        }
        at = i+1;
    }
    return false;
}

fn begin(s: Toolchain&, cache: const u8[:]) {
    // All compiler input, intermediates and output stay in one fresh
    // subdirectory. Refuse an existing staging name and never reuse it.
    var nonce: u8[>..] = [];
    nonce.resize(16,0);
    if !random_bytes(nonce) { fail(s,"could not choose build directory"); }
    s.leaf.append(".work-");
    for b in nonce { wtype::append_hex_padded(s.leaf,b,2); }
    let root = wwasi::native_cache_dir(cache,0);
    if root < 0 { fail(s,"failed to open private build cache"); }
    if wwasi::platform_mutate(root,s.leaf,0,"",0) < 0 {
        let _ = wwasi::native_ctl(root,0,0);
        fail(s,"failed to create build directory");
    }
    s.parent = root;
    if !wwasi::tool_dirname(root,s.root) { fail(s,"failed to resolve build directory"); }
    join(s.stage,s.root,s.leaf);
    join(s.log,s.stage,"stdout");
}

fn invoke(s: Toolchain&, args: const u8[:], o: const waot::Options&, start: i64, name: const u8[:]) {
    let rc = wproc::run(args,s.vars,s.stage,s.log,start,o.budget_ns);
    if clock_ns()-start >= o.budget_ns {
        cleanup(s);
        waot::check_time(o,start);
    }
    if rc != 0 {
        var msg: u8[>..] = [];
        if rc < 0 { format(msg,name,": failed to start compiler"); }
        else { format(msg,name," failed (exit status: ",rc,")"); }
        fail(s,msg);
    }
}

fn probe(s: Toolchain&, args: u8[>..]&, o: const waot::Options&, start: i64) {
    invoke(s,args,o,start,"compiler probe");
    var data: u8[>..] = [];
    var size: u64 = 0;
    if wpath::read_regular(s.log,16777216,data,size) != 0 { fail(s,"cannot read toolchain information"); }
    binary::write_u64le(s.identity,data.len as u64);
    s.identity.append(data);
    args.clear();
}

// Include device/inode, mode, size and mtime of each resolved executable.
fn stamp(path: const u8[:], out: u8[>..]&) -> bool {
    let fd = wwasi::tool_open_input(path);
    if fd < 0 { return false; }
    var buf: u8[144] = [0;144];
    let rc = wwasi::native_read(buf,fd,0,3);
    let _ = wwasi::native_ctl(fd,0,0);
    if rc != 144 || (binary::u32le(buf,24)&0xf000) != 0x8000 { return false; }
    arg(out,path);
    out.append(buf[..56]);
    out.append(buf[88..104]);
    return true;
}

fn cpu_flag(cpu: const u8[:], out: u8[>..]&) {
    if wproc::ARM64 && !(cpu.len >= 4 && cpu[..4] == "armv") { out.append("-mcpu="); }
    else { out.append("-march="); }
    arg(out,cpu);
}

// Copy the requested runtime sources into the staging area before Cargo
// sees them. The digest covers exactly the copy used by this invocation.
fn snapshot_item(s: Toolchain&, src: const u8[:], out: const u8[:], name: const u8[:],
                 pending: u8[>..]&) {
    var from: u8[>..] = [];
    var to: u8[>..] = [];
    join(from,src,name);
    join(to,out,name);
    arg(s.identity,name);
    if is_dir(from) {
        var names: u8[>..] = [];
        if !make_dir(to) || !wpath::list_names(from,names) { fail(s,"failed to copy runtime directory"); }
        var offsets: i64[>..] = [];
        var pos: i64 = 0;
        for b,i in names {
            if b == 0 { offsets.push(pos); pos = i+1; }
        }
        // Directory enumeration order is not part of the cache key.
        for i in offsets.len {
            var j = i;
            while j > 0 {
                let x = offsets[j];
                let y = offsets[j-1];
                var k: i64 = 0;
                while names[x+k] == names[y+k] && names[x+k] != 0 { k += 1; }
                if names[x+k] >= names[y+k] { break; }
                offsets[j-1] = x;
                offsets[j] = y;
                j -= 1;
            }
        }
        binary::write_u64le(s.identity,offsets.len as u64);
        for at in offsets {
            var end = at;
            while names[end] != 0 { end += 1; }
            join(pending,name,names[at..end]);
            pending.push(0);
        }
    } else {
        var size: u64 = 0;
        var content: u8[>..] = [];
        let rc = wpath::read_regular(from,268435456,content,size);
        if rc != 0 {
            var msg: u8[>..] = [];
            format(msg,from,": ");
            wwasi::cli_os_error(msg,rc);
            fail(s,msg);
        }
        if !wpath::replace_file(to,content) { fail(s,"failed to snapshot runtime source"); }
        binary::write_u64le(s.identity,0xffffffffffffffff);
        wrt::sha256_hex(content,s.identity);
    }
}

fn snapshot(s: Toolchain&, src: const u8[:]) {
    var pending: u8[>..] = [];
    pending.append("src\x00Cargo.toml\x00");
    var name: u8[>..] = [];
    var at: i64 = 0;
    while at < pending.len {
        name.clear();
        while pending[at] != 0 { name.push(pending[at]); at += 1; }
        at += 1;
        if pending.len > 16777216 || name.len > 32768 { fail(s,"runtime source tree is too large"); }
        snapshot_item(s,src,s.runtime,name,pending);
    }
}

// Bind the cache entry to the same user configuration Cargo will read.
fn cargo_config(s: Toolchain&) {
    var home: u8[>..] = [];
    if !wproc::variable("CARGO_HOME",home) || home.len == 0 {
        home.clear();
        if !wproc::variable("HOME",home) || home.len == 0 { return; }
        home.push(wpath::SEPARATOR);
        home.append(".cargo");
    }
    if !wproc::absolute(home) { fail(s,"CARGO_HOME must be absolute"); }
    var file: u8[>..] = [];
    join(file,home,"config");
    if !file_exists(file) { file.append(".toml"); }
    if !file_exists(file) { return; }
    var data: u8[>..] = [];
    var size: u64 = 0;
    if wpath::read_regular(file,16777216,data,size) != 0 { fail(s,"cannot read Cargo configuration"); }
    arg(s.identity,file);
    wrt::sha256_hex(data,s.identity);
}

fn cargo_check(s: Toolchain&, cache: const u8[:]) {
    var cfg: u8[>..] = [];
    var i = cache.len;
    loop {
        cfg.clear();
        join(cfg,cache[..i],".cargo");
        cfg.push(wpath::SEPARATOR);
        cfg.append("config");
        if !file_exists(cfg) { cfg.append(".toml"); }
        if file_exists(cfg) {
            cfg.append(" would configure the build; keep the cache where no ancestor has a .cargo configuration");
            fail(s,cfg);
        }
        if i == 0 { break; }
        while i > 0 && cache[i-1] != wpath::SEPARATOR { i -= 1; }
        if i == 0 { break; }
        i -= 1;
        if i == 0 && !wproc::WINDOWS { i = 1; }
        if i == 1 && cache[0] == '/' {
            if file_exists("/.cargo/config") || file_exists("/.cargo/config.toml") {
                fail(s,"the root directory would configure the build");
            }
            break;
        }
    }
}

fn identify(s: Toolchain&, o: const waot::Options&, argv: u8[:][:], cache: u8[>..]&,
            cpu: const u8[:], start: i64) {
    search(s.paths);
    let rust = o.backend == "rust";
    var source: u8[>..] = [];
    if rust {
        cargo_check(s,cache);
        cargo_config(s);
        if o.rt != 0 && !wpath::canonical_directory(argv[o.rt],source) {
            var msg: u8[>..] = [];
            format(msg,argv[o.rt],": ");
            wpath::file_error(argv[o.rt],msg);
            fail(s,msg);
        }
        if !lookup(s.paths,"rustc",s.compiler) { fail(s,"no executable `rustc` found in absolute PATH entries"); }
        if !lookup(s.paths,"cargo",s.cargo) { fail(s,"no executable `cargo` found in absolute PATH entries"); }
    } else {
        if !lookup(s.paths,"clang",s.compiler) && !lookup(s.paths,"cc",s.compiler) && !lookup(s.paths,"gcc",s.compiler) {
            fail(s,"no C compiler found (install clang or gcc)");
        }
    }
    begin(s,cache);
    cache.clear();
    cache.append(s.root);
    if !stamp(s.compiler,s.saved) || (rust && !stamp(s.cargo,s.saved)) { fail(s,"failed to identify compiler"); }
    if rust && source.len > 0 {
        join(s.runtime,s.stage,"runtime");
        if !make_dir(s.runtime) { fail(s,"failed to snapshot runtime"); }
        snapshot(s,source);
    }
    if rust {
        preserved(s.vars,"CARGO_HOME");
        preserved(s.vars,"HOME");
    }
    format(s.vars,"PATH=",s.paths,"\x00");
    if rust {
        preserved(s.vars,"RUSTUP_HOME");
        format(s.vars,"RUSTUP_TOOLCHAIN=",if o.toolchain == 0 { "1.99.0" } else { argv[o.toolchain] },"\x00");
        arg(s.vars,"RUST_MIN_STACK=268435456");
    }
    if wproc::WINDOWS { preserved(s.vars,"SystemRoot"); }
    s.identity.append(s.saved);
    s.identity.append(s.vars);
    if rust {
        format(s.vars,"CARGO_TARGET_DIR=",s.stage);
        s.vars.push(wpath::SEPARATOR);
        arg(s.vars,"target");
    }
    var args: u8[>..] = [];
    arg(args,s.compiler);
    if rust {
        arg(args,"-Vv");
        let from = s.identity.len+8;
        probe(s,args,o,start);
        if o.train != 0 {
            var at = from;
            for i in from..s.identity.len {
                if s.identity[i] != '\n' && s.identity[i] != '\r' { continue; }
                if i-at > 6 && s.identity[at..at+6] == "host: " { s.host.append(s.identity[at+6..i]); break; }
                at = i+1;
            }
            if s.host.len == 0 { fail(s,"rustc -vV names no host"); }
        }
        arg(args,s.cargo);
        arg(args,"-V");
        probe(s,args,o,start);
        arg(args,s.compiler);
        args.append("--print\x00cfg\x00-Ctarget-cpu=");
        arg(args,cpu);
        probe(s,args,o,start);
    } else {
        arg(args,"--version");
        probe(s,args,o,start);
        arg(args,s.compiler);
        args.append("-E\x00-dM\x00-x\x00c\x00");
        cpu_flag(cpu,args);
        arg(args,"-");
        probe(s,args,o,start);
    }
}

// Train only an executable we just built in this invocation's private
// directory. The guest sees its explicit arguments and LLVM's output
// pattern, with empty stdin and no inherited build environment or output.
fn train(s: Toolchain&, o: const waot::Options&, argv: u8[:][:], exe: const u8[:],
         start: i64, merged: u8[>..]&) {
    var profiles: u8[>..] = [];
    join(profiles,s.stage,"profiles");
    if !make_dir(profiles) { fail(s,"cannot create training directory"); }
    var args: u8[>..] = [];
    arg(args,exe);
    for i in o.train+1..argv.len { arg(args,argv[i]); }
    var vars: u8[>..] = [];
    vars.append("LLVM_PROFILE_FILE=");
    join(vars,profiles,"%m-%p.profraw");
    vars.push(0);
    let status = wproc::run(args,vars,s.stage,s.log,start,o.budget_ns,true);
    if clock_ns()-start >= o.budget_ns { cleanup(s); waot::check_time(o,start); }
    if status == -3 { fail(s,"the training run ended by a signal"); }
    if status < 0 { fail(s,"the training run: failed to start program"); }
    // A nonzero guest exit is permitted. Only profile data drives the next build.
    var names: u8[>..] = [];
    var inputs: u8[>..] = [];
    if !wpath::list_names(profiles,names) { fail(s,"failed to read training profiles"); }
    var at: i64 = 0;
    for b,i in names {
        if b != 0 { continue; }
        if i-at > 8 && names[i-8..i] == ".profraw" {
            join(inputs,profiles,names[at..i]);
            inputs.push(0);
        }
        at = i+1;
    }
    if inputs.len == 0 { fail(s,"the training run wrote no profile"); }
    args.clear();
    arg(args,s.compiler);
    args.append("--print\x00sysroot\x00");
    invoke(s,args,o,start,"rustc --print sysroot");
    var sysroot: u8[>..] = [];
    var size: u64 = 0;
    if wpath::read_regular(s.log,65536,sysroot,size) != 0 { fail(s,"cannot read rustc sysroot"); }
    var end = sysroot.len;
    while end > 0 && sysroot[end-1] <= 32 { end -= 1; }
    if !wproc::absolute(sysroot[..end]) { fail(s,"expected an absolute rustc sysroot"); }
    var tool: u8[>..] = [];
    join(tool,sysroot[..end],"lib");
    let sep = wpath::SEPARATOR;
    tool.push(sep); tool.append("rustlib");
    tool.push(sep); tool.append(s.host);
    tool.push(sep); tool.append("bin");
    tool.push(sep); tool.append("llvm-profdata");
    if wproc::WINDOWS { tool.append(".exe"); }
    if !wproc::executable(tool) {
        var msg: u8[>..] = [];
        format(msg,tool," is missing: install it with `rustup component add llvm-tools --toolchain ",
               if o.toolchain == 0 { "1.99.0" } else { argv[o.toolchain] },"`");
        fail(s,msg);
    }
    join(merged,profiles,"merged.profdata");
    args.clear();
    arg(args,tool);
    args.append("merge\x00-o\x00");
    arg(args,merged);
    args.append(inputs);
    invoke(s,args,o,start,"llvm-profdata");
}

fn profile_path(s: Toolchain&, original: const u8[:], profile: const u8[:], out: u8[>..]&) {
    var data: u8[>..] = [];
    var size: u64 = 0;
    if wpath::read_regular(profile,2147483647,data,size) != 0 || data.len == 0 {
        fail(s,"could not read merged profile");
    }
    var seed: u8[>..] = [];
    arg(seed,original[s.root.len..]);
    seed.append("profile-use/");
    wrt::sha256_hex(data,seed);
    out.append(s.root);
    out.push(wpath::SEPARATOR);
    wrt::sha256_hex(seed,out);
    if !make_dir(out) { fail(s,"failed to create trained cache entry"); }
    out.push(wpath::SEPARATOR);
    out.append("program");
}

fn finish(s: Toolchain&, o: const waot::Options&, argv: u8[:][:], cpu: const u8[:], opt: u8,
          dest: const u8[:], start: i64) {
    var args: u8[>..] = [];
    var file: u8[>..] = [];
    var trained: u8[>..] = [];
    if o.backend == "c" {
        arg(args,s.compiler);
        arg(args,"-std=c99");
        if !wproc::WINDOWS { args.append("-fPIC\x00-pthread\x00"); }
        args.append("-ffp-contract=off\x00-O");
        args.push(opt);
        args.push(0);
        cpu_flag(cpu,args);
        args.append("-shared\x00rt_exports.c\x00sc0.c\x00sh0.c\x00");
        if !wproc::WINDOWS { arg(args,"-lm"); }
        args.append("-o\x00library.so\x00");
        invoke(s,args,o,start,"C compiler");
        join(file,s.stage,"library.so");
    } else {
        format(s.vars,"CARGO_ENCODED_RUSTFLAGS=-Ctarget-cpu=",cpu);
        let prefix = s.vars.len;
        if o.train != 0 { s.vars.append("\x1f-Cprofile-generate"); }
        s.vars.push(0);
        arg(args,s.cargo);
        args.append("build\x00--release\x00--offline\x00--quiet\x00");
        if o.jobs != 0 && argv[o.jobs] != "0" {
            arg(args,"--jobs");
            arg(args,argv[o.jobs]);
        }
        invoke(s,args,o,start,"cargo build");
        join(file,s.stage,"target");
        file.push(wpath::SEPARATOR);
        file.append("release");
        file.push(wpath::SEPARATOR);
        if o.cdylib { file.append(if wproc::WINDOWS { "aot_guest.dll" } else { "libaot_guest.dylib" }); }
        else { file.append(if wproc::WINDOWS { "aot-guest.exe" } else { "aot-guest" }); }
        if o.train != 0 {
            var merged: u8[>..] = [];
            train(s,o,argv,file,start,merged);
            profile_path(s,dest,merged,trained);
            if waot::cache_hit(trained) {
                cleanup(s);
                waot::check_time(o,start);
                write_stdout(trained);
                write_stdout("\n");
                return;
            }
            s.vars.resize(prefix,0);
            s.vars.append("\x1f-Cprofile-use=");
            arg(s.vars,merged);
            invoke(s,args,o,start,"cargo build");
        }
    }
    var current: u8[>..] = [];
    if !stamp(s.compiler,current) || (o.backend == "rust" && !stamp(s.cargo,current)) || s.saved != current {
        fail(s,"compiler changed during build");
    }
    var artifact: u8[>..] = [];
    var size: u64 = 0;
    if wpath::read_regular(file,2147483647,artifact,size) != 0 || artifact.len == 0 {
        fail(s,"compiler did not produce the requested artifact");
    }
    cleanup(s);
    waot::check_time(o,start);
    if !waot::publish(if trained.len == 0 { dest } else { trained[..] },artifact,true,false) { fail(s,"failed to publish build"); }
}
