//! End-to-end native AOT tests for Component Model Async (`0.3` preview) canonical built-ins
//! (`future.*`, `stream.*`, `waitable-set.*`, `waitable.join`, `error-context.*`,
//! `backpressure.{inc,dec}`, `task.return`, `task.cancel`, `context.{get,set}`, `thread.yield`,
//! async `canon lift` with/without callback, async `canon lower`) and real-crate `wtime-bindgen`
//! compilation & execution against `wtime-component-host`.

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, ComponentFuncType, ComponentVal, NativeComponent,
    NativeComponentLinker, NativeResourceDestructor, ResourceHandle, ValType,
};

fn push_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn push_i32(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    push_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn encode_vec(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, items.len() as u32);
    for it in items {
        out.extend_from_slice(it);
    }
    out
}

/// Simple future that yields `remaining` times (`Poll::Pending` with self-wake) before completing.
struct YieldTimes {
    remaining: usize,
    counter: Option<Arc<AtomicUsize>>,
}

impl Future for YieldTimes {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.remaining == 0 {
            Poll::Ready(())
        } else {
            self.remaining -= 1;
            if let Some(c) = &self.counter {
                c.fetch_add(1, Ordering::SeqCst);
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

fn build_async_03_test_component() -> Vec<u8> {
    // Core module 0: memory + bump-pointer realloc
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut mem_mod,
        1,
        &encode_vec(&[vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f]]),
    );
    push_section(&mut mem_mod, 3, &encode_vec(&[vec![0]]));
    push_section(&mut mem_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut g0 = vec![0x7f, 0x01, 0x41];
    g0.extend_from_slice(&[0x80, 0x20, 0x0b]); // 4096
    push_section(&mut mem_mod, 6, &encode_vec(&[g0]));
    let mut mem_exps = Vec::new();
    for (n, k, i) in [("memory", 0x02u8, 0u32), ("realloc", 0x00, 0)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(k);
        push_u32(&mut e, i);
        mem_exps.push(e);
    }
    push_section(&mut mem_mod, 7, &encode_vec(&mem_exps));
    let mut realloc_body = vec![
        1, 1, 0x7f, 0x23, 0x00, 0x22, 0x04, 0x20, 0x03, 0x6a, 0x41, 0x07, 0x6a, 0x41, 0x78, 0x71,
        0x24, 0x00, 0x20, 0x04, 0x0b,
    ];
    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, realloc_body.len() as u32);
    code.append(&mut realloc_body);
    push_section(&mut mem_mod, 10, &code);

    // Core module 1: imports memory + all 20 async built-ins and exercises every one.
    let mut main_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let types = encode_vec(&[
        vec![0x60, 0, 1, 0x7e],                   // 0: () -> i64
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 1: (i32, i32) -> i32
        vec![0x60, 1, 0x7f, 0],                   // 2: (i32) -> ()
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 3: (i32, i32, i32) -> i32
        vec![0x60, 0, 1, 0x7f],                   // 4: () -> i32
        vec![0x60, 2, 0x7f, 0x7f, 0],             // 5: (i32, i32) -> ()
        vec![0x60, 0, 0],                         // 6: () -> ()
    ]);
    push_section(&mut main_mod, 1, &types);

    let mut imports = Vec::new();
    let mut mem_imp = Vec::new();
    push_str(&mut mem_imp, "env");
    push_str(&mut mem_imp, "memory");
    mem_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imports.push(mem_imp);

    let imp_specs: &[(&str, u32)] = &[
        ("future_new", 0),
        ("future_write", 1),
        ("future_read", 1),
        ("future_drop_r", 2),
        ("future_drop_w", 2),
        ("stream_new", 0),
        ("stream_write", 3),
        ("stream_read", 3),
        ("stream_drop_r", 2),
        ("stream_drop_w", 2),
        ("wset_new", 4),
        ("wjoin", 5),
        ("wpoll", 1),
        ("wset_drop", 2),
        ("err_new", 1),
        ("err_msg", 5),
        ("err_drop", 2),
        ("backpressure_inc", 6),
        ("task_return", 2),
        ("host_add_async", 3),
    ];
    for &(name, tidx) in imp_specs {
        let mut entry = Vec::new();
        push_str(&mut entry, "env");
        push_str(&mut entry, name);
        entry.push(0x00);
        push_u32(&mut entry, tidx);
        imports.push(entry);
    }
    push_section(&mut main_mod, 2, &encode_vec(&imports));
    push_section(&mut main_mod, 3, &encode_vec(&[vec![2]])); // func 20 = run_async

    let mut exp = Vec::new();
    push_str(&mut exp, "run_async");
    exp.push(0x00);
    push_u32(&mut exp, 20);
    push_section(&mut main_mod, 7, &encode_vec(&[exp]));

    let mut b = Vec::new();
    b.extend_from_slice(&[2, 1, 0x7e, 5, 0x7f]);
    b.extend_from_slice(&[0x10, 17]); // backpressure.inc()
    // Future write (x + 10) -> read -> sum
    b.extend_from_slice(&[
        0x10, 0, 0x22, 1, 0xa7, 0x21, 2, 0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3, 0x41, 0, 0x20, 0,
        0x41, 10, 0x6a, 0x36, 2, 0, 0x20, 3, 0x41, 0, 0x10, 1, 0x1a, 0x20, 2, 0x41, 16, 0x10, 2,
        0x1a, 0x20, 2, 0x10, 3, 0x20, 3, 0x10, 4, 0x41, 16, 0x28, 2, 0, 0x21, 6,
    ]);
    // Stream write [3, 4] -> read 2 -> sum += 7
    b.extend_from_slice(&[
        0x10, 5, 0x22, 1, 0xa7, 0x21, 2, 0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3, 0x41, 32, 0x41, 3,
        0x36, 2, 0, 0x41, 36, 0x41, 4, 0x36, 2, 0, 0x20, 3, 0x41, 32, 0x41, 2, 0x10, 6, 0x1a, 0x20,
        2, 0x41, 48, 0x41, 2, 0x10, 7, 0x1a, 0x20, 2, 0x10, 8, 0x20, 3, 0x10, 9, 0x20, 6, 0x41, 48,
        0x28, 2, 0, 0x6a, 0x41, 52, 0x28, 2, 0, 0x6a, 0x21, 6,
    ]);
    // Waitable-set: join future reader, block read, drop writable -> poll yields FutureRead (4)
    b.extend_from_slice(&[
        0x10, 10, 0x21, 4, 0x10, 0, 0x22, 1, 0xa7, 0x21, 2, 0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3,
        0x20, 2, 0x20, 4, 0x10, 11, 0x20, 2, 0x41, 0xc0, 0x00, 0x10, 2, 0x1a, 0x20, 3, 0x10, 4,
        0x20, 4, 0x41, 0xd0, 0x00, 0x10, 12, 0x20, 6, 0x6a, 0x21, 6, 0x20, 2, 0x41, 0, 0x10, 11,
        0x20, 2, 0x10, 3, 0x20, 4, 0x10, 13,
    ]);
    // Error-context("ok!") -> debug-message len (3) -> drop
    b.extend_from_slice(&[
        0x41, 0xe4, 0x00, 0x41, 0xef, 0x00, 0x3a, 0, 0, 0x41, 0xe5, 0x00, 0x41, 0xeb, 0x00, 0x3a,
        0, 0, 0x41, 0xe6, 0x00, 0x41, b'!', 0x3a, 0, 0, 0x41, 0xe4, 0x00, 0x41, 3, 0x10, 14, 0x21,
        5, 0x20, 5, 0x41, 0x80, 0x01, 0x10, 15, 0x20, 6, 0x41, 0x84, 0x01, 0x28, 2, 0, 0x6a, 0x21,
        6, 0x20, 5, 0x10, 16,
    ]);
    // Async canon lower call to host-add(x, 5) -> sum += x + 5
    b.extend_from_slice(&[
        0x20, 0, 0x41, 5, 0x41, 0xa0, 0x01, 0x10, 19, 0x1a, 0x20, 6, 0x41, 0xa0, 0x01, 0x28, 2, 0,
        0x6a, 0x21, 6,
    ]);
    // task.return(sum)
    b.extend_from_slice(&[0x20, 6, 0x10, 18, 0x0b]);

    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, b.len() as u32);
    code.append(&mut b);
    push_section(&mut main_mod, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &main_mod);
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));

    let mut alias_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut alias_mem, "memory");
    let mut alias_realloc = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut alias_realloc, "realloc");
    push_section(&mut comp, 6, &encode_vec(&[alias_mem, alias_realloc]));

    // Both host-add and run-async use `0x43` (async func type) per upstream Component Model spec.
    let mut host_fn_ty = vec![0x43, 2];
    push_str(&mut host_fn_ty, "a");
    host_fn_ty.push(0x79);
    push_str(&mut host_fn_ty, "b");
    host_fn_ty.push(0x79);
    host_fn_ty.extend_from_slice(&[0x00, 0x79]);

    let mut guest_fn_ty = vec![0x43, 1];
    push_str(&mut guest_fn_ty, "x");
    guest_fn_ty.push(0x79);
    guest_fn_ty.extend_from_slice(&[0x00, 0x79]);

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            vec![0x65, 0x01, 0x79], // 0: future<u32>
            vec![0x66, 0x01, 0x79], // 1: stream<u32>
            host_fn_ty,             // 2: async func(a: u32, b: u32) -> u32
            guest_fn_ty,            // 3: async func(x: u32) -> u32
        ]),
    );

    let mut imp = vec![0x00];
    push_str(&mut imp, "host-add");
    imp.extend_from_slice(&[0x01, 0x02]);
    push_section(&mut comp, 10, &encode_vec(&[imp]));

    // Exact upstream Component Model Async 0.3 canonical opcodes & immediates.
    let canons = encode_vec(&[
        vec![0x15, 0x00],                               // 1: future.new
        vec![0x17, 0x00, 0x01, 0x03, 0x00],             // 2: future.write
        vec![0x16, 0x00, 0x01, 0x03, 0x00],             // 3: future.read
        vec![0x1a, 0x00],                               // 4: future.drop-readable
        vec![0x1b, 0x00],                               // 5: future.drop-writable
        vec![0x0e, 0x01],                               // 6: stream.new
        vec![0x10, 0x01, 0x01, 0x03, 0x00],             // 7: stream.write
        vec![0x0f, 0x01, 0x01, 0x03, 0x00],             // 8: stream.read
        vec![0x13, 0x01],                               // 9: stream.drop-readable
        vec![0x14, 0x01],                               // 10: stream.drop-writable
        vec![0x1f],                                     // 11: waitable-set.new
        vec![0x23],                                     // 12: waitable.join
        vec![0x21, 0x00, 0x00],                         // 13: waitable-set.poll (mem 0)
        vec![0x22],                                     // 14: waitable-set.drop
        vec![0x1c, 0x02, 0x00, 0x03, 0x00],             // 15: error-context.new
        vec![0x1d, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00], // 16: error-context.debug-message
        vec![0x1e],                                     // 17: error-context.drop
        vec![0x24],                                     // 18: backpressure.inc
        vec![0x09, 0x00, 0x79, 0x00],                   // 19: task.return u32
        vec![0x01, 0x00, 0x00, 0x02, 0x03, 0x00, 0x06], // 20: lower func 0 (mem 0, async)
    ]);
    push_section(&mut comp, 8, &canons);

    let mut bag_items = Vec::new();
    let mut mem_item = Vec::new();
    push_str(&mut mem_item, "memory");
    mem_item.extend_from_slice(&[0x02, 0x00]);
    bag_items.push(mem_item);

    let env_names = [
        "future_new",
        "future_write",
        "future_read",
        "future_drop_r",
        "future_drop_w",
        "stream_new",
        "stream_write",
        "stream_read",
        "stream_drop_r",
        "stream_drop_w",
        "wset_new",
        "wjoin",
        "wpoll",
        "wset_drop",
        "err_new",
        "err_msg",
        "err_drop",
        "backpressure_inc",
        "task_return",
        "host_add_async",
    ];
    for (i, name) in env_names.iter().enumerate() {
        let mut item = Vec::new();
        push_str(&mut item, name);
        item.push(0x00);
        push_u32(&mut item, (i + 1) as u32);
        bag_items.push(item);
    }
    let mut ci_from_exports = vec![0x01];
    ci_from_exports.extend_from_slice(&encode_vec(&bag_items));

    let mut ci_main = vec![0x00, 0x01, 0x01];
    push_str(&mut ci_main, "env");
    ci_main.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci_from_exports, ci_main]));

    let mut alias_run = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut alias_run, "run_async");
    push_section(&mut comp, 6, &encode_vec(&[alias_run]));

    // Lift core func 21 with [memory 0, async] as type 3 -> component func 1
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 21, 0x02, 0x03, 0x00, 0x06, 0x03]]),
    );

    let mut comp_exp = vec![0x00];
    push_str(&mut comp_exp, "run-async");
    comp_exp.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[comp_exp]));
    comp
}

