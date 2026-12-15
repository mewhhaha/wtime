import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host;
import runtime.gc;

fn main() {
    let argv = args();
    var bytes: u8[>..] = [];
    assert(argv.len == 2 && read_file(argv[1],bytes));
    var pool = wdec::Module {};
    var engine = wrt::Engine { pool: pool, .. };
    let ready = wrt::engine_init(engine,wtype::config_default());
    assert(wtype::err_is_ok(ready));
    let module,compile_error = wrt::engine_compile_module(engine,bytes);
    assert(wtype::err_is_ok(compile_error));
    var store = wrt::Store {};
    wrt::store_init(store,engine);
    let instance,link_error = wrt::instantiate_module(engine,store,module);
    assert(wtype::err_is_ok(link_error));
    let run,found = wrt::store_instance_export(store,instance,"run");
    assert(found && run.kind == wtype::ExternalKind.Func);
    let suspended = wrt::invoke_func(engine,store,run.addr,[]);
    assert(suspended.kind == wrt::OutcomeKind.Suspended && suspended.results_len == 1);
    assert(store.last_results[suspended.results_start] == wtype::val_i32(7));

    // Retain the detached frames across collection with an explicit root.
    let value = wtype::val_ref(suspended.continuation);
    var root,err = wrt::root_value(store,value);
    assert(wtype::err_is_ok(err));
    wrt::release_published(store,[value]);
    let _,collected = wrt::store_collect(store);
    assert(wtype::err_is_ok(collected));

    let resume,ok = wrt::store_instance_export(store,instance,"resume");
    assert(ok && resume.kind == wtype::ExternalKind.Func);
    let result = wrt::invoke_func(engine,store,resume.addr,[value]);
    assert(result.kind == wrt::OutcomeKind.Returned && result.results_len == 1);
    assert(store.last_results[result.results_start] == wtype::val_i32(9));
    let released = wrt::release_root(store,root);
    assert(wtype::err_is_ok(released));
    let stats,last = wrt::store_collect(store);
    assert(wtype::err_is_ok(last) && stats.live == 0);
    print("suspended with 7; resumed with 9");
}
