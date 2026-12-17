namespace wwasi;

import os;
import std;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.workers;
import runtime.exec;
import runtime.budget;
import wasi.thread_ids;
import wasi.preview1;
import wasi.preview1_files;

struct Thread {
    tid: u32 = 0,
    arg: u32 = 0,
    parent: i64 = -1,
    live: bool = true,
    started: bool = false,
    memory: i64 = -1,
    fuel: u64 = 0,
    stack: wrt::ParkedStack = wrt::ParkedStack {},
}

root struct ThreadGroup {
    limit: u64 = 64,
    enabled: bool = false,
    active: u64 = 0,
    next_tid: u32 = 1,
    pending: i64 = -1,
    workers: Thread[>..] = [],
    frames: wrt::CallFrame[>..] = [],
    labels: wrt::LabelFrame[>..] = [],
}

// The command engine contains a single module. Link each imported shared
// memory once. Every child gets a fresh instance with these same imports.
fn link_threads(eng: wrt::Engine&, s: wrt::Store&, group: ThreadGroup&, explicit_limit: bool) -> wtype::Error {
    var spawn = false;
    for imp in eng.pool.imports {
        let ns = wdec::mod_slice(eng.pool, imp.module_span);
        let name = wdec::mod_slice(eng.pool, imp.name_span);
        if ns == "wasi" && name == "thread-spawn" { spawn = true; }
        if imp.kind == wdec::ImportKindTag.Memory && imp.mem_type.shared {
            let addr, err = wrt::mem_alloc(s, imp.mem_type);
            if !wtype::err_is_ok(err) { return err; }
            wrt::store_define_link(s, ns, name, wrt::ExternVal { wtype::ExternalKind.Memory, addr });
        }
    }
    if !spawn && !explicit_limit { return wtype::err_ok(); }
    for ex in eng.pool.exports {
        if wdec::mod_slice(eng.pool, ex.name) != "wasi_thread_start" { continue; }
        if ex.kind != wtype::ExternalKind.Func {
            return wtype::err_new(wtype::ErrorKind.Link,"export 'wasi_thread_start' must be a function");
        }
        let idx, ok = wdec::mod_func_type_idx(eng.pool,ex.index);
        if !ok { return wtype::err_new(wtype::ErrorKind.Link,"invalid thread entry"); }
        let ty = eng.pool.subtypes[idx];
        if ty.len1 != 2 || ty.len2 != 0 || eng.pool.val_types[ty.start1].kind != wtype::ValKind.I32 ||
            eng.pool.val_types[ty.start1+1].kind != wtype::ValKind.I32 {
            return wtype::err_new(wtype::ErrorKind.Link,"export 'wasi_thread_start' must have signature (i32, i32) -> ()");
        }
        group.enabled = true;
        let param: wtype::ValType[1] = [wtype::vt_i32()];
        return wrt::store_add_host_func(eng,s,"wasi","thread-spawn",wrt::HOST_WASI,WASI_THREAD_SPAWN,param,param);
    }
    if spawn { return wtype::err_new(wtype::ErrorKind.Link,"wasi-threads module does not export function 'wasi_thread_start'"); }
    return wtype::err_ok();
}

fn thread_dispatch(g: ThreadGroup&, s: wrt::Store&, files: Preview1Files&, kind: u32, op: u32) -> wtype::Error {
    if kind != wrt::HOST_WASI || op != WASI_THREAD_SPAWN {
        return wasi_dispatch_files(files,s,kind,op);
    }
    let arg = wtype::val_as_u32(s.stack.pop());
    if g.active >= g.limit || s.quantum == 0 {
        s.stack.push(wtype::val_u32(0xffffffff));
        return wtype::err_ok();
    }
    let id = choose_thread_id((g.next_tid as u64)-1,g.active,THREAD_ID_MAX) { candidate =>
        var found = false;
        for worker in g.workers {
            if worker.live && worker.tid == candidate { found = true; break; }
        }
        found
    };
    if id == 0 {
        s.stack.push(wtype::val_u32(0xffffffff));
        return wtype::err_ok();
    }
    var slot: i64 = 1;
    while slot < g.workers.len && g.workers[slot].live { slot += 1; }
    if slot == g.workers.len {
        g.workers.push(Thread {});
        s.waiters.push(wrt::AtomicWaiter {});
    }
    let saved = g.workers[slot].stack;
    g.workers[slot] = Thread { tid: id as u32, arg: arg, parent: s.scope, stack: saved, .. };
    s.waiters[slot] = wrt::AtomicWaiter {};
    s.stack.push(wtype::val_u32(id as u32));
    g.next_tid = if id == THREAD_ID_MAX { 1 } else { (id as u32)+1 };
    g.active += 1;
    // Finish child instantiation before letting the parent see its result.
    g.pending = slot;
    s.pause_after_host = true;
    return wtype::err_ok();
}

