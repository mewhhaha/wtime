// Test client for the full ABI 5 value buffers. The public C API has
// scalar values only. Keep the two-word vector layout private to tests.
import c_api.components;
import c_api.scalar;
import c_api.handles;
import c_api.native;
import c_api.errors;
import c_api.modules;
import c_api.instances;

export fn call_simd(s: u64, instance: u64, field: u64, signature: u64, np: u64, nr: u64,
    args: u64, results: u64) -> u64 {
    var name: u8[>..] = [];
    let err = wcapi::read_string(field,"export",name);
    if err != 0 { return err; }
    let slot = wcapi::load(instance+8);
    let ex = wcapi::lookup_export(wcapi::load(slot+wcapi::MODULE),name,true);
    if ex == 0 || wcapi::load(ex+32) != np || wcapi::load(ex+40) != nr {
        return wcapi::error("unexpected SIMD export");
    }
    var sig: u8[>..] = [];
    sig.resize((np+nr) as i64,0);
    wcapi::copy_in(ex+48+(name.len as u64),sig);
    var actual: u8[>..] = [];
    actual.resize(sig.len,0);
    wcapi::copy_in(signature,actual);
    for kind,i in sig {
        if kind != actual[i] { return wcapi::error("SIMD signature mismatch"); }
    }
    return wcapi::invoke(s,slot,wcapi::load(ex+16),wcapi::load(ex+24),args,results,false);
}

fn main() {}

export fn link_vectors(s: u64, mod: u64, err: u64, instance: u64, group: u64) -> u64 {
    var name: u8[>..] = [];
    let invalid = wcapi::read_string(group,"group",name);
    if invalid != 0 { return wcapi::propagate(err,invalid); }
    return wcapi::instantiate(s,mod,err,0,instance,name);
}
