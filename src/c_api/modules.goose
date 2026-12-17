namespace wcapi;

import wasi.store_target;
import wasi.store_machine;

import std;
import binary;
import types.types;
import decode.module;
import runtime.digest;
import runtime.pool_limits;
import aot.serialized;
import wasi.store_cache;
import wasi.native;
import aot.store_elf;
import aot.store_metadata;
import aot.store_layout;
import c_api.native;
import c_api.errors;
import c_api.handles;

// A module retains the original serialized image for load-only engines.
// Its code mapping is separate and never writable during execution.
let MOD_ENGINE: u64 = 0;
let MOD_REFS: u64 = 8;
let IMAGE: u64 = 16;
let IMAGE_SIZE: u64 = 24;
let RAW_START: u64 = 32;
let RAW_SIZE: u64 = 40;
let CODE: u64 = 48;
let EXPORTS: u64 = 56;
let DESCRIPTOR: u64 = 64;
let MOD_MEMORIES: u64 = 160;
let MOD_TABLES: u64 = 168;
let CODE_SIZE: u64 = 176;
// Immutable, validated descriptor bounds for subsequent instances.
let MOD_RO: u64 = 184;
let MOD_RX: u64 = 192;
let MOD_END: u64 = 200;
let MOD_SIZE: u64 = 208;

fn profile(eng: u64) -> waot::StoreProfile {
    waot::StoreProfile { fuel: load(eng+FUEL) != 0, epoch: load(eng+EPOCH) != 0, .. }
}

fn read_slice(ptr: u64, n: u64, name: const u8[:], out: u8[>..]&) -> u64 {
    if n > 0x7fffffffffffffff {
        return error(str("length ",n," passed for '",name,"' exceeds maximum supported count (9223372036854775807)"));
    }
    if n == 0 { return 0; }
    if ptr == 0 { return error(str("null buffer passed for '",name,"' with len=",n)); }
    if n > 268435456 { return error("input exceeds embedding buffer limit"); }
    out.resize(n as i64,0);
    copy_in(ptr,out);
    return 0;
}

fn retain_module(mod: u64) {
    save(mod+MOD_REFS,load(mod+MOD_REFS)+1);
}

export fn wtime_module_delete(mod: u64) {
    if mod == 0 { return; }
    let count = load(mod+MOD_REFS)-1;
    if count > 0 { save(mod+MOD_REFS,count); return; }
    let code = load(mod+CODE);
    if code != 0 { let _ = unmap(code,load(mod+CODE_SIZE)); }
    if load(mod+IMAGE) != code { release(load(mod+IMAGE)); }
    release(load(mod+EXPORTS));
    wtime_engine_delete(load(mod+MOD_ENGINE));
    release(mod);
}

// All Wasm references occupy one machine word. The C boundary still
// rejects reference arguments and checks for traps before returning an
// unsupported-result error for reference results.
fn c_value_type(t: wtype::ValType) -> u8 {
    if t.kind == wtype::ValKind.Ref { return 5; }
    if t.kind == wtype::ValKind.V128 { return 4; }
    return waot::store_scalar(t.kind);
}

