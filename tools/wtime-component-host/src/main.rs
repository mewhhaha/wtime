#![deny(unsafe_code)]
#![warn(missing_docs)]
//! Unified native AOT WebAssembly runner (`wtime-run`) auto-detecting Core WASI Preview 1
//! (`_start`, plus `wasi:threads`), Component Model WASI Preview 2 (`wasi:cli/run@0.2.x` &
//! `wasi:http/incoming-handler@0.2.x`), and Component Model WASI Preview 3 (`wasi:cli/run@0.3.x` &
//! `wasi:http/handler@0.3.x`) binaries, plus ahead-of-time `.cwasm` compilation (`wtime-run
//! compile`) and opt-in precompiled loading (`--allow-precompiled`).

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{
    Config, Engine, ExternType, InstanceAllocationStrategy, Linker as CoreLinker, Module,
    PoolingAllocationConfig, PrecompiledBundle, PrecompiledKind, SharedMemory, Store,
    detect_precompiled_kind,
};
use wtime_component::linker::semver_interfaces_compatible;
use wtime_component::{ComponentComposer, DecodedSection, Sort};
use wtime_component_host::{
    AsyncComponentRuntime, BinaryKind, ComponentError, DirPerms, FilePerms, HttpRequestMetrics,
    HttpRequestMetricsCallback, HttpServerConfig, NativeComponent, NativeComponentLinker,
    ShutdownSignal, TlsServerConfig, WASI_CLI_RUN, WASI_HTTP_INCOMING_HANDLER, WASI_P3_CLI_RUN,
    WASI_P3_HTTP_HANDLER, WasiHostCtx, WasiHostCtxBuilder, WasiNetPolicy, WasiP2Config,
    add_wasi_p2_with_config_to_linker, add_wasi_p3_with_config_to_linker, component_err,
    detect_binary_kind, run_wasi_p2_command, run_wasi_p3_command_async, serve_wasi_http_fallible,
    serve_wasi_p3_http_fallible,
};
use wtime_wasi_host::{
    WASI_THREAD_SPAWN, WASI_THREAD_START, WASI_THREADS_MODULE, WasiThreadTermination,
    WasiThreadsConfig, WasiThreadsCtx, add_to_linker as add_wasi_p1_to_linker,
    add_wasi_threads_to_linker_with_store_init, run_wasi_start,
};

