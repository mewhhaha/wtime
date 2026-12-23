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

let DEFAULT_BACKEND = "c";

// Apple silicon runs the compiler's own executables. The other desktop
// systems have no standalone target.
fn default_program() -> const u8[:] {
    return if wproc::ARM64 { "aarch64-macos" } else { DEFAULT_BACKEND };
}

// The launcher is part of the trusted host. The generated module only
// supplies source data. Neither filenames nor flags pass through a shell.
root struct Toolchain {
    stage: u8[>..] = [],
    identity: u8[>..] = [],
    root: u8[>..] = [],
    compiler: u8[>..] = [],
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
            if wproc::WINDOWS { out.append(".exe"); }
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
    // The caller already created the outer directory with inherited permissions.
    // Let Windows create the actual cache with the current user's private ACL.
    var private_dir: u8[>..] = [];
    if wproc::WINDOWS { join(private_dir,cache,"native"); }
    else { private_dir.append(cache); }
    let root = wwasi::native_cache_dir(private_dir,0);
    if root < 0 { fail(s,str("failed to open private build cache (",root,")")); }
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

fn identify(s: Toolchain&, o: const waot::Options&, cache: u8[>..]&,
            cpu: const u8[:], start: i64) {
    search(s.paths);
    if !lookup(s.paths,"clang",s.compiler) && !lookup(s.paths,"cc",s.compiler) && !lookup(s.paths,"gcc",s.compiler) {
        fail(s,"no C compiler found (install clang or gcc)");
    }
    begin(s,cache);
    cache.clear();
    cache.append(s.root);
    if !stamp(s.compiler,s.saved) { fail(s,"failed to identify compiler"); }
    format(s.vars,"PATH=",s.paths,"\x00");
    if wproc::WINDOWS {
        preserved(s.vars,"SystemRoot");
        preserved(s.vars,"TEMP");
        preserved(s.vars,"TMP");
    }
    s.identity.append(s.saved);
    s.identity.append(s.vars);
    var args: u8[>..] = [];
    arg(args,s.compiler);
    arg(args,"--version");
    probe(s,args,o,start);
    arg(args,s.compiler);
    args.append("-E\x00-dM\x00-x\x00c\x00");
    cpu_flag(cpu,args);
    arg(args,"-");
    probe(s,args,o,start);
}

fn finish(s: Toolchain&, o: const waot::Options&, cpu: const u8[:], opt: u8,
          dest: const u8[:], start: i64) {
    var args: u8[>..] = [];
    var file: u8[>..] = [];
    arg(args,s.compiler);
    arg(args,"-std=c99");
    if !wproc::WINDOWS { args.append("-fPIC\x00-pthread\x00-fno-math-errno\x00-fno-trapping-math\x00-fvisibility=hidden\x00"); }
    args.append("-ffp-contract=off\x00-DWT_FP_CONTRACT_OFF\x00-O");
    args.push(opt);
    args.push(0);
    cpu_flag(cpu,args);
    args.append("-shared\x00rt_exports.c\x00sc0.c\x00sh0.c\x00");
    if !wproc::WINDOWS { arg(args,"-lm"); }
    args.append("-o\x00library.so\x00");
    invoke(s,args,o,start,"C compiler");
    join(file,s.stage,"library.so");
    var current: u8[>..] = [];
    if !stamp(s.compiler,current) || s.saved != current {
        fail(s,"compiler changed during build");
    }
    var artifact: u8[>..] = [];
    var size: u64 = 0;
    if wpath::read_regular(file,2147483647,artifact,size) != 0 || artifact.len == 0 {
        fail(s,"compiler did not produce the requested artifact");
    }
    cleanup(s);
    waot::check_time(o,start);
    if !waot::publish(dest,artifact,true,false) { fail(s,"failed to publish build"); }
}