#[test]
fn native_aot_executes_all_component_model_async_03_builtins_sync_and_fiber_async() {
    let comp_bytes = build_async_03_test_component();
    let engine = Engine::new(&Config::new()).expect("engine");
    let comp = NativeComponent::from_binary(&engine, &comp_bytes).expect("compile component");
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    linker
        .func(
            "host-add",
            ComponentFuncType::new_async(
                vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
                Some(ValType::U32),
            ),
            |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!()
                };
                Ok(Some(ComponentVal::U32(a + b)))
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker
        .instantiate(&mut store, &comp)
        .expect("instantiate native async 0.3 component");

    // Verify synchronous invocation via `inst.call`.
    let out_sync = inst
        .call(&mut store, "run-async", &[ComponentVal::U32(20)])
        .expect("sync call of async 0.3 lift");
    // Expected: future(30) + stream(7) + poll_event(FutureRead=4) + err_msg_len(3) + host_add(25) = 69
    assert_eq!(out_sync, Some(ComponentVal::U32(69)));
    assert!(inst.async_state().lock().unwrap().backpressure());
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
    assert_eq!(inst.async_state().lock().unwrap().buffered_items(), 0);

    // Verify fiber-backed asynchronous invocation via `AsyncComponentRuntime::block_on(inst.call_async)`.
    let rt = AsyncComponentRuntime::new();
    let out_async = rt
        .block_on(inst.call_async(&mut store, "run-async", &[ComponentVal::U32(50)]))
        .expect("fiber async call of async 0.3 lift");
    // Expected: future(60) + stream(7) + poll_event(4) + err_msg_len(3) + host_add(55) = 129
    assert_eq!(out_async, Some(ComponentVal::U32(129)));
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
    assert_eq!(inst.async_state().lock().unwrap().buffered_items(), 0);
}

#[test]
fn native_aot_async_lift_callback_loop_polls_waitable_set_and_returns() {
    // Component exporting a stackless callback-driven async function:
    // - `start(x: i32) -> i32`: stores x in global, creates future<u32> + waitable-set, joins
    //   reader, starts blocked read, drops writable (producing FutureRead event), returns
    //   `WAIT(set) = (set << 4) | 2`.
    // - `cb(ev_code: i32, waitable: i32, _payload: i32) -> i32`: detaches & drops reader + set,
    //   calls `task.return(global_x + ev_code)`, returns `EXIT = 0`.
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let types = encode_vec(&[
        vec![0x60, 0, 1, 0x7e],                   // 0: () -> i64 (future.new)
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 1: (i32, i32) -> i32 (future.read)
        vec![0x60, 1, 0x7f, 0],                   // 2: (i32) -> () (drop / task.return)
        vec![0x60, 0, 1, 0x7f],                   // 3: () -> i32 (wset.new)
        vec![0x60, 2, 0x7f, 0x7f, 0],             // 4: (i32, i32) -> () (wjoin)
        vec![0x60, 1, 0x7f, 1, 0x7f],             // 5: (i32) -> i32 (start)
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 6: (i32, i32, i32) -> i32 (cb)
    ]);
    push_section(&mut core, 1, &types);

    let imp_specs: &[(&str, u32)] = &[
        ("future_new", 0),    // 0
        ("future_read", 1),   // 1
        ("future_drop_r", 2), // 2
        ("future_drop_w", 2), // 3
        ("wset_new", 3),      // 4
        ("wjoin", 4),         // 5
        ("wset_drop", 2),     // 6
        ("task_return", 2),   // 7
    ];
    let mut imports = Vec::new();
    let mut mem_imp = Vec::new();
    push_str(&mut mem_imp, "env");
    push_str(&mut mem_imp, "memory");
    mem_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imports.push(mem_imp);
    for &(n, ti) in imp_specs {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, ti);
        imports.push(e);
    }
    push_section(&mut core, 2, &encode_vec(&imports));
    // func 8 = start, func 9 = cb
    push_section(&mut core, 3, &encode_vec(&[vec![5], vec![6]]));
    // globals: g0 = saved_x (mut i32), g1 = saved_set (mut i32)
    push_section(
        &mut core,
        6,
        &encode_vec(&[
            vec![0x7f, 0x01, 0x41, 0, 0x0b],
            vec![0x7f, 0x01, 0x41, 0, 0x0b],
        ]),
    );
    let mut exps = Vec::new();
    for (n, idx) in [("start", 8u32), ("cb", 9u32)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    // start(x: i32) -> i32:
    // locals: l1: i64 (pair), l2: i32 (r), l3: i32 (w), l4: i32 (set)
    let mut b_start = vec![2, 1, 0x7e, 3, 0x7f];
    b_start.extend_from_slice(&[
        0x20, 0, 0x24, 0, // global.set 0 = x
        0x10, 4, 0x22, 4, 0x24, 1, // set = wset_new(); global.set 1 = set
        0x10, 0, 0x22, 1, 0xa7, 0x21, 2, // r = low32(future_new())
        0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3, // w = hi32
        0x20, 2, 0x20, 4, 0x10, 5, // wjoin(r, set)
        0x20, 2, 0x41, 0, 0x10, 1, 0x1a, // drop(future_read(r, 0)) -> BLOCKED
        0x20, 3, 0x10, 3, // future_drop_w(w) -> fires FutureRead event on set
        0x20, 4, 0x41, 4, 0x74, 0x41, 2, 0x72, // (set << 4) | 2 = WAIT(set)
        0x0b,
    ]);

    // cb(ev_code: i32, waitable: i32, payload: i32) -> i32:
    let mut b_cb = vec![0];
    b_cb.extend_from_slice(&[
        0x20, 1, 0x41, 0, 0x10, 5, // wjoin(waitable, 0) detach
        0x20, 1, 0x10, 2, // future_drop_r(waitable)
        0x23, 1, 0x10, 6, // wset_drop(global.get 1)
        0x23, 0, 0x20, 0, 0x6a, 0x10, 7, // task_return(global.get 0 + ev_code)
        0x41, 0, // EXIT = 0
        0x0b,
    ]);

    let mut code_sec = Vec::new();
    push_u32(&mut code_sec, 2);
    push_u32(&mut code_sec, b_start.len() as u32);
    code_sec.append(&mut b_start);
    push_u32(&mut code_sec, b_cb.len() as u32);
    code_sec.append(&mut b_cb);
    push_section(&mut core, 10, &code_sec);

    // Core module 0: memory only
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut mem_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut mexp = Vec::new();
    push_str(&mut mexp, "memory");
    mexp.extend_from_slice(&[0x02, 0x00]);
    push_section(&mut mem_mod, 7, &encode_vec(&[mexp]));

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // mod 0
    push_section(&mut comp, 1, &core); // mod 1
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]])); // ci 0

    let mut alias_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut alias_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[alias_mem])); // mem 0

    let mut fn_ty = vec![0x43, 1];
    push_str(&mut fn_ty, "x");
    fn_ty.push(0x79);
    fn_ty.extend_from_slice(&[0x00, 0x79]);
    push_section(&mut comp, 7, &encode_vec(&[vec![0x65, 0x01, 0x79], fn_ty]));

    // Core funcs 0..=7 (exact upstream opcodes)
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x15, 0x00],                   // 0: future.new
            vec![0x16, 0x00, 0x01, 0x03, 0x00], // 1: future.read (mem 0)
            vec![0x1a, 0x00],                   // 2: future.drop-readable
            vec![0x1b, 0x00],                   // 3: future.drop-writable
            vec![0x1f],                         // 4: waitable-set.new
            vec![0x23],                         // 5: waitable.join
            vec![0x22],                         // 6: waitable-set.drop
            vec![0x09, 0x00, 0x79, 0x00],       // 7: task.return u32
        ]),
    );

    let mut bag = Vec::new();
    let mut mi = Vec::new();
    push_str(&mut mi, "memory");
    mi.extend_from_slice(&[0x02, 0x00]);
    bag.push(mi);
    for (i, &(n, _)) in imp_specs.iter().enumerate() {
        let mut it = Vec::new();
        push_str(&mut it, n);
        it.push(0x00);
        push_u32(&mut it, i as u32);
        bag.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    // Alias start -> core func 8, cb -> core func 9
    let mut a_start = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_start, "start");
    let mut a_cb = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_cb, "cb");
    push_section(&mut comp, 6, &encode_vec(&[a_start, a_cb]));

    // Lift core func 8 with [memory 0, async (0x06), callback 9 (0x07 0x09)] as type 1
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 8, 0x03, 0x03, 0x00, 0x06, 0x07, 9, 0x01]]),
    );

    let mut ce = vec![0x00];
    push_str(&mut ce, "run-cb");
    ce.extend_from_slice(&[0x01, 0x00, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[ce]));

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &comp).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    // Sync path: 100 + FutureRead(4) = 104
    let r1 = inst
        .call(&mut store, "run-cb", &[ComponentVal::U32(100)])
        .unwrap();
    assert_eq!(r1, Some(ComponentVal::U32(104)));
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);

    // Async fiber path: 200 + FutureRead(4) = 204
    let rt = AsyncComponentRuntime::new();
    let r2 = rt
        .block_on(inst.call_async(&mut store, "run-cb", &[ComponentVal::U32(200)]))
        .unwrap();
    assert_eq!(r2, Some(ComponentVal::U32(204)));
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
}

