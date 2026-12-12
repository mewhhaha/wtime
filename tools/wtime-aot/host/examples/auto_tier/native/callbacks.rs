//! Exercise the real ABI trampoline with guest frames on the stack.
use super::*;
use std::time::Instant;

type Allocate = unsafe extern "C" fn(*mut c_void, i32, *mut i32, *mut u8) -> i32;

struct Host {
    session: Option<Session>,
    allocate: Allocate,
    installed: usize,
    wait: bool,
}

unsafe extern "C" fn callback(
    user: *mut c_void,
    active: *mut c_void,
    _: u32,
    _: u64,
    arg: u64,
    out: *mut u64,
) -> i32 {
    // SAFETY: this test owns the only guest thread. No guest calls or
    // references to the session span a poll. No Rust unwind crosses the ABI.
    let host = user.cast::<Host>();
    let until = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let Some(session) = (unsafe { (*host).session.as_mut() }) else {
            return 1;
        };
        match unsafe { session.poll() } {
            Ok(Some(batch)) => {
                unsafe { (*host).installed += batch.hot };
                break;
            }
            Ok(None) if !unsafe { (*host).wait } => break,
            Ok(None) if Instant::now() < until => std::thread::yield_now(),
            _ => return 1,
        }
    }
    // The active allocator calls the just-promoted helper while the original
    // main frame is suspended. Its result uses the same mutable global.
    let allocate = unsafe { (*host).allocate };
    let (mut value, mut trap) = (0, 0);
    if unsafe { allocate(active, arg as i32, &mut value, &mut trap) } != 0 {
        return 1;
    }
    unsafe { out.write(value as u64) };
    0
}

#[test]
fn suspended_main_can_promote_reenter_and_unload_during_compilation() {
    let wasm = wat::parse_str(
        r#"(module
        (import "test" "callback" (func $cb (param i32) (result i32)))
        (memory 1)
        (global $n (mut i32) (i32.const 0))
        (func $step (param i32) (result i32)
            (global.set $n (i32.add (global.get $n) (local.get 0)))
            (global.get $n))
        (func (export "wtime:allocate") (param i32) (result i32)
            (call $step (local.get 0)))
        (func (export "main") (param i32) (result i32)
            (drop (call $step (i32.const 1))) (drop (call $step (i32.const 1)))
            (drop (call $step (i32.const 1))) (drop (call $step (i32.const 1)))
            (i32.add (call $cb (i32.const 10)) (call $step (i32.const 1)))))"#,
    )
    .unwrap();
    let (_, isa) = resolve_x64_isa("native").unwrap();
    let (image, plan) = TieringPlan::start(&wasm, isa, 1).unwrap();
    let plan = Arc::new(plan);
    for wait in [true, false, true] {
        let lib = Library::load(&image).unwrap();
        let call = lib.call_export().unwrap();
        // SAFETY: fresh compiler output; symbols have the declared ABI.
        // The host and the libraries stay live until after guest destruction.
        unsafe {
            let new =
                std::mem::transmute::<*mut c_void, New>(lib.symbol(c"wtime_aot_new").unwrap());
            let release =
                std::mem::transmute::<*mut c_void, Release>(lib.symbol(c"wtime_aot_drop").unwrap());
            let allocate = std::mem::transmute::<*mut c_void, Allocate>(
                lib.symbol(c"wtime_aot_active_allocate").unwrap(),
            );
            let mut host = Host {
                session: None,
                allocate,
                installed: 0,
                wait,
            };
            let mut trap = 0;
            let ctx = NonNull::new(new(
                (&raw mut host).cast(),
                callback as *mut c_void,
                0,
                &mut trap,
            ))
            .unwrap();
            host.session = Some(Session::attach(Arc::clone(&plan), ctx, call as usize));
            let mut result = 0;
            let rc = call(ctx.as_ptr(), b"main".as_ptr(), 4, 0, &mut result, &mut trap);
            let count = ctx
                .as_ptr()
                .byte_add(plan.slots().counts)
                .cast::<u64>()
                .read();
            release(ctx.as_ptr());
            drop(host.session.take());
            assert_eq!((rc, trap, result), (0, 0, 29));
            assert_eq!(host.installed, usize::from(wait));
            assert_eq!(count, if wait { 4 } else { 6 });
        }
    }
}
