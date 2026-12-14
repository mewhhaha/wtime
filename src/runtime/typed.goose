namespace wrt;

import std;
import binary;
import types.error;
import types.types;
import runtime.engine;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.linker;

// A scalar occupies a single slot. Nested pairs flatten left to right,
// independent of grouping. Unit represents a zero-argument/result list.
struct Unit {}
struct Pair<A,B> { a: A, b: B }
struct V128 { lo: u64, hi: u64 }

struct TypedFunc<P,R> {
    func: FuncHandle = FuncHandle {},
}

struct TypedValues {
    slots: wtype::Value[..8] = [],
    cursor: i64 = 0,
    reading: bool = false,
    failed: bool = false,
}

fn typed_slot(v: TypedValues&, x: wtype::Value) -> wtype::Value {
    if v.reading {
        if v.cursor >= v.slots.len || v.slots[v.cursor].kind != x.kind {
            v.failed = true;
            return x;
        }
        v.cursor += 1;
        return v.slots[v.cursor-1];
    }
    if v.slots.len == 8 { v.failed = true; }
    else { v.slots.push(x); }
    return x;
}

// Mutable parameters require exact scalar types, even when Goose would
// otherwise widen a small integer. Reinterpret floats without arithmetic.
fn typed_fields(v: TypedValues&, x: Unit&) { let _ = v; let _ = x; }
fn typed_fields(v: TypedValues&, x: i32&) { x = wtype::val_as_i32(typed_slot(v,wtype::val_i32(x))); }
fn typed_fields(v: TypedValues&, x: u32&) { x = wtype::val_as_u32(typed_slot(v,wtype::val_u32(x))); }
fn typed_fields(v: TypedValues&, x: i64&) { x = wtype::val_as_i64(typed_slot(v,wtype::val_i64(x))); }
fn typed_fields(v: TypedValues&, x: u64&) { x = wtype::val_as_u64(typed_slot(v,wtype::val_u64(x))); }
fn typed_fields(v: TypedValues&, x: f32&) {
    let a = typed_slot(v,wtype::val_f32_bits(binary::bits_of_f32(x)));
    x = binary::f32_of_bits(wtype::val_as_f32_bits(a));
}
fn typed_fields(v: TypedValues&, x: f64&) {
    let a = typed_slot(v,wtype::val_f64_bits(binary::bits_of_f64(x)));
    x = binary::f64_of_bits(wtype::val_as_f64_bits(a));
}
fn typed_fields(v: TypedValues&, x: V128&) {
    let a = typed_slot(v,wtype::val_v128(x.lo,x.hi));
    x = V128 { a.lo,a.hi };
}
fn typed_fields<A,B>(v: TypedValues&, x: Pair<A,B>&) {
    typed_fields(v,x.a);
    typed_fields(v,x.b);
}

fn typed_values<T>(x: T) -> TypedValues {
    var values = TypedValues {};
    var copy = x;
    typed_fields(values,copy);
    return values;
}

fn typed_decode<T>(items: const wtype::Value[:]) -> T,wtype::Error {
    var out = default<T>();
    if items.len <= 8 {
        var values = TypedValues { reading: true, .. };
        values.slots.append(items);
        typed_fields(values,out);
        if !values.failed && values.cursor == items.len { return out,wtype::err_ok(); }
    }
    return default<T>(),wtype::err_new(wtype::ErrorKind.Host,"typed value mismatch");
}

fn typed_types<T>(out: wtype::ValType[..8]&) -> bool {
    let values = typed_values(default<T>());
    out.clear();
    if values.failed { return false; }
    for v in values.slots { out.push(wtype::ValType { kind: v.kind, .. }); }
    return true;
}

fn typed_matches(types: const wtype::ValType[:], actual: const wtype::ValType[:]) -> bool {
    if types.len != actual.len { return false; }
    for i in types.len { if types[i].kind != actual[i].kind { return false; } }
    return true;
}