#[test]
fn wtime_bindgen_emits_typed_bindings_compatible_with_wtime_component_host_reexports() {
    let wit_src = r#"
        package demo:calc@0.5.0;

        interface host-ops {
            scale: func(v: s32) -> s32;
            fetch-async: async func(key: string) -> future<u32>;
        }

        world calculator {
            import host-ops;
            export add: func(a: s32, b: s32) -> s32;
            export greet: func(name: string) -> string;
            export compute-stream: async func(input: stream<u32>) -> u32;
        }
    "#;
    let code = wtime_bindgen::generate_bindings(wit_src, &wtime_bindgen::BindgenOptions::default())
        .expect("generate bindings for WASI 0.3 world");

    // Verify generated code references real top-level re-exports of `wtime_component_host`,
    // stores fallible `Option<TypedComponentFunc<...>>` handles for sync exports, and excludes
    // async exports (`compute-stream`) from pre-bound `TypedComponentFunc` fields.
    assert!(
        code.contains("Option<wtime_component_host::TypedComponentFunc<(i32, i32), i32>>"),
        "expected fallible TypedComponentFunc for add"
    );
    assert!(
        code.contains(
            "Option<wtime_component_host::TypedComponentFunc<::std::string::String, ::std::string::String>>"
        ),
        "expected fallible TypedComponentFunc for greet"
    );
    assert!(
        !code.contains("fn_compute_stream:"),
        "async export must not be pre-bound as a TypedComponentFunc"
    );
    assert!(code.contains("wtime_component_host::Store<T>"));
    assert!(code.contains("wtime_component_host::Result<"));
    assert!(code.contains("pub struct Calculator<T>"));
    assert!(code.contains("pub trait Host"));
    assert!(code.contains("pub fn add_to_linker"));
    assert!(code.contains("FutureHandle<u32>"));
    assert!(code.contains("StreamHandle<u32>"));
}

