//! Linux x64 experiment for the prepare(n)/run(n) benchmark fixtures.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod native;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod routes;

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("auto_tier requires Linux x86-64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), String> {
    use std::time::Instant;
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [mode, path, n, calls, jobs] = args.as_slice() else {
        return Err("usage: auto_tier <baseline|auto|full> FILE.wasm <N|routes> CALLS JOBS".into());
    };
    let n = if n == "routes" {
        None
    } else {
        Some(n.parse::<u64>().map_err(|_| "bad N")?)
    };
    let calls: usize = calls.parse().map_err(|_| "bad CALLS")?;
    let jobs = jobs.parse().map_err(|_| "bad JOBS")?;
    if calls < 2 {
        return Err("need at least two calls".into());
    }
    let wasm = std::fs::read(path).map_err(|e| e.to_string())?.into();
    let start = Instant::now();
    let mut guest = native::Guest::new(wasm, mode, jobs)?;
    let startup = start.elapsed();
    if let Some(n) = n {
        guest.invoke(b"prepare", n)?;
    } else {
        routes::prepare(&mut guest)?;
    }
    let run = |g: &mut native::Guest| match n {
        Some(n) => g.invoke(b"run", n),
        None => routes::run(g),
    };
    let mut hash = run(&mut guest)?;
    let first = start.elapsed();
    let mut tail = 0;
    let (mut at, mut ready, mut last, mut batches) = (0, 0, 0, 0);
    let (mut compile, mut load, mut hot, mut bytes) = (0, 0, 0, 0);
    for i in 1..calls {
        if i == calls / 2 {
            tail = native::thread_ns();
        }
        if mode == "auto"
            && i.is_multiple_of(4)
            && let Some(p) = guest.poll()?
        {
            if batches == 0 {
                at = i;
                ready = start.elapsed().as_nanos();
            }
            last = i;
            batches += 1;
            compile += p.compile.as_nanos();
            load += p.load.as_nanos();
            hot += p.hot;
            bytes += p.bytes;
        }
        hash = hash.wrapping_mul(0x100000001b3) ^ run(&mut guest)?;
    }
    let total = start.elapsed();
    let tail_ns = (native::thread_ns() - tail) / (calls - calls / 2) as u64;
    println!(
        "startup_ns={} first_ns={} total_ns={} tail_cpu_ns={tail_ns} switch={at} ready_ns={ready} compile_ns={compile} load_ns={load} hot={hot} bytes={} patch_bytes={bytes} batches={batches} last_switch={last} hash={hash:016x}",
        startup.as_nanos(),
        first.as_nanos(),
        total.as_nanos(),
        guest.bytes
    );
    Ok(())
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::native::Guest;

    #[test]
    fn promotion_preserves_live_state_and_traps() {
        let wasm = wat::parse_str(
            r#"(module
            (import "test" "unused" (func (param i32) (result i32)))
            (type $step (func (param i32) (result i32)))
            (table 1 1 funcref)
            (elem (i32.const 0) $run)
            (memory 1 2)
            (global $n (mut i32) (i32.const 0))
            (func $inc (result i32)
                (global.set $n (i32.add (global.get $n) (i32.const 1)))
                (global.get $n))
            (func $run (export "run") (param i32) (result i32)
                (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (call $inc)))
                (if (local.get 0) (then unreachable))
                (i32.load (i32.const 0)))
            (func (export "late") (param i32) (result i32)
                (call $run (local.get 0)))
            (func (export "cold") (param i32) (result i32)
                (call_indirect (type $step) (local.get 0) (i32.const 0)))
        )"#,
        )
        .unwrap();
        let mut guest = Guest::new(wasm.into(), "auto", 1).unwrap();
        for n in 1..=4 {
            assert_eq!(guest.invoke(b"run", 0).unwrap(), n * (n + 1) / 2);
        }
        let trap = guest.invoke(b"run", 1).unwrap_err();

        let stats = wait_for_batch(&mut guest);
        assert_eq!(stats.hot, 2);
        // The reused cold body dispatches to the relocated hot function.
        assert_eq!(guest.invoke(b"cold", 0).unwrap(), 21);
        assert_eq!(guest.invoke(b"run", 1).unwrap_err(), trap);
        assert_eq!(guest.invoke(b"run", 0).unwrap(), 36);
        // Promote the indirect caller in a different mapping. Its table
        // still lives in the original library and must reach the first batch.
        for n in 9..=11 {
            assert_eq!(guest.invoke(b"cold", 0).unwrap(), n * (n + 1) / 2);
        }
        assert_eq!(wait_for_batch(&mut guest).hot, 1);
        let counts = guest.counts();
        assert_eq!(guest.invoke(b"cold", 0).unwrap(), 78);
        assert_eq!(guest.invoke(b"cold", 1).unwrap_err(), trap);
        assert_eq!(guest.counts(), counts);

        // A later batch links a direct call back to the first mapping.
        // Both normal and trapping calls must still update the same instance.
        for n in 14..=17 {
            assert_eq!(guest.invoke(b"late", 0).unwrap(), n * (n + 1) / 2);
        }
        assert_eq!(wait_for_batch(&mut guest).hot, 1);
        assert_eq!(guest.invoke(b"late", 1).unwrap_err(), trap);
        assert_eq!(guest.invoke(b"late", 0).unwrap(), 190);
    }

    #[test]
    fn promoted_loads_preserve_bounds_and_observe_writes_and_growth() {
        let wasm = wat::parse_str(
            r#"(module
                (memory 1 2)
                (func $pair (param i32) (result i32)
                    (i32.add (i32.load (local.get 0)) (i32.load offset=4 (local.get 0))))
                (func (export "run") (param i32) (result i32)
                    (i32.store (i32.const 0) (local.get 0))
                    (call $pair (local.get 0)))
                (func (export "grow") (param i32) (result i32)
                    (memory.grow (local.get 0))))"#,
        )
        .unwrap();
        let mut guest = Guest::new(wasm.into(), "auto", 1).unwrap();
        for _ in 0..4 {
            assert_eq!(guest.invoke(b"run", 65528).unwrap(), 0);
        }
        let trap = guest.invoke(b"run", 65532).unwrap_err();
        assert_eq!(wait_for_batch(&mut guest).hot, 2);
        // The first word fits. The second crosses the original page boundary.
        assert_eq!(guest.invoke(b"run", 65532).unwrap_err(), trap);
        assert_eq!(&guest.memory().unwrap()[..4], &65532u32.to_le_bytes());
        assert_eq!(guest.invoke(b"grow", 1).unwrap(), 1);
        guest.memory().unwrap()[65536..65540].copy_from_slice(&17u32.to_le_bytes());
        assert_eq!(guest.invoke(b"run", 65532).unwrap(), 17);
        assert_eq!(guest.invoke(b"run", u32::MAX as u64).unwrap_err(), trap);
    }

    #[test]
    fn cached_tiers_relocate_and_keep_instance_state_private() {
        let tmp = std::env::temp_dir().join(format!(
            "wtime-tier-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let guest = |n: i32| {
            let wasm = wat::parse_str(format!(
                r#"(module
                (memory 1)
                (global $n (mut i32) (i32.const {n}))
                (func $inc (result i32)
                    (global.set $n (i32.add (global.get $n) (i32.const 1)))
                    (global.get $n))
                (func (export "run") (param i32) (result i32)
                    (i32.store (local.get 0) (call $inc))
                    (i32.load (local.get 0))))"#
            ))
            .unwrap();
            Guest::with_cache(wasm.into(), "auto", 1, Some(&tmp)).unwrap()
        };
        let mut first = guest(1);
        for n in 2..6 {
            assert_eq!(first.invoke(b"run", 0).unwrap(), n);
        }
        assert_eq!(wait_for_batch(&mut first).hot, 2);
        // Keep both mappings alive, then publish before the first guest call.
        let mut warm = guest(1);
        assert_eq!(wait_for_batch(&mut warm).hot, 2);
        assert_eq!(warm.invoke(b"run", 0).unwrap(), 2);
        assert!(warm.counts().iter().all(|&n| n == 0));
        assert_eq!(first.invoke(b"run", 0).unwrap(), 6);
        assert_eq!(
            warm.invoke(b"run", 65535).unwrap_err(),
            first.invoke(b"run", 65535).unwrap_err()
        );
        // A torn file must leave the counter-driven path operational.
        let file = std::fs::read_dir(tmp.join("x64-inc"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|p| p.extension().is_some_and(|s| s == "bin"))
            .unwrap();
        std::fs::write(file, b"truncated").unwrap();
        let mut recovered = guest(1);
        for n in 2..6 {
            assert_eq!(recovered.invoke(b"run", 0).unwrap(), n);
        }
        assert_eq!(wait_for_batch(&mut recovered).hot, 2);
        let mut changed = guest(10);
        for n in 11..15 {
            assert_eq!(changed.invoke(b"run", 0).unwrap(), n);
        }
        assert_eq!(wait_for_batch(&mut changed).hot, 2);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn large_frame_keeps_mixed_width_locals_across_calls() {
        let mut wat = String::from(
            r#"(module (func $call)
            (func (export "run") (param i32) (result i32)"#,
        );
        wat.push_str(&"(local i32 i64)".repeat(80));
        for n in 1..=160 {
            let value = format!("(i32.mul (local.get 0) (i32.const {n}))");
            let value = if n % 2 == 0 {
                format!("(i64.extend_i32_u {value})")
            } else {
                value
            };
            wat.push_str(&format!("(local.set {n} {value})"));
        }
        wat.push_str("(call $call) (i32.const 0)");
        for n in 1..=160 {
            wat.push_str(&format!("(local.get {n})"));
            if n % 2 == 0 {
                wat.push_str(" i32.wrap_i64");
            }
            wat.push_str(" i32.add ");
        }
        wat.push_str("))");
        let wasm = wat::parse_str(wat).unwrap();
        let mut g = Guest::new(wasm.into(), "baseline", 1).unwrap();
        for n in [1, 23, 0, 257] {
            assert_eq!(g.invoke(b"run", n).unwrap(), n * 160 * 161 / 2);
        }
    }

    #[test]
    fn widened_load_checks_respect_traps_and_address_changes() {
        let wasm = wat::parse_str(
            r#"(module (memory 1)
            (func (export "run") (param i32) (result i32)
                (drop (i32.load (local.get 0)))
                (i32.store (i32.const 0) (i32.const 42))
                (i32.load offset=4 (local.get 0)))
            (func (export "divide") (param i32) (result i32)
                (drop (i32.load (local.get 0)))
                (drop (i32.div_s (i32.const 4) (i32.const 0)))
                (i32.load offset=4 (local.get 0)))
            (func (export "change") (param i32) (result i32)
                (drop (i32.load (local.get 0)))
                (local.set 0 (i32.const 0))
                (i32.load offset=4 (local.get 0))))"#,
        )
        .unwrap();
        let mut g = Guest::new(wasm.into(), "baseline", 1).unwrap();
        let trap = g.invoke(b"run", 65532).unwrap_err();
        assert_eq!(g.memory().unwrap()[0], 42);
        assert_ne!(g.invoke(b"divide", 65532).unwrap_err(), trap);
        assert_eq!(g.invoke(b"change", 65532).unwrap(), 0);
    }

    fn wait_for_batch(guest: &mut Guest) -> super::native::Promotion {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(stats) = guest.poll().unwrap() {
                return stats;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[test]
    fn later_hot_calls_patch_existing_callers_without_losing_pending_work() {
        let wasm = wat::parse_str(
            r#"(module
            (memory 1 3)
            (func $grow (param i32) (result i32) (memory.grow (local.get 0)))
            (func (export "run") (param i32) (result i32)
                (if (result i32) (local.get 0)
                    (then (call $grow (i32.sub (local.get 0) (i32.const 1))))
                    (else (memory.size))))
        )"#,
        )
        .unwrap();
        let mut guest = Guest::new(wasm.into(), "auto", 1).unwrap();
        for _ in 0..4 {
            assert_eq!(guest.invoke(b"run", 0).unwrap(), 1);
        }
        // Only run is hot. Cross the threshold for grow while that batch
        // is outstanding, before giving the host another chance to poll.
        assert!(guest.poll().unwrap().is_none());
        for _ in 0..4 {
            assert_eq!(guest.invoke(b"run", 1).unwrap(), 1);
        }
        assert_eq!(wait_for_batch(&mut guest).hot, 1);
        assert_eq!(guest.invoke(b"run", 2).unwrap(), 1);
        assert_eq!(wait_for_batch(&mut guest).hot, 1);
        // The first optimized caller must now reach the promoted helper.
        let counts = guest.counts();
        assert_eq!(guest.invoke(b"run", 2).unwrap(), 2);
        assert_eq!(guest.invoke(b"run", 0).unwrap(), 3);
        assert_eq!(guest.invoke(b"run", 2).unwrap() as u32, u32::MAX);
        assert_eq!(guest.counts(), counts);
        assert!(guest.poll().unwrap().is_none());
    }
}
