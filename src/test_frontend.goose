// Replay the module entrypoints exercised by Rust v0.15.0's unit tests.
// Each case supplies the feature switches and limits used by its caller.
import std;
import os;
import types.error;
import types.parallel;
import types.features;
import decode.decoder;
import decode.module;
import validate.validator;
import validate.streaming;
import validate.projected;

// These Rust assertions inspect successful decodes beyond the verdict.
fn decoded_fields(m: const wdec::Module&, name: const u8[:]) -> bool {
    if name == "metadata::tests::t158_case_01" || name == "metadata::tests::t158_case_02" || name == "metadata::tests::t158_case_03" {
        var hints = wdec::BranchHints {};
        wdec::inspect_branch_hints(m, hints);
        if name == "metadata::tests::t158_case_01" {
            return hints.hints.len == 1 && hints.hints[0].likely && hints.diag_starts.len == 0;
        }
        return hints.ignored_sections == 1 && hints.hints.len == 0 && m.bodies.len == 1;
    }
    if name == "module::tests::t017_sections_and_absolute_offsets" {
        let start = m.insn_offsets[0];
        return m.insns[0].imm_kind == wdec::IMM_I32 && m.insns[0].a == 42 && m.bytes[start] == 0x41
            && m.bytes[start + 1] == 42 && m.insn_offsets.len == m.insns.len && m.bytes[m.insn_offsets[1]] == 11;
    }
    if name == "module::tests::t023_custom_sections_preserved" {
        let payload: u8[3] = [255, 0, 1];
        return m.customs.len == 2 && wdec::mod_slice(m, m.customs[0].name) == "xyz"
            && wdec::mod_slice(m, m.customs[0].data) == payload && wdec::mod_slice(m, m.customs[1].name).len == 0;
    }
    if name == "module::tests::t024_data_spans" {
        let payload: u8[3] = [1, 2, 3];
        return m.data[0].mode == wdec::SegmentModeKind.Passive && wdec::mod_slice(m, m.data[0].bytes) == payload;
    }
    if name == "module::tests::t024_empty_group_and_nonnull_legacy_elements" {
        return m.type_groups[0].len == 0 && !m.elements[0].ref_type.nullable;
    }
    if name == "module::tests::t085_invalid_page_size_is_semantic" { return m.memories[0].page_size_log2 == 17; }
    if name == "module::tests::t141_compact_imports" {
        return m.imports.len == 2 && wdec::mod_slice(m, m.imports[1].name_span) == "b";
    }
    if name == "module::tests::t145_exact_import_and_table_initializer" {
        return m.imports[0].kind == wdec::ImportKindTag.ExactFunc && m.imports[0].type_idx == 0
            && m.tables[0].has_init && m.insns[m.tables[0].init.start].opcode == 0xd2;
    }
    if name == "module::tests::t146_descriptors_and_reference_blocks" {
        return m.subtypes[0].has_descriptor && m.subtypes[0].descriptor == 1
            && m.subtypes[1].has_describes && m.subtypes[1].describes == 0;
    }
    if name == "module::tests::t163_bounded_decode_all_sections_and_skip_immediates" {
        if m.functions.len == 1 { return m.bodies[0].locals_len == 0; }
        for body in m.bodies { if body.insns_len != 2 { return false; } }
        return m.bodies.len == 4;
    }
    return true;
}

