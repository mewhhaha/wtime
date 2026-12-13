namespace wcomp;

import std;
import types.error;
import runtime.digest;
import component.binary;
import component.sections;
import aot.serialized;
import aot.store_compile;

// A bundle owns the validated component and an image of each nested
// module, in section order. Never publish a partially compiled bundle.
fn compile_artifact(raw: const u8[:], fuel: bool, out: u8[>..]&, error: u8[>..]&) -> bool {
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile { fuel: fuel, .. },version);
    if !is_component_binary(raw) {
        var elf: u8[>..] = [];
        if !waot::store_compile(raw,fuel,elf,error) { return false; }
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
        if !waot::store_compile(source,fuel,elf,error) { return false; }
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
    waot::goose_fingerprint(fuel,fingerprint);
    if !waot::write_bundle(out,raw,data,images,version,fingerprint) {
        error.append("component bundle exceeds size limit");
        return false;
    }
    return true;
}
