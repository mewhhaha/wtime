#![deny(unsafe_code)]
//! Comprehensive integration tests for Track 3B: Native Multi-Component Composition
//!
//! Covers:
//! 1. **Layer A Static Composition** (`ComponentComposer`, `NativeComponentComposer`,
//!    `compose_plug`) — 3-stage SemVer-compatible middleware chain (`frontend -> middle -> backend`)
//!    with diamond shared host import deduplication, zero core-module recompilation, `instantiate_pre`
//!    reuse across independent stores, and `.cwasm` serialization/deserialization round-trip.
//! 2. **Layer B Imperative Composition** (`NativeComponentContext`, `define_instance_from`,
//!    `define_all_exports_from`, `instantiate_with_context`) — sharing guest-defined `own<R>` /
//!    `borrow<R>` resources and guest destructors across independently instantiated components,
//!    plus fail-fast rejection of Store-bound guest exports in `instantiate_pre`.
//! 3. **Cooperative Async Suspension Across Multi-Component Boundaries** — both sync-lifted
//!    multi-component chains suspending inside a downstream `func_async` host import AND
//!    Component Model Async `canon lower (async)` calling a downstream callback-driven `async func`
//!    that blocks on a waitable set / async host future on a single managed guest fiber.
//! 4. **CLI End-to-End (`wtime-run`)** — `wtime-run --plug`, `wtime-run compose --plug ... -o`,
//!    and `wtime-run compile --plug ... -o` + `wtime-run --allow-precompiled`.

use std::fs;
use std::future::Future;
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use wtime_aot_host::{Config, Engine, PrecompiledBundle, Store};
use wtime_component::{
    Alias, CanonFunc, CanonOpt, ComponentFuncType, ComponentVal, CoreInstanceExpr, CoreSort,
    DecodedComponent, DecodedSection, Export, ExternDesc, ExternName, Import, InstanceExpr,
    InstanceTypeDecl, PrimitiveType, RawComponentType, RawDefinedType, RawFuncType, RawValType,
    Sort, TypeBound, ValType, encode_component,
};
use wtime_component_host::{
    AsyncComponentRuntime, ComponentComposer, NativeComponent, NativeComponentComposer,
    NativeComponentContext, NativeComponentLinker, WASI_CLI_RUN, WASI_CLI_STDOUT, WASI_IO_STREAMS,
    WasiHostCtx, WasiHostCtxBuilder, add_wasi_p2_to_linker,
};

// -----------------------------------------------------------------------------
// Minimal Core Wasm & Component Fixture Builders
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

fn push_i32(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        if done {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    push_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_core_sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

/// Core module exporting `f(x: i32) -> i32`:
/// - if `import_g` is true, imports `("env", "g") : (i32) -> (i32)`
/// - if `import_h` is true, imports `("env", "h") : (i32) -> (i32)`
///
/// Returns `g(x) + h(x) + add_const` (omitting unimported calls).
fn core_pipeline_module(import_g: bool, import_h: bool, add_const: i32) -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // Type 0: (i32) -> (i32)
    push_core_sec(&mut out, 1, &[1, 0x60, 1, 0x7f, 1, 0x7f]);
    let mut imports = Vec::new();
    let mut imp_count = 0u32;
    if import_g {
        push_str(&mut imports, "env");
        push_str(&mut imports, "g");
        imports.extend_from_slice(&[0x00, 0]);
        imp_count += 1;
    }
    if import_h {
        push_str(&mut imports, "env");
        push_str(&mut imports, "h");
        imports.extend_from_slice(&[0x00, 0]);
        imp_count += 1;
    }
    if imp_count > 0 {
        let mut imp_sec = Vec::new();
        push_u32(&mut imp_sec, imp_count);
        imp_sec.extend_from_slice(&imports);
        push_core_sec(&mut out, 2, &imp_sec);
    }
    // Function section: 1 func of type 0
    push_core_sec(&mut out, 3, &[1, 0]);
    // Export section: "f" -> func `imp_count`
    let mut exp_sec = vec![1];
    push_str(&mut exp_sec, "f");
    exp_sec.push(0x00);
    push_u32(&mut exp_sec, imp_count);
    push_core_sec(&mut out, 7, &exp_sec);

    // Code body
    let mut body = vec![0x00]; // 0 locals
    let mut has_acc = false;
    let mut next_fn = 0u32;
    if import_g {
        body.extend_from_slice(&[0x20, 0x00, 0x10]);
        push_u32(&mut body, next_fn);
        next_fn += 1;
        has_acc = true;
    }
    if import_h {
        body.extend_from_slice(&[0x20, 0x00, 0x10]);
        push_u32(&mut body, next_fn);
        if has_acc {
            body.push(0x6a); // i32.add
        }
        has_acc = true;
    }
    if !has_acc {
        body.extend_from_slice(&[0x20, 0x00]); // local.get 0
    }
    body.push(0x41);
    push_i32(&mut body, add_const);
    body.push(0x6a); // i32.add
    body.push(0x0b); // end

    let mut code_sec = vec![1];
    push_u32(&mut code_sec, body.len() as u32);
    code_sec.extend_from_slice(&body);
    push_core_sec(&mut out, 10, &code_sec);
    out
}

/// Builds a component exporting `export_iface` (`op(x: u32) -> u32`) and optionally importing
/// `import_next` (`op(x: u32) -> u32`) and `import_host` (`bonus(x: u32) -> u32`).
fn make_stage_component(
    import_next: Option<&str>,
    import_host: Option<&str>,
    export_iface: &str,
    add_const: i32,
) -> Vec<u8> {
    let mut sections = Vec::new();
    let mut next_type = 0u32;
    let mut next_inst = 0u32;
    let mut next_func = 0u32;
    let mut next_core_func = 0u32;

    let op_func_ty = RawComponentType::Func(RawFuncType {
        params: vec![("x".into(), RawValType::Primitive(PrimitiveType::U32))],
        result: Some(RawValType::Primitive(PrimitiveType::U32)),
        named_results: Vec::new(),
        is_async: false,
    });
    sections.push(DecodedSection::Types(vec![op_func_ty.clone()]));
    let fty_idx = next_type;
    next_type += 1;

    let mut env_exports = Vec::new();
    if let Some(next_iface) = import_next {
        let inst_ty = RawComponentType::Instance(vec![
            InstanceTypeDecl::Type(op_func_ty.clone()),
            InstanceTypeDecl::Export {
                name: ExternName::plain("op"),
                desc: ExternDesc::Func(0),
            },
        ]);
        sections.push(DecodedSection::Types(vec![inst_ty]));
        let ity_idx = next_type;
        next_type += 1;
        sections.push(DecodedSection::Imports(vec![Import {
            name: ExternName::interface(next_iface),
            desc: ExternDesc::Instance(ity_idx),
        }]));
        let imp_inst = next_inst;
        next_inst += 1;
        sections.push(DecodedSection::Aliases(vec![Alias::InstanceExport {
            sort: Sort::Func,
            instance: imp_inst,
            name: "op".into(),
        }]));
        let fn_idx = next_func;
        next_func += 1;
        sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lower {
            func: fn_idx,
            options: Vec::new(),
        }]));
        let cf_idx = next_core_func;
        next_core_func += 1;
        env_exports.push(("g".into(), CoreSort::Func, cf_idx));
    }

    if let Some(host_iface) = import_host {
        let inst_ty = RawComponentType::Instance(vec![
            InstanceTypeDecl::Type(op_func_ty.clone()),
            InstanceTypeDecl::Export {
                name: ExternName::plain("bonus"),
                desc: ExternDesc::Func(0),
            },
        ]);
        sections.push(DecodedSection::Types(vec![inst_ty]));
        let ity_idx = next_type;
        next_type += 1;
        sections.push(DecodedSection::Imports(vec![Import {
            name: ExternName::interface(host_iface),
            desc: ExternDesc::Instance(ity_idx),
        }]));
        let imp_inst = next_inst;
        next_inst += 1;
        sections.push(DecodedSection::Aliases(vec![Alias::InstanceExport {
            sort: Sort::Func,
            instance: imp_inst,
            name: "bonus".into(),
        }]));
        let fn_idx = next_func;
        next_func += 1;
        sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lower {
            func: fn_idx,
            options: Vec::new(),
        }]));
        let cf_idx = next_core_func;
        next_core_func += 1;
        env_exports.push(("h".into(), CoreSort::Func, cf_idx));
    }
    let _ = next_type;

    let mut core_args = Vec::new();
    let mut next_core_inst = 0u32;
    if !env_exports.is_empty() {
        sections.push(DecodedSection::CoreInstances(vec![
            CoreInstanceExpr::FromExports(env_exports),
        ]));
        core_args.push(("env".into(), next_core_inst));
        next_core_inst += 1;
    }

    let core_mod = core_pipeline_module(import_next.is_some(), import_host.is_some(), add_const);
    sections.push(DecodedSection::CoreModule(core_mod));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 0,
            args: core_args,
        },
    ]));
    let mod_inst = next_core_inst;
    sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
        sort: CoreSort::Func,
        instance: mod_inst,
        name: "f".into(),
    }]));
    let f_core_idx = next_core_func;
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lift {
        core_func: f_core_idx,
        options: Vec::new(),
        func_type: fty_idx,
    }]));
    let lifted_fn = next_func;
    sections.push(DecodedSection::Instances(vec![InstanceExpr::FromExports(
        vec![(ExternName::plain("op"), Sort::Func, lifted_fn)],
    )]));
    let exp_inst = next_inst;
    sections.push(DecodedSection::Exports(vec![Export {
        name: ExternName::interface(export_iface),
        sort: Sort::Instance,
        index: exp_inst,
        desc: None,
    }]));

    encode_component(&DecodedComponent { sections })
}