fn projection_matches(bytes: const u8[:], cfg: const wtype::Config&, name: const u8[:]) -> bool {
    let batches = name == "acceptance::projected_validation_checks_discarded_ops_and_aggregate_limits";
    let scalar = name == "acceptance::streamed_scalar_operands_match_full_decoding";
    let tables = name == "acceptance::streaming_projection_rejects_bad_tails_and_preserves_complex_operands";
    if !batches && !scalar && !tables { return true; }
    var arena = wdec::Module {};
    var p = wval::ProjectedModule { projection: arena, .. };
    var ops: u16[>..] = [];
    var sizes: i64[>..] = [];
    fn init(bi: i64, size: i64) { sizes.push(size); }
    fn visit(bi: i64, op: wdec::Instruction) -> bool {
        ops.push(op.opcode);
        return scalar || (tables && op.opcode == 0x0e);
    }
    let projected = if batches { wval::try_validate_projected_with(p, bytes, cfg, init, visit) }
        else { wval::try_validate_streaming_with(p, bytes, cfg, init, visit) };
    var full = wdec::Module {};
    let ed = wdec::decode_module(bytes, cfg.features, cfg.limits, full);
    if !wtype::err_is_ok(ed) { return !projected && !p.ready; }
    let ev = wval::validate_module(full, cfg.features, cfg.limits);
    if !wtype::err_is_ok(ev) || (batches && cfg.limits.max_instructions == 4) { return !projected && !p.ready; }
    if !projected || !p.ready || p.instruction_counts.len != full.bodies.len || sizes.len != full.bodies.len { return false; }
    var restored = wdec::Module {};
    var pos: i64 = 0;
    for bi in full.bodies.len {
        let body = full.bodies[bi];
        let size = if batches { body.insns_len } else { body.body_span.end - body.body_span.start };
        if sizes[bi] != size || p.instruction_counts[bi] != body.insns_len { return false; }
        let e = wval::decode_body(p, bi, restored);
        if !wtype::err_is_ok(e) || restored.bodies[bi].insns_len != body.insns_len { return false; }
        for i in body.insns_len {
            let idx = body.insns_start + i;
            let ip = restored.bodies[bi].insns_start + i;
            if ops[pos] != full.insns[idx].opcode || restored.insns[ip] != full.insns[idx]
                || restored.insn_offsets[ip] != full.insn_offsets[idx] { return false; }
            pos += 1;
        }
    }
    let oob = wval::decode_body(p, full.bodies.len, restored);
    if wtype::err_is_ok(oob) || pos != ops.len || arena.insn_offsets.len != 0 { return false; }
    if batches {
        var filtered = wdec::Module {};
        var q = wval::ProjectedModule { projection: filtered, .. };
        fn keep(op: wdec::Instruction) -> bool { return op.opcode == 0x20; }
        if !wval::try_validate_projected(q, bytes, cfg, keep) { return false; }
        return arena.bodies[1].locals_len == 2 && arena.insns.len == 0 && filtered.insns.len == 1
            && filtered.insns[0].opcode == 0x20 && filtered.insns[0].a == 2;
    }
    if tables {
        var shallow = cfg;
        shallow.limits.max_stack_height = 1;
        var second = wdec::Module {};
        var q = wval::ProjectedModule { projection: second, .. };
        if wval::try_validate_streaming_with(q, bytes, shallow, init, visit) { return false; }
        return arena.insns.len == 1 && arena.insns[0] == full.insns[2] && arena.u32_pool == full.u32_pool;
    }
    return arena.insns == full.insns;
}

fn check(bytes: const u8[:], cfg: const wtype::Config&, stage: const u8[:], name: const u8[:], out: u8[>..]&) -> wtype::Error {
    var m = wdec::Module {};
    if stage == "decode" {
        let e = wdec::decode_module(bytes, cfg.features, cfg.limits, m);
        if wtype::err_is_ok(e) && !decoded_fields(m, name) { print("decoded fields differ"); exit(1); }
        return e;
    }
    let ef = wtype::features_validate(cfg.features);
    if !wtype::err_is_ok(ef) { return ef; }
    if stage == "stream" { return wval::validate_module_streaming(bytes, cfg.features, cfg.limits, m); }
    fn report(decoded: const wdec::Module&, policy: const wtype::Config&, bounds: const wval::FunctionBounds[:]) {
        if bounds.len != decoded.bodies.len || decoded.bytes != bytes || policy != cfg { exit(1); }
        for b in bounds { format(out, " ", b.stack_peak, "/", b.maximum_nesting); }
    }
    return wval::with_validated_module(bytes, cfg, report);
}

