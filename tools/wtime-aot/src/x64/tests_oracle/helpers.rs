use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use wtime_runtime::{Config, Engine, External, Linker, RunOutcome, Store, Value};
use wtime_types::{ErrorKind, FuncType, TrapCode, ValType};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::x64::lower::TargetIsa;
use crate::x64::module::{x64_validate_features, x64_validate_limits};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::x64::{X64CompileOptions, compile_wasm_to_x64_so};

struct OracleDriver {
    _dir: crate::build::TestTempRoot,
    bin: PathBuf,
}

static ORACLE_DRIVER: OnceLock<Option<OracleDriver>> = OnceLock::new();

pub(in crate::x64) fn get_oracle_driver() -> Option<&'static Path> {
    ORACLE_DRIVER
        .get_or_init(|| {
            let require = std::env::var_os("WTIME_AOT_REQUIRE_NATIVE_TESTS").is_some_and(|v| v == "1");
            let cc = match crate::cgen::detect_cc_with_deadline("native", None, None) {
                Ok(cc) => cc,
                Err(e) if require => panic!("WTIME_AOT_REQUIRE_NATIVE_TESTS=1 is set, but C compiler probe failed: {e}"),
                Err(_) => return None,
            };
            let root = crate::build::create_fresh_test_root("wtime-aot-x64-oracle-drv");
            let c_path = root.0.join("oracle_driver.c");
            let bin = root.0.join("oracle_driver");
            crate::build::assert_inside_test_root(&root.0, &c_path);
            crate::build::assert_inside_test_root(&root.0, &bin);
            fs::write(&c_path, ORACLE_DRIVER_C).expect("write native oracle driver");
            let st = Command::new(&cc.cc_path)
                .args(["-O1", "-o"])
                .arg(&bin)
                .arg(&c_path)
                .args(["-ldl", "-lm"])
                .status()
                .expect("start C compiler for native oracle driver");
            if !st.success() {
                if require {
                    panic!("WTIME_AOT_REQUIRE_NATIVE_TESTS=1 is set, but oracle driver compilation failed ({st})");
                }
                return None;
            }
            Some(OracleDriver { _dir: root, bin })
        })
        .as_ref()
        .map(|d| d.bin.as_path())
}

const ORACLE_DRIVER_C: &str = r#"
#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <stddef.h>
#include <string.h>
#include <dlfcn.h>
#include <fenv.h>

typedef int32_t (*host_fn_t)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
typedef void *(*fn_new)(void *, host_fn_t, uint64_t, uint8_t *);
typedef void (*fn_drop)(void *);
typedef int32_t (*fn_call_export)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
typedef void (*fn_mem_data)(void *, uint8_t **, size_t *);
typedef int32_t (*fn_get_global)(void *, const uint8_t *, size_t, uint64_t *, uint8_t *);
typedef int32_t (*fn_set_global)(void *, const uint8_t *, size_t, uint64_t);
typedef int32_t (*fn_bind_ro)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*fn_bind_rw)(void *, uint32_t, uint8_t *, size_t);

typedef struct {
    uint32_t idx;
    uint64_t tok;
    uint64_t arg;
} HostLogEntry;

typedef struct {
    HostLogEntry log[256];
    size_t count;
} HostState;

static int32_t oracle_host_cb(void *u, void *ac, uint32_t idx, uint64_t tok, uint64_t arg, uint64_t *res) {
    (void)ac;
    HostState *hs = (HostState *)u;
    if (hs->count < 256) {
        hs->log[hs->count].idx = idx;
        hs->log[hs->count].tok = tok;
        hs->log[hs->count].arg = arg;
        hs->count++;
    }
    // Import index 1 fails the host call intentionally to test TRAP_HOST (19) parity!
    if (idx == 1) {
        return 1;
    }
    if (res) {
        *res = (arg ^ 0x55ULL) + (uint64_t)idx * 1000ULL;
    }
    return 0;
}