// Store the name, Wasm signature and entry addresses together. This
// directory stays valid when the caller drops the module before a Store.
fn export_directory(m: const wdec::Module&, meta: const waot::StoreMeta&,
    code: const waot::StoreCode&, out: u8[>..]&) -> bool {
    for ex,i in m.exports {
        if ex.kind != wtype::ExternalKind.Func && ex.kind != wtype::ExternalKind.Memory { continue; }
        let name = wdec::mod_slice(m,ex.name);
        let func = ex.kind == wtype::ExternalKind.Func;
        var count: i64 = 0;
        var results: i64 = 0;
        var stub: u64 = 0;
        var body: u64 = ex.index; // descriptor index for memory exports
        var ty = wtype::SubTypeRec {};
        if func {
            ty = m.subtypes[meta.func_types[ex.index]];
            count = ty.len1;
            results = ty.len2;
            let slot = meta.export_slots[i];
            let sig = meta.export_sigs[slot];
            if sig.params.end-sig.params.start != count || sig.results.end-sig.results.start != results { return false; }
            for j in count {
                let v = c_value_type(m.val_types[ty.start1+j]);
                if v == 255 || waot::store_machine_type(v) != m.bytes[sig.params.start+j] { return false; }
            }
            for j in results {
                let v = c_value_type(m.val_types[ty.start2+j]);
                if v == 255 || waot::store_machine_type(v) != m.bytes[sig.results.start+j] { return false; }
            }
            stub = code.exports[slot];
            // A re-export is resolved per instance. The tagged index
            // selects the linker's binding instead of a local code address.
            body = if ex.index < m.imported_funcs { 0x8000000000000000|(ex.index as u64) }
                else { code.defs[ex.index-m.imported_funcs] };
        }
        let size = (48+name.len+count+results+7)& -8;
        let next = out.len+size;
        binary::write_u64le(out,size as u64);
        binary::write_u64le(out,name.len as u64);
        binary::write_u64le(out,stub);
        binary::write_u64le(out,body);
        binary::write_u64le(out,count as u64);
        binary::write_u64le(out,results as u64);
        out.append(name);
        for j in count { out.push(c_value_type(m.val_types[ty.start1+j])); }
        for j in results { out.push(c_value_type(m.val_types[ty.start2+j])); }
        out.resize(next,0);
    }
    binary::write_u64le(out,0);
    return true;
}

fn lookup_export(mod: u64, name: const u8[:], func: bool) -> u64 {
    var at = load(mod+EXPORTS);
    var buf: u8[>..] = [];
    while load(at) != 0 {
        if (load(at+16) != 0) == func && load(at+8) == (name.len as u64) {
            buf.resize(name.len,0);
            copy_in(at+48,buf);
            if buf == name { return at; }
        }
        at += load(at);
    }
    return 0;
}

fn descriptor(mod: u64, raw: const u8[:], m: wdec::Module&, meta: waot::StoreMeta&, code: waot::StoreCode&) -> bool {
    var layout = waot::StoreElf {};
    if !waot::store_elf(raw,layout,waot::store_arch(wwasi::STORE_TARGET) == "aarch64") { return false; }
    var desc: u8[96] = [0;96];
    copy_in(mod+DESCRIPTOR,desc);
    return waot::store_descriptor(raw,layout,load(mod+CODE),desc,m,meta,code);
}

fn map_module(mod: u64, data: const u8[:], image: waot::ModuleImage) -> const u8[:] {
    let raw = data[image.start..image.start+image.length];
    var elf = waot::StoreElf {};
    if !waot::store_elf(raw,elf,waot::store_arch(wwasi::STORE_TARGET) == "aarch64") { return "invalid native Store ELF"; }
    // File and virtual offsets can differ in ARM64 images. Keep the
    // serialized size for snapshots and the mapped length for unmap.
    var desc: u8[96] = [0;96];
    // Current Linux x64 images are a position-independent ELF with a
    // version trailer. Keep both in the same R/RX mapping. Other layouts
    // retain a separate serialized copy for transfer to another engine.
    let direct = image.start == 0 && elf.text_gap == 0;
    let mapped = if direct { data } else { raw };
    let base = wwasi::map_store_image(mapped,elf,desc);
    if base == -13 { return "failed to protect native Store ELF"; }
    if base <= 0 { return "failed to map native Store ELF"; }
    save(mod+CODE,base as u64);
    save(mod+CODE_SIZE,wwasi::store_mapping_length(mapped.len,elf) as u64);
    save(mod+RAW_START,image.start as u64);
    save(mod+RAW_SIZE,image.length as u64);
    copy_out(mod+DESCRIPTOR,desc);
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !descriptor(mod,raw,m,meta,code) { return "invalid native Store descriptor"; }
    if load(load(mod+MOD_ENGINE)+POOL) != 0 {
        let pool = wrt::PoolModuleLimits { enabled: true, .. };
        let problem = wrt::check_pool_module(pool,m,meta.ctx_bytes);
        if problem.len != 0 { return problem; }
    }
    save(mod+MOD_MEMORIES,m.memories.len as u64);
    save(mod+MOD_TABLES,m.tables.len as u64);
    var directory: u8[>..] = [];
    if !export_directory(m,meta,code,directory) { return "unsupported Store export signature"; }
    let buf = alloc(directory.len as u64);
    if buf == 0 { return "failed to allocate export directory"; }
    save(mod+EXPORTS,buf);
    copy_out(buf,directory);
    save(mod+MOD_RO,elf.ro_end as u64);
    save(mod+MOD_RX,elf.rx as u64);
    save(mod+MOD_END,elf.end as u64);
    let bytes = if direct { base as u64 } else { alloc(data.len as u64) };
    if bytes == 0 { return "failed to allocate serialized module"; }
    save(mod+IMAGE,bytes);
    save(mod+IMAGE_SIZE,data.len as u64);
    if !direct { copy_out(bytes,data); }
    return "";
}

