import std;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host;

fn main() {
    var config = wtype::config_default();
    config.limits.has_fuel = true;
    config.limits.fuel = 10000;
    config.limits.max_memory_bytes = 16*1024*1024;
    var pool = wdec::Module {};
    var engine = wrt::Engine { pool: pool, .. };
    let ready = wrt::engine_init(engine,config);
    assert(wtype::err_is_ok(ready));
    var store = wrt::Store {};
    wrt::store_init(store,engine);

    let i = wtype::vt_i32();
    let add,err = wrt::store_create_host_func(engine,store,0,0,[i,i],[i]);
    assert(wtype::err_is_ok(err));
    wrt::store_define_link(store,"host","add",wrt::ExternVal { addr: add, .. });
    let args = [wtype::val_i32(20),wtype::val_i32(22)];
    let result = wrt::invoke_func_with_host(engine,store,add,args) { kind,id =>
        assert(kind == 0 && id == 0);
        let b = wtype::val_as_u32(store.stack.pop());
        let a = wtype::val_as_u32(store.stack.pop());
        store.stack.push(wtype::val_u32(a+b));
        wtype::err_ok()
    };
    assert(result.kind == wrt::OutcomeKind.Returned && result.results_len == 1);
    let sum = wtype::val_as_u32(store.last_results[result.results_start]);
    assert(sum == 42);
    print("20 + 22 = ",sum);
}