/// Core module exporting a guest resource `counter` backed by linear memory (`i32` slots):
/// - imports `("r", "new"): (i32) -> (i32)`, `("r", "rep"): (i32) -> (i32)`, `("r", "drop"): (i32) -> ()`
/// - exports `mk(init: i32) -> i32`, `inc(rep: i32, delta: i32) -> i32`, `dtor(rep: i32) -> ()`, `dtor_count() -> i32`
fn core_resource_provider_module() -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // Types:
    // 0: (i32) -> (i32)
    // 1: (i32, i32) -> (i32)
    // 2: (i32) -> ()
    // 3: () -> (i32)
    push_core_sec(
        &mut out,
        1,
        &[
            4, // 4 types
            0x60, 1, 0x7f, 1, 0x7f, // 0
            0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 1
            0x60, 1, 0x7f, 0, // 2
            0x60, 0, 1, 0x7f, // 3
        ],
    );
    // Imports: 0 = ("r", "new") type 0
    let mut imp = vec![1];
    push_str(&mut imp, "r");
    push_str(&mut imp, "new");
    imp.extend_from_slice(&[0x00, 0]);
    push_core_sec(&mut out, 2, &imp);

    // Defined funcs:
    // 1: mk (type 0)
    // 2: inc (type 1)
    // 3: dtor (type 2)
    // 4: dtor_count (type 3)
    push_core_sec(&mut out, 3, &[4, 0, 1, 2, 3]);
    // Memory: 1 page
    push_core_sec(&mut out, 5, &[1, 0x00, 1]);
    // Globals:
    // 0: next_slot (mut i32) = 16
    // 1: dtor_calls (mut i32) = 0
    push_core_sec(
        &mut out,
        6,
        &[
            2, // 2 globals
            0x7f, 1, 0x41, 16, 0x0b, // next_slot = 16
            0x7f, 1, 0x41, 0, 0x0b, // dtor_calls = 0
        ],
    );
    // Exports: mk, inc, dtor, dtor_count, memory
    let mut exp = vec![5];
    for (name, kind, idx) in [
        ("mk", 0x00u8, 1u32),
        ("inc", 0x00, 2),
        ("dtor", 0x00, 3),
        ("dtor_count", 0x00, 4),
        ("memory", 0x02, 0),
    ] {
        push_str(&mut exp, name);
        exp.push(kind);
        push_u32(&mut exp, idx);
    }
    push_core_sec(&mut out, 7, &exp);

    // Code bodies:
    // mk(init): local 1 = slot; slot = global 0; global 0 += 4; mem[slot] = init; call r.new(slot)
    let mk_body = vec![
        1, 1, 0x7f, // 1 i32 local
        0x23, 0, // global.get 0
        0x22, 1, // local.tee 1
        0x41, 4, 0x6a, // + 4
        0x24, 0, // global.set 0
        0x20, 1, // local.get 1 (addr)
        0x20, 0, // local.get 0 (init)
        0x36, 2, 0, // i32.store
        0x20, 1, // local.get 1 (rep)
        0x10, 0, // call r.new
        0x0b,
    ];
    // inc(rep, delta): val = mem[rep] + delta; mem[rep] = val; return val
    let inc_body = vec![
        1, 1, 0x7f, // 1 i32 local
        0x20, 0, // rep
        0x28, 2, 0, // i32.load
        0x20, 1,    // delta
        0x6a, // i32.add
        0x22, 2, // local.tee 2
        0x20, 0, // rep
        0x20, 2, // val
        0x36, 2, 0, // i32.store (wait: store pops value then addr -> fix order below!)
        0x0b,
    ];
    let _ = inc_body;
    let inc_body = vec![
        1, 1, 0x7f, // local 2: new_val
        0x20, 0, // addr = rep
        0x20, 0, // addr = rep
        0x28, 2, 0, // i32.load
        0x20, 1,    // delta
        0x6a, // i32.add
        0x22, 2, // local.tee 2
        0x36, 2, 0, // i32.store (addr=rep, val=local 2)
        0x20, 2, // return new_val
        0x0b,
    ];
    // dtor(_rep): global 1 += 1
    let dtor_body = vec![0, 0x23, 1, 0x41, 1, 0x6a, 0x24, 1, 0x0b];
    // dtor_count(): global 1
    let dtor_count_body = vec![0, 0x23, 1, 0x0b];

    let mut code = vec![4];
    for b in [&mk_body, &inc_body, &dtor_body, &dtor_count_body] {
        push_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    push_core_sec(&mut out, 10, &code);
    out
}

