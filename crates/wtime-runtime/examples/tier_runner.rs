#![forbid(unsafe_code)]
//! Multi-tier differential execution harness for `Decoded`, `Register`, and `Compact` tiers.
//!
//! Invoked directly or by `tools/checks/fuzz_tiers.py`.
//!
//! Usage:
//! - Single module: `tier_runner <wasm_path> [export_name] [--fuel N]`
//! - Batch mode:    `tier_runner --batch` (reads `<wasm_path>\t<export_name>\t<fuel_or_none>` per line)

use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use wtime_runtime::{
    Config, Engine, ExecutionPolicy, External, ExternalType, FeatureSet, Instance, Linker, Module,
    RefValue, RunOutcome, Store, Value,
};

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_value(v: &Value) -> String {
    match *v {
        Value::I32(n) => format!("i32:{n}"),
        Value::I64(n) => format!("i64:{n}"),
        Value::F32(bits) => format!("f32:{bits:#010x}"),
        Value::F64(bits) => format!("f64:{bits:#018x}"),
        Value::V128(raw) => {
            let mut s = String::from("v128:0x");
            for b in raw.0 {
                s.push_str(&format!("{b:02x}"));
            }
            s
        }
        Value::Ref(r) => match r {
            RefValue::Null(h) => format!("null:{h:?}"),
            RefValue::I31(n) => format!("i31:{n}"),
            RefValue::ExternI31(n) => format!("ext_i31:{n}"),
            RefValue::Gc(_) => String::from("gc"),
            RefValue::ExternGc(_) => String::from("ext_gc"),
            RefValue::Func(_) => String::from("func"),
            RefValue::Exn(_) => String::from("exn"),
            RefValue::Extern(_) => String::from("extern"),
            RefValue::InternalExtern(_) => String::from("int_extern"),
        },
    }
}

type MemoryHash = (String, usize, u64);
type GlobalVal = (String, String);

#[derive(Debug, PartialEq, Eq)]
struct TierResult {
    kind: &'static str,
    values: Vec<String>,
    err_kind: Option<String>,
    trap_code: Option<String>,
    message: Option<String>,
    backtrace: Vec<String>,
    memories: Vec<MemoryHash>,
    globals: Vec<GlobalVal>,
}

fn fnv1a64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn capture_exported_state(
    store: &Store,
    module: &Module,
    instance: Instance,
) -> (Vec<MemoryHash>, Vec<GlobalVal>) {
    const CHUNK: usize = 1024 * 1024;
    let mut memories = Vec::new();
    let mut globals = Vec::new();
    for (name, _, _) in module.exports() {
        let Ok(ext) = instance.export(store, name) else {
            continue;
        };
        match ext {
            External::Memory(m) => {
                let Ok(ExternalType::Memory(ty)) = store.external_type(External::Memory(m)) else {
                    continue;
                };
                let byte_len = ty
                    .limits
                    .min
                    .checked_shl(u32::from(ty.page_size_log2))
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0);
                let mut hash = 0xcbf2_9ce4_8422_2325u64;
                let mut off = 0usize;
                while off < byte_len {
                    let take = (byte_len - off).min(CHUNK);
                    if let Ok(chunk) = store.read_memory(m, off as u64, take) {
                        hash = fnv1a64_update(hash, &chunk);
                    } else {
                        break;
                    }
                    off += take;
                }
                memories.push((name.to_string(), byte_len, hash));
            }
            External::Global(g) => {
                if let Ok(val) = store.get_global(g) {
                    globals.push((name.to_string(), format_value(&val)));
                }
            }
            _ => {}
        }
    }
    memories.sort_by(|a, b| a.0.cmp(&b.0));
    globals.sort_by(|a, b| a.0.cmp(&b.0));
    (memories, globals)
}

