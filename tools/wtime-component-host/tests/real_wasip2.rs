#![forbid(unsafe_code)]
//! Real `rustc --target wasm32-wasip2` end-to-end compatibility tests, Component Model SemVer
//! `0.2.x` interface resolution tests, and [`NativeComponentInstancePre`] tests.
//!
//! Tests that compile real Rust programs with `rustc --target wasm32-wasip2 -O` check target
//! availability dynamically and skip cleanly on hosts where `wasm32-wasip2` is not installed
//! unless `WTIME_REQUIRE_WASIP2_TESTS=1` is set in the environment (in which case a missing
//! target fails loudly). SemVer and `NativeComponentInstancePre` tests run unconditionally on
//! every platform.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::instance::NativeComponentInstancePre;
use wtime_component_host::linker::semver_interfaces_compatible;
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentErrorKind,
    ComponentFuncType, ComponentVal, DirPerms, FilePerms, NativeComponent, NativeComponentLinker,
    ValType, WASI_CLI_RUN, WasiHostCtx, WasiHostCtxBuilder, WasiNetPolicy, WasiP2Config,
    add_wasi_p2_with_config_async_to_linker, add_wasi_p2_with_config_to_linker,
    component_error_kind, run_wasi_p2_command, run_wasi_p2_command_async,
};

// =============================================================================
// Temporary Directory & Real `rustc --target wasm32-wasip2` Compilation Helpers
// =============================================================================

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wtime_real_wasip2_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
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

fn require_wasip2_env() -> bool {
    std::env::var("WTIME_REQUIRE_WASIP2_TESTS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn probe_wasip2_toolchain() -> std::result::Result<(), String> {
    static PROBE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            let tmp = TempDir::new("probe");
            let src = tmp.path().join("probe.rs");
            let out = tmp.path().join("probe.wasm");
            fs::write(&src, "fn main() {}\n")
                .map_err(|e| format!("failed to write rustc probe source: {e}"))?;
            let output = Command::new("rustc")
                .arg("--edition=2024")
                .arg("--target")
                .arg("wasm32-wasip2")
                .arg("-O")
                .arg(&src)
                .arg("-o")
                .arg(&out)
                .output()
                .map_err(|e| format!("failed to invoke rustc: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "rustc --target wasm32-wasip2 probe failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let bytes =
                fs::read(&out).map_err(|e| format!("failed to read probe wasm output: {e}"))?;
            if !bytes.starts_with(&COMPONENT_HEADER) {
                return Err(
                    "rustc --target wasm32-wasip2 did not emit a Component Model binary".to_owned(),
                );
            }
            Ok(())
        })
        .clone()
}

/// Returns `true` if `rustc --target wasm32-wasip2` is available. When unavailable, skips cleanly
/// unless `WTIME_REQUIRE_WASIP2_TESTS=1` is set (in which case it panics).
fn ensure_wasip2_available() -> bool {
    match probe_wasip2_toolchain() {
        Ok(()) => true,
        Err(reason) => {
            if require_wasip2_env() {
                panic!("WTIME_REQUIRE_WASIP2_TESTS=1 is set, but wasm32-wasip2 failed: {reason}");
            }
            eprintln!("skipping real wasm32-wasip2 test (target unavailable): {reason}");
            false
        }
    }
}

fn compile_wasip2_program(name: &str, source: &str) -> Vec<u8> {
    let tmp = TempDir::new(name);
    let src = tmp.path().join(format!("{name}.rs"));
    let out = tmp.path().join(format!("{name}.wasm"));
    fs::write(&src, source).expect("write guest rust source");
    let output = Command::new("rustc")
        .arg("--edition=2024")
        .arg("--target")
        .arg("wasm32-wasip2")
        .arg("-O")
        .arg(&src)
        .arg("-o")
        .arg(&out)
        .output()
        .expect("invoke rustc --target wasm32-wasip2");
    assert!(
        output.status.success(),
        "rustc failed compiling {name}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = fs::read(&out).expect("read compiled wasm32-wasip2 component");
    assert!(
        bytes.starts_with(&COMPONENT_HEADER),
        "{name} must compile to a WebAssembly Component Model binary"
    );
    bytes
}

fn full_stdlib_guest_wasm() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        compile_wasip2_program(
            "stdlib_cli",
            r#"
use std::collections::HashMap;
use std::fs::{self, FileTimes, OpenOptions};
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[link(wasm_import_module = "wasi:cli/exit@0.2.12")]
unsafe extern "C" {
    #[link_name = "exit-with-code"]
    fn wasi_exit_with_code(code: u8) -> !;
}

#[link(wasm_import_module = "wasi:random/random@0.2.12")]
unsafe extern "C" {
    #[link_name = "get-random-u64"]
    fn wasi_random_u64() -> u64;
}

unsafe extern "C" {
    fn getentropy(buf: *mut u8, buflen: usize) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert!(args.len() >= 3, "expected at least 3 args, got {args:?}");
    let mode = args[1].as_str();
    let tag = args[2].as_str();

    if mode == "exit0" {
        println!("EXITING_WITH_0:{tag}");
        let _ = std::io::stdout().flush();
        std::process::exit(0);
    }
    if mode == "exit42" {
        println!("EXITING_WITH_42:{tag}");
        let _ = std::io::stdout().flush();
        unsafe { wasi_exit_with_code(42) };
    }
    if mode == "exit1" {
        eprintln!("EXITING_WITH_1:{tag}");
        let _ = std::io::stderr().flush();
        std::process::exit(1);
    }

    // 1. Env & CWD & Terminal checks
    assert_eq!(
        std::env::var("WTIME_TEST_ENV").expect("WTIME_TEST_ENV missing"),
        "v0.6.0=real"
    );
    let _cwd = std::env::current_dir().expect("current_dir");
    let _ = (
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
    );

    // 2. Stdin / Stdout / Stderr (including >4 KiB write)
    let mut stdin_text = String::new();
    std::io::stdin()
        .read_to_string(&mut stdin_text)
        .expect("read stdin");
    assert_eq!(stdin_text.trim(), "hello-from-host-stdin");
    println!("STDIN_ECHO:{}", stdin_text.trim());
    let big_out = "A".repeat(6000);
    println!("BIG_OUT_LEN:{}", big_out.len());
    eprintln!("STDERR_TAG:{tag}");

    // 3. Random: HashMap (wasi:random/insecure-seed) + wasi:random/random
    let mut map = HashMap::new();
    for i in 0..64u32 {
        map.insert(format!("k{i}"), i * 7);
    }
    assert_eq!(map.get("k19"), Some(&133));
    let r1 = unsafe { wasi_random_u64() };
    let r2 = unsafe { wasi_random_u64() };
    assert_ne!(r1, r2, "random u64 calls should differ");
    let mut entropy = [0u8; 32];
    assert_eq!(unsafe { getentropy(entropy.as_mut_ptr(), entropy.len()) }, 0);
    assert!(entropy.iter().any(|&b| b != 0), "getentropy returned all zeroes");

    // 4. Clocks & monotonic sleep
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("SystemTime::now");
    assert!(wall.as_secs() > 1_600_000_000, "unexpected wall time: {wall:?}");
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_millis(8));
    let elapsed = t0.elapsed();
    assert!(elapsed >= Duration::from_millis(4), "sleep too short: {elapsed:?}");

    // 5. Sandboxed filesystem CRUD, append, seek, large I/O, dir walk, metadata, rename, remove
    let work_file = format!("/work/{tag}.txt");
    fs::write(&work_file, "line1\n").expect("fs::write");
    assert_eq!(fs::read_to_string(&work_file).expect("read_to_string"), "line1\n");

    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(&work_file)
            .expect("open append");
        f.write_all(b"line2\n").expect("append write_all");
        f.flush().expect("append flush");
        f.sync_data().expect("sync_data");
        f.sync_all().expect("sync_all");
    }
    assert_eq!(
        fs::read_to_string(&work_file).expect("read after append"),
        "line1\nline2\n"
    );

    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&work_file)
            .expect("open rw");
        f.seek(SeekFrom::Start(6)).expect("seek");
        let mut slice = [0u8; 5];
        f.read_exact(&mut slice).expect("read_exact");
        assert_eq!(&slice, b"line2");
        let times = FileTimes::new()
            .set_accessed(SystemTime::now())
            .set_modified(SystemTime::now());
        f.set_times(times).expect("set_times");
        f.set_len(5).expect("set_len");
    }
    assert_eq!(fs::read_to_string(&work_file).expect("read truncated"), "line1");

    // Multi-chunk (>64 KiB) file roundtrip
    let big_file = format!("/work/{tag}_big.bin");
    let big_bytes: Vec<u8> = (0..80_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&big_file, &big_bytes).expect("write big file");
    assert_eq!(fs::read(&big_file).expect("read big file"), big_bytes);
    fs::remove_file(&big_file).expect("remove big file");

    // Nested directory CRUD, copy, read_dir, metadata, rename, remove
    let nested = format!("/work/{tag}_dir/sub");
    fs::create_dir_all(&nested).expect("create_dir_all");
    let item_a = format!("{nested}/a.txt");
    let item_b = format!("{nested}/b.txt");
    let item_c = format!("{nested}/c.txt");
    fs::write(&item_a, "payload-a").expect("write item_a");
    fs::copy(&item_a, &item_b).expect("copy item_a -> item_b");
    let meta = fs::metadata(&item_b).expect("metadata");
    assert!(meta.is_file());
    assert_eq!(meta.len(), 9);
    assert!(meta.modified().is_ok());

    let mut names: Vec<String> = fs::read_dir(&nested)
        .expect("read_dir")
        .map(|e| e.expect("dir entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["a.txt", "b.txt"]);

    fs::rename(&item_b, &item_c).expect("rename");
    assert!(fs::metadata(&item_b).is_err());
    assert_eq!(fs::read_to_string(&item_c).expect("read moved"), "payload-a");

    fs::remove_file(&item_a).expect("remove a");
    fs::remove_file(&item_c).expect("remove c");
    fs::remove_dir(&nested).expect("remove sub");
    fs::remove_dir(format!("/work/{tag}_dir")).expect("remove parent dir");
    fs::remove_file(&work_file).expect("remove work_file");

    // Read-only mount check
    assert_eq!(fs::read_to_string("/ro/note.txt").expect("read /ro/note.txt"), "read-only-ok");
    assert!(
        fs::write("/ro/blocked.txt", "nope").is_err(),
        "writing into read-only mount must fail"
    );

    // Sandbox confinement checks
    assert!(
        fs::read_to_string("/work/../outside.txt").is_err(),
        "parent traversal must be rejected"
    );
    assert!(
        fs::read_to_string("/etc/hosts").is_err(),
        "unmounted host path must be rejected"
    );
    if args.get(3).map(String::as_str) == Some("check-symlink") {
        assert!(
            fs::read_to_string("/work/escape_link").is_err(),
            "escaping symlink must be rejected"
        );
        assert_eq!(
            fs::read_link("/work/good_link").expect("read_link").to_str().unwrap(),
            "inside_target.txt"
        );
        assert_eq!(
            fs::read_to_string("/work/good_link").expect("read in-sandbox symlink"),
            "inside-ok"
        );
    }

    println!("FULL_STDLIB_OK:{tag}");
}
"#,
        )
    })
}

