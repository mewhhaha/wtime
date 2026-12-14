namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.gc;
import runtime.exec;
import runtime.invoke;

// Caller-owned values can outlive subsequent calls without pinning a range
// in Store.last_results. Keep the published roots until release_outcome.
root struct OwnedOutcome {
    owner: u64 = 0,
    active: bool = false,
    kind: OutcomeKind = OutcomeKind.Returned,
    values: wtype::Value[>..] = [],
    exception: wtype::RefVal = wtype::RefVal {},
    tag: HostHandle = HostHandle {},
    continuation: wtype::RefVal = wtype::RefVal {},
}

fn release_outcome(s: Store&, result: OwnedOutcome&) -> wtype::Error {
    if result.owner == 0 || result.owner != s.store_id {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    release_published(s,result.values);
    if result.kind == OutcomeKind.Exception { release_published(s,[wtype::val_ref(result.exception)]); }
    if result.kind == OutcomeKind.Suspended { release_published(s,[wtype::val_ref(result.continuation)]); }
    result.values.clear();
    result.owner = 0;
    result.kind = OutcomeKind.Returned;
    result.exception = wtype::RefVal {};
    result.continuation = wtype::RefVal {};
    result.tag = HostHandle {};
    return wtype::err_ok();
}

fn invoke_into_with_host<H>(eng: Engine&, s: Store&, f: FuncHandle, args: const wtype::Value[:],
    result: OwnedOutcome&) -> wtype::Error {
    if result.owner != 0 { return wtype::err_new(wtype::ErrorKind.Host,"release previous outcome first"); }
    if result.active { return wtype::err_new(wtype::ErrorKind.Host,"outcome already in use"); }
    result.active = true;
    let base = s.last_results.len;
    let out = invoke_handle_with_outcome(eng,s,f,args,H);
    result.active = false;
    if out.kind == OutcomeKind.Error { return out.err; }
    result.owner = s.store_id;
    result.kind = out.kind;
    result.exception = out.exception;
    result.tag = out.tag;
    result.continuation = out.continuation;
    result.values.clear();
    if out.results_len > 0 {
        let end = out.results_start + out.results_len;
        result.values.append(s.last_results[out.results_start..end]);
        // A host can directly forward a suspension returned by a nested
        // call. That call still owns the original borrowed payload.
        let forwarded = out.kind == OutcomeKind.Suspended && s.funcs[f.addr].is_host;
        if !forwarded && out.results_start >= base && end == s.last_results.len {
            s.last_results.resize(out.results_start,wtype::Value {});
        }
    }
    return wtype::err_ok();
}

fn invoke_into(eng: Engine&, s: Store&, f: FuncHandle, args: const wtype::Value[:], result: OwnedOutcome&) -> wtype::Error {
    invoke_into_with_host(eng,s,f,args,result) { k,id =>
        let _ = k;
        let _ = id;
        host_error("unhandled host function")
    }
}
