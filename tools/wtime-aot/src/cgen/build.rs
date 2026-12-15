//! Compilation, linking, and caching of generated C shards.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use super::elf64_has_x86_shstk_property;
use super::sources::generate_c_sources;
use super::toolchain::{
    CcInfo, cc_target_cpu_flag, cc_target_fingerprint_with_deadline, clean_cc_command,
    detect_cc_with_deadline, hash_field, verify_cc_unchanged,
};
use super::{COpt, Res};
use crate::sha256::Sha256;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_WORK_SEQ: AtomicU64 = AtomicU64::new(0);

struct ShardJob {
    src_path: PathBuf,
    local_obj: PathBuf,
    cached_obj: PathBuf,
    cached_sha: PathBuf,
    key: String,
    opt_flag: &'static str,
    src_len: usize,
}

const MAX_STDERR_CAPTURE_BYTES: usize = 16 << 20;

/// Runs `cmd` (in its own process group unless `WTIME_AOT_INHERIT_PGID=1`), capturing stderr
/// through a bounded in-memory pipe (zero disk amplification, hard `MAX_STDERR_CAPTURE_BYTES`
/// ceiling with exact `reserve_exact` capacity cap and immediate `SIGPIPE` + tree kill on
/// overflow, bounded post-exit `recv_timeout`, and full read-error propagation).
fn run_cmd_with_deadline(mut cmd: Command, label: &str, deadline: Option<Instant>) -> Res<()> {
    if let Some(dl) = deadline
        && Instant::now() >= dl
    {
        return Err(format!("{label}: exceeded build time limit"));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    if !crate::build::inherit_pgid() {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("{label}: {e}"))?;
    let overflowed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let Some(stderr_pipe) = child.stderr.take() else {
        crate::build::terminate_child_tree(&mut child);
        return Err(format!("{label}: missing stderr pipe"));
    };
    let rx_err = match crate::build::spawn_bounded_pipe_reader(
        stderr_pipe,
        MAX_STDERR_CAPTURE_BYTES,
        std::sync::Arc::clone(&overflowed),
    ) {
        Ok(rx) => rx,
        Err(e) => {
            crate::build::terminate_child_tree(&mut child);
            return Err(format!("{label}: {e}"));
        }
    };
    let status = loop {
        if overflowed.load(Ordering::Acquire) {
            crate::build::terminate_child_tree(&mut child);
            return Err(format!(
                "{label}: exceeded subprocess stderr cap ({MAX_STDERR_CAPTURE_BYTES} bytes)"
            ));
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    crate::build::terminate_child_tree(&mut child);
                    return Err(format!("{label}: exceeded build time limit"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                crate::build::terminate_child_tree(&mut child);
                return Err(format!("{label}: {e}"));
            }
        }
    };
    if overflowed.load(Ordering::Acquire) {
        return Err(format!(
            "{label}: exceeded subprocess stderr cap ({MAX_STDERR_CAPTURE_BYTES} bytes)"
        ));
    }
    let err_buf =
        crate::build::recv_bounded_pipe(rx_err, deadline, label, MAX_STDERR_CAPTURE_BYTES)?;
    if let Some(dl) = deadline
        && Instant::now() >= dl
    {
        return Err(format!("{label}: exceeded build time limit"));
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&err_buf);
        return Err(format!("{label} failed ({status}): {}", stderr.trim()));
    }
    Ok(())
}

/// Compiles `wasm` to a wtime-aot cdylib ABI 8 `library.so` via parallel `clang` + `ld.lld`
/// with owner-private, immutable, SHA-256-verified per-shard `.o` caching under `cache/c-obj`.
#[allow(dead_code)]
pub fn build_c_cdylib(
    wasm: &[u8],
    cache: &Path,
    target_cpu: &str,
    jobs: Option<u32>,
    opt: COpt,
    time_limit: Option<Duration>,
    out_so: &Path,
) -> Res<()> {
    let deadline = time_limit.map(|d| Instant::now() + d);
    let cache = crate::build::ensure_private_dir(cache)?;
    let cc_info = detect_cc_with_deadline(target_cpu, Some(&cache), deadline)?;
    let cc_target = cc_target_fingerprint_with_deadline(&cc_info, target_cpu, deadline)?;
    build_c_cdylib_with_info(
        wasm, &cache, target_cpu, jobs, opt, false, false, &cc_info, &cc_target, deadline, out_so,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_c_cdylib_with_info(
    wasm: &[u8],
    cache: &Path,
    target_cpu: &str,
    jobs: Option<u32>,
    opt: COpt,
    guard_pages: bool,
    spectre_mitigations: bool,
    cc_info: &CcInfo,
    cc_target: &str,
    deadline: Option<Instant>,
    out_so: &Path,
) -> Res<()> {
    let timings = std::env::var_os("WTIME_AOT_TIMINGS").is_some();
    let t_total = Instant::now();
    let check_dl = |phase: &str| -> Res<()> {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Err(format!("{phase}: exceeded build time limit"));
        }
        Ok(())
    };
    check_dl("cgen init")?;
    let cache = crate::build::ensure_private_dir(cache)?;
    let obj_cache = crate::build::ensure_private_dir(&cache.join("c-obj"))?;
    let work_root = crate::build::ensure_private_dir(&cache.join("work"))?;
    check_dl("cgen source generation")?;
    let generated = generate_c_sources(
        wasm,
        opt,
        guard_pages,
        spectre_mitigations,
        timings,
        deadline,
    )?;
    check_dl("cgen source generation")?;

    let work_seq = NEXT_WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let work_raw = work_root.join(format!("c-{}-{work_seq}", std::process::id()));
    let _ = fs::remove_dir_all(&work_raw);
    let work = crate::build::ensure_private_dir(&work_raw)?;

    let write_res = (|| -> Res<()> {
        fs::write(work.join("wtime_aot_rt.h"), &generated.rt_h)
            .map_err(|e| format!("wtime_aot_rt.h: {e}"))?;
        fs::write(work.join("types.h"), &generated.types_h).map_err(|e| format!("types.h: {e}"))?;
        for (name, src) in &generated.extra_headers {
            fs::write(work.join(name), src).map_err(|e| format!("{name}: {e}"))?;
        }

        let mut base_hash = Sha256::new();
        hash_field(&mut base_hash, "wtime-aot-c-obj-v16", &[]);
        hash_field(&mut base_hash, "guard_pages", &[guard_pages as u8]);
        hash_field(&mut base_hash, "cc_ver", cc_info.version.as_bytes());
        hash_field(&mut base_hash, "cc_sha256", cc_info.cc_sha256.as_bytes());
        hash_field(
            &mut base_hash,
            "sys_headers_sha256",
            cc_info.sys_headers_sha256.as_bytes(),
        );
        hash_field(&mut base_hash, "target_cpu", target_cpu.as_bytes());
        hash_field(&mut base_hash, "cc_target", cc_target.as_bytes());
        hash_field(
            &mut base_hash,
            "cet_return",
            &[cc_info.has_cet_return as u8],
        );
        hash_field(
            &mut base_hash,
            "stack_clash",
            &[cc_info.has_stack_clash as u8],
        );
        hash_field(&mut base_hash, "opt", opt.tag().as_bytes());
        hash_field(&mut base_hash, "rt_h", generated.rt_h.as_bytes());
        hash_field(&mut base_hash, "types_h", generated.types_h.as_bytes());

        // Link strictly from verified private `work/obj_{idx}.o` files so cached objects are
        // checked for owner-private immutability + SHA-256 sidecar integrity with zero TOCTOU.
        // Hold a shared lock on `c-obj/.publish.lock` while scanning cache hits so concurrent
        // shard publications cannot expose a torn half-renamed `(.o, .o.sha256)` pair.
        let mut link_objs: Vec<PathBuf> = Vec::with_capacity(generated.shards.len());
        let mut to_compile: Vec<ShardJob> = Vec::new();
        let mut cache_hits = 0usize;
        {
            let _read_lock = crate::build::lock_file_shared_with_deadline(
                &obj_cache.join(".publish.lock"),
                deadline,
            )?;
            for (idx, (name, src, opt_flag, hdr_idx)) in generated.shards.iter().enumerate() {
                check_dl("cgen cache verify")?;
                let mut h = base_hash.clone();
                hash_field(&mut h, "opt_flag", opt_flag.as_bytes());
                if let Some(hi) = hdr_idx {
                    hash_field(
                        &mut h,
                        "extra_hdr",
                        generated.extra_headers[*hi].1.as_bytes(),
                    );
                } else {
                    hash_field(&mut h, "no_extra_hdr", &[]);
                }
                hash_field(&mut h, "src", src.as_bytes());
                let key = h.hex();
                let cached_obj = obj_cache.join(format!("{key}.o"));
                let cached_sha = obj_cache.join(format!("{key}.o.sha256"));
                let local_obj = work.join(format!("obj_{idx}.o"));
                link_objs.push(local_obj.clone());
                if let Some(verified_bytes) =
                    crate::build::verified_cached_artifact_bytes(&cached_obj, &cached_sha)
                {
                    fs::write(&local_obj, &verified_bytes)
                        .map_err(|e| format!("{}: {e}", local_obj.display()))?;
                    cache_hits += 1;
                } else {
                    let src_path = work.join(name);
                    fs::write(&src_path, src)
                        .map_err(|e| format!("{}: {e}", src_path.display()))?;
                    to_compile.push(ShardJob {
                        src_path,
                        local_obj,
                        cached_obj,
                        cached_sha,
                        key,
                        opt_flag,
                        src_len: src.len(),
                    });
                }
            }
        }
        to_compile.sort_by_key(|t| std::cmp::Reverse(t.src_len));

        let is_clang = cc_info.version.contains("clang");
        let t_comp = Instant::now();
        let n_workers = match jobs {
            Some(0) | None => std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(64),
            Some(j) => (j as usize).min(64),
        }
        .clamp(1, to_compile.len().max(1));
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let slowest: Mutex<(f64, String)> = Mutex::new((0.0, String::new()));

        // Workers compile strictly into private `work/obj_*.o` files; shared `c-obj/` publication
        // is deferred until AFTER linking and post-build `verify_cc_unchanged` succeed so a
        // mid-build compiler/header upgrade can never poison `c-obj/` under an old compiler key.
        std::thread::scope(|scope| {
            let jobs_slice = &to_compile;
            for _ in 0..n_workers {
                let idx_ref = &next_idx;
                let err_slot = &first_err;
                let slow_slot = &slowest;
                let cc_path_ref = &cc_info.cc_path;
                let has_cet_return = cc_info.has_cet_return;
                let has_stack_clash = cc_info.has_stack_clash;
                let work_ref = &work;
                scope.spawn(move || {
                    loop {
                        if err_slot.lock().unwrap().is_some() {
                            break;
                        }
                        if let Some(dl) = deadline
                            && Instant::now() >= dl
                        {
                            let mut e = err_slot.lock().unwrap();
                            if e.is_none() {
                                *e = Some("C shard compilation exceeded build time limit".into());
                            }
                            break;
                        }
                        let i = idx_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(job) = jobs_slice.get(i) else { break };
                        let t_one = Instant::now();
                        let cpu_flag = cc_target_cpu_flag(target_cpu);
                        let mut cmd = clean_cc_command(cc_path_ref);
                        cmd.args([
                            job.opt_flag,
                            &cpu_flag,
                            "-fPIC",
                            "-ffp-contract=off",
                            "-fno-math-errno",
                            "-fno-trapping-math",
                            "-fvisibility=hidden",
                            "-Wno-unused-variable",
                            "-Wno-unused-label",
                            "-Wno-unused-parameter",
                        ]);
                        if has_cet_return {
                            cmd.arg("-fcf-protection=return");
                        }
                        if has_stack_clash {
                            cmd.arg("-fstack-clash-protection");
                        }
                        if opt == COpt::Auto && job.opt_flag == "-O2" && is_clang {
                            cmd.args(["-fno-vectorize", "-fno-slp-vectorize"]);
                        }
                        cmd.arg("-I")
                            .arg(work_ref)
                            .arg("-c")
                            .arg(&job.src_path)
                            .arg("-o")
                            .arg(&job.local_obj);
                        let label =
                            format!("{} on {}", cc_path_ref.display(), job.src_path.display());
                        match run_cmd_with_deadline(cmd, &label, deadline) {
                            Ok(()) => {
                                let dt = t_one.elapsed().as_secs_f64();
                                let mut sl = slow_slot.lock().unwrap();
                                if dt > sl.0 {
                                    *sl = (
                                        dt,
                                        job.src_path
                                            .file_name()
                                            .unwrap()
                                            .to_string_lossy()
                                            .into_owned(),
                                    );
                                }
                            }
                            Err(msg) => {
                                let mut e = err_slot.lock().unwrap();
                                if e.is_none() {
                                    *e = Some(msg);
                                }
                            }
                        }
                    }
                });
            }
        });
        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
        let comp_dt = t_comp.elapsed();

        let t_link = Instant::now();
        let mut link = clean_cc_command(&cc_info.cc_path);
        link.arg("-shared");
        if cc_info.has_cet_return {
            link.arg("-fcf-protection=return");
        }
        if cc_info.has_lld {
            link.arg("-fuse-ld=lld");
        }
        link.arg("-o").arg(out_so).args(&link_objs);
        #[cfg(target_os = "linux")]
        link.arg("-pthread");
        #[cfg(unix)]
        link.arg("-lm");
        run_cmd_with_deadline(
            link,
            &format!("{} link", cc_info.cc_path.display()),
            deadline,
        )?;
        verify_cc_unchanged(cc_info, deadline)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if cc_info.has_cet_return {
            let so_bytes = fs::read(out_so).map_err(|e| format!("{}: {e}", out_so.display()))?;
            if !elf64_has_x86_shstk_property(&so_bytes) {
                return Err(format!(
                    "{}: linked DSO is missing required GNU_PROPERTY_X86_FEATURE_1_SHSTK property",
                    out_so.display()
                ));
            }
        }
        if !to_compile.is_empty() {
            check_dl("cgen publish")?;
            let _pub_lock =
                crate::build::lock_file_with_deadline(&obj_cache.join(".publish.lock"), deadline)?;
            for job in &to_compile {
                check_dl("cgen publish")?;
                let obj_bytes = fs::read(&job.local_obj)
                    .map_err(|e| format!("{}: {e}", job.local_obj.display()))?;
                let obj_sha = crate::sha256::hex(&obj_bytes);
                let obj_seq = NEXT_WORK_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_obj =
                    obj_cache.join(format!("{}.o.{}.{obj_seq}", job.key, std::process::id()));
                let mut tmp_opts = fs::OpenOptions::new();
                tmp_opts.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut tmp_opts, 0o600);
                let write_tmp = tmp_opts
                    .open(&tmp_obj)
                    .and_then(|mut f| std::io::Write::write_all(&mut f, &obj_bytes));
                if let Err(e) = write_tmp {
                    let _ = fs::remove_file(&tmp_obj);
                    return Err(format!("{}: {e}", tmp_obj.display()));
                }
                if let Err(e) = crate::build::mark_file_immutable(&tmp_obj, 0o444) {
                    let _ = fs::remove_file(&tmp_obj);
                    return Err(e);
                }
                if let Err(e) = fs::rename(&tmp_obj, &job.cached_obj)
                    .map_err(|e| {
                        format!(
                            "publishing object {} -> {}: {e}",
                            tmp_obj.display(),
                            job.cached_obj.display()
                        )
                    })
                    .and_then(|()| {
                        crate::build::publish_digest_sidecar(
                            &obj_cache,
                            &format!("{}.o", job.key),
                            &obj_sha,
                            &job.cached_sha,
                        )
                    })
                {
                    let _ = fs::remove_file(&tmp_obj);
                    let _ = fs::remove_file(&job.cached_obj);
                    let _ = fs::remove_file(&job.cached_sha);
                    return Err(e);
                }
            }
        }
        if timings {
            let (sl_t, sl_name) = slowest.into_inner().unwrap();
            eprintln!(
                "wtime-aot[c]: compile={:.0}ms (hits={}/{}, slowest={} {:.0}ms) link={:.0}ms total={:.0}ms",
                comp_dt.as_secs_f64() * 1000.0,
                cache_hits,
                generated.shards.len(),
                sl_name,
                sl_t * 1000.0,
                t_link.elapsed().as_secs_f64() * 1000.0,
                t_total.elapsed().as_secs_f64() * 1000.0,
            );
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work);
    write_res
}
