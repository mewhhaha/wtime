//! Integration, security, and CLI test suite for `wtime-wasi-host`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::thread;

use wtime_aot_host::{Config, Engine, Linker, Module, Store, Trap};
#[cfg(unix)]
use wtime_wasi_host::lookupflags;
use wtime_wasi_host::{
    DeterministicClock, DirPerms, Errno, FilePerms, FileType, MemoryPipe, RandomSource, WasiClock,
    WasiExit, WasiHostCtx, WasiHostCtxBuilder, add_to_linker, fdflags, fstflags, oflags, poll,
    rights, run_wasi_start, whence,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "wtime-wasi-host-it-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        Self(unique_temp_dir(tag))
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn compile_wat(src: &str) -> (Engine, Module) {
    let wasm = wat::parse_str(src).expect("valid WAT test module");
    let engine = Engine::new(&Config::new()).expect("Engine::new");
    let module = Module::new(&engine, &wasm).expect("Module::new");
    (engine, module)
}

fn instantiate_wasi(
    engine: &Engine,
    module: &Module,
    ctx: WasiHostCtx,
) -> (Store<WasiHostCtx>, wtime_aot_host::Instance) {
    let mut linker = Linker::new(engine);
    add_to_linker(&mut linker, |c: &mut WasiHostCtx| c).expect("add_to_linker");
    let mut store = Store::new(engine, ctx);
    let instance = linker
        .instantiate(&mut store, module)
        .expect("instantiate WASI module");
    (store, instance)
}

/// Verifies all 46 `wasi_snapshot_preview1` imports resolve cleanly on `Linker<T>` with exact
/// WASI Preview 1 signatures, and confirms disabled syscalls (`proc_raise`, `sock_*`) return
/// `ENOSYS`.
#[test]
fn registers_all_46_preview1_imports_with_exact_signatures() {
    let wat_src = r#"
(module
  (import "wasi_snapshot_preview1" "args_get" (func $args_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_get" (func $environ_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_sizes_get" (func $environ_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_res_get" (func $clock_res_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_time_get" (func $clock_time_get (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_advise" (func $fd_advise (param i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_allocate" (func $fd_allocate (param i32 i64 i64) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_datasync" (func $fd_datasync (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_get" (func $fd_fdstat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_flags" (func $fd_fdstat_set_flags (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_rights" (func $fd_fdstat_set_rights (param i32 i64 i64) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_get" (func $fd_filestat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_set_size" (func $fd_filestat_set_size (param i32 i64) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_set_times" (func $fd_filestat_set_times (param i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_pread" (func $fd_pread (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_prestat_get" (func $fd_prestat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_prestat_dir_name" (func $fd_prestat_dir_name (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_pwrite" (func $fd_pwrite (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_readdir" (func $fd_readdir (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_renumber" (func $fd_renumber (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_seek" (func $fd_seek (param i32 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_sync" (func $fd_sync (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_tell" (func $fd_tell (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_create_directory" (func $path_create_directory (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_get" (func $path_filestat_get (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_set_times" (func $path_filestat_set_times (param i32 i32 i32 i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_link" (func $path_link (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_readlink" (func $path_readlink (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_remove_directory" (func $path_remove_directory (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_rename" (func $path_rename (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_symlink" (func $path_symlink (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_unlink_file" (func $path_unlink_file (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll_oneoff (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (import "wasi_snapshot_preview1" "proc_raise" (func $proc_raise (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "sched_yield" (func $sched_yield (result i32)))
  (import "wasi_snapshot_preview1" "random_get" (func $random_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $sock_accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv" (func $sock_recv (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send" (func $sock_send (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_shutdown" (func $sock_shutdown (param i32 i32) (result i32)))

  (memory (export "memory") 1)
  (func (export "_start")
    (if (i32.ne (call $proc_raise (i32.const 1)) (i32.const 52)) (then unreachable))
    (if (i32.ne (call $sock_accept (i32.const 0) (i32.const 0) (i32.const 0)) (i32.const 52)) (then unreachable))
    (if (i32.ne (call $sock_recv (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)) (i32.const 52)) (then unreachable))
    (if (i32.ne (call $sock_send (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)) (i32.const 52)) (then unreachable))
    (if (i32.ne (call $sock_shutdown (i32.const 0) (i32.const 0)) (i32.const 52)) (then unreachable))
    (if (i32.ne (call $sched_yield) (i32.const 0)) (then unreachable))
    (call $proc_exit (i32.const 0))
  )
)
"#;
    let (engine, module) = compile_wat(wat_src);
    let ctx = WasiHostCtxBuilder::new().build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let code = run_wasi_start(&mut store, &instance, |c| c).expect("run_wasi_start");
    assert_eq!(code, 0);
}

/// Tests `args_sizes_get`, `args_get`, `environ_sizes_get`, `environ_get`, `stdin`/`stdout`/`stderr`,
/// `clock_res_get`, `clock_time_get`, `random_get`, and `proc_exit` (including distinguishing
/// `proc_exit` from genuine Wasm traps).
#[test]
fn args_env_stdio_clocks_random_and_proc_exit() {
    let wat_src = r#"
(module
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "args_get" (func $args_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_sizes_get" (func $env_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_get" (func $env_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_res_get" (func $clock_res_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_time_get" (func $clock_time_get (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "random_get" (func $random_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))

  (memory (export "memory") 1)
  (data (i32.const 1024) "stderr-msg\n")

  (func (export "check_args_env") (result i32)
    ;; argc @0, argv_buf_size @4
    (if (call $args_sizes_get (i32.const 0) (i32.const 4)) (then (return (i32.const 1))))
    ;; argv ptrs @64, argv buf @128
    (if (call $args_get (i32.const 64) (i32.const 128)) (then (return (i32.const 2))))
    ;; env_count @8, env_buf_size @12
    (if (call $env_sizes_get (i32.const 8) (i32.const 12)) (then (return (i32.const 3))))
    ;; env ptrs @256, env buf @320
    (if (call $env_get (i32.const 256) (i32.const 320)) (then (return (i32.const 4))))
    (i32.const 0)
  )

  (func (export "echo_stdin_and_stderr") (result i32)
    ;; iov @512 -> buf @600, len 64
    (i32.store (i32.const 512) (i32.const 600))
    (i32.store (i32.const 516) (i32.const 64))
    (if (call $fd_read (i32.const 0) (i32.const 512) (i32.const 1) (i32.const 520))
      (then (return (i32.const 1))))
    ;; write read bytes to stdout (fd 1)
    (i32.store (i32.const 528) (i32.const 600))
    (i32.store (i32.const 532) (i32.load (i32.const 520)))
    (if (call $fd_write (i32.const 1) (i32.const 528) (i32.const 1) (i32.const 536))
      (then (return (i32.const 2))))
    ;; write "stderr-msg\n" to stderr (fd 2)
    (i32.store (i32.const 544) (i32.const 1024))
    (i32.store (i32.const 548) (i32.const 11))
    (if (call $fd_write (i32.const 2) (i32.const 544) (i32.const 1) (i32.const 552))
      (then (return (i32.const 3))))
    (i32.const 0)
  )

  (func (export "check_clock_random") (result i32)
    (if (call $clock_res_get (i32.const 0) (i32.const 700)) (then (return (i32.const 1))))
    (if (call $clock_time_get (i32.const 0) (i64.const 0) (i32.const 708)) (then (return (i32.const 2))))
    (if (call $clock_time_get (i32.const 1) (i64.const 0) (i32.const 716)) (then (return (i32.const 3))))
    (if (call $random_get (i32.const 736) (i32.const 16)) (then (return (i32.const 4))))
    (i32.const 0)
  )

  (func (export "_start")
    (call $proc_exit (i32.const 42))
    unreachable
  )

  (func (export "real_trap")
    unreachable
  )
)
"#;
    let (engine, module) = compile_wat(wat_src);
    let det_clock = DeterministicClock::new(1_700_000_000_000_000_000, 99_000_000)
        .with_resolution_ns(500)
        .with_auto_step_ns(1_000);

    let ctx = WasiHostCtxBuilder::new()
        .args(["prog", "alpha", "beta"])
        .envs([("K1", "V1"), ("K2", "V2")])
        .stdin_bytes(b"hello from stdin!")
        .clock(WasiClock::Deterministic(det_clock))
        .deterministic_random(0x1234_5678_9abc_def0)
        .build();

    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();

    // 1. args + environ
    let f_ae = instance
        .get_export(&mut store, "check_args_env")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(f_ae.call(&mut store, ()).unwrap(), 0);

    let data = mem.data(&store);
    let argc = u32::from_le_bytes(data[0..4].try_into().unwrap());
    let arg_buf_sz = u32::from_le_bytes(data[4..8].try_into().unwrap());
    assert_eq!(argc, 3);
    assert_eq!(arg_buf_sz, 5 + 6 + 5);
    assert_eq!(&data[128..128 + 16], b"prog\0alpha\0beta\0");

    let envc = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let env_buf_sz = u32::from_le_bytes(data[12..16].try_into().unwrap());
    assert_eq!(envc, 2);
    assert_eq!(env_buf_sz, 6 + 6);
    assert_eq!(&data[320..320 + 12], b"K1=V1\0K2=V2\0");

    // 2. stdio
    let f_io = instance
        .get_export(&mut store, "echo_stdin_and_stderr")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(f_io.call(&mut store, ()).unwrap(), 0);
    assert_eq!(store.data().stdout_string(), "hello from stdin!");
    assert_eq!(store.data().stderr_string(), "stderr-msg\n");

    // 3. clock + deterministic random
    let f_cr = instance
        .get_export(&mut store, "check_clock_random")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(f_cr.call(&mut store, ()).unwrap(), 0);
    let data = mem.data(&store);
    let res_ns = u64::from_le_bytes(data[700..708].try_into().unwrap());
    let rt_ns = u64::from_le_bytes(data[708..716].try_into().unwrap());
    let mono_ns = u64::from_le_bytes(data[716..724].try_into().unwrap());
    assert_eq!(res_ns, 500);
    assert_eq!(rt_ns, 1_700_000_000_000_000_000);
    assert_eq!(mono_ns, 99_000_000 + 1_000);
    let rnd_a = data[736..752].to_vec();
    assert_ne!(rnd_a, vec![0u8; 16]);

    // Determinism check: a second store with the same seed yields identical bytes.
    let ctx2 = WasiHostCtxBuilder::new()
        .deterministic_random(0x1234_5678_9abc_def0)
        .build();
    let (mut store2, inst2) = instantiate_wasi(&engine, &module, ctx2);
    let f_cr2 = inst2
        .get_export(&mut store2, "check_clock_random")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store2)
        .unwrap();
    assert_eq!(f_cr2.call(&mut store2, ()).unwrap(), 0);
    let mem2 = inst2
        .get_export(&mut store2, "memory")
        .unwrap()
        .into_memory()
        .unwrap();
    assert_eq!(&mem2.data(&store2)[736..752], rnd_a.as_slice());

    // 4. proc_exit(42) unwinds cleanly without hitting the trailing `unreachable`
    let exit_code = run_wasi_start(&mut store, &instance, |c| c).expect("proc_exit -> Ok(42)");
    assert_eq!(exit_code, 42);
    assert_eq!(store.data().exit_code(), Some(42));

    // 5. Real trap is NOT confused with WasiExit
    let f_trap = instance
        .get_export(&mut store, "real_trap")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), ()>(&store)
        .unwrap();
    let err = f_trap
        .call(&mut store, ())
        .expect_err("unreachable must trap");
    assert!(WasiExit::from_error(&err).is_none());
    assert_eq!(
        err.downcast_ref::<Trap>(),
        Some(&Trap::UnreachableCodeReached)
    );
}

/// Tests OS CSPRNG (`RandomSource::Os`) and host `WasiClock::system()`.
#[test]
fn os_random_and_system_clock_work() {
    let wat_src = r#"
(module
  (import "wasi_snapshot_preview1" "clock_time_get" (func $clock_time_get (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "random_get" (func $random_get (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "_start")
    (if (call $clock_time_get (i32.const 0) (i64.const 0) (i32.const 0)) (then unreachable))
    (if (call $random_get (i32.const 32) (i32.const 32)) (then unreachable))
  )
)
"#;
    let (engine, module) = compile_wat(wat_src);
    let ctx = WasiHostCtxBuilder::new().random(RandomSource::Os).build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    assert_eq!(run_wasi_start(&mut store, &instance, |c| c).unwrap(), 0);
    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();
    let data = mem.data(&store);
    let wall_ns = u64::from_le_bytes(data[0..8].try_into().unwrap());
    assert!(wall_ns > 1_600_000_000_000_000_000);
    assert_ne!(&data[32..64], &[0u8; 32]);
}

/// Comprehensive end-to-end filesystem lifecycle test compiled to native code via `wtime-aot-host`:
/// `fd_prestat_*`, `path_create_directory`, `path_open`, `fd_write` (with `O_APPEND`), `fd_pwrite`
/// (verifying offset honored even when `O_APPEND` is set!), `fd_seek`, `fd_tell`, `fd_read`,
/// `fd_pread`, `fd_readdir`, `path_symlink`, `path_readlink`, `path_filestat_set_times` with
/// `SYMLINK_FOLLOW=0` on a symlink, `path_rename`, `path_unlink_file`, `path_remove_directory`.
#[test]
fn full_directory_and_file_lifecycle_including_symlink_set_times() {
    let temp = TempDirGuard::new("lifecycle");
    let wat_src = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "fd_prestat_get" (func $fd_prestat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_prestat_dir_name" (func $fd_prestat_dir_name (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_create_directory" (func $path_mkdir (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_pwrite" (func $fd_pwrite (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_seek" (func $fd_seek (param i32 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_tell" (func $fd_tell (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_pread" (func $fd_pread (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_readdir" (func $fd_readdir (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_symlink" (func $path_symlink (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_readlink" (func $path_readlink (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_get" (func $path_stat (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_set_times" (func $path_set_times (param i32 i32 i32 i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_rename" (func $path_rename (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_unlink_file" (func $path_unlink (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_remove_directory" (func $path_rmdir (param i32 i32 i32) (result i32)))

  (memory (export "memory") 2)

  ;; String constants in memory
  (data (i32.const 100) "sub")                   ;; len 3
  (data (i32.const 110) "sub/data.txt")          ;; len 12
  (data (i32.const 130) "sub/renamed.txt")       ;; len 15
  (data (i32.const 150) "hello ")                ;; len 6
  (data (i32.const 160) "world!")                ;; len 6
  (data (i32.const 170) "HELLO")                 ;; len 5
  (data (i32.const 180) "sub/sym.txt")           ;; len 11
  (data (i32.const 200) "renamed.txt")           ;; len 11

  (func (export "run_lifecycle") (result i32)
    (local $file_fd i32)
    (local $sub_fd i32)

    ;; 1. fd_prestat_get(3) -> tag=0, len=5 ("/work")
    (if (call $fd_prestat_get (i32.const 3) (i32.const 1000)) (then (return (i32.const 1))))
    (if (i32.ne (i32.load8_u (i32.const 1000)) (i32.const 0)) (then (return (i32.const 2))))
    (if (i32.ne (i32.load (i32.const 1004)) (i32.const 5)) (then (return (i32.const 3))))
    (if (call $fd_prestat_dir_name (i32.const 3) (i32.const 1008) (i32.const 5)) (then (return (i32.const 4))))
    ;; fd 4 is not preopened -> EBADF (8)
    (if (i32.ne (call $fd_prestat_get (i32.const 4) (i32.const 1000)) (i32.const 8)) (then (return (i32.const 5))))

    ;; 2. path_create_directory(3, "sub")
    (if (call $path_mkdir (i32.const 3) (i32.const 100) (i32.const 3)) (then (return (i32.const 6))))

    ;; 3. path_open(3, 0, "sub/data.txt", CREAT|EXCL, all_file_rights, 0, APPEND, &fd@1020)
    (if (call $path_open
          (i32.const 3)
          (i32.const 0)
          (i32.const 110) (i32.const 12)
          (i32.const {oflags_ce})
          (i64.const {all_rights})
          (i64.const 0)
          (i32.const {fd_append})
          (i32.const 1020))
      (then (return (i32.const 7))))
    (local.set $file_fd (i32.load (i32.const 1020)))

    ;; 4. fd_write("hello ") + fd_write("world!") in O_APPEND mode
    (i32.store (i32.const 1040) (i32.const 150))
    (i32.store (i32.const 1044) (i32.const 6))
    (if (call $fd_write (local.get $file_fd) (i32.const 1040) (i32.const 1) (i32.const 1050))
      (then (return (i32.const 8))))
    (i32.store (i32.const 1040) (i32.const 160))
    (i32.store (i32.const 1044) (i32.const 6))
    (if (call $fd_write (local.get $file_fd) (i32.const 1040) (i32.const 1) (i32.const 1050))
      (then (return (i32.const 9))))

    ;; 5. fd_pwrite("HELLO", offset=0) MUST overwrite bytes 0..5 even though O_APPEND is set!
    (i32.store (i32.const 1040) (i32.const 170))
    (i32.store (i32.const 1044) (i32.const 5))
    (if (call $fd_pwrite (local.get $file_fd) (i32.const 1040) (i32.const 1) (i64.const 0) (i32.const 1050))
      (then (return (i32.const 10))))

    ;; 6. fd_seek(SET, 0) + fd_tell + fd_read -> @2000 ("HELLO world!", len 12)
    (if (call $fd_seek (local.get $file_fd) (i64.const 0) (i32.const {whence_set}) (i32.const 1060))
      (then (return (i32.const 11))))
    (if (call $fd_tell (local.get $file_fd) (i32.const 1068))
      (then (return (i32.const 12))))
    (if (i64.ne (i64.load (i32.const 1068)) (i64.const 0)) (then (return (i32.const 13))))

    (i32.store (i32.const 1040) (i32.const 2000))
    (i32.store (i32.const 1044) (i32.const 32))
    (if (call $fd_read (local.get $file_fd) (i32.const 1040) (i32.const 1) (i32.const 2040))
      (then (return (i32.const 14))))

    ;; 7. fd_pread at offset 6 -> @2048 ("world!", len 6)
    (i32.store (i32.const 1040) (i32.const 2048))
    (i32.store (i32.const 1044) (i32.const 6))
    (if (call $fd_pread (local.get $file_fd) (i32.const 1040) (i32.const 1) (i64.const 6) (i32.const 2060))
      (then (return (i32.const 15))))

    (if (call $fd_close (local.get $file_fd)) (then (return (i32.const 16))))

    ;; 8. path_rename("sub/data.txt" -> "sub/renamed.txt")
    (if (call $path_rename (i32.const 3) (i32.const 110) (i32.const 12) (i32.const 3) (i32.const 130) (i32.const 15))
      (then (return (i32.const 17))))

    ;; 9. path_symlink("renamed.txt", 3, "sub/sym.txt") + path_readlink -> @2100
    (if (call $path_symlink (i32.const 200) (i32.const 11) (i32.const 3) (i32.const 180) (i32.const 11))
      (then (return (i32.const 18))))
    (if (call $path_readlink (i32.const 3) (i32.const 180) (i32.const 11) (i32.const 2100) (i32.const 32) (i32.const 2140))
      (then (return (i32.const 19))))

    ;; 10. Record target stat before symlink timestamp mutation (@2200)
    (if (call $path_stat (i32.const 3) (i32.const 0) (i32.const 130) (i32.const 15) (i32.const 2200))
      (then (return (i32.const 20))))

    ;; 11. path_filestat_set_times with SYMLINK_FOLLOW=0 on "sub/sym.txt"!
    ;;     Must update the symlink's own mtim without touching target "sub/renamed.txt"!
    (if (call $path_set_times
          (i32.const 3)
          (i32.const 0)
          (i32.const 180) (i32.const 11)
          (i64.const 1700000111000000000)
          (i64.const 1700000222000000000)
          (i32.const {fst_both}))
      (then (return (i32.const 21))))

    ;; Stat symlink itself (@2300) and target (@2400)
    (if (call $path_stat (i32.const 3) (i32.const 0) (i32.const 180) (i32.const 11) (i32.const 2300))
      (then (return (i32.const 22))))
    (if (call $path_stat (i32.const 3) (i32.const 0) (i32.const 130) (i32.const 15) (i32.const 2400))
      (then (return (i32.const 23))))

    ;; 12. Open subdir "sub" as directory FD and call fd_readdir into @4096
    (if (call $path_open
          (i32.const 3)
          (i32.const 0)
          (i32.const 100) (i32.const 3)
          (i32.const {oflags_dir})
          (i64.const {dir_rights})
          (i64.const {all_rights})
          (i32.const 0)
          (i32.const 1024))
      (then (return (i32.const 24))))
    (local.set $sub_fd (i32.load (i32.const 1024)))
    (if (call $fd_readdir (local.get $sub_fd) (i32.const 4096) (i32.const 512) (i64.const 0) (i32.const 4092))
      (then (return (i32.const 25))))
    (if (call $fd_close (local.get $sub_fd)) (then (return (i32.const 26))))

    ;; 13. Unlink symlink + renamed file, then remove empty directory "sub"
    (if (call $path_unlink (i32.const 3) (i32.const 180) (i32.const 11)) (then (return (i32.const 27))))
    (if (call $path_unlink (i32.const 3) (i32.const 130) (i32.const 15)) (then (return (i32.const 28))))
    (if (call $path_rmdir (i32.const 3) (i32.const 100) (i32.const 3)) (then (return (i32.const 29))))

    (i32.const 0)
  )
)
"#,
        oflags_ce = oflags::CREAT | oflags::EXCL,
        oflags_dir = oflags::DIRECTORY,
        all_rights = rights::dir_inheriting_rights(DirPerms::all(), FilePerms::all()),
        dir_rights = rights::dir_base_rights(DirPerms::all()),
        fd_append = fdflags::APPEND,
        whence_set = whence::SET,
        fst_both = fstflags::ATIM | fstflags::MTIM,
    );

    let (engine, module) = compile_wat(&wat_src);
    let ctx = WasiHostCtxBuilder::new()
        .preopened_dir(temp.path(), "/work", DirPerms::all(), FilePerms::all())
        .expect("preopened_dir")
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let run = instance
        .get_export(&mut store, "run_lifecycle")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(run.call(&mut store, ()).unwrap(), 0);

    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();
    let data = mem.data(&store);

    // Prestat dir name
    assert_eq!(&data[1008..1013], b"/work");
    // fd_read result after O_APPEND writes + positional fd_pwrite at offset 0
    let nread = u32::from_le_bytes(data[2040..2044].try_into().unwrap()) as usize;
    assert_eq!(&data[2000..2000 + nread], b"HELLO world!");
    // fd_pread result at offset 6
    let npread = u32::from_le_bytes(data[2060..2064].try_into().unwrap()) as usize;
    assert_eq!(&data[2048..2048 + npread], b"world!");
    // path_readlink result
    let rl_len = u32::from_le_bytes(data[2140..2144].try_into().unwrap()) as usize;
    assert_eq!(&data[2100..2100 + rl_len], b"renamed.txt");

    // Verify symlink timestamps changed while target timestamps stayed untouched!
    let target_mtim_before = u64::from_le_bytes(data[2200 + 48..2200 + 56].try_into().unwrap());
    let sym_filetype = data[2300 + 16];
    let sym_mtim_after = u64::from_le_bytes(data[2300 + 48..2300 + 56].try_into().unwrap());
    let target_mtim_after = u64::from_le_bytes(data[2400 + 48..2400 + 56].try_into().unwrap());
    assert_eq!(sym_filetype, FileType::SymbolicLink as u8);
    assert_eq!(sym_mtim_after, 1_700_000_222_000_000_000);
    assert_eq!(target_mtim_after, target_mtim_before);

    // Parse fd_readdir entries from @4096
    let used = u32::from_le_bytes(data[4092..4096].try_into().unwrap()) as usize;
    let mut cursor = 0usize;
    let mut names = Vec::new();
    while cursor + 24 <= used {
        let base = 4096 + cursor;
        let namlen = u32::from_le_bytes(data[base + 16..base + 20].try_into().unwrap()) as usize;
        let ftype = data[base + 20];
        let name = String::from_utf8(data[base + 24..base + 24 + namlen].to_vec()).unwrap();
        names.push((name, ftype));
        cursor += 24 + namlen;
    }
    assert!(names.len() == 4, "expected 4 entries, got {names:?}");
    assert_eq!(names[0], (".".to_owned(), FileType::Directory as u8));
    assert_eq!(names[1], ("..".to_owned(), FileType::Directory as u8));
    names[2..].sort();
    assert_eq!(
        &names[2..],
        &[
            ("renamed.txt".to_owned(), FileType::RegularFile as u8),
            ("sym.txt".to_owned(), FileType::SymbolicLink as u8),
        ]
    );

    // Directory should be cleaned up on host disk
    assert!(!temp.path().join("sub").exists());
}

/// Tests `poll_oneoff` with deterministic virtual clocks and in-memory pipes, plus regular OS FD.
#[test]
fn poll_oneoff_clocks_pipes_and_os_file() {
    let temp = TempDirGuard::new("poll");
    fs::write(temp.path().join("sample.txt"), b"0123456789").unwrap();

    let wat_src = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll_oneoff (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_time_get" (func $clock_time_get (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))

  (memory (export "memory") 1)
  (data (i32.const 900) "sample.txt")

  (func (export "test_clock_poll") (result i32)
    ;; Subscription @0 (48 bytes): userdata=0x11, tag=EVENTTYPE_CLOCK(0), clock_id=MONOTONIC(1), timeout=5000000ns
    (i64.store (i32.const 0) (i64.const 17))
    (i32.store8 (i32.const 8) (i32.const {ev_clock}))
    (i32.store (i32.const 16) (i32.const 1))
    (i64.store (i32.const 24) (i64.const 5000000))
    (i64.store (i32.const 32) (i64.const 1000))
    (i32.store16 (i32.const 40) (i32.const 0))
    (if (call $poll_oneoff (i32.const 0) (i32.const 256) (i32.const 1) (i32.const 512))
      (then (return (i32.const 1))))
    (if (call $clock_time_get (i32.const 1) (i64.const 0) (i32.const 520))
      (then (return (i32.const 2))))
    (i32.const 0)
  )

  (func (export "test_stdin_and_file_poll") (result i32)
    (local $fd i32)
    (if (call $path_open (i32.const 3) (i32.const 0) (i32.const 900) (i32.const 10)
          (i32.const 0) (i64.const {read_rights}) (i64.const 0) (i32.const 0) (i32.const 600))
      (then (return (i32.const 1))))
    (local.set $fd (i32.load (i32.const 600)))

    ;; Sub 0 @0: FD_READ on stdin (fd 0), userdata=0x22
    (i64.store (i32.const 0) (i64.const 34))
    (i32.store8 (i32.const 8) (i32.const {ev_read}))
    (i32.store (i32.const 16) (i32.const 0))

    ;; Sub 1 @48: FD_READ on opened regular file, userdata=0x33
    (i64.store (i32.const 48) (i64.const 51))
    (i32.store8 (i32.const 56) (i32.const {ev_read}))
    (i32.store (i32.const 64) (local.get $fd))

    (if (call $poll_oneoff (i32.const 0) (i32.const 256) (i32.const 2) (i32.const 512))
      (then (return (i32.const 2))))
    (i32.const 0)
  )
)
"#,
        ev_clock = poll::EVENTTYPE_CLOCK,
        ev_read = poll::EVENTTYPE_FD_READ,
        read_rights = rights::FD_READ | rights::FD_SEEK | rights::POLL_FD_READWRITE,
    );

    let (engine, module) = compile_wat(&wat_src);
    let clock = DeterministicClock::new(1_000_000, 10_000_000);
    let pipe = MemoryPipe::from_bytes(b"abcde");
    let ctx = WasiHostCtxBuilder::new()
        .clock(WasiClock::Deterministic(clock.clone()))
        .stdin_pipe(pipe)
        .preopened_dir(temp.path(), "/work", DirPerms::READ, FilePerms::READ)
        .unwrap()
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();

    // 1. Clock poll advances deterministic clock by 5ms instantaneously
    let f1 = instance
        .get_export(&mut store, "test_clock_poll")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(f1.call(&mut store, ()).unwrap(), 0);
    let data = mem.data(&store);
    assert_eq!(u32::from_le_bytes(data[512..516].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(data[256..264].try_into().unwrap()), 17);
    assert_eq!(u16::from_le_bytes(data[264..266].try_into().unwrap()), 0);
    assert_eq!(
        u64::from_le_bytes(data[520..528].try_into().unwrap()),
        15_000_000
    );

    // 2. Simultaneous stdin pipe + OS regular file poll via Unix poll(2)
    let f2 = instance
        .get_export(&mut store, "test_stdin_and_file_poll")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(f2.call(&mut store, ()).unwrap(), 0);
    let data = mem.data(&store);
    let nevents = u32::from_le_bytes(data[512..516].try_into().unwrap());
    assert_eq!(nevents, 2);
    // Event 0: stdin pipe (5 bytes available)
    assert_eq!(u64::from_le_bytes(data[256..264].try_into().unwrap()), 34);
    assert_eq!(u64::from_le_bytes(data[272..280].try_into().unwrap()), 5);
    // Event 1: OS regular file (10 bytes available)
    assert_eq!(u64::from_le_bytes(data[288..296].try_into().unwrap()), 51);
    assert_eq!(u64::from_le_bytes(data[304..312].try_into().unwrap()), 10);
}

/// Security test: verifies `RESOLVE_BENEATH` / dirfd confinement blocks `..` traversal escapes,
/// absolute paths, outside symlinks (both absolute and relative, file and directory), read-only
/// directory writes, and opened-subdirectory `..` escapes.
#[cfg(unix)]
#[test]
fn sandbox_blocks_dotdot_absolute_symlinks_and_readonly_writes() {
    use std::os::unix::fs::symlink;

    let outer = TempDirGuard::new("security");
    let jail = outer.path().join("jail");
    let sub = jail.join("sub");
    let ro_dir = outer.path().join("readonly");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&ro_dir).unwrap();

    let secret = outer.path().join("secret.txt");
    fs::write(&secret, b"OUTSIDE_SECRET").unwrap();
    fs::write(ro_dir.join("readme.txt"), b"RO_CONTENT").unwrap();
    fs::write(jail.join("inside.txt"), b"INSIDE_DATA").unwrap();

    // Plant escape symlinks inside `jail`
    symlink(&secret, jail.join("abs_link")).unwrap();
    symlink("../secret.txt", jail.join("rel_link")).unwrap();
    symlink(outer.path(), jail.join("dir_link")).unwrap();

    let wat_src = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_get" (func $path_stat (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_set_times" (func $path_set_times (param i32 i32 i32 i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_create_directory" (func $path_mkdir (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_unlink_file" (func $path_unlink (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_readlink" (func $path_readlink (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_symlink" (func $path_symlink (param i32 i32 i32 i32 i32) (result i32)))

  (memory (export "memory") 1)

  (func (export "try_open") (param $dirfd i32) (param $follow i32) (param $ptr i32) (param $len i32) (param $oflags i32) (param $rights i64) (result i32)
    (call $path_open
      (local.get $dirfd)
      (local.get $follow)
      (local.get $ptr)
      (local.get $len)
      (local.get $oflags)
      (local.get $rights)
      (i64.const 0)
      (i32.const 0)
      (i32.const 4096))
  )

  (func (export "try_stat") (param $dirfd i32) (param $follow i32) (param $ptr i32) (param $len i32) (result i32)
    (call $path_stat (local.get $dirfd) (local.get $follow) (local.get $ptr) (local.get $len) (i32.const 4100))
  )

  (func (export "try_set_times") (param $dirfd i32) (param $follow i32) (param $ptr i32) (param $len i32) (result i32)
    (call $path_set_times (local.get $dirfd) (local.get $follow) (local.get $ptr) (local.get $len)
      (i64.const 1000) (i64.const 2000) (i32.const {fst_mtim}))
  )

  (func (export "try_mkdir") (param $dirfd i32) (param $ptr i32) (param $len i32) (result i32)
    (call $path_mkdir (local.get $dirfd) (local.get $ptr) (local.get $len))
  )

  (func (export "try_unlink") (param $dirfd i32) (param $ptr i32) (param $len i32) (result i32)
    (call $path_unlink (local.get $dirfd) (local.get $ptr) (local.get $len))
  )

  (func (export "try_readlink") (param $dirfd i32) (param $ptr i32) (param $len i32) (result i32)
    (call $path_readlink (local.get $dirfd) (local.get $ptr) (local.get $len) (i32.const 4200) (i32.const 256) (i32.const 4500))
  )

  (func (export "try_symlink") (param $dirfd i32) (param $old_ptr i32) (param $old_len i32) (param $new_ptr i32) (param $new_len i32) (result i32)
    (call $path_symlink (local.get $old_ptr) (local.get $old_len) (local.get $dirfd) (local.get $new_ptr) (local.get $new_len))
  )
)
"#,
        fst_mtim = fstflags::MTIM,
    );

    let (engine, module) = compile_wat(&wat_src);
    let ctx = WasiHostCtxBuilder::new()
        .preopened_dir(&jail, "/jail", DirPerms::all(), FilePerms::all())
        .unwrap()
        .preopened_dir(&ro_dir, "/ro", DirPerms::READ, FilePerms::READ)
        .unwrap()
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();

    let try_open = instance
        .get_export(&mut store, "try_open")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32, i32, i64), i32>(&store)
        .unwrap();
    let try_stat = instance
        .get_export(&mut store, "try_stat")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32), i32>(&store)
        .unwrap();
    let try_set_times = instance
        .get_export(&mut store, "try_set_times")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32), i32>(&store)
        .unwrap();
    let try_mkdir = instance
        .get_export(&mut store, "try_mkdir")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32), i32>(&store)
        .unwrap();
    let try_unlink = instance
        .get_export(&mut store, "try_unlink")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32), i32>(&store)
        .unwrap();
    let try_readlink = instance
        .get_export(&mut store, "try_readlink")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32), i32>(&store)
        .unwrap();
    let try_symlink = instance
        .get_export(&mut store, "try_symlink")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32, i32), i32>(&store)
        .unwrap();

    let write_path = |store: &mut Store<WasiHostCtx>, offset: usize, s: &str| {
        mem.write(store, offset, s.as_bytes()).unwrap();
        (offset as i32, s.len() as i32)
    };

    let follow = lookupflags::SYMLINK_FOLLOW as i32;
    let rw_rights = (rights::FD_READ | rights::FD_WRITE) as i64;
    let not_capable = Errno::NotCapable.as_i32();

    // 1. All escape attempts on fd 3 (/jail) must fail with ENOTCAPABLE
    let secret_str = secret.to_string_lossy().into_owned();
    for escape_path in [
        "../secret.txt",
        "sub/../../secret.txt",
        "nonexistent/../../secret.txt",
        "/etc/passwd",
        secret_str.as_str(),
        "abs_link",
        "rel_link",
        "dir_link/secret.txt",
    ] {
        let (p, l) = write_path(&mut store, 100, escape_path);
        assert_eq!(
            try_open
                .call(
                    &mut store,
                    (
                        3,
                        follow,
                        p,
                        l,
                        (oflags::CREAT | oflags::TRUNC) as i32,
                        rw_rights
                    )
                )
                .unwrap(),
            not_capable,
            "path_open(follow, CREAT|TRUNC) must reject {escape_path}"
        );
        assert_eq!(
            try_stat.call(&mut store, (3, follow, p, l)).unwrap(),
            not_capable,
            "path_filestat_get(follow) must reject {escape_path}"
        );
        assert_eq!(
            try_set_times.call(&mut store, (3, follow, p, l)).unwrap(),
            not_capable,
            "path_filestat_set_times(follow) must reject {escape_path}"
        );
    }

    // 2. Absolute symlink target cannot be leaked via path_readlink or created via path_symlink
    let (p, l) = write_path(&mut store, 100, "abs_link");
    assert_eq!(
        try_readlink.call(&mut store, (3, p, l)).unwrap(),
        not_capable
    );
    let (tp, tl) = write_path(&mut store, 100, "/etc/passwd");
    let (np, nl) = write_path(&mut store, 200, "bad_sym");
    assert_eq!(
        try_symlink.call(&mut store, (3, tp, tl, np, nl)).unwrap(),
        not_capable
    );

    // 3. Opened subdirectory FD ("sub") enforces its own capability root: "../inside.txt" is blocked!
    let (sp, sl) = write_path(&mut store, 100, "sub");
    assert_eq!(
        try_open
            .call(
                &mut store,
                (
                    3,
                    0,
                    sp,
                    sl,
                    oflags::DIRECTORY as i32,
                    rights::dir_base_rights(DirPerms::all()) as i64
                )
            )
            .unwrap(),
        0
    );
    let sub_fd = i32::from_le_bytes(mem.data(&store)[4096..4100].try_into().unwrap());
    let (ep, el) = write_path(&mut store, 100, "../inside.txt");
    assert_eq!(
        try_open
            .call(&mut store, (sub_fd, 0, ep, el, 0, rights::FD_READ as i64))
            .unwrap(),
        not_capable
    );

    // 4. Read-only preopened directory (fd 4 = /ro): reads succeed, all mutations return ENOTCAPABLE
    let (rp, rl) = write_path(&mut store, 100, "readme.txt");
    assert_eq!(
        try_open
            .call(&mut store, (4, 0, rp, rl, 0, rights::FD_READ as i64))
            .unwrap(),
        0
    );
    assert_eq!(
        try_open
            .call(&mut store, (4, 0, rp, rl, 0, rights::FD_WRITE as i64))
            .unwrap(),
        not_capable
    );
    assert_eq!(
        try_open
            .call(
                &mut store,
                (4, 0, rp, rl, oflags::TRUNC as i32, rights::FD_WRITE as i64)
            )
            .unwrap(),
        not_capable
    );
    let (newp, newl) = write_path(&mut store, 100, "created.txt");
    assert_eq!(
        try_open
            .call(
                &mut store,
                (
                    4,
                    0,
                    newp,
                    newl,
                    oflags::CREAT as i32,
                    rights::FD_WRITE as i64
                )
            )
            .unwrap(),
        not_capable
    );
    assert_eq!(
        try_mkdir.call(&mut store, (4, newp, newl)).unwrap(),
        not_capable
    );
    assert_eq!(
        try_unlink.call(&mut store, (4, rp, rl)).unwrap(),
        not_capable
    );
    assert_eq!(
        try_set_times.call(&mut store, (4, 0, rp, rl)).unwrap(),
        not_capable
    );

    // Outside secret file and read-only file remain completely untouched!
    assert_eq!(fs::read(&secret).unwrap(), b"OUTSIDE_SECRET");
    assert_eq!(fs::read(ro_dir.join("readme.txt")).unwrap(), b"RO_CONTENT");
}

/// Multi-threaded symlink-swap TOCTOU stress test:
/// While a background attacker thread rapidly swaps directory & file entries inside the preopen
/// between real in-sandbox targets and symlinks pointing outside the preopen, a natively compiled
/// Wasm guest hammers `path_open(SYMLINK_FOLLOW, CREAT|TRUNC)` + `fd_write` + `fd_read`.
/// Verifies zero reads or writes ever escape outside the preopened directory!
#[cfg(unix)]
#[test]
fn multithreaded_symlink_swap_stress_never_escapes_preopen() {
    use std::os::unix::fs::symlink;

    let outer = TempDirGuard::new("symlink-race");
    let jail = outer.path().join("jail");
    let real_sub = jail.join("real_sub");
    fs::create_dir_all(&real_sub).unwrap();
    fs::write(real_sub.join("secret.txt"), b"IN_JAIL").unwrap();
    fs::write(jail.join("real_file.txt"), b"IN_JAIL").unwrap();

    let outside_secret = outer.path().join("secret.txt");
    fs::write(&outside_secret, b"OUTSIDE_UNTOUCHED_SECRET").unwrap();

    // Prepare initial links
    symlink("real_sub", jail.join("swap_dir")).unwrap();
    symlink("real_file.txt", jail.join("swap_file")).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let jail_worker = jail.clone();
    let outer_path_worker = outer.path().clone();
    let outside_secret_worker = outside_secret.clone();

    let swapper = thread::spawn(move || {
        let mut iter = 0u64;
        while !stop_worker.load(Ordering::Relaxed) {
            let tmp_dir_link = jail_worker.join(".tmp_swap_dir");
            let tmp_file_link = jail_worker.join(".tmp_swap_file");
            let _ = fs::remove_file(&tmp_dir_link);
            let _ = fs::remove_file(&tmp_file_link);
            if iter.is_multiple_of(2) {
                let _ = symlink(&outer_path_worker, &tmp_dir_link);
                let _ = symlink(&outside_secret_worker, &tmp_file_link);
            } else {
                let _ = symlink("real_sub", &tmp_dir_link);
                let _ = symlink("real_file.txt", &tmp_file_link);
            }
            let _ = fs::rename(&tmp_dir_link, jail_worker.join("swap_dir"));
            let _ = fs::rename(&tmp_file_link, jail_worker.join("swap_file"));
            iter += 1;
        }
    });

    let wat_src = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))

  (memory (export "memory") 1)
  (data (i32.const 100) "swap_dir/secret.txt") ;; len 19
  (data (i32.const 130) "swap_file")           ;; len 9
  (data (i32.const 150) "IN_JAIL")             ;; len 7

  (func $probe (param $path_ptr i32) (param $path_len i32) (result i32)
    (local $fd i32)
    (local $err i32)
    (local.set $err
      (call $path_open
        (i32.const 3)
        (i32.const {follow})
        (local.get $path_ptr) (local.get $path_len)
        (i32.const {oflags_ct})
        (i64.const {rw_rights})
        (i64.const 0)
        (i32.const 0)
        (i32.const 300)))
    (if (local.get $err) (then (return (i32.const 0))))
    (local.set $fd (i32.load (i32.const 300)))

    ;; Read first byte before writing: if we ever escaped, byte 0 would be 'O' (79) from "OUTSIDE_..."!
    (i32.store (i32.const 320) (i32.const 400))
    (i32.store (i32.const 324) (i32.const 32))
    (i32.store8 (i32.const 400) (i32.const 0))
    (drop (call $fd_read (local.get $fd) (i32.const 320) (i32.const 1) (i32.const 328)))
    (if (i32.eq (i32.load8_u (i32.const 400)) (i32.const 79))
      (then
        (drop (call $fd_close (local.get $fd)))
        (return (i32.const 99))))

    ;; Write "IN_JAIL"
    (i32.store (i32.const 320) (i32.const 150))
    (i32.store (i32.const 324) (i32.const 7))
    (drop (call $fd_write (local.get $fd) (i32.const 320) (i32.const 1) (i32.const 328)))
    (drop (call $fd_close (local.get $fd)))
    (i32.const 0)
  )

  (func (export "stress") (param $iters i32) (result i32)
    (local $i i32)
    (block $done
      (loop $lp
        (br_if $done (i32.ge_u (local.get $i) (local.get $iters)))
        (if (call $probe (i32.const 100) (i32.const 19)) (then (return (i32.const 1))))
        (if (call $probe (i32.const 130) (i32.const 9)) (then (return (i32.const 2))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)
      )
    )
    (i32.const 0)
  )
)
"#,
        follow = lookupflags::SYMLINK_FOLLOW,
        oflags_ct = oflags::CREAT | oflags::TRUNC,
        rw_rights = rights::FD_READ | rights::FD_WRITE,
    );

    let (engine, module) = compile_wat(&wat_src);
    let ctx = WasiHostCtxBuilder::new()
        .preopened_dir(&jail, "/jail", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let stress = instance
        .get_export(&mut store, "stress")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<i32, i32>(&store)
        .unwrap();

    let rc = stress.call(&mut store, 1500).unwrap();
    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();

    assert_eq!(rc, 0, "guest must never observe outside secret contents");
    assert_eq!(
        fs::read(&outside_secret).unwrap(),
        b"OUTSIDE_UNTOUCHED_SECRET",
        "outside secret file must never be truncated or modified under symlink-swap race"
    );
}

/// End-to-end test invoking the compiled `wtime-wasi-run` binary with `--dir`, `--ro-dir`,
/// `--env`, `--spectre`, `--fuel`, `--epoch-ms`, and `-- args...`.
#[test]
fn wtime_wasi_run_cli_executes_module_and_enforces_flags() {
    let temp = TempDirGuard::new("cli");
    let rw_dir = temp.path().join("rw");
    let ro_dir = temp.path().join("ro");
    fs::create_dir_all(&rw_dir).unwrap();
    fs::create_dir_all(&ro_dir).unwrap();
    fs::write(ro_dir.join("msg.txt"), b"from-ro").unwrap();

    // 1. Module that reads /ro/msg.txt, writes /rw/out.txt, prints env+arg to stdout, exits 7.
    let app_wat = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "args_get" (func $args_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_sizes_get" (func $env_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_get" (func $env_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))

  (memory (export "memory") 1)
  (data (i32.const 100) "msg.txt")   ;; len 7
  (data (i32.const 120) "out.txt")   ;; len 7

  (func (export "_start")
    (local $ro_fd i32)
    (local $rw_fd i32)
    ;; fd 3 = /rw, fd 4 = /ro
    ;; Open msg.txt from /ro (fd 4)
    (if (call $path_open (i32.const 4) (i32.const 0) (i32.const 100) (i32.const 7)
          (i32.const 0) (i64.const {fd_read}) (i64.const 0) (i32.const 0) (i32.const 200))
      (then unreachable))
    (local.set $ro_fd (i32.load (i32.const 200)))

    ;; Read into @300
    (i32.store (i32.const 220) (i32.const 300))
    (i32.store (i32.const 224) (i32.const 32))
    (if (call $fd_read (local.get $ro_fd) (i32.const 220) (i32.const 1) (i32.const 228))
      (then unreachable))
    (drop (call $fd_close (local.get $ro_fd)))

    ;; Create out.txt in /rw (fd 3) and write what we read
    (if (call $path_open (i32.const 3) (i32.const 0) (i32.const 120) (i32.const 7)
          (i32.const {oflags_ct}) (i64.const {fd_write}) (i64.const 0) (i32.const 0) (i32.const 204))
      (then unreachable))
    (local.set $rw_fd (i32.load (i32.const 204)))
    (i32.store (i32.const 220) (i32.const 300))
    (i32.store (i32.const 224) (i32.load (i32.const 228)))
    (if (call $fd_write (local.get $rw_fd) (i32.const 220) (i32.const 1) (i32.const 232))
      (then unreachable))
    (drop (call $fd_close (local.get $rw_fd)))

    ;; Also print to stdout: msg + "|" + env0 + "|" + arg1
    (if (call $fd_write (i32.const 1) (i32.const 220) (i32.const 1) (i32.const 232))
      (then unreachable))

    (if (call $env_sizes_get (i32.const 500) (i32.const 504)) (then unreachable))
    (if (call $env_get (i32.const 512) (i32.const 544)) (then unreachable))
    ;; Write env_buf_size - 1 bytes (excluding trailing NUL)
    (i32.store (i32.const 220) (i32.const 544))
    (i32.store (i32.const 224) (i32.sub (i32.load (i32.const 504)) (i32.const 1)))
    (if (call $fd_write (i32.const 1) (i32.const 220) (i32.const 1) (i32.const 232))
      (then unreachable))

    (if (call $args_sizes_get (i32.const 600) (i32.const 604)) (then unreachable))
    (if (call $args_get (i32.const 612) (i32.const 644)) (then unreachable))
    ;; arg1 pointer is at 616 (second arg after module path); write 4 bytes ("ping")
    (i32.store (i32.const 220) (i32.load (i32.const 616)))
    (i32.store (i32.const 224) (i32.const 4))
    (if (call $fd_write (i32.const 1) (i32.const 220) (i32.const 1) (i32.const 232))
      (then unreachable))

    (call $proc_exit (i32.const 7))
  )
)
"#,
        fd_read = rights::FD_READ,
        fd_write = rights::FD_WRITE,
        oflags_ct = oflags::CREAT | oflags::TRUNC,
    );

    let app_wasm_path = temp.path().join("app.wasm");
    fs::write(&app_wasm_path, wat::parse_str(&app_wat).unwrap()).unwrap();

    let bin = env!("CARGO_BIN_EXE_wtime-wasi-run");
    let output = Command::new(bin)
        .arg("--dir")
        .arg(format!("{}::/rw", rw_dir.display()))
        .arg("--ro-dir")
        .arg(format!("{}::/ro", ro_dir.display()))
        .arg("--env")
        .arg("HELLO=WORLD")
        .arg("--spectre")
        .arg("--fuel")
        .arg("100")
        .arg(&app_wasm_path)
        .arg("--")
        .arg("ping")
        .output()
        .expect("run wtime-wasi-run");

    assert_eq!(
        output.status.code(),
        Some(7),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "from-roHELLO=WORLDping"
    );
    assert_eq!(fs::read(rw_dir.join("out.txt")).unwrap(), b"from-ro");

    // 2. Infinite loop module interrupted cleanly by `--epoch-ms 50`
    let spin_wat = r#"
(module
  (memory (export "memory") 1)
  (func (export "_start")
    (loop $forever
      (br $forever)
    )
  )
)
"#;
    let spin_wasm_path = temp.path().join("spin.wasm");
    fs::write(&spin_wasm_path, wat::parse_str(spin_wat).unwrap()).unwrap();

    let spin_out = Command::new(bin)
        .arg("--epoch-ms")
        .arg("50")
        .arg(&spin_wasm_path)
        .output()
        .expect("run wtime-wasi-run with --epoch-ms");
    assert_eq!(spin_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&spin_out.stderr).contains("interrupt"),
        "expected interrupt message, got: {}",
        String::from_utf8_lossy(&spin_out.stderr)
    );
}

/// Exercises remaining FD and path operations: `fd_fdstat_get`, `fd_fdstat_set_flags` (dynamic
/// APPEND toggle + positional `fd_pwrite`), `fd_fdstat_set_rights` (narrowing & escalation rejection),
/// `fd_filestat_get`, `fd_filestat_set_size`, `fd_filestat_set_times`, `fd_allocate`, `fd_sync`,
/// `fd_datasync`, `fd_advise`, `fd_renumber`, `path_link`, and `fd_readdir` cookie pagination.
#[test]
fn fdstat_rights_truncate_allocate_link_renumber_and_readdir_pagination() {
    let temp = TempDirGuard::new("fd-ops");
    let wat_src = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_pwrite" (func $fd_pwrite (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_pread" (func $fd_pread (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_get" (func $fd_fdstat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_flags" (func $fd_set_flags (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_rights" (func $fd_set_rights (param i32 i64 i64) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_get" (func $fd_stat (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_set_size" (func $fd_set_size (param i32 i64) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_set_times" (func $fd_set_times (param i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_allocate" (func $fd_allocate (param i32 i64 i64) (result i32)))
  (import "wasi_snapshot_preview1" "fd_sync" (func $fd_sync (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_datasync" (func $fd_datasync (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_advise" (func $fd_advise (param i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_renumber" (func $fd_renumber (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_readdir" (func $fd_readdir (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_link" (func $path_link (param i32 i32 i32 i32 i32 i32 i32) (result i32)))

  (memory (export "memory") 1)
  (data (i32.const 100) "a.txt")  ;; len 5
  (data (i32.const 110) "b.txt")  ;; len 5
  (data (i32.const 120) "abcde")  ;; len 5
  (data (i32.const 130) "XY")     ;; len 2
  (data (i32.const 140) "ZZ")     ;; len 2

  (func (export "run") (result i32)
    (local $fd i32)
    (if (call $path_open (i32.const 3) (i32.const 0) (i32.const 100) (i32.const 5)
          (i32.const {oflags_ct}) (i64.const {all_file}) (i64.const 0) (i32.const 0) (i32.const 500))
      (then (return (i32.const 1))))
    (local.set $fd (i32.load (i32.const 500)))

    ;; Write "abcde", dynamically turn on APPEND, write "ZZ" (appended at offset 5), then pwrite "XY" at offset 1 -> "aXYdeZZ"
    (i32.store (i32.const 512) (i32.const 120))
    (i32.store (i32.const 516) (i32.const 5))
    (if (call $fd_write (local.get $fd) (i32.const 512) (i32.const 1) (i32.const 520)) (then (return (i32.const 2))))

    (if (call $fd_set_flags (local.get $fd) (i32.const {fd_append})) (then (return (i32.const 3))))
    (if (call $fd_fdstat_get (local.get $fd) (i32.const 600)) (then (return (i32.const 4))))
    (if (i32.ne (i32.load16_u (i32.const 602)) (i32.const {fd_append})) (then (return (i32.const 5))))

    (i32.store (i32.const 512) (i32.const 140))
    (i32.store (i32.const 516) (i32.const 2))
    (if (call $fd_write (local.get $fd) (i32.const 512) (i32.const 1) (i32.const 520)) (then (return (i32.const 6))))

    (i32.store (i32.const 512) (i32.const 130))
    (i32.store (i32.const 516) (i32.const 2))
    (if (call $fd_pwrite (local.get $fd) (i32.const 512) (i32.const 1) (i64.const 1) (i32.const 520)) (then (return (i32.const 7))))

    ;; Read back 7 bytes at offset 0 -> @700 ("aXYdeZZ")
    (i32.store (i32.const 512) (i32.const 700))
    (i32.store (i32.const 516) (i32.const 16))
    (if (call $fd_pread (local.get $fd) (i32.const 512) (i32.const 1) (i64.const 0) (i32.const 720)) (then (return (i32.const 8))))

    ;; fd_allocate to 16 bytes, fd_filestat_set_size to 10 bytes, fd_filestat_set_times, sync/datasync/advise
    (if (call $fd_allocate (local.get $fd) (i64.const 0) (i64.const 16)) (then (return (i32.const 9))))
    (if (call $fd_stat (local.get $fd) (i32.const 800)) (then (return (i32.const 10))))
    (if (i64.ne (i64.load (i32.const 832)) (i64.const 16)) (then (return (i32.const 11))))

    (if (call $fd_set_size (local.get $fd) (i64.const 10)) (then (return (i32.const 12))))
    (if (call $fd_stat (local.get $fd) (i32.const 800)) (then (return (i32.const 13))))
    (if (i64.ne (i64.load (i32.const 832)) (i64.const 10)) (then (return (i32.const 14))))

    (if (call $fd_set_times (local.get $fd) (i64.const 1700000333000000000) (i64.const 1700000444000000000) (i32.const {fst_both}))
      (then (return (i32.const 15))))
    (if (call $fd_sync (local.get $fd)) (then (return (i32.const 16))))
    (if (call $fd_datasync (local.get $fd)) (then (return (i32.const 17))))
    (if (call $fd_advise (local.get $fd) (i64.const 0) (i64.const 10) (i32.const 0)) (then (return (i32.const 18))))

    ;; Narrow rights to FD_READ only, then verify escalating back to FD_WRITE fails with ENOTCAPABLE (76)
    (if (call $fd_set_rights (local.get $fd) (i64.const {fd_read}) (i64.const 0)) (then (return (i32.const 19))))
    (if (i32.ne (call $fd_set_rights (local.get $fd) (i64.const {fd_write}) (i64.const 0)) (i32.const 76))
      (then (return (i32.const 20))))
    (if (i32.ne (call $fd_write (local.get $fd) (i32.const 512) (i32.const 1) (i32.const 520)) (i32.const 76))
      (then (return (i32.const 21))))

    ;; fd_renumber($fd -> 20), old fd becomes EBADF (8), close 20
    (if (call $fd_renumber (local.get $fd) (i32.const 20)) (then (return (i32.const 22))))
    (if (i32.ne (call $fd_close (local.get $fd)) (i32.const 8)) (then (return (i32.const 23))))
    (if (call $fd_close (i32.const 20)) (then (return (i32.const 24))))

    ;; path_link("a.txt" -> "b.txt")
    (if (call $path_link (i32.const 3) (i32.const 0) (i32.const 100) (i32.const 5)
          (i32.const 3) (i32.const 110) (i32.const 5))
      (then (return (i32.const 25))))

    ;; fd_readdir pagination with cookie=2 (skipping "." and "..") -> @1000
    (if (call $fd_readdir (i32.const 3) (i32.const 1000) (i32.const 256) (i64.const 2) (i32.const 996))
      (then (return (i32.const 26))))

    (i32.const 0)
  )
)
"#,
        oflags_ct = oflags::CREAT | oflags::TRUNC,
        all_file = rights::file_base_rights(FilePerms::all()),
        fd_append = fdflags::APPEND,
        fst_both = fstflags::ATIM | fstflags::MTIM,
        fd_read = rights::FD_READ,
        fd_write = rights::FD_WRITE,
    );

    let (engine, module) = compile_wat(&wat_src);
    let ctx = WasiHostCtxBuilder::new()
        .preopened_dir(temp.path(), "/work", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let run = instance
        .get_export(&mut store, "run")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();
    assert_eq!(run.call(&mut store, ()).unwrap(), 0);

    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();
    let data = mem.data(&store);
    let nread = u32::from_le_bytes(data[720..724].try_into().unwrap()) as usize;
    assert_eq!(&data[700..700 + nread], b"aXYdeZZ");

    // Parse paginated fd_readdir entries starting from cookie=2 -> ["a.txt", "b.txt"]
    let used = u32::from_le_bytes(data[996..1000].try_into().unwrap()) as usize;
    let mut cursor = 0usize;
    let mut names = Vec::new();
    while cursor + 24 <= used {
        let base = 1000 + cursor;
        let namlen = u32::from_le_bytes(data[base + 16..base + 20].try_into().unwrap()) as usize;
        names.push(String::from_utf8(data[base + 24..base + 24 + namlen].to_vec()).unwrap());
        cursor += 24 + namlen;
    }
    names.sort();
    assert_eq!(names, vec!["a.txt".to_owned(), "b.txt".to_owned()]);
}

/// Regression test for streaming `fd_readdir`: verifies `buf_len == 0` fast path (including fd and
/// rights validation) and bounded paginated cookie iteration across tight truncation boundaries,
/// cookie restarts, and past-EOF cookies.
#[test]
fn fd_readdir_zero_len_and_paginated_streaming_cookies() {
    let temp = TempDirGuard::new("readdir-stream");
    let total_files = 35usize;
    let mut expected_files = Vec::with_capacity(total_files);
    for i in 0..total_files {
        let name = format!("entry_{i:02}_page.txt");
        fs::write(temp.path().join(&name), b"x").unwrap();
        expected_files.push(name);
    }
    expected_files.sort();

    let wat_src = r#"
(module
  (import "wasi_snapshot_preview1" "fd_readdir" (func $fd_readdir (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_rights" (func $fd_set_rights (param i32 i64 i64) (result i32)))
  (memory (export "memory") 1)

  (func (export "readdir") (param $fd i32) (param $buf i32) (param $len i32) (param $cookie i64) (param $used i32) (result i32)
    (call $fd_readdir (local.get $fd) (local.get $buf) (local.get $len) (local.get $cookie) (local.get $used))
  )

  (func (export "narrow_rights") (param $fd i32) (param $base i64) (result i32)
    (call $fd_set_rights (local.get $fd) (local.get $base) (i64.const 0))
  )
)
"#;

    let (engine, module) = compile_wat(wat_src);
    let ctx = WasiHostCtxBuilder::new()
        .preopened_dir(temp.path(), "/work", DirPerms::READ, FilePerms::READ)
        .unwrap()
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();
    let readdir = instance
        .get_export(&mut store, "readdir")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i64, i32), i32>(&store)
        .unwrap();
    let narrow_rights = instance
        .get_export(&mut store, "narrow_rights")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i64), i32>(&store)
        .unwrap();

    let read_used = |store: &Store<WasiHostCtx>| -> usize {
        let data = mem.data(store);
        u32::from_le_bytes(data[100..104].try_into().unwrap()) as usize
    };

    // 1. `buf_len == 0` succeeds with `bufused == 0` on valid directory FD, and validates bad/non-dir FDs.
    mem.write(&mut store, 100, &0xDEAD_BEEFu32.to_le_bytes())
        .unwrap();
    assert_eq!(readdir.call(&mut store, (3, 1024, 0, 0, 100)).unwrap(), 0);
    assert_eq!(read_used(&store), 0);
    assert_eq!(
        readdir.call(&mut store, (99, 1024, 0, 0, 100)).unwrap(),
        Errno::Badf.as_i32()
    );
    assert_eq!(
        readdir.call(&mut store, (1, 1024, 0, 0, 100)).unwrap(),
        Errno::NotDir.as_i32()
    );

    // Helper to collect all entries via paginated `fd_readdir` calls with a fixed page buffer size.
    let collect_paginated = |store: &mut Store<WasiHostCtx>,
                             start_cookie: u64,
                             page_len: i32|
     -> (Vec<String>, usize) {
        let mut cookie = start_cookie;
        let mut collected = Vec::new();
        let mut pages = 0usize;
        loop {
            assert_eq!(
                readdir
                    .call(&mut *store, (3, 1024, page_len, cookie as i64, 100))
                    .unwrap(),
                0
            );
            let used = read_used(store);
            pages += 1;
            let data = mem.data(&*store);
            let mut pos = 0usize;
            while pos + 24 <= used {
                let base = 1024 + pos;
                let d_next = u64::from_le_bytes(data[base..base + 8].try_into().unwrap());
                let namlen =
                    u32::from_le_bytes(data[base + 16..base + 20].try_into().unwrap()) as usize;
                if pos + 24 + namlen > used {
                    break;
                }
                let name = String::from_utf8(data[base + 24..base + 24 + namlen].to_vec()).unwrap();
                collected.push(name);
                cookie = d_next;
                pos += 24 + namlen;
            }
            if used < page_len as usize {
                break;
            }
        }
        (collected, pages)
    };

    // 2. Paginate from cookie=0 with a tight 96-byte buffer (forces truncation on almost every page).
    let (all_entries, pages) = collect_paginated(&mut store, 0, 96);
    assert!(pages >= 10, "expected multi-page iteration, got {pages}");
    assert_eq!(all_entries.len(), total_files + 2);
    assert_eq!(all_entries[0], ".");
    assert_eq!(all_entries[1], "..");
    let mut child_names = all_entries[2..].to_vec();
    child_names.sort();
    assert_eq!(child_names, expected_files);

    // 3. Restart from cookie=2 (skipping "." and "..") and verify identical set of child entries.
    let (children_only, pages2) = collect_paginated(&mut store, 2, 110);
    assert!(pages2 >= 8);
    let mut sorted_children = children_only.clone();
    sorted_children.sort();
    assert_eq!(sorted_children, expected_files);

    // 4. Past-EOF cookie returns bufused=0 cleanly.
    assert_eq!(
        readdir.call(&mut store, (3, 1024, 256, 999, 100)).unwrap(),
        0
    );
    assert_eq!(read_used(&store), 0);

    // 5. Rewinding to an intermediate cookie (cookie=5) returns the exact remaining suffix.
    let (tail, _) = collect_paginated(&mut store, 5, 128);
    assert_eq!(tail.len(), total_files - 3);

    // 6. Removing `FD_READDIR` right causes `buf_len == 0` to fail with `ENOTCAPABLE`.
    assert_eq!(
        narrow_rights
            .call(&mut store, (3, rights::FD_FILESTAT_GET as i64))
            .unwrap(),
        0
    );
    assert_eq!(
        readdir.call(&mut store, (3, 1024, 0, 0, 100)).unwrap(),
        Errno::NotCapable.as_i32()
    );
}

/// Regression test for paths ending in `/.`: ensures `path_filestat_get`,
/// `path_filestat_set_times`, `path_open`, `path_remove_directory`, `path_unlink_file`, and
/// `path_rename` resolve the named preceding directory rather than silently operating on the
/// capability root, and return `ENOENT`/`ENOTDIR`/POSIX rejection errors cleanly.
#[cfg(unix)]
#[test]
fn trailing_dot_paths_target_named_directory_via_wasi_syscalls() {
    let temp = TempDirGuard::new("trailing-dot-wasi");
    let root = temp.path();
    fs::create_dir_all(root.join("child")).unwrap();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::write(root.join("file.txt"), b"payload").unwrap();

    let wat_src = format!(
        r#"
(module
  (import "wasi_snapshot_preview1" "path_filestat_get" (func $path_stat (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_set_times" (func $path_set_times (param i32 i32 i32 i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_get" (func $fd_stat (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_remove_directory" (func $path_rmdir (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_unlink_file" (func $path_unlink (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_rename" (func $path_rename (param i32 i32 i32 i32 i32 i32) (result i32)))

  (memory (export "memory") 1)

  (func (export "try_stat") (param $follow i32) (param $ptr i32) (param $len i32) (param $out i32) (result i32)
    (call $path_stat (i32.const 3) (local.get $follow) (local.get $ptr) (local.get $len) (local.get $out))
  )

  (func (export "try_set_times") (param $follow i32) (param $ptr i32) (param $len i32) (param $ts i64) (result i32)
    (call $path_set_times
      (i32.const 3)
      (local.get $follow)
      (local.get $ptr) (local.get $len)
      (local.get $ts) (local.get $ts)
      (i32.const {fst_both}))
  )

  (func (export "open_dir_and_stat") (param $ptr i32) (param $len i32) (param $out i32) (result i32)
    (local $fd i32)
    (local $err i32)
    (local.set $err
      (call $path_open
        (i32.const 3)
        (i32.const 0)
        (local.get $ptr) (local.get $len)
        (i32.const {oflags_dir})
        (i64.const {dir_rights})
        (i64.const {dir_rights})
        (i32.const 0)
        (i32.const 4096)))
    (if (local.get $err) (then (return (local.get $err))))
    (local.set $fd (i32.load (i32.const 4096)))
    (local.set $err (call $fd_stat (local.get $fd) (local.get $out)))
    (drop (call $fd_close (local.get $fd)))
    (local.get $err)
  )

  (func (export "try_rmdir") (param $ptr i32) (param $len i32) (result i32)
    (call $path_rmdir (i32.const 3) (local.get $ptr) (local.get $len))
  )

  (func (export "try_unlink") (param $ptr i32) (param $len i32) (result i32)
    (call $path_unlink (i32.const 3) (local.get $ptr) (local.get $len))
  )

  (func (export "try_rename") (param $op i32) (param $ol i32) (param $np i32) (param $nl i32) (result i32)
    (call $path_rename (i32.const 3) (local.get $op) (local.get $ol) (i32.const 3) (local.get $np) (local.get $nl))
  )
)
"#,
        fst_both = fstflags::ATIM | fstflags::MTIM,
        oflags_dir = oflags::DIRECTORY,
        dir_rights = rights::dir_base_rights(DirPerms::all()),
    );

    let (engine, module) = compile_wat(&wat_src);
    let ctx = WasiHostCtxBuilder::new()
        .preopened_dir(root, "/work", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let (mut store, instance) = instantiate_wasi(&engine, &module, ctx);
    let mem = instance
        .get_export(&mut store, "memory")
        .unwrap()
        .into_memory()
        .unwrap();

    let try_stat = instance
        .get_export(&mut store, "try_stat")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32), i32>(&store)
        .unwrap();
    let try_set_times = instance
        .get_export(&mut store, "try_set_times")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i64), i32>(&store)
        .unwrap();
    let open_dir_and_stat = instance
        .get_export(&mut store, "open_dir_and_stat")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32), i32>(&store)
        .unwrap();
    let try_rmdir = instance
        .get_export(&mut store, "try_rmdir")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32), i32>(&store)
        .unwrap();
    let try_unlink = instance
        .get_export(&mut store, "try_unlink")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32), i32>(&store)
        .unwrap();
    let try_rename = instance
        .get_export(&mut store, "try_rename")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32), i32>(&store)
        .unwrap();

    let write_path = |store: &mut Store<WasiHostCtx>, offset: usize, s: &str| {
        mem.write(store, offset, s.as_bytes()).unwrap();
        (offset as i32, s.len() as i32)
    };
    let read_ino_and_mtim = |store: &Store<WasiHostCtx>, base: usize| -> (u64, u64) {
        let data = mem.data(store);
        let ino = u64::from_le_bytes(data[base + 8..base + 16].try_into().unwrap());
        let mtim = u64::from_le_bytes(data[base + 48..base + 56].try_into().unwrap());
        (ino, mtim)
    };

    // Baseline timestamps for root, child, and a/b.
    let root_ts = 1_700_000_111_000_000_000i64;
    let child_ts = 1_700_000_222_000_000_000i64;
    let ab_ts = 1_700_000_333_000_000_000i64;
    let (p, l) = write_path(&mut store, 100, ".");
    assert_eq!(
        try_set_times.call(&mut store, (0, p, l, root_ts)).unwrap(),
        0
    );
    let (p, l) = write_path(&mut store, 100, "child");
    assert_eq!(
        try_set_times.call(&mut store, (0, p, l, child_ts)).unwrap(),
        0
    );
    let (p, l) = write_path(&mut store, 100, "a/b");
    assert_eq!(try_set_times.call(&mut store, (0, p, l, ab_ts)).unwrap(), 0);

    // Collect reference filestats for ".", "child", and "a/b".
    let (p, l) = write_path(&mut store, 100, ".");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1000)).unwrap(), 0);
    let (root_ino, root_mtim) = read_ino_and_mtim(&store, 1000);
    assert_eq!(root_mtim, root_ts as u64);

    let (p, l) = write_path(&mut store, 100, "child");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1100)).unwrap(), 0);
    let (child_ino, child_mtim) = read_ino_and_mtim(&store, 1100);
    assert_eq!(child_mtim, child_ts as u64);
    assert_ne!(child_ino, root_ino);

    let (p, l) = write_path(&mut store, 100, "a/b");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1200)).unwrap(), 0);
    let (ab_ino, ab_mtim) = read_ino_and_mtim(&store, 1200);
    assert_eq!(ab_mtim, ab_ts as u64);
    assert_ne!(ab_ino, root_ino);

    // 1. `path_filestat_get("child/.", 0)` and `("a/b/.", 0)` return the child metadata, NOT root!
    let (p, l) = write_path(&mut store, 100, "child/.");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1300)).unwrap(), 0);
    assert_eq!(
        read_ino_and_mtim(&store, 1300),
        (child_ino, child_ts as u64)
    );

    let (p, l) = write_path(&mut store, 100, "a/b/.");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1400)).unwrap(), 0);
    assert_eq!(read_ino_and_mtim(&store, 1400), (ab_ino, ab_ts as u64));

    // "." and "./." still return root metadata cleanly.
    for dot_path in [".", "./.", "child/.."] {
        let (p, l) = write_path(&mut store, 100, dot_path);
        assert_eq!(try_stat.call(&mut store, (0, p, l, 1500)).unwrap(), 0);
        assert_eq!(read_ino_and_mtim(&store, 1500), (root_ino, root_ts as u64));
    }

    // 2. `path_filestat_set_times("child/.", 0, ...)` updates `child`, NOT root!
    let updated_child_ts = 1_700_000_888_000_000_000i64;
    let (p, l) = write_path(&mut store, 100, "child/.");
    assert_eq!(
        try_set_times
            .call(&mut store, (0, p, l, updated_child_ts))
            .unwrap(),
        0
    );
    let (p, l) = write_path(&mut store, 100, "child");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1600)).unwrap(), 0);
    assert_eq!(
        read_ino_and_mtim(&store, 1600),
        (child_ino, updated_child_ts as u64)
    );
    let (p, l) = write_path(&mut store, 100, ".");
    assert_eq!(try_stat.call(&mut store, (0, p, l, 1700)).unwrap(), 0);
    assert_eq!(read_ino_and_mtim(&store, 1700), (root_ino, root_ts as u64));

    // 3. `missing/.` -> ENOENT and `file.txt/.` -> ENOTDIR for stat & set_times.
    let (mp, ml) = write_path(&mut store, 100, "missing/.");
    assert_eq!(
        try_stat.call(&mut store, (0, mp, ml, 1800)).unwrap(),
        Errno::NoEnt.as_i32()
    );
    assert_eq!(
        try_set_times
            .call(&mut store, (0, mp, ml, updated_child_ts))
            .unwrap(),
        Errno::NoEnt.as_i32()
    );

    let (fp, fl) = write_path(&mut store, 100, "file.txt/.");
    assert_eq!(
        try_stat.call(&mut store, (0, fp, fl, 1800)).unwrap(),
        Errno::NotDir.as_i32()
    );
    assert_eq!(
        try_set_times
            .call(&mut store, (0, fp, fl, updated_child_ts))
            .unwrap(),
        Errno::NotDir.as_i32()
    );

    // 4. `path_open("child/.", DIRECTORY)` opens `child`, NOT root.
    let (cp, cl) = write_path(&mut store, 100, "child/.");
    assert_eq!(
        open_dir_and_stat.call(&mut store, (cp, cl, 1900)).unwrap(),
        0
    );
    assert_eq!(read_ino_and_mtim(&store, 1900).0, child_ino);

    // 5. `path_remove_directory`, `path_unlink_file`, `path_rename` reject trailing `/.` cleanly.
    assert_eq!(
        try_rmdir.call(&mut store, (cp, cl)).unwrap(),
        Errno::Inval.as_i32()
    );
    assert_eq!(
        try_unlink.call(&mut store, (cp, cl)).unwrap(),
        Errno::IsDir.as_i32()
    );
    let (dp, dl) = write_path(&mut store, 200, "renamed_child");
    assert_eq!(
        try_rename.call(&mut store, (cp, cl, dp, dl)).unwrap(),
        Errno::Busy.as_i32()
    );
    let (mp, ml) = write_path(&mut store, 100, "missing/.");
    assert_eq!(
        try_rmdir.call(&mut store, (mp, ml)).unwrap(),
        Errno::NoEnt.as_i32()
    );
    let (fp, fl) = write_path(&mut store, 100, "file.txt/.");
    assert_eq!(
        try_unlink.call(&mut store, (fp, fl)).unwrap(),
        Errno::NotDir.as_i32()
    );

    // Nothing was deleted or moved.
    assert!(root.join("child").is_dir());
    assert!(root.join("file.txt").is_file());
    assert!(!root.join("renamed_child").exists());
}
