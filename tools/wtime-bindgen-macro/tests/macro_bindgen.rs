#![forbid(unsafe_code)]
//! End-to-end integration tests invoking `wtime_bindgen_macro::bindgen!()` directly inside Rust
//! code against the real `wtime_component_host` and `wtime_aot_host` crates.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, NativeComponent, NativeComponentLinker,
};

// -----------------------------------------------------------------------------
// 1. Direct proc-macro expansion: inline WIT with async_exports + async_imports
// -----------------------------------------------------------------------------

mod math_bindings {
    wtime_bindgen_macro::bindgen!({
        inline: r#"
            package demo:math@0.3.0;

            interface ops {
                add: func(a: u32, b: u32) -> u32;
                async-mul: async func(a: u32, b: u32) -> u32;
            }

            world math-world {
                import ops;
                export sync-compute: func(x: u32, y: u32) -> u32;
                export async-compute: async func(x: u32, y: u32) -> u32;
            }
        "#,
        world: "math-world",
        async_exports: true,
        async_imports: true,
        derive_serde: false,
        module_prefix: "wtime_component_host",
    });
}

// -----------------------------------------------------------------------------
// 2. Direct proc-macro expansion: loading `.wit` from disk via `path: "..."`
// -----------------------------------------------------------------------------

mod disk_calc_bindings {
    wtime_bindgen_macro::bindgen!({
        path: "tests/fixtures/calc.wit",
        world: "calculator",
        async_exports: false,
        async_imports: false,
        module_prefix: "wtime_component_host",
    });
}

// -----------------------------------------------------------------------------
// 2b. Direct proc-macro expansion: multi-file `wit/` + `wit/deps/` directory
// -----------------------------------------------------------------------------

mod multi_wit_dir_bindings {
    wtime_bindgen_macro::bindgen!({
        path: "tests/fixtures/multi_wit",
        world: "app",
        module_prefix: "wtime_component_host",
    });
}

// -----------------------------------------------------------------------------
// 3. Direct proc-macro expansion: inline string shorthand `bindgen!("...")`
// -----------------------------------------------------------------------------

mod shorthand_bindings {
    wtime_bindgen_macro::bindgen!(
        r#"
            package demo:short@0.1.0;

            interface types {
                record item {
                    id: u32,
                    label: string,
                }
                enum kind {
                    alpha,
                    beta,
                }
            }
        "#
    );
}

// -----------------------------------------------------------------------------
// Binary Component Builders for Real Native AOT Execution
// -----------------------------------------------------------------------------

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

