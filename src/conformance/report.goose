namespace wconf;

import std;
import os;
import json;
import decode.reader;
import types.features;
import runtime.store;
import conformance.compatibility;
import conformance.wast;
import conformance.workers;
import conformance_options;

fn path_separator(c: u8) -> bool {
    return c == '/' || (WINDOWS_PATHS && c == 92);
}

let RUN_USAGE = "usage: run --mode decoded|portable|reference|compact|register --profile mvp|stable-core|all-phase3-core --suite name --filter prefix|all --report path";

fn report_fatal(msg: const u8[:]) {
    write_stderr(str(msg, "\n"));
    exit(1);
}

// The bootstrap filesystem calls return a boolean. Diagnose observable path
// errors after failure and keep a generic fallback for other I/O failures.
fn file_failure(path: const u8[:], fallback: const u8[:], reading: bool = false) {
    if is_dir(path) { report_fatal("Is a directory (os error 21)"); }
    for i in 1..path.len {
        if !path_separator(path[i]) || path_separator(path[i-1]) { continue; }
        if file_exists(path[..i]) && !is_dir(path[..i]) { report_fatal("Not a directory (os error 20)"); }
        if !is_dir(path[..i]) { report_fatal("No such file or directory (os error 2)"); }
    }
    if reading && !file_exists(path) { report_fatal("No such file or directory (os error 2)"); }
    report_fatal(fallback);
}

fn require_text(src: const u8[:]) {
    if !wdec::is_valid_utf8(src) { report_fatal("stream did not contain valid UTF-8"); }
}

fn suite_config(profile: const u8[:]) -> wtype::Config {
    var cfg = wtype::config_all_phase3();
    if profile == "mvp" { cfg.features = wtype::features_mvp(); }
    else if profile == "stable-core" { cfg.features = wtype::features_stable_core(); }
    else if profile != "all-phase3-core" { report_fatal("unknown profile"); }
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = 10000000;
    cfg.limits.max_call_depth = 512;
    cfg.limits.max_memory_pages = 0xffffffffffffffff;
    cfg.limits.max_memory_bytes = 67108864;
    return cfg;
}

root struct SuiteReport {
    events: ScriptEvents = ScriptEvents {},
    counts: WastResult = WastResult {},
    hashes: u8[>..] = [],
    errors: u8[>..] = [],
    notes: u8[>..] = [],
}

fn log_error(r: SuiteReport&, msg: const u8[:]) {
    if r.errors.len > 0 { r.errors.push(','); }
    json::format_string(r.errors, msg);
}

fn selection_error(r: SuiteReport&, msg: const u8[:]) {
    r.counts.failed += 1;
    log_error(r, msg);
}

fn matches_stem(path: const u8[:], prefix: const u8[:], exact: bool) -> bool {
    var start: i64 = 0;
    var end = path.len;
    for i in path.len {
        if path_separator(path[i]) { start = i + 1; end = path.len; }
        if path[i] == '.' && i > start { end = i; }
    }
    let stem = path[start..end];
    if exact { return stem == prefix; }
    return prefix == "all" || starts_with(stem, prefix);
}

fn run_file(r: SuiteReport&, cfg: wtype::Config, path: const u8[:], expected: const u8[:]) {
    var src: u8[>..] = [];
    if !read_file(path, src) {
        selection_error(r, "missing corpus; run python3 tools/checks/fetch_corpus.py");
        return;
    }
    var digest: u8[>..] = [];
    script_sha256(src, digest);
    if expected.len > 0 && digest != expected {
        selection_error(r, str("corpus integrity error: ", path));
        return;
    }
    write_stderr(str("running ", path, "\n"));
    require_text(src);
    format(r.hashes, ";", path, ":", digest);
    let legacy = starts_with(path, "mvp/") || find(path, "/mvp/") >= 0;
    var config = cfg;
    if legacy {
        config.features.mutable_globals = true;
        if r.notes.len == 0 {
            json::format_string(r.notes, "Historical wg-1.0 corpus enables mutable-global imports/exports; strict mvp policy remains the default for other suites. Historical segment syntax and NaN directives are normalized before encoding. Historical segment-does-not-fit unlinkable assertions use current trapping-instantiation outcomes.");
        }
    }
    var messages: u8[>..] = [];
    var ends: i64[>..] = [];
    let result = run_wast_script_logged(src, config, legacy, messages, r.notes, ends,
        WORKER_WATCHDOG_MS, false, null, r.events);
    if r.events.overflow {
        selection_error(r, "instrumentation counter overflow");
        r.events.overflow = false;
    }
    r.counts.selected += result.selected;
    r.counts.failed += result.failed;
    r.counts.unsupported += result.unsupported;
    r.counts.text_errors += result.text_errors;
    r.counts.compatibility += result.compatibility;
    r.counts.workers += result.workers;
    var at: i64 = 0;
    if messages.len > 0 && (ends.len == 0 || ends[ends.len - 1] != messages.len) { ends.push(messages.len); }
    for end in ends {
        let last = if messages[end - 1] == '\n' { end - 1 } else { end };
        log_error(r, str(path, ": ", messages[at..last]));
        at = end;
    }
}

