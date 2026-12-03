//! Native WASI Preview 1 command runner powered by `wtime-aot-host` and `wtime-wasi-host`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use wtime_aot_host::{Config, Engine, Linker, Module, Store};
use wtime_wasi_host::{
    DirPerms, FilePerms, WasiHostCtx, WasiHostCtxBuilder, add_to_linker, run_wasi_start,
};

#[derive(Debug, PartialEq, Eq)]
struct DirMount {
    host: PathBuf,
    guest: String,
    read_only: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct CliOptions {
    mounts: Vec<DirMount>,
    envs: Vec<(String, String)>,
    spectre: bool,
    fuel: Option<u64>,
    epoch_ms: Option<u64>,
    module: PathBuf,
    guest_args: Vec<String>,
}

enum ParseAction {
    Run(CliOptions),
    Help,
    Version,
}

const USAGE: &str = "\
Usage: wtime-wasi-run [OPTIONS] <module.wasm> [-- args...]

Run a WASI Preview 1 WebAssembly command module natively via wtime-aot-host
with an OS handle-relative confined filesystem sandbox.

Options:
  --dir HOST[::GUEST]     Preopen HOST directory read/write at GUEST (default: HOST)
  --ro-dir HOST[::GUEST]  Preopen HOST directory read-only at GUEST (default: HOST)
  --env K=V               Expose environment variable K=V to the guest
  --spectre               Enable Spectre v1 bounds-clamping and speculation barriers
  --fuel N                Enable Store fuel and supply N fuel units
  --epoch-ms N            Interrupt guest execution after N milliseconds via epoch deadline
  -h, --help              Print this help message
  -V, --version           Print version information
";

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

fn parse_env(spec: &str) -> Result<(String, String), String> {
    let Some((k, v)) = spec.split_once('=') else {
        return Err(format!("expected KEY=VALUE for --env, got `{spec}`"));
    };
    if k.is_empty() {
        return Err(format!("empty variable name in --env `{spec}`"));
    }
    Ok((k.to_owned(), v.to_owned()))
}

fn parse_u64_flag(flag: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer `{raw}` for {flag}"))
}

fn parse_args<I>(args: I) -> Result<ParseAction, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut mounts = Vec::new();
    let mut envs = Vec::new();
    let mut spectre = false;
    let mut fuel = None;
    let mut epoch_ms = None;
    let mut module: Option<PathBuf> = None;
    let mut guest_args = Vec::new();