fn main() {
    if wtype::dispatch_ordered_worker(wval::validation_worker) { return; }
    let argv = args();
    var bytes: u8[>..] = [];
    if argv.len < 5 || !read_file(argv[2], bytes) { exit(2); }
    var cfg = wtype::config_all_phase3();
    let mask, ok = parse_int(argv[3]);
    if !ok { exit(2); }
    cfg.features = wtype::FeatureSet {
        mutable_globals: (mask & (1 << 0)) != 0,
        saturating_float_to_int: (mask & (1 << 1)) != 0,
        sign_extension: (mask & (1 << 2)) != 0,
        multi_value: (mask & (1 << 3)) != 0,
        reference_types: (mask & (1 << 4)) != 0,
        bulk_memory: (mask & (1 << 5)) != 0,
        simd128: (mask & (1 << 6)) != 0,
        tail_call: (mask & (1 << 7)) != 0,
        extended_const: (mask & (1 << 8)) != 0,
        function_references: (mask & (1 << 9)) != 0,
        gc: (mask & (1 << 10)) != 0,
        multi_memory: (mask & (1 << 11)) != 0,
        relaxed_simd: (mask & (1 << 12)) != 0,
        exception_handling: (mask & (1 << 13)) != 0,
        memory64: (mask & (1 << 14)) != 0,
        threads: (mask & (1 << 15)) != 0,
        compact_imports: (mask & (1 << 16)) != 0,
        wide_arithmetic: (mask & (1 << 17)) != 0,
        stack_switching: (mask & (1 << 18)) != 0,
        custom_page_sizes: (mask & (1 << 19)) != 0,
        custom_descriptors: (mask & (1 << 20)) != 0,
        branch_hinting: (mask & (1 << 21)) != 0,
    };
    var pos: i64 = 5;
    while pos < argv.len {
        if pos + 1 >= argv.len { exit(2); }
        let name = argv[pos];
        let val, parsed = parse_int(argv[pos + 1]);
        if !parsed || val < 0 { exit(2); }
        if name == "max_module_bytes" { cfg.limits.max_module_bytes = val; }
        else if name == "max_types" { cfg.limits.max_types = val; }
        else if name == "max_functions" { cfg.limits.max_functions = val; }
        else if name == "max_memories" { cfg.limits.max_memories = val; }
        else if name == "max_tables" { cfg.limits.max_tables = val; }
        else if name == "max_globals" { cfg.limits.max_globals = val; }
        else if name == "max_tags" { cfg.limits.max_tags = val; }
        else if name == "max_locals" { cfg.limits.max_locals = val; }
        else if name == "max_total_locals" { cfg.limits.max_total_locals = val; }
        else if name == "max_stack_height" { cfg.limits.max_stack_height = val; }
        else if name == "max_call_depth" { cfg.limits.max_call_depth = val; }
        else if name == "max_memory_pages" { cfg.limits.max_memory_pages = val as u64; }
        else if name == "max_memory_bytes" { cfg.limits.max_memory_bytes = val as u64; }
        else if name == "max_store_memory_bytes" { cfg.limits.max_store_memory_bytes = val as u64; }
        else if name == "max_store_table_elements" { cfg.limits.max_store_table_elements = val as u64; }
        else if name == "max_store_objects" { cfg.limits.max_store_objects = val; }
        else if name == "max_table_elements" { cfg.limits.max_table_elements = val as u64; }
        else if name == "max_canonical_types" { cfg.limits.max_canonical_types = val; }
        else if name == "max_canonical_type_bytes" { cfg.limits.max_canonical_type_bytes = val; }
        else if name == "max_gc_mark_work" { cfg.limits.max_gc_mark_work = val; }
        else if name == "max_gc_bytes" { cfg.limits.max_gc_bytes = val; }
        else if name == "max_continuation_bytes" { cfg.limits.max_continuation_bytes = val; }
        else if name == "max_type_work" { cfg.limits.max_type_work = val; }
        else if name == "max_rec_group_size" { cfg.limits.max_rec_group_size = val; }
        else if name == "max_elements" { cfg.limits.max_elements = val; }
        else if name == "max_data_segments" { cfg.limits.max_data_segments = val; }
        else if name == "max_instructions" { cfg.limits.max_instructions = val; }
        else if name == "fuel" { cfg.limits.fuel = val as u64; }
        else if name == "compile_threads" { cfg.limits.compile_threads = val; }
        else { exit(2); }
        pos += 2;
    }
    if argv[1] == "validate" && !projection_matches(bytes, cfg, argv[4]) { print("projection mismatch"); exit(1); }
    var bounds: u8[>..] = [];
    let err = check(bytes, cfg, argv[1], argv[4], bounds);
    if wtype::err_is_ok(err) { print("None", bounds); }
    else {
        var msg: u8[>..] = [];
        wtype::format_error(msg, err);
        print(msg);
    }
}
