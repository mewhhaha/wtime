namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.gc;
import runtime.exec;
import runtime.invoke;
import runtime.backtrace;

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
    frames: wtype::BacktraceFrame[>..] = [],
    names: u8[>..] = [],
}

// A trapped call needs no release. The diagnostic borrows this outcome
// until reuse, independently of the Store and the Engine's module pool.
fn own_trap(eng: const Engine&, s: const Store&, err: wtype::Error,
        frames: wtype::BacktraceFrame[>..]&, names: u8[>..]&) -> wtype::Error {
    var trace: wtype::BacktraceFrame[>..] = [];
    trace.append(err.frames);
    append_backtrace(eng,s,trace);
    // A reentrant host can still hold slices into both buffers. Retain
    // their high water marks and expose only this call's active prefix.
    var size: i64 = 0;
    for frame in trace { size += frame.module_name.len + frame.func_name.len; }
    while names.len < size { names.push(0); }
    var start: i64 = 0;
    for i in trace.len {
        if i == frames.len { frames.push(trace[i]); } else { frames[i] = trace[i]; }
        let mid = start + frames[i].module_name.len;
        let end = mid + frames[i].func_name.len;
        names[start..mid].move_from(frames[i].module_name);
        names[mid..end].move_from(frames[i].func_name);
        frames[i].module_name = names[start..mid];
        frames[i].func_name = names[mid..end];
        start = end;
    }
    var saved = wtype::err_with_backtrace(err,frames[..trace.len]);
    // A host forwarding this error already has the inner frames.
    saved.trace_token = 0;
    return saved;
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
    if out.kind == OutcomeKind.Error {
        if out.err.kind == wtype::ErrorKind.Trap { return own_trap(eng,s,out.err,result.frames,result.names); }
        return out.err;
    }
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