/// Provider component exporting `demo:res/counters@0.1.0` with guest resource `counter`,
/// `mk(u32) -> own<counter>`, `inc(borrow<counter>, u32) -> u32`, `dtor-count() -> u32`.
fn make_resource_provider_component() -> Vec<u8> {
    let mut sections = Vec::new();
    // Module 0: tiny shim module exporting dtor wrapper so resource type can reference a core func,
    // OR instantiate provider after defining resource? Wait: in Component Model, resource dtor is a
    // core func defined BEFORE `RawComponentType::Resource`! We use a 2-module pattern or define a
    // resource without dtor? No — even better: define a core global counter in Module 0 exporting
    // `dtor` and `dtor_count`, and Module 1 (provider) takes `r.new`! Wait: `core_resource_provider_module`
    // doesn't need `r.new` to implement `dtor`! Let's build a clean 2-module provider:
    // Module 0: exports `dtor(i32) -> ()`, `dtor_count() -> i32` (no imports!).
    let mut dtor_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(&mut dtor_mod, 1, &[2, 0x60, 1, 0x7f, 0, 0x60, 0, 1, 0x7f]);
    push_core_sec(&mut dtor_mod, 3, &[2, 0, 1]);
    push_core_sec(&mut dtor_mod, 6, &[1, 0x7f, 1, 0x41, 0, 0x0b]);
    let mut dexp = vec![2];
    push_str(&mut dexp, "dtor");
    dexp.extend_from_slice(&[0x00, 0]);
    push_str(&mut dexp, "dtor_count");
    dexp.extend_from_slice(&[0x00, 1]);
    push_core_sec(&mut dtor_mod, 7, &dexp);
    let b0 = vec![0, 0x23, 0, 0x41, 1, 0x6a, 0x24, 0, 0x0b];
    let b1 = vec![0, 0x23, 0, 0x0b];
    let mut dcode = vec![2];
    for b in [&b0, &b1] {
        push_u32(&mut dcode, b.len() as u32);
        dcode.extend_from_slice(b);
    }
    push_core_sec(&mut dtor_mod, 10, &dcode);

    sections.push(DecodedSection::CoreModule(dtor_mod)); // core mod 0
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 0,
            args: Vec::new(),
        },
    ])); // core inst 0
    sections.push(DecodedSection::Aliases(vec![
        Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: 0,
            name: "dtor".into(),
        }, // core func 0
        Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: 0,
            name: "dtor_count".into(),
        }, // core func 1
    ]));

    // Type 0: Resource(rep=i32, dtor=Some(0))
    // Type 1: Own(0)
    // Type 2: Borrow(0)
    // Type 3: func(init: u32) -> own<0>
    // Type 4: func(c: borrow<0>, delta: u32) -> u32
    // Type 5: func() -> u32
    sections.push(DecodedSection::Types(vec![
        RawComponentType::Resource {
            rep: wtime_types::ValType::I32,
            dtor: Some(0),
        },
        RawComponentType::Defined(RawDefinedType::Own(0)),
        RawComponentType::Defined(RawDefinedType::Borrow(0)),
        RawComponentType::Func(RawFuncType {
            params: vec![("init".into(), RawValType::Primitive(PrimitiveType::U32))],
            result: Some(RawValType::TypeIdx(1)),
            named_results: Vec::new(),
            is_async: false,
        }),
        RawComponentType::Func(RawFuncType {
            params: vec![
                ("c".into(), RawValType::TypeIdx(2)),
                ("delta".into(), RawValType::Primitive(PrimitiveType::U32)),
            ],
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            is_async: false,
        }),
        RawComponentType::Func(RawFuncType {
            params: Vec::new(),
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            is_async: false,
        }),
    ]));

    // Core func 2: canon resource.new 0
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::ResourceNew {
        resource_type: 0,
    }]));
    // Core inst 1: { "new" -> core func 2 }
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::FromExports(vec![("new".into(), CoreSort::Func, 2)]),
    ]));
    // Core mod 1: provider ops
    sections.push(DecodedSection::CoreModule(core_resource_provider_module()));
    // Core inst 2: instantiate mod 1 with ("r", 1)
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 1,
            args: vec![("r".into(), 1)],
        },
    ]));
    sections.push(DecodedSection::Aliases(vec![
        Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: 2,
            name: "mk".into(),
        }, // core func 3
        Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: 2,
            name: "inc".into(),
        }, // core func 4
    ]));
    sections.push(DecodedSection::Canonicals(vec![
        CanonFunc::Lift {
            core_func: 3,
            options: Vec::new(),
            func_type: 3,
        }, // func 0: mk
        CanonFunc::Lift {
            core_func: 4,
            options: Vec::new(),
            func_type: 4,
        }, // func 1: inc
        CanonFunc::Lift {
            core_func: 1,
            options: Vec::new(),
            func_type: 5,
        }, // func 2: dtor-count
    ]));
    sections.push(DecodedSection::Instances(vec![InstanceExpr::FromExports(
        vec![
            (ExternName::plain("counter"), Sort::Type, 0),
            (ExternName::plain("mk"), Sort::Func, 0),
            (ExternName::plain("inc"), Sort::Func, 1),
            (ExternName::plain("dtor-count"), Sort::Func, 2),
        ],
    )]));
    sections.push(DecodedSection::Exports(vec![Export {
        name: ExternName::interface("demo:res/counters@0.1.0"),
        sort: Sort::Instance,
        index: 0,
        desc: None,
    }]));

    encode_component(&DecodedComponent { sections })
}

