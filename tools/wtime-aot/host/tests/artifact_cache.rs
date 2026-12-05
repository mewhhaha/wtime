#[cfg(any(unix, windows))]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(unix, windows))]
use std::sync::{Arc, Barrier};
#[cfg(any(unix, windows))]
use std::time::Instant;

#[cfg(any(unix, windows))]
use wtime_aot_host::{CiSiteProfile, OptLevel, PgoProfile, Trap, pgo_module_hash_lo};
use wtime_aot_host::{Config, Engine, Instance, Module, Store};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wtime-artifact-cache-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o700));
            if let Ok(rd) = std::fs::read_dir(&self.path) {
                for ent in rd.flatten() {
                    let _ = std::fs::set_permissions(
                        ent.path(),
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
            }
        }
        #[cfg(not(unix))]
        {
            fn clear_readonly_recursive(path: &Path) {
                let Ok(meta) = std::fs::symlink_metadata(path) else {
                    return;
                };
                if meta.file_type().is_symlink() {
                    return;
                }
                if meta.is_dir() {
                    if let Ok(rd) = std::fs::read_dir(path) {
                        for ent in rd.flatten() {
                            clear_readonly_recursive(&ent.path());
                        }
                    }
                } else {
                    let mut p = meta.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    p.set_readonly(false);
                    let _ = std::fs::set_permissions(path, p);
                }
            }
            clear_readonly_recursive(&self.path);
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn list_wtaot_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("wtaot"))
        .collect();
    files.sort();
    files
}

fn build_compute_wasm(num_helpers: usize) -> Vec<u8> {
    let mut src = String::from("(module\n");
    for i in 0..num_helpers {
        src.push_str(&format!(
            "  (func $h{i} (param $x i32) (result i32)\n\
             \x20   (local $i i32) (local $acc i32)\n\
             \x20   (local.set $acc (local.get $x))\n\
             \x20   (loop $lp\n\
             \x20     (local.set $acc (i32.xor (i32.add (i32.mul (local.get $acc) (i32.const 31)) (i32.const {c})) (local.get $i)))\n\
             \x20     (local.set $i (i32.add (local.get $i) (i32.const 1)))\n\
             \x20     (br_if $lp (i32.lt_u (local.get $i) (i32.const 8))))\n\
             \x20   (local.get $acc))\n",
            c = (i as i32) * 17 + 7
        ));
    }
    src.push_str("  (func (export \"run\") (param $x i32) (result i32)\n    (local.get $x)\n");
    for i in 0..num_helpers {
        src.push_str(&format!("    (call $h{i})\n"));
    }
    src.push_str("  )\n)");
    wat::parse_str(&src).unwrap()
}

fn eval_run(engine: &Engine, module: &Module, input: i32) -> i32 {
    let mut store = Store::new(engine, ());
    let inst = Instance::new(&mut store, module, &[]).unwrap();
    let f = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    f.call(&mut store, input).unwrap()
}

