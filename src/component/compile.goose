namespace wcomp;

import std;
import types.error;
import runtime.digest;
import component.binary;
import component.sections;
import aot.serialized;
import aot.store_compile;
import aot.store_incremental;
import wasi.native;
import wasi.build_id;
import wasi.store_cache;

fn compile_artifact(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&,
    cache: const u8[:] = "", embedding: bool = false, pooling: bool = false) -> bool {
    let dir = wwasi::cache_open(cache,embedding,error);
    if dir == -2 { return false; }
    let ok = compile_images(raw,profile,out,error,dir,pooling);
    if dir >= 0 { let _ = wwasi::native_ctl(dir,0,0); }
    return ok;
}

// A bundle owns the validated component and an image of each nested
// module, in section order. Never publish a partially compiled bundle.
fn compile_images(raw: const u8[:], profile: waot::StoreProfile, out: u8[>..]&, error: u8[>..]&, dir: i64, pooling: bool = false) -> bool {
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
    if pooling {
        let message = pool_module_error(c);
        if message.len != 0 { error.append(message); return false; }
    }
    var data: u8[>..] = [];
    var images: waot::ModuleImage[>..] = [];
    if compile_component_images(c,profile,data,images,error,dir,true) != waot::CompileOutcome.Compiled { return false; }
    var fingerprint: u8[>..] = [];
    waot::store_fingerprint(profile,wwasi::BUNDLE_BUILD_ID,fingerprint);
    if !waot::write_bundle(out,raw,data,images,version,fingerprint) {
        error.append("component bundle exceeds size limit");
        return false;
    }
    return true;
}

// The command runner consumes images directly. Only a serialized bundle
// needs source identities next to its ELF entries.
fn compile_component_images(c: const Component&, profile: waot::StoreProfile,
    data: u8[>..]&, images: waot::ModuleImage[>..]&, error: u8[>..]&, dir: i64, serialized: bool) -> waot::CompileOutcome {
    var outcome = waot::CompileOutcome.Compiled;
    for sec in c.sections {
        if sec.id != 1 { continue; }
        let source = c.bytes[sec.span.start..sec.span.end];
        var elf: u8[>..] = [];
        if serialized {
            if !wwasi::compile_cached(source,profile,elf,error,dir,true) { return waot::CompileOutcome.Failed; }
        } else {
            var session = waot::StoreSession {};
            let status = waot::try_store_compile(session,source,profile,elf,error,true,[],[],"");
            if status == waot::CompileOutcome.Failed { return status; }
            // A later module may still have a fatal validation or limit
            // error. Finish checking the component before falling back.
            if status == waot::CompileOutcome.Unsupported {
                outcome = status;
                data.clear();
                images.clear();
                error.clear();
            }
            if outcome == waot::CompileOutcome.Unsupported { continue; }
        }
        if images.len >= waot::MAX_MODULES || data.len+elf.len+32 > waot::MAX_BUNDLE {
            error.append("component bundle exceeds size limit");
            return waot::CompileOutcome.Failed;
        }
        let identity: i64 = if serialized { data.len } else { -1 };
        if serialized { wrt::sha256(source,data); }
        images.push(waot::ModuleImage { start: data.len,length: elf.len,identity: identity, .. });
        data.append(elf);
    }
    return outcome;
}
