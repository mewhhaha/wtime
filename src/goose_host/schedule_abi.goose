namespace wdebug;

import types.error;
import types.types;
import runtime.store;
import goose_host.history;

// The scheduling host implements a closed, opt-in subset of the Goose
// worker ABI. The ordinary worker resolver never calls this function.
// i = i32 (including a wasm32 address), l = i64, v = void.
fn scheduled_import(module: const u8[:], name: const u8[:]) -> Op, const u8[:], u8 {
    if module == "goose" {
        if name == "thread_spawn" { return Op.Spawn, "iiii", 'l'; }
        if name == "thread_wait" { return Op.Join, "lii", 'i'; }
        if name == "hardware_threads" { return Op.Hardware, "", 'l'; }
        if name == "qput" { return Op.Send, "iii", 'i'; }
        if name == "qget" { return Op.Receive, "iili", 'i'; }
        if name == "qpoll" { return Op.Poll, "ii", 'i'; }
        // Declared even if unused. Reject calls to this unsupported import.
        if name == "qlimit" { return Op.Disabled, "il", 'i'; }
    }
    if module == "env" {
        if name == "worker_load" { return Op.Load, "l", 'l'; }
        if name == "worker_store" { return Op.Store, "ll", 'v'; }
        if name == "worker_atomic_load" { return Op.AtomicLoad, "l", 'l'; }
        if name == "worker_cas" { return Op.Cas, "lll", 'l'; }
        if name == "worker_lock" { return Op.Lock, "l", 'v'; }
        if name == "worker_unlock" { return Op.Unlock, "l", 'v'; }
        if name == "worker_yield" { return Op.Yield, "", 'v'; }
    }
    return Op.Disabled, "", 0;
}

fn schedule_signature(eng: const wrt::Engine&, index: u32, args: const u8[:], result: u8) -> bool {
    let ty = wrt::eng_subtype(eng, 0, index);
    if ty.len1 != args.len || ty.len2 != (if result == 'v' { 0 } else { 1 }) { return false; }
    for c, i in args {
        let kind = if c == 'i' { wtype::ValKind.I32 } else { wtype::ValKind.I64 };
        if eng.pool.val_types[ty.start1 + i].kind != kind { return false; }
    }
    if result == 'v' { return true; }
    let kind = if result == 'i' { wtype::ValKind.I32 } else { wtype::ValKind.I64 };
    return eng.pool.val_types[ty.start2].kind == kind;
}