#[test]
fn remediation_native_canon_lower_async_with_func_async_and_is_async_linker_check() {
    let comp_bytes = build_async_03_test_component();
    let engine = Engine::new(&Config::new()).expect("engine");
    let comp = NativeComponent::from_binary(&engine, &comp_bytes).expect("compile component");

    // Finding #3: NativeComponentLinker MUST reject mismatched `is_async` (sync import provided
    // for an `async func` component import).
    let mut bad_linker = NativeComponentLinker::<()>::new(&engine);
    bad_linker
        .func(
            "host-add",
            ComponentFuncType::new(
                vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
                Some(ValType::U32),
            ),
            |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!()
                };
                Ok(Some(ComponentVal::U32(a + b)))
            },
        )
        .unwrap();
    let mut bad_store = Store::new(&engine, ());
    let Err(link_err) = bad_linker.instantiate(&mut bad_store, &comp) else {
        panic!("sync host func must be rejected for async component import");
    };
    assert!(
        link_err.to_string().contains("async"),
        "expected async mismatch error, got: {link_err}"
    );

    // Finding #6: Native `canon lower (async)` MUST execute `func_async` host callbacks cleanly on
    // a guest fiber, suspending cooperatively when the host future yields `Poll::Pending`!
    let yield_count = Arc::new(AtomicUsize::new(0));
    let yield_count_cb = Arc::clone(&yield_count);
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    linker
        .func_async(
            "host-add",
            ComponentFuncType::new_async(
                vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
                Some(ValType::U32),
            ),
            move |ctx, args| {
                let counter = Arc::clone(&yield_count_cb);
                Box::pin(async move {
                    YieldTimes {
                        remaining: 2,
                        counter: Some(counter),
                    }
                    .await;
                    let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                        unreachable!()
                    };
                    Ok((ctx, Some(ComponentVal::U32(a + b))))
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker
        .instantiate(&mut store, &comp)
        .expect("instantiate component with func_async host import");

    let rt = AsyncComponentRuntime::new();
    let out = rt
        .block_on(inst.call_async(&mut store, "run-async", &[ComponentVal::U32(30)]))
        .expect("canon lower async invoking func_async callback must succeed");
    // Expected: future(40) + stream(7) + poll_event(4) + err_msg_len(3) + host_add(35) = 89
    assert_eq!(out, Some(ComponentVal::U32(89)));
    assert_eq!(yield_count.load(Ordering::SeqCst), 2);
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
}

#[test]
fn remediation_native_waitable_set_wait_suspends_commits_blocked_read_and_traps_deadlock() {
    // Core module 0: memory (1 page)
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut mem_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut mexp = Vec::new();
    push_str(&mut mexp, "memory");
    mexp.extend_from_slice(&[0x02, 0x00]);
    push_section(&mut mem_mod, 7, &encode_vec(&[mexp]));

    // Core module 1: exports await_future(f), deadlock_wait(), poll_empty(ptr)
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let types = encode_vec(&[
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f], // 0: (i32, i32) -> i32
        vec![0x60, 1, 0x7f, 0],             // 1: (i32) -> ()
        vec![0x60, 0, 1, 0x7f],             // 2: () -> i32
        vec![0x60, 2, 0x7f, 0x7f, 0],       // 3: (i32, i32) -> ()
        vec![0x60, 0, 0],                   // 4: () -> ()
    ]);
    push_section(&mut core, 1, &types);

    let imp_specs: &[(&str, u32)] = &[
        ("future_read", 0),   // 0
        ("future_drop_r", 1), // 1
        ("wset_new", 2),      // 2
        ("wjoin", 3),         // 3
        ("wwait", 0),         // 4
        ("wpoll", 0),         // 5
        ("wset_drop", 1),     // 6
        ("task_return", 1),   // 7
    ];
    let mut imports = Vec::new();
    let mut mem_imp = Vec::new();
    push_str(&mut mem_imp, "env");
    push_str(&mut mem_imp, "memory");
    mem_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imports.push(mem_imp);
    for &(name, ti) in imp_specs {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ti);
        imports.push(e);
    }
    push_section(&mut core, 2, &encode_vec(&imports));
    // func 8 = await_future(i32)->(), func 9 = deadlock_wait()->(), func 10 = poll_empty(i32)->()
    push_section(&mut core, 3, &encode_vec(&[vec![1], vec![4], vec![1]]));

    let mut exps = Vec::new();
    for (name, idx) in [
        ("await_future", 8u32),
        ("deadlock_wait", 9u32),
        ("poll_empty", 10u32),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    // await_future(f: i32): joins f to waitable set, starts blocked future.read(f, 16), suspends
    // via waitable-set.wait(set, 32), then loads guest memory[16] (committed by runtime before
    // resuming!) and returns mem[16] + ev_code via task.return.
    let mut b_await = vec![1, 2, 0x7f]; // l1 = set, l2 = ev_code
    b_await.extend_from_slice(&[
        0x10, 2, 0x21, 1, // set = wset_new()
        0x20, 0, 0x20, 1, 0x10, 3, // wjoin(f, set)
        0x20, 0, 0x41, 16, 0x10, 0, 0x1a, // drop(future_read(f, 16)) -> BLOCKED
        0x20, 1, 0x41, 32, 0x10, 4, 0x21, 2, // ev_code = wwait(set, 32)
        0x20, 0, 0x41, 0, 0x10, 3, // wjoin(f, 0)
        0x20, 0, 0x10, 1, // future_drop_r(f)
        0x20, 1, 0x10, 6, // wset_drop(set)
        0x41, 16, 0x28, 2, 0, 0x20, 2, 0x6a, 0x10, 7, // task_return(mem[16] + ev_code)
        0x0b,
    ]);

    // deadlock_wait(): empty waitable set -> waitable-set.wait traps immediately on deadlock.
    let mut b_deadlock = vec![1, 1, 0x7f]; // l0 = set
    b_deadlock.extend_from_slice(&[
        0x10, 2, 0x21, 0, // set = wset_new()
        0x20, 0, 0x41, 32, 0x10, 4, 0x1a, // drop(wwait(set, 32)) -> deadlock trap
        0x41, 0, 0x10, 7, // task_return(0)
        0x0b,
    ]);

    // poll_empty(ptr: i32): writes non-zero sentinels at 16 and 20, polls empty set into `ptr`,
    // returns `ev | mem[16] | mem[20]` (must be 0 when ptr == 16; unaligned ptr traps upfront).
    let mut b_poll = vec![1, 2, 0x7f]; // l1 = set, l2 = ev
    b_poll.extend_from_slice(&[
        0x41, 16, 0x41, 42, 0x36, 2, 0, // mem[16] = 42
        0x41, 20, 0x41, 43, 0x36, 2, 0, // mem[20] = 43
        0x10, 2, 0x21, 1, // set = wset_new()
        0x20, 1, 0x20, 0, 0x10, 5, 0x21, 2, // ev = wpoll(set, ptr)
        0x20, 1, 0x10, 6, // wset_drop(set)
        0x20, 2, 0x41, 16, 0x28, 2, 0, 0x72, 0x41, 20, 0x28, 2, 0, 0x72, 0x10,
        7, // task_return(ev | mem[16] | mem[20])
        0x0b,
    ]);

    let mut code_sec = Vec::new();
    push_u32(&mut code_sec, 3);
    for body in [&b_await, &b_deadlock, &b_poll] {
        push_u32(&mut code_sec, body.len() as u32);
        code_sec.extend_from_slice(body);
    }
    push_section(&mut core, 10, &code_sec);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core);
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));

    let mut alias_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut alias_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[alias_mem]));

    let mut ty_await = vec![0x43, 1];
    push_str(&mut ty_await, "f");
    ty_await.push(0x00); // type 0 = future<u32>
    ty_await.extend_from_slice(&[0x00, 0x79]);

    let ty_deadlock = vec![0x43, 0, 0x00, 0x79];

    let mut ty_poll = vec![0x43, 1];
    push_str(&mut ty_poll, "ptr");
    ty_poll.push(0x79);
    ty_poll.extend_from_slice(&[0x00, 0x79]);

    push_section(
        &mut comp,
        7,
        &encode_vec(&[vec![0x65, 0x01, 0x79], ty_await, ty_deadlock, ty_poll]),
    );

    // Core funcs 0..=7
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x16, 0x00, 0x01, 0x03, 0x00], // 0: future.read (mem 0)
            vec![0x1a, 0x00],                   // 1: future.drop-readable
            vec![0x1f],                         // 2: waitable-set.new
            vec![0x23],                         // 3: waitable.join
            vec![0x20, 0x00, 0x00],             // 4: waitable-set.wait (mem 0)
            vec![0x21, 0x00, 0x00],             // 5: waitable-set.poll (mem 0)
            vec![0x22],                         // 6: waitable-set.drop
            vec![0x09, 0x00, 0x79, 0x00],       // 7: task.return u32
        ]),
    );

    let mut bag = Vec::new();
    let mut mi = Vec::new();
    push_str(&mut mi, "memory");
    mi.extend_from_slice(&[0x02, 0x00]);
    bag.push(mi);
    for (i, &(name, _)) in imp_specs.iter().enumerate() {
        let mut it = Vec::new();
        push_str(&mut it, name);
        it.push(0x00);
        push_u32(&mut it, i as u32);
        bag.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    // Alias core funcs 8, 9, 10
    let mut aliases = Vec::new();
    for name in ["await_future", "deadlock_wait", "poll_empty"] {
        let mut a = vec![0x00, 0x00, 0x01, 0x02];
        push_str(&mut a, name);
        aliases.push(a);
    }
    push_section(&mut comp, 6, &encode_vec(&aliases));

    // Lift core funcs 8, 9, 10 as component funcs 0, 1, 2
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 8, 0x02, 0x03, 0x00, 0x06, 0x01],
            vec![0x00, 0x00, 9, 0x02, 0x03, 0x00, 0x06, 0x02],
            vec![0x00, 0x00, 10, 0x02, 0x03, 0x00, 0x06, 0x03],
        ]),
    );

    let mut comp_exps = Vec::new();
    for (i, name) in ["await-future", "deadlock-wait", "poll-empty"]
        .iter()
        .enumerate()
    {
        let mut e = vec![0x00];
        push_str(&mut e, name);
        e.extend_from_slice(&[0x01, i as u8, 0x00]);
        comp_exps.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&comp_exps));

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &comp).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();
    let rt = AsyncComponentRuntime::new();

    // 1) Cooperative fiber suspension + blocked read payload commit + cross-boundary handle transfer:
    let (r_host, w_host) = inst
        .async_state()
        .lock()
        .unwrap()
        .future_new(Some(ValType::U32))
        .expect("allocate host future<u32>");
    let async_state_writer = Arc::clone(inst.async_state());

    let guest_fut = async {
        Some(
            inst.call_async(&mut store, "await-future", &[ComponentVal::Future(r_host)])
                .await,
        )
    };
    let writer_fut = async move {
        // Yield twice so the guest fiber definitely hits `waitable-set.wait` and suspends first.
        YieldTimes {
            remaining: 2,
            counter: None,
        }
        .await;
        let mut guard = async_state_writer.lock().unwrap();
        let _ = guard
            .future_write(w_host, Some(ComponentVal::U32(9876)))
            .expect("host future_write");
        guard
            .future_drop_writable(w_host)
            .expect("host future_drop_writable");
        None
    };

    let mut results = rt.run_concurrent(vec![Box::pin(guest_fut), Box::pin(writer_fut)]);
    let guest_out = results
        .remove(0)
        .expect("guest task produced result")
        .expect("waitable-set.wait must suspend cooperatively and commit blocked read payload");
    // Expected: committed payload (9876) + FutureRead event code (4) = 9880
    assert_eq!(guest_out, Some(ComponentVal::U32(9880)));
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);

    // 2) Genuine deadlock trap on empty waitable set (must NOT hang):
    let deadlock_err = rt
        .block_on(inst.call_async(&mut store, "deadlock-wait", &[]))
        .expect_err("waitable-set.wait on empty set must trap with deadlock");
    assert!(
        deadlock_err.to_string().contains("deadlock"),
        "expected deadlock error, got: {deadlock_err}"
    );

    // 3) Empty waitable-set.poll MUST zero-write (0, 0) to the 8-byte output buffer and validate
    // alignment upfront BEFORE returning None:
    let zero_out = inst
        .call(&mut store, "poll-empty", &[ComponentVal::U32(16)])
        .expect("empty poll at aligned ptr 16 must zero output buffer");
    assert_eq!(zero_out, Some(ComponentVal::U32(0)));

    let unaligned_err = inst
        .call(&mut store, "poll-empty", &[ComponentVal::U32(17)])
        .expect_err("empty poll with unaligned payload_ptr must trap upfront");
    assert!(
        unaligned_err.to_string().contains("align"),
        "expected alignment error, got: {unaligned_err}"
    );
}

#[test]
fn remediation_native_task_return_stack_rejects_missing_void_and_double_return() {
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut core,
        1,
        &encode_vec(&[vec![0x60, 1, 0x7f, 0], vec![0x60, 0, 0]]),
    );
    let mut imp = Vec::new();
    push_str(&mut imp, "env");
    push_str(&mut imp, "task_ret_u32");
    imp.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core, 2, &encode_vec(&[imp]));
    // func 1 = missing_void () -> (), func 2 = double_ret () -> ()
    push_section(&mut core, 3, &encode_vec(&[vec![1], vec![1]]));

    let mut exps = Vec::new();
    for (n, idx) in [("missing_void", 1u32), ("double_ret", 2u32)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    let b_missing = vec![0, 0x0b];
    let b_double = vec![0, 0x41, 1, 0x10, 0, 0x41, 2, 0x10, 0, 0x0b];
    let mut code_sec = Vec::new();
    push_u32(&mut code_sec, 2);
    for b in [&b_missing, &b_double] {
        push_u32(&mut code_sec, b.len() as u32);
        code_sec.extend_from_slice(b);
    }
    push_section(&mut core, 10, &code_sec);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core);
    // Component types: 0 = async func() (void), 1 = async func() -> u32
    push_section(
        &mut comp,
        7,
        &encode_vec(&[vec![0x43, 0, 0x01, 0x00], vec![0x43, 0, 0x00, 0x79]]),
    );
    // Core func 0: task.return u32
    push_section(&mut comp, 8, &encode_vec(&[vec![0x09, 0x00, 0x79, 0x00]]));
    let mut bag_item = Vec::new();
    push_str(&mut bag_item, "task_ret_u32");
    bag_item.extend_from_slice(&[0x00, 0x00]);
    let mut ci0 = vec![0x01];
    ci0.extend_from_slice(&encode_vec(&[bag_item]));
    let mut ci1 = vec![0x00, 0x00, 0x01];
    push_str(&mut ci1, "env");
    ci1.extend_from_slice(&[0x12, 0x00]);
    push_section(&mut comp, 2, &encode_vec(&[ci0, ci1]));

    let mut a0 = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a0, "missing_void");
    let mut a1 = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a1, "double_ret");
    push_section(&mut comp, 6, &encode_vec(&[a0, a1]));

    // Lift core funcs 1 & 2 with [async]
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 1, 0x01, 0x06, 0x00],
            vec![0x00, 0x00, 2, 0x01, 0x06, 0x01],
        ]),
    );

    let mut e0 = vec![0x00];
    push_str(&mut e0, "missing-void");
    e0.extend_from_slice(&[0x01, 0x00, 0x00]);
    let mut e1 = vec![0x00];
    push_str(&mut e1, "double-ret");
    e1.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[e0, e1]));

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &comp).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();
    let rt = AsyncComponentRuntime::new();

    for name in ["missing-void", "double-ret"] {
        assert!(
            inst.call(&mut store, name, &[]).is_err(),
            "{name} must trap under sync call"
        );
        assert!(
            rt.block_on(inst.call_async(&mut store, name, &[])).is_err(),
            "{name} must trap under call_async"
        );
    }
}