fn net_guest_wasm() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        compile_wasip2_program(
            "net_client",
            r#"
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("deny");

    match mode {
        "deny" => {
            let e1 = TcpListener::bind("127.0.0.1:0").expect_err("bind must be denied");
            assert_eq!(e1.kind(), io::ErrorKind::PermissionDenied, "bind err: {e1:?}");
            let e2 = TcpStream::connect("127.0.0.1:9").expect_err("connect must be denied");
            assert_eq!(e2.kind(), io::ErrorKind::PermissionDenied, "connect err: {e2:?}");
            let e3 = UdpSocket::bind("127.0.0.1:0").expect_err("udp bind must be denied");
            assert_eq!(e3.kind(), io::ErrorKind::PermissionDenied, "udp err: {e3:?}");
            println!("DENY_VERIFIED");
        }
        "echo" => {
            let addr = args.get(2).expect("missing host:port arg");
            let payload = args.get(3).expect("missing payload arg");
            let mut stream = TcpStream::connect(addr.as_str()).expect("TcpStream::connect");
            let _local = stream.local_addr().expect("local_addr");
            let _peer = stream.peer_addr().expect("peer_addr");
            stream.write_all(payload.as_bytes()).expect("write_all");
            stream.flush().expect("flush");
            stream.shutdown(Shutdown::Write).expect("shutdown write");
            let mut reply = String::new();
            stream.read_to_string(&mut reply).expect("read_to_string");
            assert_eq!(reply, format!("echo:{payload}"));
            println!("ECHO_OK:{reply}");
        }
        "udp-and-listener" => {
            // 1. UDP loopback roundtrip
            let u1 = UdpSocket::bind("127.0.0.1:0").expect("udp bind 1");
            let u2 = UdpSocket::bind("127.0.0.1:0").expect("udp bind 2");
            let a1 = u1.local_addr().expect("u1 local_addr");
            let a2 = u2.local_addr().expect("u2 local_addr");
            assert_eq!(u1.send_to(b"udp-ping", a2).expect("udp send_to"), 8);
            let mut buf = [0u8; 64];
            let (n, from) = u2.recv_from(&mut buf).expect("udp recv_from");
            assert_eq!(&buf[..n], b"udp-ping");
            assert_eq!(from, a1);

            // 2. DNS localhost resolution
            let resolved: Vec<_> = ("localhost", 8080)
                .to_socket_addrs()
                .expect("to_socket_addrs")
                .collect();
            assert!(!resolved.is_empty(), "localhost must resolve");

            // 3. TcpListener bind + accept + read timeout
            let listener = TcpListener::bind("127.0.0.1:0").expect("tcp bind");
            let laddr = listener.local_addr().expect("listener local_addr");
            let mut client = TcpStream::connect(laddr).expect("tcp connect");
            let (mut server, peer) = listener.accept().expect("tcp accept");
            assert_eq!(peer, client.local_addr().expect("client local_addr"));
            client.write_all(b"loop").expect("client write");
            client.flush().expect("client flush");
            client.shutdown(Shutdown::Write).expect("client shutdown");
            let mut msg = String::new();
            server.read_to_string(&mut msg).expect("server read");
            assert_eq!(msg, "loop");

            // Read timeout exercises multi-pollable poll([tcp, monotonic-clock])
            client
                .set_read_timeout(Some(Duration::from_millis(25)))
                .expect("set_read_timeout");
            let t0 = Instant::now();
            let mut rbuf = [0u8; 8];
            let err = client.read(&mut rbuf).expect_err("expected read timeout");
            assert!(
                matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut),
                "unexpected read timeout error: {err:?}"
            );
            assert!(t0.elapsed() >= Duration::from_millis(15));
            println!("UDP_LISTENER_OK");
        }
        other => panic!("unknown mode {other}"),
    }
}
"#,
        )
    })
}

