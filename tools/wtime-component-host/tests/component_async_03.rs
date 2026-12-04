//! End-to-end native AOT tests for Component Model Async (`0.3` preview) canonical built-ins
//! (`future.*`, `stream.*`, `waitable-set.*`, `waitable.join`, `error-context.*`,
//! `task.backpressure`, `task.return`, async `canon lift` with/without callback, async
//! `canon lower`) and `wtime-bindgen` integration against `wtime-component-host`.

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, ComponentFuncType, ComponentVal, NativeComponent,
    NativeComponentLinker, ValType,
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
        ("backpressure", 2),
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
    b.extend_from_slice(&[0x41, 0x01, 0x10, 17]); // backpressure(1)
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

    let mut host_fn_ty = vec![0x40, 2];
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
            host_fn_ty,             // 2: func(a: u32, b: u32) -> u32
            guest_fn_ty,            // 3: async func(x: u32) -> u32
        ]),
    );

    let mut imp = vec![0x00];
    push_str(&mut imp, "host-add");
    imp.extend_from_slice(&[0x01, 0x02]);
    push_section(&mut comp, 10, &encode_vec(&[imp]));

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
        vec![0x07, 0x00],                               // 11: waitable-set.new
        vec![0x0b, 0x00],                               // 12: waitable.join
        vec![0x09, 0x00, 0x00],                         // 13: waitable-set.poll
        vec![0x0a, 0x00],                               // 14: waitable-set.drop
        vec![0x1c, 0x02, 0x00, 0x03, 0x00],             // 15: error-context.new
        vec![0x1d, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00], // 16: error-context.debug-message
        vec![0x1e, 0x00],                               // 17: error-context.drop
        vec![0x06, 0x00],                               // 18: task.backpressure
        vec![0x05, 0x00, 0x79, 0x00],                   // 19: task.return u32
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
        "backpressure",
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

    // Core funcs 0..=7
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x15, 0x00],                   // 0: future.new
            vec![0x16, 0x00, 0x01, 0x03, 0x00], // 1: future.read (mem 0)
            vec![0x1a, 0x00],                   // 2: future.drop-readable
            vec![0x1b, 0x00],                   // 3: future.drop-writable
            vec![0x07, 0x00],                   // 4: wset.new
            vec![0x0b, 0x00],                   // 5: wjoin
            vec![0x0a, 0x00],                   // 6: wset.drop
            vec![0x05, 0x00, 0x79, 0x00],       // 7: task.return u32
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

    // Verify generated code references real top-level re-exports of `wtime_component_host`
    // and pre-binds zero-allocation `TypedComponentFunc` handles for eligible exports.
    assert!(code.contains("wtime_component_host::TypedComponentFunc<(i32, i32), i32>"));
    assert!(code.contains("wtime_component_host::TypedComponentFunc<String, String>"));
    assert!(code.contains("wtime_component_host::Store<T>"));
    assert!(code.contains("wtime_component_host::Result<"));
    assert!(code.contains("pub struct Calculator<T>"));
    assert!(code.contains("pub trait Host"));
    assert!(code.contains("pub fn add_to_linker"));
    assert!(code.contains("FutureHandle<u32>"));
    assert!(code.contains("StreamHandle<u32>"));
}