#[test]
fn remediation_native_may_leave_enforced_on_async_builtins() {
    // Core module whose `cabi_realloc` illegally invokes `backpressure.inc` while `may_leave == false`.
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut core,
        1,
        &encode_vec(&[
            vec![0x60, 0, 0],                               // 0: () -> ()
            vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 1: realloc
            vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],             // 2: echo(ptr, len) -> i32
        ]),
    );
    let mut imp = Vec::new();
    push_str(&mut imp, "env");
    push_str(&mut imp, "bp_inc");
    imp.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core, 2, &encode_vec(&[imp]));
    // func 1 = realloc, func 2 = echo
    push_section(&mut core, 3, &encode_vec(&[vec![1], vec![2]]));
    push_section(&mut core, 5, &encode_vec(&[vec![0x00, 0x01]]));

    let mut exps = Vec::new();
    for (n, k, idx) in [
        ("memory", 0x02u8, 0u32),
        ("realloc", 0x00, 1),
        ("echo", 0x00, 2),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(k);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    let b_realloc = vec![0, 0x10, 0, 0x41, 16, 0x0b]; // call bp_inc; return 16
    let b_echo = vec![0, 0x20, 1, 0x0b]; // return len
    let mut code_sec = Vec::new();
    push_u32(&mut code_sec, 2);
    for b in [&b_realloc, &b_echo] {
        push_u32(&mut code_sec, b.len() as u32);
        code_sec.extend_from_slice(b);
    }
    push_section(&mut core, 10, &code_sec);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core);
    // Core func 0 = backpressure.inc (0x24)
    push_section(&mut comp, 8, &encode_vec(&[vec![0x24]]));
    let mut bag_item = Vec::new();
    push_str(&mut bag_item, "bp_inc");
    bag_item.extend_from_slice(&[0x00, 0x00]);
    let mut ci0 = vec![0x01];
    ci0.extend_from_slice(&encode_vec(&[bag_item]));
    let mut ci1 = vec![0x00, 0x00, 0x01];
    push_str(&mut ci1, "env");
    ci1.extend_from_slice(&[0x12, 0x00]);
    push_section(&mut comp, 2, &encode_vec(&[ci0, ci1]));

    let mut a_mem = vec![0x00, 0x02, 0x01, 0x01];
    push_str(&mut a_mem, "memory");
    let mut a_realloc = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_realloc, "realloc");
    let mut a_echo = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_echo, "echo");
    push_section(&mut comp, 6, &encode_vec(&[a_mem, a_realloc, a_echo]));

    // Type 0: func(s: string) -> u32
    let mut fn_ty = vec![0x40, 1];
    push_str(&mut fn_ty, "s");
    fn_ty.push(0x73); // string
    fn_ty.extend_from_slice(&[0x00, 0x79]);
    push_section(&mut comp, 7, &encode_vec(&[fn_ty]));

    // Lift core func 2 with [memory 0, realloc 1] as type 0
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 2, 0x02, 0x03, 0x00, 0x04, 0x01, 0x00]]),
    );

    let mut exp = vec![0x00];
    push_str(&mut exp, "echo");
    exp.extend_from_slice(&[0x01, 0x00, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[exp]));

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &comp).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    let err = inst
        .call(&mut store, "echo", &[ComponentVal::String("hi".into())])
        .expect_err("async built-in invoked inside cabi_realloc must trap on may_leave");
    assert!(
        err.to_string().contains("leave"),
        "expected may_leave trap, got: {err}"
    );
    assert!(
        !inst.async_state().lock().unwrap().backpressure(),
        "may_leave guard must fire BEFORE mutating backpressure state"
    );
}

#[test]
fn remediation_native_nested_instance_async_handle_isolation() {
    // Nested component A: exports `make-raw: func() -> u32` returning low32(future.new<u32>()).
    let child_a = {
        let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        push_section(
            &mut core,
            1,
            &encode_vec(&[vec![0x60, 0, 1, 0x7e], vec![0x60, 0, 1, 0x7f]]),
        );
        let mut imp = Vec::new();
        push_str(&mut imp, "env");
        push_str(&mut imp, "future_new");
        imp.extend_from_slice(&[0x00, 0x00]);
        push_section(&mut core, 2, &encode_vec(&[imp]));
        push_section(&mut core, 3, &encode_vec(&[vec![1]]));
        let mut e = Vec::new();
        push_str(&mut e, "make_raw");
        e.extend_from_slice(&[0x00, 0x01]);
        push_section(&mut core, 7, &encode_vec(&[e]));
        let body = vec![0, 0x10, 0, 0xa7, 0x0b]; // i32.wrap_i64(future_new())
        let mut code = Vec::new();
        push_u32(&mut code, 1);
        push_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        push_section(&mut core, 10, &code);

        let mut c = COMPONENT_HEADER.to_vec();
        push_section(&mut c, 1, &core);
        push_section(
            &mut c,
            7,
            &encode_vec(&[vec![0x65, 0x01, 0x79], vec![0x40, 0, 0x00, 0x79]]),
        );
        push_section(&mut c, 8, &encode_vec(&[vec![0x15, 0x00]])); // core func 0 = future.new
        let mut item = Vec::new();
        push_str(&mut item, "future_new");
        item.extend_from_slice(&[0x00, 0x00]);
        let mut ci0 = vec![0x01];
        ci0.extend_from_slice(&encode_vec(&[item]));
        let mut ci1 = vec![0x00, 0x00, 0x01];
        push_str(&mut ci1, "env");
        ci1.extend_from_slice(&[0x12, 0x00]);
        push_section(&mut c, 2, &encode_vec(&[ci0, ci1]));
        let mut a = vec![0x00, 0x00, 0x01, 0x01];
        push_str(&mut a, "make_raw");
        push_section(&mut c, 6, &encode_vec(&[a]));
        push_section(&mut c, 8, &encode_vec(&[vec![0x00, 0x00, 1, 0x00, 0x01]]));
        let mut ce = vec![0x00];
        push_str(&mut ce, "make-raw");
        ce.extend_from_slice(&[0x01, 0x00, 0x00]);
        push_section(&mut c, 11, &encode_vec(&[ce]));
        c
    };

    // Nested component B: exports `drop-raw: func(h: u32)` calling future.drop-readable<u32>(h).
    let child_b = {
        let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        push_section(&mut core, 1, &encode_vec(&[vec![0x60, 1, 0x7f, 0]]));
        let mut imp = Vec::new();
        push_str(&mut imp, "env");
        push_str(&mut imp, "future_drop_r");
        imp.extend_from_slice(&[0x00, 0x00]);
        push_section(&mut core, 2, &encode_vec(&[imp]));
        push_section(&mut core, 3, &encode_vec(&[vec![0]]));
        let mut e = Vec::new();
        push_str(&mut e, "drop_raw");
        e.extend_from_slice(&[0x00, 0x01]);
        push_section(&mut core, 7, &encode_vec(&[e]));
        let body = vec![0, 0x20, 0, 0x10, 0, 0x0b];
        let mut code = Vec::new();
        push_u32(&mut code, 1);
        push_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        push_section(&mut core, 10, &code);

        let mut c = COMPONENT_HEADER.to_vec();
        push_section(&mut c, 1, &core);
        let mut fty = vec![0x40, 1];
        push_str(&mut fty, "h");
        fty.push(0x79);
        fty.extend_from_slice(&[0x01, 0x00]);
        push_section(&mut c, 7, &encode_vec(&[vec![0x65, 0x01, 0x79], fty]));
        push_section(&mut c, 8, &encode_vec(&[vec![0x1a, 0x00]])); // core func 0 = future.drop-readable
        let mut item = Vec::new();
        push_str(&mut item, "future_drop_r");
        item.extend_from_slice(&[0x00, 0x00]);
        let mut ci0 = vec![0x01];
        ci0.extend_from_slice(&encode_vec(&[item]));
        let mut ci1 = vec![0x00, 0x00, 0x01];
        push_str(&mut ci1, "env");
        ci1.extend_from_slice(&[0x12, 0x00]);
        push_section(&mut c, 2, &encode_vec(&[ci0, ci1]));
        let mut a = vec![0x00, 0x00, 0x01, 0x01];
        push_str(&mut a, "drop_raw");
        push_section(&mut c, 6, &encode_vec(&[a]));
        push_section(&mut c, 8, &encode_vec(&[vec![0x00, 0x00, 1, 0x00, 0x01]]));
        let mut ce = vec![0x00];
        push_str(&mut ce, "drop-raw");
        ce.extend_from_slice(&[0x01, 0x00, 0x00]);
        push_section(&mut c, 11, &encode_vec(&[ce]));
        c
    };

    // Parent component instantiating both nested components and re-exporting their functions.
    let mut parent = COMPONENT_HEADER.to_vec();
    push_section(&mut parent, 4, &child_a); // nested comp 0
    push_section(&mut parent, 4, &child_b); // nested comp 1
    // Section 5 (Component Instance): instantiate comp 0 (ci 0) and comp 1 (ci 1) with 0 args
    push_section(
        &mut parent,
        5,
        &encode_vec(&[vec![0x00, 0x00, 0x00], vec![0x00, 0x01, 0x00]]),
    );
    // Section 6 (Alias): export func "make-raw" from ci 0 -> func 0, "drop-raw" from ci 1 -> func 1
    let mut a0 = vec![0x01, 0x00, 0x00];
    push_str(&mut a0, "make-raw");
    let mut a1 = vec![0x01, 0x00, 0x01];
    push_str(&mut a1, "drop-raw");
    push_section(&mut parent, 6, &encode_vec(&[a0, a1]));

    let mut e0 = vec![0x00];
    push_str(&mut e0, "make-raw");
    e0.extend_from_slice(&[0x01, 0x00, 0x00]);
    let mut e1 = vec![0x00];
    push_str(&mut e1, "drop-raw");
    e1.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut parent, 11, &encode_vec(&[e0, e1]));

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &parent).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    let Some(ComponentVal::U32(raw_handle)) = inst.call(&mut store, "make-raw", &[]).unwrap()
    else {
        panic!("expected raw future handle u32 from child A");
    };
    assert_ne!(raw_handle, 0);

    // Child B has its own isolated async handle namespace and MUST NOT be able to drop Child A's
    // numeric handle!
    let err = inst
        .call(&mut store, "drop-raw", &[ComponentVal::U32(raw_handle)])
        .expect_err("nested instance B must not access nested instance A's raw async handle");
    assert!(
        err.to_string().contains("unknown")
            || err.to_string().contains("invalid")
            || err.to_string().contains("future"),
        "expected invalid handle error, got: {err}"
    );
}