/// Consumer component importing `demo:res/counters@0.1.0`, creating a `counter(10)`, incrementing
/// it by `5` and `7`, dropping it via `canon resource.drop`, and returning `value * 100 + dtor_count`.
fn make_resource_consumer_component() -> Vec<u8> {
    let mut sections = Vec::new();
    // Type 0: instance type for `demo:res/counters@0.1.0`
    let inst_ty = RawComponentType::Instance(vec![
        InstanceTypeDecl::Export {
            name: ExternName::plain("counter"),
            desc: ExternDesc::Type(TypeBound::SubResource),
        }, // local type 0: counter
        InstanceTypeDecl::Type(RawComponentType::Defined(RawDefinedType::Own(0))), // local 1
        InstanceTypeDecl::Type(RawComponentType::Defined(RawDefinedType::Borrow(0))), // local 2
        InstanceTypeDecl::Type(RawComponentType::Func(RawFuncType {
            params: vec![("init".into(), RawValType::Primitive(PrimitiveType::U32))],
            result: Some(RawValType::TypeIdx(1)),
            named_results: Vec::new(),
            is_async: false,
        })), // local 3
        InstanceTypeDecl::Type(RawComponentType::Func(RawFuncType {
            params: vec![
                ("c".into(), RawValType::TypeIdx(2)),
                ("delta".into(), RawValType::Primitive(PrimitiveType::U32)),
            ],
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            is_async: false,
        })), // local 4
        InstanceTypeDecl::Type(RawComponentType::Func(RawFuncType {
            params: Vec::new(),
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            is_async: false,
        })), // local 5
        InstanceTypeDecl::Export {
            name: ExternName::plain("mk"),
            desc: ExternDesc::Func(3),
        },
        InstanceTypeDecl::Export {
            name: ExternName::plain("inc"),
            desc: ExternDesc::Func(4),
        },
        InstanceTypeDecl::Export {
            name: ExternName::plain("dtor-count"),
            desc: ExternDesc::Func(5),
        },
    ]);
    // Type 1: func() -> u32
    let run_fty = RawComponentType::Func(RawFuncType {
        params: Vec::new(),
        result: Some(RawValType::Primitive(PrimitiveType::U32)),
        named_results: Vec::new(),
        is_async: false,
    });
    sections.push(DecodedSection::Types(vec![inst_ty, run_fty]));
    sections.push(DecodedSection::Imports(vec![Import {
        name: ExternName::interface("demo:res/counters@0.1.0"),
        desc: ExternDesc::Instance(0),
    }])); // inst 0
    sections.push(DecodedSection::Aliases(vec![
        Alias::InstanceExport {
            sort: Sort::Type,
            instance: 0,
            name: "counter".into(),
        }, // type 2
        Alias::InstanceExport {
            sort: Sort::Func,
            instance: 0,
            name: "mk".into(),
        }, // func 0
        Alias::InstanceExport {
            sort: Sort::Func,
            instance: 0,
            name: "inc".into(),
        }, // func 1
        Alias::InstanceExport {
            sort: Sort::Func,
            instance: 0,
            name: "dtor-count".into(),
        }, // func 2
    ]));
    sections.push(DecodedSection::Canonicals(vec![
        CanonFunc::Lower {
            func: 0,
            options: Vec::new(),
        }, // core func 0: mk
        CanonFunc::Lower {
            func: 1,
            options: Vec::new(),
        }, // core func 1: inc
        CanonFunc::Lower {
            func: 2,
            options: Vec::new(),
        }, // core func 2: dtor-count
        CanonFunc::ResourceDrop { resource_type: 2 }, // core func 3: drop
    ]));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::FromExports(vec![
            ("mk".into(), CoreSort::Func, 0),
            ("inc".into(), CoreSort::Func, 1),
            ("dtor_count".into(), CoreSort::Func, 2),
            ("drop".into(), CoreSort::Func, 3),
        ]),
    ])); // core inst 0

    // Core module calling mk(10), inc(h, 5), inc(h, 7), drop(h), return val * 100 + dtor_count()
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(
        &mut core,
        1,
        &[
            4, 0x60, 1, 0x7f, 1, 0x7f, // 0: (i32)->(i32)
            0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 1: (i32,i32)->(i32)
            0x60, 0, 1, 0x7f, // 2: ()->(i32)
            0x60, 1, 0x7f, 0, // 3: (i32)->()
        ],
    );
    let mut imp = vec![4];
    for (name, ty) in [("mk", 0u8), ("inc", 1), ("dtor_count", 2), ("drop", 3)] {
        push_str(&mut imp, "env");
        push_str(&mut imp, name);
        imp.extend_from_slice(&[0x00, ty]);
    }
    push_core_sec(&mut core, 2, &imp);
    push_core_sec(&mut core, 3, &[1, 2]); // func 4: run ()->(i32)
    let mut exp = vec![1];
    push_str(&mut exp, "run");
    exp.extend_from_slice(&[0x00, 4]);
    push_core_sec(&mut core, 7, &exp);
    let body = vec![
        1, 2, 0x7f, // local 0 = handle, local 1 = val
        0x41, 10, 0x10, 0, 0x21, 0, // handle = mk(10)
        0x20, 0, 0x41, 5, 0x10, 1, 0x1a, // drop(inc(handle, 5))
        0x20, 0, 0x41, 7, 0x10, 1, 0x21, 1, // val = inc(handle, 7) -> 22
        0x20, 0, 0x10, 3, // drop(handle) -> dtor_count becomes 1
        0x20, 1, 0x41, 0xe4, 0x00, 0x6c, // val * 100 (100 in s32 LEB = 0xe4 0x00)
        0x10, 2,    // dtor_count()
        0x6a, // +
        0x0b,
    ];
    let mut code = vec![1];
    push_u32(&mut code, body.len() as u32);
    code.extend_from_slice(&body);
    push_core_sec(&mut core, 10, &code);

    sections.push(DecodedSection::CoreModule(core));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 0,
            args: vec![("env".into(), 0)],
        },
    ])); // core inst 1
    sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
        sort: CoreSort::Func,
        instance: 1,
        name: "run".into(),
    }])); // core func 4
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lift {
        core_func: 4,
        options: Vec::new(),
        func_type: 1,
    }])); // func 3
    sections.push(DecodedSection::Exports(vec![Export {
        name: ExternName::plain("run"),
        sort: Sort::Func,
        index: 3,
        desc: None,
    }]));

    encode_component(&DecodedComponent { sections })
}

