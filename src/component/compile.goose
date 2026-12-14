namespace wcomp;

import std;
import types.error;
import runtime.digest;
import component.binary;
import component.sections;
import aot.serialized;
import wasi.native;
import wasi.store_cache;

fn compile_artifact(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&,
    cache: const u8[:] = "", embedding: bool = false) -> bool {
    let dir = wwasi::cache_open(cache,embedding,error);
    if dir == -2 { return false; }
    let ok = compile_images(raw,profile,out,error,dir);
    if dir >= 0 { let _ = wwasi::native_ctl(dir,0,0); }
    return ok;
}

// A bundle owns the validated component and an image of each nested
// module, in section order. Never publish a partially compiled bundle.
fn compile_images(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&, dir: i64) -> bool {
    var version: u8[>..] = [];
    waot::store_version(profile,version);
    if !is_component_binary(raw) {
        var elf: u8[>..] = [];
        if !wwasi::compile_cached(raw,profile,elf,error,dir) { return false; }
        var identity: u8[>..] = [];
        wrt::sha256(raw,identity);
        return waot::write_module_image(out,elf,version,identity,0);
    }
    var c = Component {};
    let e = decode_and_validate(raw,c);
    if !wtype::err_is_ok(e) { wtype::format_error(error,e); return false; }
    var data: u8[>..] = [];
    var images: waot::ModuleImage[>..] = [];
    for sec in c.sections {
        if sec.id != 1 { continue; }
        let source = raw[sec.span.start..sec.span.end];
        var elf: u8[>..] = [];
        if !wwasi::compile_cached(source,profile,elf,error,dir,true) { return false; }
        if images.len >= waot::MAX_MODULES || data.len+elf.len+32 > waot::MAX_BUNDLE {
            error.append("component bundle exceeds size limit");
            return false;
        }
        let identity = data.len;
        wrt::sha256(source,data);
        images.push(waot::ModuleImage { start: data.len,length: elf.len,identity: identity, .. });
        data.append(elf);
    }
    var fingerprint: u8[>..] = [];
    waot::goose_fingerprint(profile,fingerprint);
    if !waot::write_bundle(out,raw,data,images,version,fingerprint) {
        error.append("component bundle exceeds size limit");
        return false;
    }
    return true;
}