/// Builds a real Component Model binary conforming to `demo:math@0.3.0 / math-world`:
/// - imports `demo:math/ops@0.3.0` (`add: func(u32, u32) -> u32`, `async-mul: async func(u32, u32) -> u32`)
/// - exports `sync-compute(x, y) -> u32` = `ops.add(x, y) + 10`
/// - exports `async-compute(x, y) -> u32` = `ops.async_mul(ops.add(x, y), 3)` via `task.return`
fn build_math_world_component() -> Vec<u8> {
    // Core module 0: memory (1 page)
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut mem_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut exp_mem = Vec::new();
    push_str(&mut exp_mem, "memory");
    exp_mem.extend_from_slice(&[0x02, 0x00]);
    push_section(&mut mem_mod, 7, &encode_vec(&[exp_mem]));

    // Core module 1: imports memory + host_add + host_async_mul + task_ret_u32;
    // exports `sync_compute(x, y) -> i32` and `async_compute(x, y) -> ()`.
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let types = encode_vec(&[
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 0: (i32, i32) -> i32
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 1: (i32, i32, i32) -> i32
        vec![0x60, 1, 0x7f, 0],                   // 2: (i32) -> ()
        vec![0x60, 2, 0x7f, 0x7f, 0],             // 3: (i32, i32) -> ()
    ]);
    push_section(&mut core, 1, &types);

    let mut imports = Vec::new();
    let mut mem_imp = Vec::new();
    push_str(&mut mem_imp, "env");
    push_str(&mut mem_imp, "memory");
    mem_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imports.push(mem_imp);
    for &(name, ti) in &[
        ("host_add", 0u32),
        ("host_async_mul", 1u32),
        ("task_ret_u32", 2u32),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ti);
        imports.push(e);
    }
    push_section(&mut core, 2, &encode_vec(&imports));
    // func 3 = sync_compute (type 0), func 4 = async_compute (type 3)
    push_section(&mut core, 3, &encode_vec(&[vec![0], vec![3]]));

    let mut exps = Vec::new();
    for &(name, idx) in &[("sync_compute", 3u32), ("async_compute", 4u32)] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    // sync_compute(x, y) = host_add(x, y) + 10
    let mut b_sync = vec![0];
    b_sync.extend_from_slice(&[0x20, 0, 0x20, 1, 0x10, 0, 0x41, 10, 0x6a, 0x0b]);

    // async_compute(x, y):
    //   let sum = host_add(x, y);
    //   drop(host_async_mul(sum, 3, retptr=64));
    //   task_ret_u32(mem[64]);
    let mut b_async = vec![0];
    b_async.extend_from_slice(&[
        0x20, 0, 0x20, 1, 0x10, 0, // sum = host_add(x, y)
        0x41, 3, // 3
        0x41, 0xc0, 0x00, // retptr = 64
        0x10, 1,    // host_async_mul(sum, 3, 64) -> status
        0x1a, // drop status
        0x41, 0xc0, 0x00, 0x28, 2, 0, // i32.load 64
        0x10, 2, // task_ret_u32
        0x0b,
    ]);

    let mut code = Vec::new();
    push_u32(&mut code, 2);
    push_u32(&mut code, b_sync.len() as u32);
    code.append(&mut b_sync);
    push_u32(&mut code, b_async.len() as u32);
    code.append(&mut b_async);
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // core module 0
    push_section(&mut comp, 1, &core); // core module 1

    // Instantiate core module 0 -> core instance 0, alias its memory -> core mem 0
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[a_mem]));

    // Component types:
    // 0: func(a: u32, b: u32) -> u32
    let mut ty_sync_bin = vec![0x40, 2];
    push_str(&mut ty_sync_bin, "a");
    ty_sync_bin.push(0x79);
    push_str(&mut ty_sync_bin, "b");
    ty_sync_bin.push(0x79);
    ty_sync_bin.extend_from_slice(&[0x00, 0x79]);

    // 1: async func(a: u32, b: u32) -> u32
    let mut ty_async_bin = vec![0x43, 2];
    push_str(&mut ty_async_bin, "a");
    ty_async_bin.push(0x79);
    push_str(&mut ty_async_bin, "b");
    ty_async_bin.push(0x79);
    ty_async_bin.extend_from_slice(&[0x00, 0x79]);

    // 2: instance type for `demo:math/ops@0.3.0`
    let mut d0 = vec![0x01];
    d0.extend_from_slice(&ty_sync_bin);
    let mut d1 = vec![0x04, 0x00];
    push_str(&mut d1, "add");
    d1.extend_from_slice(&[0x01, 0x00]);
    let mut d2 = vec![0x01];
    d2.extend_from_slice(&ty_async_bin);
    let mut d3 = vec![0x04, 0x00];
    push_str(&mut d3, "async-mul");
    d3.extend_from_slice(&[0x01, 0x01]);
    let mut ty_ops_inst = vec![0x42];
    ty_ops_inst.extend_from_slice(&encode_vec(&[d0, d1, d2, d3]));

    push_section(
        &mut comp,
        7,
        &encode_vec(&[ty_sync_bin, ty_async_bin, ty_ops_inst]),
    );

    // Import instance 0: `demo:math/ops@0.3.0` (type 2)
    let mut imp = vec![0x00];
    push_str(&mut imp, "demo:math/ops@0.3.0");
    imp.extend_from_slice(&[0x05, 0x02]);
    push_section(&mut comp, 10, &encode_vec(&[imp]));

    // Alias comp funcs from instance 0: comp func 0 = `add`, comp func 1 = `async-mul`
    let mut a_add = vec![0x01, 0x00, 0x00];
    push_str(&mut a_add, "add");
    let mut a_mul = vec![0x01, 0x00, 0x00];
    push_str(&mut a_mul, "async-mul");
    push_section(&mut comp, 6, &encode_vec(&[a_add, a_mul]));

    // Canons:
    // core func 0: lower comp func 0 (`add`, sync)
    // core func 1: lower comp func 1 (`async-mul`, memory 0, async)
    // core func 2: task.return u32
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x01, 0x00, 0x00, 0x00],
            vec![0x01, 0x00, 0x01, 0x02, 0x03, 0x00, 0x06],
            vec![0x09, 0x00, 0x79, 0x00],
        ]),
    );

    // Core instance 1 (env bag), Core instance 2 (instantiate module 1)
    let mut bag = Vec::new();
    let mut mi = Vec::new();
    push_str(&mut mi, "memory");
    mi.extend_from_slice(&[0x02, 0x00]);
    bag.push(mi);
    for (idx, name) in ["host_add", "host_async_mul", "task_ret_u32"]
        .iter()
        .enumerate()
    {
        let mut it = Vec::new();
        push_str(&mut it, name);
        it.push(0x00);
        push_u32(&mut it, idx as u32);
        bag.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    // Alias exported core funcs from core instance 2: core func 3 = sync_compute, core func 4 = async_compute
    let mut a_sc = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_sc, "sync_compute");
    let mut a_ac = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_ac, "async_compute");
    push_section(&mut comp, 6, &encode_vec(&[a_sc, a_ac]));

    // Lift core funcs 3, 4 -> comp funcs 2, 3
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 3, 0x00, 0x00], // comp func 2: sync-compute (type 0)
            vec![0x00, 0x00, 4, 0x02, 0x03, 0x00, 0x06, 0x01], // comp func 3: async-compute (type 1)
        ]),
    );

    let mut exp0 = vec![0x00];
    push_str(&mut exp0, "sync-compute");
    exp0.extend_from_slice(&[0x01, 0x02, 0x00]);
    let mut exp1 = vec![0x00];
    push_str(&mut exp1, "async-compute");
    exp1.extend_from_slice(&[0x01, 0x03, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[exp0, exp1]));

    comp
}

