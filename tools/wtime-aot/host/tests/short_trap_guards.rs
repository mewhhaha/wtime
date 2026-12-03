//! Exercise every taken and untaken guard in an unrolled guest function.
#![cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    target_arch = "x86_64"
))]

use wtime_aot_host::{
    Caller, Config, Engine, Linker, Module, OptLevel, Store, StoreContextRestore, Trap,
};

#[test]
fn short_guards_keep_the_first_trap_and_resume_cleanly() {
    const STEPS: usize = 36;
    let step =
        "(local.set $total (i32.add (local.get $total) (i32.div_s (i32.const 30) (call $step))))";
    let wasm = wat::parse_str(format!(
        r#"(module
        (import "" "step" (func $step (result i32)))
        (func (export "run") (result i32) (local $total i32)
          {} (local.get $total)))"#,
        step.repeat(STEPS)
    ))
    .unwrap();
    let mut config = Config::new();
    config.cranelift_opt_level(OptLevel::Speed);
    let engine = Engine::new(&config).unwrap();
    let module =
        Module::new_with_store_context_restore(&engine, &wasm, StoreContextRestore::Shared)
            .unwrap();
    // Confirm that this guest actually exercised a short trap guard whose taken
    // target is another JNE. The long guard at that target must receive the
    // same flags as the source test of the internal trap-status register.
    let code = module.text();
    assert!(code.windows(5).enumerate().any(|(pc, seq)| {
        if seq[..4] != [0x45, 0x85, 0xdb, 0x75] {
            return false;
        }
        let dest = (pc + 5).checked_add_signed(isize::from(seq[4] as i8));
        dest.and_then(|d| code.get(d..d + 2)) == Some(&[0x0f, 0x85])
    }));
    #[derive(Default)]
    struct State {
        calls: usize,
        fail_at: usize,
        host_error: bool,
    }
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "",
            "step",
            |mut caller: Caller<'_, State>| -> wtime_aot_host::Result<i32> {
                let state = caller.data_mut();
                state.calls += 1;
                if state.calls != state.fail_at {
                    return Ok(5);
                }
                if state.host_error {
                    Err(Trap::UnreachableCodeReached.into())
                } else {
                    Ok(0)
                }
            },
        )
        .unwrap();
    let mut store = Store::new(&engine, State::default());
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let run = instance
        .get_typed_func::<(), i32>(&mut store, "run")
        .unwrap();
    for host_error in [true, false] {
        for fail_at in 1..=STEPS {
            *store.data_mut() = State {
                calls: 0,
                fail_at,
                host_error,
            };
            let err = run.call(&mut store, ()).unwrap_err();
            let expected = if host_error {
                Trap::UnreachableCodeReached
            } else {
                Trap::IntegerDivisionByZero
            };
            assert_eq!(err.downcast_ref::<Trap>(), Some(&expected));
            assert_eq!(store.data().calls, fail_at);
        }
    }
    *store.data_mut() = State::default();
    assert_eq!(run.call(&mut store, ()).unwrap(), STEPS as i32 * 6);
    assert_eq!(store.data().calls, STEPS);
}