#[test]
fn remediation_native_async_lower_result_mismatch_and_own_rollback() {
    // Component importing:
    // - resource "res" (type 0)
    // - `make-res: func() -> own<res>` (func 0)
    // - `take-pair: async func(a: own<res>, b: char) -> u32` (func 1)
    // - `bad-host: async func(x: u32) -> u32` (func 2)
    // Exports:
    // - `call-bad-host: func() -> u32` (invokes `bad-host` whose host callback returns Ok(None))
    // - `try-bad-char: func() -> u32` (allocates own<res>, saves in global 0, passes (h, 0xD800)
    //   to async-lowered `take-pair` so arg 1 fails after arg 0 transferred own<res>)
    // - `drop-saved: func() -> u32` (calls resource.drop on global 0 to prove handle was rolled back)
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut mem_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut me = Vec::new();
    push_str(&mut me, "memory");
    me.extend_from_slice(&[0x02, 0x00]);
    push_section(&mut mem_mod, 7, &encode_vec(&[me]));

    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut core,
        1,
        &encode_vec(&[
            vec![0x60, 0, 1, 0x7f],                   // 0: () -> i32
            vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 1: (i32, i32, i32) -> i32 (take-pair)
            vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 2: (i32, i32) -> i32 (bad-host)
            vec![0x60, 1, 0x7f, 0],                   // 3: (i32) -> () (resource.drop)
        ]),
    );
    let mut imports = Vec::new();
    for (n, ti) in [
        ("make_res", 0u32),
        ("take_pair", 1),
        ("bad_host", 2),
        ("drop_res", 3),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, ti);
        imports.push(e);
    }
    push_section(&mut core, 2, &encode_vec(&imports));
    // funcs 4, 5, 6: () -> i32
    push_section(&mut core, 3, &encode_vec(&[vec![0], vec![0], vec![0]]));
    // global 0: mut i32 = 0 (saved handle)
    push_section(
        &mut core,
        6,
        &encode_vec(&[vec![0x7f, 0x01, 0x41, 0, 0x0b]]),
    );

    let mut exps = Vec::new();
    for (n, idx) in [
        ("call_bad_host", 4u32),
        ("try_bad_char", 5),
        ("drop_saved", 6),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    let b_bad_host = vec![0, 0x41, 1, 0x41, 16, 0x10, 2, 0x0b];
    let mut b_bad_char = vec![0, 0x10, 0, 0x24, 0, 0x23, 0, 0x41];
    push_i32(&mut b_bad_char, 0xD800); // invalid UTF-16 surrogate char
    b_bad_char.extend_from_slice(&[0x41, 16, 0x10, 1, 0x0b]);
    let b_drop_saved = vec![0, 0x23, 0, 0x10, 3, 0x41, 1, 0x0b];

    let mut code = Vec::new();
    push_u32(&mut code, 3);
    for b in [&b_bad_host, &b_bad_char, &b_drop_saved] {
        push_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // mod 0
    push_section(&mut comp, 1, &core); // mod 1
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]])); // ci 0

    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[a_mem])); // mem 0

    // Import resource "res" -> type 0
    let mut imp_res = vec![0x00];
    push_str(&mut imp_res, "res");
    imp_res.extend_from_slice(&[0x03, 0x01]);
    push_section(&mut comp, 10, &encode_vec(&[imp_res]));

    // Type 1: own<res> (0x69, 0)
    // Type 2: func() -> own<res> (0x40, 0, 0x00, 0x01)
    // Type 3: async func(a: own<res>, b: char) -> u32
    // Type 4: async func(x: u32) -> u32
    // Type 5: func() -> u32
    let mut ty_take = vec![0x43, 2];
    push_str(&mut ty_take, "a");
    ty_take.push(0x01); // type 1 = own<res>
    push_str(&mut ty_take, "b");
    ty_take.push(0x74); // char
    ty_take.extend_from_slice(&[0x00, 0x79]);

    let mut ty_bad = vec![0x43, 1];
    push_str(&mut ty_bad, "x");
    ty_bad.push(0x79);
    ty_bad.extend_from_slice(&[0x00, 0x79]);

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            vec![0x69, 0x00],          // 1: own<res>
            vec![0x40, 0, 0x00, 1],    // 2: func() -> own<res>
            ty_take,                   // 3: async func(a: own<res>, b: char) -> u32
            ty_bad,                    // 4: async func(x: u32) -> u32
            vec![0x40, 0, 0x00, 0x79], // 5: func() -> u32
        ]),
    );

    // Import funcs 0, 1, 2
    let mut imp_funcs = Vec::new();
    for (n, tidx) in [("make-res", 2u8), ("take-pair", 3), ("bad-host", 4)] {
        let mut i = vec![0x00];
        push_str(&mut i, n);
        i.extend_from_slice(&[0x01, tidx]);
        imp_funcs.push(i);
    }
    push_section(&mut comp, 10, &encode_vec(&imp_funcs));

    // Core funcs 0..=3: lower make-res, lower async take-pair, lower async bad-host, resource.drop 0
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x01, 0x00, 0x00, 0x00],                   // 0: lower func 0
            vec![0x01, 0x00, 0x01, 0x02, 0x03, 0x00, 0x06], // 1: lower func 1 (mem 0, async)
            vec![0x01, 0x00, 0x02, 0x02, 0x03, 0x00, 0x06], // 2: lower func 2 (mem 0, async)
            vec![0x03, 0x00],                               // 3: resource.drop 0
        ]),
    );

    let mut bag = Vec::new();
    for (i, n) in ["make_res", "take_pair", "bad_host", "drop_res"]
        .iter()
        .enumerate()
    {
        let mut it = Vec::new();
        push_str(&mut it, n);
        it.extend_from_slice(&[0x00, i as u8]);
        bag.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    let mut aliases = Vec::new();
    for n in ["call_bad_host", "try_bad_char", "drop_saved"] {
        let mut a = vec![0x00, 0x00, 0x01, 0x02];
        push_str(&mut a, n);
        aliases.push(a);
    }
    push_section(&mut comp, 6, &encode_vec(&aliases));

    // Lift core funcs 4, 5, 6 as component funcs 3, 4, 5
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 4, 0x00, 0x05],
            vec![0x00, 0x00, 5, 0x00, 0x05],
            vec![0x00, 0x00, 6, 0x00, 0x05],
        ]),
    );

    let mut comp_exps = Vec::new();
    for (i, n) in ["call-bad-host", "try-bad-char", "drop-saved"]
        .iter()
        .enumerate()
    {
        let mut e = vec![0x00];
        push_str(&mut e, n);
        e.extend_from_slice(&[0x01, (3 + i) as u8, 0x00]);
        comp_exps.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&comp_exps));

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &comp).unwrap();
    let dropped_count = Arc::new(AtomicUsize::new(0));
    let dropped_count_dtor = Arc::clone(&dropped_count);

    let mut linker = NativeComponentLinker::<()>::new(&engine);
    let res_id = linker
        .define_resource(
            "res",
            NativeResourceDestructor::Host(Arc::new(move |_ty, _rep| {
                dropped_count_dtor.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .unwrap();
    linker
        .func(
            "make-res",
            ComponentFuncType::new(vec![], Some(ValType::Own(res_id))),
            move |ctx, _args| {
                let h = ctx.with_resources(|tbl| tbl.new_own(res_id, 77))?;
                Ok(Some(ComponentVal::Own(ResourceHandle::own(res_id, 77, h))))
            },
        )
        .unwrap();
    linker
        .func(
            "take-pair",
            ComponentFuncType::new_async(
                vec![
                    ("a".into(), ValType::Own(res_id)),
                    ("b".into(), ValType::Char),
                ],
                Some(ValType::U32),
            ),
            |_ctx, _args| Ok(Some(ComponentVal::U32(99))),
        )
        .unwrap();
    // Intentionally return Ok(None) for a `-> u32` host callback to test exhaustive result checking!
    linker
        .func(
            "bad-host",
            ComponentFuncType::new_async(vec![("x".into(), ValType::U32)], Some(ValType::U32)),
            |_ctx, _args| Ok(None),
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    // Part A: mismatched result shape MUST return Err!
    let mismatch_err = inst
        .call(&mut store, "call-bad-host", &[])
        .expect_err("async lower must reject Ok(None) for -> u32 callback");
    assert!(
        mismatch_err.to_string().contains("non-void")
            || mismatch_err.to_string().contains("returned no value")
            || mismatch_err.to_string().contains("result"),
        "expected result shape mismatch error, got: {mismatch_err}"
    );

    // Part B: mid-argument failure on arg 1 (invalid char 0xD800) MUST roll back transferred
    // `own<res>` from arg 0 so handle remains live and destructor has NOT run!
    let char_err = inst
        .call(&mut store, "try-bad-char", &[])
        .expect_err("invalid char 0xD800 must trap during async lower lifting");
    assert!(
        char_err.to_string().contains("char")
            || char_err.to_string().contains("Unicode")
            || char_err.to_string().contains("scalar"),
        "expected invalid char error, got: {char_err}"
    );
    assert_eq!(
        dropped_count.load(Ordering::SeqCst),
        0,
        "own<res> handle must be rolled back (not dropped/orphaned) on mid-arg trap"
    );

    // Dropping the saved handle from the guest now succeeds and runs the destructor exactly once!
    let dropped_ok = inst
        .call(&mut store, "drop-saved", &[])
        .expect("rolled-back own<res> handle must still be live in guest table");
    assert_eq!(dropped_ok, Some(ComponentVal::U32(1)));
    assert_eq!(dropped_count.load(Ordering::SeqCst), 1);
}

fn find_newest_rlib(deps_dir: &std::path::Path, crate_name: &str) -> PathBuf {
    let prefix = format!("lib{crate_name}-");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(deps_dir).expect("read deps dir").flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rlib") {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.starts_with(&prefix) {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(bt, _)| mtime > *bt) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
        .unwrap_or_else(|| panic!("could not find {prefix}*.rlib in {}", deps_dir.display()))
}

fn build_real_bindgen_world_component() -> Vec<u8> {
    // Component matching WIT world `demo:realtest/real-world@0.3.0`:
    // Imports:
    // - instance "demo:realtest/types-only@0.3.0" (exports resource "token")
    // - instance "demo:realtest/ops@0.3.0" (exports async "add", sync "request-async")
    // - instance "ops" (exports sync "ping")
    // - func "host-fn": func(x: u32) -> u32
    // Exports:
    // - func "reexp" (direct re-export of host import "host-fn"!)
    // - func "instance": func(store: u32) -> u32 (doubles input)
    // - func "async-op": async func(x: u32) -> u32 (doubles input via task.return)
    // - instance "demo:realtest/ops@0.3.0" (exports async "add", sync "request-async")
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut core,
        1,
        &encode_vec(&[
            vec![0x60, 1, 0x7f, 0],       // 0: (i32) -> () (task_ret_u32 / async_dbl)
            vec![0x60, 1, 0x7f, 1, 0x7f], // 1: (i32) -> i32 (dbl / req_async)
            vec![0x60, 2, 0x7f, 0x7f, 0], // 2: (i32, i32) -> () (async_add)
        ]),
    );
    let mut imp = Vec::new();
    push_str(&mut imp, "env");
    push_str(&mut imp, "task_ret_u32");
    imp.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core, 2, &encode_vec(&[imp]));
    // func 1 = dbl, func 2 = async_dbl, func 3 = async_add, func 4 = req_async
    push_section(
        &mut core,
        3,
        &encode_vec(&[vec![1], vec![0], vec![2], vec![1]]),
    );
    push_section(&mut core, 5, &encode_vec(&[vec![0x00, 0x01]]));

    let mut exps = Vec::new();
    for (n, k, idx) in [
        ("memory", 0x02u8, 0u32),
        ("dbl", 0x00, 1),
        ("async_dbl", 0x00, 2),
        ("async_add", 0x00, 3),
        ("req_async", 0x00, 4),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(k);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    let b_dbl = vec![0, 0x20, 0, 0x20, 0, 0x6a, 0x0b];
    let b_async_dbl = vec![0, 0x20, 0, 0x20, 0, 0x6a, 0x10, 0, 0x0b];
    let b_async_add = vec![0, 0x20, 0, 0x20, 1, 0x6a, 0x10, 0, 0x0b];
    let b_req_async = vec![0, 0x20, 0, 0x41, 1, 0x6a, 0x0b];
    let mut code = Vec::new();
    push_u32(&mut code, 4);
    for b in [&b_dbl, &b_async_dbl, &b_async_add, &b_req_async] {
        push_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core);

    // Types 0..=6
    let mut ty_u32_to_u32 = vec![0x40, 1];
    push_str(&mut ty_u32_to_u32, "x");
    ty_u32_to_u32.push(0x79);
    ty_u32_to_u32.extend_from_slice(&[0x00, 0x79]);

    let mut ty_async_u32 = vec![0x43, 1];
    push_str(&mut ty_async_u32, "x");
    ty_async_u32.push(0x79);
    ty_async_u32.extend_from_slice(&[0x00, 0x79]);

    let mut ty_async_add = vec![0x43, 2];
    push_str(&mut ty_async_add, "a");
    ty_async_add.push(0x79);
    push_str(&mut ty_async_add, "b");
    ty_async_add.push(0x79);
    ty_async_add.extend_from_slice(&[0x00, 0x79]);

    let mut ty_req_async = vec![0x40, 1];
    push_str(&mut ty_req_async, "store");
    ty_req_async.push(0x79);
    ty_req_async.extend_from_slice(&[0x00, 0x79]);

    // Type 4: instance type for `demo:realtest/types-only@0.3.0` (exports resource `token`)
    let mut decl_tok = vec![0x04, 0x00];
    push_str(&mut decl_tok, "token");
    decl_tok.extend_from_slice(&[0x03, 0x01]);
    let mut ty_types_only_inst = vec![0x42];
    ty_types_only_inst.extend_from_slice(&encode_vec(&[decl_tok]));

    // Type 5: instance type for `demo:realtest/ops@0.3.0`
    let mut d5_0 = vec![0x01];
    d5_0.extend_from_slice(&ty_async_add);
    let mut d5_1 = vec![0x04, 0x00];
    push_str(&mut d5_1, "add");
    d5_1.extend_from_slice(&[0x01, 0x00]);
    let mut d5_2 = vec![0x01];
    d5_2.extend_from_slice(&ty_req_async);
    let mut d5_3 = vec![0x04, 0x00];
    push_str(&mut d5_3, "request-async");
    d5_3.extend_from_slice(&[0x01, 0x01]);
    let mut ty_ops_inst = vec![0x42];
    ty_ops_inst.extend_from_slice(&encode_vec(&[d5_0, d5_1, d5_2, d5_3]));

    // Type 6: instance type for inline `ops` (`ping: func(store: u32) -> string`)
    let mut ty_ping = vec![0x40, 1];
    push_str(&mut ty_ping, "store");
    ty_ping.push(0x79);
    ty_ping.extend_from_slice(&[0x00, 0x73]);
    let mut d6_0 = vec![0x01];
    d6_0.extend_from_slice(&ty_ping);
    let mut d6_1 = vec![0x04, 0x00];
    push_str(&mut d6_1, "ping");
    d6_1.extend_from_slice(&[0x01, 0x00]);
    let mut ty_inline_ops_inst = vec![0x42];
    ty_inline_ops_inst.extend_from_slice(&encode_vec(&[d6_0, d6_1]));

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            ty_u32_to_u32,      // 0
            ty_async_u32,       // 1
            ty_async_add,       // 2
            ty_req_async,       // 3
            ty_types_only_inst, // 4
            ty_ops_inst,        // 5
            ty_inline_ops_inst, // 6
        ]),
    );

    // Component imports: instances 0, 1, 2 and func 0 (`host-fn`)
    let mut imp0 = vec![0x00];
    push_str(&mut imp0, "demo:realtest/types-only@0.3.0");
    imp0.extend_from_slice(&[0x05, 0x04]);
    let mut imp1 = vec![0x00];
    push_str(&mut imp1, "demo:realtest/ops@0.3.0");
    imp1.extend_from_slice(&[0x05, 0x05]);
    let mut imp2 = vec![0x00];
    push_str(&mut imp2, "ops");
    imp2.extend_from_slice(&[0x05, 0x06]);
    let mut imp3 = vec![0x00];
    push_str(&mut imp3, "host-fn");
    imp3.extend_from_slice(&[0x01, 0x00]);
    push_section(&mut comp, 10, &encode_vec(&[imp0, imp1, imp2, imp3]));

    // Core func 0: task.return u32
    push_section(&mut comp, 8, &encode_vec(&[vec![0x09, 0x00, 0x79, 0x00]]));
    let mut bag_item = Vec::new();
    push_str(&mut bag_item, "task_ret_u32");
    bag_item.extend_from_slice(&[0x00, 0x00]);
    let mut ci0 = vec![0x01];
    ci0.extend_from_slice(&encode_vec(&[bag_item]));
    let mut ci1 = vec![0x00, 0x00, 0x01];
    push_str(&mut ci1, "env");
    ci1.extend_from_slice(&[0x12, 0x00]);
    push_section(&mut comp, 2, &encode_vec(&[ci0, ci1]));

    // Aliases from core instance 1: mem 0, core funcs 1..=4
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x01];
    push_str(&mut a_mem, "memory");
    let mut a_dbl = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_dbl, "dbl");
    let mut a_adbl = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_adbl, "async_dbl");
    let mut a_aadd = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_aadd, "async_add");
    let mut a_req = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_req, "req_async");
    push_section(
        &mut comp,
        6,
        &encode_vec(&[a_mem, a_dbl, a_adbl, a_aadd, a_req]),
    );

    // Lift core funcs 1..=4 -> comp funcs 1..=4
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 1, 0x00, 0x00],                   // comp func 1: dbl
            vec![0x00, 0x00, 2, 0x02, 0x03, 0x00, 0x06, 0x01], // comp func 2: async_dbl
            vec![0x00, 0x00, 3, 0x02, 0x03, 0x00, 0x06, 0x02], // comp func 3: async_add
            vec![0x00, 0x00, 4, 0x00, 0x03],                   // comp func 4: req_async
        ]),
    );

    // Component instance 3 (FromExports) for exported `demo:realtest/ops@0.3.0`
    let mut exp_add = vec![0x00];
    push_str(&mut exp_add, "add");
    exp_add.extend_from_slice(&[0x01, 0x03]);
    let mut exp_req = vec![0x00];
    push_str(&mut exp_req, "request-async");
    exp_req.extend_from_slice(&[0x01, 0x04]);
    let mut ops_inst_def = vec![0x01];
    ops_inst_def.extend_from_slice(&encode_vec(&[exp_add, exp_req]));
    push_section(&mut comp, 5, &encode_vec(&[ops_inst_def]));

    // Component exports:
    // - "reexp" -> comp func 0 (re-exported host func!)
    // - "instance" -> comp func 1
    // - "async-op" -> comp func 2
    // - "demo:realtest/ops@0.3.0" -> comp instance 3
    let mut ce0 = vec![0x00];
    push_str(&mut ce0, "reexp");
    ce0.extend_from_slice(&[0x01, 0x00, 0x00]);
    let mut ce1 = vec![0x00];
    push_str(&mut ce1, "instance");
    ce1.extend_from_slice(&[0x01, 0x01, 0x00]);
    let mut ce2 = vec![0x00];
    push_str(&mut ce2, "async-op");
    ce2.extend_from_slice(&[0x01, 0x02, 0x00]);
    let mut ce3 = vec![0x00];
    push_str(&mut ce3, "demo:realtest/ops@0.3.0");
    ce3.extend_from_slice(&[0x05, 0x03, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[ce0, ce1, ce2, ce3]));

    comp
}