    while let Some(arg) = iter.next() {
        if module.is_some() {
            if guest_args.is_empty() && arg == "--" {
                guest_args.extend(iter);
                break;
            }
            guest_args.push(arg);
            guest_args.extend(iter);
            break;
        }

        if arg == "-h" || arg == "--help" {
            return Ok(ParseAction::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(ParseAction::Version);
        }
        if arg == "--" {
            let Some(m) = iter.next() else {
                return Err("missing <module.wasm> after `--`".to_owned());
            };
            module = Some(PathBuf::from(m));
            continue;
        }
        if arg == "--spectre" {
            spectre = true;
            continue;
        }
        if arg == "--dir" {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --dir".to_owned())?;
            mounts.push(parse_mount(&val, false)?);
            continue;
        }
        if let Some(val) = arg.strip_prefix("--dir=") {
            mounts.push(parse_mount(val, false)?);
            continue;
        }
        if arg == "--ro-dir" {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --ro-dir".to_owned())?;
            mounts.push(parse_mount(&val, true)?);
            continue;
        }
        if let Some(val) = arg.strip_prefix("--ro-dir=") {
            mounts.push(parse_mount(val, true)?);
            continue;
        }
        if arg == "--env" {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --env".to_owned())?;
            envs.push(parse_env(&val)?);
            continue;
        }
        if let Some(val) = arg.strip_prefix("--env=") {
            envs.push(parse_env(val)?);
            continue;
        }
        if arg == "--fuel" {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --fuel".to_owned())?;
            fuel = Some(parse_u64_flag("--fuel", &val)?);
            continue;
        }
        if let Some(val) = arg.strip_prefix("--fuel=") {
            fuel = Some(parse_u64_flag("--fuel", val)?);
            continue;
        }
        if arg == "--epoch-ms" {
            let val = iter
                .next()
                .ok_or_else(|| "missing value for --epoch-ms".to_owned())?;
            epoch_ms = Some(parse_u64_flag("--epoch-ms", &val)?);
            continue;
        }
        if let Some(val) = arg.strip_prefix("--epoch-ms=") {
            epoch_ms = Some(parse_u64_flag("--epoch-ms", val)?);
            continue;
        }
        if arg.starts_with('-') {
            return Err(format!("unknown option `{arg}`"));
        }
        module = Some(PathBuf::from(arg));
    }

    let Some(module) = module else {
        return Err("missing <module.wasm> argument".to_owned());
    };

    Ok(ParseAction::Run(CliOptions {
        mounts,
        envs,
        spectre,
        fuel,
        epoch_ms,
        module,
        guest_args,
    }))
}

struct EpochTimerGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl EpochTimerGuard {
    fn start(engine: Engine, timeout_ms: u64) -> Self {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_state = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let (lock, cvar) = &*worker_state;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
            let (guard, result) = cvar
                .wait_timeout(guard, Duration::from_millis(timeout_ms))
                .unwrap_or_else(|e| e.into_inner());
            if !*guard && result.timed_out() {
                engine.increment_epoch();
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

fn run_cli(opts: CliOptions) -> Result<i32, String> {
    let wasm_bytes = fs::read(&opts.module)
        .map_err(|e| format!("failed to read `{}`: {e}", opts.module.display()))?;

    let mut config = Config::new();
    if opts.spectre {
        config.spectre_mitigations(true);
    }
    if opts.fuel.is_some() {
        config.consume_fuel(true);
    }
    if opts.epoch_ms.is_some() {
        config.epoch_interruption(true);
    }

    let engine = Engine::new(&config).map_err(|e| format!("failed to create Engine: {e}"))?;
    let module = Module::new(&engine, &wasm_bytes)
        .map_err(|e| format!("failed to compile `{}`: {e}", opts.module.display()))?;

    let mut linker = Linker::new(&engine);
    add_to_linker(&mut linker, |ctx: &mut WasiHostCtx| ctx)
        .map_err(|e| format!("failed to register WASI Preview 1 imports: {e}"))?;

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

    let mut store = Store::new(&engine, builder.build());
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

    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| format!("failed to instantiate module: {e:?}"))?;

    run_wasi_start(&mut store, &instance, |ctx| ctx)
        .map_err(|e| format!("guest execution failed: {e:?}"))
}

fn main() -> ExitCode {
    match parse_args(env::args().skip(1)) {
        Ok(ParseAction::Help) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(ParseAction::Version) => {
            println!("wtime-wasi-run {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(ParseAction::Run(opts)) => match run_cli(opts) {
            Ok(code) => ExitCode::from((code & 0xff) as u8),
            Err(msg) => {
                eprintln!("wtime-wasi-run: {msg}");
                ExitCode::from(1)
            }
        },
        Err(msg) => {
            eprintln!("wtime-wasi-run: {msg}\n\n{USAGE}");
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
    }

    #[test]
    fn rejects_invalid_flags() {
        assert!(parse_args(s(&["--env", "MISSING_EQUALS", "app.wasm"])).is_err());
        assert!(parse_args(s(&["--fuel", "notanumber", "app.wasm"])).is_err());
        assert!(parse_args(s(&["--unknown", "app.wasm"])).is_err());
        assert!(parse_args(s(&[])).is_err());
    }

    #[test]
    fn parses_windows_drive_letter_mounts() {
        let m = parse_mount(r"C:\sandbox\work::/work", false).unwrap();
        assert_eq!(m.host, PathBuf::from(r"C:\sandbox\work"));
        assert_eq!(m.guest, "/work");
        assert!(!m.read_only);

        let ro = parse_mount(r"D:\data::/data", true).unwrap();
        assert_eq!(ro.host, PathBuf::from(r"D:\data"));
        assert_eq!(ro.guest, "/data");
        assert!(ro.read_only);
    }
}