/// Builds a real Component Model binary conforming to `tests/fixtures/calc.wit`:
/// - imports `demo:calc/host-ops@0.1.0` (`record pair { left: u32, right: u32 }`, `scale(p, factor) -> u32`)
/// - exports `compute(a, b) -> u32` = `host_ops.scale(Pair { left: a, right: b }, 10)`
fn build_disk_calc_component() -> Vec<u8> {
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let types = encode_vec(&[
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 0: (i32, i32, i32) -> i32 (scale)
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 1: (i32, i32) -> i32 (compute)
    ]);
    push_section(&mut core, 1, &types);

    let mut imp = Vec::new();
    push_str(&mut imp, "env");
    push_str(&mut imp, "scale");
    imp.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core, 2, &encode_vec(&[imp]));
    push_section(&mut core, 3, &encode_vec(&[vec![1]])); // func 1 = compute

    let mut exp = Vec::new();
    push_str(&mut exp, "compute");
    exp.extend_from_slice(&[0x00, 0x01]);
    push_section(&mut core, 7, &encode_vec(&[exp]));

    // compute(a, b) = scale(a, b, 10)
    let mut body = vec![0, 0x20, 0, 0x20, 1, 0x41, 10, 0x10, 0, 0x0b];
    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, body.len() as u32);
    code.append(&mut body);
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core);

    // Component types:
    // 0: record pair { left: u32, right: u32 }
    let mut ty_pair = vec![0x72, 2];
    push_str(&mut ty_pair, "left");
    ty_pair.push(0x79);
    push_str(&mut ty_pair, "right");
    ty_pair.push(0x79);

    // 1: func(a: u32, b: u32) -> u32
    let mut ty_compute = vec![0x40, 2];
    push_str(&mut ty_compute, "a");
    ty_compute.push(0x79);
    push_str(&mut ty_compute, "b");
    ty_compute.push(0x79);
    ty_compute.extend_from_slice(&[0x00, 0x79]);

    // 2: instance type for `demo:calc/host-ops@0.1.0`
    // Inside instance type:
    //   type 0 = record pair { left: u32, right: u32 }
    //   export "pair" = eq(0) -> type 1
    //   type 2 = func(p: type 1, factor: u32) -> u32
    //   export "scale" = func(type 2)
    let mut d0 = vec![0x01];
    d0.extend_from_slice(&ty_pair);
    let mut d1 = vec![0x04, 0x00];
    push_str(&mut d1, "pair");
    d1.extend_from_slice(&[0x03, 0x00, 0x00]); // TypeBound::Eq(0)
    let mut ty_scale = vec![0x40, 2];
    push_str(&mut ty_scale, "p");
    push_u32(&mut ty_scale, 1);
    push_str(&mut ty_scale, "factor");
    ty_scale.push(0x79);
    ty_scale.extend_from_slice(&[0x00, 0x79]);
    let mut d2 = vec![0x01];
    d2.extend_from_slice(&ty_scale);
    let mut d3 = vec![0x04, 0x00];
    push_str(&mut d3, "scale");
    d3.extend_from_slice(&[0x01, 0x02]);
    let mut ty_inst = vec![0x42];
    ty_inst.extend_from_slice(&encode_vec(&[d0, d1, d2, d3]));

    push_section(&mut comp, 7, &encode_vec(&[ty_pair, ty_compute, ty_inst]));

    // Import instance 0: `demo:calc/host-ops@0.1.0`
    let mut imp0 = vec![0x00];
    push_str(&mut imp0, "demo:calc/host-ops@0.1.0");
    imp0.extend_from_slice(&[0x05, 0x02]);
    push_section(&mut comp, 10, &encode_vec(&[imp0]));

    // Alias comp func 0 = `scale` from instance 0
    let mut a_scale = vec![0x01, 0x00, 0x00];
    push_str(&mut a_scale, "scale");
    push_section(&mut comp, 6, &encode_vec(&[a_scale]));

    // Lower comp func 0 -> core func 0
    push_section(&mut comp, 8, &encode_vec(&[vec![0x01, 0x00, 0x00, 0x00]]));

    // Core instance 0 = env { scale: core func 0 }, Core instance 1 = module 0
    let mut item = Vec::new();
    push_str(&mut item, "scale");
    item.extend_from_slice(&[0x00, 0x00]);
    let mut ci0 = vec![0x01];
    ci0.extend_from_slice(&encode_vec(&[item]));
    let mut ci1 = vec![0x00, 0x00, 0x01];
    push_str(&mut ci1, "env");
    ci1.extend_from_slice(&[0x12, 0x00]);
    push_section(&mut comp, 2, &encode_vec(&[ci0, ci1]));

    // Alias core func 1 = `compute` from core instance 1
    let mut a_comp = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_comp, "compute");
    push_section(&mut comp, 6, &encode_vec(&[a_comp]));

    // Lift core func 1 as type 1 -> comp func 1
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 1, 0x00, 0x01]]),
    );

    let mut ce = vec![0x00];
    push_str(&mut ce, "compute");
    ce.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[ce]));
    comp
}