fn prepare_sandbox_dirs(base: &Path) -> (PathBuf, PathBuf, bool) {
    let work = base.join("work");
    let ro = base.join("ro");
    fs::create_dir_all(&work).expect("create work dir");
    fs::create_dir_all(&ro).expect("create ro dir");
    fs::write(base.join("outside.txt"), "host-secret").expect("write outside.txt");
    fs::write(ro.join("note.txt"), "read-only-ok").expect("write ro note");
    fs::write(work.join("inside_target.txt"), "inside-ok").expect("write inside_target");

    #[cfg(unix)]
    let has_symlinks = {
        std::os::unix::fs::symlink("../outside.txt", work.join("escape_link"))
            .expect("create escape_link");
        std::os::unix::fs::symlink("inside_target.txt", work.join("good_link"))
            .expect("create good_link");
        true
    };
    #[cfg(not(unix))]
    let has_symlinks = false;

    (work, ro, has_symlinks)
}

// =============================================================================
// 1. Real `rustc --target wasm32-wasip2 -O` Full Stdlib CLI App in Host Runtime
// =============================================================================

#[test]
fn real_wasip2_full_stdlib_cli_in_host() {
    if !ensure_wasip2_available() {
        return;
    }

    let tmp = TempDir::new("host_cli");
    let (work, ro, has_symlinks) = prepare_sandbox_dirs(tmp.path());

    let engine = Engine::new(&Config::new()).expect("create Engine");
    let component =
        NativeComponent::from_binary(&engine, full_stdlib_guest_wasm()).expect("compile component");
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_to_linker(&mut linker, WasiP2Config::default(), |ctx| ctx)
        .expect("register WASI P2");

    // Pre-validate & snapshot once via NativeComponentInstancePre and reuse across 3 runs.
    let pre = linker
        .instantiate_pre(&component)
        .expect("instantiate_pre real wasm32-wasip2 component");

    // Run 1: full stdlib CRUD, stdio, clocks, random, confinement -> exit code 0
    {
        let mut builder = WasiHostCtxBuilder::new();
        builder
            .arg("stdlib_cli.wasm")
            .arg("full")
            .arg("run1")
            .env("WTIME_TEST_ENV", "v0.6.0=real")
            .stdin_bytes("hello-from-host-stdin\n");
        if has_symlinks {
            builder.arg("check-symlink");
        }
        builder
            .preopened_dir(&work, "/work", DirPerms::all(), FilePerms::all())
            .expect("preopen /work");
        builder
            .preopened_dir(&ro, "/ro", DirPerms::READ, FilePerms::READ)
            .expect("preopen /ro");
        let mut store = Store::new(&engine, builder.build());
        let instance = pre.instantiate(&mut store).expect("instantiate run 1");
        let code = run_wasi_p2_command(&mut store, &instance, |ctx| ctx).expect("run 1 command");
        assert_eq!(code, 0);
        let stdout = store.data().stdout_string();
        let stderr = store.data().stderr_string();
        assert!(
            stdout.contains("STDIN_ECHO:hello-from-host-stdin"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("BIG_OUT_LEN:6000"), "stdout: {stdout}");
        assert!(stdout.contains("FULL_STDLIB_OK:run1"), "stdout: {stdout}");
        assert!(stderr.contains("STDERR_TAG:run1"), "stderr: {stderr}");
    }

    // Run 2: wasi:cli/exit@0.2.12::exit-with-code(42) -> exact exit code 42
    {
        let mut builder = WasiHostCtxBuilder::new();
        builder.arg("stdlib_cli.wasm").arg("exit42").arg("run2");
        let mut store = Store::new(&engine, builder.build());
        let instance = pre.instantiate(&mut store).expect("instantiate run 2");
        let code = run_wasi_p2_command(&mut store, &instance, |ctx| ctx).expect("run 2 command");
        assert_eq!(code, 42);
        assert!(
            store
                .data()
                .stdout_string()
                .contains("EXITING_WITH_42:run2"),
            "stdout: {}",
            store.data().stdout_string()
        );
    }

    // Run 3: std::process::exit(0) -> exit code 0
    {
        let mut builder = WasiHostCtxBuilder::new();
        builder.arg("stdlib_cli.wasm").arg("exit0").arg("run3");
        let mut store = Store::new(&engine, builder.build());
        let instance = pre.instantiate(&mut store).expect("instantiate run 3");
        let code = run_wasi_p2_command(&mut store, &instance, |ctx| ctx).expect("run 3 command");
        assert_eq!(code, 0);
        assert!(
            store.data().stdout_string().contains("EXITING_WITH_0:run3"),
            "stdout: {}",
            store.data().stdout_string()
        );
    }

    // Run 4: std::process::exit(1) -> exit code 1
    {
        let mut builder = WasiHostCtxBuilder::new();
        builder.arg("stdlib_cli.wasm").arg("exit1").arg("run4");
        let mut store = Store::new(&engine, builder.build());
        let instance = pre.instantiate(&mut store).expect("instantiate run 4");
        let code = run_wasi_p2_command(&mut store, &instance, |ctx| ctx).expect("run 4 command");
        assert_eq!(code, 1);
        assert!(
            store.data().stderr_string().contains("EXITING_WITH_1:run4"),
            "stderr: {}",
            store.data().stderr_string()
        );
    }
}

// =============================================================================
// 2. Real `rustc --target wasm32-wasip2 -O` Executed End-to-End via `wtime-run`
// =============================================================================

#[test]
fn real_wasip2_cli_via_wtime_run_binary() {
    if !ensure_wasip2_available() {
        return;
    }

    let tmp = TempDir::new("wtime_run_cli");
    let (work, ro, has_symlinks) = prepare_sandbox_dirs(tmp.path());
    let wasm_path = tmp.path().join("stdlib_cli.wasm");
    fs::write(&wasm_path, full_stdlib_guest_wasm()).expect("write stdlib_cli.wasm");

    let wtime_run = env!("CARGO_BIN_EXE_wtime-run");

    // 2a. Full stdlib run via wtime-run CLI -> exit code 0
    {
        let mut cmd = Command::new(wtime_run);
        cmd.arg("--dir")
            .arg(format!("{}::/work", work.display()))
            .arg("--ro-dir")
            .arg(format!("{}::/ro", ro.display()))
            .arg("--env")
            .arg("WTIME_TEST_ENV=v0.6.0=real")
            .arg(&wasm_path)
            .arg("--")
            .arg("full")
            .arg("cli");
        if has_symlinks {
            cmd.arg("check-symlink");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("spawn wtime-run");
        {
            let mut stdin = child.stdin.take().expect("take child stdin");
            stdin
                .write_all(b"hello-from-host-stdin\n")
                .expect("write child stdin");
        }
        let output = child.wait_with_output().expect("wait wtime-run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "wtime-run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("STDIN_ECHO:hello-from-host-stdin"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("FULL_STDLIB_OK:cli"), "stdout: {stdout}");
        assert!(stderr.contains("STDERR_TAG:cli"), "stderr: {stderr}");
    }

    // 2b. `exit-with-code(42)` via wtime-run CLI -> OS exit code 42
    {
        let output = Command::new(wtime_run)
            .arg(&wasm_path)
            .arg("--")
            .arg("exit42")
            .arg("cli42")
            .output()
            .expect("run wtime-run exit42");
        assert_eq!(
            output.status.code(),
            Some(42),
            "expected exit code 42, stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("EXITING_WITH_42:cli42"));
    }

    // 2c. Default-deny networking via wtime-run (without --allow-loopback / --allow-net)
    {
        let net_wasm_path = tmp.path().join("net_client.wasm");
        fs::write(&net_wasm_path, net_guest_wasm()).expect("write net_client.wasm");
        let output = Command::new(wtime_run)
            .arg(&net_wasm_path)
            .arg("--")
            .arg("deny")
            .output()
            .expect("run wtime-run deny");
        assert_eq!(
            output.status.code(),
            Some(0),
            "default-deny check failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("DENY_VERIFIED"));
    }
}

// =============================================================================
// 3. Real `rustc --target wasm32-wasip2 -O` TCP/UDP Sync & Concurrent Async
//    on `AsyncComponentRuntime` (`OsReactor`) via `NativeComponentInstancePre`
// =============================================================================

fn spawn_delayed_tcp_echo_server(
    expected_clients: usize,
    reply_delay: Duration,
) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind host echo server");
    let addr = listener.local_addr().expect("host echo server local_addr");
    let handle = thread::spawn(move || {
        let mut workers = Vec::with_capacity(expected_clients);
        for _ in 0..expected_clients {
            let (mut sock, _) = listener.accept().expect("accept echo client");
            workers.push(thread::spawn(move || {
                let mut req = Vec::new();
                sock.read_to_end(&mut req).expect("read client payload");
                if !reply_delay.is_zero() {
                    thread::sleep(reply_delay);
                }
                let mut resp = b"echo:".to_vec();
                resp.extend_from_slice(&req);
                sock.write_all(&resp).expect("write echo reply");
                let _ = sock.flush();
            }));
        }
        for w in workers {
            w.join().expect("echo worker join");
        }
    });
    (addr, handle)
}

#[test]
fn real_wasip2_tcp_udp_sync_and_concurrent_async_via_instance_pre() {
    if !ensure_wasip2_available() {
        return;
    }

    let engine = Engine::new(&Config::new()).expect("create Engine");
    let component =
        NativeComponent::from_binary(&engine, net_guest_wasm()).expect("compile net component");

    // 3a. Default-deny policy check via NativeComponentInstancePre
    {
        let mut deny_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        add_wasi_p2_with_config_to_linker(&mut deny_linker, WasiP2Config::default(), |ctx| ctx)
            .expect("register default-deny WASI P2");
        let deny_pre = deny_linker
            .instantiate_pre(&component)
            .expect("instantiate_pre deny");
        let mut builder = WasiHostCtxBuilder::new();
        builder.arg("net.wasm").arg("deny");
        let mut store = Store::new(&engine, builder.build());
        let inst = deny_pre.instantiate(&mut store).expect("instantiate deny");
        let code = run_wasi_p2_command(&mut store, &inst, |ctx| ctx).expect("run deny");
        assert_eq!(code, 0);
        assert!(store.data().stdout_string().contains("DENY_VERIFIED"));
    }

    // 3b. Synchronous TCP echo + UDP + DNS + TcpListener + read timeout via NativeComponentInstancePre
    let mut sync_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_to_linker(
        &mut sync_linker,
        WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly),
        |ctx| ctx,
    )
    .expect("register loopback sync WASI P2");
    let sync_pre = sync_linker
        .instantiate_pre(&component)
        .expect("instantiate_pre sync");

    {
        let (addr, server) = spawn_delayed_tcp_echo_server(1, Duration::ZERO);
        let mut builder = WasiHostCtxBuilder::new();
        builder
            .arg("net.wasm")
            .arg("echo")
            .arg(addr.to_string())
            .arg("sync-hello");
        let mut store = Store::new(&engine, builder.build());
        let inst = sync_pre.instantiate(&mut store).expect("instantiate sync");
        let code = run_wasi_p2_command(&mut store, &inst, |ctx| ctx).expect("run sync echo");
        assert_eq!(code, 0);
        assert!(
            store
                .data()
                .stdout_string()
                .contains("ECHO_OK:echo:sync-hello"),
            "stdout: {}",
            store.data().stdout_string()
        );
        server.join().expect("join sync server");
    }

    {
        let mut builder = WasiHostCtxBuilder::new();
        builder.arg("net.wasm").arg("udp-and-listener");
        let mut store = Store::new(&engine, builder.build());
        let inst = sync_pre
            .instantiate(&mut store)
            .expect("instantiate udp/listener");
        let code = run_wasi_p2_command(&mut store, &inst, |ctx| ctx).expect("run udp/listener");
        assert_eq!(code, 0);
        assert!(store.data().stdout_string().contains("UDP_LISTENER_OK"));
    }

    // 3c. Verify `NativeComponentInstancePre` is Send + Sync across OS worker threads.
    {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NativeComponentInstancePre<WasiHostCtx>>();

        let (addr, server) = spawn_delayed_tcp_echo_server(2, Duration::ZERO);
        let addr_str = addr.to_string();
        thread::scope(|s| {
            for idx in 0..2 {
                let worker_pre = sync_pre.clone();
                let target = addr_str.clone();
                s.spawn(move || {
                    let payload = format!("thread-{idx}");
                    let mut builder = WasiHostCtxBuilder::new();
                    builder
                        .arg("net.wasm")
                        .arg("echo")
                        .arg(&target)
                        .arg(&payload);
                    let mut store = Store::new(worker_pre.engine(), builder.build());
                    let inst = worker_pre
                        .instantiate(&mut store)
                        .expect("thread instantiate");
                    let code =
                        run_wasi_p2_command(&mut store, &inst, |ctx| ctx).expect("thread echo");
                    assert_eq!(code, 0);
                    assert!(
                        store
                            .data()
                            .stdout_string()
                            .contains(&format!("ECHO_OK:echo:{payload}"))
                    );
                });
            }
        });
        server.join().expect("join threaded echo server");
    }

    // 3d. Concurrent cooperative async execution of 4 real `wasm32-wasip2` TCP clients on a
    //     single-threaded `AsyncComponentRuntime` (`OsReactor`) via `NativeComponentInstancePre`!
    {
        let mut async_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        add_wasi_p2_with_config_async_to_linker(
            &mut async_linker,
            WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_async_io(true),
            |ctx| ctx,
        )
        .expect("register async loopback WASI P2");
        let async_pre = async_linker
            .instantiate_pre(&component)
            .expect("instantiate_pre async");

        let client_count = 4usize;
        let delay = Duration::from_millis(80);
        let (addr, server) = spawn_delayed_tcp_echo_server(client_count, delay);
        let addr_str = addr.to_string();

        let mut stores = Vec::with_capacity(client_count);
        let mut instances = Vec::with_capacity(client_count);
        for idx in 0..client_count {
            let mut builder = WasiHostCtxBuilder::new();
            builder
                .arg("net.wasm")
                .arg("echo")
                .arg(&addr_str)
                .arg(format!("async-client-{idx}"));
            let mut store = Store::new(&engine, builder.build());
            let inst = async_pre
                .clone()
                .instantiate(&mut store)
                .expect("async instantiate");
            stores.push(store);
            instances.push(inst);
        }

        let rt = AsyncComponentRuntime::new();
        let started = Instant::now();
        let outcomes: Vec<wtime_aot_host::Result<i32>> = rt.run_concurrent(
            stores
                .iter_mut()
                .zip(instances.iter())
                .map(|(store, inst)| {
                    Box::pin(run_wasi_p2_command_async(store, inst, |ctx| ctx))
                        as std::pin::Pin<
                            Box<dyn std::future::Future<Output = wtime_aot_host::Result<i32>> + '_>,
                        >
                })
                .collect(),
        );
        let elapsed = started.elapsed();

        for (idx, outcome) in outcomes.into_iter().enumerate() {
            let code = outcome.expect("async tcp client command");
            assert_eq!(code, 0, "async client {idx} exited with {code}");
            let stdout = stores[idx].data().stdout_string();
            assert!(
                stdout.contains(&format!("ECHO_OK:echo:async-client-{idx}")),
                "client {idx} stdout: {stdout}"
            );
        }
        server.join().expect("join async echo server");

        // 4 * 80ms = 320ms if serialized; cooperative OsReactor multiplexing overlaps all 4 waits.
        assert!(
            elapsed < Duration::from_millis(280),
            "expected cooperative overlap for 4x80ms async TCP clients, took {elapsed:?}"
        );
    }
}

// =============================================================================
// Programmatic Component Binary Builders for SemVer & InstancePre Tests
// =============================================================================

fn push_leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    push_leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

const CORE_I32: u8 = 0x7f;
const COMP_U32: u8 = 0x79;

/// Builds a component that imports interface `import_iface` with `add: func(a: u32, b: u32) -> u32`,
/// lowers it into a core module that invokes it, and exports interface `export_iface` with
/// `compute: func(a: u32, b: u32) -> u32`.
fn build_semver_bridge_component(import_iface: &str, export_iface: &str) -> Vec<u8> {
    // Core module: imports `env.add: (i32, i32) -> i32`, exports `compute: (i32, i32) -> i32`.
    let mut core = CORE_WASM_HEADER.to_vec();
    // Type section: 1 type (i32, i32) -> i32
    push_section(&mut core, 1, &[1, 0x60, 2, CORE_I32, CORE_I32, 1, CORE_I32]);
    // Import section: env.add (func, type 0)
    {
        let mut p = vec![1];
        push_str(&mut p, "env");
        push_str(&mut p, "add");
        p.push(0x00);
        push_leb_u32(&mut p, 0);
        push_section(&mut core, 2, &p);
    }
    // Function section: 1 defined func (type 0) -> func idx 1
    push_section(&mut core, 3, &[1, 0]);
    // Export section: compute -> func 1
    {
        let mut p = vec![1];
        push_str(&mut p, "compute");
        p.push(0x00);
        push_leb_u32(&mut p, 1);
        push_section(&mut core, 7, &p);
    }
    // Code section: local.get 0; local.get 1; call 0; end
    {
        let body = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0x10, 0x00, 0x0b];
        let mut p = vec![1];
        push_leb_u32(&mut p, body.len() as u32);
        p.extend_from_slice(&body);
        push_section(&mut core, 10, &p);
    }

    let mut comp = COMPONENT_HEADER.to_vec();

    // Section 7 (Type):
    // type 0: instance type { type 0 = func(a: u32, b: u32) -> u32; export "add" (func 0) }
    // type 1: func(a: u32, b: u32) -> u32
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 2);
        // type 0: InstanceType (0x42)
        p.push(0x42);
        push_leb_u32(&mut p, 2); // 2 decls
        // decl 0: Type(Func(a: u32, b: u32) -> u32)
        p.push(0x01); // InstanceTypeDecl::Type
        p.push(0x40); // Func
        push_leb_u32(&mut p, 2);
        push_str(&mut p, "a");
        p.push(COMP_U32);
        push_str(&mut p, "b");
        p.push(COMP_U32);
        p.push(0x00); // single unnamed result
        p.push(COMP_U32);
        // decl 1: Export "add" (ExternDesc::Func(0))
        p.push(0x04); // InstanceTypeDecl::Export
        p.push(0x00); // kebab extern name
        push_str(&mut p, "add");
        p.push(0x01); // ExternDesc::Func
        push_leb_u32(&mut p, 0);

        // type 1: Func(a: u32, b: u32) -> u32
        p.push(0x40);
        push_leb_u32(&mut p, 2);
        push_str(&mut p, "a");
        p.push(COMP_U32);
        push_str(&mut p, "b");
        p.push(COMP_U32);
        p.push(0x00);
        p.push(COMP_U32);

        push_section(&mut comp, 7, &p);
    }

    // Section 10 (Import): import `import_iface` : instance(type 0) -> instance idx 0
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_str(&mut p, import_iface);
        p.push(0x05); // ExternDesc::Instance
        push_leb_u32(&mut p, 0);
        push_section(&mut comp, 10, &p);
    }

    // Section 6 (Alias): alias instance 0 export "add" (Sort::Func) -> comp func 0
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01); // Sort::Func
        p.push(0x00); // Alias::InstanceExport
        push_leb_u32(&mut p, 0);
        push_str(&mut p, "add");
        push_section(&mut comp, 6, &p);
    }

    // Section 8 (Canon): lower func 0 () -> core func 0
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01); // lower
        p.push(0x00);
        push_leb_u32(&mut p, 0); // comp func 0
        push_leb_u32(&mut p, 0); // 0 options
        push_section(&mut comp, 8, &p);
    }

    // Section 1 (CoreModule): core module 0
    push_section(&mut comp, 1, &core);

    // Section 2 (CoreInstance):
    // core inst 0: FromExports { "add" => core func 0 }
    // core inst 1: Instantiate(module 0, { "env" => core inst 0 })
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 2);
        // inst 0: FromExports
        p.push(0x01);
        push_leb_u32(&mut p, 1);
        push_str(&mut p, "add");
        p.push(0x00); // CoreSort::Func
        push_leb_u32(&mut p, 0);
        // inst 1: Instantiate
        p.push(0x00);
        push_leb_u32(&mut p, 0); // core module 0
        push_leb_u32(&mut p, 1); // 1 arg
        push_str(&mut p, "env");
        p.push(0x12); // core instance arg tag
        push_leb_u32(&mut p, 0);
        push_section(&mut comp, 2, &p);
    }

    // Section 6 (Alias): alias core instance 1 export "compute" (CoreSort::Func) -> core func 1
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00); // Sort::Core
        p.push(0x00); // CoreSort::Func
        p.push(0x01); // Alias::CoreInstanceExport
        push_leb_u32(&mut p, 1);
        push_str(&mut p, "compute");
        push_section(&mut comp, 6, &p);
    }

    // Section 8 (Canon): lift core func 1 with type 1 -> comp func 1
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00); // lift
        p.push(0x00);
        push_leb_u32(&mut p, 1); // core func 1
        push_leb_u32(&mut p, 0); // 0 options
        push_leb_u32(&mut p, 1); // type 1
        push_section(&mut comp, 8, &p);
    }

    // Section 5 (Instance): instance 1 = FromExports { "compute" => func 1 }
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01); // FromExports
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_str(&mut p, "compute");
        p.push(0x01); // Sort::Func
        push_leb_u32(&mut p, 1);
        push_section(&mut comp, 5, &p);
    }

    // Section 11 (Export): export `export_iface` => instance 1
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_str(&mut p, export_iface);
        p.push(0x05); // Sort::Instance
        push_leb_u32(&mut p, 1);
        p.push(0x00); // no extern desc
        push_section(&mut comp, 11, &p);
    }

    comp
}

