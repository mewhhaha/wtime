// Separate executable for multi-module precompile_cwasm.rs cases.
// Only pass pristine artifacts produced in the test's private directory.
import std;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.store;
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

fn main() {
    let argv = args();
    var raw: u8[>..] = [];
    if argv.len != 3 || argv[1] != "--allow-precompiled" || !read_file(argv[2],raw) { exit(2); }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var component = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component,host: host, .. };
    var msg: u8[>..] = [];
    if !wwasi::load_trusted_component(eng,raw,wrt::ExecutionLimits {},false,plan,msg) {
        write_stderr(msg);
        exit(1);
    }
    if plan.native_images.len != 2 && plan.native_images.len != 4 { exit(3); }
    var linker = wcomp::ComponentLinker {};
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
