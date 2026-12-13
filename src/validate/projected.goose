namespace wval;

import std;
import types.error;
import types.features;
import types.types;
import decode.reader;
import decode.module;
import decode.decoder;
import validate.validator;

// Compiler input only. Selected instructions do not form executable bodies.
// Supply an empty arena, and keep visitor effects private until success.
root struct ProjectedModule {
    projection: wdec::Module&,
    instruction_counts: i64[>..] = [],
    policy: wtype::Config = wtype::Config {},
    ready: bool = false,
}

fn decode_body(p: const ProjectedModule&, bi: i64, out: wdec::Module&) -> wtype::Error {
    if !p.ready || bi < 0 || bi >= p.instruction_counts.len {
        return wtype::err_new(wtype::ErrorKind.Decode, "function body index out of bounds");
    }
    out.bodies.push(wdec::FunctionBodyRec { body_span: p.projection.bodies[bi].body_span, .. });
    var total: i64 = 0;
    let e = wdec::decode_single_body_into(p.projection.bytes, p.policy.features, p.policy.limits, out, out.bodies.len - 1, total);
    if !wtype::err_is_ok(e) { return e; }
    return wdec::budget_error(out.budget);
}

// Parse local groups without expanding them. Each opcode and each variable
// length immediate needs at least one byte after the declarations.
fn conservative_cost(bytes: const u8[:], features: wtype::FeatureSet) -> wdec::CachedBodyMetrics {
    var r = wdec::reader_new(bytes, features);
    let groups, e = wdec::r_count(r);
    if !wtype::err_is_ok(e) { return wdec::CachedBodyMetrics {}; }
    var n: i64 = 0;
    for _ in groups {
        let count, ec = wdec::r_u32(r);
        if !wtype::err_is_ok(ec) { return wdec::CachedBodyMetrics {}; }
        n += count;
        if n > 0xffffffff { return wdec::CachedBodyMetrics {}; }
        let _, et = wdec::decode_val_type(r);
        if !wtype::err_is_ok(et) { return wdec::CachedBodyMetrics {}; }
    }
    let size = wdec::r_remaining(r) as u32;
    return wdec::CachedBodyMetrics { hit: true, total_locals: n as u32, insn_count: size, imm_elems: size, .. };
}

fn try_validate_projected<Keep>(p: ProjectedModule&, bytes: const u8[:], cfg: const wtype::Config&) -> bool {
    fn init(bi: i64, size: i64) {}
    fn visit(bi: i64, op: wdec::Instruction) -> bool { return Keep(op); }
    return try_validate_projected_with(p, bytes, cfg, init, visit);
}

fn try_validate_projected_with<Init, Visit>(p: ProjectedModule&, bytes: const u8[:], cfg: const wtype::Config&) -> bool {
    return project(p, bytes, cfg, false, Init, Visit);
}

fn try_validate_streaming_with<Init, Visit>(p: ProjectedModule&, bytes: const u8[:], cfg: const wtype::Config&) -> bool {
    return project(p, bytes, cfg, true, Init, Visit);
}

fn project<Init, Visit>(p: ProjectedModule&, bytes: const u8[:], cfg: const wtype::Config&, streaming: bool) -> bool {
    if p.ready { return false; }
    var cache: wdec::CachedBodyMetrics[>..] = [];
    let m: wdec::Module& = p.projection;
    let e = wdec::decode_module_opt(bytes, cfg.features, cfg.limits, m, true);
    if !wtype::err_is_ok(e) { return false; }
    m.bytes.append(bytes);
    var budget = m.budget;
    for body in m.bodies {
        let cost = conservative_cost(wdec::mod_slice(m, body.body_span), cfg.features);
        if !cost.hit || !wdec::account(budget, cost.insn_count, cost.imm_elems, cfg.limits.max_instructions) { return false; }
        cache.push(cost);
    }
    var st = ValState {};
    let shell = validate_active(m, cfg.features, cfg.limits, st, cache);
    if !wtype::err_is_ok(shell) { return false; }
    var locals: i64 = 0;
    for bi in m.bodies.len {
        let span = m.bodies[bi].body_span;
        let first = m.insns.len;
        let offsets = m.insn_offsets.len;
        var count: i64 = 0;
        if streaming {
            var r = wdec::Reader { data: bytes[span.start..span.end], base: span.start, features: cfg.features, .. };
            let el = wdec::decode_body_locals(r, cfg.limits, m, bi, locals);
            if !wtype::err_is_ok(el) { return false; }
            let init = begin_body(m, cfg.features, bi, st);
            if !wtype::err_is_ok(init) { return false; }
            Init(bi, span.end - span.start);
            var depth: i64 = 1;
            while depth > 0 {
                let labels = m.u32_pool.len;
                let types = m.val_types.len;
                let handlers = m.resume_handlers.len;
                let catches = m.catches.len;
                if !wdec::account(m.budget, 1, 0, cfg.limits.max_instructions) { return false; }
                let op, ed = wdec::decode_one_insn(r, m, depth, cfg.limits.max_instructions);
                if !wtype::err_is_ok(ed) || m.budget.over_instructions || (m.saw_data_count_op && !m.has_data_count) { return false; }
                m.insns.push(op);
                let ev = validate_body_ops(m, cfg.features, cfg.limits.max_stack_height, st, m.insns.len - 1, 1);
                if !wtype::err_is_ok(ev) { return false; }
                if !Visit(bi, op) {
                    let _ = m.insns.pop();
                    m.u32_pool.resize(labels, 0);
                    m.val_types.resize(types, wtype::ValType {});
                    m.resume_handlers.resize(handlers, wdec::ResumeHandlerRec {});
                    m.catches.resize(catches, wdec::CatchRec {});
                }
                count += 1;
            }
            if st.ctrls.len != 0 || wdec::r_remaining(r) != 0 { return false; }
        } else {
            let ed = wdec::decode_single_body_into(bytes, cfg.features, cfg.limits, m, bi, locals);
            if !wtype::err_is_ok(ed) || m.budget.over_instructions || (m.saw_data_count_op && !m.has_data_count) { return false; }
            let ev = validate_function_body(m, cfg.features, cfg.limits, bi, st);
            if !wtype::err_is_ok(ev) { return false; }
            count = m.insns.len - first;
            Init(bi, count);
            var dest = first;
            for i in first..first + count {
                let op = m.insns[i];
                if Visit(bi, op) {
                    m.insns[dest] = op;
                    dest += 1;
                }
            }
            m.insns.resize(dest, wdec::Instruction {});
            m.insn_offsets.resize(offsets, 0);
        }
        m.bodies[bi].insns_start = first;
        m.bodies[bi].insns_len = m.insns.len - first;
        p.instruction_counts.push(count);
    }
    p.policy = cfg;
    p.ready = true;
    return true;
}