#[cfg(any(unix, windows))]
#[test]
fn artifact_cache_cold_miss_warm_hit_parity_permissions_and_speedup() {
    let root = TempDir::new("cold-warm");
    let cache_dir = root.path().join("cache");
    let wasm = build_compute_wasm(48);

    let mut cfg = Config::new();
    cfg.artifact_cache_dir(&cache_dir);
    assert_eq!(cfg.get_artifact_cache_dir(), Some(cache_dir.as_path()));
    let engine = Engine::new(&cfg).unwrap();

    // Cold compile miss
    let t0 = Instant::now();
    let cold_mod = Module::new(&engine, &wasm).unwrap();
    let cold_dur = t0.elapsed();
    let expected = eval_run(&engine, &cold_mod, 12345);

    let files = list_wtaot_files(&cache_dir);
    assert_eq!(files.len(), 1, "expected exactly one cached .wtaot file");
    assert!(
        !files[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".tmp-"),
        "temp files must not remain after publish"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::symlink_metadata(&cache_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "cache directory must be hardened to 0o700");
        let file_mode = std::fs::symlink_metadata(&files[0])
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            file_mode, 0o444,
            "published .wtaot artifact must be read-only (0o444)"
        );
    }
    #[cfg(windows)]
    {
        assert!(
            std::fs::symlink_metadata(&files[0])
                .unwrap()
                .permissions()
                .readonly(),
            "published Windows .wtaot artifact must be read-only"
        );
    }

    // Warm hit on a fresh Engine with the same config!
    let engine2 = Engine::new(&cfg).unwrap();
    let t1 = Instant::now();
    let warm_mod = Module::new(&engine2, &wasm).unwrap();
    let warm_dur = t1.elapsed();

    assert_eq!(cold_mod.fingerprint(), warm_mod.fingerprint());
    assert_eq!(eval_run(&engine2, &warm_mod, 12345), expected);
    assert_eq!(list_wtaot_files(&cache_dir).len(), 1);
    assert!(
        warm_dur < cold_dur,
        "warm artifact cache hit ({warm_dur:?}) should be faster than cold compile ({cold_dur:?})"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn artifact_cache_isolates_engine_config_changes() {
    let root = TempDir::new("config-isolation");
    let cache_dir = root.path().join("cache");
    let wasm = wat::parse_str(
        r#"(module
            (func (export "spin") (param $n i32) (result i32)
              (local $i i32)
              (block $done
                (loop $lp
                  (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $lp)))
              (local.get $i)))"#,
    )
    .unwrap();

    // 1. OptLevel::Speed (fuel off)
    let mut c1 = Config::new();
    c1.artifact_cache_dir(&cache_dir).opt_level(OptLevel::Speed);
    let e1 = Engine::new(&c1).unwrap();
    let m1 = Module::new(&e1, &wasm).unwrap();
    assert_eq!(list_wtaot_files(&cache_dir).len(), 1);

    // 2. OptLevel::None -> distinct cache entry!
    let mut c2 = Config::new();
    c2.artifact_cache_dir(&cache_dir).opt_level(OptLevel::None);
    let e2 = Engine::new(&c2).unwrap();
    let _m2 = Module::new(&e2, &wasm).unwrap();
    assert_eq!(
        list_wtaot_files(&cache_dir).len(),
        2,
        "OptLevel::None must not collide with OptLevel::Speed"
    );

    // 3. consume_fuel(true) -> distinct cache entry AND actually meters fuel!
    let mut c3 = Config::new();
    c3.artifact_cache_dir(&cache_dir)
        .opt_level(OptLevel::Speed)
        .consume_fuel(true);
    let e3 = Engine::new(&c3).unwrap();
    let m3 = Module::new(&e3, &wasm).unwrap();
    assert_eq!(
        list_wtaot_files(&cache_dir).len(),
        3,
        "consume_fuel(true) must produce a separate cached artifact"
    );

    // Verify fuel-disabled m1 runs without setting fuel, while fuel-enabled m3 traps OutOfFuel.
    {
        let mut s1 = Store::new(&e1, ());
        let i1 = Instance::new(&mut s1, &m1, &[]).unwrap();
        let f1 = i1.get_typed_func::<i32, i32>(&mut s1, "spin").unwrap();
        assert_eq!(f1.call(&mut s1, 50).unwrap(), 50);
    }
    {
        let mut s3 = Store::new(&e3, ());
        s3.set_fuel(5).unwrap();
        let i3 = Instance::new(&mut s3, &m3, &[]).unwrap();
        let f3 = i3.get_typed_func::<i32, i32>(&mut s3, "spin").unwrap();
        let err = f3.call(&mut s3, 1000).unwrap_err();
        assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::OutOfFuel));
    }

    // 4. Spectre mitigations, debug info, epoch interruption, incremental GC, guard pages -> each isolated!
    let mut c4 = Config::new();
    c4.artifact_cache_dir(&cache_dir).spectre_mitigations(true);
    let _ = Module::new(&Engine::new(&c4).unwrap(), &wasm).unwrap();
    assert_eq!(list_wtaot_files(&cache_dir).len(), 4);

    let mut c5 = Config::new();
    c5.artifact_cache_dir(&cache_dir).debug_info(true);
    let _ = Module::new(&Engine::new(&c5).unwrap(), &wasm).unwrap();
    assert_eq!(list_wtaot_files(&cache_dir).len(), 5);

    let mut c6 = Config::new();
    c6.artifact_cache_dir(&cache_dir).epoch_interruption(true);
    let _ = Module::new(&Engine::new(&c6).unwrap(), &wasm).unwrap();
    assert_eq!(list_wtaot_files(&cache_dir).len(), 6);

    let mut c7 = Config::new();
    c7.artifact_cache_dir(&cache_dir)
        .incremental_gc_marking(true);
    let _ = Module::new(&Engine::new(&c7).unwrap(), &wasm).unwrap();
    assert_eq!(list_wtaot_files(&cache_dir).len(), 7);

    let mut c8 = Config::new();
    c8.artifact_cache_dir(&cache_dir)
        .memory_guard_size(64 << 20);
    let _ = Module::new(&Engine::new(&c8).unwrap(), &wasm).unwrap();
    assert_eq!(list_wtaot_files(&cache_dir).len(), 8);
}