fn typed_check(params: const wtype::ValType[:], results: const wtype::ValType[:],
    actual_params: const wtype::ValType[:], actual_results: const wtype::ValType[:]) -> wtype::Error {
    if typed_matches(params,actual_params) && typed_matches(results,actual_results) { return wtype::err_ok(); }
    var msg: u8[>..] = "typed function signature mismatch: expected (";
    fn names(list: const wtype::ValType[:]) {
        msg.push('[');
        for i in list.len {
            if i != 0 { msg.append(", "); }
            match list[i].kind {
                I32 => msg.append("I32"),
                I64 => msg.append("I64"),
                F32 => msg.append("F32"),
                F64 => msg.append("F64"),
                V128 => msg.append("V128"),
                Ref => msg.append("Ref"),
            }
        }
        msg.push(']');
    }
    names(params); msg.append(") -> "); names(results);
    msg.append(", got ("); names(actual_params); msg.append(") -> "); names(actual_results);
    return wtype::err_new(wtype::ErrorKind.Host,msg);
}

fn typed_func<P,R>(eng: const Engine&, s: const Store&, h: FuncHandle) -> TypedFunc<P,R>,wtype::Error {
    let empty = TypedFunc<P,R> {};
    if eng.engine_id != s.engine_id || !func_handle_valid(s,h) {
        return empty,wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    var params: wtype::ValType[..8] = [];
    var results: wtype::ValType[..8] = [];
    if !typed_types<P>(params) || !typed_types<R>(results) {
        return empty,wtype::err_new(wtype::ErrorKind.Host,"typed function arity exceeds eight");
    }
    let f = s.funcs[h.addr];
    var err = wtype::err_ok();
    if f.is_host {
        err = typed_check(params,results,s.host_val_types[f.host_params_start..f.host_params_start+f.host_params_len],
            s.host_val_types[f.host_results_start..f.host_results_start+f.host_results_len]);
    } else {
        let t = eng_subtype(eng,f.mod_id,f.type_idx);
        err = typed_check(params,results,eng.pool.val_types[t.start1..t.start1+t.len1],
            eng.pool.val_types[t.start2..t.start2+t.len2]);
    }
    if !wtype::err_is_ok(err) { return empty,err; }
    return TypedFunc<P,R> { h },err;
}

fn exported_typed_func<P,R>(eng: const Engine&, s: const Store&, inst: i64, name: const u8[:]) -> TypedFunc<P,R>,wtype::Error {
    let v,e = store_export_func(s,inst,name);
    if !wtype::err_is_ok(e) { return TypedFunc<P,R> {},e; }
    return typed_func<P,R>(eng,s,v);
}

fn typed_live<P,R>(s: const Store&, f: TypedFunc<P,R>) -> bool {
    return func_handle_valid(s,f.func);
}

fn typed_return<R>(s: Store&, out: RunOutcome) -> R,wtype::Error {
    if out.kind == OutcomeKind.Error { return default<R>(),out.err; }
    if out.kind == OutcomeKind.Exception {
        return default<R>(),wtype::err_new(wtype::ErrorKind.Host,
            "uncaught WebAssembly exception; use Store::invoke to inspect RunOutcome::Exception");
    }
    if out.kind == OutcomeKind.Suspended {
        return default<R>(),wtype::err_new(wtype::ErrorKind.Host,
            "unhandled WebAssembly suspension; use Store::invoke to inspect RunOutcome::Suspended");
    }
    if out.kind != OutcomeKind.Returned { return default<R>(),wtype::err_new(wtype::ErrorKind.Host,"execution paused"); }
    let end = out.results_start + out.results_len;
    let result,e = typed_decode<R>(s.last_results[out.results_start..end]);
    // The typed result owns its scalar bits. Keep earlier dynamic results
    // valid across typed calls, including any from reentrant callbacks.
    if end == s.last_results.len { s.last_results.resize(out.results_start,wtype::Value {}); }
    return result,e;
}

fn call_typed_with_host<P,R,H>(eng: Engine&, s: Store&, f: TypedFunc<P,R>, params: P) -> R,wtype::Error {
    let values = typed_values(params);
    if values.failed { return default<R>(),wtype::err_new(wtype::ErrorKind.Host,"typed function arity exceeds eight"); }
    let out = invoke_handle_with_outcome(eng,s,f.func,values.slots,H);
    return typed_return<R>(s,out);
}

fn call_typed<P,R>(eng: Engine&, s: Store&, f: TypedFunc<P,R>, params: P) -> R,wtype::Error {
    let values = typed_values(params);
    if values.failed { return default<R>(),wtype::err_new(wtype::ErrorKind.Host,"typed function arity exceeds eight"); }
    let out = invoke_handle(eng,s,f.func,values.slots);
    return typed_return<R>(s,out);
}

// Host callbacks in Goose are statically dispatched at the call site.
// Reserve a kind and use the function address as the dispatch id.
const TYPED_HOST: u32 = 0x54595045;

struct TypedHost<P,R> {
    fn_handle: TypedFunc<P,R> = TypedFunc<P,R> {},
    session: u64 = 0,
}

struct TypedReply<R> {
    result: R,
    err: wtype::Error = wtype::Error {},
}

fn typed_ok<R>(result: R) -> TypedReply<R> { TypedReply<R> { result: result, .. } }
fn typed_error<R>(err: wtype::Error) -> TypedReply<R> { TypedReply<R> { default<R>(),err } }

// The Store is a root owner. Both it and the data stay in their caller's
// variables. A fresh attachment cannot service an earlier session's hooks.
root struct TypedStore<T> {
    store: Store&,
    data: T&,
    session: u64 = 0,
}

fn attach_typed<T>(ctx: TypedStore<T>&) {
    ctx.session = next_runtime_id;
    next_runtime_id += 1;
}

fn detach_typed<T>(ctx: TypedStore<T>&) { ctx.session = 0; }

fn wrap_host_func<P,R>(eng: Engine&, s: Store&, session: u64 = 0) -> TypedHost<P,R>,wtype::Error {
    var params: wtype::ValType[..8] = [];
    var results: wtype::ValType[..8] = [];
    if !typed_types<P>(params) || !typed_types<R>(results) {
        return TypedHost<P,R> {},wtype::err_new(wtype::ErrorKind.Host,"typed function arity exceeds eight");
    }
    let id = s.funcs.len as u32;
    let addr,e = store_create_host_func(eng,s,TYPED_HOST,id,params,results);
    if !wtype::err_is_ok(e) { return TypedHost<P,R> {},e; }
    let f = TypedFunc<P,R> { func_handle(s,addr) };
    return TypedHost<P,R> { f,session },e;
}

fn register_typed_host_func<P,R>(eng: Engine&, s: Store&, module_name: const u8[:], name: const u8[:],
    session: u64 = 0) -> TypedHost<P,R>,wtype::Error {
    if eng.engine_id != s.engine_id { return TypedHost<P,R> {},wtype::err_new(wtype::ErrorKind.Link,"engine mismatch"); }
    let _,duplicate = store_lookup_link(s,module_name,name);
    if duplicate { return TypedHost<P,R> {},wtype::err_new(wtype::ErrorKind.Link,"duplicate definition"); }
    let host,e = wrap_host_func<P,R>(eng,s,session);
    if wtype::err_is_ok(e) {
        store_define_link(s,module_name,name,ExternVal { kind: wtype::ExternalKind.Func,addr: host.fn_handle.func.addr });
    }
    return host,e;
}

fn typed_dispatch<P,R,H>(s: Store&, host: TypedHost<P,R>, kind: u32, id: u32, session: u64) -> wtype::Error {
    let f = host.fn_handle;
    if !typed_live(s,f) || kind != TYPED_HOST || f.func.addr != id || host.session != session {
        return wtype::err_new(wtype::ErrorKind.Host,"invalid typed host binding");
    }
    let fi = s.funcs[id];
    let base = s.stack.len-fi.host_params_len;
    if !fi.is_host || fi.host_kind != kind || fi.host_id != id || base < 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"invalid typed host function");
    }
    let args,e = typed_decode<P>(s.stack[base..]);
    if !wtype::err_is_ok(e) { return e; }
    // Consume arguments before reentry. A nested call can grow the stack.
    s.stack.resize(base,wtype::Value {});
    let reply: TypedReply<R> = H(args);
    if !wtype::err_is_ok(reply.err) { return reply.err; }
    let results = typed_values(reply.result);
    if results.failed { return wtype::err_new(wtype::ErrorKind.Host,"typed function arity exceeds eight"); }
    s.stack.append(results.slots);
    return wtype::err_ok();
}