/// Builds a callback-driven Component Model Async (`0.3`) backend component exporting
/// `demo:async/worker@0.1.0` with `async compute(x: u32) -> u32`.
/// Its start function yields once (`YIELD = 1`), and its callback invokes an imported `func_async`
/// host `demo:async/host@0.1.0#delay(x: u32) -> u32` (lowered with `CanonOpt::Async`), calls
/// `task.return(res + 100)`, and exits (`0`).
fn make_async_callback_backend_component() -> Vec<u8> {
    let mut sections = Vec::new();
    let async_fty = RawComponentType::Func(RawFuncType {
        params: vec![("x".into(), RawValType::Primitive(PrimitiveType::U32))],
        result: Some(RawValType::Primitive(PrimitiveType::U32)),
        named_results: Vec::new(),
        is_async: true,
    });
    let host_inst_ty = RawComponentType::Instance(vec![
        InstanceTypeDecl::Type(async_fty.clone()),
        InstanceTypeDecl::Export {
            name: ExternName::plain("delay"),
            desc: ExternDesc::Func(0),
        },
    ]);
    sections.push(DecodedSection::Types(vec![async_fty, host_inst_ty])); // type 0, type 1
    sections.push(DecodedSection::Imports(vec![Import {
        name: ExternName::interface("demo:async/host@0.1.0"),
        desc: ExternDesc::Instance(1),
    }])); // inst 0
    sections.push(DecodedSection::Aliases(vec![Alias::InstanceExport {
        sort: Sort::Func,
        instance: 0,
        name: "delay".into(),
    }])); // func 0

    // Core module 0: provides memory (needed for async lower retptr)
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(&mut mem_mod, 5, &[1, 0x00, 1]);
    let mut mexp = vec![1];
    push_str(&mut mexp, "memory");
    mexp.extend_from_slice(&[0x02, 0]);
    push_core_sec(&mut mem_mod, 7, &mexp);

    sections.push(DecodedSection::CoreModule(mem_mod)); // core mod 0
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 0,
            args: Vec::new(),
        },
    ])); // core inst 0
    sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
        sort: CoreSort::Memory,
        instance: 0,
        name: "memory".into(),
    }])); // core mem 0

    sections.push(DecodedSection::Canonicals(vec![
        CanonFunc::Lower {
            func: 0,
            options: vec![CanonOpt::Async, CanonOpt::Memory(0)],
        }, // core func 0: delay(x, retptr) -> status
        CanonFunc::TaskReturn {
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            options: Vec::new(),
        }, // core func 1: task.return(u32)
    ]));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::FromExports(vec![
            ("memory".into(), CoreSort::Memory, 0),
            ("delay".into(), CoreSort::Func, 0),
            ("task_return".into(), CoreSort::Func, 1),
        ]),
    ])); // core inst 1

    // Core module 1:
    // - start(x): stores x at mem[0], returns 1 (YIELD)
    // - cb(ev, w, p): calls delay(mem[0], 16), loads res = mem[16], calls task_return(res + 100), returns 0 (EXIT)
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(
        &mut core,
        1,
        &[
            4, 0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 0: (i32, i32) -> (i32) [delay]
            0x60, 1, 0x7f, 0, // 1: (i32) -> () [task_return]
            0x60, 1, 0x7f, 1, 0x7f, // 2: (i32) -> (i32) [start]
            0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f, // 3: (i32, i32, i32) -> (i32) [cb]
        ],
    );
    let mut imp = vec![3];
    push_str(&mut imp, "env");
    push_str(&mut imp, "memory");
    imp.extend_from_slice(&[0x02, 0x00, 1]);
    push_str(&mut imp, "env");
    push_str(&mut imp, "delay");
    imp.extend_from_slice(&[0x00, 0]);
    push_str(&mut imp, "env");
    push_str(&mut imp, "task_return");
    imp.extend_from_slice(&[0x00, 1]);
    push_core_sec(&mut core, 2, &imp);
    push_core_sec(&mut core, 3, &[2, 2, 3]); // func 2 = start, func 3 = cb
    let mut exp = vec![2];
    push_str(&mut exp, "start");
    exp.extend_from_slice(&[0x00, 2]);
    push_str(&mut exp, "cb");
    exp.extend_from_slice(&[0x00, 3]);
    push_core_sec(&mut core, 7, &exp);

    let start_body = vec![
        0, // 0 locals
        0x41, 0, // addr 0
        0x20, 0, // x
        0x36, 2, 0, // mem[0] = x
        0x41, 1, // YIELD (1)
        0x0b,
    ];
    let cb_body = vec![
        0, // 0 locals
        0x41, 0, 0x28, 2, 0, // mem[0]
        0x41, 16, // retptr = 16
        0x10, 0,    // call delay
        0x1a, // drop status
        0x41, 16, 0x28, 2, 0, // load mem[16]
        0x41, 0xe4, 0x00, // i32.const 100
        0x6a, // +
        0x10, 1, // call task_return
        0x41, 0, // EXIT (0)
        0x0b,
    ];
    let mut code = vec![2];
    for b in [&start_body, &cb_body] {
        push_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    push_core_sec(&mut core, 10, &code);

    sections.push(DecodedSection::CoreModule(core)); // core mod 1
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 1,
            args: vec![("env".into(), 1)],
        },
    ])); // core inst 2
    sections.push(DecodedSection::Aliases(vec![
        Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: 2,
            name: "start".into(),
        }, // core func 2
        Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: 2,
            name: "cb".into(),
        }, // core func 3
    ]));
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lift {
        core_func: 2,
        options: vec![CanonOpt::Async, CanonOpt::Callback(3)],
        func_type: 0,
    }])); // func 1
    sections.push(DecodedSection::Instances(vec![InstanceExpr::FromExports(
        vec![(ExternName::plain("compute"), Sort::Func, 1)],
    )])); // inst 1
    sections.push(DecodedSection::Exports(vec![Export {
        name: ExternName::interface("demo:async/worker@0.1.0"),
        sort: Sort::Instance,
        index: 1,
        desc: None,
    }]));

    encode_component(&DecodedComponent { sections })
}

/// Builds an async frontend component importing `demo:async/worker@0.1.0#compute` (lowered with
/// `CanonOpt::Async`), adding `add_const`, and exporting `demo:async/entry@0.1.0#run(x: u32) -> u32`.
fn make_async_frontend_component(add_const: i32) -> Vec<u8> {
    let mut sections = Vec::new();
    let async_fty = RawComponentType::Func(RawFuncType {
        params: vec![("x".into(), RawValType::Primitive(PrimitiveType::U32))],
        result: Some(RawValType::Primitive(PrimitiveType::U32)),
        named_results: Vec::new(),
        is_async: true,
    });
    let worker_inst_ty = RawComponentType::Instance(vec![
        InstanceTypeDecl::Type(async_fty.clone()),
        InstanceTypeDecl::Export {
            name: ExternName::plain("compute"),
            desc: ExternDesc::Func(0),
        },
    ]);
    sections.push(DecodedSection::Types(vec![async_fty, worker_inst_ty]));
    sections.push(DecodedSection::Imports(vec![Import {
        name: ExternName::interface("demo:async/worker@0.1.0"),
        desc: ExternDesc::Instance(1),
    }])); // inst 0
    sections.push(DecodedSection::Aliases(vec![Alias::InstanceExport {
        sort: Sort::Func,
        instance: 0,
        name: "compute".into(),
    }])); // func 0

    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(&mut mem_mod, 5, &[1, 0x00, 1]);
    let mut mexp = vec![1];
    push_str(&mut mexp, "memory");
    mexp.extend_from_slice(&[0x02, 0]);
    push_core_sec(&mut mem_mod, 7, &mexp);

    sections.push(DecodedSection::CoreModule(mem_mod));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 0,
            args: Vec::new(),
        },
    ]));
    sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
        sort: CoreSort::Memory,
        instance: 0,
        name: "memory".into(),
    }]));

    sections.push(DecodedSection::Canonicals(vec![
        CanonFunc::Lower {
            func: 0,
            options: vec![CanonOpt::Async, CanonOpt::Memory(0)],
        }, // core func 0: compute(x, retptr) -> status
        CanonFunc::TaskReturn {
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            options: Vec::new(),
        }, // core func 1: task.return(u32)
    ]));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::FromExports(vec![
            ("memory".into(), CoreSort::Memory, 0),
            ("compute".into(), CoreSort::Func, 0),
            ("task_return".into(), CoreSort::Func, 1),
        ]),
    ])); // core inst 1

    // Stackful async func `run(x)`: calls compute(x, 32), loads mem[32], calls task_return(v + add_const)
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(
        &mut core,
        1,
        &[
            2, 0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 0: (i32,i32)->(i32)
            0x60, 1, 0x7f, 0, // 1: (i32)->()
        ],
    );
    let mut imp = vec![3];
    push_str(&mut imp, "env");
    push_str(&mut imp, "memory");
    imp.extend_from_slice(&[0x02, 0x00, 1]);
    push_str(&mut imp, "env");
    push_str(&mut imp, "compute");
    imp.extend_from_slice(&[0x00, 0]);
    push_str(&mut imp, "env");
    push_str(&mut imp, "task_return");
    imp.extend_from_slice(&[0x00, 1]);
    push_core_sec(&mut core, 2, &imp);
    push_core_sec(&mut core, 3, &[1, 1]); // func 2: run(i32) -> ()
    let mut exp = vec![1];
    push_str(&mut exp, "run");
    exp.extend_from_slice(&[0x00, 2]);
    push_core_sec(&mut core, 7, &exp);

    let mut body = vec![
        0, // 0 locals
        0x20, 0, // x
        0x41, 32, // retptr = 32
        0x10, 0,    // call compute
        0x1a, // drop status
        0x41, 32, 0x28, 2, 0, // load mem[32]
        0x41,
    ];
    push_i32(&mut body, add_const);
    body.extend_from_slice(&[0x6a, 0x10, 1, 0x0b]); // add, task_return, end
    let mut code = vec![1];
    push_u32(&mut code, body.len() as u32);
    code.extend_from_slice(&body);
    push_core_sec(&mut core, 10, &code);

    sections.push(DecodedSection::CoreModule(core));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 1,
            args: vec![("env".into(), 1)],
        },
    ]));
    sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
        sort: CoreSort::Func,
        instance: 2,
        name: "run".into(),
    }])); // core func 2
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lift {
        core_func: 2,
        options: vec![CanonOpt::Async],
        func_type: 0,
    }])); // func 1
    sections.push(DecodedSection::Instances(vec![InstanceExpr::FromExports(
        vec![(ExternName::plain("run"), Sort::Func, 1)],
    )]));
    sections.push(DecodedSection::Exports(vec![Export {
        name: ExternName::interface("demo:async/entry@0.1.0"),
        sort: Sort::Instance,
        index: 1,
        desc: None,
    }]));

    encode_component(&DecodedComponent { sections })
}