#[cfg(any(unix, windows))]
#[test]
fn artifact_cache_rejects_corrupt_tampered_entries_and_recovers() {
    let root = TempDir::new("corrupt-recovery");
    let cache_dir = root.path().join("cache");
    let wasm = build_compute_wasm(8);

    let mut cfg = Config::new();
    cfg.artifact_cache_dir(&cache_dir);
    let engine = Engine::new(&cfg).unwrap();

    let orig = Module::new(&engine, &wasm).unwrap();
    let expected = eval_run(&engine, &orig, 77);
    let files = list_wtaot_files(&cache_dir);
    assert_eq!(files.len(), 1);
    let artifact_path = files[0].clone();
    let valid_bytes = std::fs::read(&artifact_path).unwrap();

    let overwrite_file = |path: &Path, bytes: &[u8]| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        #[cfg(not(unix))]
        {
            let mut p = std::fs::metadata(path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            std::fs::set_permissions(path, p).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    };

    // Case 1: 1-bit tamper in the serialized payload -> SHA-256 check rejects and recovers!
    let mut tampered = valid_bytes.clone();
    let mid = tampered.len() - 32;
    tampered[mid] ^= 0x01;
    overwrite_file(&artifact_path, &tampered);

    let recovered1 = Module::new(&engine, &wasm).unwrap();
    assert_eq!(eval_run(&engine, &recovered1, 77), expected);
    assert_eq!(
        std::fs::read(&artifact_path).unwrap(),
        valid_bytes,
        "recovered .wtaot file must overwrite tampered artifact atomically"
    );

    // Case 2: Tampered embedded engine_config_fingerprint header -> rejected and recovered!
    let mut bad_fp = valid_bytes.clone();
    bad_fp[20] ^= 0xff;
    overwrite_file(&artifact_path, &bad_fp);

    let recovered2 = Module::new(&engine, &wasm).unwrap();
    assert_eq!(eval_run(&engine, &recovered2, 77), expected);
    assert_eq!(std::fs::read(&artifact_path).unwrap(), valid_bytes);

    // Case 3: Truncated garbage file -> rejected and recovered!
    overwrite_file(&artifact_path, b"not-a-valid-wtaot-file");

    let recovered3 = Module::new(&engine, &wasm).unwrap();
    assert_eq!(eval_run(&engine, &recovered3, 77), expected);
    assert_eq!(std::fs::read(&artifact_path).unwrap(), valid_bytes);
}

#[cfg(unix)]
#[test]
fn artifact_cache_rejects_symlinks_on_unix() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = TempDir::new("symlink-reject");
    let wasm = build_compute_wasm(4);

    // Case 1: Cache directory itself is a symlink -> rejected fail-closed; target stays untouched!
    let real_target_dir = root.path().join("real_target");
    std::fs::create_dir_all(&real_target_dir).unwrap();
    let symlink_cache_dir = root.path().join("symlink_cache");
    symlink(&real_target_dir, &symlink_cache_dir).unwrap();

    let mut bad_cfg = Config::new();
    bad_cfg.artifact_cache_dir(&symlink_cache_dir);
    let bad_engine = Engine::new(&bad_cfg).unwrap();
    let err = Module::new(&bad_engine, &wasm).unwrap_err();
    assert!(
        err.to_string().contains("symlink"),
        "expected symlink error, got: {err}"
    );
    assert!(
        list_wtaot_files(&real_target_dir).is_empty(),
        "symlink target directory must remain untouched"
    );

    // Case 1b: Trailing-slash & terminal-dot symlink aliases MUST also be rejected!
    // On Linux/POSIX, `/path/to/symlink/` resolves through the symlink even with
    // `symlink_metadata` / `O_NOFOLLOW | O_DIRECTORY` unless trailing `/` and `.` are stripped.
    let symlink_str = symlink_cache_dir.to_str().unwrap();
    for alias in [
        format!("{symlink_str}/"),
        format!("{symlink_str}///"),
        format!("{symlink_str}/."),
        format!("{symlink_str}/./"),
    ] {
        let mut alias_cfg = Config::new();
        alias_cfg.artifact_cache_dir(PathBuf::from(&alias));
        let alias_engine = Engine::new(&alias_cfg).unwrap();
        let err = Module::new(&alias_engine, &wasm).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "trailing-slash/dot alias '{alias}' must be rejected as symlink, got: {err}"
        );
        assert!(
            list_wtaot_files(&real_target_dir).is_empty(),
            "symlink target directory must remain untouched for alias '{alias}'"
        );
    }

    // Case 2: Individual `.wtaot` entry inside valid cache dir replaced with a symlink to a decoy file.
    let cache_dir = root.path().join("valid_cache");
    let mut cfg = Config::new();
    cfg.artifact_cache_dir(&cache_dir);
    let engine = Engine::new(&cfg).unwrap();

    let m0 = Module::new(&engine, &wasm).unwrap();
    let expected = eval_run(&engine, &m0, 9);
    let artifact_path = list_wtaot_files(&cache_dir).pop().unwrap();

    let decoy_path = root.path().join("decoy.bin");
    let decoy_content = b"DECOY_MUST_NEVER_BE_READ_OR_OVERWRITTEN";
    std::fs::write(&decoy_path, decoy_content).unwrap();

    std::fs::remove_file(&artifact_path).unwrap();
    symlink(&decoy_path, &artifact_path).unwrap();
    assert!(
        std::fs::symlink_metadata(&artifact_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Module::new must reject the symlink via O_NOFOLLOW, recompile cleanly, atomically replace
    // the symlink with a regular 0o444 file, and leave decoy_path completely untouched!
    let m1 = Module::new(&engine, &wasm).unwrap();
    assert_eq!(eval_run(&engine, &m1, 9), expected);
    let meta = std::fs::symlink_metadata(&artifact_path).unwrap();
    assert!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "symlink entry must be atomically replaced by a regular .wtaot file"
    );
    assert_eq!(meta.permissions().mode() & 0o777, 0o444);
    assert_eq!(
        std::fs::read(&decoy_path).unwrap(),
        decoy_content,
        "decoy symlink target must never be modified"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn artifact_cache_isolates_distinct_wtpgo2_profiles() {
    let root = TempDir::new("wtpgo2-isolation");
    let cache_dir = root.path().join("cache");
    let wasm = wat::parse_str(
        r#"(module
            (type $t (func (param i32) (result i32)))
            (table 3 funcref)
            (elem (i32.const 0) $f0 $f1 $f2)
            (func $f0 (type $t) (i32.add (local.get 0) (i32.const 1)))
            (func $f1 (type $t) (i32.add (local.get 0) (i32.const 2)))
            (func $f2 (type $t) (i32.add (local.get 0) (i32.const 3)))
            (func (export "dispatch") (param $idx i32) (param $x i32) (result i32)
              (if (result i32) (i32.eqz (local.get $x))
                (then (i32.const 0))
                (else (call_indirect (type $t) (local.get $x) (local.get $idx))))))"#,
    )
    .unwrap();
    let hash_lo = pgo_module_hash_lo(&wasm);
    let func_counts = vec![100, 100, 100, 1000];
    let base_ci = vec![CiSiteProfile::polymorphic(1000, &[(0, 600), (1, 300)])];
    let alt_secondary_ci = vec![CiSiteProfile::polymorphic(1000, &[(0, 600), (2, 300)])];

    let p_base = PgoProfile::from_v2(
        hash_lo,
        func_counts.clone(),
        base_ci.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let mut edges = BTreeMap::new();
    edges.insert((3, 0, 1), 950);
    edges.insert((3, 0, 2), 50);
    let p_edges = PgoProfile::from_v2(hash_lo, func_counts.clone(), base_ci, edges).unwrap();
    let p_secondary =
        PgoProfile::from_v2(hash_lo, func_counts, alt_secondary_ci, BTreeMap::new()).unwrap();
    let mut p_threshold = p_base.clone();
    p_threshold.hot_threshold = p_base.hot_threshold.saturating_add(50);

    // Confirm legacy WTPGO1 serialization would have collided for all four profiles.
    assert_eq!(p_base.to_bytes(), p_edges.to_bytes());
    assert_eq!(p_base.to_bytes(), p_secondary.to_bytes());
    assert_eq!(p_base.to_bytes(), p_threshold.to_bytes());

    for (expected_entries, prof) in [
        (1, p_base),
        (2, p_edges),
        (3, p_secondary),
        (4, p_threshold),
    ] {
        let mut cfg = Config::new();
        cfg.artifact_cache_dir(&cache_dir)
            .pgo_profile(Some(std::sync::Arc::new(prof)));
        let engine = Engine::new(&cfg).unwrap();
        let m = Module::new(&engine, &wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &m, &[]).unwrap();
        let f = inst
            .get_typed_func::<(i32, i32), i32>(&mut store, "dispatch")
            .unwrap();
        assert_eq!(f.call(&mut store, (1, 10)).unwrap(), 12);
        assert_eq!(
            list_wtaot_files(&cache_dir).len(),
            expected_entries,
            "distinct WTPGO2 profile must not collide in artifact cache"
        );
    }
}

#[cfg(not(any(unix, windows)))]
#[test]
fn artifact_cache_is_cleanly_bypassed_on_non_unix() {
    let root = TempDir::new("non-unix-bypass");
    let cache_dir = root.path().join("cache");
    let wasm = build_compute_wasm(4);

    let mut cfg = Config::new();
    cfg.artifact_cache_dir(&cache_dir);
    let engine = Engine::new(&cfg).unwrap();
    let m1 = Module::new(&engine, &wasm).unwrap();
    let m2 = Module::new(&engine, &wasm).unwrap();
    assert_eq!(eval_run(&engine, &m1, 7), eval_run(&engine, &m2, 7));
    assert!(
        !cache_dir.exists() || list_wtaot_files(&cache_dir).is_empty(),
        "non-Unix hosts must bypass on-disk cache publication cleanly"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn artifact_cache_concurrent_multithreaded_compilation() {
    let root = TempDir::new("concurrent");
    let cache_dir = root.path().join("cache");
    let wasm = Arc::new(build_compute_wasm(16));

    let mut cfg = Config::new();
    cfg.artifact_cache_dir(&cache_dir);
    let engine = Engine::new(&cfg).unwrap();

    const N_THREADS: usize = 8;
    let barrier = Arc::new(Barrier::new(N_THREADS));
    let mut handles = Vec::with_capacity(N_THREADS);

    // Wave 1: all 8 threads race on the cold cache simultaneously.
    for tid in 0..N_THREADS {
        let eng = engine.clone();
        let w = Arc::clone(&wasm);
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            let m = Module::new(&eng, w.as_slice()).unwrap();
            let res = eval_run(&eng, &m, 42);
            (tid, m.fingerprint(), res)
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let first_fp = results[0].1;
    let first_res = results[0].2;
    for (_, fp, res) in &results {
        assert_eq!(*fp, first_fp);
        assert_eq!(*res, first_res);
    }

    let entries: Vec<_> = std::fs::read_dir(&cache_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly 1 final .wtaot file and zero leftover .tmp files, got: {entries:?}"
    );
    assert!(entries[0].ends_with(".wtaot") && !entries[0].starts_with(".tmp-"));

    // Wave 2: all 8 threads hit the warm cache concurrently with fresh Engines.
    let barrier2 = Arc::new(Barrier::new(N_THREADS));
    let mut handles2 = Vec::with_capacity(N_THREADS);
    for _ in 0..N_THREADS {
        let c = cfg.clone();
        let w = Arc::clone(&wasm);
        let b = Arc::clone(&barrier2);
        handles2.push(std::thread::spawn(move || {
            let eng = Engine::new(&c).unwrap();
            b.wait();
            let m = Module::new(&eng, w.as_slice()).unwrap();
            (m.fingerprint(), eval_run(&eng, &m, 42))
        }));
    }
    for h in handles2 {
        let (fp, res) = h.join().unwrap();
        assert_eq!(fp, first_fp);
        assert_eq!(res, first_res);
    }
}