const DEFAULT_CLI_MAX_THREADS: usize = 64;
const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, PartialEq, Eq)]
struct DirMount {
    host: PathBuf,
    guest: String,
    read_only: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct PlugSpec {
    import_override: Option<String>,
    path: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct CliOptions {
    mounts: Vec<DirMount>,
    envs: Vec<(String, String)>,
    plugs: Vec<PlugSpec>,
    spectre: bool,
    fuel: Option<u64>,
    epoch_ms: Option<u64>,
    max_threads: Option<usize>,
    net_policy: WasiNetPolicy,
    tls_ca_certs: Vec<PathBuf>,
    cache_dir: Option<PathBuf>,
    allow_precompiled: bool,
    module: PathBuf,
    guest_args: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ServeOptions {
    addr: String,
    workers: usize,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    mounts: Vec<DirMount>,
    envs: Vec<(String, String)>,
    plugs: Vec<PlugSpec>,
    spectre: bool,
    pooling: bool,
    pooling_max_instances: Option<u32>,
    fuel: Option<u64>,
    epoch_ms: Option<u64>,
    shutdown_timeout_ms: u64,
    access_log: bool,
    enable_http2: bool,
    allow_precompiled: bool,
    net_policy: WasiNetPolicy,
    tls_ca_certs: Vec<PathBuf>,
    cache_dir: Option<PathBuf>,
    component: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct CompileOptions {
    plugs: Vec<PlugSpec>,
    spectre: bool,
    fuel: bool,
    epoch: bool,
    cache_dir: Option<PathBuf>,
    input: PathBuf,
    output: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct ComposeOptions {
    plugs: Vec<PlugSpec>,
    input: PathBuf,
    output: PathBuf,
}

enum ParseAction {
    Run(CliOptions),
    Serve(ServeOptions),
    Compile(CompileOptions),
    Compose(ComposeOptions),
    Help,
    Version,
}

const USAGE: &str = "\
Usage:
  wtime-run [OPTIONS] <module.wasm|artifact.cwasm> [-- args...]
  wtime-run serve [SERVE OPTIONS] <component.wasm|component.cwasm>
  wtime-run compile [COMPILE OPTIONS] <input.wasm> -o <output.cwasm>
  wtime-run compose [COMPOSE OPTIONS] <socket.wasm> -o <output.wasm>

Run a WebAssembly binary natively via wtime-aot-host with an OS handle-relative
confined filesystem sandbox (openat2/RESOLVE_BENEATH on Linux, dirfd-stack on macOS,
handle-anchored Win32 on Windows).

Automatically detects the binary format and WASI version:
  - Core Wasm (\\0asm\\x01\\x00\\x00\\x00)      -> WASI Preview 1 (_start) + auto wasi:threads
  - Component Wasm (\\0asm\\x0d\\x00\\x01\\x00) -> WASI Preview 2 (0.2.x) or Preview 3 (0.3.x)
  - Precompiled (.cwasm)                -> Requires explicit `--allow-precompiled`

Options:
  --dir HOST[::GUEST]     Preopen HOST directory read/write at GUEST (default: HOST)
  --ro-dir HOST[::GUEST]  Preopen HOST directory read-only at GUEST (default: HOST)
  --env K=V               Expose environment variable K=V to the guest
  --plug [IMPORT=]PATH    Plug a dependency component into a socket component (repeatable)
  --spectre               Enable Spectre v1 bounds-clamping and speculation barriers
  --fuel N                Enable Store fuel and supply N fuel units
  --epoch-ms N            Interrupt guest execution after N milliseconds via epoch deadline
  --max-threads N         Max concurrent wasi:threads child threads (default: 64)
  --allow-net             Allow outbound WASI Preview 2/3 sockets and HTTP to all hosts
  --allow-loopback        Allow WASI Preview 2/3 sockets and HTTP strictly to loopback
  --tls-ca-cert PATH      Trust additional PEM root CA certificate for outbound HTTPS (`tls`)
  --cache-dir DIR         Hardened on-disk AOT artifact cache directory for fast cold starts
  --allow-precompiled     Trust and load precompiled native `.cwasm` artifacts
  -h, --help              Print this help message
  -V, --version           Print version information

Serve Options (`wtime-run serve`):
  --addr HOST:PORT            Bind HTTP/HTTPS listener address (default: 127.0.0.1:8080)
  --workers N                 Number of worker threads (default: 1; 0 = auto-detect CPUs)
  --plug [IMPORT=]PATH        Plug a dependency component into the handler component (repeatable)
  --pooling                   Enable warm virtual-memory pooling allocator on Engine
  --pooling-max-instances N   Enable pooling and cap pooled instances/memories/stacks to N
  --fuel N                    Per-request Wasm fuel budget
  --epoch-ms N                Per-request epoch preemption timeout in milliseconds
  --shutdown-timeout-ms N     Graceful connection drain timeout in milliseconds (default: 30000)
  --access-log                Emit structured single-line HTTP access logs to stderr
  --no-http2                  Disable HTTP/2 (ALPN `h2` and plaintext `h2c`); serve HTTP/1.1 only
  --allow-precompiled         Trust and load precompiled native `.cwasm` component bundles
  --tls-cert PATH             PEM certificate chain for inbound HTTPS termination (`tls`)
  --tls-key PATH              PEM private key for inbound HTTPS termination (`tls`)
  --allow-net                 Allow outbound sockets/HTTP from the HTTP handler component
  --allow-loopback            Allow loopback-only outbound sockets/HTTP from the handler
  --tls-ca-cert PATH          Trust additional PEM root CA certificate for outbound HTTPS (`tls`)
  --cache-dir DIR             Hardened on-disk AOT artifact cache directory for fast cold starts

Compile Options (`wtime-run compile`):
  -o, --output PATH           Output path for the serialized `.cwasm` native artifact (required)
  --plug [IMPORT=]PATH        Plug a dependency component before AOT compilation (repeatable)
  --fuel                      Compile with fuel metering enabled (`Config::consume_fuel(true)`)
  --epoch, --epoch-ms [N]     Compile with epoch interruption enabled (`Config::epoch_interruption`)
  --spectre                   Compile with Spectre v1 bounds-clamping and speculation barriers
  --cache-dir DIR             Hardened on-disk AOT artifact cache directory

Compose Options (`wtime-run compose`):
  -o, --output PATH           Output path for the composed Component Model `.wasm` (required)
  --plug [IMPORT=]PATH        Plug a dependency component into `<socket.wasm>` (repeatable)
";

fn os_to_utf8(context: &str, raw: OsString) -> Result<String, String> {
    raw.into_string()
        .map_err(|s| format!("invalid UTF-8 in {context}: `{}`", s.to_string_lossy()))
}

fn is_option_arg(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

fn strip_os_prefix<'a>(arg: &'a OsStr, prefix: &str) -> Option<&'a OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        arg.as_bytes()
            .strip_prefix(prefix.as_bytes())
            .map(OsStr::from_bytes)
    }
    #[cfg(not(unix))]
    {
        arg.to_str()
            .and_then(|s| s.strip_prefix(prefix))
            .map(OsStr::new)
    }
}

#[cfg(not(unix))]
fn parse_mount(spec: &str, read_only: bool) -> Result<DirMount, String> {
    let (host_str, guest_str) = match spec.split_once("::") {
        Some((h, g)) => (h, g),
        None => (spec, spec),
    };
    if host_str.is_empty() {
        return Err(format!("empty host path in mount `{spec}`"));
    }
    if guest_str.is_empty() {
        return Err(format!("empty guest path in mount `{spec}`"));
    }
    Ok(DirMount {
        host: PathBuf::from(host_str),
        guest: guest_str.to_owned(),
        read_only,
    })
}

fn parse_mount_os(spec: &OsStr, read_only: bool) -> Result<DirMount, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = spec.as_bytes();
        if let Some(pos) = bytes.windows(2).position(|w| w == b"::") {
            let host_bytes = &bytes[..pos];
            let guest_bytes = &bytes[pos + 2..];
            if host_bytes.is_empty() {
                return Err(format!(
                    "empty host path in mount `{}`",
                    spec.to_string_lossy()
                ));
            }
            if guest_bytes.is_empty() {
                return Err(format!(
                    "empty guest path in mount `{}`",
                    spec.to_string_lossy()
                ));
            }
            let guest = std::str::from_utf8(guest_bytes).map_err(|_| {
                format!(
                    "guest mount path in `{}` must be valid UTF-8",
                    spec.to_string_lossy()
                )
            })?;
            Ok(DirMount {
                host: PathBuf::from(OsStr::from_bytes(host_bytes)),
                guest: guest.to_owned(),
                read_only,
            })
        } else {
            if bytes.is_empty() {
                return Err("empty host path in mount ``".to_owned());
            }
            let guest = std::str::from_utf8(bytes).map_err(|_| {
                format!(
                    "non-UTF-8 mount path `{}` requires explicit `HOST::GUEST` with UTF-8 guest path",
                    spec.to_string_lossy()
                )
            })?;
            Ok(DirMount {
                host: PathBuf::from(spec),
                guest: guest.to_owned(),
                read_only,
            })
        }
    }
    #[cfg(not(unix))]
    {
        let s = spec
            .to_str()
            .ok_or_else(|| format!("invalid UTF-8 in mount `{}`", spec.to_string_lossy()))?;
        parse_mount(s, read_only)
    }
}

fn parse_env(spec: &str) -> Result<(String, String), String> {
    let Some((k, v)) = spec.split_once('=') else {
        return Err(format!("expected KEY=VALUE for --env, got `{spec}`"));
    };
    if k.is_empty() {
        return Err(format!("empty variable name in --env `{spec}`"));
    }
    Ok((k.to_owned(), v.to_owned()))
}

fn parse_plug_os(spec: &OsStr) -> Result<PlugSpec, String> {
    if spec.is_empty() {
        return Err("empty value for --plug".to_owned());
    }
    if Path::new(spec).exists() {
        return Ok(PlugSpec {
            import_override: None,
            path: PathBuf::from(spec),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = spec.as_bytes();
        if let Some(pos) = bytes.iter().position(|&b| b == b'=') {
            let imp_bytes = &bytes[..pos];
            let path_bytes = &bytes[pos + 1..];
            if imp_bytes.is_empty() {
                return Err(format!(
                    "empty import name in --plug `{}`",
                    spec.to_string_lossy()
                ));
            }
            if path_bytes.is_empty() {
                return Err(format!(
                    "empty component path in --plug `{}`",
                    spec.to_string_lossy()
                ));
            }
            let imp = std::str::from_utf8(imp_bytes).map_err(|_| {
                format!(
                    "import name in --plug `{}` must be valid UTF-8",
                    spec.to_string_lossy()
                )
            })?;
            return Ok(PlugSpec {
                import_override: Some(imp.to_owned()),
                path: PathBuf::from(OsStr::from_bytes(path_bytes)),
            });
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(s) = spec.to_str()
            && let Some((imp, path)) = s.split_once('=')
        {
            if imp.is_empty() {
                return Err(format!("empty import name in --plug `{s}`"));
            }
            if path.is_empty() {
                return Err(format!("empty component path in --plug `{s}`"));
            }
            return Ok(PlugSpec {
                import_override: Some(imp.to_owned()),
                path: PathBuf::from(path),
            });
        }
    }
    Ok(PlugSpec {
        import_override: None,
        path: PathBuf::from(spec),
    })
}

fn parse_separated_plug_flag<I>(iter: &mut I) -> Result<PlugSpec, String>
where
    I: Iterator<Item = OsString>,
{
    let val = iter
        .next()
        .ok_or_else(|| "missing value for --plug".to_owned())?;
    if val.is_empty() {
        return Err("empty value for --plug".to_owned());
    }
    if is_option_arg(&val) {
        let shown = val.to_string_lossy();
        return Err(format!(
            "missing value for --plug (got option `{shown}`; use `--plug={shown}` for a dash-prefixed path)"
        ));
    }
    parse_plug_os(&val)
}

fn parse_u64_flag(flag: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer `{raw}` for {flag}"))
}

fn parse_u32_nonzero_flag(flag: &str, raw: &str) -> Result<u32, String> {
    let val = raw
        .parse::<u32>()
        .map_err(|_| format!("invalid integer `{raw}` for {flag}"))?;
    if val == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(val)
}

fn parse_usize_flag(flag: &str, raw: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("invalid integer `{raw}` for {flag}"))
}

fn parse_separated_value_flag<I>(flag: &str, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = OsString>,
{
    let val = iter
        .next()
        .ok_or_else(|| format!("missing value for {flag}"))?;
    if val.is_empty() {
        return Err(format!("empty value for {flag}"));
    }
    if is_option_arg(&val) {
        let shown = val.to_string_lossy();
        return Err(format!("missing value for {flag} (got option `{shown}`)"));
    }
    os_to_utf8(flag, val)
}

fn parse_separated_path_flag<I>(flag: &str, iter: &mut I) -> Result<PathBuf, String>
where
    I: Iterator<Item = OsString>,
{
    let val = iter
        .next()
        .ok_or_else(|| format!("missing value for {flag}"))?;
    if val.is_empty() {
        return Err(format!("empty value for {flag}"));
    }
    if is_option_arg(&val) {
        let shown = val.to_string_lossy();
        return Err(format!(
            "missing value for {flag} (got option `{shown}`; use `{flag}={shown}` for a dash-prefixed path)"
        ));
    }
    Ok(PathBuf::from(val))
}

fn parse_serve_args<I>(mut iter: I) -> Result<ParseAction, String>
where
    I: Iterator<Item = OsString>,
{
    let mut addr = "127.0.0.1:8080".to_owned();
    let mut workers = 1usize;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut mounts = Vec::new();
    let mut envs = Vec::new();
    let mut plugs = Vec::new();
    let mut spectre = false;
    let mut pooling = false;
    let mut pooling_max_instances: Option<u32> = None;
    let mut fuel: Option<u64> = None;
    let mut epoch_ms: Option<u64> = None;
    let mut shutdown_timeout_ms: u64 = DEFAULT_SHUTDOWN_TIMEOUT_MS;
    let mut access_log = false;
    let mut enable_http2 = true;
    let mut allow_precompiled = false;
    let mut net_policy = WasiNetPolicy::DenyAll;
    let mut tls_ca_certs = Vec::new();
    let mut cache_dir: Option<PathBuf> = None;
    let mut component: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        if arg == OsStr::new("-h") || arg == OsStr::new("--help") {
            return Ok(ParseAction::Help);
        }
        if arg == OsStr::new("-V") || arg == OsStr::new("--version") {
            return Ok(ParseAction::Version);
        }
        if arg == OsStr::new("--addr") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --addr".to_owned())?;
            addr = os_to_utf8("--addr", val)?;
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--addr=") {
            addr = os_to_utf8("--addr", val.to_os_string())?;
            continue;
        }
        if arg == OsStr::new("--workers") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --workers".to_owned())?;
            let val_str = os_to_utf8("--workers", val)?;
            workers = parse_usize_flag("--workers", &val_str)?;
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--workers=") {
            let val_str = os_to_utf8("--workers", val.to_os_string())?;
            workers = parse_usize_flag("--workers", &val_str)?;
            continue;
        }
        if arg == OsStr::new("--tls-cert") {
            tls_cert = Some(parse_separated_path_flag("--tls-cert", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--tls-cert=") {
            if val.is_empty() {
                return Err("empty value for --tls-cert".to_owned());
            }
            tls_cert = Some(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("--tls-key") {
            tls_key = Some(parse_separated_path_flag("--tls-key", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--tls-key=") {
            if val.is_empty() {
                return Err("empty value for --tls-key".to_owned());
            }
            tls_key = Some(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("--allow-net") {
            net_policy = WasiNetPolicy::AllowAllHosts;
            continue;
        }
        if arg == OsStr::new("--allow-loopback") {
            net_policy = WasiNetPolicy::AllowLoopbackOnly;
            continue;
        }
        if arg == OsStr::new("--tls-ca-cert") {
            tls_ca_certs.push(parse_separated_path_flag("--tls-ca-cert", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--tls-ca-cert=") {
            if val.is_empty() {
                return Err("empty value for --tls-ca-cert".to_owned());
            }
            tls_ca_certs.push(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("--spectre") {
            spectre = true;
            continue;
        }
        if arg == OsStr::new("--pooling") {
            pooling = true;
            continue;
        }
        if arg == OsStr::new("--pooling-max-instances") {
            let val_str = parse_separated_value_flag("--pooling-max-instances", &mut iter)?;
            pooling_max_instances =
                Some(parse_u32_nonzero_flag("--pooling-max-instances", &val_str)?);
            pooling = true;
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--pooling-max-instances=") {
            if val.is_empty() {
                return Err("empty value for --pooling-max-instances".to_owned());
            }
            let val_str = os_to_utf8("--pooling-max-instances", val.to_os_string())?;
            pooling_max_instances =
                Some(parse_u32_nonzero_flag("--pooling-max-instances", &val_str)?);
            pooling = true;
            continue;
        }
        if arg == OsStr::new("--fuel") {
            let val_str = parse_separated_value_flag("--fuel", &mut iter)?;
            fuel = Some(parse_u64_flag("--fuel", &val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--fuel=") {
            if val.is_empty() {
                return Err("empty value for --fuel".to_owned());
            }
            let val_str = os_to_utf8("--fuel", val.to_os_string())?;
            fuel = Some(parse_u64_flag("--fuel", &val_str)?);
            continue;
        }
        if arg == OsStr::new("--epoch-ms") {
            let val_str = parse_separated_value_flag("--epoch-ms", &mut iter)?;
            epoch_ms = Some(parse_u64_flag("--epoch-ms", &val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--epoch-ms=") {
            if val.is_empty() {
                return Err("empty value for --epoch-ms".to_owned());
            }
            let val_str = os_to_utf8("--epoch-ms", val.to_os_string())?;
            epoch_ms = Some(parse_u64_flag("--epoch-ms", &val_str)?);
            continue;
        }
        if arg == OsStr::new("--shutdown-timeout-ms") {
            let val_str = parse_separated_value_flag("--shutdown-timeout-ms", &mut iter)?;
            shutdown_timeout_ms = parse_u64_flag("--shutdown-timeout-ms", &val_str)?;
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--shutdown-timeout-ms=") {
            if val.is_empty() {
                return Err("empty value for --shutdown-timeout-ms".to_owned());
            }
            let val_str = os_to_utf8("--shutdown-timeout-ms", val.to_os_string())?;
            shutdown_timeout_ms = parse_u64_flag("--shutdown-timeout-ms", &val_str)?;
            continue;
        }
        if arg == OsStr::new("--access-log") {
            access_log = true;
            continue;
        }
        if arg == OsStr::new("--no-http2") {
            enable_http2 = false;
            continue;
        }
        if arg == OsStr::new("--allow-precompiled") {
            allow_precompiled = true;
            continue;
        }
        if arg == OsStr::new("--dir") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --dir".to_owned())?;
            mounts.push(parse_mount_os(&val, false)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--dir=") {
            mounts.push(parse_mount_os(val, false)?);
            continue;
        }
        if arg == OsStr::new("--ro-dir") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --ro-dir".to_owned())?;
            mounts.push(parse_mount_os(&val, true)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--ro-dir=") {
            mounts.push(parse_mount_os(val, true)?);
            continue;
        }
        if arg == OsStr::new("--env") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --env".to_owned())?;
            let val_str = os_to_utf8("--env", val)?;
            envs.push(parse_env(&val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--env=") {
            let val_str = os_to_utf8("--env", val.to_os_string())?;
            envs.push(parse_env(&val_str)?);
            continue;
        }
        if arg == OsStr::new("--plug") {
            plugs.push(parse_separated_plug_flag(&mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--plug=") {
            plugs.push(parse_plug_os(val)?);
            continue;
        }
        if arg == OsStr::new("--cache-dir") {
            cache_dir = Some(parse_separated_path_flag("--cache-dir", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--cache-dir=") {
            if val.is_empty() {
                return Err("empty value for --cache-dir".to_owned());
            }
            cache_dir = Some(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("--allow-precompiled") {
            allow_precompiled = true;
            continue;
        }
        if is_option_arg(&arg) {
            return Err(format!("unknown serve option `{}`", arg.to_string_lossy()));
        }
        if component.is_some() {
            return Err(format!(
                "unexpected extra argument `{}` for serve",
                arg.to_string_lossy()
            ));
        }
        component = Some(PathBuf::from(arg));
    }

    if tls_cert.is_some() != tls_key.is_some() {
        return Err("--tls-cert and --tls-key must be provided together".to_owned());
    }

    let Some(component) = component else {
        return Err("missing <component.wasm> argument for serve".to_owned());
    };

    Ok(ParseAction::Serve(ServeOptions {
        addr,
        workers,
        tls_cert,
        tls_key,
        mounts,
        envs,
        plugs,
        spectre,
        pooling,
        pooling_max_instances,
        fuel,
        epoch_ms,
        shutdown_timeout_ms,
        access_log,
        enable_http2,
        allow_precompiled,
        net_policy,
        tls_ca_certs,
        cache_dir,
        component,
    }))
}

fn parse_compile_args<I>(iter: I) -> Result<ParseAction, String>
where
    I: Iterator<Item = OsString>,
{
    let mut iter = iter.peekable();
    let mut plugs = Vec::new();
    let mut spectre = false;
    let mut fuel = false;
    let mut epoch = false;
    let mut cache_dir: Option<PathBuf> = None;
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        if arg == OsStr::new("-h") || arg == OsStr::new("--help") {
            return Ok(ParseAction::Help);
        }
        if arg == OsStr::new("-V") || arg == OsStr::new("--version") {
            return Ok(ParseAction::Version);
        }
        if arg == OsStr::new("--spectre") {
            spectre = true;
            continue;
        }
        if arg == OsStr::new("--plug") {
            plugs.push(parse_separated_plug_flag(&mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--plug=") {
            plugs.push(parse_plug_os(val)?);
            continue;
        }
        if arg == OsStr::new("--fuel") {
            fuel = true;
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--fuel=") {
            if val.is_empty() {
                return Err("empty value for --fuel".to_owned());
            }
            let val_str = os_to_utf8("--fuel", val.to_os_string())?;
            let _ = parse_u64_flag("--fuel", &val_str)?;
            fuel = true;
            continue;
        }
        if arg == OsStr::new("--epoch") {
            epoch = true;
            continue;
        }
        if arg == OsStr::new("--epoch-ms") {
            // `--epoch-ms [N]` accepts an optional numeric value in compile mode so bare
            // `--epoch-ms app.wasm -o out.cwasm` does not swallow the input filename.
            if let Some(next) = iter.peek()
                && next.to_str().is_some_and(|s| s.parse::<u64>().is_ok())
            {
                let _ = iter.next();
            }
            epoch = true;
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--epoch-ms=") {
            if val.is_empty() {
                return Err("empty value for --epoch-ms".to_owned());
            }
            let val_str = os_to_utf8("--epoch-ms", val.to_os_string())?;
            let _ = parse_u64_flag("--epoch-ms", &val_str)?;
            epoch = true;
            continue;
        }
        if arg == OsStr::new("--cache-dir") {
            cache_dir = Some(parse_separated_path_flag("--cache-dir", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--cache-dir=") {
            if val.is_empty() {
                return Err("empty value for --cache-dir".to_owned());
            }
            cache_dir = Some(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("-o") || arg == OsStr::new("--output") {
            let flag = if arg == OsStr::new("-o") {
                "-o"
            } else {
                "--output"
            };
            output = Some(parse_separated_path_flag(flag, &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "-o=") {
            if val.is_empty() {
                return Err("empty value for -o".to_owned());
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--output=") {
            if val.is_empty() {
                return Err("empty value for --output".to_owned());
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if is_option_arg(&arg) {
            return Err(format!(
                "unknown compile option `{}`",
                arg.to_string_lossy()
            ));
        }
        if input.is_some() {
            return Err(format!(
                "unexpected extra argument `{}` for compile",
                arg.to_string_lossy()
            ));
        }
        input = Some(PathBuf::from(arg));
    }

    let Some(input) = input else {
        return Err("missing <input.wasm> argument for compile".to_owned());
    };
    let Some(output) = output else {
        return Err("missing required `-o <output.cwasm>` option for compile".to_owned());
    };

    Ok(ParseAction::Compile(CompileOptions {
        plugs,
        spectre,
        fuel,
        epoch,
        cache_dir,
        input,
        output,
    }))
}

fn parse_compose_args<I>(mut iter: I) -> Result<ParseAction, String>
where
    I: Iterator<Item = OsString>,
{
    let mut plugs = Vec::new();
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        if arg == OsStr::new("-h") || arg == OsStr::new("--help") {
            return Ok(ParseAction::Help);
        }
        if arg == OsStr::new("-V") || arg == OsStr::new("--version") {
            return Ok(ParseAction::Version);
        }
        if arg == OsStr::new("--plug") {
            plugs.push(parse_separated_plug_flag(&mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--plug=") {
            plugs.push(parse_plug_os(val)?);
            continue;
        }
        if arg == OsStr::new("-o") || arg == OsStr::new("--output") {
            let flag = if arg == OsStr::new("-o") {
                "-o"
            } else {
                "--output"
            };
            output = Some(parse_separated_path_flag(flag, &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "-o=") {
            if val.is_empty() {
                return Err("empty value for -o".to_owned());
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--output=") {
            if val.is_empty() {
                return Err("empty value for --output".to_owned());
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if is_option_arg(&arg) {
            return Err(format!(
                "unknown compose option `{}`",
                arg.to_string_lossy()
            ));
        }
        if input.is_some() {
            return Err(format!(
                "unexpected extra argument `{}` for compose",
                arg.to_string_lossy()
            ));
        }
        input = Some(PathBuf::from(arg));
    }

    let Some(input) = input else {
        return Err("missing <socket.wasm> argument for compose".to_owned());
    };
    let Some(output) = output else {
        return Err("missing required `-o <output.wasm>` option for compose".to_owned());
    };

    Ok(ParseAction::Compose(ComposeOptions {
        plugs,
        input,
        output,
    }))
}

fn parse_args<I, S>(args: I) -> Result<ParseAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into).peekable();
    if iter.peek().is_some_and(|a| a == OsStr::new("serve")) {
        let _ = iter.next();
        return parse_serve_args(iter);
    }
    if iter.peek().is_some_and(|a| a == OsStr::new("compile")) {
        let _ = iter.next();
        return parse_compile_args(iter);
    }
    if iter.peek().is_some_and(|a| a == OsStr::new("compose")) {
        let _ = iter.next();
        return parse_compose_args(iter);
    }

    let mut mounts = Vec::new();
    let mut envs = Vec::new();
    let mut plugs = Vec::new();
    let mut spectre = false;
    let mut fuel = None;
    let mut epoch_ms = None;
    let mut max_threads: Option<usize> = None;
    let mut net_policy = WasiNetPolicy::DenyAll;
    let mut tls_ca_certs = Vec::new();
    let mut cache_dir: Option<PathBuf> = None;
    let mut allow_precompiled = false;
    let mut module: Option<PathBuf> = None;
    let mut guest_args = Vec::new();

    while let Some(arg) = iter.next() {
        if module.is_some() {
            if guest_args.is_empty() && arg == OsStr::new("--") {
                for a in iter {
                    guest_args.push(os_to_utf8("guest argument", a)?);
                }
                break;
            }
            guest_args.push(os_to_utf8("guest argument", arg)?);
            for a in iter {
                guest_args.push(os_to_utf8("guest argument", a)?);
            }
            break;
        }

        if arg == OsStr::new("-h") || arg == OsStr::new("--help") {
            return Ok(ParseAction::Help);
        }
        if arg == OsStr::new("-V") || arg == OsStr::new("--version") {
            return Ok(ParseAction::Version);
        }
        if arg == OsStr::new("--") {
            let Some(m) = iter.next() else {
                return Err("missing <module.wasm> after `--`".to_owned());
            };
            module = Some(PathBuf::from(m));
            continue;
        }
        if arg == OsStr::new("--spectre") {
            spectre = true;
            continue;
        }
        if arg == OsStr::new("--allow-net") {
            net_policy = WasiNetPolicy::AllowAllHosts;
            continue;
        }
        if arg == OsStr::new("--allow-loopback") {
            net_policy = WasiNetPolicy::AllowLoopbackOnly;
            continue;
        }
        if arg == OsStr::new("--tls-ca-cert") {
            tls_ca_certs.push(parse_separated_path_flag("--tls-ca-cert", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--tls-ca-cert=") {
            if val.is_empty() {
                return Err("empty value for --tls-ca-cert".to_owned());
            }
            tls_ca_certs.push(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("--dir") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --dir".to_owned())?;
            mounts.push(parse_mount_os(&val, false)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--dir=") {
            mounts.push(parse_mount_os(val, false)?);
            continue;
        }
        if arg == OsStr::new("--ro-dir") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --ro-dir".to_owned())?;
            mounts.push(parse_mount_os(&val, true)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--ro-dir=") {
            mounts.push(parse_mount_os(val, true)?);
            continue;
        }
        if arg == OsStr::new("--env") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --env".to_owned())?;
            let val_str = os_to_utf8("--env", val)?;
            envs.push(parse_env(&val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--env=") {
            let val_str = os_to_utf8("--env", val.to_os_string())?;
            envs.push(parse_env(&val_str)?);
            continue;
        }
        if arg == OsStr::new("--plug") {
            plugs.push(parse_separated_plug_flag(&mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--plug=") {
            plugs.push(parse_plug_os(val)?);
            continue;
        }
        if arg == OsStr::new("--fuel") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --fuel".to_owned())?;
            let val_str = os_to_utf8("--fuel", val)?;
            fuel = Some(parse_u64_flag("--fuel", &val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--fuel=") {
            let val_str = os_to_utf8("--fuel", val.to_os_string())?;
            fuel = Some(parse_u64_flag("--fuel", &val_str)?);
            continue;
        }
        if arg == OsStr::new("--epoch-ms") {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --epoch-ms".to_owned())?;
            let val_str = os_to_utf8("--epoch-ms", val)?;
            epoch_ms = Some(parse_u64_flag("--epoch-ms", &val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--epoch-ms=") {
            let val_str = os_to_utf8("--epoch-ms", val.to_os_string())?;
            epoch_ms = Some(parse_u64_flag("--epoch-ms", &val_str)?);
            continue;
        }
        if arg == OsStr::new("--max-threads") {
            let val_str = parse_separated_value_flag("--max-threads", &mut iter)?;
            max_threads = Some(parse_usize_flag("--max-threads", &val_str)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--max-threads=") {
            if val.is_empty() {
                return Err("empty value for --max-threads".to_owned());
            }
            let val_str = os_to_utf8("--max-threads", val.to_os_string())?;
            max_threads = Some(parse_usize_flag("--max-threads", &val_str)?);
            continue;
        }
        if arg == OsStr::new("--cache-dir") {
            cache_dir = Some(parse_separated_path_flag("--cache-dir", &mut iter)?);
            continue;
        }
        if let Some(val) = strip_os_prefix(&arg, "--cache-dir=") {
            if val.is_empty() {
                return Err("empty value for --cache-dir".to_owned());
            }
            cache_dir = Some(PathBuf::from(val));
            continue;
        }
        if arg == OsStr::new("--allow-precompiled") {
            allow_precompiled = true;
            continue;
        }
        if is_option_arg(&arg) {
            return Err(format!("unknown option `{}`", arg.to_string_lossy()));
        }
        module = Some(PathBuf::from(arg));
    }

    let Some(module) = module else {
        return Err("missing <module.wasm> argument".to_owned());
    };

    Ok(ParseAction::Run(CliOptions {
        mounts,
        envs,
        plugs,
        spectre,
        fuel,
        epoch_ms,
        max_threads,
        net_policy,
        tls_ca_certs,
        cache_dir,
        allow_precompiled,
        module,
        guest_args,
    }))
}

/// Process-wide epoch deadline coordinator shared between the timer thread, the parent store,
/// and any late-starting `wasi:threads` child stores so no child can register past the sole tick.
struct SharedEpochDeadline {
    expired: Mutex<bool>,
}

impl SharedEpochDeadline {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            expired: Mutex::new(false),
        })
    }

    fn arm_store<T>(&self, store: &mut Store<T>) -> bool {
        let expired = self.expired.lock().unwrap_or_else(|e| e.into_inner());
        if *expired {
            store.set_epoch_deadline(0);
            false
        } else {
            store.set_epoch_deadline(1);
            true
        }
    }

    fn fire(&self, engine: &Engine) {
        let mut expired = self.expired.lock().unwrap_or_else(|e| e.into_inner());
        if !*expired {
            *expired = true;
            engine.increment_epoch();
        }
    }
}

struct EpochTimerGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl EpochTimerGuard {
    fn start(engine: Engine, timeout_ms: u64) -> Self {
        Self::start_shared(engine, timeout_ms, SharedEpochDeadline::new())
    }

    fn start_shared(
        engine: Engine,
        timeout_ms: u64,
        shared_deadline: Arc<SharedEpochDeadline>,
    ) -> Self {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_state = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let (lock, cvar) = &*worker_state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now().checked_add(Duration::from_millis(timeout_ms));
            while !*guard {
                if let Some(dl) = deadline {
                    let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                        drop(guard);
                        shared_deadline.fire(&engine);
                        return;
                    };
                    if rem.is_zero() {
                        drop(guard);
                        shared_deadline.fire(&engine);
                        return;
                    }
                    let (next_guard, _result) = cvar
                        .wait_timeout(guard, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                } else {
                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        });
        Self {
            state,
            handle: Some(handle),
        }
    }
}

impl Drop for EpochTimerGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn build_wasi_ctx(opts: &CliOptions) -> Result<WasiHostCtx, String> {
    let mut builder = WasiHostCtxBuilder::new();
    builder.inherit_stdio();
    builder.arg(opts.module.to_string_lossy().as_ref());
    builder.args(&opts.guest_args);
    for (k, v) in &opts.envs {
        builder.env(k, v);
    }
    for m in &opts.mounts {
        let (dir_perms, file_perms) = if m.read_only {
            (DirPerms::READ, FilePerms::READ)
        } else {
            (DirPerms::all(), FilePerms::all())
        };
        builder
            .preopened_dir(&m.host, &m.guest, dir_perms, file_perms)
            .map_err(|e| {
                format!(
                    "failed to preopen `{}` as `{}`: {e}",
                    m.host.display(),
                    m.guest
                )
            })?;
    }
    Ok(builder.build())
}

struct CoreWasiData {
    wasi: WasiHostCtx,
    threads: WasiThreadsCtx,
}

fn component_exports_interface(component: &NativeComponent, target: &str) -> bool {
    component.decoded().sections.iter().any(|sec| {
        if let DecodedSection::Exports(exports) = sec {
            exports.iter().any(|exp| {
                exp.sort == Sort::Instance && semver_interfaces_compatible(&exp.name.name, target)
            })
        } else {
            false
        }
    })
}

fn component_imports_p3_wasi(component: &NativeComponent) -> bool {
    component.decoded().sections.iter().any(|sec| {
        if let DecodedSection::Imports(imports) = sec {
            imports
                .iter()
                .any(|imp| imp.name.name.starts_with("wasi:") && imp.name.name.contains("@0.3."))
        } else {
            false
        }
    })
}

fn run_core_module_with_threads(
    engine: &Engine,
    module: &Module,
    wasi_ctx: WasiHostCtx,
    opts: &CliOptions,
    enable_threads: bool,
) -> Result<i32, String> {
    let mut linker: CoreLinker<CoreWasiData> = CoreLinker::new(engine);
    for imp in module.imports() {
        if let ExternType::Memory(mem_ty) = imp.ty()
            && mem_ty.is_shared()
        {
            let shared = SharedMemory::new(engine, mem_ty)
                .map_err(|e| format!("failed to allocate shared memory: {e}"))?;
            linker
                .define_shared_memory(imp.module(), imp.name(), shared)
                .map_err(|e| format!("failed to define shared memory import: {e}"))?;
        }
    }
    add_wasi_p1_to_linker(&mut linker, |data: &mut CoreWasiData| &mut data.wasi)
        .map_err(|e| format!("failed to register WASI Preview 1 imports: {e}"))?;

    let threads_cfg = WasiThreadsConfig::new()
        .with_max_threads(opts.max_threads.unwrap_or(DEFAULT_CLI_MAX_THREADS))
        .with_child_fuel(opts.fuel);
    let threads_ctx = WasiThreadsCtx::new(threads_cfg);
    threads_ctx.set_wasi_ctx(&wasi_ctx);

    let shared_epoch = opts.epoch_ms.map(|_| SharedEpochDeadline::new());

    if enable_threads {
        let child_epoch = shared_epoch.clone();
        add_wasi_threads_to_linker_with_store_init(
            &mut linker,
            module,
            threads_cfg,
            |data: &mut CoreWasiData| &mut data.threads,
            |child_threads| CoreWasiData {
                wasi: child_threads
                    .clone_wasi_ctx()
                    .unwrap_or_else(|| WasiHostCtxBuilder::new().build()),
                threads: child_threads.child_handle(),
            },
            move |child_store| {
                if let Some(ref shared) = child_epoch
                    && !shared.arm_store(child_store)
                {
                    return Err(wtime_aot_host::Error::msg(
                        "command epoch deadline already expired before child thread started",
                    ));
                }
                Ok(())
            },
        )
        .map_err(|e| format!("failed to register wasi:threads imports: {e}"))?;
    }

    let mut store = Store::new(
        engine,
        CoreWasiData {
            wasi: wasi_ctx,
            threads: threads_ctx,
        },
    );
    if let Some(fuel) = opts.fuel {
        store
            .set_fuel(fuel)
            .map_err(|e| format!("failed to set fuel: {e}"))?;
    }
    let _epoch_guard = if let (Some(ms), Some(shared)) = (opts.epoch_ms, shared_epoch) {
        let _ = shared.arm_store(&mut store);
        Some(EpochTimerGuard::start_shared(engine.clone(), ms, shared))
    } else {
        None
    };

    store.data().threads.attach_store(&store);
    let instance = linker
        .instantiate(&mut store, module)
        .map_err(|e| format!("failed to instantiate core module: {e:?}"))?;
    let main_res = run_wasi_start(&mut store, &instance, |data| &mut data.wasi);
    let main_proc_exit = store.data().wasi.exit_code();

    // If the main thread exited via `proc_exit` or trapped, initiate process-wide termination
    // across all child threads and wake any blocked atomic waits BEFORE joining them.
    // A normal `_start` return (`main_res.is_ok()` && `main_proc_exit.is_none()`) waits for live
    // child threads to finish cleanly per WASI threads semantics.
    if main_res.is_err() || main_proc_exit.is_some() {
        store.data().threads.terminate_all();
    }

    let child_errors = store.data().threads.join_all_threads();
    let termination = store.data().threads.termination();

    match termination {
        Some(WasiThreadTermination::Exit { code, .. }) => Ok(code),
        Some(WasiThreadTermination::Trap(err)) => {
            Err(format!("WASI thread {} trapped: {}", err.tid, err.message))
        }
        None => {
            let code = main_res.map_err(|e| format!("WASI Preview 1 execution failed: {e:?}"))?;
            if main_proc_exit.is_some() {
                return Ok(code);
            }
            if let Some(err) = child_errors.first() {
                return Err(format!("WASI thread {} failed: {}", err.tid, err.message));
            }
            Ok(code)
        }
    }
}

enum LoadedPrecompiled {
    CoreModule(Module),
    Component(NativeComponent),
}

fn precompiled_kind_label(kind: PrecompiledKind) -> &'static str {
    match kind {
        PrecompiledKind::CoreModule => "Core WebAssembly module",
        PrecompiledKind::Component => "WebAssembly Component",
    }
}

/// Deserializes a precompiled `.cwasm` core module or component bundle after the operator has
/// explicitly opted in via `--allow-precompiled`.
#[allow(unsafe_code)]
fn load_trusted_precompiled(
    engine: &Engine,
    kind: PrecompiledKind,
    bytes: &[u8],
    path: &Path,
) -> Result<LoadedPrecompiled, String> {
    match kind {
        PrecompiledKind::CoreModule => {
            // SAFETY: Precompiled `.cwasm` deserialization maps native machine code emitted by
            // `Module::serialize` into executable memory. Callers reach this function only after
            // explicit operator opt-in via `--allow-precompiled`, affirming that `path` was
            // produced by a trusted `wtime-run compile` invocation for this host target and
            // engine configuration.
            let module = unsafe { Module::deserialize(engine, bytes) }.map_err(|e| {
                format!(
                    "failed to deserialize precompiled module `{}`: {e}",
                    path.display()
                )
            })?;
            Ok(LoadedPrecompiled::CoreModule(module))
        }
        PrecompiledKind::Component => {
            // SAFETY: Precompiled component bundle deserialization maps native machine code
            // emitted by `NativeComponent::serialize` into executable memory and verifies the
            // bundle envelope, SHA-256 checksums, and engine config fingerprint. Callers reach
            // this function only after explicit operator opt-in via `--allow-precompiled`,
            // affirming that `path` was produced by a trusted `wtime-run compile` invocation.
            let bundle = unsafe { PrecompiledBundle::deserialize(engine, bytes) }.map_err(|e| {
                format!(
                    "failed to deserialize precompiled component `{}`: {e}",
                    path.display()
                )
            })?;
            let component =
                NativeComponent::from_precompiled_bundle(engine, bundle).map_err(|e| {
                    format!(
                        "failed to load precompiled component `{}`: {e}",
                        path.display()
                    )
                })?;
            Ok(LoadedPrecompiled::Component(component))
        }
    }
}

static COMPILE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct OwnedTempFileGuard {
    path: Option<PathBuf>,
}

impl OwnedTempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for OwnedTempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let mut created: Option<(PathBuf, fs::File)> = None;
    let mut last_err = None;
    for attempt in 0..64u32 {
        let seq = COMPILE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let file_name = format!(".wtime-compile-{pid}-{seq}-{nanos:09x}-{attempt}.tmp");
        let candidate = parent.join(file_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => {
                return Err(format!(
                    "failed to create temporary output for `{}`: {err}",
                    path.display()
                ));
            }
        }
    }

    let Some((tmp_path, mut file)) = created else {
        let err = last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "exhausted temporary filename attempts".to_owned());
        return Err(format!(
            "failed to create exclusive temporary output for `{}`: {err}",
            path.display()
        ));
    };

    // Only arm temp-file cleanup AFTER `create_new(true)` succeeded, so collisions can never
    // delete a pre-existing file we did not create.
    let mut guard = OwnedTempFileGuard::new(tmp_path.clone());

    if let Err(err) = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })() {
        drop(file);
        return Err(format!("failed to write `{}`: {err}", path.display()));
    }
    drop(file);

    // `std::fs::rename` replaces existing destinations atomically on POSIX and uses
    // `FileRenameInfoEx` / `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` on Windows without deleting
    // the destination first, preserving the previous artifact if replacement fails.
    fs::rename(&tmp_path, path)
        .map_err(|err| format!("failed to commit `{}`: {err}", path.display()))?;
    guard.disarm();
    Ok(())
}

fn compose_socket_with_plugs(
    socket_path: &Path,
    socket_bytes: Vec<u8>,
    plugs: &[PlugSpec],
) -> Result<Vec<u8>, String> {
    if plugs.is_empty() {
        return Ok(socket_bytes);
    }
    let mut composer = ComponentComposer::new();
    composer
        .add_component("socket", socket_bytes)
        .map_err(|e| {
            format!(
                "failed to load socket `{}` for composition: {e}",
                socket_path.display()
            )
        })?;
    let mut consumers = vec!["socket".to_owned()];

    for (idx, plug) in plugs.iter().enumerate() {
        let plug_bytes = fs::read(&plug.path)
            .map_err(|e| format!("failed to read --plug `{}`: {e}", plug.path.display()))?;
        if detect_binary_kind(&plug_bytes) != Some(BinaryKind::Component) {
            return Err(format!(
                "--plug `{}` is not a WebAssembly Component Model binary",
                plug.path.display()
            ));
        }
        let plug_name = format!("plug-{idx}");
        composer
            .add_component(plug_name.clone(), plug_bytes)
            .map_err(|e| format!("invalid --plug `{}`: {e}", plug.path.display()))?;

        if let Some(ref imp_name) = plug.import_override {
            let mut wired = false;
            let mut last_err = None;
            for consumer in &consumers {
                match composer.wire(consumer, imp_name, &plug_name, imp_name) {
                    Ok(_) => {
                        wired = true;
                        break;
                    }
                    Err(err) => last_err = Some(err),
                }
            }
            if !wired {
                let detail = last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no consumer imports this interface".to_owned());
                return Err(format!(
                    "--plug `{imp_name}={}` could not be wired: {detail}",
                    plug.path.display()
                ));
            }
        } else {
            let mut matched = 0usize;
            for consumer in &consumers {
                matched += composer
                    .plug(consumer, &plug_name)
                    .map_err(|e| format!("failed to plug `{}`: {e}", plug.path.display()))?;
            }
            if matched == 0 {
                return Err(format!(
                    "--plug `{}` did not match any unsatisfied import",
                    plug.path.display()
                ));
            }
        }
        consumers.push(plug_name);
    }

    composer
        .compose_bytes()
        .map_err(|e| format!("component composition failed: {e}"))
}

fn compose_cli(opts: ComposeOptions) -> Result<(), String> {
    let socket_bytes = fs::read(&opts.input)
        .map_err(|e| format!("failed to read `{}`: {e}", opts.input.display()))?;
    if detect_binary_kind(&socket_bytes) != Some(BinaryKind::Component) {
        return Err(format!(
            "`{}` is not a WebAssembly Component Model binary",
            opts.input.display()
        ));
    }
    let composed = if opts.plugs.is_empty() {
        let mut composer = ComponentComposer::new();
        composer
            .add_component("socket", socket_bytes)
            .map_err(|e| format!("failed to load `{}`: {e}", opts.input.display()))?;
        composer
            .compose_bytes()
            .map_err(|e| format!("component composition failed: {e}"))?
    } else {
        compose_socket_with_plugs(&opts.input, socket_bytes, &opts.plugs)?
    };
    write_file_atomically(&opts.output, &composed)
}

fn compile_cli(opts: CompileOptions) -> Result<(), String> {
    let wasm_bytes = fs::read(&opts.input)
        .map_err(|e| format!("failed to read `{}`: {e}", opts.input.display()))?;

    if let Some(precompiled) = detect_precompiled_kind(&wasm_bytes) {
        return Err(format!(
            "`{}` is already a precompiled {} artifact; `wtime-run compile` expects a Core WebAssembly module or Component Model binary",
            opts.input.display(),
            precompiled_kind_label(precompiled),
        ));
    }

    let kind = detect_binary_kind(&wasm_bytes).ok_or_else(|| {
        format!(
            "`{}` is not a recognized Core WebAssembly module or Component Model binary",
            opts.input.display()
        )
    })?;
    if !opts.plugs.is_empty() && kind != BinaryKind::Component {
        return Err(format!(
            "--plug requires a WebAssembly Component Model binary, but `{}` is a Core WebAssembly module",
            opts.input.display()
        ));
    }
    let wasm_bytes = if kind == BinaryKind::Component && !opts.plugs.is_empty() {
        compose_socket_with_plugs(&opts.input, wasm_bytes, &opts.plugs)?
    } else {
        wasm_bytes
    };

    let mut config = Config::new();
    if opts.spectre {
        config.spectre_mitigations(true);
    }
    if opts.fuel {
        config.consume_fuel(true);
    }
    if opts.epoch {
        config.epoch_interruption(true);
    }
    if let Some(ref dir) = opts.cache_dir {
        config.artifact_cache_dir(dir);
    }

    let engine = Engine::new(&config).map_err(|e| format!("failed to create Engine: {e}"))?;
    let serialized = match kind {
        BinaryKind::CoreModule => {
            let module = Module::new(&engine, &wasm_bytes)
                .map_err(|e| format!("failed to compile `{}`: {e}", opts.input.display()))?;
            module
                .serialize()
                .map_err(|e| format!("failed to serialize `{}`: {e}", opts.input.display()))?
        }
        BinaryKind::Component => {
            let component = NativeComponent::from_binary(&engine, &wasm_bytes)
                .map_err(|e| format!("failed to compile `{}`: {e}", opts.input.display()))?;
            component
                .serialize()
                .map_err(|e| format!("failed to serialize `{}`: {e}", opts.input.display()))?
        }
    };

    write_file_atomically(&opts.output, &serialized)
}

fn execute_core_module(
    engine: &Engine,
    module: &Module,
    ctx: WasiHostCtx,
    opts: &CliOptions,
) -> Result<i32, String> {
    let has_thread_spawn = module
        .imports()
        .any(|i| i.module() == WASI_THREADS_MODULE && i.name() == WASI_THREAD_SPAWN);
    let has_thread_start = module.exports().any(|e| e.name() == WASI_THREAD_START);
    let has_shared_memory = module
        .imports()
        .any(|i| matches!(i.ty(), ExternType::Memory(m) if m.is_shared()));
    let enable_threads = has_thread_spawn || (opts.max_threads.is_some() && has_thread_start);

    if enable_threads || has_shared_memory {
        return run_core_module_with_threads(engine, module, ctx, opts, enable_threads);
    }

    let mut store = Store::new(engine, ctx);
    if let Some(fuel) = opts.fuel {
        store
            .set_fuel(fuel)
            .map_err(|e| format!("failed to set fuel: {e}"))?;
    }
    let _epoch_guard = if let Some(ms) = opts.epoch_ms {
        store.set_epoch_deadline(1);
        Some(EpochTimerGuard::start(engine.clone(), ms))
    } else {
        None
    };
    let mut linker = CoreLinker::new(engine);
    add_wasi_p1_to_linker(&mut linker, |ctx: &mut WasiHostCtx| ctx)
        .map_err(|e| format!("failed to register WASI Preview 1 imports: {e}"))?;
    let instance = linker
        .instantiate(&mut store, module)
        .map_err(|e| format!("failed to instantiate core module: {e:?}"))?;
    run_wasi_start(&mut store, &instance, |ctx| ctx)
        .map_err(|e| format!("WASI Preview 1 execution failed: {e:?}"))
}

fn execute_component_cli(
    engine: &Engine,
    component: &NativeComponent,
    ctx: WasiHostCtx,
    opts: &CliOptions,
) -> Result<i32, String> {
    let mut store = Store::new(engine, ctx);
    if let Some(fuel) = opts.fuel {
        store
            .set_fuel(fuel)
            .map_err(|e| format!("failed to set fuel: {e}"))?;
    }
    let _epoch_guard = if let Some(ms) = opts.epoch_ms {
        store.set_epoch_deadline(1);
        Some(EpochTimerGuard::start(engine.clone(), ms))
    } else {
        None
    };
    let mut linker = NativeComponentLinker::new(engine);
    let mut wasi_cfg = WasiP2Config::new()
        .with_net_policy(opts.net_policy.clone())
        .with_host_terminal_detection(true);
    for path in &opts.tls_ca_certs {
        let pem = fs::read(path)
            .map_err(|e| format!("failed to read --tls-ca-cert `{}`: {e}", path.display()))?;
        wasi_cfg.allow_tls_root_ca_pem(pem);
    }
    let is_p3 = component_exports_interface(component, WASI_P3_CLI_RUN)
        || (!component_exports_interface(component, WASI_CLI_RUN)
            && component_imports_p3_wasi(component));
    if is_p3 {
        add_wasi_p3_with_config_to_linker(&mut linker, wasi_cfg, |ctx: &mut WasiHostCtx| ctx)
            .map_err(|e| format!("failed to register WASI Preview 3 imports: {e}"))?;
        let instance = linker
            .instantiate(&mut store, component)
            .map_err(|e| format!("failed to instantiate component: {e:?}"))?;
        let rt = AsyncComponentRuntime::new();
        rt.block_on(run_wasi_p3_command_async(&mut store, &instance, |ctx| ctx))
            .map_err(|e| format!("WASI Preview 3 execution failed: {e:?}"))
    } else {
        add_wasi_p2_with_config_to_linker(&mut linker, wasi_cfg, |ctx: &mut WasiHostCtx| ctx)
            .map_err(|e| format!("failed to register WASI Preview 2 imports: {e}"))?;
        let instance = linker
            .instantiate(&mut store, component)
            .map_err(|e| format!("failed to instantiate component: {e:?}"))?;
        run_wasi_p2_command(&mut store, &instance, |ctx| ctx)
            .map_err(|e| format!("WASI Preview 2 execution failed: {e:?}"))
    }
}

fn run_cli(opts: CliOptions) -> Result<i32, String> {
    let wasm_bytes = fs::read(&opts.module)
        .map_err(|e| format!("failed to read `{}`: {e}", opts.module.display()))?;

    let precompiled_kind = detect_precompiled_kind(&wasm_bytes);
    if let Some(kind) = precompiled_kind
        && !opts.allow_precompiled
    {
        return Err(format!(
            "`{}` is a precompiled native {} artifact; executing precompiled `.cwasm` artifacts requires `--allow-precompiled` (only pass this flag for artifacts compiled by a trusted `wtime-run compile` invocation)",
            opts.module.display(),
            precompiled_kind_label(kind),
        ));
    }

    let binary_kind = if precompiled_kind.is_none() {
        Some(detect_binary_kind(&wasm_bytes).ok_or_else(|| {
            format!(
                "`{}` is not a recognized Core WebAssembly module, Component Model binary, or precompiled `.cwasm` artifact",
                opts.module.display()
            )
        })?)
    } else {
        None
    };

    let mut config = Config::new();
    if precompiled_kind.is_some() {
        config.enable_compiler(false);
    }
    if opts.spectre {
        config.spectre_mitigations(true);
    }
    if opts.fuel.is_some() {
        config.consume_fuel(true);
    }
    if opts.epoch_ms.is_some() {
        config.epoch_interruption(true);
    }
    if let Some(ref dir) = opts.cache_dir {
        config.artifact_cache_dir(dir);
    }

    let engine = Engine::new(&config).map_err(|e| format!("failed to create Engine: {e}"))?;
    let ctx = build_wasi_ctx(&opts)?;

    if let Some(kind) = precompiled_kind {
        if !opts.plugs.is_empty() {
            return Err(
                "--plug cannot be combined with a precompiled `.cwasm` artifact; pass `--plug` to `wtime-run compile` or `wtime-run compose` first"
                    .to_owned(),
            );
        }
        return match load_trusted_precompiled(&engine, kind, &wasm_bytes, &opts.module)? {
            LoadedPrecompiled::CoreModule(module) => {
                execute_core_module(&engine, &module, ctx, &opts)
            }
            LoadedPrecompiled::Component(component) => {
                execute_component_cli(&engine, &component, ctx, &opts)
            }
        };
    }

    match binary_kind.expect("binary_kind present when not precompiled") {
        BinaryKind::CoreModule => {
            if !opts.plugs.is_empty() {
                return Err(format!(
                    "--plug requires a WebAssembly Component Model binary, but `{}` is a Core WebAssembly module",
                    opts.module.display()
                ));
            }
            let module = Module::new(&engine, &wasm_bytes)
                .map_err(|e| format!("failed to compile `{}`: {e}", opts.module.display()))?;
            execute_core_module(&engine, &module, ctx, &opts)
        }
        BinaryKind::Component => {
            let wasm_bytes = if !opts.plugs.is_empty() {
                compose_socket_with_plugs(&opts.module, wasm_bytes, &opts.plugs)?
            } else {
                wasm_bytes
            };
            let component = NativeComponent::from_binary(&engine, &wasm_bytes)
                .map_err(|e| format!("failed to compile `{}`: {e}", opts.module.display()))?;
            execute_component_cli(&engine, &component, ctx, &opts)
        }
    }
}

fn build_serve_wasi_ctx(
    envs: &[(String, String)],
    mounts: &[DirMount],
) -> Result<WasiHostCtx, String> {
    let mut builder = WasiHostCtxBuilder::new();
    for (k, v) in envs {
        builder.env(k, v);
    }
    for m in mounts {
        let (dp, fp) = if m.read_only {
            (DirPerms::READ, FilePerms::READ)
        } else {
            (DirPerms::all(), FilePerms::all())
        };
        builder
            .preopened_dir(&m.host, &m.guest, dp, fp)
            .map_err(|e| {
                format!(
                    "failed to preopen `{}` as `{}`: {e}",
                    m.host.display(),
                    m.guest
                )
            })?;
    }
    Ok(builder.build())
}

#[cfg(feature = "tls")]
fn validate_tls_server_config(cfg: &TlsServerConfig) -> Result<(), String> {
    let mut cert_cursor = std::io::Cursor::new(cfg.cert_chain_pem.as_slice());
    let mut certs = Vec::new();
    for item in rustls_pemfile::certs(&mut cert_cursor) {
        let cert = item.map_err(|e| format!("invalid PEM certificate chain: {e}"))?;
        certs.push(cert);
    }
    if certs.is_empty() {
        return Err("TLS certificate file contains no PEM certificates".to_owned());
    }

    let mut key_cursor = std::io::Cursor::new(cfg.private_key_pem.as_slice());
    let key = rustls_pemfile::private_key(&mut key_cursor)
        .map_err(|e| format!("invalid PEM private key: {e}"))?
        .ok_or_else(|| "TLS private key file contains no PEM private key".to_owned())?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("failed to configure TLS server protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("invalid TLS server certificate or private key: {e}"))?;
    Ok(())
}

fn serve_cli(opts: ServeOptions) -> Result<(), String> {
    // Validate and open every configured `--dir`/`--ro-dir` upfront before starting the listener.
    let _ = build_serve_wasi_ctx(&opts.envs, &opts.mounts)?;
    let mut wasi_cfg = WasiP2Config::new().with_net_policy(opts.net_policy);
    for path in &opts.tls_ca_certs {
        let pem = fs::read(path)
            .map_err(|e| format!("failed to read --tls-ca-cert `{}`: {e}", path.display()))?;
        wasi_cfg.allow_tls_root_ca_pem(pem);
    }

    let tls_server = match (&opts.tls_cert, &opts.tls_key) {
        (Some(cert_path), Some(key_path)) => {
            let cfg = TlsServerConfig::from_pem_files(cert_path, key_path)
                .map_err(|e| format!("failed to load TLS server files: {e}"))?;
            #[cfg(not(feature = "tls"))]
            {
                let _ = cfg;
                return Err(
                    "HTTPS server TLS termination requires building wtime-component-host with --features tls"
                        .to_owned(),
                );
            }
            #[cfg(feature = "tls")]
            {
                validate_tls_server_config(&cfg)?;
                Some(cfg)
            }
        }
        (None, None) => None,
        _ => return Err("--tls-cert and --tls-key must be provided together".to_owned()),
    };

    let wasm_bytes = fs::read(&opts.component)
        .map_err(|e| format!("failed to read `{}`: {e}", opts.component.display()))?;
    let precompiled_kind = detect_precompiled_kind(&wasm_bytes);
    if let Some(kind) = precompiled_kind {
        if !opts.plugs.is_empty() {
            return Err(
                "--plug cannot be combined with a precompiled `.cwasm` artifact; pass `--plug` to `wtime-run compile` or `wtime-run compose` first"
                    .to_owned(),
            );
        }
        if kind != PrecompiledKind::Component {
            return Err(format!(
                "`{}` is a precompiled Core WebAssembly module; `wtime-run serve` requires a WebAssembly Component Model binary or precompiled component",
                opts.component.display()
            ));
        }
        if !opts.allow_precompiled {
            return Err(format!(
                "`{}` is a precompiled native {} artifact; serving precompiled `.cwasm` artifacts requires `--allow-precompiled` (only pass this flag for artifacts compiled by a trusted `wtime-run compile` invocation)",
                opts.component.display(),
                precompiled_kind_label(kind),
            ));
        }
    } else if detect_binary_kind(&wasm_bytes) != Some(BinaryKind::Component) {
        return Err(format!(
            "`{}` is not a WebAssembly Component Model binary",
            opts.component.display()
        ));
    }
    let wasm_bytes = if precompiled_kind.is_none() && !opts.plugs.is_empty() {
        compose_socket_with_plugs(&opts.component, wasm_bytes, &opts.plugs)?
    } else {
        wasm_bytes
    };
    let mut config = Config::new();
    if precompiled_kind.is_some() {
        config.enable_compiler(false);
    }
    if opts.spectre {
        config.spectre_mitigations(true);
    }
    if opts.fuel.is_some() {
        config.consume_fuel(true);
    }
    if opts.epoch_ms.is_some() {
        config.epoch_interruption(true);
    }
    if opts.pooling {
        let mut pool = PoolingAllocationConfig::new();
        pool.async_stack_keep_resident(64 * 1024);
        pool.linear_memory_keep_resident(256 * 1024);
        if let Some(max_inst) = opts.pooling_max_instances {
            pool.total_core_instances(max_inst);
            pool.total_memories(max_inst);
            pool.total_tables(max_inst);
            pool.total_stacks(max_inst);
            pool.total_gc_heaps(max_inst);
            pool.max_unused_warm_slots(max_inst.min(100));
        }
        config.async_stack_size(2 * 1024 * 1024);
        config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    }
    if let Some(ref dir) = opts.cache_dir {
        config.artifact_cache_dir(dir);
    }
    let engine = Engine::new(&config).map_err(|e| format!("failed to create Engine: {e}"))?;
    let component = if let Some(kind) = precompiled_kind {
        match load_trusted_precompiled(&engine, kind, &wasm_bytes, &opts.component)? {
            LoadedPrecompiled::Component(component) => component,
            LoadedPrecompiled::CoreModule(_) => {
                unreachable!("CoreModule rejected before deserialization")
            }
        }
    } else {
        NativeComponent::from_binary(&engine, &wasm_bytes)
            .map_err(|e| format!("failed to compile `{}`: {e}", opts.component.display()))?
    };

    let is_p3_http = component_exports_interface(&component, WASI_P3_HTTP_HANDLER);
    let is_p2_http = component_exports_interface(&component, WASI_HTTP_INCOMING_HANDLER);
    if !is_p3_http && !is_p2_http {
        return Err(format!(
            "`{}` does not export '{WASI_HTTP_INCOMING_HANDLER}' (0.2.x) or '{WASI_P3_HTTP_HANDLER}' (0.3.x)",
            opts.component.display()
        ));
    }

    let listener = TcpListener::bind(&opts.addr)
        .map_err(|e| format!("failed to bind `{}`: {e}", opts.addr))?;
    if let Ok(local) = listener.local_addr() {
        let scheme = if tls_server.is_some() {
            "https"
        } else {
            "http"
        };
        let world_label = if is_p3_http {
            "wasi:http@0.3"
        } else {
            "wasi:http@0.2"
        };
        let proto_label = if opts.enable_http2 {
            "HTTP/1.1 + HTTP/2"
        } else {
            "HTTP/1.1"
        };
        eprintln!(
            "wtime-run: serving `{}` ({world_label}) [{proto_label}] on {scheme}://{local}",
            opts.component.display()
        );
    }

    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let _shutdown_signal =
        ShutdownSignal::install_with_callback(Arc::clone(&shutdown_flag), || {
            eprintln!("wtime-run: shutdown signal received, draining active connections...");
        })
        .map_err(|e| format!("failed to install shutdown signal handler: {e}"))?;

    let on_request: Option<HttpRequestMetricsCallback> = if opts.access_log {
        Some(Arc::new(|m: &HttpRequestMetrics| {
            let dur_ms = m.duration.as_secs_f64() * 1000.0;
            if let Some(ref err) = m.error {
                eprintln!(
                    "wtime-run: access worker={} proto={} method={} path={} status={} duration_ms={:.3} bytes_in={} bytes_out={} error={:?}",
                    m.worker_id,
                    m.protocol,
                    m.method,
                    m.path,
                    m.status,
                    dur_ms,
                    m.bytes_in,
                    m.bytes_out,
                    err
                );
            } else {
                eprintln!(
                    "wtime-run: access worker={} proto={} method={} path={} status={} duration_ms={:.3} bytes_in={} bytes_out={}",
                    m.worker_id,
                    m.protocol,
                    m.method,
                    m.path,
                    m.status,
                    dur_ms,
                    m.bytes_in,
                    m.bytes_out
                );
            }
        }))
    } else {
        None
    };

    let mounts = opts.mounts;
    let envs = opts.envs;
    let server_cfg = HttpServerConfig {
        wasi_config: wasi_cfg,
        workers: opts.workers,
        tls_server,
        enable_http2: opts.enable_http2,
        shutdown: Some(shutdown_flag),
        max_fuel: opts.fuel,
        epoch_timeout: opts.epoch_ms.map(Duration::from_millis),
        shutdown_timeout: Duration::from_millis(opts.shutdown_timeout_ms),
        on_request,
        ..HttpServerConfig::default()
    };

    if is_p3_http {
        serve_wasi_p3_http_fallible(&engine, &component, listener, server_cfg, move || {
            build_serve_wasi_ctx(&envs, &mounts)
                .map_err(|msg| component_err(ComponentError::canon(msg)))
        })
        .map_err(|e| format!("WASI 0.3 HTTP server failed: {e}"))
    } else {
        serve_wasi_http_fallible(&engine, &component, listener, server_cfg, move || {
            build_serve_wasi_ctx(&envs, &mounts)
                .map_err(|msg| component_err(ComponentError::canon(msg)))
        })
        .map_err(|e| format!("HTTP server failed: {e}"))
    }
}

fn main() -> ExitCode {
    match parse_args(env::args_os().skip(1)) {
        Ok(ParseAction::Help) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(ParseAction::Version) => {
            println!("wtime-run {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(ParseAction::Run(opts)) => match run_cli(opts) {
            Ok(code) => ExitCode::from((code & 0xff) as u8),
            Err(msg) => {
                eprintln!("wtime-run: {msg}");
                ExitCode::from(1)
            }
        },
        Ok(ParseAction::Serve(opts)) => match serve_cli(opts) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("wtime-run: {msg}");
                ExitCode::from(1)
            }
        },
        Ok(ParseAction::Compile(opts)) => match compile_cli(opts) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("wtime-run: {msg}");
                ExitCode::from(1)
            }
        },
        Ok(ParseAction::Compose(opts)) => match compose_cli(opts) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("wtime-run: {msg}");
                ExitCode::from(1)
            }
        },
        Err(msg) => {
            eprintln!("wtime-run: {msg}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parses_all_flags_and_guest_args() {
        let action = parse_args(s(&[
            "--dir",
            "/tmp/rw::/work",
            "--ro-dir=/tmp/ro::/data",
            "--dir",
            ".",
            "--env",
            "FOO=bar=baz",
            "--spectre",
            "--fuel",
            "500",
            "--epoch-ms=250",
            "app.wasm",
            "--",
            "--guest-flag",
            "hello",
        ]))
        .unwrap();
        let ParseAction::Run(opts) = action else {
            panic!("expected Run");
        };
        assert_eq!(
            opts.mounts,
            vec![
                DirMount {
                    host: PathBuf::from("/tmp/rw"),
                    guest: "/work".to_owned(),
                    read_only: false,
                },
                DirMount {
                    host: PathBuf::from("/tmp/ro"),
                    guest: "/data".to_owned(),
                    read_only: true,
                },
                DirMount {
                    host: PathBuf::from("."),
                    guest: ".".to_owned(),
                    read_only: false,
                },
            ]
        );
        assert_eq!(opts.envs, vec![("FOO".to_owned(), "bar=baz".to_owned())]);
        assert!(opts.spectre);
        assert_eq!(opts.fuel, Some(500));
        assert_eq!(opts.epoch_ms, Some(250));
        assert_eq!(opts.module, PathBuf::from("app.wasm"));
        assert_eq!(opts.guest_args, s(&["--guest-flag", "hello"]));

        let tls_action = parse_args(s(&[
            "--allow-loopback",
            "--tls-ca-cert",
            "/tmp/ca1.pem",
            "--tls-ca-cert=/tmp/ca2.pem",
            "app.wasm",
        ]))
        .unwrap();
        let ParseAction::Run(tls_opts) = tls_action else {
            panic!("expected Run");
        };
        assert_eq!(tls_opts.net_policy, WasiNetPolicy::AllowLoopbackOnly);
        assert_eq!(
            tls_opts.tls_ca_certs,
            vec![PathBuf::from("/tmp/ca1.pem"), PathBuf::from("/tmp/ca2.pem")]
        );

        let cache_action = parse_args(s(&["--cache-dir", "/tmp/wtime-cache", "app.wasm"])).unwrap();
        let ParseAction::Run(cache_opts) = cache_action else {
            panic!("expected Run");
        };
        assert_eq!(
            cache_opts.cache_dir,
            Some(PathBuf::from("/tmp/wtime-cache"))
        );
        let serve_cache_action = parse_args(s(&[
            "serve",
            "--cache-dir=/tmp/wtime-serve-cache",
            "h.wasm",
        ]))
        .unwrap();
        let ParseAction::Serve(serve_cache_opts) = serve_cache_action else {
            panic!("expected Serve");
        };
        assert_eq!(
            serve_cache_opts.cache_dir,
            Some(PathBuf::from("/tmp/wtime-serve-cache"))
        );
        assert!(parse_args(s(&["--cache-dir=", "app.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--cache-dir=", "h.wasm"])).is_err());
    }

    #[test]
    fn rejects_invalid_flags() {
        assert!(parse_args(s(&["--env", "MISSING_EQUALS", "app.wasm"])).is_err());
        assert!(parse_args(s(&["--fuel", "notanumber", "app.wasm"])).is_err());
        assert!(parse_args(s(&["--unknown", "app.wasm"])).is_err());
        assert!(parse_args(s(&[])).is_err());
        assert!(parse_args(s(&["serve"])).is_err());
        assert!(parse_args(s(&["serve", "--unknown", "handler.wasm"])).is_err());
    }

    #[test]
    fn parses_serve_subcommand_flags() {
        let action = parse_args(s(&[
            "serve",
            "--addr",
            "127.0.0.1:9090",
            "--allow-net",
            "--env",
            "MODE=prod",
            "handler.wasm",
        ]))
        .unwrap();
        let ParseAction::Serve(opts) = action else {
            panic!("expected Serve");
        };
        assert_eq!(opts.addr, "127.0.0.1:9090");
        assert_eq!(opts.workers, 1);
        assert_eq!(opts.tls_cert, None);
        assert_eq!(opts.tls_key, None);
        assert_eq!(opts.net_policy, WasiNetPolicy::AllowAllHosts);
        assert_eq!(opts.envs, vec![("MODE".to_owned(), "prod".to_owned())]);
        assert_eq!(opts.component, PathBuf::from("handler.wasm"));

        // Default policy for serve is DenyAll, plus --workers / --tls-cert / --tls-key parsing.
        let action2 = parse_args(s(&[
            "serve",
            "--addr=0.0.0.0:8081",
            "--workers",
            "4",
            "--tls-cert",
            "/etc/ssl/cert.pem",
            "--tls-key=/etc/ssl/key.pem",
            "h.wasm",
        ]))
        .unwrap();
        let ParseAction::Serve(opts2) = action2 else {
            panic!("expected Serve");
        };
        assert_eq!(opts2.addr, "0.0.0.0:8081");
        assert_eq!(opts2.workers, 4);
        assert_eq!(opts2.tls_cert, Some(PathBuf::from("/etc/ssl/cert.pem")));
        assert_eq!(opts2.tls_key, Some(PathBuf::from("/etc/ssl/key.pem")));
        assert_eq!(opts2.net_policy, WasiNetPolicy::DenyAll);

        // --workers=0 (auto-detect CPUs) is valid.
        let action3 = parse_args(s(&["serve", "--workers=0", "h.wasm"])).unwrap();
        let ParseAction::Serve(opts3) = action3 else {
            panic!("expected Serve");
        };
        assert_eq!(opts3.workers, 0);

        // Reject mismatched --tls-cert / --tls-key and invalid --workers.
        assert!(parse_args(s(&["serve", "--tls-cert", "/a.pem", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--tls-key", "/b.pem", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--tls-cert=", "--tls-key=/b.pem", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--tls-cert=/a.pem", "--tls-key=", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--workers", "abc", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--workers", "-1", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--workers"])).is_err());

        // Reject option-shaped values after separated path flags, while allowing `=` form.
        assert!(parse_args(s(&["--cache-dir", "--allow-loopback", "app.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--cache-dir", "--allow-loopback", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--tls-cert", "--tls-key", "/b.pem", "h.wasm"])).is_err());
        assert!(
            parse_args(s(&[
                "serve",
                "--tls-cert",
                "/a.pem",
                "--tls-key",
                "--addr",
                "127.0.0.1:8080",
                "h.wasm",
            ]))
            .is_err()
        );
        assert!(parse_args(s(&["--tls-ca-cert", "--allow-loopback", "app.wasm"])).is_err());

        let dash_run = parse_args(s(&[
            "--cache-dir=-foo",
            "--tls-ca-cert=-ca.pem",
            "app.wasm",
        ]))
        .unwrap();
        let ParseAction::Run(dash_run_opts) = dash_run else {
            panic!("expected Run");
        };
        assert_eq!(dash_run_opts.cache_dir, Some(PathBuf::from("-foo")));
        assert_eq!(dash_run_opts.tls_ca_certs, vec![PathBuf::from("-ca.pem")]);

        let dash_serve = parse_args(s(&[
            "serve",
            "--cache-dir=-cache",
            "--tls-cert=-cert.pem",
            "--tls-key=-key.pem",
            "h.wasm",
        ]))
        .unwrap();
        let ParseAction::Serve(dash_serve_opts) = dash_serve else {
            panic!("expected Serve");
        };
        assert_eq!(dash_serve_opts.cache_dir, Some(PathBuf::from("-cache")));
        assert_eq!(dash_serve_opts.tls_cert, Some(PathBuf::from("-cert.pem")));
        assert_eq!(dash_serve_opts.tls_key, Some(PathBuf::from("-key.pem")));

        // v0.7.0 production serve flags & --max-threads parsing + option-shaped value rejection.
        let prod_serve = parse_args(s(&[
            "serve",
            "--pooling",
            "--pooling-max-instances",
            "32",
            "--fuel",
            "100000",
            "--epoch-ms=500",
            "--shutdown-timeout-ms",
            "5000",
            "--access-log",
            "handler.wasm",
        ]))
        .unwrap();
        let ParseAction::Serve(prod_opts) = prod_serve else {
            panic!("expected Serve");
        };
        assert!(prod_opts.pooling);
        assert_eq!(prod_opts.pooling_max_instances, Some(32));
        assert_eq!(prod_opts.fuel, Some(100_000));
        assert_eq!(prod_opts.epoch_ms, Some(500));
        assert_eq!(prod_opts.shutdown_timeout_ms, 5000);
        assert!(prod_opts.access_log);

        // --pooling-max-instances implies --pooling.
        let implied_pool =
            parse_args(s(&["serve", "--pooling-max-instances=16", "handler.wasm"])).unwrap();
        let ParseAction::Serve(implied_opts) = implied_pool else {
            panic!("expected Serve");
        };
        assert!(implied_opts.pooling);
        assert_eq!(implied_opts.pooling_max_instances, Some(16));
        assert_eq!(
            implied_opts.shutdown_timeout_ms,
            DEFAULT_SHUTDOWN_TIMEOUT_MS
        );
        assert!(!implied_opts.access_log);

        // Reject invalid / zero / option-shaped values for v0.7.0 flags.
        assert!(parse_args(s(&["serve", "--pooling-max-instances", "0", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--pooling-max-instances=0", "h.wasm"])).is_err());
        assert!(
            parse_args(s(&[
                "serve",
                "--pooling-max-instances",
                "--access-log",
                "h.wasm"
            ]))
            .is_err()
        );
        assert!(parse_args(s(&["serve", "--fuel", "--access-log", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--epoch-ms", "--pooling", "h.wasm"])).is_err());
        assert!(
            parse_args(s(&[
                "serve",
                "--shutdown-timeout-ms",
                "--pooling",
                "h.wasm"
            ]))
            .is_err()
        );
        assert!(parse_args(s(&["serve", "--fuel=", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--epoch-ms=", "h.wasm"])).is_err());
        assert!(parse_args(s(&["serve", "--shutdown-timeout-ms=", "h.wasm"])).is_err());

        let threads_run = parse_args(s(&["--max-threads", "8", "app.wasm"])).unwrap();
        let ParseAction::Run(threads_opts) = threads_run else {
            panic!("expected Run");
        };
        assert_eq!(threads_opts.max_threads, Some(8));
        assert!(parse_args(s(&["--max-threads", "--spectre", "app.wasm"])).is_err());
        assert!(parse_args(s(&["--max-threads=", "app.wasm"])).is_err());

        // --plug and `compose` subcommand parsing
        let plug_run = parse_args(s(&[
            "--plug",
            "dep.wasm",
            "--plug=demo:math/ops@0.1.0=math.wasm",
            "app.wasm",
        ]))
        .unwrap();
        let ParseAction::Run(plug_opts) = plug_run else {
            panic!("expected Run");
        };
        assert_eq!(
            plug_opts.plugs,
            vec![
                PlugSpec {
                    import_override: None,
                    path: PathBuf::from("dep.wasm"),
                },
                PlugSpec {
                    import_override: Some("demo:math/ops@0.1.0".to_owned()),
                    path: PathBuf::from("math.wasm"),
                },
            ]
        );
        let compose = parse_args(s(&[
            "compose",
            "--plug",
            "backend.wasm",
            "middleware.wasm",
            "-o",
            "out.wasm",
        ]))
        .unwrap();
        let ParseAction::Compose(comp_opts) = compose else {
            panic!("expected Compose");
        };
        assert_eq!(comp_opts.input, PathBuf::from("middleware.wasm"));
        assert_eq!(comp_opts.output, PathBuf::from("out.wasm"));
        assert_eq!(comp_opts.plugs.len(), 1);
        assert!(parse_args(s(&["compose", "only-input.wasm"])).is_err());
        assert!(parse_args(s(&["compose", "-o", "out.wasm"])).is_err());
    }

    #[test]
    fn epoch_timer_survives_spurious_wakeup_and_fires_deadline() {
        let mut cfg = Config::new();
        cfg.epoch_interruption(true);
        let engine = Engine::new(&cfg).unwrap();

        // Prepare store, deadline, and compiled infinite-loop module BEFORE starting the timer
        // so the timer cannot fire ahead of `set_epoch_deadline(1)` on slower CI runners.
        let mut store = Store::new(&engine, ());
        store.set_epoch_deadline(1);
        // Minimal core Wasm: (module (func (export "spin") (loop br 0)))
        let wasm: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // header
            0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type () -> ()
            0x03, 0x02, 0x01, 0x00, // func 0
            0x07, 0x08, 0x01, 0x04, b's', b'p', b'i', b'n', 0x00, 0x00, // export "spin"
            0x0a, 0x09, 0x01, 0x07, 0x00, 0x03, 0x40, 0x0c, 0x00, 0x0b, 0x0b, // loop br 0
        ];
        let module = Module::new(&engine, wasm).unwrap();
        let linker = CoreLinker::new(&engine);
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let spin = inst
            .get_export(&mut store, "spin")
            .and_then(wtime_aot_host::Extern::into_func)
            .unwrap()
            .typed::<(), ()>(&store)
            .unwrap();

        let guard = EpochTimerGuard::start(engine.clone(), 40);

        // Simulate multiple spurious wakeups before the deadline while `*done == false`.
        for _ in 0..3 {
            guard.state.1.notify_all();
            thread::sleep(Duration::from_millis(5));
        }

        let err = spin.call(&mut store, ()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<wtime_aot_host::Trap>(),
            Some(&wtime_aot_host::Trap::Interrupt)
        );
        drop(guard);
    }

    #[cfg(unix)]
    #[test]
    fn parses_non_utf8_unix_paths_without_panicking() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let non_utf8_mod = OsString::from_vec(b"/tmp/mod_\xff_test.wasm".to_vec());
        let non_utf8_rw = OsString::from_vec(b"/tmp/rw_\xfe::/work".to_vec());
        let non_utf8_ro_eq = OsString::from_vec(b"--ro-dir=/tmp/ro_\xfd::/data".to_vec());

        let action = parse_args(vec![
            OsString::from("--dir"),
            non_utf8_rw,
            non_utf8_ro_eq,
            non_utf8_mod.clone(),
            OsString::from("--"),
            OsString::from("ok-arg"),
        ])
        .unwrap();
        let ParseAction::Run(opts) = action else {
            panic!("expected Run");
        };
        assert_eq!(
            opts.module.as_os_str().as_bytes(),
            b"/tmp/mod_\xff_test.wasm"
        );
        assert_eq!(opts.mounts.len(), 2);
        assert_eq!(opts.mounts[0].host.as_os_str().as_bytes(), b"/tmp/rw_\xfe");
        assert_eq!(opts.mounts[0].guest, "/work");
        assert!(!opts.mounts[0].read_only);
        assert_eq!(opts.mounts[1].host.as_os_str().as_bytes(), b"/tmp/ro_\xfd");
        assert_eq!(opts.mounts[1].guest, "/data");
        assert!(opts.mounts[1].read_only);
        assert_eq!(opts.guest_args, vec!["ok-arg".to_owned()]);

        // Non-UTF-8 Unicode-only flags and guest args return normal Err instead of panicking.
        assert!(
            parse_args(vec![
                OsString::from("--dir"),
                OsString::from_vec(b"/tmp/no_guest_\xff".to_vec()),
                non_utf8_mod.clone(),
            ])
            .is_err()
        );
        assert!(
            parse_args(vec![
                OsString::from("--env"),
                OsString::from_vec(b"K=\xff".to_vec()),
                non_utf8_mod.clone(),
            ])
            .is_err()
        );
        assert!(
            parse_args(vec![
                OsString::from("--fuel"),
                OsString::from_vec(b"10\xff".to_vec()),
                non_utf8_mod.clone(),
            ])
            .is_err()
        );
        assert!(
            parse_args(vec![
                non_utf8_mod,
                OsString::from_vec(b"bad_arg_\xff".to_vec()),
            ])
            .is_err()
        );
    }

    #[test]
    fn serve_cli_rejects_nonexistent_dir_and_ro_dir_preopens_upfront() {
        let missing = std::env::temp_dir().join("wtime_run_nonexistent_serve_preopen_dir_99999");
        let _ = fs::remove_dir_all(&missing);

        let err = serve_cli(ServeOptions {
            addr: "127.0.0.1:0".to_owned(),
            workers: 1,
            tls_cert: None,
            tls_key: None,
            component: PathBuf::from("unused.wasm"),
            mounts: vec![DirMount {
                host: missing.clone(),
                guest: "/data".to_owned(),
                read_only: false,
            }],
            envs: Vec::new(),
            plugs: Vec::new(),
            spectre: false,
            pooling: false,
            pooling_max_instances: None,
            fuel: None,
            epoch_ms: None,
            shutdown_timeout_ms: DEFAULT_SHUTDOWN_TIMEOUT_MS,
            access_log: false,
            enable_http2: true,
            allow_precompiled: false,
            net_policy: WasiNetPolicy::DenyAll,
            tls_ca_certs: Vec::new(),
            cache_dir: None,
        })
        .unwrap_err();
        assert!(
            err.contains("failed to preopen") && err.contains("/data"),
            "unexpected error for nonexistent --dir: {err}"
        );

        let ro_err = serve_cli(ServeOptions {
            addr: "127.0.0.1:0".to_owned(),
            workers: 1,
            tls_cert: None,
            tls_key: None,
            component: PathBuf::from("unused.wasm"),
            mounts: vec![DirMount {
                host: missing.clone(),
                guest: "/ro".to_owned(),
                read_only: true,
            }],
            envs: Vec::new(),
            plugs: Vec::new(),
            spectre: false,
            pooling: false,
            pooling_max_instances: None,
            fuel: None,
            epoch_ms: None,
            shutdown_timeout_ms: DEFAULT_SHUTDOWN_TIMEOUT_MS,
            access_log: false,
            enable_http2: true,
            allow_precompiled: false,
            net_policy: WasiNetPolicy::DenyAll,
            tls_ca_certs: Vec::new(),
            cache_dir: None,
        })
        .unwrap_err();
        assert!(
            ro_err.contains("failed to preopen") && ro_err.contains("/ro"),
            "unexpected error for nonexistent --ro-dir: {ro_err}"
        );

        // Nonexistent --tls-cert / --tls-key files are rejected upfront before binding.
        let tls_err = serve_cli(ServeOptions {
            addr: "127.0.0.1:0".to_owned(),
            workers: 2,
            tls_cert: Some(missing.join("cert.pem")),
            tls_key: Some(missing.join("key.pem")),
            component: PathBuf::from("unused.wasm"),
            mounts: Vec::new(),
            envs: Vec::new(),
            plugs: Vec::new(),
            spectre: false,
            pooling: false,
            pooling_max_instances: None,
            fuel: None,
            epoch_ms: None,
            shutdown_timeout_ms: DEFAULT_SHUTDOWN_TIMEOUT_MS,
            access_log: false,
            enable_http2: true,
            allow_precompiled: false,
            net_policy: WasiNetPolicy::DenyAll,
            tls_ca_certs: Vec::new(),
            cache_dir: None,
        })
        .unwrap_err();
        assert!(
            tls_err.contains("TLS") || tls_err.contains("cert.pem"),
            "unexpected error for nonexistent TLS cert/key: {tls_err}"
        );

        // Corrupt PEM TLS credentials MUST be rejected upfront before reading the component or
        // binding/printing the serving banner.
        let bad_tls_dir =
            std::env::temp_dir().join(format!("wtime_run_bad_tls_pem_{}", std::process::id()));
        let _ = fs::remove_dir_all(&bad_tls_dir);
        fs::create_dir_all(&bad_tls_dir).unwrap();
        let bad_cert = bad_tls_dir.join("bad_cert.pem");
        let bad_key = bad_tls_dir.join("bad_key.pem");
        fs::write(&bad_cert, b"not a valid pem certificate").unwrap();
        fs::write(&bad_key, b"not a valid pem private key").unwrap();
        let bad_pem_err = serve_cli(ServeOptions {
            addr: "127.0.0.1:0".to_owned(),
            workers: 1,
            tls_cert: Some(bad_cert),
            tls_key: Some(bad_key),
            component: missing.join("never_read.wasm"),
            mounts: Vec::new(),
            envs: Vec::new(),
            plugs: Vec::new(),
            spectre: false,
            pooling: false,
            pooling_max_instances: None,
            fuel: None,
            epoch_ms: None,
            shutdown_timeout_ms: DEFAULT_SHUTDOWN_TIMEOUT_MS,
            access_log: false,
            enable_http2: true,
            allow_precompiled: false,
            net_policy: WasiNetPolicy::DenyAll,
            tls_ca_certs: Vec::new(),
            cache_dir: None,
        })
        .unwrap_err();
        let _ = fs::remove_dir_all(&bad_tls_dir);
        assert!(
            bad_pem_err.contains("TLS") || bad_pem_err.contains("PEM"),
            "expected upfront TLS validation error before component read, got: {bad_pem_err}"
        );
    }

    #[test]
    fn parses_compile_allow_precompiled_and_no_http2_flags() {
        let comp = parse_args(s(&[
            "compile",
            "--fuel",
            "--epoch",
            "--spectre",
            "--cache-dir",
            "/tmp/cache",
            "in.wasm",
            "-o",
            "out.cwasm",
        ]))
        .unwrap();
        let ParseAction::Compile(comp_opts) = comp else {
            panic!("expected Compile");
        };
        assert!(comp_opts.fuel);
        assert!(comp_opts.epoch);
        assert!(comp_opts.spectre);
        assert_eq!(comp_opts.cache_dir, Some(PathBuf::from("/tmp/cache")));
        assert_eq!(comp_opts.input, PathBuf::from("in.wasm"));
        assert_eq!(comp_opts.output, PathBuf::from("out.cwasm"));

        let comp2 = parse_args(s(&[
            "compile",
            "--epoch-ms=250",
            "--output=out2.cwasm",
            "app.wasm",
        ]))
        .unwrap();
        let ParseAction::Compile(comp2_opts) = comp2 else {
            panic!("expected Compile");
        };
        assert!(!comp2_opts.fuel);
        assert!(comp2_opts.epoch);
        assert_eq!(comp2_opts.output, PathBuf::from("out2.cwasm"));
        assert_eq!(comp2_opts.input, PathBuf::from("app.wasm"));

        assert!(matches!(
            parse_args(s(&["compile", "--help"])).unwrap(),
            ParseAction::Help
        ));
        assert!(parse_args(s(&["compile", "in.wasm"])).is_err());
        assert!(parse_args(s(&["compile", "-o", "out.cwasm"])).is_err());
        assert!(parse_args(s(&["compile", "--unknown", "in.wasm", "-o", "out.cwasm"])).is_err());

        let run_pre = parse_args(s(&["--allow-precompiled", "app.cwasm"])).unwrap();
        let ParseAction::Run(run_pre_opts) = run_pre else {
            panic!("expected Run");
        };
        assert!(run_pre_opts.allow_precompiled);

        let serve_flags = parse_args(s(&[
            "serve",
            "--no-http2",
            "--allow-precompiled",
            "handler.cwasm",
        ]))
        .unwrap();
        let ParseAction::Serve(serve_opts) = serve_flags else {
            panic!("expected Serve");
        };
        assert!(!serve_opts.enable_http2);
        assert!(serve_opts.allow_precompiled);

        let serve_default = parse_args(s(&["serve", "handler.wasm"])).unwrap();
        let ParseAction::Serve(serve_def_opts) = serve_default else {
            panic!("expected Serve");
        };
        assert!(serve_def_opts.enable_http2);
        assert!(!serve_def_opts.allow_precompiled);

        // Bare `--epoch-ms` in compile mode must not consume the input filename.
        let comp_bare =
            parse_args(s(&["compile", "--epoch-ms", "in.wasm", "-o", "out.cwasm"])).unwrap();
        let ParseAction::Compile(comp_bare_opts) = comp_bare else {
            panic!("expected Compile");
        };
        assert!(comp_bare_opts.epoch);
        assert_eq!(comp_bare_opts.input, PathBuf::from("in.wasm"));
        assert_eq!(comp_bare_opts.output, PathBuf::from("out.cwasm"));

        // Valued `--epoch-ms 500` in compile mode still works cleanly.
        let comp_val = parse_args(s(&[
            "compile",
            "--epoch-ms",
            "500",
            "in.wasm",
            "-o",
            "out.cwasm",
        ]))
        .unwrap();
        let ParseAction::Compile(comp_val_opts) = comp_val else {
            panic!("expected Compile");
        };
        assert!(comp_val_opts.epoch);
        assert_eq!(comp_val_opts.input, PathBuf::from("in.wasm"));
        assert_eq!(comp_val_opts.output, PathBuf::from("out.cwasm"));
    }

    #[test]
    fn write_file_atomically_overwrites_cleanly_and_leaves_no_temp_files() {
        let dir =
            std::env::temp_dir().join(format!("wtime-atomic-write-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("artifact.cwasm");

        write_file_atomically(&target, b"first-version").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first-version");

        write_file_atomically(&target, b"second-version").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second-version");

        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "no leftover temp files should remain");
        let _ = fs::remove_dir_all(&dir);
    }
}
