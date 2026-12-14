namespace wcomp;

import std;
import types.error;
import runtime.digest;
import component.binary;
import component.reader;
import component.sections;
import aot.serialized;

// Component.sections is stored in depth-first order. The top-level
// core_modules list alone would omit modules inside nested components.
fn unpack_component(data: const u8[:], bundle: const waot::ComponentBundle&, component: Component&,
    error: u8[>..]&, limits: ComponentLimits = ComponentLimits {}) -> bool {
    if bundle.component_end < 96 || bundle.component_end > data.len { return false; }
    let raw = data[96..bundle.component_end];
    let e = decode_and_validate(raw,component,limits);
    if !wtype::err_is_ok(e) { wtype::format_error(error,e); return false; }
    var digest: u8[>..] = [];
    var n: i64 = 0;
    for sec in component.sections {
        if sec.id != 1 { continue; }
        if n >= bundle.entries.len {
            error.append("precompiled component bundle has fewer core modules than component binary");
            return false;
        }
        let start = bundle.entries[n].identity;
        digest.clear();
        wrt::sha256(raw[sec.span.start..sec.span.end],digest);
        if start < 0 || start > data.len-32 || digest != data[start..start+32] {
            error.append("precompiled component bundle core module SHA-256 mismatch against embedded Wasm binary");
            return false;
        }
        n += 1;
    }
    if n != bundle.entries.len {
        error.append("precompiled component bundle contains extra unused core modules");
        return false;
    }
    return true;
}
