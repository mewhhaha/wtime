//! End-to-end x86-64 profile fixture. Its signed body offsets intentionally
//! change if the instruction selector changes: stale profiles must be rejected.
#![cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    target_arch = "x86_64"
))]
use wtime_aot_host::{
    Config, Engine, Instance, Module, NativeOutlineFunction, NativeOutlinePlan, NativeOutlineSite,
    OptLevel, Store, StoreContextRestore, Trap,
};

const GUARD: &str = r#"
(module
 (type $cell (struct (field (mut i32))))
 (global $a (mut (ref null $cell)) (ref.null $cell))
 (global $b (mut (ref null $cell)) (ref.null $cell))
 (memory (export "mem") 2 2)
 (func $run (export "run") (param $p i32) (param $n i32) (result i32)
  (local $x (ref null $cell)) (local $y (ref null $cell))
  (if (local.get $n) (then
    (return (i32.add (call $run (local.get $p) (i32.sub (local.get $n) (i32.const 1))) (i32.const 1)))))
  (local.set $x (struct.new $cell (local.get $p)))
  (local.set $y (struct.new $cell (local.get $p)))
  (global.set $b (local.get $y))
  (global.set $a (local.get $x))
  (i32.store (local.get $p) (i32.add (i32.load (local.get $p)) (i32.const 7)))
  (i32.load (local.get $p)))
 (func (export "fixed") (result i32)
  (local $x (ref null $cell)) (local $y (ref null $cell))
  (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 7)))
  (local.set $x (struct.new $cell (i32.const 40)))
  (local.set $y (struct.new $cell (i32.const 2)))
  (global.set $a (local.get $x)) (global.set $b (local.get $y))
  (i32.load (i32.const 0))))
"#;
fn profile_function(
    ordinal: u32,
    digest: [u8; 32],
    start: u32,
    end: u32,
    group: u32,
) -> NativeOutlineFunction {
    NativeOutlineFunction {
        defined_ordinal: ordinal,
        body_sha256: digest,
        sites: vec![NativeOutlineSite { start, end, group }],
    }
}

#[test]
fn checked_leaf_preserves_interrupt_fault_recovery_and_recursive_stack_budget() {
    let wasm = wat::parse_str(GUARD).unwrap();
    let mut config = Config::new();
    config
        .max_wasm_stack(64 << 10)
        .cranelift_opt_level(OptLevel::Speed);
    let engine = Engine::new(&config).unwrap();
    let build = |plan: &NativeOutlinePlan| {
        Module::new_with_store_context_restore_layout_and_outline(
            &engine,
            &wasm,
            StoreContextRestore::Shared,
            &[],
            plan,
        )
    };
    let a = profile_function(
        0,
        [
            199, 107, 149, 177, 107, 111, 207, 213, 205, 171, 29, 167, 21, 196, 224, 215, 151, 252,
            246, 64, 145, 116, 27, 9, 27, 134, 109, 231, 168, 179, 31, 53,
        ],
        0xa5,
        0xb0,
        0,
    );
    let b = profile_function(
        1,
        [
            157, 181, 202, 35, 242, 244, 160, 251, 155, 235, 255, 42, 161, 50, 136, 12, 69, 114,
            237, 49, 56, 141, 207, 9, 76, 218, 89, 228, 84, 252, 50, 73,
        ],
        0x15,
        0x27,
        1,
    );
    let base = build(&NativeOutlinePlan::default()).unwrap();
    let base_bytes = base.serialize().unwrap();
    assert_eq!(
        base_bytes,
        Module::new_with_store_context_restore_and_layout(
            &engine,
            &wasm,
            StoreContextRestore::Shared,
            &[]
        )
        .unwrap()
        .serialize()
        .unwrap()
    );
    let compiled = build(&NativeOutlinePlan::new(vec![a.clone(), b.clone()]).unwrap()).unwrap();
    assert_ne!(base_bytes, compiled.serialize().unwrap());
    let mut stale = a.clone();
    stale.body_sha256[0] ^= 1;
    assert!(
        build(&NativeOutlinePlan::new(vec![stale]).unwrap())
            .unwrap_err()
            .to_string()
            .contains("digest mismatch")
    );
    let mut wrong = b;
    wrong.sites[0].group = 0;
    assert!(
        build(&NativeOutlinePlan::new(vec![a, wrong]).unwrap())
            .unwrap_err()
            .to_string()
            .contains("conflicting native outline group")
    );

    // The first access in fixed is an outlined load. The signal handler must
    // classify its PC as guest code and unwind to the active Wasm host frame.
    let depths = [base, compiled].map(|module| {
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst
            .get_typed_func::<(i32, i32), i32>(&mut store, "run")
            .unwrap();
        let fixed = inst.get_typed_func::<(), i32>(&mut store, "fixed").unwrap();
        assert_eq!(run.call(&mut store, (0, 0)).unwrap(), 7);
        assert_eq!(
            run.call(&mut store, (131072, 0))
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::MemoryOutOfBounds)
        );
        let handle = store.interrupt_handle();
        handle.interrupt();
        assert_eq!(
            fixed
                .call(&mut store, ())
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::Interrupt)
        );
        handle.cancel();
        assert_eq!(fixed.call(&mut store, ()).unwrap(), 14);
        let (mut lo, mut hi) = (0, 100_000);
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            match run.call(&mut store, (0, mid)) {
                Ok(_) => lo = mid,
                Err(e) => {
                    assert_eq!(e.downcast_ref::<Trap>(), Some(&Trap::StackOverflow));
                    hi = mid;
                }
            }
        }
        assert!(lo > 0 && hi < 100_000);
        lo
    });
    assert_eq!(depths[0], depths[1]);
}
