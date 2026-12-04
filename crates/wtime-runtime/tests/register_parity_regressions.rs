use std::sync::{Arc, Mutex};
use wtime_runtime::*;

fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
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

fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    leb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

fn wasm_mod(sections: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    for s in sections {
        out.extend_from_slice(s);
    }
    out
}

fn body(locals: &[(u32, &[u8])], insns: &[u8]) -> Vec<u8> {
    let mut inner = Vec::new();
    leb_u32(&mut inner, locals.len() as u32);
    for (count, ty) in locals {
        leb_u32(&mut inner, *count);
        inner.extend_from_slice(ty);
    }
    inner.extend_from_slice(insns);
    inner.push(0x0b);
    let mut out = Vec::new();
    leb_u32(&mut out, inner.len() as u32);
    out.extend_from_slice(&inner);
    out
}

fn active_policies() -> Vec<ExecutionPolicy> {
    #[allow(unused_mut)]
    let mut policies = vec![ExecutionPolicy::Decoded];
    #[cfg(feature = "compact-executor")]
    policies.push(ExecutionPolicy::Compact);
    #[cfg(feature = "register-executor")]
    policies.push(ExecutionPolicy::Register);
    #[cfg(feature = "execution-reference")]
    policies.push(ExecutionPolicy::Reference);
    policies
}

#[test]
fn nested_try_table_chain_enforces_active_label_limit_across_tiers() {
    let types = vec![1, 0x60, 0, 0];
    let funcs = vec![3, 0, 0, 0];
    let mut exps = vec![2];
    for (name, idx) in [("chain3", 0u32), ("chain2", 1)] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }
    let mut code = vec![3];
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x10, 0x01, 0x0b]));
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x10, 0x02, 0x0b]));
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x01, 0x0b]));
    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(7, &exps),
        sec(10, &code),
    ]);

    for policy in active_policies() {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.max_locals = 2;
        cfg.limits.max_total_locals = 2;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(f3) = inst.export(&store, "chain3").unwrap() else {
            panic!();
        };
        let External::Func(f2) = inst.export(&store, "chain2").unwrap() else {
            panic!();
        };

        let err = store.invoke(f3, &[]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ResourceLimit, "policy={policy:?}");
        assert_eq!(
            err.message, "active control labels limit",
            "policy={policy:?}"
        );
        assert_eq!(
            store.invoke(f2, &[]).unwrap(),
            RunOutcome::Returned(vec![]),
            "policy={policy:?}"
        );
    }
}