struct CorpusFile {
    path: const u8[:],
    digest: const u8[:],
}

fn run_suite(r: SuiteReport&, cfg: wtype::Config, suite: const u8[:], prefix: const u8[:]) {
    let lock_path = "docs/architecture/corpus-lock.json";
    var lock: u8[>..] = [];
    if !read_file(lock_path, lock) { report_fatal(str("missing/unreadable corpus file ", lock_path, ": No such file or directory (os error 2)")); }
    r.hashes.append("corpus-lock:");
    script_sha256(lock, r.hashes);
    if file_exists(suite) && !is_dir(suite) {
        if !matches_stem(suite, prefix, false) { selection_error(r, "zero selected files"); return; }
        run_file(r, cfg, suite, "");
        return;
    }
    var nodes: json::Node[>..] = [];
    var decoded: u8[>..] = [];
    let manifest, err = json::parse(lock, nodes, decoded);
    if err.len > 0 { report_fatal(err); }
    let group = json::member(json::member(manifest, "suites"), suite);
    let files = json::member(manifest, "files");
    var selected: CorpusFile[>..] = [];
    if files {
        json::each(files) { item =>
            let path, ok = json::as_string(json::member(item, "path"));
            let digest, valid = json::as_string(json::member(item, "sha256"));
            if !ok || !valid || digest.len != 64 { report_fatal("invalid corpus lock"); }
            if matches_stem(path, prefix, false) {
                var wanted = false;
                if group {
                    json::each(group) { file =>
                        let name, _ = json::as_string(file);
                        if name == path { wanted = true; }
                    }
                } else {
                    let source, _ = json::as_string(json::member(item, "source"));
                    wanted = source == "spec" && matches_stem(path, suite, true);
                }
                if wanted { selected.push(CorpusFile { path: path, digest: digest }); }
            }
        }
    }
    if selected.len == 0 { selection_error(r, str("zero selected files or unsupported suite: ", suite)); return; }
    sort(selected) { a, b => compare(a.path, b.path) < 0 };
    for file in selected {
        if starts_with(file.path, "../tests/") {
            run_file(r, cfg, file.path[3..], file.digest);
        } else {
            run_file(r, cfg, str(".cache/", file.path), file.digest);
        }
    }
}

fn shell_arg(out: u8[>..]&, arg: const u8[:]) {
    out.push(39);
    for c in arg {
        if c == 39 { out.append("'\\''"); }
        else { out.push(c); }
    }
    out.push(39);
}

// Capture the build's actual source hashes instead of using the current
// checkout, which may have changed since the executable was built.
fn append_identity(out: u8[>..]&, exe: const u8[:]) {
    var binary: u8[>..] = [];
    var digest: u8[>..] = [];
    if !read_file(exe, binary) { report_fatal("cannot read runner binary"); }
    script_sha256(binary, digest);
    var meta: u8[>..] = [];
    if read_file(str(exe, ".json"), meta) {
        var nodes: json::Node[>..] = [];
        var decoded: u8[>..] = [];
        let root, err = json::parse(meta, nodes, decoded);
        let hash, ok = json::as_string(json::member(root, "binary_sha256"));
        if err.len == 0 && ok && digest == hash && meta[0] == '{' && meta[meta.len - 1] == '}' {
            out.append(meta[1..meta.len - 1]);
            return;
        }
    }
    format(out, "\"engine_revision\":\"uncommitted\",\"implementation_sources\":{},\"binary_sha256\":\"", digest, "\"");
}

fn append_opcodes(out: u8[>..]&, events: const ScriptEvents&) {
    if !events.coverage { out.append("null"); return; }
    out.push('[');
    var keys: u16[>..] = [];
    wrt::opcode_keys(events.opcodes, keys);
    for i in keys.len {
        if i > 0 { out.push(','); }
        format(out, keys[i]);
    }
    out.push(']');
}

fn append_counters(out: u8[>..]&, events: const ScriptEvents&) {
    out.append(",\"execution_counts\":");
    if !events.counters || !events.observed {
        out.append("null,\"preparation_summary\":null");
        return;
    }
    // Neither default policy publishes a Compact artifact. All dispatches
    // use source instructions when event collection is enabled.
    format(out, "{\"total_dispatched_source_events\":", events.dispatches,
        ",\"optimized_compact_source_events\":0,\"decoded_fallback_source_events\":", events.dispatches,
        "},\"preparation_summary\":{\"compile_count\":", events.compiled,
        ",\"published_artifacts\":0,\"accepted\":0,\"declined\":0,\"attempted_work_known_sum\":0",
        ",\"unpublished_artifacts\":", events.compiled, ",\"attempted_work_unknown_artifacts\":", events.compiled,
        ",\"artifact_retained_budget_bytes\":0,\"artifact_retained_budget_bytes_basis\":",
        "\"conservative capacity plus headers, not allocator physical bytes\",\"peak_artifact_retained_budget_bytes\":0}");
}