/// Builds a minimal WASI command component exporting `run_iface` (e.g. `wasi:cli/run@0.2.12`)
/// whose `run: func() -> result` returns `ok` (0) or `err` (1).
fn build_versioned_wasi_run_component(run_iface: &str, return_ok: bool) -> Vec<u8> {
    let mut core = CORE_WASM_HEADER.to_vec();
    push_section(&mut core, 1, &[1, 0x60, 0, 1, CORE_I32]);
    push_section(&mut core, 3, &[1, 0]);
    {
        let mut p = vec![1];
        push_str(&mut p, "run");
        p.push(0x00);
        push_leb_u32(&mut p, 0);
        push_section(&mut core, 7, &p);
    }
    {
        let ret_val = if return_ok { 0x00 } else { 0x01 };
        let body = vec![0x00, 0x41, ret_val, 0x0b];
        let mut p = vec![1];
        push_leb_u32(&mut p, body.len() as u32);
        p.extend_from_slice(&body);
        push_section(&mut core, 10, &p);
    }

    let mut comp = COMPONENT_HEADER.to_vec();
    // Type 0: result<_, _>, Type 1: func() -> type 0
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 2);
        // type 0: Result { ok: None, err: None }
        p.push(0x6a);
        p.push(0x00);
        p.push(0x00);
        // type 1: Func() -> type 0
        p.push(0x40);
        push_leb_u32(&mut p, 0);
        p.push(0x00);
        push_leb_u32(&mut p, 0);
        push_section(&mut comp, 7, &p);
    }
    push_section(&mut comp, 1, &core);
    // CoreInstance 0: Instantiate(module 0, {})
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_leb_u32(&mut p, 0);
        push_leb_u32(&mut p, 0);
        push_section(&mut comp, 2, &p);
    }
    // Alias core instance 0 export "run" -> core func 0
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        p.push(0x00);
        p.push(0x01);
        push_leb_u32(&mut p, 0);
        push_str(&mut p, "run");
        push_section(&mut comp, 6, &p);
    }
    // Canon lift core func 0 -> comp func 0 (type 1)
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        p.push(0x00);
        push_leb_u32(&mut p, 0);
        push_leb_u32(&mut p, 0);
        push_leb_u32(&mut p, 1);
        push_section(&mut comp, 8, &p);
    }
    // Instance 0: FromExports { "run" => comp func 0 }
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_str(&mut p, "run");
        p.push(0x01);
        push_leb_u32(&mut p, 0);
        push_section(&mut comp, 5, &p);
    }
    // Export `run_iface` => instance 0
    {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_str(&mut p, run_iface);
        p.push(0x05);
        push_leb_u32(&mut p, 0);
        p.push(0x00);
        push_section(&mut comp, 11, &p);
    }
    comp
}

