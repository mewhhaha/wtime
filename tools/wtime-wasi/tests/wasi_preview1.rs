#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use wtime_runtime::{
    Config, Engine, External, Func, Instance, Linker, Memory, RunOutcome, Store, TrapCode, Value,
};
use wtime_wasi::{
    ClockId, DeterministicClock, DirPerms, Errno, FilePerms, FileType, MemoryPipe, RandomSource,
    WASI_SNAPSHOT_PREVIEW1, WasiClock, WasiCtx, WasiCtxBuilder, WasiExit, add_to_linker, fdflags,
    fstflags, instantiate_wasi, lookupflags, oflags, poll, register_wasi_preview1, rights,
    run_wasi_start, whence,
};

// -----------------------------------------------------------------------------
// Zero-dependency WebAssembly binary builder for WASI integration tests
// -----------------------------------------------------------------------------

fn leb_u32(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn leb_i32(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let done = (value == 0 && (byte & 0x40) == 0) || (value == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    leb_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

const I32: u8 = 0x7f;
const I64: u8 = 0x7e;

struct ImportSpec {
    name: &'static str,
    params: &'static [u8],
    results: &'static [u8],
}

const ALL_WASI_IMPORTS: &[ImportSpec] = &[
    ImportSpec {
        name: "args_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "args_sizes_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "environ_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "environ_sizes_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "clock_res_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "clock_time_get",
        params: &[I32, I64, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "random_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "proc_exit",
        params: &[I32],
        results: &[],
    },
    ImportSpec {
        name: "sched_yield",
        params: &[],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_read",
        params: &[I32, I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_write",
        params: &[I32, I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_pread",
        params: &[I32, I32, I32, I64, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_pwrite",
        params: &[I32, I32, I32, I64, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_seek",
        params: &[I32, I64, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_tell",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_close",
        params: &[I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_fdstat_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_fdstat_set_flags",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_fdstat_set_rights",
        params: &[I32, I64, I64],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_filestat_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_filestat_set_size",
        params: &[I32, I64],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_prestat_get",
        params: &[I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_prestat_dir_name",
        params: &[I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_readdir",
        params: &[I32, I32, I32, I64, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_sync",
        params: &[I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_datasync",
        params: &[I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_advise",
        params: &[I32, I64, I64, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "fd_allocate",
        params: &[I32, I64, I64],
        results: &[I32],
    },
    ImportSpec {
        name: "path_open",
        params: &[I32, I32, I32, I32, I32, I64, I64, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "path_filestat_get",
        params: &[I32, I32, I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "path_filestat_set_times",
        params: &[I32, I32, I32, I32, I64, I64, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "path_create_directory",
        params: &[I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "path_remove_directory",
        params: &[I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "path_unlink_file",
        params: &[I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "path_rename",
        params: &[I32, I32, I32, I32, I32, I32],
        results: &[I32],
    },
    ImportSpec {
        name: "poll_oneoff",
        params: &[I32, I32, I32, I32],
        results: &[I32],
    },
];

/// Builds a guest module importing every WASI function in `ALL_WASI_IMPORTS`, exporting
/// a 2-page linear memory `"memory"`, and re-exporting every imported WASI function by name
/// so tests execute real guest->host calls across the `wtime-runtime` boundary.
fn build_harness_wasm() -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();

    // Type section: one type per import.
    let mut types = Vec::new();
    leb_u32(&mut types, ALL_WASI_IMPORTS.len() as u32);
    for spec in ALL_WASI_IMPORTS {
        types.push(0x60);
        leb_u32(&mut types, spec.params.len() as u32);
        types.extend_from_slice(spec.params);
        leb_u32(&mut types, spec.results.len() as u32);
        types.extend_from_slice(spec.results);
    }
    section(&mut wasm, 1, &types);

    // Import section
    let mut imports = Vec::new();
    leb_u32(&mut imports, ALL_WASI_IMPORTS.len() as u32);
    for (idx, spec) in ALL_WASI_IMPORTS.iter().enumerate() {
        push_str(&mut imports, WASI_SNAPSHOT_PREVIEW1);
        push_str(&mut imports, spec.name);
        imports.push(0x00); // func import
        leb_u32(&mut imports, idx as u32);
    }
    section(&mut wasm, 2, &imports);

    // Memory section: 2 pages (128 KiB)
    section(&mut wasm, 5, &[0x01, 0x00, 0x02]);

    // Export section: "memory" + every imported WASI function
    let mut exports = Vec::new();
    leb_u32(&mut exports, (ALL_WASI_IMPORTS.len() + 1) as u32);
    push_str(&mut exports, "memory");
    exports.push(0x02);
    leb_u32(&mut exports, 0);
    for (idx, spec) in ALL_WASI_IMPORTS.iter().enumerate() {
        push_str(&mut exports, spec.name);
        exports.push(0x00);
        leb_u32(&mut exports, idx as u32);
    }
    section(&mut wasm, 7, &exports);

    wasm
}

struct Harness {
    store: Store,
    instance: Instance,
    memory: Memory,
    ctx: WasiCtx,
}

impl Harness {
    fn new(ctx: WasiCtx) -> Self {
        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&build_harness_wasm()).unwrap();
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        register_wasi_preview1(&mut store, &mut linker, &ctx).unwrap();
        let instance = instantiate_wasi(&mut store, &linker, &module, &ctx).unwrap();
        let External::Memory(memory) = instance.export(&store, "memory").unwrap() else {
            panic!("missing memory export");
        };
        Self {
            store,
            instance,
            memory,
            ctx,
        }
    }

    fn func(&self, name: &str) -> Func {
        let External::Func(f) = self.instance.export(&self.store, name).unwrap() else {
            panic!("export {name} is not a function");
        };
        f
    }

    fn call_errno(&mut self, name: &str, args: &[Value]) -> u16 {
        let f = self.func(name);
        let RunOutcome::Returned(vals) = self.store.invoke(f, args).unwrap() else {
            panic!("WASI call {name} did not return normally");
        };
        let [Value::I32(code)] = vals.as_slice() else {
            panic!("WASI call {name} did not return i32");
        };
        *code as u16
    }

    fn write(&mut self, addr: u32, bytes: &[u8]) {
        self.store
            .write_memory(self.memory, u64::from(addr), bytes)
            .unwrap();
    }

    fn read(&self, addr: u32, len: usize) -> Vec<u8> {
        self.store
            .read_memory(self.memory, u64::from(addr), len)
            .unwrap()
    }

    fn read_u32(&self, addr: u32) -> u32 {
        let b = self.read(addr, 4);
        u32::from_le_bytes(b.try_into().unwrap())
    }

    fn read_u64(&self, addr: u32) -> u64 {
        let b = self.read(addr, 8);
        u64::from_le_bytes(b.try_into().unwrap())
    }

    fn read_cstr(&self, mut addr: u32) -> String {
        let mut out = Vec::new();
        loop {
            let b = self.read(addr, 1)[0];
            if b == 0 {
                break;
            }
            out.push(b);
            addr += 1;
        }
        String::from_utf8(out).unwrap()
    }

    fn write_iov(&mut self, iov_addr: u32, pairs: &[(u32, u32)]) {
        let mut raw = Vec::with_capacity(pairs.len() * 8);
        for &(ptr, len) in pairs {
            raw.extend_from_slice(&ptr.to_le_bytes());
            raw.extend_from_slice(&len.to_le_bytes());
        }
        self.write(iov_addr, &raw);
    }

    #[allow(clippy::too_many_arguments)]
    fn path_open(
        &mut self,
        dir_fd: u32,
        dirflags: u32,
        path: &str,
        oflags_val: u16,
        base_rights: u64,
        inh_rights: u64,
        fdflags_val: u16,
    ) -> (u16, u32) {
        let path_ptr = 0x1000u32;
        let out_fd_ptr = 0x2000u32;
        self.write(path_ptr, path.as_bytes());
        self.write(out_fd_ptr, &0u32.to_le_bytes());
        let errno = self.call_errno(
            "path_open",
            &[
                Value::I32(dir_fd as i32),
                Value::I32(dirflags as i32),
                Value::I32(path_ptr as i32),
                Value::I32(path.len() as i32),
                Value::I32(oflags_val as i32),
                Value::I64(base_rights as i64),
                Value::I64(inh_rights as i64),
                Value::I32(fdflags_val as i32),
                Value::I32(out_fd_ptr as i32),
            ],
        );
        (errno, self.read_u32(out_fd_ptr))
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wtime-wasi-test-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// -----------------------------------------------------------------------------
// 1. args & environ layout
// -----------------------------------------------------------------------------

#[test]
fn args_and_environ_layout() {
    let ctx = WasiCtxBuilder::new()
        .args(["prog", "--flag", "hello world", ""])
        .env("MODE", "sandbox")
        .envs([("EMPTY", ""), ("UTF8", "λ=42")])
        .build();
    let mut h = Harness::new(ctx);

    // args_sizes_get
    assert_eq!(
        h.call_errno("args_sizes_get", &[Value::I32(0), Value::I32(4)]),
        Errno::Success.raw()
    );
    let argc = h.read_u32(0);
    let argv_buf_size = h.read_u32(4);
    assert_eq!(argc, 4);
    // "prog\0" (5) + "--flag\0" (7) + "hello world\0" (12) + "\0" (1) = 25
    assert_eq!(argv_buf_size, 25);

    // args_get
    let argv_ptr = 0x100u32;
    let argv_buf_ptr = 0x200u32;
    assert_eq!(
        h.call_errno(
            "args_get",
            &[Value::I32(argv_ptr as i32), Value::I32(argv_buf_ptr as i32)]
        ),
        Errno::Success.raw()
    );
    let mut got_args = Vec::new();
    for i in 0..argc {
        let ptr = h.read_u32(argv_ptr + i * 4);
        got_args.push(h.read_cstr(ptr));
    }
    assert_eq!(got_args, vec!["prog", "--flag", "hello world", ""]);

    // environ_sizes_get
    assert_eq!(
        h.call_errno("environ_sizes_get", &[Value::I32(16), Value::I32(20)]),
        Errno::Success.raw()
    );
    let envc = h.read_u32(16);
    let env_buf_size = h.read_u32(20);
    assert_eq!(envc, 3);
    assert_eq!(
        env_buf_size,
        ("MODE=sandbox".len() + 1 + "EMPTY=".len() + 1 + "UTF8=λ=42".len() + 1) as u32
    );

    // environ_get
    let env_ptr = 0x300u32;
    let env_buf_ptr = 0x400u32;
    assert_eq!(
        h.call_errno(
            "environ_get",
            &[Value::I32(env_ptr as i32), Value::I32(env_buf_ptr as i32)]
        ),
        Errno::Success.raw()
    );
    let mut got_env = Vec::new();
    for i in 0..envc {
        let ptr = h.read_u32(env_ptr + i * 4);
        got_env.push(h.read_cstr(ptr));
    }
    assert_eq!(got_env, vec!["MODE=sandbox", "EMPTY=", "UTF8=λ=42"]);
}

// -----------------------------------------------------------------------------
// 2. stdio pipes & scatter/gather fd_write / fd_read
// -----------------------------------------------------------------------------

#[test]
fn stdio_pipes_scatter_gather_and_eof() {
    let stdout_pipe = MemoryPipe::new();
    let stderr_pipe = MemoryPipe::with_capacity_limit(Vec::new(), Some(8));
    let ctx = WasiCtxBuilder::new()
        .stdin_bytes(b"hello from stdin!")
        .stdout_pipe(stdout_pipe.clone())
        .stderr_pipe(stderr_pipe.clone())
        .build();
    let mut h = Harness::new(ctx);

    // Write two scatter buffers to stdout (fd 1) in one fd_write call.
    h.write(0x100, b"first-");
    h.write(0x120, b"second\n");
    h.write_iov(0x200, &[(0x100, 6), (0x120, 7)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(1),
                Value::I32(0x200),
                Value::I32(2),
                Value::I32(0x280)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x280), 13);
    assert_eq!(stdout_pipe.contents_string(), "first-second\n");
    assert_eq!(h.ctx.stdout_string(), "first-second\n");

    // Write to stderr (fd 2): within 8-byte cap succeeds, exceeding cap returns ENOSPC.
    h.write(0x300, b"err!");
    h.write_iov(0x320, &[(0x300, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(2),
                Value::I32(0x320),
                Value::I32(1),
                Value::I32(0x340)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(stderr_pipe.contents_string(), "err!");
    h.write(0x350, b"12345");
    h.write_iov(0x360, &[(0x350, 5)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(2),
                Value::I32(0x360),
                Value::I32(1),
                Value::I32(0x380)
            ]
        ),
        Errno::NoSpc.raw()
    );

    // Read stdin (fd 0) into two gather buffers.
    h.write_iov(0x400, &[(0x500, 5), (0x520, 32)]);
    assert_eq!(
        h.call_errno(
            "fd_read",
            &[
                Value::I32(0),
                Value::I32(0x400),
                Value::I32(2),
                Value::I32(0x480)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x480), 17);
    assert_eq!(&h.read(0x500, 5), b"hello");
    assert_eq!(&h.read(0x520, 12), b" from stdin!");

    // Subsequent read returns EOF (0 bytes).
    assert_eq!(
        h.call_errno(
            "fd_read",
            &[
                Value::I32(0),
                Value::I32(0x400),
                Value::I32(1),
                Value::I32(0x480)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x480), 0);

    // Seeking stdio returns ESPIPE.
    assert_eq!(
        h.call_errno(
            "fd_seek",
            &[
                Value::I32(0),
                Value::I64(0),
                Value::I32(whence::SET as i32),
                Value::I32(0x600)
            ]
        ),
        Errno::SPipe.raw()
    );

    // Writing to stdin or reading from stdout returns ENOTCAPABLE.
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(0),
                Value::I32(0x200),
                Value::I32(1),
                Value::I32(0x280)
            ]
        ),
        Errno::NotCapable.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_read",
            &[
                Value::I32(1),
                Value::I32(0x400),
                Value::I32(1),
                Value::I32(0x480)
            ]
        ),
        Errno::NotCapable.raw()
    );
}

// -----------------------------------------------------------------------------
// 3. Clocks & randomness (deterministic + host OS)
// -----------------------------------------------------------------------------

#[test]
fn clocks_and_random_deterministic_and_system() {
    let det_clock = DeterministicClock::new(1_700_000_000_000_000_000, 50_000)
        .with_resolution_ns(500)
        .with_auto_step_ns(100);
    let ctx1 = WasiCtxBuilder::new()
        .clock(WasiClock::Deterministic(det_clock.clone()))
        .deterministic_random(0xdead_beef_cafe_babe)
        .build();
    let mut h1 = Harness::new(ctx1);

    // clock_res_get
    assert_eq!(
        h1.call_errno(
            "clock_res_get",
            &[Value::I32(ClockId::Realtime as i32), Value::I32(0)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h1.read_u64(0), 500);

    // Invalid clock id -> EINVAL
    assert_eq!(
        h1.call_errno("clock_res_get", &[Value::I32(99), Value::I32(0)]),
        Errno::Inval.raw()
    );
    assert_eq!(
        h1.call_errno(
            "clock_time_get",
            &[Value::I32(99), Value::I64(0), Value::I32(0)]
        ),
        Errno::Inval.raw()
    );

    // clock_time_get with auto-step & manual advance
    assert_eq!(
        h1.call_errno(
            "clock_time_get",
            &[
                Value::I32(ClockId::Realtime as i32),
                Value::I64(1),
                Value::I32(8)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h1.read_u64(8), 1_700_000_000_000_000_000);

    assert_eq!(
        h1.call_errno(
            "clock_time_get",
            &[
                Value::I32(ClockId::Monotonic as i32),
                Value::I64(1),
                Value::I32(16)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h1.read_u64(16), 50_100);

    det_clock.advance_ns(1_000_000);
    assert_eq!(
        h1.call_errno(
            "clock_time_get",
            &[
                Value::I32(ClockId::Monotonic as i32),
                Value::I64(1),
                Value::I32(24)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h1.read_u64(24), 1_050_200);

    // Deterministic random_get reproduces identical bytes for the same seed.
    assert_eq!(
        h1.call_errno("random_get", &[Value::I32(0x100), Value::I32(32)]),
        Errno::Success.raw()
    );
    let r1 = h1.read(0x100, 32);

    let ctx2 = WasiCtxBuilder::new()
        .deterministic_random(0xdead_beef_cafe_babe)
        .build();
    let mut h2 = Harness::new(ctx2);
    assert_eq!(
        h2.call_errno("random_get", &[Value::I32(0x100), Value::I32(32)]),
        Errno::Success.raw()
    );
    let r2 = h2.read(0x100, 32);
    assert_eq!(r1, r2);
    assert!(r1.iter().any(|&b| b != 0));

    // Host OS clock & OS random
    let ctx_os = WasiCtxBuilder::new().random(RandomSource::Os).build();
    let mut h_os = Harness::new(ctx_os);
    assert_eq!(
        h_os.call_errno(
            "clock_time_get",
            &[
                Value::I32(ClockId::Realtime as i32),
                Value::I64(0),
                Value::I32(0)
            ]
        ),
        Errno::Success.raw()
    );
    assert!(h_os.read_u64(0) > 1_500_000_000_000_000_000);

    assert_eq!(
        h_os.call_errno("random_get", &[Value::I32(0x200), Value::I32(64)]),
        Errno::Success.raw()
    );
    let os_bytes = h_os.read(0x200, 64);
    assert!(os_bytes.iter().any(|&b| b != 0));
}

// -----------------------------------------------------------------------------
// 4. proc_exit propagation vs real WebAssembly traps & sched_yield cancellation
// -----------------------------------------------------------------------------

fn build_start_module(call_proc_exit: Option<i32>, trap_unreachable: bool) -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    // type 0: (i32) -> () [proc_exit], type 1: () -> () [_start]
    section(
        &mut wasm,
        1,
        &[0x02, 0x60, 0x01, I32, 0x00, 0x60, 0x00, 0x00],
    );
    // import proc_exit
    let mut imp = vec![0x01];
    push_str(&mut imp, WASI_SNAPSHOT_PREVIEW1);
    push_str(&mut imp, "proc_exit");
    imp.extend_from_slice(&[0x00, 0x00]);
    section(&mut wasm, 2, &imp);
    // func 1 -> type 1
    section(&mut wasm, 3, &[0x01, 0x01]);
    // memory 0: 1 page
    section(&mut wasm, 5, &[0x01, 0x00, 0x01]);
    // exports: "memory" + "_start"
    let mut exp = vec![0x02];
    push_str(&mut exp, "memory");
    exp.extend_from_slice(&[0x02, 0x00]);
    push_str(&mut exp, "_start");
    exp.extend_from_slice(&[0x00, 0x01]);
    section(&mut wasm, 7, &exp);

    // code body
    let mut body = vec![0x00]; // 0 locals
    if let Some(code) = call_proc_exit {
        body.push(0x41); // i32.const
        leb_i32(&mut body, code);
        body.extend_from_slice(&[0x10, 0x00]); // call 0 (proc_exit)
    }
    if trap_unreachable {
        body.push(0x00); // unreachable
    }
    body.push(0x0b); // end

    let mut code_sec = vec![0x01];
    leb_u32(&mut code_sec, body.len() as u32);
    code_sec.extend_from_slice(&body);
    section(&mut wasm, 10, &code_sec);
    wasm
}

#[test]
fn proc_exit_propagation_and_real_trap_distinction() {
    let engine = Engine::new(Config::default()).unwrap();

    // proc_exit(42) followed by unreachable: must unwind immediately with exit code 42.
    {
        let module = engine.compile(&build_start_module(Some(42), true)).unwrap();
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let ctx = WasiCtxBuilder::new().build();
        add_to_linker(&mut store, &mut linker, &ctx).unwrap();
        let instance = instantiate_wasi(&mut store, &linker, &module, &ctx).unwrap();

        let code = run_wasi_start(&mut store, instance, &ctx).unwrap();
        assert_eq!(code, 42);
        assert_eq!(ctx.exit_code(), Some(42));
    }

    // proc_exit(0) returns Ok(0) via run_wasi_start and WasiExit::from_error recognizes raw trap.
    {
        let module = engine.compile(&build_start_module(Some(0), false)).unwrap();
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let ctx = WasiCtxBuilder::new().build();
        ctx.add_to_linker(&mut store, &mut linker).unwrap();
        let instance = instantiate_wasi(&mut store, &linker, &module, &ctx).unwrap();
        let External::Func(start) = instance.export(&store, "_start").unwrap() else {
            panic!();
        };
        let err = store.invoke(start, &[]).unwrap_err();
        assert_eq!(WasiExit::from_error(&err), Some(WasiExit { code: 0 }));
        assert_eq!(ctx.exit_code(), Some(0));
    }

    // Genuine unreachable trap MUST NOT be misclassified as proc_exit!
    {
        let module = engine.compile(&build_start_module(None, true)).unwrap();
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let ctx = WasiCtxBuilder::new().build();
        register_wasi_preview1(&mut store, &mut linker, &ctx).unwrap();
        let instance = instantiate_wasi(&mut store, &linker, &module, &ctx).unwrap();

        let err = run_wasi_start(&mut store, instance, &ctx).unwrap_err();
        assert_eq!(err.trap_code, Some(TrapCode::Unreachable));
        assert_eq!(WasiExit::from_error(&err), None);
        assert_eq!(ctx.exit_code(), None);
    }

    // sched_yield succeeds normally and respects store cancellation.
    {
        let ctx = WasiCtxBuilder::new().build();
        let mut h = Harness::new(ctx);
        assert_eq!(h.call_errno("sched_yield", &[]), Errno::Success.raw());
        h.store.cancellation_token().cancel();
        let f = h.func("sched_yield");
        assert!(h.store.invoke(f, &[]).is_err());
    }
}

// -----------------------------------------------------------------------------
// 5. Full preopened dir filesystem lifecycle
// -----------------------------------------------------------------------------

#[test]
fn preopened_dir_full_filesystem_lifecycle() {
    let dir = TempDir::new("fs-lifecycle");
    let ctx = WasiCtxBuilder::new()
        .preopened_dir(dir.path(), "/sandbox", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);

    // fd_prestat_get on fd 3 returns DIR with length 8 ("/sandbox").
    assert_eq!(
        h.call_errno("fd_prestat_get", &[Value::I32(3), Value::I32(0)]),
        Errno::Success.raw()
    );
    assert_eq!(h.read(0, 1)[0], 0); // PREOPENTYPE_DIR
    assert_eq!(h.read_u32(4), 8);

    // fd 4 is not preopened -> EBADF
    assert_eq!(
        h.call_errno("fd_prestat_get", &[Value::I32(4), Value::I32(0)]),
        Errno::Badf.raw()
    );

    // fd_prestat_dir_name with too-small buffer -> ENAMETOOLONG, exact buffer -> "/sandbox"
    assert_eq!(
        h.call_errno(
            "fd_prestat_dir_name",
            &[Value::I32(3), Value::I32(16), Value::I32(4)]
        ),
        Errno::NameTooLong.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_prestat_dir_name",
            &[Value::I32(3), Value::I32(16), Value::I32(8)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(&h.read(16, 8), b"/sandbox");

    // path_create_directory("sub")
    h.write(0x100, b"sub");
    assert_eq!(
        h.call_errno(
            "path_create_directory",
            &[Value::I32(3), Value::I32(0x100), Value::I32(3)]
        ),
        Errno::Success.raw()
    );

    // path_open("sub/hello.txt", O_CREAT | O_TRUNC, READ | WRITE)
    let rw_rights = rights::file_base_rights(FilePerms::all());
    let (errno, fd) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "sub/hello.txt",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(errno, Errno::Success.raw());
    assert!(fd >= 4);

    // O_CREAT | O_EXCL on existing file returns EEXIST.
    let (excl_errno, _) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "sub/hello.txt",
        oflags::CREAT | oflags::EXCL,
        rw_rights,
        0,
        0,
    );
    assert_eq!(excl_errno, Errno::Exist.raw());

    // fd_write("hello world")
    h.write(0x300, b"hello world");
    h.write_iov(0x340, &[(0x300, 11)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(fd as i32),
                Value::I32(0x340),
                Value::I32(1),
                Value::I32(0x380)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x380), 11);

    // fd_tell -> 11
    assert_eq!(
        h.call_errno("fd_tell", &[Value::I32(fd as i32), Value::I32(0x390)]),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x390), 11);

    // fd_seek to offset 6, verify fd_pread(offset 0, 5) does NOT move cursor!
    assert_eq!(
        h.call_errno(
            "fd_seek",
            &[
                Value::I32(fd as i32),
                Value::I64(6),
                Value::I32(whence::SET as i32),
                Value::I32(0x390)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x390), 6);

    h.write_iov(0x400, &[(0x420, 5)]);
    assert_eq!(
        h.call_errno(
            "fd_pread",
            &[
                Value::I32(fd as i32),
                Value::I32(0x400),
                Value::I32(1),
                Value::I64(0),
                Value::I32(0x410)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x410), 5);
    assert_eq!(&h.read(0x420, 5), b"hello");

    // Cursor is still 6 -> fd_read reads "world".
    h.write_iov(0x400, &[(0x440, 16)]);
    assert_eq!(
        h.call_errno(
            "fd_read",
            &[
                Value::I32(fd as i32),
                Value::I32(0x400),
                Value::I32(1),
                Value::I32(0x410)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x410), 5);
    assert_eq!(&h.read(0x440, 5), b"world");

    // fd_pwrite overwrites "WORLD" at offset 6 without changing cursor.
    h.write(0x460, b"WORLD");
    h.write_iov(0x400, &[(0x460, 5)]);
    assert_eq!(
        h.call_errno(
            "fd_pwrite",
            &[
                Value::I32(fd as i32),
                Value::I32(0x400),
                Value::I32(1),
                Value::I64(6),
                Value::I32(0x410)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x410), 5);

    // Dynamic APPEND flag via fd_fdstat_set_flags + seek(0) + fd_write("!") appends at EOF!
    assert_eq!(
        h.call_errno(
            "fd_fdstat_set_flags",
            &[Value::I32(fd as i32), Value::I32(fdflags::APPEND as i32)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno("fd_fdstat_get", &[Value::I32(fd as i32), Value::I32(0x500)]),
        Errno::Success.raw()
    );
    assert_eq!(h.read(0x500, 1)[0], FileType::RegularFile as u8);
    let flags_read = u16::from_le_bytes(h.read(0x502, 2).try_into().unwrap());
    assert_eq!(flags_read, fdflags::APPEND);

    assert_eq!(
        h.call_errno(
            "fd_seek",
            &[
                Value::I32(fd as i32),
                Value::I64(0),
                Value::I32(whence::SET as i32),
                Value::I32(0x390)
            ]
        ),
        Errno::Success.raw()
    );
    h.write(0x470, b"!");
    h.write_iov(0x400, &[(0x470, 1)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(fd as i32),
                Value::I32(0x400),
                Value::I32(1),
                Value::I32(0x410)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/hello.txt")).unwrap(),
        "hello WORLD!"
    );

    // fd_sync, fd_datasync, fd_advise, fd_filestat_get
    assert_eq!(
        h.call_errno("fd_sync", &[Value::I32(fd as i32)]),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno("fd_datasync", &[Value::I32(fd as i32)]),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_advise",
            &[
                Value::I32(fd as i32),
                Value::I64(0),
                Value::I64(12),
                Value::I32(1)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_filestat_get",
            &[Value::I32(fd as i32), Value::I32(0x600)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read(0x600 + 16, 1)[0], FileType::RegularFile as u8);
    assert_eq!(h.read_u64(0x600 + 32), 12);

    // fd_close and verify double close -> EBADF
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(fd as i32)]),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(fd as i32)]),
        Errno::Badf.raw()
    );

    // path_filestat_get
    h.write(0x700, b"sub/hello.txt");
    assert_eq!(
        h.call_errno(
            "path_filestat_get",
            &[
                Value::I32(3),
                Value::I32(lookupflags::SYMLINK_FOLLOW as i32),
                Value::I32(0x700),
                Value::I32(13),
                Value::I32(0x740)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x740 + 32), 12);

    // path_rename("sub/hello.txt" -> "renamed.txt")
    h.write(0x700, b"sub/hello.txt");
    h.write(0x720, b"renamed.txt");
    assert_eq!(
        h.call_errno(
            "path_rename",
            &[
                Value::I32(3),
                Value::I32(0x700),
                Value::I32(13),
                Value::I32(3),
                Value::I32(0x720),
                Value::I32(11),
            ]
        ),
        Errno::Success.raw()
    );
    assert!(!dir.path().join("sub/hello.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("renamed.txt")).unwrap(),
        "hello WORLD!"
    );

    // fd_readdir full listing + paginated small-buffer listing
    let collect_readdir = |h: &mut Harness, chunk_size: u32| -> Vec<(String, u8)> {
        let mut names = Vec::new();
        let mut cookie = 0u64;
        loop {
            assert_eq!(
                h.call_errno(
                    "fd_readdir",
                    &[
                        Value::I32(3),
                        Value::I32(0x800),
                        Value::I32(chunk_size as i32),
                        Value::I64(cookie as i64),
                        Value::I32(0x7f0),
                    ]
                ),
                Errno::Success.raw()
            );
            let used = h.read_u32(0x7f0) as usize;
            let raw = h.read(0x800, used);
            let mut pos = 0usize;
            while pos + 24 <= raw.len() {
                let d_next = u64::from_le_bytes(raw[pos..pos + 8].try_into().unwrap());
                let namlen =
                    u32::from_le_bytes(raw[pos + 16..pos + 20].try_into().unwrap()) as usize;
                let dtype = raw[pos + 20];
                pos += 24;
                if pos + namlen > raw.len() {
                    break;
                }
                let name = String::from_utf8(raw[pos..pos + namlen].to_vec()).unwrap();
                pos += namlen;
                names.push((name, dtype));
                cookie = d_next;
            }
            if used < chunk_size as usize {
                break;
            }
        }
        names
    };

    let full = collect_readdir(&mut h, 512);
    assert_eq!(
        full,
        vec![
            (".".to_string(), FileType::Directory as u8),
            ("..".to_string(), FileType::Directory as u8),
            ("renamed.txt".to_string(), FileType::RegularFile as u8),
            ("sub".to_string(), FileType::Directory as u8),
        ]
    );
    // Tiny 36-byte buffer forces truncation and multi-call cookie pagination.
    let paginated = collect_readdir(&mut h, 36);
    assert_eq!(paginated, full);

    // path_unlink_file("sub") -> EISDIR; path_unlink_file("renamed.txt") -> Success
    h.write(0x900, b"sub");
    assert_eq!(
        h.call_errno(
            "path_unlink_file",
            &[Value::I32(3), Value::I32(0x900), Value::I32(3)]
        ),
        Errno::IsDir.raw()
    );
    h.write(0x910, b"renamed.txt");
    assert_eq!(
        h.call_errno(
            "path_unlink_file",
            &[Value::I32(3), Value::I32(0x910), Value::I32(11)]
        ),
        Errno::Success.raw()
    );
    assert!(!dir.path().join("renamed.txt").exists());

    // path_remove_directory("sub") -> Success
    assert_eq!(
        h.call_errno(
            "path_remove_directory",
            &[Value::I32(3), Value::I32(0x900), Value::I32(3)]
        ),
        Errno::Success.raw()
    );
    assert!(!dir.path().join("sub").exists());

    // Drop harness cleanly before TempDir drop (important on Windows).
    drop(h);
}

// -----------------------------------------------------------------------------
// 6. poll_oneoff (clock + fd readiness)
// -----------------------------------------------------------------------------

#[test]
fn poll_oneoff_clock_and_fd_readiness() {
    let det_clock = DeterministicClock::new(10_000, 1_000);
    let ctx = WasiCtxBuilder::new()
        .clock(WasiClock::Deterministic(det_clock.clone()))
        .stdin_bytes(b"abc")
        .build();
    let mut h = Harness::new(ctx);

    // 1) Relative clock timeout (5_000_000 ns) advances deterministic clock instantaneously.
    let mut sub = [0u8; 48];
    sub[0..8].copy_from_slice(&0x1111_2222u64.to_le_bytes()); // userdata
    sub[8] = poll::EVENTTYPE_CLOCK;
    sub[16..20].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());
    sub[24..32].copy_from_slice(&5_000_000u64.to_le_bytes()); // relative timeout
    h.write(0x100, &sub);

    assert_eq!(
        h.call_errno(
            "poll_oneoff",
            &[
                Value::I32(0x100),
                Value::I32(0x200),
                Value::I32(1),
                Value::I32(0x300)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x300), 1);
    assert_eq!(h.read_u64(0x200), 0x1111_2222);
    assert_eq!(u16::from_le_bytes(h.read(0x208, 2).try_into().unwrap()), 0);
    assert_eq!(h.read(0x20a, 1)[0], poll::EVENTTYPE_CLOCK);
    assert_eq!(det_clock.monotonic_ns(), 5_001_000);

    // 2) FD_READ on stdin (3 bytes available) + FD_WRITE on stdout -> both ready immediately.
    let mut subs = [0u8; 96];
    // sub 0: FD_READ on fd 0
    subs[0..8].copy_from_slice(&100u64.to_le_bytes());
    subs[8] = poll::EVENTTYPE_FD_READ;
    subs[16..20].copy_from_slice(&0u32.to_le_bytes());
    // sub 1: FD_WRITE on fd 1
    subs[48..56].copy_from_slice(&200u64.to_le_bytes());
    subs[56] = poll::EVENTTYPE_FD_WRITE;
    subs[64..68].copy_from_slice(&1u32.to_le_bytes());
    h.write(0x400, &subs);

    assert_eq!(
        h.call_errno(
            "poll_oneoff",
            &[
                Value::I32(0x400),
                Value::I32(0x500),
                Value::I32(2),
                Value::I32(0x600)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x600), 2);
    assert_eq!(h.read_u64(0x500), 100);
    assert_eq!(h.read_u64(0x500 + 16), 3); // 3 bytes readable on stdin
    assert_eq!(
        u16::from_le_bytes(h.read(0x500 + 24, 2).try_into().unwrap()),
        0
    );
    assert_eq!(h.read_u64(0x520), 200);
    assert!(h.read_u64(0x520 + 16) > 0);

    // Drain stdin -> FD_READ reports HANGUP (EOF).
    h.write_iov(0x700, &[(0x720, 8)]);
    assert_eq!(
        h.call_errno(
            "fd_read",
            &[
                Value::I32(0),
                Value::I32(0x700),
                Value::I32(1),
                Value::I32(0x710)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "poll_oneoff",
            &[
                Value::I32(0x400),
                Value::I32(0x500),
                Value::I32(1),
                Value::I32(0x600)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x500 + 16), 0);
    assert_eq!(
        u16::from_le_bytes(h.read(0x500 + 24, 2).try_into().unwrap()),
        poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
    );

    // 0 subscriptions -> EINVAL
    assert_eq!(
        h.call_errno(
            "poll_oneoff",
            &[
                Value::I32(0x400),
                Value::I32(0x500),
                Value::I32(0),
                Value::I32(0x600)
            ]
        ),
        Errno::Inval.raw()
    );
}

// -----------------------------------------------------------------------------
// 7. Security & capability sandbox tests
// -----------------------------------------------------------------------------

#[test]
fn sandbox_blocks_traversal_absolute_paths_and_readonly_writes() {
    let outer = TempDir::new("sandbox-sec");
    let sandbox = outer.path().join("jail");
    let sub = sandbox.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(outer.path().join("secret.txt"), "TOP_SECRET").unwrap();
    fs::write(sandbox.join("public.txt"), "hello").unwrap();

    // Preopen 3: RW jail; Preopen 4: Read-only jail
    let ctx = WasiCtxBuilder::new()
        .preopened_dir(&sandbox, "/rw", DirPerms::all(), FilePerms::all())
        .unwrap()
        .preopened_dir(&sandbox, "/ro", DirPerms::READ, FilePerms::READ)
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);

    let read_rights = rights::file_base_rights(FilePerms::READ);
    let rw_rights = rights::file_base_rights(FilePerms::all());

    // Reject `..` traversal escaping the preopened root across every path_* operation.
    for escape in [
        "../secret.txt",
        "sub/../../secret.txt",
        "nonexistent/../../secret.txt",
        "./sub/../../secret.txt",
        "/etc/passwd",
        "/",
        "\\Windows\\System32",
        "sub\\..\\..\\secret.txt",
        #[cfg(windows)]
        "C:/Windows/System32",
        #[cfg(windows)]
        "C:\\Windows\\System32",
    ] {
        let (errno, _) = h.path_open(3, lookupflags::SYMLINK_FOLLOW, escape, 0, read_rights, 0, 0);
        assert!(
            errno == Errno::NotCapable.raw() || errno == Errno::Acces.raw(),
            "path_open({escape:?}) unexpectedly returned errno {errno}"
        );

        h.write(0x1000, escape.as_bytes());
        let stat_errno = h.call_errno(
            "path_filestat_get",
            &[
                Value::I32(3),
                Value::I32(lookupflags::SYMLINK_FOLLOW as i32),
                Value::I32(0x1000),
                Value::I32(escape.len() as i32),
                Value::I32(0x1200),
            ],
        );
        assert!(
            stat_errno == Errno::NotCapable.raw() || stat_errno == Errno::Acces.raw(),
            "path_filestat_get({escape:?}) unexpectedly returned errno {stat_errno}"
        );

        let unlink_errno = h.call_errno(
            "path_unlink_file",
            &[
                Value::I32(3),
                Value::I32(0x1000),
                Value::I32(escape.len() as i32),
            ],
        );
        assert!(
            unlink_errno == Errno::NotCapable.raw() || unlink_errno == Errno::Acces.raw(),
            "path_unlink_file({escape:?}) unexpectedly returned errno {unlink_errno}"
        );

        let mkdir_errno = h.call_errno(
            "path_create_directory",
            &[
                Value::I32(3),
                Value::I32(0x1000),
                Value::I32(escape.len() as i32),
            ],
        );
        assert!(
            mkdir_errno == Errno::NotCapable.raw() || mkdir_errno == Errno::Acces.raw(),
            "path_create_directory({escape:?}) unexpectedly returned errno {mkdir_errno}"
        );
    }

    // Secret file outside the jail MUST remain untouched.
    assert_eq!(
        fs::read_to_string(outer.path().join("secret.txt")).unwrap(),
        "TOP_SECRET"
    );

    // Opened subdirectory handle (`sub`) cannot traverse back out to parent `public.txt` via `..`!
    let dir_rights = rights::dir_base_rights(DirPerms::all());
    let (sub_errno, sub_fd) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "sub",
        oflags::DIRECTORY,
        dir_rights,
        rights::dir_inheriting_rights(DirPerms::all(), FilePerms::all()),
        0,
    );
    assert_eq!(sub_errno, Errno::Success.raw());
    let (esc_sub, _) = h.path_open(
        sub_fd,
        lookupflags::SYMLINK_FOLLOW,
        "../public.txt",
        0,
        read_rights,
        0,
        0,
    );
    assert_eq!(esc_sub, Errno::NotCapable.raw());
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(sub_fd as i32)]),
        Errno::Success.raw()
    );

    // Read-only preopened dir (fd 4): read succeeds, ALL mutating/write attempts fail!
    let (ro_open_errno, ro_file_fd) = h.path_open(
        4,
        lookupflags::SYMLINK_FOLLOW,
        "public.txt",
        0,
        read_rights,
        0,
        0,
    );
    assert_eq!(ro_open_errno, Errno::Success.raw());

    // Attempting fd_write on the read-only file handle returns ENOTCAPABLE.
    h.write(0x200, b"evil");
    h.write_iov(0x220, &[(0x200, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(ro_file_fd as i32),
                Value::I32(0x220),
                Value::I32(1),
                Value::I32(0x240)
            ]
        ),
        Errno::NotCapable.raw()
    );
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(ro_file_fd as i32)]),
        Errno::Success.raw()
    );

    // Opening with O_CREAT, O_TRUNC, or FD_WRITE on read-only dir returns ENOTCAPABLE.
    let (e_creat, _) = h.path_open(
        4,
        lookupflags::SYMLINK_FOLLOW,
        "new.txt",
        oflags::CREAT,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_creat, Errno::NotCapable.raw());
    let (e_trunc, _) = h.path_open(
        4,
        lookupflags::SYMLINK_FOLLOW,
        "public.txt",
        oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_trunc, Errno::NotCapable.raw());
    let (e_write, _) = h.path_open(
        4,
        lookupflags::SYMLINK_FOLLOW,
        "public.txt",
        0,
        rights::FD_WRITE,
        0,
        0,
    );
    assert_eq!(e_write, Errno::NotCapable.raw());

    // path_create_directory, path_unlink_file, path_remove_directory, path_rename on RO dir fail.
    h.write(0x300, b"ro_sub");
    assert_eq!(
        h.call_errno(
            "path_create_directory",
            &[Value::I32(4), Value::I32(0x300), Value::I32(6)]
        ),
        Errno::NotCapable.raw()
    );
    h.write(0x310, b"public.txt");
    assert_eq!(
        h.call_errno(
            "path_unlink_file",
            &[Value::I32(4), Value::I32(0x310), Value::I32(10)]
        ),
        Errno::NotCapable.raw()
    );
    h.write(0x320, b"sub");
    assert_eq!(
        h.call_errno(
            "path_remove_directory",
            &[Value::I32(4), Value::I32(0x320), Value::I32(3)]
        ),
        Errno::NotCapable.raw()
    );
    h.write(0x330, b"moved.txt");
    assert_eq!(
        h.call_errno(
            "path_rename",
            &[
                Value::I32(4),
                Value::I32(0x310),
                Value::I32(10),
                Value::I32(4),
                Value::I32(0x330),
                Value::I32(9)
            ]
        ),
        Errno::NotCapable.raw()
    );

    // Out-of-bounds guest pointers return EFAULT safely without panicking or allocating huge buffers.
    assert_eq!(
        h.call_errno(
            "random_get",
            &[Value::I32(0), Value::I32(0x7fff_ffff_u32 as i32)]
        ),
        Errno::Fault.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(1),
                Value::I32(0x7fff_fff0_u32 as i32),
                Value::I32(1),
                Value::I32(0)
            ]
        ),
        Errno::Fault.raw()
    );

    drop(h);
}

#[cfg(unix)]
#[test]
fn sandbox_blocks_symlink_escapes_and_loops() {
    use std::os::unix::fs::symlink;

    let outer = TempDir::new("sandbox-symlink");
    let sandbox = outer.path().join("jail");
    let outside_dir = outer.path().join("outside_dir");
    fs::create_dir_all(&sandbox).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();

    let outside_secret = outer.path().join("outside_secret.txt");
    fs::write(&outside_secret, "DO_NOT_LEAK").unwrap();
    fs::write(outside_dir.join("nested.txt"), "OUTSIDE_NESTED").unwrap();
    fs::write(sandbox.join("inside.txt"), "SAFE_INSIDE").unwrap();

    // 1. Relative file symlink escaping sandbox root
    symlink("../outside_secret.txt", sandbox.join("escape_rel")).unwrap();
    // 2. Absolute file symlink escaping sandbox root
    symlink(&outside_secret, sandbox.join("escape_abs")).unwrap();
    // 3. Directory symlink escaping sandbox root
    symlink(&outside_dir, sandbox.join("escape_dir")).unwrap();
    // 4. Dangling relative symlink pointing outside sandbox root (O_CREAT escape attempt!)
    symlink("../outside_created.txt", sandbox.join("dangling_escape")).unwrap();
    // 5. Symlink loop inside sandbox
    symlink("loop_b", sandbox.join("loop_a")).unwrap();
    symlink("loop_a", sandbox.join("loop_b")).unwrap();
    // 6. Legitimate internal relative symlink
    symlink("inside.txt", sandbox.join("safe_link")).unwrap();

    let ctx = WasiCtxBuilder::new()
        .preopened_dir(&sandbox, "/jail", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);

    let read_rights = rights::file_base_rights(FilePerms::READ);
    let rw_rights = rights::file_base_rights(FilePerms::all());

    for escape in [
        "escape_rel",
        "escape_abs",
        "escape_dir/nested.txt",
        "dangling_escape",
    ] {
        // With SYMLINK_FOLLOW
        let (e_follow, _) =
            h.path_open(3, lookupflags::SYMLINK_FOLLOW, escape, 0, read_rights, 0, 0);
        assert!(
            e_follow == Errno::NotCapable.raw() || e_follow == Errno::Acces.raw(),
            "SYMLINK_FOLLOW path_open({escape:?}) returned {e_follow}"
        );

        // Without SYMLINK_FOLLOW
        let (e_nofollow, _) = h.path_open(3, 0, escape, 0, read_rights, 0, 0);
        assert!(
            e_nofollow == Errno::NotCapable.raw()
                || e_nofollow == Errno::Acces.raw()
                || e_nofollow == Errno::Loop.raw(),
            "NOFOLLOW path_open({escape:?}) returned {e_nofollow}"
        );
    }

    // Attempt O_CREAT through escaping dir symlink AND through dangling escaping symlink.
    let (e_dir_creat, _) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "escape_dir/pwned.txt",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_dir_creat, Errno::NotCapable.raw());
    assert!(!outside_dir.join("pwned.txt").exists());

    let (e_dangling_creat, _) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "dangling_escape",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_dangling_creat, Errno::NotCapable.raw());
    assert!(!outer.path().join("outside_created.txt").exists());

    // Symlink loop -> ELOOP
    let (e_loop, _) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "loop_a",
        0,
        read_rights,
        0,
        0,
    );
    assert_eq!(e_loop, Errno::Loop.raw());

    // Legitimate internal symlink resolves cleanly and reads "SAFE_INSIDE".
    let (e_safe, safe_fd) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "safe_link",
        0,
        read_rights,
        0,
        0,
    );
    assert_eq!(e_safe, Errno::Success.raw());
    h.write_iov(0x400, &[(0x420, 32)]);
    assert_eq!(
        h.call_errno(
            "fd_read",
            &[
                Value::I32(safe_fd as i32),
                Value::I32(0x400),
                Value::I32(1),
                Value::I32(0x410)
            ]
        ),
        Errno::Success.raw()
    );
    let n = h.read_u32(0x410) as usize;
    assert_eq!(&h.read(0x420, n), b"SAFE_INSIDE");
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(safe_fd as i32)]),
        Errno::Success.raw()
    );

    drop(h);
}

#[test]
fn rights_attenuation_resize_rename_escape_and_poll_abstime() {
    let outer = TempDir::new("extra-cases");
    let sandbox = outer.path().join("jail");
    fs::create_dir_all(sandbox.join("nonempty")).unwrap();
    fs::write(sandbox.join("nonempty/child.txt"), "x").unwrap();
    fs::write(outer.path().join("outside.txt"), "OUTSIDE").unwrap();

    let det_clock = DeterministicClock::new(100_000, 50_000);
    let ctx = WasiCtxBuilder::new()
        .clock(WasiClock::Deterministic(det_clock.clone()))
        .preopened_dir(&sandbox, "/jail", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);

    let rw_rights = rights::file_base_rights(FilePerms::all());
    let (e, fd) = h.path_open(
        3,
        lookupflags::SYMLINK_FOLLOW,
        "sized.bin",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e, Errno::Success.raw());

    // fd_allocate grows file to 16 bytes; fd_filestat_set_size shrinks it to 5 bytes.
    assert_eq!(
        h.call_errno(
            "fd_allocate",
            &[Value::I32(fd as i32), Value::I64(4), Value::I64(12)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_filestat_get",
            &[Value::I32(fd as i32), Value::I32(0x100)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x100 + 32), 16);

    assert_eq!(
        h.call_errno(
            "fd_filestat_set_size",
            &[Value::I32(fd as i32), Value::I64(5)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_filestat_get",
            &[Value::I32(fd as i32), Value::I32(0x100)]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x100 + 32), 5);

    // Narrow rights to read-only via fd_fdstat_set_rights; escalation and fd_write must fail.
    let read_only = rights::FD_READ | rights::FD_FILESTAT_GET;
    assert_eq!(
        h.call_errno(
            "fd_fdstat_set_rights",
            &[
                Value::I32(fd as i32),
                Value::I64(read_only as i64),
                Value::I64(0)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_fdstat_set_rights",
            &[
                Value::I32(fd as i32),
                Value::I64((read_only | rights::FD_WRITE) as i64),
                Value::I64(0)
            ]
        ),
        Errno::NotCapable.raw()
    );
    h.write(0x200, b"nope");
    h.write_iov(0x220, &[(0x200, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(fd as i32),
                Value::I32(0x220),
                Value::I32(1),
                Value::I32(0x240)
            ]
        ),
        Errno::NotCapable.raw()
    );
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(fd as i32)]),
        Errno::Success.raw()
    );

    // path_remove_directory edge cases: non-empty -> ENOTEMPTY, file -> ENOTDIR, root "." -> EBUSY
    h.write(0x300, b"nonempty");
    assert_eq!(
        h.call_errno(
            "path_remove_directory",
            &[Value::I32(3), Value::I32(0x300), Value::I32(8)]
        ),
        Errno::NotEmpty.raw()
    );
    h.write(0x310, b"sized.bin");
    assert_eq!(
        h.call_errno(
            "path_remove_directory",
            &[Value::I32(3), Value::I32(0x310), Value::I32(9)]
        ),
        Errno::NotDir.raw()
    );
    h.write(0x320, b".");
    assert_eq!(
        h.call_errno(
            "path_remove_directory",
            &[Value::I32(3), Value::I32(0x320), Value::I32(1)]
        ),
        Errno::Busy.raw()
    );

    // path_rename escape attempts (both source and destination outside root) -> ENOTCAPABLE
    h.write(0x330, b"../outside.txt");
    h.write(0x350, b"stolen.txt");
    assert_eq!(
        h.call_errno(
            "path_rename",
            &[
                Value::I32(3),
                Value::I32(0x330),
                Value::I32(14),
                Value::I32(3),
                Value::I32(0x350),
                Value::I32(10),
            ]
        ),
        Errno::NotCapable.raw()
    );
    h.write(0x360, b"../escaped.bin");
    assert_eq!(
        h.call_errno(
            "path_rename",
            &[
                Value::I32(3),
                Value::I32(0x310),
                Value::I32(9),
                Value::I32(3),
                Value::I32(0x360),
                Value::I32(14),
            ]
        ),
        Errno::NotCapable.raw()
    );
    assert!(!outer.path().join("escaped.bin").exists());
    assert!(outer.path().join("outside.txt").exists());

    // poll_oneoff ABSTIME on DeterministicClock advances exactly to deadline.
    let mut sub = [0u8; 48];
    sub[0..8].copy_from_slice(&777u64.to_le_bytes());
    sub[8] = poll::EVENTTYPE_CLOCK;
    sub[16..20].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());
    sub[24..32].copy_from_slice(&80_000u64.to_le_bytes());
    sub[40..42].copy_from_slice(&poll::SUBCLOCKFLAGS_ABSTIME.to_le_bytes());
    h.write(0x400, &sub);
    assert_eq!(
        h.call_errno(
            "poll_oneoff",
            &[
                Value::I32(0x400),
                Value::I32(0x500),
                Value::I32(1),
                Value::I32(0x600)
            ]
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x600), 1);
    assert_eq!(h.read_u64(0x500), 777);
    assert_eq!(det_clock.monotonic_ns(), 80_000);

    drop(h);
}

#[test]
fn missing_memory_attachment_returns_host_error() {
    let engine = Engine::new(Config::default()).unwrap();
    let module = engine.compile(&build_harness_wasm()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = Linker::new(&engine);
    let ctx = WasiCtxBuilder::new().build();
    register_wasi_preview1(&mut store, &mut linker, &ctx).unwrap();
    // Intentionally instantiate directly via Linker without attaching guest memory!
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let External::Func(f) = instance.export(&store, "args_sizes_get").unwrap() else {
        panic!();
    };
    let err = store
        .invoke(f, &[Value::I32(0), Value::I32(4)])
        .unwrap_err();
    assert_eq!(err.kind, wtime_types::ErrorKind::Host);
    assert!(err.message.contains("memory not attached"));
}

// -----------------------------------------------------------------------------
// 8. Security audit regression tests
// -----------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn path_filestat_set_times_nofollow_does_not_modify_symlink_targets() {
    use std::fs::{FileTimes, OpenOptions};
    use std::os::unix::fs::symlink;
    use std::time::{Duration, UNIX_EPOCH};

    let outer = TempDir::new("set-times-nofollow");
    let sandbox = outer.path().join("jail");
    fs::create_dir_all(&sandbox).unwrap();

    let outside_file = outer.path().join("outside_secret.txt");
    let inside_file = sandbox.join("inside.txt");
    fs::write(&outside_file, "SECRET").unwrap();
    fs::write(&inside_file, "INSIDE").unwrap();

    let initial_time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let initial_times = FileTimes::new()
        .set_accessed(initial_time)
        .set_modified(initial_time);
    OpenOptions::new()
        .write(true)
        .open(&outside_file)
        .unwrap()
        .set_times(initial_times)
        .unwrap();
    OpenOptions::new()
        .write(true)
        .open(&inside_file)
        .unwrap()
        .set_times(initial_times)
        .unwrap();

    let outside_before_mtime = fs::metadata(&outside_file).unwrap().modified().unwrap();
    let outside_before_atime = fs::metadata(&outside_file).unwrap().accessed().unwrap();
    let inside_before_mtime = fs::metadata(&inside_file).unwrap().modified().unwrap();

    symlink("../outside_secret.txt", sandbox.join("escape_rel")).unwrap();
    symlink(&outside_file, sandbox.join("escape_abs")).unwrap();
    symlink("inside.txt", sandbox.join("inside_link")).unwrap();

    let ctx = WasiCtxBuilder::new()
        .preopened_dir(&sandbox, "/jail", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);

    let new_ts_ns: u64 = 1_700_000_000 * 1_000_000_000;
    let flags = (fstflags::ATIM | fstflags::MTIM) as i32;

    // SYMLINK_FOLLOW = 0 on symlinks pointing outside the preopen MUST NOT follow them!
    for link_name in ["escape_rel", "escape_abs"] {
        h.write(0x100, link_name.as_bytes());
        let errno = h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(0), // SYMLINK_FOLLOW clear
                Value::I32(0x100),
                Value::I32(link_name.len() as i32),
                Value::I64(new_ts_ns as i64),
                Value::I64(new_ts_ns as i64),
                Value::I32(flags),
            ],
        );
        assert_eq!(
            errno,
            Errno::NotSup.raw(),
            "path_filestat_set_times(NOFOLLOW, {link_name}) returned {errno}"
        );
        assert_eq!(
            fs::metadata(&outside_file).unwrap().modified().unwrap(),
            outside_before_mtime
        );
        assert_eq!(
            fs::metadata(&outside_file).unwrap().accessed().unwrap(),
            outside_before_atime
        );

        // With SYMLINK_FOLLOW set, escaping symlinks must return ENOTCAPABLE and not touch target.
        let follow_errno = h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(lookupflags::SYMLINK_FOLLOW as i32),
                Value::I32(0x100),
                Value::I32(link_name.len() as i32),
                Value::I64(new_ts_ns as i64),
                Value::I64(new_ts_ns as i64),
                Value::I32(flags),
            ],
        );
        assert_eq!(follow_errno, Errno::NotCapable.raw());
        assert_eq!(
            fs::metadata(&outside_file).unwrap().modified().unwrap(),
            outside_before_mtime
        );
    }

    // SYMLINK_FOLLOW = 0 on an internal symlink must also return ENOTSUP without touching target.
    h.write(0x100, b"inside_link");
    assert_eq!(
        h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(0),
                Value::I32(0x100),
                Value::I32(11),
                Value::I64(new_ts_ns as i64),
                Value::I64(new_ts_ns as i64),
                Value::I32(flags),
            ],
        ),
        Errno::NotSup.raw()
    );
    assert_eq!(
        fs::metadata(&inside_file).unwrap().modified().unwrap(),
        inside_before_mtime
    );

    // SYMLINK_FOLLOW = 1 on a valid internal symlink resolves inside the sandbox and succeeds.
    assert_eq!(
        h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(lookupflags::SYMLINK_FOLLOW as i32),
                Value::I32(0x100),
                Value::I32(11),
                Value::I64(new_ts_ns as i64),
                Value::I64(new_ts_ns as i64),
                Value::I32(flags),
            ],
        ),
        Errno::Success.raw()
    );
    let updated_mtime = fs::metadata(&inside_file)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(updated_mtime, 1_700_000_000);

    // Regular file directly with SYMLINK_FOLLOW = 0 succeeds as well.
    let newer_ts_ns: u64 = 1_710_000_000 * 1_000_000_000;
    h.write(0x100, b"inside.txt");
    assert_eq!(
        h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(0),
                Value::I32(0x100),
                Value::I32(10),
                Value::I64(newer_ts_ns as i64),
                Value::I64(newer_ts_ns as i64),
                Value::I32(flags),
            ],
        ),
        Errno::Success.raw()
    );
    let updated_mtime_2 = fs::metadata(&inside_file)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(updated_mtime_2, 1_710_000_000);

    drop(h);
}

#[test]
fn path_open_create_trunc_and_excl_preserve_confinement() {
    let outer = TempDir::new("open-trunc-creat");
    let sandbox = outer.path().join("jail");
    fs::create_dir_all(&sandbox).unwrap();
    fs::write(sandbox.join("existing.txt"), "keep-until-trunc").unwrap();
    let outside_file = outer.path().join("outside.txt");
    fs::write(&outside_file, "OUTSIDE_INTACT").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("../outside.txt", sandbox.join("esc_link")).unwrap();
        symlink("created_via_link.txt", sandbox.join("dangling_internal")).unwrap();
        symlink("../outside_new.txt", sandbox.join("dangling_escape")).unwrap();
    }

    let ctx = WasiCtxBuilder::new()
        .preopened_dir(&sandbox, "/jail", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);
    let rw_rights = rights::file_base_rights(FilePerms::all());

    // O_CREAT | O_EXCL | O_TRUNC on existing file MUST fail with EEXIST and NOT truncate it.
    let (e_excl, _) = h.path_open(
        3,
        0,
        "existing.txt",
        oflags::CREAT | oflags::EXCL | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_excl, Errno::Exist.raw());
    assert_eq!(
        fs::read_to_string(sandbox.join("existing.txt")).unwrap(),
        "keep-until-trunc"
    );

    // O_CREAT | O_TRUNC on existing file truncates only after post-open verification.
    let (e_trunc, fd) = h.path_open(
        3,
        0,
        "existing.txt",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_trunc, Errno::Success.raw());
    assert_eq!(
        fs::read_to_string(sandbox.join("existing.txt")).unwrap(),
        ""
    );
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(fd as i32)]),
        Errno::Success.raw()
    );

    // O_CREAT without O_EXCL on a missing file creates it atomically.
    let (e_new, fd2) = h.path_open(
        3,
        0,
        "brand_new.txt",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_new, Errno::Success.raw());
    assert!(sandbox.join("brand_new.txt").exists());
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(fd2 as i32)]),
        Errno::Success.raw()
    );

    // Cross-platform path_filestat_set_times sanity: updates in-sandbox file, blocks escape.
    h.write(0x100, b"brand_new.txt");
    let ts_ns: u64 = 1_705_000_000 * 1_000_000_000;
    assert_eq!(
        h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(0),
                Value::I32(0x100),
                Value::I32(13),
                Value::I64(ts_ns as i64),
                Value::I64(ts_ns as i64),
                Value::I32((fstflags::ATIM | fstflags::MTIM) as i32),
            ],
        ),
        Errno::Success.raw()
    );
    h.write(0x120, b"../outside.txt");
    assert_eq!(
        h.call_errno(
            "path_filestat_set_times",
            &[
                Value::I32(3),
                Value::I32(0),
                Value::I32(0x120),
                Value::I32(14),
                Value::I64(ts_ns as i64),
                Value::I64(ts_ns as i64),
                Value::I32((fstflags::ATIM | fstflags::MTIM) as i32),
            ],
        ),
        Errno::NotCapable.raw()
    );
    assert_eq!(fs::read_to_string(&outside_file).unwrap(), "OUTSIDE_INTACT");

    #[cfg(unix)]
    {
        // Escaping symlink with O_CREAT | O_TRUNC never truncates outside file.
        for dirflags in [0, lookupflags::SYMLINK_FOLLOW] {
            let (e, _) = h.path_open(
                3,
                dirflags,
                "esc_link",
                oflags::CREAT | oflags::TRUNC,
                rw_rights,
                0,
                0,
            );
            assert_eq!(e, Errno::NotCapable.raw());
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "OUTSIDE_INTACT");
        }

        // Dangling internal symlink with SYMLINK_FOLLOW + O_CREAT creates inside sandbox.
        let (e_int, fd_int) = h.path_open(
            3,
            lookupflags::SYMLINK_FOLLOW,
            "dangling_internal",
            oflags::CREAT | oflags::TRUNC,
            rw_rights,
            0,
            0,
        );
        assert_eq!(e_int, Errno::Success.raw());
        assert!(sandbox.join("created_via_link.txt").exists());
        assert_eq!(
            h.call_errno("fd_close", &[Value::I32(fd_int as i32)]),
            Errno::Success.raw()
        );

        // Dangling escaping symlink with SYMLINK_FOLLOW + O_CREAT is blocked.
        let (e_esc_new, _) = h.path_open(
            3,
            lookupflags::SYMLINK_FOLLOW,
            "dangling_escape",
            oflags::CREAT,
            rw_rights,
            0,
            0,
        );
        assert_eq!(e_esc_new, Errno::NotCapable.raw());
        assert!(!outer.path().join("outside_new.txt").exists());
    }

    drop(h);
}

#[test]
fn append_fd_write_uses_os_append_and_fd_pwrite_stays_positional() {
    use std::collections::BTreeSet;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::{Arc, Barrier};
    use std::thread;

    let dir = TempDir::new("os-append");
    let log_path = dir.path().join("append.log");
    let ctx = WasiCtxBuilder::new()
        .preopened_dir(dir.path(), "/work", DirPerms::all(), FilePerms::all())
        .unwrap()
        .build();
    let mut h = Harness::new(ctx);
    let rw_rights = rights::file_base_rights(FilePerms::all());

    // Open with fdflags::APPEND directly via path_open.
    let (e_open, fd) = h.path_open(
        3,
        0,
        "append.log",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        fdflags::APPEND,
    );
    assert_eq!(e_open, Errno::Success.raw());

    // Initial write "AAAA\n" (5 bytes).
    h.write(0x100, b"AAAA\n");
    h.write_iov(0x200, &[(0x100, 5)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(fd as i32),
                Value::I32(0x200),
                Value::I32(1),
                Value::I32(0x280),
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x280), 5);

    // Deterministic interleave: guest seeks to 0, external host appends, guest writes scatter iovecs.
    assert_eq!(
        h.call_errno(
            "fd_seek",
            &[
                Value::I32(fd as i32),
                Value::I64(0),
                Value::I32(whence::SET as i32),
                Value::I32(0x290),
            ],
        ),
        Errno::Success.raw()
    );
    {
        let mut host = OpenOptions::new().append(true).open(&log_path).unwrap();
        host.write_all(b"HOST0\n").unwrap();
    }
    h.write(0x120, b"GUE");
    h.write(0x130, b"ST0\n");
    h.write_iov(0x200, &[(0x120, 3), (0x130, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(fd as i32),
                Value::I32(0x200),
                Value::I32(2),
                Value::I32(0x280),
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x280), 7);
    assert_eq!(
        fs::read_to_string(&log_path).unwrap(),
        "AAAA\nHOST0\nGUEST0\n"
    );
    assert_eq!(
        h.call_errno("fd_tell", &[Value::I32(fd as i32), Value::I32(0x290)]),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u64(0x290), 18);

    // Concurrent stress: host thread appends 200 lines while guest appends 200 lines (seeking to 0).
    let count = 200usize;
    let barrier = Arc::new(Barrier::new(2));
    let host_barrier = Arc::clone(&barrier);
    let host_path = log_path.clone();
    let host_thread = thread::spawn(move || {
        let mut host = OpenOptions::new().append(true).open(&host_path).unwrap();
        host_barrier.wait();
        for i in 0..count {
            let line = format!("H:{i:04}\n");
            host.write_all(line.as_bytes()).unwrap();
        }
    });

    barrier.wait();
    for i in 0..count {
        if i % 4 == 0 {
            assert_eq!(
                h.call_errno(
                    "fd_seek",
                    &[
                        Value::I32(fd as i32),
                        Value::I64(0),
                        Value::I32(whence::SET as i32),
                        Value::I32(0x290),
                    ],
                ),
                Errno::Success.raw()
            );
        }
        let line = format!("G:{i:04}\n");
        h.write(0x300, line.as_bytes());
        h.write_iov(0x200, &[(0x300, line.len() as u32)]);
        assert_eq!(
            h.call_errno(
                "fd_write",
                &[
                    Value::I32(fd as i32),
                    Value::I32(0x200),
                    Value::I32(1),
                    Value::I32(0x280),
                ],
            ),
            Errno::Success.raw()
        );
        assert_eq!(h.read_u32(0x280), line.len() as u32);
    }
    host_thread.join().unwrap();

    let contents = fs::read_to_string(&log_path).unwrap();
    let expected_len = 18 + (count * 2) * 7;
    assert_eq!(
        contents.len(),
        expected_len,
        "concurrent APPEND writes must never lose or overwrite bytes"
    );
    let lines: Vec<&str> = contents.lines().collect();
    assert_eq!(lines[0], "AAAA");
    assert_eq!(lines[1], "HOST0");
    assert_eq!(lines[2], "GUEST0");
    let concurrent_set: BTreeSet<&str> = lines[3..].iter().copied().collect();
    assert_eq!(concurrent_set.len(), count * 2);
    for i in 0..count {
        assert!(concurrent_set.contains(format!("H:{i:04}").as_str()));
        assert!(concurrent_set.contains(format!("G:{i:04}").as_str()));
    }

    // fd_pwrite on the SAME APPEND fd MUST write positionally at offset 0 (NOT append at EOF!).
    h.write(0x340, b"ZZZZ");
    h.write_iov(0x200, &[(0x340, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_pwrite",
            &[
                Value::I32(fd as i32),
                Value::I32(0x200),
                Value::I32(1),
                Value::I64(0),
                Value::I32(0x280),
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(h.read_u32(0x280), 4);

    let after_pwrite = fs::read_to_string(&log_path).unwrap();
    assert_eq!(
        after_pwrite.len(),
        expected_len,
        "fd_pwrite at offset 0 must overwrite in place rather than appending at EOF"
    );
    assert!(after_pwrite.starts_with("ZZZZ\nHOST0\nGUEST0\n"));

    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(fd as i32)]),
        Errno::Success.raw()
    );

    // Also verify dynamic APPEND enabled via fd_fdstat_set_flags preserves host writes & pwrite.
    let dyn_path = dir.path().join("dynamic.log");
    let (e_dyn, dyn_fd) = h.path_open(
        3,
        0,
        "dynamic.log",
        oflags::CREAT | oflags::TRUNC,
        rw_rights,
        0,
        0,
    );
    assert_eq!(e_dyn, Errno::Success.raw());
    h.write(0x100, b"INIT");
    h.write_iov(0x200, &[(0x100, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(dyn_fd as i32),
                Value::I32(0x200),
                Value::I32(1),
                Value::I32(0x280),
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_fdstat_set_flags",
            &[
                Value::I32(dyn_fd as i32),
                Value::I32(fdflags::APPEND as i32)
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(
        h.call_errno(
            "fd_seek",
            &[
                Value::I32(dyn_fd as i32),
                Value::I64(0),
                Value::I32(whence::SET as i32),
                Value::I32(0x290),
            ],
        ),
        Errno::Success.raw()
    );
    {
        let mut host = OpenOptions::new().append(true).open(&dyn_path).unwrap();
        host.write_all(b"|HOST|").unwrap();
    }
    h.write(0x100, b"GUEST");
    h.write_iov(0x200, &[(0x100, 5)]);
    assert_eq!(
        h.call_errno(
            "fd_write",
            &[
                Value::I32(dyn_fd as i32),
                Value::I32(0x200),
                Value::I32(1),
                Value::I32(0x280),
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(fs::read_to_string(&dyn_path).unwrap(), "INIT|HOST|GUEST");

    h.write(0x100, b"XXXX");
    h.write_iov(0x200, &[(0x100, 4)]);
    assert_eq!(
        h.call_errno(
            "fd_pwrite",
            &[
                Value::I32(dyn_fd as i32),
                Value::I32(0x200),
                Value::I32(1),
                Value::I64(0),
                Value::I32(0x280),
            ],
        ),
        Errno::Success.raw()
    );
    assert_eq!(fs::read_to_string(&dyn_path).unwrap(), "XXXX|HOST|GUEST");
    assert_eq!(
        h.call_errno("fd_close", &[Value::I32(dyn_fd as i32)]),
        Errno::Success.raw()
    );

    drop(h);
}

#[test]
fn poll_oneoff_inherit_stdin_reports_nosys_while_pipe_and_null_stay_exact() {
    // 1. Inherited stdin MUST NOT fabricate 1 readable byte; report event.error = ENOSYS.
    {
        let ctx = WasiCtxBuilder::new().inherit_stdin().build();
        let mut h = Harness::new(ctx);

        let mut subs = [0u8; 96];
        // sub 0: FD_READ on inherited stdin (fd 0)
        subs[0..8].copy_from_slice(&0xdead_beef_u64.to_le_bytes());
        subs[8] = poll::EVENTTYPE_FD_READ;
        subs[16..20].copy_from_slice(&0u32.to_le_bytes());
        // sub 1: FD_WRITE on capturing stdout (fd 1)
        subs[48..56].copy_from_slice(&0xcafe_babe_u64.to_le_bytes());
        subs[56] = poll::EVENTTYPE_FD_WRITE;
        subs[64..68].copy_from_slice(&1u32.to_le_bytes());
        h.write(0x100, &subs);

        assert_eq!(
            h.call_errno(
                "poll_oneoff",
                &[
                    Value::I32(0x100),
                    Value::I32(0x200),
                    Value::I32(2),
                    Value::I32(0x300),
                ],
            ),
            Errno::Success.raw()
        );
        assert_eq!(h.read_u32(0x300), 2);

        // Event 0: inherited stdin -> error == ENOSYS, nbytes == 0, flags == 0
        assert_eq!(h.read_u64(0x200), 0xdead_beef);
        assert_eq!(
            u16::from_le_bytes(h.read(0x208, 2).try_into().unwrap()),
            Errno::NoSys.raw()
        );
        assert_eq!(h.read(0x20a, 1)[0], poll::EVENTTYPE_FD_READ);
        assert_eq!(h.read_u64(0x200 + 16), 0);
        assert_eq!(
            u16::from_le_bytes(h.read(0x200 + 24, 2).try_into().unwrap()),
            0
        );

        // Event 1: stdout write remains ready.
        assert_eq!(h.read_u64(0x220), 0xcafe_babe);
        assert_eq!(
            u16::from_le_bytes(h.read(0x228, 2).try_into().unwrap()),
            Errno::Success.raw()
        );
        assert!(h.read_u64(0x220 + 16) > 0);
    }

    // 2. MemoryPipe stdin still reports exact available bytes.
    {
        let pipe = MemoryPipe::from_bytes(b"hello!");
        let ctx = WasiCtxBuilder::new().stdin_pipe(pipe).build();
        let mut h = Harness::new(ctx);

        let mut sub = [0u8; 48];
        sub[0..8].copy_from_slice(&42u64.to_le_bytes());
        sub[8] = poll::EVENTTYPE_FD_READ;
        sub[16..20].copy_from_slice(&0u32.to_le_bytes());
        h.write(0x100, &sub);

        assert_eq!(
            h.call_errno(
                "poll_oneoff",
                &[
                    Value::I32(0x100),
                    Value::I32(0x200),
                    Value::I32(1),
                    Value::I32(0x300),
                ],
            ),
            Errno::Success.raw()
        );
        assert_eq!(h.read_u32(0x300), 1);
        assert_eq!(h.read_u64(0x200), 42);
        assert_eq!(
            u16::from_le_bytes(h.read(0x208, 2).try_into().unwrap()),
            Errno::Success.raw()
        );
        assert_eq!(h.read_u64(0x200 + 16), 6);
        assert_eq!(
            u16::from_le_bytes(h.read(0x200 + 24, 2).try_into().unwrap()),
            0
        );
    }

    // 3. Null stdin reports immediate EOF / HANGUP with 0 bytes.
    {
        let ctx = WasiCtxBuilder::new().null_stdin().build();
        let mut h = Harness::new(ctx);

        let mut sub = [0u8; 48];
        sub[0..8].copy_from_slice(&99u64.to_le_bytes());
        sub[8] = poll::EVENTTYPE_FD_READ;
        sub[16..20].copy_from_slice(&0u32.to_le_bytes());
        h.write(0x100, &sub);

        assert_eq!(
            h.call_errno(
                "poll_oneoff",
                &[
                    Value::I32(0x100),
                    Value::I32(0x200),
                    Value::I32(1),
                    Value::I32(0x300),
                ],
            ),
            Errno::Success.raw()
        );
        assert_eq!(h.read_u32(0x300), 1);
        assert_eq!(h.read_u64(0x200), 99);
        assert_eq!(
            u16::from_le_bytes(h.read(0x208, 2).try_into().unwrap()),
            Errno::Success.raw()
        );
        assert_eq!(h.read_u64(0x200 + 16), 0);
        assert_eq!(
            u16::from_le_bytes(h.read(0x200 + 24, 2).try_into().unwrap()),
            poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
        );
    }
}