fn module_from_image(eng: u64, data: const u8[:], err: u64) -> u64 {
    var version: u8[>..] = [];
    waot::store_version(profile(eng),version,false,[],wwasi::STORE_TARGET);
    var image = waot::ModuleImage {};
    let reason = waot::module_envelope(data,version,image);
    if reason.len > 0 { return fail(err,reason); }
    if (image.isa & (cpu() as u32)) != image.isa { return fail(err,"unsupported host CPU features"); }
    let mod = alloc(MOD_SIZE);
    if mod == 0 { return fail(err,"failed to allocate module"); }
    retain_engine(eng);
    save(mod+MOD_ENGINE,eng);
    save(mod+MOD_REFS,1);
    let problem = map_module(mod,data,image);
    if problem.len > 0 { wtime_module_delete(mod); return fail(err,problem); }
    return mod;
}

fn propagate(out: u64, err: u64) -> u64 {
    if out == 0 { wtime_error_delete(err); }
    else { save(out,err); }
    return 0;
}

export fn wtime_module_new(eng: u64, ptr: u64, n: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if eng == 0 { return fail(err,"null wtime_engine_t handle"); }
    var raw: u8[>..] = [];
    let e = read_slice(ptr,n,"wasm_bytes",raw);
    if e != 0 { return propagate(err,e); }
    if n == 0 { return fail(err,"empty WebAssembly module buffer"); }
    if load(eng+COMPILER) == 0 { return fail(err,"cannot compile Wasm module: compiler is disabled on this Engine"); }
    var elf: u8[>..] = [];
    var msg: u8[>..] = [];
    let cfg = profile(eng);
    var cache: u8[>..] = [];
    engine_cache(eng,cache);
    let dir = wwasi::cache_open(cache,true,msg);
    if dir == -2 { return fail(err,msg); }
    let compiled = wwasi::compile_cached(raw,cfg,elf,msg,dir);
    if dir >= 0 { let _ = wwasi::native_ctl(dir,0,0); }
    if !compiled { return fail(err,msg); }
    var version: u8[>..] = [];
    var digest: u8[>..] = [];
    var artifact: u8[>..] = [];
    waot::store_version(cfg,version,false,[],wwasi::STORE_TARGET);
    wrt::sha256(raw,digest);
    if !waot::write_module_image(artifact,elf,version,digest,0) { return fail(err,"failed to serialize native Store module"); }
    return module_from_image(eng,artifact,err);
}

export fn wtime_module_serialize(mod: u64, out: u64) -> u64 {
    if out != 0 { save(out,0); save(out+8,0); }
    if mod == 0 { return error("null wtime_module_t handle"); }
    if out == 0 { return error("null bytes_out pointer"); }
    let n = load(mod+IMAGE_SIZE);
    let dest = alloc(n);
    if dest == 0 { return error("failed to allocate serialized module"); }
    native_copy(dest,load(mod+IMAGE),n);
    save(out,dest);
    save(out+8,n);
    return 0;
}

// As specified in wtime.h, deserialization accepts trusted native code.
export fn wtime_module_deserialize(eng: u64, ptr: u64, n: u64, err: u64) -> u64 {
    if err != 0 { save(err,0); }
    if eng == 0 { return fail(err,"null wtime_engine_t handle"); }
    var data: u8[>..] = [];
    let e = read_slice(ptr,n,"cwasm_bytes",data);
    if e != 0 { return propagate(err,e); }
    if n == 0 { return fail(err,"empty precompiled module buffer"); }
    return module_from_image(eng,data,err);
}