// =============================================================================
// 4. SemVer `0.2.x` & `1.x` Resolution + Strict Rejection Tests
// =============================================================================

fn add_u32_ty() -> ComponentFuncType {
    ComponentFuncType::new(
        vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
        Some(ValType::U32),
    )
}

#[test]
fn semver_interface_resolution_and_strict_rejection() {
    // Pure compatibility helper assertions
    assert!(semver_interfaces_compatible(
        "demo:calc/ops@0.2.0",
        "demo:calc/ops@0.2.12"
    ));
    assert!(semver_interfaces_compatible(
        "demo:calc/ops@0.2.12",
        "demo:calc/ops@0.2.0"
    ));
    assert!(semver_interfaces_compatible(
        "demo:calc/ops@1.0.0",
        "demo:calc/ops@1.9.1"
    ));
    assert!(!semver_interfaces_compatible(
        "demo:calc/ops@0.2.0",
        "demo:calc/ops@0.3.0"
    ));
    assert!(!semver_interfaces_compatible(
        "demo:calc/ops@1.0.0",
        "demo:calc/ops@2.0.0"
    ));
    assert!(!semver_interfaces_compatible(
        "demo:calc/ops@0.2.0",
        "demo:calc/ops"
    ));

    let engine = Engine::new(&Config::new()).expect("engine");

    // 4a. Host registers @0.2.0 -> Component imports @0.2.12 and exports @0.2.12
    {
        let mut linker = NativeComponentLinker::<()>::new(&engine);
        linker
            .instance("demo:calc/ops@0.2.0")
            .func("add", add_u32_ty(), |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!();
                };
                Ok(Some(ComponentVal::U32(a + b)))
            })
            .expect("register add");

        let bytes = build_semver_bridge_component("demo:calc/ops@0.2.12", "demo:calc/out@0.2.12");
        let comp = NativeComponent::from_binary(&engine, &bytes).expect("compile 0.2.12 comp");
        let pre = linker
            .instantiate_pre(&comp)
            .expect("0.2.0 host must satisfy 0.2.12 import");
        let mut store = Store::new(&engine, ());
        let inst = pre.instantiate(&mut store).expect("instantiate");

        // Export lookup @0.2.0 resolves @0.2.12 export seamlessly across all instance APIs.
        assert!(inst.get_instance("demo:calc/out@0.2.0").is_ok());
        assert!(
            inst.get_interface_func("demo:calc/out@0.2.0", "compute")
                .is_ok()
        );
        let out = inst
            .call_interface(
                &mut store,
                "demo:calc/out@0.2.0",
                "compute",
                &[ComponentVal::U32(19), ComponentVal::U32(23)],
            )
            .expect("call_interface 0.2.0 -> 0.2.12");
        assert_eq!(out, Some(ComponentVal::U32(42)));

        // Incompatible export lookups MUST be rejected.
        assert!(inst.get_instance("demo:calc/out@0.3.0").is_err());
        assert!(inst.get_instance("demo:calc/out@1.0.0").is_err());
        assert!(inst.get_instance("demo:calc/out").is_err());
        assert!(
            inst.get_interface_func("demo:calc/out@0.3.0", "compute")
                .is_err()
        );

        // Incompatible imports MUST be rejected upfront by instantiate_pre and instantiate.
        for bad_imp in [
            "demo:calc/ops@0.3.0",
            "demo:calc/ops@1.0.0",
            "demo:calc/ops",
        ] {
            let bad_bytes = build_semver_bridge_component(bad_imp, "demo:calc/out@0.2.0");
            let bad_comp = NativeComponent::from_binary(&engine, &bad_bytes).expect("compile bad");
            let err = linker
                .instantiate_pre(&bad_comp)
                .expect_err(&format!("import {bad_imp} must be rejected against @0.2.0"));
            assert_eq!(component_error_kind(&err), Some(ComponentErrorKind::Link));
            assert!(linker.instantiate(&mut store, &bad_comp).is_err());
        }
    }

    // 4b. Host registers @0.2.12 -> Component imports @0.2.0 (bidirectional structural compatibility)
    //     and prefers highest compatible version when multiple are registered.
    {
        let mut linker = NativeComponentLinker::<()>::new(&engine);
        linker
            .instance("demo:calc/ops@0.2.0")
            .func("add", add_u32_ty(), |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!();
                };
                Ok(Some(ComponentVal::U32(a + b + 100)))
            })
            .expect("register 0.2.0");
        linker
            .instance("demo:calc/ops@0.2.12")
            .func("add", add_u32_ty(), |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!();
                };
                Ok(Some(ComponentVal::U32(a + b + 200)))
            })
            .expect("register 0.2.12");

        let mut store = Store::new(&engine, ());

        // Requesting exact 0.2.0 selects exact 0.2.0 (+100).
        let exact_bytes =
            build_semver_bridge_component("demo:calc/ops@0.2.0", "demo:calc/out@0.2.0");
        let exact_comp = NativeComponent::from_binary(&engine, &exact_bytes).expect("compile");
        let exact_inst = linker
            .instantiate(&mut store, &exact_comp)
            .expect("instantiate exact 0.2.0");
        assert_eq!(
            exact_inst
                .call_interface(
                    &mut store,
                    "demo:calc/out@0.2.0",
                    "compute",
                    &[ComponentVal::U32(1), ComponentVal::U32(2)],
                )
                .unwrap(),
            Some(ComponentVal::U32(103))
        );

        // Requesting non-exact 0.2.5 prefers highest compatible registered version 0.2.12 (+200).
        let fallback_bytes =
            build_semver_bridge_component("demo:calc/ops@0.2.5", "demo:calc/out@0.2.5");
        let fallback_comp =
            NativeComponent::from_binary(&engine, &fallback_bytes).expect("compile");
        let fallback_inst = linker
            .instantiate(&mut store, &fallback_comp)
            .expect("instantiate 0.2.5");
        assert_eq!(
            fallback_inst
                .call_interface(
                    &mut store,
                    "demo:calc/out@0.2.0",
                    "compute",
                    &[ComponentVal::U32(1), ComponentVal::U32(2)],
                )
                .unwrap(),
            Some(ComponentVal::U32(203))
        );
    }

    // 4c. Major >= 1: @1.0.0 matches @1.7.3, strictly rejects @2.0.0.
    {
        let mut linker = NativeComponentLinker::<()>::new(&engine);
        linker
            .instance("demo:calc/ops@1.0.0")
            .func("add", add_u32_ty(), |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!();
                };
                Ok(Some(ComponentVal::U32(a + b)))
            })
            .expect("register 1.0.0");

        let ok_bytes = build_semver_bridge_component("demo:calc/ops@1.7.3", "demo:calc/out@1.7.3");
        let ok_comp = NativeComponent::from_binary(&engine, &ok_bytes).expect("compile 1.7.3");
        let mut store = Store::new(&engine, ());
        let ok_inst = linker
            .instantiate(&mut store, &ok_comp)
            .expect("1.0.0 satisfies 1.7.3");
        assert_eq!(
            ok_inst
                .call_interface(
                    &mut store,
                    "demo:calc/out@1.0.0",
                    "compute",
                    &[ComponentVal::U32(5), ComponentVal::U32(6)],
                )
                .unwrap(),
            Some(ComponentVal::U32(11))
        );

        let bad_bytes = build_semver_bridge_component("demo:calc/ops@2.0.0", "demo:calc/out@2.0.0");
        let bad_comp = NativeComponent::from_binary(&engine, &bad_bytes).expect("compile 2.0.0");
        assert!(linker.instantiate_pre(&bad_comp).is_err());
    }

    // 4d. `run_wasi_p2_command` and `run_wasi_p2_command_async` resolve `wasi:cli/run@0.2.12`
    //     automatically via `WASI_CLI_RUN` (`0.2.0`), while rejecting `wasi:cli/run@0.3.0`.
    {
        let ok_run = NativeComponent::from_binary(
            &engine,
            &build_versioned_wasi_run_component("wasi:cli/run@0.2.12", true),
        )
        .expect("compile wasi:cli/run@0.2.12 ok");
        let err_run = NativeComponent::from_binary(
            &engine,
            &build_versioned_wasi_run_component("wasi:cli/run@0.2.12", false),
        )
        .expect("compile wasi:cli/run@0.2.12 err");
        let bad_run = NativeComponent::from_binary(
            &engine,
            &build_versioned_wasi_run_component("wasi:cli/run@0.3.0", true),
        )
        .expect("compile wasi:cli/run@0.3.0");

        let linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());

        let inst_ok = linker.instantiate(&mut store, &ok_run).expect("inst ok");
        assert_eq!(
            run_wasi_p2_command(&mut store, &inst_ok, |ctx| ctx).expect("sync run 0.2.12 ok"),
            0
        );
        let rt = AsyncComponentRuntime::new();
        assert_eq!(
            rt.block_on(run_wasi_p2_command_async(&mut store, &inst_ok, |ctx| ctx))
                .expect("async run 0.2.12 ok"),
            0
        );

        let inst_err = linker.instantiate(&mut store, &err_run).expect("inst err");
        assert_eq!(
            run_wasi_p2_command(&mut store, &inst_err, |ctx| ctx).expect("sync run 0.2.12 err"),
            1
        );

        let inst_bad = linker
            .instantiate(&mut store, &bad_run)
            .expect("inst 0.3.0");
        assert!(inst_bad.get_instance(WASI_CLI_RUN).is_err());
        assert!(run_wasi_p2_command(&mut store, &inst_bad, |ctx| ctx).is_err());
    }
}

