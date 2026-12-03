//! Train on one path, then enter every jump-table target and collect live roots
//! in both native fragments using the serialized Store image.
#![cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    target_arch = "x86_64"
))]

use wtime_aot_host::{
    Caller, Config, Engine, Linker, Module, NativeOutlinePlan, NativeStartupFunction,
    NativeStartupPlan, OptLevel, Store, StoreContextRestore,
};

#[test]
fn split_br_table_preserves_return_pcs_and_store_metadata() {
    let wasm = wat::parse_str(
        r#"(module
            (type $box (struct (field (mut i32))))
            (import "host" "collect" (func $collect (param i32) (result i32)))
            (func (export "run") (param $key i32) (result i32)
              (local $keep (ref $box))
              (local $base i32)
              (local.set $keep (struct.new $box (local.get $key)))
              (block $done
                (block $default (block $four (block $three (block $two (block $one (block $zero
                  (br_table $zero $one $two $three $four $default (local.get $key)))
                  (local.set $base (call $collect (i32.const 11))) (br $done))
                  (local.set $base (call $collect (i32.const 17))) (br $done))
                  (local.set $base (call $collect (i32.const 29))) (br $done))
                  (local.set $base (call $collect (i32.const 31))) (br $done))
                  (local.set $base (call $collect (i32.const 37))) (br $done))
                  (local.set $base (call $collect (i32.const 43))))
              (i32.add (struct.get $box 0 (local.get $keep)) (local.get $base)))
            (func (export "other") (result i32) (i32.const 51)))"#,
    )
    .unwrap();
    let mut config = Config::new();
    config.cranelift_opt_level(OptLevel::Speed);
    let engine = Engine::new(&config).unwrap();
    let order = [1, 0];
    let build = |plan: Option<&NativeStartupPlan>| {
        Module::new_with_store_startup_layout(
            &engine,
            &wasm,
            StoreContextRestore::Shared,
            &order,
            &NativeOutlinePlan::default(),
            plan,
        )
    };
    let (base, base_map) = build(None).unwrap();
    let base_bytes = base.serialize().unwrap();
    let ordinary = Module::new_with_store_context_restore_and_layout(
        &engine,
        &wasm,
        StoreContextRestore::Shared,
        &order,
    )
    .unwrap();
    assert_eq!(base_bytes, ordinary.serialize().unwrap());
    assert!(base_map.functions[0].local_rodata.is_some());
    assert!(base_map.functions[1].entry.start < base_map.functions[0].entry.start);
    let block_count = base_map.functions[0].blocks.len() as u32;
    assert!(block_count >= 5);
    let sha = wtime_aot::sha256::digest(&wasm);
    let selection = NativeStartupFunction {
        defined_ordinal: 0,
        block_count,
        hot_blocks: vec![0, 2],
    };
    let plan = NativeStartupPlan::new(sha, vec![selection.clone()], true).unwrap();
    let (packed, map) = build(Some(&plan)).unwrap();
    let native = packed.serialize().unwrap();
    assert_eq!(
        &base_bytes[base_map.store_metadata],
        &native[map.store_metadata.clone()]
    );
    let run = &map.functions[0];
    let other = &map.functions[1];
    assert_eq!(run.blocks.len(), block_count as usize);
    let cold = run.cold.as_ref().unwrap();
    assert!(run.entry.end <= other.entry.start && other.entry.end <= cold.start);
    for (i, body) in run.blocks.iter().enumerate() {
        let fragment = if selection.hot_blocks.contains(&(i as u32)) {
            &run.entry
        } else {
            cold
        };
        assert!(fragment.start <= body.start && body.end <= fragment.end);
    }
    assert!(run.local_rodata.as_ref().unwrap().end <= map.store_metadata.start);
    // SAFETY: native is the freshly serialized output of our compiler with this engine.
    let loaded = unsafe { Module::deserialize(&engine, &native) }.unwrap();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "host",
            "collect",
            |mut caller: Caller<'_, ()>, val: i32| -> wtime_aot_host::Result<i32> {
                caller.gc(None)?;
                Ok(val)
            },
        )
        .unwrap();
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &loaded).unwrap();
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    for (key, value) in [
        (0, 11),
        (1, 18),
        (2, 31),
        (3, 34),
        (4, 41),
        (5, 48),
        (100, 143),
    ] {
        assert_eq!(run.call(&mut store, key).unwrap(), value);
    }

    let wrong_count = NativeStartupFunction {
        block_count: block_count + 1,
        ..selection.clone()
    };
    let stale = NativeStartupPlan::new(sha, vec![wrong_count], false).unwrap();
    assert!(
        build(Some(&stale))
            .unwrap_err()
            .to_string()
            .contains("block count mismatch")
    );
    let stale = NativeStartupPlan::new([0xff; 32], vec![selection], false).unwrap();
    assert!(
        build(Some(&stale))
            .unwrap_err()
            .to_string()
            .contains("different Wasm module")
    );
}