struct YieldOnce {
    yielded: bool,
    yields: Arc<AtomicUsize>,
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            self.yields.fetch_add(1, Ordering::SeqCst);
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

#[test]
fn inline_bindgen_macro_executes_real_native_sync_and_async_component() {
    struct MathHost {
        bias: u32,
        yields: Arc<AtomicUsize>,
    }

    impl math_bindings::ops::Host for MathHost {
        fn add(&mut self, a: u32, b: u32) -> u32 {
            a + b + self.bias
        }

        fn async_mul(&mut self, a: u32, b: u32) -> u32 {
            a * b
        }
    }

    impl math_bindings::ops::AsyncHost for MathHost {
        fn add<'a>(&'a mut self, a: u32, b: u32) -> Pin<Box<dyn Future<Output = u32> + Send + 'a>> {
            let yields = Arc::clone(&self.yields);
            let bias = self.bias;
            Box::pin(async move {
                YieldOnce {
                    yielded: false,
                    yields,
                }
                .await;
                a + b + bias
            })
        }

        fn async_mul<'a>(
            &'a mut self,
            a: u32,
            b: u32,
        ) -> Pin<Box<dyn Future<Output = u32> + Send + 'a>> {
            let yields = Arc::clone(&self.yields);
            Box::pin(async move {
                YieldOnce {
                    yielded: false,
                    yields,
                }
                .await;
                a * b
            })
        }
    }

    let engine = Engine::new(&Config::new()).expect("engine");
    let comp_bytes = build_math_world_component();
    let component = NativeComponent::from_binary(&engine, &comp_bytes).expect("compile component");

    // 1) Synchronous TypedComponentFunc path via generated `ops::Host` + `MathWorld::sync_compute`
    let mut sync_linker = NativeComponentLinker::<MathHost>::new(&engine);
    math_bindings::ops::add_to_linker(&mut sync_linker, |h: &mut MathHost| h)
        .expect("register sync ops");
    let mut sync_store = Store::new(
        &engine,
        MathHost {
            bias: 2,
            yields: Arc::new(AtomicUsize::new(0)),
        },
    );
    let sync_world =
        math_bindings::MathWorld::instantiate(&mut sync_store, &component, &sync_linker)
            .expect("instantiate sync MathWorld");
    // sync_compute(4, 5) = (4 + 5 + 2) + 10 = 21
    assert_eq!(
        sync_world
            .sync_compute(&mut sync_store, 4, 5)
            .expect("sync TypedComponentFunc call"),
        21
    );

    // 2) Cooperative fiber-async path via `ops::AsyncHost` + `sync_compute_async` + `async_compute_async`
    let yields = Arc::new(AtomicUsize::new(0));
    let mut async_linker = NativeComponentLinker::<MathHost>::new(&engine);
    math_bindings::ops::add_to_linker_async(&mut async_linker, |h: &mut MathHost| h)
        .expect("register async ops");
    let mut async_store = Store::new(
        &engine,
        MathHost {
            bias: 1,
            yields: Arc::clone(&yields),
        },
    );
    let async_world =
        math_bindings::MathWorld::instantiate(&mut async_store, &component, &async_linker)
            .expect("instantiate async MathWorld");

    let rt = AsyncComponentRuntime::new();
    // sync_compute_async(6, 7) = (6 + 7 + 1) + 10 = 24
    let sync_via_async = rt
        .block_on(async_world.sync_compute_async(&mut async_store, 6, 7))
        .expect("sync_compute_async");
    assert_eq!(sync_via_async, 24);

    // async_compute_async(6, 7) = (6 + 7 + 1) * 3 = 42
    let async_out = rt
        .block_on(async_world.async_compute_async(&mut async_store, 6, 7))
        .expect("async_compute_async");
    assert_eq!(async_out, 42);
    // Expected 3 yields total: 1 in sync_compute_async->add, 2 in async_compute_async->(add, async_mul)
    assert_eq!(yields.load(Ordering::SeqCst), 3);
}

