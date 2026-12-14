// Feed fresh native images to the same core linker used by wtime-run.
// Commands are tab separated so export names may contain spaces.
import std;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import component.resource;
import component.error;
import component.linker;
import component.native;
import types.types;
import aot.serialized;
import component.scope;

fn word(line: const u8[:], at: i64&) -> const u8[:] {
    let start = at;
    while at < line.len && line[at] != '\t' { at += 1; }
    let end = at;
    at += 1;
    return line[start..end];
}

fn number(text: const u8[:]) -> u64 {
    var n: u64 = 0;
    for ch in text {
        if ch < '0' || ch > '9' { exit(3); }
        n = n*10+(ch-'0');
    }
    return n;
}

fn first_line(text: const u8[:]) -> const u8[:] {
    for ch,i in text { if ch == '\n' { return text[..i]; } }
    return text;
}

fn reject(kind: u32, addr: u32) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host,"unexpected callback");
}

fn main() {
    let argv = args();
    if argv.len < 3 || argv[1] != "--allow-precompiled" { exit(2); }
    var bytes: u8[>..] = [];
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile {},version);
    var images: waot::ModuleImage[>..] = [];
    for line in argv[2..] {
        var at: i64 = 0;
        if word(line,at) != "instantiate" { continue; }
        var raw: u8[>..] = [];
        if !read_file(word(line,at),raw) { exit(4); }
        var image = waot::ModuleImage {};
        let e = waot::module_envelope(raw,version,image);
        if e.len != 0 { write_stderr(e); exit(5); }
        image.start += bytes.len;
        images.push(image);
        bytes.append(raw);
    }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    let mapped = wcomp::native_modules(eng,inst,bytes,images,images.len);
    if mapped.kind != wcomp::ComponentErrorKind.None { write_stderr(mapped.message); exit(6); }
    var groups: i64[>..] = [];
    var group: i64 = -1;
    for line in argv[2..] {
        var at: i64 = 0;
        let op = word(line,at);
        if op == "memory-budget" {
            s.limits.max_store_memory_bytes = number(word(line,at));
        } else if op == "instantiate" {
            group = wcomp::new_bag(inst.bindings);
            let e = wcomp::bind_native(eng,s,inst,groups.len,group,reject);
            groups.push(group);
            if e.kind == wcomp::ComponentErrorKind.None { print("ok"); }
            else { print("error ",first_line(e.message)); }
        } else if op == "select" {
            group = groups[number(word(line,at)) as i64];
        } else if op == "register" {
            let name = word(line,at);
            for b,i in inst.bindings.members {
                if b.group == group {
                    wrt::store_define_link(s,name,wcomp::member_name(inst.bindings,i),wcomp::core_external(b));
                }
            }
        } else if op == "invoke" {
            let field = word(line,at);
            let pos = wcomp::binding_index(inst.bindings,group,field,wcomp::CORE_FUNC,false);
            if pos < 0 { write_stderr(field); exit(7); }
            let func = s.funcs[inst.bindings.members[pos].index];
            if number(word(line,at)) != (func.host_results_len as u64) { exit(8); }
            s.stack.clear();
            while at < line.len {
                let arg = word(line,at);
                let bits = number(arg[4..]);
                if arg[..4] == "i32:" { s.stack.push(wtype::val_u32(bits as u32)); }
                else if arg[..4] == "i64:" { s.stack.push(wtype::val_u64(bits)); }
                else if arg[..4] == "f32:" { s.stack.push(wtype::val_f32_bits(bits as u32)); }
                else if arg[..4] == "f64:" { s.stack.push(wtype::val_f64_bits(bits)); }
                else { exit(9); }
            }
            if s.stack.len != func.host_params_len { exit(10); }
            let err = wcomp::native_export(s,inst,func.host_id,reject);
            if !wtype::err_is_ok(err) { print("trap ",first_line(err.msg)); continue; }
            var result: u8[>..] = [];
            result.append("ok");
            for v in s.stack {
                if v.kind == wtype::ValKind.Ref {
                    if v.ref_val.kind == wtype::RefKind.Null { result.append(" funcref:null"); }
                    else if v.ref_val.kind == wtype::RefKind.Func { result.append(" funcref:nonnull"); }
                    else { exit(12); }
                    continue;
                }
                let kind = if v.kind == wtype::ValKind.I32 { "i32" } else if v.kind == wtype::ValKind.I64 { "i64" }
                    else if v.kind == wtype::ValKind.F32 { "f32" } else { "f64" };
                format(result," ",kind,":",v.lo);
            }
            print(result);
        } else { exit(11); }
    }
    wcomp::release_native(inst);
}