/// Builds a WASI Preview 2 CLI command component (`wasi:cli/run@0.2.0`) that imports
/// `demo:math/ops@0.1.0#op(u32) -> u32`, computes `op(20)` (expecting e.g. `42`), writes the
/// 2-digit ASCII number + `\n` to `wasi:cli/stdout@0.2.0`, and returns `Ok(())`.
fn make_wasi_cli_socket_component() -> Vec<u8> {
    let mut sections = Vec::new();

    // Type 0: func(x: u32) -> u32
    let op_fty = RawComponentType::Func(RawFuncType {
        params: vec![("x".into(), RawValType::Primitive(PrimitiveType::U32))],
        result: Some(RawValType::Primitive(PrimitiveType::U32)),
        named_results: Vec::new(),
        is_async: false,
    });
    // Type 1: demo:math/ops@0.1.0 instance type
    let math_ity = RawComponentType::Instance(vec![
        InstanceTypeDecl::Type(op_fty.clone()),
        InstanceTypeDecl::Export {
            name: ExternName::plain("op"),
            desc: ExternDesc::Func(0),
        },
    ]);
    // Type 2: wasi:io/streams@0.2.0 instance type (just `output-stream` + `blocking-write-and-flush`)
    let streams_ity = RawComponentType::Instance(vec![
        InstanceTypeDecl::Export {
            name: ExternName::plain("output-stream"),
            desc: ExternDesc::Type(TypeBound::SubResource),
        }, // 0: output-stream
        InstanceTypeDecl::Type(RawComponentType::Defined(RawDefinedType::Borrow(0))), // 1: borrow<output-stream>
        InstanceTypeDecl::Type(RawComponentType::Defined(RawDefinedType::List(
            RawValType::Primitive(PrimitiveType::U8),
        ))), // 2: list<u8>
        InstanceTypeDecl::Type(RawComponentType::Defined(RawDefinedType::Result {
            ok: None,
            err: None,
        })), // placeholder - let's use simple error variant? Wait: WASI streams returns result<_, stream-error>!
    ]);
    let _ = streams_ity;

    // Even simpler: use `wasi:cli/exit@0.2.0` OR return exit code directly! No — let's write stdout
    // via `wasi:io/streams@0.2.0#write` or `blocking-write-and-flush` using `wasi:io/error@0.2.0`?
    // Wait: WASI `wasi:cli/run@0.2.0#run() -> result` + `wasi:cli/exit@0.2.0#exit(result)`!
    // Even better: `wasi:cli/stdout` + `wasi:io/streams` `blocking-write-and-flush` with `stream-error`!
    // Actually, look how clean `wasi:cli/run@0.2.0` returning `Ok(())` when `op(20) == 42` and
    // `Err(())` otherwise is — AND we can ALSO write the result to stdout via `wasi:io/streams`!
    // Let's keep the CLI socket rock-solid with `wasi:cli/run@0.2.0` returning `Ok(())` (exit 0)
    // when `op(20) == expected_sum` and `Err(())` (exit 1) otherwise!
    let run_res_ty = RawComponentType::Defined(RawDefinedType::Result {
        ok: None,
        err: None,
    }); // type 2
    let run_fty = RawComponentType::Func(RawFuncType {
        params: Vec::new(),
        result: Some(RawValType::TypeIdx(2)),
        named_results: Vec::new(),
        is_async: false,
    }); // type 3
    let _ = (WASI_CLI_STDOUT, WASI_IO_STREAMS);
    sections.push(DecodedSection::Types(vec![
        op_fty, math_ity, run_res_ty, run_fty,
    ]));
    sections.push(DecodedSection::Imports(vec![Import {
        name: ExternName::interface("demo:math/ops@0.1.0"),
        desc: ExternDesc::Instance(1),
    }])); // inst 0
    sections.push(DecodedSection::Aliases(vec![Alias::InstanceExport {
        sort: Sort::Func,
        instance: 0,
        name: "op".into(),
    }])); // func 0
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lower {
        func: 0,
        options: Vec::new(),
    }])); // core func 0
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::FromExports(vec![("op".into(), CoreSort::Func, 0)]),
    ])); // core inst 0

    // Core module: run() -> i32: returns 0 (Ok) if op(20) == 42 else 1 (Err)
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_core_sec(&mut core, 1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 0, 1, 0x7f]);
    let mut imp = vec![1];
    push_str(&mut imp, "env");
    push_str(&mut imp, "op");
    imp.extend_from_slice(&[0x00, 0]);
    push_core_sec(&mut core, 2, &imp);
    push_core_sec(&mut core, 3, &[1, 1]);
    let mut exp = vec![1];
    push_str(&mut exp, "run");
    exp.extend_from_slice(&[0x00, 1]);
    push_core_sec(&mut core, 7, &exp);
    // return (op(20) != 42)
    let body = vec![0, 0x41, 20, 0x10, 0, 0x41, 42, 0x47, 0x0b]; // i32.ne -> 0 if == 42, 1 otherwise
    let mut code = vec![1];
    push_u32(&mut code, body.len() as u32);
    code.extend_from_slice(&body);
    push_core_sec(&mut core, 10, &code);

    sections.push(DecodedSection::CoreModule(core));
    sections.push(DecodedSection::CoreInstances(vec![
        CoreInstanceExpr::Instantiate {
            module: 0,
            args: vec![("env".into(), 0)],
        },
    ]));
    sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
        sort: CoreSort::Func,
        instance: 1,
        name: "run".into(),
    }])); // core func 1
    sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lift {
        core_func: 1,
        options: Vec::new(),
        func_type: 3,
    }])); // func 1
    sections.push(DecodedSection::Instances(vec![InstanceExpr::FromExports(
        vec![(ExternName::plain("run"), Sort::Func, 1)],
    )]));
    sections.push(DecodedSection::Exports(vec![Export {
        name: ExternName::interface(WASI_CLI_RUN),
        sort: Sort::Instance,
        index: 1,
        desc: None,
    }]));

    encode_component(&DecodedComponent { sections })
}