impl TierResult {
    fn to_json(&self) -> String {
        let vals: Vec<String> = self.values.iter().map(|v| json_escape(v)).collect();
        let bt: Vec<String> = self.backtrace.iter().map(|b| json_escape(b)).collect();
        let mems: Vec<String> = self
            .memories
            .iter()
            .map(|(name, len, hash)| {
                format!(
                    "{{\"name\":{},\"len\":{},\"hash\":\"{:#018x}\"}}",
                    json_escape(name),
                    len,
                    hash
                )
            })
            .collect();
        let globs: Vec<String> = self
            .globals
            .iter()
            .map(|(name, val)| {
                format!(
                    "{{\"name\":{},\"value\":{}}}",
                    json_escape(name),
                    json_escape(val)
                )
            })
            .collect();
        let err_kind = self
            .err_kind
            .as_deref()
            .map_or_else(|| "null".to_string(), json_escape);
        let trap_code = self
            .trap_code
            .as_deref()
            .map_or_else(|| "null".to_string(), json_escape);
        let msg = self
            .message
            .as_deref()
            .map_or_else(|| "null".to_string(), json_escape);
        format!(
            "{{\"kind\":{},\"values\":[{}],\"err_kind\":{},\"trap_code\":{},\"message\":{},\"backtrace\":[{}],\"memories\":[{}],\"globals\":[{}]}}",
            json_escape(self.kind),
            vals.join(","),
            err_kind,
            trap_code,
            msg,
            bt.join(","),
            mems.join(","),
            globs.join(","),
        )
    }
}

fn run_tier(policy: ExecutionPolicy, bytes: &[u8], export: &str, fuel: Option<u64>) -> TierResult {
    let mut cfg = Config {
        features: FeatureSet::all_phase3_core(),
        ..Default::default()
    };
    cfg.limits.fuel = fuel;
    let engine = match Engine::with_execution_policy(cfg, policy) {
        Ok(e) => e,
        Err(e) => {
            return TierResult {
                kind: "engine-error",
                values: Vec::new(),
                err_kind: Some(format!("{:?}", e.kind)),
                trap_code: e.trap_code.map(|t| format!("{t:?}")),
                message: Some(e.message),
                backtrace: Vec::new(),
                memories: Vec::new(),
                globals: Vec::new(),
            };
        }
    };
    let module = match engine.compile(bytes) {
        Ok(m) => m,
        Err(e) => {
            return TierResult {
                kind: "compile-error",
                values: Vec::new(),
                err_kind: Some(format!("{:?}", e.kind)),
                trap_code: e.trap_code.map(|t| format!("{t:?}")),
                message: Some(e.message),
                backtrace: Vec::new(),
                memories: Vec::new(),
                globals: Vec::new(),
            };
        }
    };
    let mut store = Store::new(&engine);
    let instance = match Linker::new(&engine).instantiate(&mut store, &module) {
        Ok(ins) => ins,
        Err(e) => {
            let bt = e
                .backtrace()
                .iter()
                .map(|f| {
                    f.func_name
                        .clone()
                        .unwrap_or_else(|| format!("#{}", f.func_index))
                })
                .collect();
            return TierResult {
                kind: "instantiate-error",
                values: Vec::new(),
                err_kind: Some(format!("{:?}", e.kind)),
                trap_code: e.trap_code.map(|t| format!("{t:?}")),
                message: Some(e.message),
                backtrace: bt,
                memories: Vec::new(),
                globals: Vec::new(),
            };
        }
    };
    let func = match instance.export(&store, export) {
        Ok(External::Func(f)) => f,
        _ => {
            return TierResult {
                kind: "missing-export",
                values: Vec::new(),
                err_kind: Some("Host".to_string()),
                trap_code: None,
                message: Some(format!("missing exported function `{export}`")),
                backtrace: Vec::new(),
                memories: Vec::new(),
                globals: Vec::new(),
            };
        }
    };
    let outcome = store.invoke(func, &[]);
    let (memories, globals) = capture_exported_state(&store, &module, instance);
    match outcome {
        Ok(RunOutcome::Returned(vals)) => TierResult {
            kind: "returned",
            values: vals.iter().map(format_value).collect(),
            err_kind: None,
            trap_code: None,
            message: None,
            backtrace: Vec::new(),
            memories,
            globals,
        },
        Ok(RunOutcome::Exception(ex)) => {
            let payload = store
                .exception_payload(ex)
                .map(|p| p.iter().map(format_value).collect())
                .unwrap_or_default();
            TierResult {
                kind: "exception",
                values: payload,
                err_kind: None,
                trap_code: None,
                message: None,
                backtrace: Vec::new(),
                memories,
                globals,
            }
        }
        Ok(RunOutcome::Suspended { .. }) => TierResult {
            kind: "suspended",
            values: Vec::new(),
            err_kind: None,
            trap_code: None,
            message: None,
            backtrace: Vec::new(),
            memories,
            globals,
        },
        Err(e) => {
            let bt = e
                .backtrace()
                .iter()
                .map(|f| {
                    f.func_name
                        .clone()
                        .unwrap_or_else(|| format!("#{}", f.func_index))
                })
                .collect();
            TierResult {
                kind: "error",
                values: Vec::new(),
                err_kind: Some(format!("{:?}", e.kind)),
                trap_code: e.trap_code.map(|t| format!("{t:?}")),
                message: Some(e.message),
                backtrace: bt,
                memories,
                globals,
            }
        }
    }
}