#[test]
fn caught_host_exception_after_cancel_does_not_resume_handler_across_tiers() {
    let mut types = vec![2];
    types.extend_from_slice(&[0x60, 0, 0]);
    types.extend_from_slice(&[0x60, 0, 1, 0x7f]);
    let mut imports = vec![1];
    leb_u32(&mut imports, 3);
    imports.extend_from_slice(b"env");
    leb_u32(&mut imports, 12);
    imports.extend_from_slice(b"cancel_throw");
    imports.extend_from_slice(&[0x00, 0]);
    let funcs = vec![3, 0, 1, 1];
    let mems = vec![1, 0x03, 1, 1];
    let mut exps = vec![2];
    for (name, idx) in [("caught_call", 2u32), ("caught_tail_call", 3)] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }
    let catch_and_wait = |callee: u8| {
        body(
            &[],
            &[
                0x02, 0x40, // block ()
                0x1f, 0x40, 0x01, 0x02, 0x00, // try_table () (catch_all 0)
                0x10, callee, // call callee
                0x0b,   // end try_table
                0x41, 0x63, 0x0f, // i32.const 99; return
                0x0b, // end block
                0x41, 0x00, 0x41, 0x01, 0x42, 0x00, // addr=0, expected=1, timeout=0
                0xfe, 0x01, 0x02, 0x00, // memory.atomic.wait32 align=2 off=0
            ],
        )
    };
    let mut code = vec![3];
    code.extend_from_slice(&body(&[], &[0x12, 0x00])); // tail_helper: return_call 0
    code.extend_from_slice(&catch_and_wait(0));
    code.extend_from_slice(&catch_and_wait(1));
    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imports),
        sec(3, &funcs),
        sec(5, &mems),
        sec(7, &exps),
        sec(10, &code),
    ]);

    for policy in active_policies() {
        for export in ["caught_call", "caught_tail_call"] {
            let cfg = Config {
                features: FeatureSet::all_phase3_core(),
                ..Default::default()
            };
            let engine = Engine::with_execution_policy(cfg, policy).unwrap();
            let module = engine.compile(&wasm).unwrap();
            let mut store = Store::new(&engine);
            let tag = store.create_tag(FuncType::default()).unwrap();
            let ex = store.create_exception(tag, &[]).unwrap();
            let host = store
                .create_host_func_with_outcome(FuncType::default(), move |caller, _| {
                    caller.store().cancellation_token().cancel();
                    Ok(RunOutcome::Exception(ex))
                })
                .unwrap();
            let mut linker = Linker::new(&engine);
            linker
                .define("env", "cancel_throw", External::Func(host))
                .unwrap();
            let inst = linker.instantiate(&mut store, &module).unwrap();
            let External::Func(f) = inst.export(&store, export).unwrap() else {
                panic!();
            };
            let err = store.invoke(f, &[]).unwrap_err();
            assert_eq!(
                err.kind,
                ErrorKind::ResourceLimit,
                "policy={policy:?}, export={export}"
            );
            assert_eq!(
                err.message, "execution cancelled",
                "policy={policy:?}, export={export}"
            );
        }
    }
}