// A minimal Store embedder exercises the generated Store entry, bump probe and
// collector callback ABI. The callback commits more space in a fixed arena.
typedef struct {
    uint32_t version, flags;
    size_t ctx_size;
    const uint8_t *guest_start, *guest_end, *safepoints, *rodata, *metadata;
    size_t metadata_size;
    const void *init;
    const int32_t *defs, *host_tramps, *export_tramps;
} StoreDesc;
typedef uint32_t (*store_invoke)(void *, const void *, const uint64_t *, uint64_t *);
static _Alignas(16) uint8_t store_state[224], nursery[65536], memory[65536];
static unsigned collect_count;
static void put_word(void *base, size_t offset, uintptr_t word) {
    memcpy((uint8_t *)base + offset, &word, sizeof(word));
}
static uint32_t grow_nursery(void *store, uint64_t size, const void *safepoint) {
    uintptr_t cursor;
    memcpy(&cursor, store, sizeof(cursor));
    uintptr_t end = (uintptr_t)nursery + sizeof(nursery);
    if (!safepoint || cursor > end || size > end - cursor) return 12;
    uintptr_t limit = (cursor + size + 511) & ~(uintptr_t)511;
    put_word(store, 8, limit < end ? limit : end);
    collect_count++;
    return 0;
}
static int run_store(void *dl) {
    typedef void (*get_desc)(StoreDesc *);
    get_desc get = (get_desc)dlsym(dl, "wt_store_get_desc");
    if (!get) return 10;
    StoreDesc desc = {0};
    get(&desc);
    if (!desc.safepoints || !desc.defs || !desc.export_tramps || desc.ctx_size < 256) return 11;
    void *ctx = calloc(1, desc.ctx_size);
    if (!ctx) return 12;
    uint64_t mem_desc[] = {(uintptr_t)memory, sizeof(memory), 1, 0};
    uint64_t mem_desc_ptr = (uintptr_t)mem_desc;
    uint32_t type_headers[16] = {0};
    uint32_t interrupt = 0;
    put_word(ctx, 0, (uintptr_t)memory);
    put_word(ctx, 24, (uintptr_t)mem_desc);
    put_word(ctx, 144, (uintptr_t)store_state);
    put_word(ctx, 152, (uintptr_t)type_headers);
    put_word(ctx, 168, (uintptr_t)&mem_desc_ptr);
    put_word(ctx, 216, (uintptr_t)&interrupt);
    put_word(store_state, 0, (uintptr_t)nursery);
    put_word(store_state, 8, (uintptr_t)nursery); // Force the first GC slow path.
    put_word(store_state, 136, (uintptr_t)grow_nursery);

    printf("TEXT %zu\n", (size_t)(desc.guest_end - desc.guest_start));
    unsigned ordinal;
    unsigned long long input;
    while (scanf("%u %llx", &ordinal, &input) == 2) {
        const void *entry = (const uint8_t *)desc.defs + desc.defs[ordinal];
        // All exports share the same (i32)->i32 signature.
        store_invoke invoke = (store_invoke)((const uint8_t *)desc.export_tramps + desc.export_tramps[0]);
        uint64_t arg = input, result = 0xdeadbeefcafebabeULL;
        uint32_t trap = invoke(ctx, entry, &arg, &result);
        printf("%u %016llx\n", trap, (unsigned long long)result);
    }
    free(ctx);
    return collect_count > 1 ? 0 : 13;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    const int store_mode = argc > 2 && strcmp(argv[2], "--store") == 0;
    const int host_round_down = argc > 2 && !store_mode;
    if (host_round_down && fesetround(FE_DOWNWARD) != 0) return 5;
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 3; }
    if (store_mode) return run_store(dl);
    fn_new b_new = (fn_new)dlsym(dl, "wtime_aot_new");
    fn_drop b_drop = (fn_drop)dlsym(dl, "wtime_aot_drop");
    fn_call_export b_call = (fn_call_export)dlsym(dl, "wtime_aot_call_export");
    fn_mem_data b_mem = (fn_mem_data)dlsym(dl, "wtime_aot_mem_data");
    fn_get_global b_getg = (fn_get_global)dlsym(dl, "wtime_aot_get_global");
    fn_set_global b_setg = (fn_set_global)dlsym(dl, "wtime_aot_set_global");
    if (!b_new || !b_drop || !b_call || !b_mem || !b_getg || !b_setg) {
        fprintf(stderr, "missing export symbol\n");
        return 4;
    }

    HostState hs;
    memset(&hs, 0, sizeof(hs));
    uint8_t init_trap = 0;
    void *h = b_new(&hs, oracle_host_cb, 0, &init_trap);
    if (!h) {
        printf("NEW_FAIL %u\n", (unsigned)init_trap);
        dlclose(dl);
        return 0;
    }
    printf("NEW_OK\n");

    static uint8_t ro[65536], rw[65536];
    char line[512];
    while (fgets(line, sizeof(line), stdin)) {
        char cmd[32];
        if (sscanf(line, "%31s", cmd) != 1) continue;
        if (strcmp(cmd, "views") == 0) {
            fn_bind_ro bind_ro = (fn_bind_ro)dlsym(dl, "wtime_aot_bind_ro_memory");
            fn_bind_rw bind_rw = (fn_bind_rw)dlsym(dl, "wtime_aot_bind_rw_memory");
            for (size_t i = 0; i < sizeof(ro); i++) ro[i] = (uint8_t)(i * 13 + 19);
            if (!bind_ro || !bind_rw ||
                bind_ro(h, 1, ro, sizeof(ro)) || bind_rw(h, 2, rw, sizeof(rw))) return 7;
        } else if (strcmp(cmd, "call") == 0) {
            char name[128];
            unsigned long long arg = 0;
            if (sscanf(line, "%*s %127s %llx", name, &arg) != 2) continue;
            uint64_t res = 0xdeadbeefcafebabeULL;
            uint8_t tr = 0;
            hs.count = 0;
            int32_t rc = b_call(h, (const uint8_t *)name, strlen(name), (uint64_t)arg, &res, &tr);
            if (host_round_down && fegetround() != FE_DOWNWARD) return 6;
            printf("CALL %d %016llx %u %zu", rc, (unsigned long long)res, (unsigned)tr, hs.count);
            for (size_t i = 0; i < hs.count; i++) {
                printf(" %u:%016llx:%016llx", hs.log[i].idx,
                       (unsigned long long)hs.log[i].tok,
                       (unsigned long long)hs.log[i].arg);
            }
            printf("\n");
        } else if (strcmp(cmd, "getg") == 0) {
            char name[128];
            if (sscanf(line, "%*s %127s", name) != 1) continue;
            uint64_t val = 0;
            uint8_t kind = 255;
            int32_t rc = b_getg(h, (const uint8_t *)name, strlen(name), &val, &kind);
            printf("GLOBAL %d %u %016llx\n", rc, (unsigned)kind, (unsigned long long)val);
        } else if (strcmp(cmd, "mem") == 0) {
            unsigned long off = 0, len = 0;
            if (sscanf(line, "%*s %lu %lu", &off, &len) != 2) continue;
            uint8_t *mp = NULL;
            size_t ml = 0;
            b_mem(h, &mp, &ml);
            printf("MEM %zu ", ml);
            if (mp && off + len <= ml) {
                for (unsigned long i = 0; i < len; i++) {
                    printf("%02x", (unsigned)mp[off + i]);
                }
            }
            printf("\n");
        }
    }

    b_drop(h);
    dlclose(dl);
    return 0;
}
"#;

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(super) enum ArgSpec {
    None,
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
}