#[test]
fn remediation_real_crate_wtime_bindgen_compile_and_execute_against_wtime_component_host() {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let wit = r#"
        package demo:realtest@0.3.0;

        interface types-only {
            record %string {
                val: u32,
                iter: u32,
                store: u32,
            }
            enum status { ok, error }
            variant outcome {
                ok(u32),
                error(string),
            }
            resource token;
        }

        interface ops {
            use types-only.{status, outcome};
            add: async func(a: u32, b: u32) -> u32;
            request: async func(store: u32, args: string) -> result<outcome, status>;
            request-async: func(store: u32) -> u32;
        }

        world real-world {
            import types-only;
            import ops;
            import ops: interface {
                ping: func(store: u32) -> string;
            }
            import host-fn: func(x: u32) -> u32;

            export ops;
            export instance: func(store: u32) -> u32;
            export reexp: func(x: u32) -> u32;
            export async-op: async func(x: u32) -> u32;
        }
    "#;

    let opts = wtime_bindgen::BindgenOptions {
        world: Some("real-world".to_owned()),
        async_exports: true,
        async_imports: true,
        derive_serde: false,
        module_prefix: "wtime_component_host".to_owned(),
        guest: false,
    };
    let generated =
        wtime_bindgen::generate_bindings(wit, &opts).expect("generate real-world bindings");

    let comp_bytes = build_real_bindgen_world_component();

    let dir = std::env::temp_dir().join(format!(
        "wtime-real-bindgen-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");

    let comp_path = dir.join("component.wasm");
    let src_path = dir.join("real_bindings_test.rs");
    let bin_path = dir.join("real_bindings_test_bin");
    fs::write(&comp_path, &comp_bytes).expect("write component.wasm");

    let harness = format!(
        r#"#![forbid(unsafe_code)]
{generated}

#[test]
fn real_wtime_component_host_end_to_end() {{
    use wtime_aot_host::{{Config, Engine, Store}};
    use wtime_component_host::{{AsyncComponentRuntime, ComponentVal, NativeComponent, NativeComponentLinker}};

    // Finding #16 & #17: shadowed `String` record + `Status::Error` + `Outcome::Error` roundtrip.
    let rec = types_only::String {{ val: 1, iter: 2, store: 3 }};
    assert_eq!(types_only::String::try_from(ComponentVal::from(rec.clone())).unwrap(), rec);
    let st = types_only::Status::Error;
    assert_eq!(types_only::Status::try_from(ComponentVal::from(st)).unwrap(), st);
    let oc = types_only::Outcome::Error("err-msg".to_owned());
    assert_eq!(types_only::Outcome::try_from(ComponentVal::from(oc.clone())).unwrap(), oc);

    struct MyHost;

    impl ops::AsyncHost for MyHost {{
        fn add<'a>(&'a mut self, a: u32, b: u32) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = u32> + ::core::marker::Send + 'a>> {{
            ::std::boxed::Box::pin(async move {{ a + b }})
        }}
        fn request<'a>(&'a mut self, store: u32, _args: ::std::string::String) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = ::core::result::Result<ops::Outcome, ops::Status>> + ::core::marker::Send + 'a>> {{
            ::std::boxed::Box::pin(async move {{ ::core::result::Result::Ok(ops::Outcome::Ok(store)) }})
        }}
        fn request_async<'a>(&'a mut self, store: u32) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = u32> + ::core::marker::Send + 'a>> {{
            ::std::boxed::Box::pin(async move {{ store + 1 }})
        }}
    }}

    impl real_world_ops::Host for MyHost {{
        fn ping(&mut self, store: u32) -> ::std::string::String {{
            ::std::format!("pong-{{store}}")
        }}
    }}

    impl real_world_imports::Host for MyHost {{
        fn host_fn(&mut self, x: u32) -> u32 {{
            x + 1
        }}
    }}

    let engine = Engine::new(&Config::new()).expect("engine");
    let comp_bytes = include_bytes!("component.wasm");
    let component = NativeComponent::from_binary(&engine, comp_bytes).expect("compile component");

    let mut linker = NativeComponentLinker::<MyHost>::new(&engine);
    // Finding #15: type-only interface 1-arg add_to_linker registers `resource token` under canonical ID!
    types_only::add_to_linker(&mut linker).expect("link types-only");
    // Finding #14: canonical package-qualified interface IDs + distinct inline `ops` module!
    ops::add_to_linker_async(&mut linker, |h: &mut MyHost| h).expect("link ops async");
    real_world_ops::add_to_linker(&mut linker, |h: &mut MyHost| h).expect("link inline ops");
    real_world_imports::add_to_linker(&mut linker, |h: &mut MyHost| h).expect("link host-fn");

    let mut store = Store::new(&engine, MyHost);
    // Finding #13: world instantiation MUST succeed even with async exports AND re-exported host funcs!
    let world = RealWorld::instantiate(&mut store, &component, &linker).expect("instantiate RealWorld");
    let _ = world.instance();

    // Finding #13: re-exported host func falls back cleanly to dynamic call!
    assert_eq!(world.reexp(&mut store, 41).expect("call reexp"), 42);

    // Finding #16: `export instance:` resolves collision with `world.instance()`!
    assert_eq!(world.instance_2(&mut store, 7).expect("call instance_2"), 14);

    // Finding #13 & #14: async top-level export + canonical exported interface `demo:realtest/ops@0.3.0`!
    let rt = AsyncComponentRuntime::new();
    assert_eq!(rt.block_on(world.async_op_async(&mut store, 10)).expect("call async_op_async"), 20);
    assert_eq!(rt.block_on(world.ops().add_async(&mut store, 19, 23)).expect("call ops().add_async"), 42);
    assert_eq!(world.ops().request_async(&mut store, 99).expect("call ops().request_async"), 100);
}}
"#
    );
    fs::write(&src_path, &harness).expect("write real_bindings_test.rs");

    let current_exe = std::env::current_exe().expect("current_exe");
    let deps_dir = current_exe.parent().expect("deps dir");
    let host_rlib = find_newest_rlib(deps_dir, "wtime_component_host");
    let aot_rlib = find_newest_rlib(deps_dir, "wtime_aot_host");

    let compile = Command::new("rustc")
        .arg("--edition=2024")
        .arg("--test")
        .arg("-D")
        .arg("warnings")
        .arg("-L")
        .arg(format!("dependency={}", deps_dir.display()))
        .arg("--extern")
        .arg(format!("wtime_component_host={}", host_rlib.display()))
        .arg("--extern")
        .arg(format!("wtime_aot_host={}", aot_rlib.display()))
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("spawn rustc against real wtime_component_host");

    if !compile.status.success() {
        let stderr = String::from_utf8_lossy(&compile.stderr);
        let _ = fs::remove_dir_all(&dir);
        panic!(
            "rustc failed compiling generated bindings against REAL wtime_component_host:\n{stderr}\n--- GENERATED ---\n{generated}"
        );
    }

    let run = Command::new(&bin_path)
        .output()
        .expect("run real bindings test binary");
    let _ = fs::remove_dir_all(&dir);

    assert!(
        run.status.success(),
        "real-crate wtime-bindgen execution failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}