#[test]
fn imported_tag_typed_null_throw_succeeds_across_tiers() {
    let mod_a = {
        let mut types = vec![3];
        types.extend_from_slice(&[0x60, 0, 0]); // type 0: func
        types.extend_from_slice(&[0x5f, 1, 0x7f, 0]); // type 1: struct $S
        types.extend_from_slice(&[0x60, 1, 0x63, 1, 0]); // type 2: func((ref null 1))
        let tags = vec![1, 0x00, 2];
        let mut exps = vec![1];
        leb_u32(&mut exps, 1);
        exps.extend_from_slice(b"t");
        exps.extend_from_slice(&[0x04, 0]);
        wasm_mod(&[sec(1, &types), sec(13, &tags), sec(7, &exps)])
    };
    let mod_b = {
        let mut types = vec![3];
        types.extend_from_slice(&[0x5f, 1, 0x7f, 0]); // type 0: struct $S
        types.extend_from_slice(&[0x60, 1, 0x63, 0, 0]); // type 1: func((ref null 0))
        types.extend_from_slice(&[0x60, 0, 1, 0x7f]); // type 2: () -> i32
        let mut imports = vec![1];
        leb_u32(&mut imports, 3);
        imports.extend_from_slice(b"env");
        leb_u32(&mut imports, 1);
        imports.extend_from_slice(b"t");
        imports.extend_from_slice(&[0x04, 0x00, 1]);
        let funcs = vec![2, 2, 2];
        let mut exps = vec![2];
        for (name, idx) in [("throw_null", 0u32), ("catch_null", 1)] {
            leb_u32(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(0x00);
            leb_u32(&mut exps, idx);
        }
        let mut code = vec![2];
        code.extend_from_slice(&body(&[], &[0xd0, 0x00, 0x08, 0x00]));
        code.extend_from_slice(&body(
            &[],
            &[
                0x02, 0x63, 0x00, 0x1f, 0x40, 0x01, 0x00, 0x00, 0x00, 0xd0, 0x00, 0x08, 0x00, 0x0b,
                0x00, 0x0b, 0xd1,
            ],
        ));
        wasm_mod(&[
            sec(1, &types),
            sec(2, &imports),
            sec(3, &funcs),
            sec(7, &exps),
            sec(10, &code),
        ])
    };

    for policy in active_policies() {
        for use_create_module_tag in [true, false] {
            let cfg = Config {
                features: FeatureSet::all_phase3_core(),
                ..Default::default()
            };
            let engine = Engine::with_execution_policy(cfg, policy).unwrap();
            let ma = engine.compile(&mod_a).unwrap();
            let mb = engine.compile(&mod_b).unwrap();
            let mut store = Store::new(&engine);
            let tag = if use_create_module_tag {
                store.create_module_tag(&ma, TypeIdx(2)).unwrap()
            } else {
                let ia = Linker::new(&engine).instantiate(&mut store, &ma).unwrap();
                match ia.export(&store, "t").unwrap() {
                    External::Tag(t) => t,
                    _ => panic!(),
                }
            };
            let mut linker = Linker::new(&engine);
            linker.define("env", "t", External::Tag(tag)).unwrap();
            let ib = linker.instantiate(&mut store, &mb).unwrap();
            let External::Func(f_catch) = ib.export(&store, "catch_null").unwrap() else {
                panic!();
            };
            let External::Func(f_throw) = ib.export(&store, "throw_null").unwrap() else {
                panic!();
            };
            assert_eq!(
                store.invoke(f_catch, &[]).unwrap(),
                RunOutcome::Returned(vec![Value::I32(1)]),
                "policy={policy:?}, use_create_module_tag={use_create_module_tag}"
            );
            let RunOutcome::Exception(ex) = store.invoke(f_throw, &[]).unwrap() else {
                panic!("expected uncaught exception for policy={policy:?}");
            };
            assert_eq!(store.exception_tag(ex).unwrap(), tag);
            assert_eq!(
                store.exception_payload(ex).unwrap(),
                &[Value::Ref(RefValue::Null(HeapType::Defined(TypeIdx(0))))]
            );
        }
    }
}

#[test]
fn host_tail_call_drops_departing_gc_roots_across_tiers() {
    let mut types = vec![4];
    types.extend_from_slice(&[0x5f, 1, 0x7f, 1]); // type 0: (struct (field (mut i32)))
    types.extend_from_slice(&[0x60, 0, 0]); // type 1: () -> ()
    types.extend_from_slice(&[0x60, 1, 0x63, 0, 1, 0x7f]); // type 2: ((ref null 0)) -> i32
    types.extend_from_slice(&[0x60, 0, 1, 0x7f]); // type 3: () -> i32

    let mut imports = vec![3];
    for (name, ty) in [
        ("collect_and_alloc", 1u8),
        ("collect_read_arg", 2),
        ("collect_only", 1),
    ] {
        leb_u32(&mut imports, 3);
        imports.extend_from_slice(b"env");
        leb_u32(&mut imports, name.len() as u32);
        imports.extend_from_slice(name.as_bytes());
        imports.extend_from_slice(&[0x00, ty]);
    }

    let funcs = vec![7, 1, 2, 1, 1, 3, 1, 3];
    let mut exps = vec![6];
    for (name, idx) in [
        ("alloc_one", 3u32),
        ("read_field", 4),
        ("tail_op_root", 5),
        ("tail_loc_root", 6),
        ("tail_keep_arg", 7),
        ("outer_keep", 9),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }

    let mut code = vec![7];
    code.extend_from_slice(&body(&[], &[0xfb, 0x01, 0x00, 0x1a])); // alloc_one
    code.extend_from_slice(&body(&[], &[0x20, 0x00, 0xfb, 0x02, 0x00, 0x00])); // read_field
    code.extend_from_slice(&body(&[], &[0xfb, 0x01, 0x00, 0x12, 0x00])); // tail_op_root
    code.extend_from_slice(&body(
        &[(1, &[0x63, 0x00])],
        &[0xfb, 0x01, 0x00, 0x21, 0x00, 0x12, 0x00],
    )); // tail_loc_root
    code.extend_from_slice(&body(&[], &[0x41, 42, 0xfb, 0x00, 0x00, 0x12, 0x01])); // tail_keep_arg
    code.extend_from_slice(&body(&[], &[0x12, 0x02])); // tail_inner
    code.extend_from_slice(&body(
        &[(1, &[0x63, 0x00])],
        &[
            0x41, 0xcd, 0x00, 0xfb, 0x00, 0x00, 0x21, 0x00, 0x10, 0x08, 0x20, 0x00, 0xfb, 0x02,
            0x00, 0x00,
        ],
    )); // outer_keep
    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imports),
        sec(3, &funcs),
        sec(7, &exps),
        sec(10, &code),
    ]);

    for policy in active_policies() {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.max_table_elements = 1;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let alloc_slot = Arc::new(Mutex::new(None::<Func>));
        let read_slot = Arc::new(Mutex::new(None::<Func>));
        let alloc_cb1 = Arc::clone(&alloc_slot);
        let alloc_cb2 = Arc::clone(&alloc_slot);
        let read_cb = Arc::clone(&read_slot);

        let host_collect_and_alloc = store
            .create_host_func_with_caller(FuncType::default(), move |caller, _| {
                let stats = caller.store().collect()?;
                assert_eq!(stats.live, 0, "policy={policy:?}");
                let f = alloc_cb1.lock().unwrap().unwrap();
                assert_eq!(caller.store().invoke(f, &[])?, RunOutcome::Returned(vec![]));
                Ok(vec![])
            })
            .unwrap();
        let host_collect_read_arg = store
            .create_module_host_func(&module, TypeIdx(2), move |caller, args| {
                let stats = caller.store().collect()?;
                assert_eq!(stats.live, 1, "policy={policy:?}");
                let f_alloc = alloc_cb2.lock().unwrap().unwrap();
                let err = caller.store().invoke(f_alloc, &[]).unwrap_err();
                assert_eq!(err.kind, ErrorKind::ResourceLimit, "policy={policy:?}");
                let f_read = read_cb.lock().unwrap().unwrap();
                caller.store().invoke(f_read, args)
            })
            .unwrap();
        let host_collect_only = store
            .create_host_func_with_caller(FuncType::default(), move |caller, _| {
                let stats = caller.store().collect()?;
                assert_eq!(stats.live, 1, "policy={policy:?}");
                Ok(vec![])
            })
            .unwrap();

        let mut linker = Linker::new(&engine);
        linker
            .define(
                "env",
                "collect_and_alloc",
                External::Func(host_collect_and_alloc),
            )
            .unwrap();
        linker
            .define(
                "env",
                "collect_read_arg",
                External::Func(host_collect_read_arg),
            )
            .unwrap();
        linker
            .define("env", "collect_only", External::Func(host_collect_only))
            .unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let export_fn = |st: &Store, name: &str| match inst.export(st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        *alloc_slot.lock().unwrap() = Some(export_fn(&store, "alloc_one"));
        *read_slot.lock().unwrap() = Some(export_fn(&store, "read_field"));
        let f_op = export_fn(&store, "tail_op_root");
        let f_loc = export_fn(&store, "tail_loc_root");
        let f_arg = export_fn(&store, "tail_keep_arg");
        let f_outer = export_fn(&store, "outer_keep");

        assert_eq!(
            store.invoke(f_op, &[]).unwrap(),
            RunOutcome::Returned(vec![]),
            "policy={policy:?}"
        );
        store.collect().unwrap();
        assert_eq!(
            store.invoke(f_loc, &[]).unwrap(),
            RunOutcome::Returned(vec![]),
            "policy={policy:?}"
        );
        store.collect().unwrap();
        assert_eq!(
            store.invoke(f_arg, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(42)]),
            "policy={policy:?}"
        );
        store.collect().unwrap();
        assert_eq!(
            store.invoke(f_outer, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(77)]),
            "policy={policy:?}"
        );
    }
}