fn suite_cli(argv: u8[:][>..]&, coverage: bool = false, counters: bool = false) {
    var mode_idx: i64 = -1;
    var profile: i64 = -1;
    var suite: i64 = -1;
    var dest: i64 = -1;
    var filter_idx: i64 = -1;
    var threshold = false;
    var i: i64 = 2;
    while i < argv.len {
        if i + 1 >= argv.len { report_fatal("missing option value"); }
        let opt = argv[i];
        let val = argv[i + 1];
        if opt == "--mode" { mode_idx = i + 1; }
        else if opt == "--profile" { profile = i + 1; }
        else if opt == "--suite" { suite = i + 1; }
        else if opt == "--filter" { filter_idx = i + 1; }
        else if opt == "--report" { dest = i + 1; }
        else if opt == "--register-entry-threshold" {
            if threshold { report_fatal("duplicate --register-entry-threshold"); }
            let n, ok = parse_uint(val);
            if !ok || val.len == 0 || val[0] == '+' { report_fatal("register entry threshold must be a positive u64"); }
            if n == 0 { report_fatal("register entry threshold must be positive"); }
            threshold = true;
        } else { report_fatal(str("unknown option ", opt)); }
        i += 2;
    }
    let mode = if mode_idx < 0 { "decoded" } else { argv[mode_idx] };
    let prefix = if filter_idx < 0 { "all" } else { argv[filter_idx] };
    if mode != "decoded" && mode != "portable" && mode != "reference" && mode != "compact" && mode != "register" {
        report_fatal(str("unknown execution mode ", mode));
    }
    if threshold && mode != "register" { report_fatal("--register-entry-threshold requires --mode register"); }
    if profile < 0 { report_fatal("missing profile"); }
    let cfg = suite_config(argv[profile]);
    if suite < 0 { report_fatal("missing suite"); }
    if dest < 0 { report_fatal("missing report"); }
    // Default release builds do not enable Rust's optional execution policies.
    if mode == "reference" { report_fatal("DisabledFeature: unavailable execution policy: Reference"); }
    if mode == "compact" { report_fatal("DisabledFeature: unavailable execution policy: Compact"); }
    if mode == "register" { report_fatal("DisabledFeature: unavailable execution policy: Register"); }
    var r = SuiteReport {};
    r.events.coverage = coverage;
    r.events.counters = counters;
    run_suite(r, cfg, argv[suite], prefix);
    let c = r.counts;
    var replay: u8[>..] = [];
    shell_arg(replay, argv[0]);
    replay.append(" --allow-files / --");
    for j in 1..argv.len { replay.push(' '); shell_arg(replay, argv[j]); }
    var out: u8[>..] = [];
    format(out, "{\"profile\":\"", argv[profile], "\",\"execution_mode\":\"", mode, "\"",
        ",\"register_entry_threshold\":null,\"register_strategy\":\"disabled\",\"instrumented\":", if coverage || counters { "true" } else { "false" }, ",\"suite\":");
    json::format_string(out, argv[suite]);
    out.append(",\"source_hash\":");
    json::format_string(out, r.hashes);
    out.push(',');
    append_identity(out, argv[0]);
    format(out, ",\"text_tool\":\"wtime Goose\",\"text_tool_errors\":", c.text_errors,
        ",\"resource_limits\":{\"fuel_per_invoke\":", cfg.limits.fuel, ",\"max_call_depth\":", cfg.limits.max_call_depth,
        ",\"max_memory_pages\":", cfg.limits.max_memory_pages, ",\"max_memory_bytes\":", cfg.limits.max_memory_bytes,
        ",\"worker_watchdog_ms\":", WORKER_WATCHDOG_MS, "},\"executed_opcodes\":");
    append_opcodes(out, r.events);
    format(out, ",\"compatibility\":[", r.notes,
        "],\"compatibility_assertions\":", c.compatibility, ",\"selected\":", c.selected, ",\"executed\":", c.selected,
        ",\"failed\":", c.failed, ",\"skipped\":0,\"unsupported\":", c.unsupported, ",\"replay\":");
    json::format_string(out, replay);
    format(out, ",\"errors\":[", r.errors, "]");
    append_counters(out, r.events);
    format(out, ",\"worker_stores_observed\":", c.workers, "}\n");
    let path = argv[dest];
    var parent_end: i64 = 0;
    for j in 1..path.len { if path_separator(path[j]) { parent_end = j; } }
    for j in 1..path.len {
        if !path_separator(path[j]) || is_dir(path[..j]) { continue; }
        if !make_dir(path[..j]) && !is_dir(path[..j]) {
            if file_exists(path[..j]) {
                if j == parent_end { report_fatal("File exists (os error 17)"); }
                report_fatal("Not a directory (os error 20)");
            }
            report_fatal("cannot create report directory");
        }
    }
    if !write_file(path, out) { file_failure(path, "cannot write report"); }
    write_stdout(str("selected=", c.selected, " executed=", c.selected, " failed=", c.failed, " skipped=0 unsupported=", c.unsupported, "\n"));
    if c.selected == 0 || c.failed != 0 || c.unsupported != 0 { report_fatal(str("conformance failed; see ", path)); }
}