fn enabled_tiers() -> Vec<(&'static str, ExecutionPolicy)> {
    #[allow(unused_mut)]
    let mut tiers = vec![("decoded", ExecutionPolicy::Decoded)];
    #[cfg(feature = "register-executor")]
    tiers.push(("register", ExecutionPolicy::Register));
    #[cfg(feature = "compact-executor")]
    tiers.push(("compact", ExecutionPolicy::Compact));
    #[cfg(feature = "execution-reference")]
    tiers.push(("reference", ExecutionPolicy::Reference));
    tiers
}

fn evaluate_case(path: &str, export: &str, fuel: Option<u64>) -> (bool, String) {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            let line = format!(
                "{{\"status\":\"io-error\",\"path\":{},\"message\":{}}}",
                json_escape(path),
                json_escape(&e.to_string()),
            );
            return (false, line);
        }
    };
    let tiers = enabled_tiers();
    let base = run_tier(ExecutionPolicy::Decoded, &bytes, export, fuel);
    let mut mismatches = Vec::new();
    let mut tier_names = Vec::with_capacity(tiers.len());
    for (name, policy) in &tiers {
        tier_names.push(json_escape(name));
        if *policy == ExecutionPolicy::Decoded {
            continue;
        }
        let got = run_tier(*policy, &bytes, export, fuel);
        if got != base {
            mismatches.push(format!(
                "{{\"tier\":{},\"got\":{}}}",
                json_escape(name),
                got.to_json()
            ));
        }
    }
    let ok = mismatches.is_empty();
    let status = if !ok {
        "mismatch"
    } else if base.kind == "compile-error" {
        "compile-error"
    } else {
        "ok"
    };
    let line = format!(
        "{{\"status\":{},\"tiers\":[{}],\"decoded\":{},\"mismatches\":[{}]}}",
        json_escape(status),
        tier_names.join(","),
        base.to_json(),
        mismatches.join(","),
    );
    (ok, line)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--batch") {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let mut all_ok = true;
        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parts: Vec<&str> = trimmed.split('\t').collect();
            let path = parts[0];
            let export = parts.get(1).copied().unwrap_or("run");
            let fuel = parts
                .get(2)
                .copied()
                .filter(|s| !s.is_empty() && *s != "none")
                .and_then(|s| s.parse::<u64>().ok());
            let (ok, json) = evaluate_case(path, export, fuel);
            if !ok {
                all_ok = false;
            }
            if writeln!(out, "{json}").is_err() {
                return ExitCode::from(1);
            }
        }
        return if all_ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        };
    }

    if args.is_empty() {
        eprintln!("usage: tier_runner <wasm_path> [export_name] [--fuel N] | --batch");
        return ExitCode::from(1);
    }
    let path = &args[0];
    let mut export = "run";
    let mut fuel = None;
    let mut i = 1usize;
    while i < args.len() {
        if args[i] == "--fuel" {
            if let Some(v) = args.get(i + 1) {
                fuel = v.parse::<u64>().ok();
                i += 2;
                continue;
            }
        } else {
            export = &args[i];
        }
        i += 1;
    }
    let (ok, json) = evaluate_case(path, export, fuel);
    println!("{json}");
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}