impl ArgSpec {
    pub(super) fn to_u64(self) -> u64 {
        match self {
            ArgSpec::None => 0,
            ArgSpec::I32(v) => u64::from(v as u32),
            ArgSpec::I64(v) => v as u64,
            ArgSpec::F32(b) => u64::from(b),
            ArgSpec::F64(b) => b,
        }
    }
    fn to_wtime_args(self) -> Vec<Value> {
        match self {
            ArgSpec::None => vec![],
            ArgSpec::I32(v) => vec![Value::I32(v)],
            ArgSpec::I64(v) => vec![Value::I64(v)],
            ArgSpec::F32(b) => vec![Value::F32(b)],
            ArgSpec::F64(b) => vec![Value::F64(b)],
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub(super) enum RetMode {
    Exact,
    /// Arithmetic-NaN suite: if interpreter returns NaN, x64 must return a quiet/arithmetic NaN
    /// of the same float width; non-NaN values must still match bit-for-bit!
    ArithNanF32,
    ArithNanF64,
}

#[derive(Clone, Debug)]
pub(super) struct OracleCall {
    pub(super) export: String,
    pub(super) arg: ArgSpec,
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    pub(super) ret_mode: RetMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Ok(u64),
    Trap(u8),
}

fn wtime_err_to_trap(err: &wtime_types::Error) -> u8 {
    match (err.kind, err.trap_code) {
        (ErrorKind::Host, _) => 19,
        (ErrorKind::ResourceLimit, _) => 12,
        (_, Some(TrapCode::Unreachable)) => 1,
        (_, Some(TrapCode::MemoryOutOfBounds)) => 2,
        (_, Some(TrapCode::TableOutOfBounds)) => 3,
        (_, Some(TrapCode::IndirectCallTypeMismatch | TrapCode::NullReference)) => 4,
        (_, Some(TrapCode::IntegerDivisionByZero)) => 5,
        (_, Some(TrapCode::IntegerOverflow)) => 6,
        (_, Some(TrapCode::InvalidConversionToInteger)) => 7,
        (_, Some(TrapCode::UnalignedAtomic)) => 13,
        (_, Some(TrapCode::Other)) if err.message.contains("unaligned") => 13,
        (_, Some(TrapCode::Other)) if err.message.contains("shared memory") => 1,
        (_, Some(TrapCode::Other)) if err.message.contains("cast failed") => 4,
        (_, Some(TrapCode::Other)) if err.message.contains("length overflow") => 2,
        _ => panic!("unexpected wtime-runtime error: {err:?}"),
    }
}

fn val_to_u64(v: Value) -> u64 {
    match v {
        Value::I32(x) => u64::from(x as u32),
        Value::I64(x) => x as u64,
        Value::F32(b) => u64::from(b),
        Value::F64(b) => b,
        Value::Ref(_) => 0,
        Value::V128(_) => panic!("v128 should be wrapped via scalar/memory export"),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn is_f32_nan(bits: u32) -> bool {
    (bits & 0x7f80_0000) == 0x7f80_0000 && (bits & 0x007f_ffff) != 0
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn is_f32_qnan(bits: u32) -> bool {
    (bits & 0x7fc0_0000) == 0x7fc0_0000
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn is_f64_nan(bits: u64) -> bool {
    (bits & 0x7ff0_0000_0000_0000) == 0x7ff0_0000_0000_0000 && (bits & 0x000f_ffff_ffff_ffff) != 0
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn is_f64_qnan(bits: u64) -> bool {
    (bits & 0x7ff8_0000_0000_0000) == 0x7ff8_0000_0000_0000
}

type CallbackEvent = (u32, u64, u64);

#[derive(Clone, Debug)]
pub(super) struct RunTrace {
    pub(super) outcomes: Vec<(Outcome, Vec<CallbackEvent>)>,
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    globals: Vec<(String, u64)>,
    pub(super) mem_slices: Vec<(usize, Vec<u8>)>,
}

pub(super) fn run_wtime_oracle(
    wasm: &[u8],
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
) -> RunTrace {
    run_wtime_oracle_with_views(wasm, calls, check_globals, check_mem, false)
}

fn run_wtime_oracle_with_views(
    wasm: &[u8],
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
    host_views: bool,
) -> RunTrace {
    let cfg = Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    };
    let engine = Engine::new(cfg).unwrap();
    let module = engine.compile(wasm).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = Linker::new(&engine);
    let cb_log: Arc<Mutex<Vec<(u32, u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));

    for (idx, (mname, iname, _, fty)) in module.function_imports().into_iter().enumerate() {
        let idx_u32 = idx as u32;
        let log = Arc::clone(&cb_log);
        let fty_owned: FuncType = fty.clone();
        let hf = store
            .create_host_func(fty_owned.clone(), move |args| {
                let (tok, arg_bits) = match (fty_owned.params.as_slice(), args) {
                    ([], []) => (0u64, 0u64),
                    ([ValType::I32], [Value::I32(v)]) => (0u64, u64::from(*v as u32)),
                    ([ValType::F32], [Value::F32(b)]) => (0u64, u64::from(*b)),
                    ([ValType::Ref(_)], [_]) => (0u64, 0u64),
                    ([ValType::Ref(_), ValType::I32], [_, Value::I32(v)]) => {
                        (0u64, u64::from(*v as u32))
                    }
                    ([ValType::Ref(_), ValType::I64], [_, Value::I64(v)]) => (0u64, *v as u64),
                    _ => (0u64, 0u64),
                };
                log.lock().unwrap().push((idx_u32, tok, arg_bits));
                if idx_u32 == 1 {
                    return Err(wtime_types::Error::new(
                        ErrorKind::Host,
                        "simulated host failure",
                    ));
                }
                let res_u64 = (arg_bits ^ 0x55) + u64::from(idx_u32) * 1000;
                let out = match fty_owned.results.as_slice() {
                    [] => vec![],
                    [ValType::I32] => vec![Value::I32(res_u64 as u32 as i32)],
                    [ValType::I64] => vec![Value::I64(res_u64 as i64)],
                    [ValType::F32] => vec![Value::F32(res_u64 as u32)],
                    [ValType::F64] => vec![Value::F64(res_u64)],
                    _ => vec![],
                };
                Ok(out)
            })
            .unwrap();
        linker.define(mname, iname, External::Func(hf)).unwrap();
    }

    let inst = linker.instantiate(&mut store, &module).unwrap();
    if host_views {
        let External::Memory(ro) = inst.export(&store, "squid:host_ro").unwrap() else {
            panic!("missing interpreter RO memory");
        };
        let bytes: Vec<u8> = (0..65536).map(|i| (i * 13 + 19) as u8).collect();
        store.write_memory(ro, 0, &bytes).unwrap();
    }
    let mut outcomes = Vec::with_capacity(calls.len());
    for c in calls {
        cb_log.lock().unwrap().clear();
        let External::Func(f) = inst.export(&store, &c.export).unwrap() else {
            panic!("export {} is not a func", c.export);
        };
        let outcome = match store.invoke(f, &c.arg.to_wtime_args()) {
            Ok(RunOutcome::Returned(vals)) => {
                let bits = vals.first().copied().map_or(0, val_to_u64);
                Outcome::Ok(bits)
            }
            Ok(RunOutcome::Exception(_)) => Outcome::Trap(1),
            Err(e) => Outcome::Trap(wtime_err_to_trap(&e)),
            other => panic!("unexpected outcome {other:?}"),
        };
        let trace = cb_log.lock().unwrap().clone();
        outcomes.push((outcome, trace));
    }

    let mut globals = Vec::new();
    for &gname in check_globals {
        let External::Global(g) = inst.export(&store, gname).unwrap() else {
            panic!("export {gname} is not a global");
        };
        let v = store.get_global(g).unwrap();
        globals.push((gname.to_string(), val_to_u64(v)));
    }

    let mut mem_slices = Vec::new();
    if !check_mem.is_empty() {
        let External::Memory(m) = inst.export(&store, "wtime:memory").unwrap() else {
            panic!("missing wtime:memory export");
        };
        for &(off, len) in check_mem {
            let bytes = store.read_memory(m, off, len).unwrap();
            mem_slices.push((len, bytes));
        }
    }

    RunTrace {
        outcomes,
        globals,
        mem_slices,
    }
}

pub(super) fn run_cdylib_so(
    driver: &Path,
    so_path: &Path,
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
    host_round_down: bool,
) -> RunTrace {
    run_cdylib_so_with_views(
        driver,
        so_path,
        calls,
        check_globals,
        check_mem,
        host_round_down,
        false,
    )
}

fn run_cdylib_so_with_views(
    driver: &Path,
    so_path: &Path,
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
    host_round_down: bool,
    host_views: bool,
) -> RunTrace {
    let mut script = String::new();
    if host_views {
        script.push_str("views\n");
    }
    for c in calls {
        script.push_str(&format!("call {} {:016x}\n", c.export, c.arg.to_u64()));
    }
    for &g in check_globals {
        script.push_str(&format!("getg {g}\n"));
    }
    for &(off, len) in check_mem {
        script.push_str(&format!("mem {off} {len}\n"));
    }

    let mut command = Command::new(driver);
    command.arg(so_path);
    if host_round_down {
        command.arg("--round-down");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oracle driver");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "oracle driver crashed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    assert_eq!(
        lines.next(),
        Some("NEW_OK"),
        "wtime_aot_new failed: {stdout}"
    );

    let mut outcomes = Vec::with_capacity(calls.len());
    for _ in calls {
        let line = lines.next().expect("missing CALL line");
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts[0], "CALL");
        let rc: i32 = parts[1].parse().unwrap();
        let res = u64::from_str_radix(parts[2], 16).unwrap();
        let trap: u8 = parts[3].parse().unwrap();
        let nlog: usize = parts[4].parse().unwrap();
        let mut trace = Vec::with_capacity(nlog);
        for item in &parts[5..5 + nlog] {
            let mut sp = item.split(':');
            let idx: u32 = sp.next().unwrap().parse().unwrap();
            let tok = u64::from_str_radix(sp.next().unwrap(), 16).unwrap();
            let arg = u64::from_str_radix(sp.next().unwrap(), 16).unwrap();
            trace.push((idx, tok, arg));
        }
        let outcome = if rc == 0 {
            assert_eq!(trap, 0);
            Outcome::Ok(res)
        } else {
            assert!(rc == 1 || rc == 2, "unexpected call rc={rc}");
            // Verify result out was untouched on trap!
            assert_eq!(res, 0xdeadbeefcafebabe, "res_out was clobbered on trap!");
            Outcome::Trap(trap)
        };
        outcomes.push((outcome, trace));
    }

    let mut globals = Vec::new();
    for &g in check_globals {
        let line = lines.next().expect("missing GLOBAL line");
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts[0], "GLOBAL");
        assert_eq!(parts[1], "0", "get_global({g}) failed");
        let val = u64::from_str_radix(parts[3], 16).unwrap();
        globals.push((g.to_string(), val));
    }

    let mut mem_slices = Vec::new();
    for &(_, len) in check_mem {
        let line = lines.next().expect("missing MEM line");
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts[0], "MEM");
        let hex = parts.get(2).copied().unwrap_or("");
        let mut bytes = Vec::with_capacity(len);
        for i in 0..len {
            let b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
            bytes.push(b);
        }
        mem_slices.push((len, bytes));
    }

    RunTrace {
        outcomes,
        globals,
        mem_slices,
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) fn assert_oracle_matrix(
    name: &str,
    wasm: &[u8],
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
) {
    assert_oracle_matrix_with_gc_heap(name, wasm, calls, check_globals, check_mem, 0, 0);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) fn assert_oracle_matrix_with_gc_heap(
    name: &str,
    wasm: &[u8],
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
    gc_initial_heap_bytes: u64,
    gc_max_heap_bytes: u64,
) {
    assert_oracle_matrix_with_options(
        name,
        wasm,
        calls,
        check_globals,
        check_mem,
        X64CompileOptions {
            gc_initial_heap_bytes,
            gc_max_heap_bytes,
            ..Default::default()
        },
        None,
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) fn assert_oracle_matrix_with_options(
    name: &str,
    wasm: &[u8],
    calls: &[OracleCall],
    check_globals: &[&str],
    check_mem: &[(u64, usize)],
    opts: X64CompileOptions,
    host_views_reference: Option<&[u8]>,
) -> Option<[[usize; 2]; 2]> {
    let driver = get_oracle_driver()?;
    let host_views = host_views_reference.is_some();
    let expected = run_wtime_oracle_with_views(
        host_views_reference.unwrap_or(wasm),
        calls,
        check_globals,
        check_mem,
        host_views,
    );
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-oracle");
    let cells = [
        ("baseline", true, false, false),
        ("unopt-v2", false, false, false),
        ("unopt-v3", false, false, true),
        ("speed-v2", true, false, false),
        ("speed-v3", true, false, true),
        ("size-v2", true, true, false),
        ("size-v3", true, true, true),
    ];
    let mut sizes = [[0; 2]; 2];
    for (tag, opt, optimize_for_size, v3) in cells {
        if v3
            && (!std::is_x86_feature_detected!("lzcnt")
                || !std::is_x86_feature_detected!("bmi1")
                || !std::is_x86_feature_detected!("bmi2")
                || !std::is_x86_feature_detected!("avx2"))
        {
            continue;
        }
        let compile = if tag == "baseline" {
            crate::x64::compile_wasm_to_x64_baseline
        } else {
            compile_wasm_to_x64_so
        };
        let so_bytes = compile(
            wasm,
            &X64CompileOptions {
                isa: TargetIsa {
                    has_abm_bmi1: v3,
                    has_bmi2: v3,
                    has_avx2: v3,
                    has_avx512: v3
                        && std::is_x86_feature_detected!("avx512f")
                        && std::is_x86_feature_detected!("avx512dq")
                        && std::is_x86_feature_detected!("avx512bw")
                        && std::is_x86_feature_detected!("avx512vl"),
                },
                jobs: 2,
                deadline: None,
                opt,
                optimize_for_size,
                verify: true,
                ..opts.clone()
            },
        )
        .unwrap_or_else(|e| panic!("[{name}/{tag}] compile failed: {e}"));
        let so_path = root.0.join(format!("{name}_{tag}.so"));
        crate::build::assert_inside_test_root(&root.0, &so_path);
        fs::write(&so_path, &so_bytes).unwrap();
        if opt && tag != "baseline" {
            sizes[usize::from(v3)][usize::from(optimize_for_size)] =
                super::tests_unit::x64_elf_text(&so_bytes).len();
        }
        let actual = run_cdylib_so_with_views(
            driver,
            &so_path,
            calls,
            check_globals,
            check_mem,
            false,
            host_views,
        );
        assert_eq!(actual.outcomes.len(), expected.outcomes.len());
        for (i, ((exp_o, exp_tr), (act_o, act_tr))) in
            expected.outcomes.iter().zip(&actual.outcomes).enumerate()
        {
            assert_eq!(
                act_tr, exp_tr,
                "[{name}/{tag}] call #{i} ({}) callback trace mismatch",
                calls[i].export
            );
            match (exp_o, act_o, calls[i].ret_mode) {
                (Outcome::Ok(eb), Outcome::Ok(ab), RetMode::Exact) => {
                    assert_eq!(
                        ab, eb,
                        "[{name}/{tag}] call #{i} ({}, arg={:?}): x64={ab:#018x} != wtime={eb:#018x}",
                        calls[i].export, calls[i].arg
                    );
                }
                (Outcome::Ok(eb), Outcome::Ok(ab), RetMode::ArithNanF32) => {
                    let e32 = *eb as u32;
                    let a32 = *ab as u32;
                    assert_eq!(
                        *ab >> 32,
                        0,
                        "[{name}/{tag}] call #{i} upper 32 bits non-zero for f32"
                    );
                    if is_f32_nan(e32) {
                        assert!(
                            is_f32_qnan(a32),
                            "[{name}/{tag}] call #{i} expected quiet arithmetic NaN f32, got {a32:#010x}"
                        );
                    } else {
                        assert_eq!(a32, e32, "[{name}/{tag}] call #{i} f32 mismatch");
                    }
                }
                (Outcome::Ok(eb), Outcome::Ok(ab), RetMode::ArithNanF64) => {
                    if is_f64_nan(*eb) {
                        assert!(
                            is_f64_qnan(*ab),
                            "[{name}/{tag}] call #{i} expected quiet arithmetic NaN f64, got {ab:#018x}"
                        );
                    } else {
                        assert_eq!(ab, eb, "[{name}/{tag}] call #{i} f64 mismatch");
                    }
                }
                (Outcome::Trap(et), Outcome::Trap(at), _) => {
                    assert_eq!(
                        at, et,
                        "[{name}/{tag}] call #{i} ({}) trap mismatch: x64={at} != wtime={et}",
                        calls[i].export
                    );
                }
                _ => panic!(
                    "[{name}/{tag}] call #{i} ({}, arg={:?}) outcome mismatch: x64={act_o:?} != wtime={exp_o:?}",
                    calls[i].export, calls[i].arg
                ),
            }
        }
        assert_eq!(
            actual.globals, expected.globals,
            "[{name}/{tag}] post-run globals mismatch"
        );
        assert_eq!(
            actual.mem_slices, expected.mem_slices,
            "[{name}/{tag}] post-run memory mismatch"
        );
    }
    Some(sizes)
}

pub(super) fn c(export: &str, arg: ArgSpec) -> OracleCall {
    OracleCall {
        export: export.to_string(),
        arg,
        ret_mode: RetMode::Exact,
    }
}
