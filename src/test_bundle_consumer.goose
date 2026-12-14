// Separate executable for multi-module precompile_cwasm.rs cases.
// Only pass pristine artifacts produced in the test's private directory.
import std;
import binary;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import aot.serialized;
import component.reader;
import component.instance;
import component.sections;
import component.resource;
import component.error;
import component.linker;
import component.canonical;
import component.native;
import wasi.store_component;

fn success(err: wcomp::ComponentError) {
    if err.kind != wcomp::ComponentErrorKind.None {
        write_stderr(err.message);
        exit(1);
    }
}

// Send the validated source and its native core envelopes to the test-only
// Rust receiver. No bundle header or producer identity crosses this pipe.
fn send_record(data: const u8[:]) {
    var size: u8[>..] = [];
    binary::write_u64le(size,data.len as u64);
    write_stdout(size);
    write_stdout(data);
}

fn extract(eng: const wrt::Engine&, raw: const u8[:]) {
    var component = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component,host: host,.. };
    var msg: u8[>..] = [];
    if !wwasi::load_trusted_component(eng,raw,wrt::ExecutionLimits {},false,plan,msg) {
        write_stderr(msg);
        exit(1);
    }
    send_record(component.bytes);
    for image in plan.native_images {
        var data: u8[>..] = [];
        if !waot::write_module_image(data,raw[image.start..image.start+image.length],plan.bundle_version,
            raw[image.identity..image.identity+32],image.isa) { exit(11); }
        send_record(data);
    }
}

fn main() {
    let argv = args();
    var raw: u8[>..] = [];
    let export_modules = argv.len == 4 && argv[3] == "--extract";
    if (argv.len != 3 && !export_modules) || argv[1] != "--allow-precompiled" || !read_file(argv[2],raw) { exit(2); }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    if export_modules { extract(eng,raw); return; }
    var meta = waot::ComponentBundle {};
    var bundle = wwasi::PrecompiledBundle { metadata: meta,.. };
    var msg: u8[>..] = [];
    let wrong = [waot::StoreProfile { fuel: true,.. },waot::StoreProfile { epoch: true,.. },
        waot::StoreProfile { spectre: true,.. },waot::StoreProfile { level: waot::OptLevel.None,.. }];
    for profile in wrong {
        if wwasi::deserialize_trusted_bundle(eng,raw,profile,bundle,msg) ||
            (find(msg,"compatibility hash") < 0 && find(msg,"fingerprint") < 0) { exit(5); }
        msg.clear();
    }
    if !wwasi::deserialize_trusted_bundle(eng,raw,waot::StoreProfile {},bundle,msg) {
        write_stderr(msg);
        exit(1);
    }
    raw[0] = 0; // the deserialized version must not borrow the caller's bytes
    var pool2 = wdec::Module {};
    var other = wrt::Engine { pool: pool2,.. };
    let _ = wrt::engine_init(other,wtype::config_all_phase3());
    var component = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component,host: host, .. };
    if wwasi::from_precompiled_bundle(other,bundle,plan,msg) || find(msg,"different Engine") < 0 { exit(6); }
    msg.clear();
    if wwasi::from_precompiled_bundle(eng,bundle,plan,msg,wcomp::ComponentLimits { max_component_bytes: 16,.. }) ||
        find(msg,"exceeds limit 16") < 0 { exit(7); }
    msg.clear();
    if !wwasi::from_precompiled_bundle(eng,bundle,plan,msg) { write_stderr(msg); exit(1); }
    if wwasi::from_precompiled_bundle(eng,bundle,plan,msg) || find(msg,"already used") < 0 { exit(8); }
    msg.clear();
    var encoded: u8[>..] = [];
    if wwasi::serialize_precompiled_component(other,plan,encoded,msg) { exit(9); }
    msg.clear();
    if !wwasi::serialize_precompiled_component(eng,plan,encoded,msg) || encoded != bundle.bytes { exit(10); }
    var copy = wcomp::Component {};
    var imports = wcomp::ComponentLinker {};
    var restored = wcomp::ComponentPre { component: copy,host: imports,.. };
    if !wwasi::load_trusted_component(other,encoded,wrt::ExecutionLimits {},false,restored,msg) {
        write_stderr(msg);
        exit(1);
    }
    var linker = wcomp::ComponentLinker {};
    success(wcomp::prelink_component(other,linker,restored));
    if restored.native_images.len == 4 { call(other,restored,"combine",[11],40); }
    else { call(other,restored,"fma",[6,7,10],52); }
    if plan.native_images.len != 2 && plan.native_images.len != 4 { exit(3); }
    success(wcomp::prelink_component(eng,linker,plan));
    if plan.native_images.len == 4 {
        // Match the Rust nested test's 24 inputs and fresh Stores. The
        // prepared plan is reused sequentially in this executable.
        for worker in 6 {
            for i in 4 {
                let x = (10*worker+i) as u64;
                call(eng,plan,"combine",[x],3*x+7);
            }
        }
    } else {
        call(eng,plan,"fma",[5,8,2],42);
        call(eng,plan,"fma",[3,9,15],42);
        call(eng,plan,"fma",[6,7,10],52);
        call(eng,plan,"fma",[0xfffffffd,4,20],8);
    }
    print("ok");
}

fn call(eng: wrt::Engine&, plan: const wcomp::ComponentPre&, name: const u8[:], args: const u64[:], expected: u64) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    success(wcomp::instantiate_prepared(eng,s,plan,inst) { event, params, out => wcomp::link_error("unexpected import") });
    var params: wcomp::ComponentVal[>..] = [];
    for x in args { params.push(wcomp::ComponentVal { ty: wcomp::S32,bits: x, .. }); }
    var result = wcomp::ComponentVal {};
    success(wcomp::call_interface(eng,s,inst,"",name,params,result) { event, p, out => wcomp::link_error("unexpected import") });
    if result.ty != wcomp::S32 || result.bits != expected { exit(4); }
    wcomp::release_native(inst);
}