// =============================================================================
// 5. `NativeComponentInstancePre` Upfront Validation & Snapshot Isolation
// =============================================================================

#[test]
fn instance_pre_upfront_validation_and_snapshot_isolation() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let other_engine = Engine::new(&Config::new()).expect("other engine");

    let bytes = build_semver_bridge_component("demo:calc/ops@0.2.12", "demo:calc/out@0.2.12");
    let comp = NativeComponent::from_binary(&engine, &bytes).expect("compile");

    // 5a. Missing import fails upfront in `instantiate_pre` (no Store created).
    let empty_linker = NativeComponentLinker::<()>::new(&engine);
    let err = empty_linker
        .instantiate_pre(&comp)
        .expect_err("missing import must fail upfront");
    assert_eq!(component_error_kind(&err), Some(ComponentErrorKind::Link));

    // 5b. Signature mismatch fails upfront in `instantiate_pre`.
    let mut wrong_sig_linker = NativeComponentLinker::<()>::new(&engine);
    wrong_sig_linker
        .instance("demo:calc/ops@0.2.0")
        .func(
            "add",
            ComponentFuncType::new(vec![("a".into(), ValType::U64)], Some(ValType::U64)),
            |_ctx, _| Ok(Some(ComponentVal::U64(0))),
        )
        .expect("register wrong sig");
    let err = wrong_sig_linker
        .instantiate_pre(&comp)
        .expect_err("signature mismatch must fail upfront");
    assert_eq!(component_error_kind(&err), Some(ComponentErrorKind::Link));

    // 5c. Wrong Engine fails upfront in `instantiate_pre` AND in `pre.instantiate`.
    let other_linker = NativeComponentLinker::<()>::new(&other_engine);
    assert!(other_linker.instantiate_pre(&comp).is_err());

    // 5d. Snapshot isolation: registering a higher version on the linker AFTER `instantiate_pre`
    //     does NOT alter the snapshotted `NativeComponentInstancePre`.
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    let call_count = Arc::new(AtomicU64::new(0));
    let call_count_cb = Arc::clone(&call_count);
    linker
        .instance("demo:calc/ops@0.2.0")
        .func("add", add_u32_ty(), move |_ctx, args| {
            call_count_cb.fetch_add(1, Ordering::Relaxed);
            let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                unreachable!();
            };
            Ok(Some(ComponentVal::U32(a + b)))
        })
        .expect("register 0.2.0");

    let pre = linker
        .instantiate_pre(&comp)
        .expect("instantiate_pre snapshot");

    // Mutate the linker AFTER `instantiate_pre` by registering exact 0.2.12 returning 9999.
    linker
        .instance("demo:calc/ops@0.2.12")
        .func("add", add_u32_ty(), |_ctx, _| {
            Ok(Some(ComponentVal::U32(9999)))
        })
        .expect("register later 0.2.12");

    let mut store = Store::new(&engine, ());
    let inst = pre
        .clone()
        .instantiate(&mut store)
        .expect("instantiate from snapshot");
    let res = inst
        .call_interface(
            &mut store,
            "demo:calc/out@0.2.0",
            "compute",
            &[ComponentVal::U32(20), ComponentVal::U32(22)],
        )
        .expect("call snapshotted instance");
    assert_eq!(res, Some(ComponentVal::U32(42)));
    assert_eq!(call_count.load(Ordering::Relaxed), 1);

    // Wrong-engine Store passed to `pre.instantiate` MUST fail cleanly.
    let mut wrong_store = Store::new(&other_engine, ());
    assert!(pre.instantiate(&mut wrong_store).is_err());
}