#[test]
fn path_bindgen_macro_loads_wit_file_from_disk_and_runs_component() {
    struct CalcHost;

    impl disk_calc_bindings::host_ops::Host for CalcHost {
        fn scale(&mut self, p: disk_calc_bindings::host_ops::Pair, factor: u32) -> u32 {
            (p.left + p.right) * factor
        }
    }

    let engine = Engine::new(&Config::new()).expect("engine");
    let comp_bytes = build_disk_calc_component();
    let component = NativeComponent::from_binary(&engine, &comp_bytes).expect("compile calc");

    let mut linker = NativeComponentLinker::<CalcHost>::new(&engine);
    disk_calc_bindings::host_ops::add_to_linker(&mut linker, |h: &mut CalcHost| h)
        .expect("link host-ops");

    let mut store = Store::new(&engine, CalcHost);
    let world = disk_calc_bindings::Calculator::instantiate(&mut store, &component, &linker)
        .expect("instantiate Calculator");

    // compute(3, 4) = scale(Pair { left: 3, right: 4 }, 10) = 70
    assert_eq!(world.compute(&mut store, 3, 4).expect("compute"), 70);
}

#[test]
fn shorthand_string_bindgen_macro_generates_working_types() {
    use wtime_component_host::ComponentVal;

    let item = shorthand_bindings::types::Item {
        id: 7,
        label: "ok".to_owned(),
    };
    let val = ComponentVal::from(item.clone());
    assert_eq!(
        shorthand_bindings::types::Item::try_from(val).expect("roundtrip"),
        item
    );

    let kind = shorthand_bindings::types::Kind::Beta;
    let kval = ComponentVal::from(kind);
    assert_eq!(
        shorthand_bindings::types::Kind::try_from(kval).expect("roundtrip kind"),
        kind
    );
}

fn find_proc_macro_artifact(deps_dir: &Path) -> PathBuf {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(deps_dir).expect("read deps dir").flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_dylib = name.ends_with(".so") || name.ends_with(".dylib") || name.ends_with(".dll");
        if is_dylib && name.contains("wtime_bindgen_macro") {
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, p)| p)
        .expect("locate compiled wtime_bindgen_macro proc-macro dylib in target deps")
}