fn next_thread(g: ThreadGroup&, s: wrt::Store&) -> i64 {
    if g.pending >= 0 {
        let id = g.pending;
        g.pending = -1;
        return id;
    }
    while true {
        let now = clock_ns();
        var wake = s.epoch_deadline;
        if wake >= 0 && now >= wake { return -1; }
        for i in g.workers.len {
            let id = (s.scope+i+1) % g.workers.len;
            if !g.workers[id].live { continue; }
            let w = s.waiters[id];
            if !w.blocked { return id; }
            if w.deadline < 0 { continue; }
            if now >= w.deadline {
                s.waiters[id].blocked = false;
                s.waiters[id].result = 2;
                return id;
            }
            if wake < 0 || wake > w.deadline { wake = w.deadline; }
        }
        // All workers are in atomic.wait. Only a timeout can unblock one.
        if wake < 0 { sleep_ms(1000); }
        else { sleep_ms((wake-now-1)/1000000+1); }
    }
    return -1;
}

fn run_threads(eng: wrt::Engine&, s: wrt::Store&, mod_id: i64, g: ThreadGroup&, files: Preview1Files&) -> wtype::Error {
    let initial_fuel = s.budget.fuel;
    g.workers.push(Thread {});
    s.waiters.push(wrt::AtomicWaiter {});
    while g.workers[0].live || g.active > 0 {
        let id = next_thread(g,s);
        if id < 0 { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution interrupted"); }
        var out = wrt::RunOutcome {};
        if !g.workers[id].started {
            // Link against the main scope. Start sections run synchronously.
            s.scope = 0;
            s.quantum = 0;
            s.wasi_memory = -1;
            s.budget.fuel = initial_fuel;
            let inst, err = wrt::instantiate_module_with_host(eng,s,mod_id) { k, op => thread_dispatch(g,s,files,k,op) };
            s.scope = id;
            if !wtype::err_is_ok(err) {
                if id == 0 { return err; }
                let parent = g.workers[g.workers[id].parent].stack;
                s.parked_values[parent.value_start+parent.stack_len-1] = wtype::val_u32(0xffffffff);
                g.workers[id].live = false;
                g.active -= 1;
                continue;
            }
            let _ = wasi_attach_instance(s,inst);
            g.workers[id].started = true;
            g.workers[id].memory = s.wasi_memory;
            let fn_name = if id == 0 { "_start" } else { "wasi_thread_start" };
            let ext, found = wrt::store_instance_export(s,inst,fn_name);
            if !found || ext.kind != wtype::ExternalKind.Func {
                return wtype::err_new(wtype::ErrorKind.Host,"WASI module does not export function '_start'");
            }
            if id == 0 {
                let f = s.funcs[ext.addr];
                var arity = f.host_params_len+f.host_results_len;
                if !f.is_host {
                    let ty = wrt::eng_subtype(eng,f.mod_id,f.type_idx);
                    arity = ty.len1+ty.len2;
                }
                if arity != 0 { return wtype::err_new(wtype::ErrorKind.Host,"typed function arity mismatch"); }
            }
            var args: wtype::Value[>..] = [];
            if id != 0 {
                args.push(wtype::val_u32(g.workers[id].tid));
                args.push(wtype::val_u32(g.workers[id].arg));
            }
            if g.enabled { s.quantum = 2048; }
            out = wrt::invoke_func_with_host(eng,s,ext.addr,args) { k, op => thread_dispatch(g,s,files,k,op) };
        } else {
            s.scope = id;
            s.quantum = 2048;
            s.budget.fuel = g.workers[id].fuel;
            s.wasi_memory = g.workers[id].memory;
            wrt::restore_stack(s,g.workers[id].stack,g.frames,g.labels);
            out = wrt::run_active_frames(eng,s,0,0,0,0) { k, op => wrt::stack_result(thread_dispatch(g,s,files,k,op)) };
        }
        if s.wasi_exited { return wtype::err_ok(); }
        if out.kind == wrt::OutcomeKind.Error { return out.err; }
        if out.kind == wrt::OutcomeKind.Exception {
            return wtype::err_trap(wtype::TrapCode.Other,"uncaught wasm exception");
        }
        if out.kind == wrt::OutcomeKind.Suspended {
            return wtype::err_trap(wtype::TrapCode.Other,"unhandled exception");
        }
        if out.kind == wrt::OutcomeKind.Paused {
            g.workers[id].fuel = s.budget.fuel;
            wrt::park_stack(s,g.workers[id].stack,g.frames,g.labels);
        } else {
            g.workers[id].live = false;
            if id != 0 { g.active -= 1; }
        }
    }
    return wtype::err_ok();
}
