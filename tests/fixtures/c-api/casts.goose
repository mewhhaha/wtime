// Test-only client of the native Store. The public C API only accepts
// scalars. Keep opaque handles and object addresses inside the instance.
import c_api.components;
import c_api.scalar;
import c_api.handles;
import c_api.native;
import c_api.errors;
import c_api.modules;
import c_api.instances;
import wasi.store_machine;

let HOST_TAG: u64 = 0x5754455800000002;

// Adapt a WAST ref.host argument to the ABI 5 internal reference format.
fn box_host(frame: u64, word: u64) -> u64 {
    let addr = wcapi::load(frame);
    if addr+16 > wcapi::load(frame+8) { return 0; }
    wcapi::save(frame,addr+16);
    wcapi::save(addr,4);
    wcapi::save(addr+8,word);
    return addr;
}

// The locked cases take up to two scalars, or one reference. Return the
// observed kind and host identity so the driver can compare them to WAST.
export fn call_ref(s: u64, instance: u64, field: u64, kind: u64, a: u64, b: u64,
    result: u64) -> u64 {
    var name: u8[>..] = [];
    let err = wcapi::read_string(field,"export",name);
    if err != 0 { return err; }
    let slot = wcapi::load(instance+8);
    let frame = wcapi::load(slot+wcapi::FRAME);
    let ex = wcapi::lookup_export(wcapi::load(slot+wcapi::MODULE),name,true);
    if ex == 0 || wcapi::load(ex+32) > 2 || wcapi::load(ex+40) > 1 {
        return wcapi::error("unexpected reference export");
    }
    var word = a;
    if kind == 1 || kind == 2 {
        word = HOST_TAG|(a<<3);
        if kind == 2 {
            word = box_host(frame,word);
            if word == 0 { return wcapi::error("failed to box host value"); }
        }
    }
    var data: u8[24] = [0;24];
    wwasi::put64(data,0,word);
    wwasi::put64(data,8,b);
    let base = wcapi::address(data);
    let trap = wcapi::invoke(s,slot,wcapi::load(ex+16),wcapi::load(ex+24),base,base+16,false);
    if trap != 0 || wcapi::load(ex+40) == 0 { return trap; }

    let value = wcapi::load(base+16);
    if value == 0 { return 0; }
    if (value&0xffffffff00000007) == HOST_TAG {
        wcapi::save(result,1);
        wcapi::save(result+8,(value&0xffffffff)>>3);
    } else if (value&1) != 0 {
        wcapi::save(result,if value>>32 == 0x57544933 { 3 } else { 4 });
    } else {
        if (value&7) != 0 || value < wcapi::load(frame+8)-(wwasi::GC_HEAP_BYTES as u64) || value >= wcapi::load(frame) {
            return wcapi::error("invalid managed result");
        }
        let tag = wcapi::load(value)&6;
        if tag == 4 {
            let host = wcapi::load(value+8);
            if (host&0xffffffff00000007) != HOST_TAG { return wcapi::error("invalid host handle"); }
            wcapi::save(result,2);
            wcapi::save(result+8,(host&0xffffffff)>>3);
        } else if tag == 0 || tag == 2 {
            wcapi::save(result,if tag == 0 { 5 } else { 6 });
        } else { return wcapi::error("unknown managed result"); }
    }
    return 0;
}

fn main() {}

// The C linker only exposes scalar callbacks. Exercise the Goose
// instance-to-instance import path without adding a public C symbol.
export fn link_instance(s: u64, mod: u64, err: u64, instance: u64, group: u64) -> u64 {
    var name: u8[>..] = [];
    let invalid = wcapi::read_string(group,"group",name);
    if invalid != 0 { return wcapi::propagate(err,invalid); }
    return wcapi::instantiate(s,mod,err,0,instance,name);
}