fn reply_typed<P,R,H>(s: Store&, host: TypedHost<P,R>, kind: u32, id: u32) -> wtype::Error {
    return typed_dispatch(s,host,kind,id,0,H);
}

fn reply_stateful<T,P,R,H>(ctx: TypedStore<T>&, host: TypedHost<P,R>, kind: u32, id: u32) -> wtype::Error {
    if ctx.session == 0 { return wtype::err_new(wtype::ErrorKind.Host,"typed host state detached"); }
    return typed_dispatch(ctx.store,host,kind,id,ctx.session,H);
}

// A call directly to a typed host never needs a specialized guest
// interpreter. Reuse the normal call boundary and publish its results.
fn call_typed_host<P,R,H>(eng: const Engine&, s: Store&, host: TypedHost<P,R>, params: P) -> R,wtype::Error {
    let f = host.fn_handle;
    if !typed_live(s,f) { return default<R>(),wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
    let values = typed_values(params);
    if values.failed { return default<R>(),wtype::err_new(wtype::ErrorKind.Host,"typed function arity exceeds eight"); }
    let status = invocation_check(eng,s,f.func.addr);
    if status.kind == OutcomeKind.Error { return default<R>(),status.err; }
    let fi = s.funcs[f.func.addr];
    if !fi.is_host { return default<R>(),wtype::err_new(wtype::ErrorKind.Host,"expected host function"); }
    let base = s.stack.len;
    s.stack.append(values.slots);
    let out = with_invocation_fuel(s) {
        invoke_host_body(eng,s,fi,base) { k,id => stack_result(reply_typed(s,host,k,id,H)) }
    };
    return typed_return<R>(s,out);
}

fn exported_typed_func<P,R>(eng: const Engine&, s: const Store&, inst: InstanceHandle, name: const u8[:]) -> TypedFunc<P,R>,wtype::Error {
    if !instance_valid(s,inst) { return TypedFunc<P,R> {},wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle"); }
    return exported_typed_func<P,R>(eng,s,inst.index,name);
}

fn register_typed_host_func<P,R>(l: Linker&, eng: Engine&, s: Store&, module_name: const u8[:], name: const u8[:],
    session: u64 = 0) -> TypedHost<P,R>,wtype::Error {
    if l.pool == 0 || l.pool != eng.module_pool_id || eng.engine_id != s.engine_id {
        return TypedHost<P,R> {},wtype::err_new(wtype::ErrorKind.Link,"engine mismatch");
    }
    let _,duplicate = linker_lookup(l,module_name,name);
    if duplicate { return TypedHost<P,R> {},wtype::err_new(wtype::ErrorKind.Link,"duplicate definition"); }
    let host,e = wrap_host_func<P,R>(eng,s,session);
    if !wtype::err_is_ok(e) { return host,e; }
    return host,linker_define(l,module_name,name,host.fn_handle.func);
}