#[test]
fn malformed_invocations_emit_clean_compile_errors_without_panicking() {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let current_exe = std::env::current_exe().expect("current_exe");
    let deps_dir = current_exe.parent().expect("deps dir");
    let macro_lib = find_proc_macro_artifact(deps_dir);

    let cases: &[(&str, &str, &str)] = &[
        (
            "empty",
            "wtime_bindgen_macro::bindgen!();",
            "expected a WIT string literal",
        ),
        (
            "unknown_key",
            r#"wtime_bindgen_macro::bindgen!({ bogus: true });"#,
            "unknown option `bogus`",
        ),
        (
            "both_inline_and_path",
            r#"wtime_bindgen_macro::bindgen!({ inline: "package a:b;", path: "tests/fixtures/calc.wit" });"#,
            "mutually exclusive",
        ),
        (
            "missing_file",
            r#"wtime_bindgen_macro::bindgen!({ path: "tests/fixtures/does_not_exist.wit" });"#,
            "failed to read WIT file",
        ),
        (
            "invalid_wit",
            r#"wtime_bindgen_macro::bindgen!("this is not valid wit syntax !!!");"#,
            "failed to generate WIT bindings",
        ),
        (
            "unknown_world",
            r#"wtime_bindgen_macro::bindgen!({ inline: "package a:b; world real {}", world: "ghost" });"#,
            "unknown WIT world 'ghost'",
        ),
        (
            "bad_bool",
            r#"wtime_bindgen_macro::bindgen!({ inline: "package a:b;", async_exports: "yes" });"#,
            "expected `true` or `false`",
        ),
        (
            "unicode_raw_string_suffix",
            "wtime_bindgen_macro::bindgen!(r\"world foo {}\"é);",
            "unexpected suffix `é` on raw string literal",
        ),
        (
            "shadowed_compile_error_macro",
            "macro_rules! compile_error { ($($t:tt)*) => {}; }\nwtime_bindgen_macro::bindgen!();",
            "expected a WIT string literal",
        ),
    ];

    let dir = std::env::temp_dir().join(format!(
        "wtime-bindgen-macro-ui-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");

    for &(label, code, expected_diag) in cases {
        let src = dir.join(format!("{label}.rs"));
        fs::write(&src, code).expect("write test case");
        let output = Command::new("rustc")
            .arg("--edition=2024")
            .arg("--crate-type=lib")
            .arg("--emit=metadata")
            .arg("-o")
            .arg(dir.join(format!("{label}.rmeta")))
            .arg("-L")
            .arg(format!("dependency={}", deps_dir.display()))
            .arg("--extern")
            .arg(format!("wtime_bindgen_macro={}", macro_lib.display()))
            .arg(&src)
            .output()
            .expect("spawn rustc");

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "case `{label}` unexpectedly compiled cleanly"
        );
        assert!(
            !stderr.contains("proc macro panicked"),
            "case `{label}` panicked instead of emitting compile_error!:\n{stderr}"
        );
        assert!(
            stderr.contains(expected_diag),
            "case `{label}` expected diagnostic `{expected_diag}`, got:\n{stderr}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

fn find_rlib_artifact(deps_dir: &Path, crate_prefix: &str) -> PathBuf {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(deps_dir).expect("read deps dir").flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".rlib") && name.starts_with(crate_prefix) {
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, p)| p)
        .unwrap_or_else(|| panic!("locate compiled {crate_prefix}*.rlib in target deps"))
}

#[test]
fn relative_wit_path_without_cargo_manifest_dir_resolves_consistently_with_include_bytes() {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let current_exe = std::env::current_exe().expect("current_exe");
    let deps_dir = current_exe.parent().expect("deps dir");
    let macro_lib = find_proc_macro_artifact(deps_dir);
    let host_rlib = find_rlib_artifact(deps_dir, "libwtime_component_host");

    let work_dir = std::env::temp_dir().join(format!(
        "wtime-bindgen-macro-relpath-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&work_dir);
    let wit_dir = work_dir.join("wit_files");
    let src_dir = work_dir.join("nested").join("src");
    fs::create_dir_all(&wit_dir).expect("create wit_dir");
    fs::create_dir_all(&src_dir).expect("create src_dir");

    fs::write(
        wit_dir.join("demo.wit"),
        "package demo:rel@0.1.0;\ninterface types { record pt { x: u32, y: u32 } }\n",
    )
    .expect("write wit");

    // Source file is inside `nested/src/`, whereas `path: "wit_files/demo.wit"` is relative to
    // `current_dir` (`work_dir`). Without resolving once to an absolute path, `include_bytes!`
    // would look in `nested/src/wit_files/demo.wit` and fail to compile!
    let src_file = src_dir.join("lib.rs");
    fs::write(
        &src_file,
        r#"
            pub mod generated {
                wtime_bindgen_macro::bindgen!({
                    path: "wit_files/demo.wit",
                    module_prefix: "wtime_component_host",
                });
            }
        "#,
    )
    .expect("write lib.rs");

    let output = Command::new("rustc")
        .current_dir(&work_dir)
        .env_remove("CARGO_MANIFEST_DIR")
        .arg("--edition=2024")
        .arg("--crate-type=lib")
        .arg("--emit=metadata")
        .arg("-o")
        .arg(work_dir.join("relpath.rmeta"))
        .arg("-L")
        .arg(format!("dependency={}", deps_dir.display()))
        .arg("--extern")
        .arg(format!("wtime_bindgen_macro={}", macro_lib.display()))
        .arg("--extern")
        .arg(format!("wtime_component_host={}", host_rlib.display()))
        .arg(&src_file)
        .output()
        .expect("spawn rustc");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "relative WIT path without CARGO_MANIFEST_DIR failed to compile:\n{stderr}"
    );
    let _ = fs::remove_dir_all(&work_dir);
}

#[test]
fn multi_file_wit_directory_and_guest_macro_expand_cleanly() {
    use wtime_component_host::ComponentVal;

    // Host-side bindings expanded directly from `tests/fixtures/multi_wit/` + `deps/`.
    let tag = multi_wit_dir_bindings::api::Tag {
        id: 42,
        name: "alpha".to_owned(),
    };
    let val = ComponentVal::from(tag.clone());
    assert_eq!(
        multi_wit_dir_bindings::api::Tag::try_from(val).expect("tag roundtrip"),
        tag
    );
    assert_eq!(
        multi_wit_dir_bindings::api::INTERFACE_NAME,
        "demo:multi/api@0.1.0"
    );

    // Guest-side macro expansion (`guest: true`) over the same multi-file directory compiled with
    // `rustc --target=wasm32-unknown-unknown --crate-type=cdylib -D warnings` (zero extra deps!).
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let current_exe = std::env::current_exe().expect("current_exe");
    let deps_dir = current_exe.parent().expect("deps dir");
    let macro_lib = find_proc_macro_artifact(deps_dir);

    let work_dir = std::env::temp_dir().join(format!(
        "wtime-bindgen-macro-guest-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).expect("create work_dir");

    let src_file = work_dir.join("guest.rs");
    let wasm_out = work_dir.join("guest.wasm");
    fs::write(
        &src_file,
        r#"
            wtime_bindgen_macro::bindgen!({
                path: "tests/fixtures/multi_wit",
                world: "app",
                guest: true,
            });

            struct MyApp;

            impl Guest for MyApp {
                fn format_tag(t: Tag) -> String {
                    api::describe(t)
                }
            }

            export!(MyApp);
        "#,
    )
    .expect("write guest.rs");

    let output = Command::new("rustc")
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .arg("--edition=2024")
        .arg("--crate-type=cdylib")
        .arg("--target=wasm32-unknown-unknown")
        .arg("-D")
        .arg("warnings")
        .arg("-o")
        .arg(&wasm_out)
        .arg("-L")
        .arg(format!("dependency={}", deps_dir.display()))
        .arg("--extern")
        .arg(format!("wtime_bindgen_macro={}", macro_lib.display()))
        .arg(&src_file)
        .output()
        .expect("spawn rustc for guest macro");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "guest: true macro over multi-file wit/ failed to compile on wasm32:\n{stderr}"
    );
    let bytes = fs::read(&wasm_out).expect("read guest.wasm");
    assert!(bytes.starts_with(&[0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]));
    let _ = fs::remove_dir_all(&work_dir);
}