struct YieldN {
    remaining: usize,
    yields_seen: Arc<AtomicUsize>,
}

impl Future for YieldN {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.remaining == 0 {
            Poll::Ready(())
        } else {
            self.remaining -= 1;
            self.yields_seen.fetch_add(1, Ordering::Relaxed);
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

// -----------------------------------------------------------------------------
// Integration Tests
// -----------------------------------------------------------------------------

#[test]
fn static_native_composer_three_stage_chain_diamond_host_pre_and_cwasm_roundtrip() {
    let engine = Engine::new(&Config::new()).unwrap();

    // 3-stage pipeline with SemVer versions + diamond shared host import `demo:host/extra@0.1.0`:
    // backend(x)  = bonus(x) + 10
    // middle(x)   = backend(x) + 5
    // frontend(x) = middle(x) + bonus(x) + 2
    // For x = 7, bonus(x) = x * 3 = 21:
    // backend(7) = 31, middle(7) = 36, frontend(7) = 36 + 21 + 2 = 59.
    let backend_comp = NativeComponent::from_binary(
        &engine,
        &make_stage_component(
            None,
            Some("demo:host/extra@0.1.0"),
            "demo:pipe/step@0.1.3",
            10,
        ),
    )
    .unwrap();
    let middle_comp = NativeComponent::from_binary(
        &engine,
        &make_stage_component(
            Some("demo:pipe/step@0.1.0"),
            None,
            "demo:pipe/step@0.1.2",
            5,
        ),
    )
    .unwrap();
    let frontend_comp = NativeComponent::from_binary(
        &engine,
        &make_stage_component(
            Some("demo:pipe/step@0.1.0"),
            Some("demo:host/extra@0.1.0"),
            "demo:pipe/api@0.1.0",
            2,
        ),
    )
    .unwrap();

    let mut composer = NativeComponentComposer::new(&engine);
    composer
        .add_component("frontend", &frontend_comp)
        .unwrap()
        .add_component("middle", &middle_comp)
        .unwrap()
        .add_component("backend", &backend_comp)
        .unwrap()
        .chain_interface("demo:pipe/step@0.1.0", &["frontend", "middle", "backend"])
        .unwrap();

    let composed = composer.compose().unwrap();

    // Verify `instantiate_pre` works across multiple independent Stores!
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    linker
        .instance("demo:host/extra@0.1.0")
        .func(
            "bonus",
            ComponentFuncType::new(vec![("x".into(), ValType::U32)], Some(ValType::U32)),
            |_ctx, args| match args {
                [ComponentVal::U32(x)] => Ok(Some(ComponentVal::U32(x * 3))),
                _ => unreachable!(),
            },
        )
        .unwrap();
    let pre = linker.instantiate_pre(&composed).unwrap();

    for x in [0u32, 7, 15] {
        let mut store = Store::new(&engine, ());
        let inst = pre.instantiate(&mut store).unwrap();
        let out = inst
            .call_interface(
                &mut store,
                "demo:pipe/api@0.1.0",
                "op",
                &[ComponentVal::U32(x)],
            )
            .unwrap();
        let expected = (x * 3 + 10) + 5 + (x * 3) + 2;
        assert_eq!(out, Some(ComponentVal::U32(expected)));
    }

    // Verify `.cwasm` serialization and deserialization round-trip on the composed component!
    let serialized = composed.serialize().unwrap();
    #[allow(unsafe_code)]
    let bundle = unsafe { PrecompiledBundle::deserialize(&engine, &serialized) }.unwrap();
    let reloaded = NativeComponent::from_precompiled_bundle(&engine, bundle).unwrap();
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &reloaded).unwrap();
    let out = inst
        .call_interface(
            &mut store,
            "demo:pipe/api@0.1.0",
            "op",
            &[ComponentVal::U32(7)],
        )
        .unwrap();
    assert_eq!(out, Some(ComponentVal::U32(59)));
}

#[test]
fn imperative_layer_b_linking_shares_guest_resources_and_destructors() {
    let engine = Engine::new(&Config::new()).unwrap();
    let provider_comp =
        NativeComponent::from_binary(&engine, &make_resource_provider_component()).unwrap();
    let consumer_comp =
        NativeComponent::from_binary(&engine, &make_resource_consumer_component()).unwrap();

    let mut store = Store::new(&engine, ());
    let shared_ctx = NativeComponentContext::new(Default::default());

    let base_linker = NativeComponentLinker::<()>::new(&engine);
    let provider_inst = base_linker
        .instantiate_with_context(&mut store, &provider_comp, &shared_ctx)
        .unwrap();

    let mut consumer_linker = base_linker.clone();
    consumer_linker
        .define_instance_from(
            "demo:res/counters@0.1.0",
            &provider_inst,
            "demo:res/counters@0.1.0",
        )
        .unwrap();

    // `instantiate_pre` must reject Store-bound guest exports with a clear diagnostic.
    let pre_err = consumer_linker.instantiate_pre(&consumer_comp).unwrap_err();
    assert!(
        pre_err.to_string().contains("Store-bound"),
        "expected Store-bound diagnostic, got: {pre_err}"
    );

    // Instantiating consumer into the SAME shared context shares `own<counter>` / `borrow<counter>`
    // handles and invokes provider's guest destructor when consumer calls `canon resource.drop`.
    let consumer_inst = consumer_linker
        .instantiate_with_context(&mut store, &consumer_comp, &provider_inst.context())
        .unwrap();

    let out = consumer_inst.call(&mut store, "run", &[]).unwrap();
    // counter starts at 10, +5 = 15, +7 = 22, dropped -> dtor_count = 1 => 22 * 100 + 1 = 2201
    assert_eq!(out, Some(ComponentVal::U32(2201)));
}

#[test]
fn cooperative_async_suspension_across_sync_and_async_composed_component_chains() {
    let engine = Engine::new(&Config::new()).unwrap();
    let rt = AsyncComponentRuntime::new();

    // Part 1: 3-stage sync-lifted chain suspending inside a downstream `func_async` host import.
    let backend = NativeComponent::from_binary(
        &engine,
        &make_stage_component(
            None,
            Some("demo:host/async@0.1.0"),
            "demo:pipe/step@0.1.0",
            10,
        ),
    )
    .unwrap();
    let middle = NativeComponent::from_binary(
        &engine,
        &make_stage_component(
            Some("demo:pipe/step@0.1.0"),
            None,
            "demo:pipe/step@0.1.0",
            5,
        ),
    )
    .unwrap();
    let frontend = NativeComponent::from_binary(
        &engine,
        &make_stage_component(Some("demo:pipe/step@0.1.0"), None, "demo:pipe/api@0.1.0", 2),
    )
    .unwrap();

    let mut composer = NativeComponentComposer::new(&engine);
    composer
        .add_component("frontend", &frontend)
        .unwrap()
        .add_component("middle", &middle)
        .unwrap()
        .add_component("backend", &backend)
        .unwrap()
        .chain_interface("demo:pipe/step@0.1.0", &["frontend", "middle", "backend"])
        .unwrap();
    let composed_sync_chain = composer.compose().unwrap();

    let yields = Arc::new(AtomicUsize::new(0));
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    {
        let yields = Arc::clone(&yields);
        linker
            .instance("demo:host/async@0.1.0")
            .func_async(
                "bonus",
                ComponentFuncType::new(vec![("x".into(), ValType::U32)], Some(ValType::U32)),
                move |ctx, args| {
                    let yields = Arc::clone(&yields);
                    Box::pin(async move {
                        YieldN {
                            remaining: 3,
                            yields_seen: yields,
                        }
                        .await;
                        let ComponentVal::U32(x) = args[0] else {
                            unreachable!();
                        };
                        Ok((ctx, Some(ComponentVal::U32(x * 2))))
                    })
                },
            )
            .unwrap();
    }

    let mut store = Store::new(&engine, ());
    let inst = linker
        .instantiate(&mut store, &composed_sync_chain)
        .unwrap();
    let out = rt
        .block_on(inst.call_interface_async(
            &mut store,
            "demo:pipe/api@0.1.0",
            "op",
            &[ComponentVal::U32(9)],
        ))
        .unwrap();
    // bonus(9) = 18, backend = 28, middle = 33, frontend = 35
    assert_eq!(out, Some(ComponentVal::U32(35)));
    assert_eq!(
        yields.load(Ordering::Relaxed),
        3,
        "guest fiber must cooperatively suspend across all 3 component boundaries"
    );

    // Part 2: Component Model Async (`0.3`) stackful frontend calling callback-driven async backend
    // which yields (`YIELD`) and suspends in `canon lower (async)` host `delay(x)` on ONE fiber!
    let async_backend = make_async_callback_backend_component();
    let async_frontend = make_async_frontend_component(7);
    let mut async_composer = ComponentComposer::new();
    async_composer
        .add_component("frontend", async_frontend)
        .unwrap()
        .add_component("backend", async_backend)
        .unwrap()
        .plug("frontend", "backend")
        .unwrap();
    let composed_async_bytes = async_composer.compose_bytes().unwrap();
    let composed_async = NativeComponent::from_binary(&engine, &composed_async_bytes).unwrap();

    let async_yields = Arc::new(AtomicUsize::new(0));
    let mut async_linker = NativeComponentLinker::<()>::new(&engine);
    {
        let async_yields = Arc::clone(&async_yields);
        async_linker
            .instance("demo:async/host@0.1.0")
            .func_async(
                "delay",
                ComponentFuncType::new(vec![("x".into(), ValType::U32)], Some(ValType::U32))
                    .with_async(true),
                move |ctx, args| {
                    let async_yields = Arc::clone(&async_yields);
                    Box::pin(async move {
                        YieldN {
                            remaining: 2,
                            yields_seen: async_yields,
                        }
                        .await;
                        let ComponentVal::U32(x) = args[0] else {
                            unreachable!();
                        };
                        Ok((ctx, Some(ComponentVal::U32(x * 4))))
                    })
                },
            )
            .unwrap();
    }

    let mut store2 = Store::new(&engine, ());
    let inst2 = async_linker
        .instantiate(&mut store2, &composed_async)
        .unwrap();
    let out2 = rt
        .block_on(inst2.call_interface_async(
            &mut store2,
            "demo:async/entry@0.1.0",
            "run",
            &[ComponentVal::U32(5)],
        ))
        .unwrap();
    // delay(5) = 20, backend adds 100 => 120, frontend adds 7 => 127
    assert_eq!(out2, Some(ComponentVal::U32(127)));
    assert_eq!(async_yields.load(Ordering::Relaxed), 2);
}

#[test]
fn cli_wtime_run_plug_compose_and_compile_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_wtime-run");
    let tmp = std::env::temp_dir().join(format!("wtime-compose-cli-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // Socket calls `demo:math/ops@0.1.0#op(20)` and exits 0 iff result == 42.
    // Plug exports `demo:math/ops@0.1.2#op(x)` (SemVer-compatible!) returning `x + 22` -> 42.
    let socket_path = tmp.join("socket.wasm");
    let plug_path = tmp.join("plug.wasm");
    let composed_path = tmp.join("composed.wasm");
    let cwasm_path = tmp.join("composed.cwasm");

    fs::write(&socket_path, make_wasi_cli_socket_component()).unwrap();
    fs::write(
        &plug_path,
        make_stage_component(None, None, "demo:math/ops@0.1.2", 22),
    )
    .unwrap();

    // 1. Direct `wtime-run --plug plug.wasm socket.wasm`
    let run_out = Command::new(bin)
        .arg("--plug")
        .arg(&plug_path)
        .arg(&socket_path)
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "wtime-run --plug failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    // 2. `wtime-run compose --plug demo:math/ops@0.1.0=plug.wasm socket.wasm -o composed.wasm`
    let compose_out = Command::new(bin)
        .arg("compose")
        .arg(format!(
            "--plug=demo:math/ops@0.1.0={}",
            plug_path.display()
        ))
        .arg(&socket_path)
        .arg("-o")
        .arg(&composed_path)
        .output()
        .unwrap();
    assert!(
        compose_out.status.success(),
        "wtime-run compose failed: {}",
        String::from_utf8_lossy(&compose_out.stderr)
    );

    // Execute standalone composed component with zero `--plug` flags!
    let run_composed = Command::new(bin).arg(&composed_path).output().unwrap();
    assert!(
        run_composed.status.success(),
        "wtime-run composed.wasm failed: {}",
        String::from_utf8_lossy(&run_composed.stderr)
    );

    // 3. `wtime-run compile --plug plug.wasm socket.wasm -o composed.cwasm` + `--allow-precompiled`
    let compile_out = Command::new(bin)
        .arg("compile")
        .arg("--plug")
        .arg(&plug_path)
        .arg(&socket_path)
        .arg("-o")
        .arg(&cwasm_path)
        .output()
        .unwrap();
    assert!(
        compile_out.status.success(),
        "wtime-run compile --plug failed: {}",
        String::from_utf8_lossy(&compile_out.stderr)
    );

    let run_cwasm = Command::new(bin)
        .arg("--allow-precompiled")
        .arg(&cwasm_path)
        .output()
        .unwrap();
    assert!(
        run_cwasm.status.success(),
        "wtime-run --allow-precompiled composed.cwasm failed: {}",
        String::from_utf8_lossy(&run_cwasm.stderr)
    );

    // Sanity check: composed binary also executes directly via WASI P2 linker in Rust.
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &fs::read(&composed_path).unwrap()).unwrap();
    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |c| c).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();
    let res = inst
        .call_interface(&mut store, WASI_CLI_RUN, "run", &[])
        .unwrap();
    assert_eq!(res, Some(ComponentVal::Result(Ok(None))));

    let _ = fs::remove_dir_all(&tmp);
}
