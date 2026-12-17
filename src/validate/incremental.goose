namespace wval;

import std;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;

// The caller supplies fresh module and validator arenas. Store owned copies
// of the policy, bytes and cache reservations for later body requests.
root struct IncrementalModule {
    decoded: wdec::Module&,
    state: ValState&,
    policy: wtype::Config = wtype::Config {},
    pending: wdec::CachedBodyMetrics[>..] = [],
    ready: bool = false,
}

fn validate_incremental(inc: IncrementalModule&, bytes: const u8[:], cfg: const wtype::Config&,
                        cache: const wdec::CachedBodyMetrics[:]) -> wtype::Error {
    if inc.ready { return wtype::err_new(wtype::ErrorKind.Validation, "module already validated"); }
    let ef = wtype::features_validate(cfg.features);
    if !wtype::err_is_ok(ef) { return ef; }
    let ed = wdec::decode_with_body_filter(bytes, cfg.features, cfg.limits, inc.decoded, false, cache);
    if !wtype::err_is_ok(ed) { return ed; }
    let ev = validate_active(inc.decoded, cfg.features, cfg.limits, inc.state, cache);
    if !wtype::err_is_ok(ev) { return ev; }
    inc.policy = cfg;
    for bi in inc.decoded.bodies.len {
        inc.pending.push(if bi < cache.len { cache[bi] } else { wdec::CachedBodyMetrics {} });
    }
    inc.ready = true;
    return wtype::err_ok();
}

fn is_body_validated(inc: const IncrementalModule&, bi: i64) -> bool {
    return inc.ready && bi >= 0 && bi < inc.pending.len && !inc.pending[bi].hit;
}

fn ensure_body_validated(inc: IncrementalModule&, bi: i64) -> wtype::Error {
    if !inc.ready || bi < 0 || bi >= inc.pending.len {
        return wtype::err_new(wtype::ErrorKind.Validation, "function body index out of bounds");
    }
    if !inc.pending[bi].hit { return wtype::err_ok(); }
    let e = materialize_body(inc.decoded, inc.state, inc.policy, bi, inc.pending[bi]);
    if wtype::err_is_ok(e) { inc.pending[bi].hit = false; }
    return e;
}

// Decode against a fresh per-body budget. The enclosing module already
// paid for the reservation. Publish appended spans only after validation.
fn materialize_body(m: wdec::Module&, st: ValState&, cfg: const wtype::Config&, bi: i64,
                    cost: wdec::CachedBodyMetrics) -> wtype::Error {
    let budget = m.budget;
    let data_op = m.saw_data_count_op;
    let body = m.bodies[bi];
    let ops = m.insns.len;
    let types = m.val_types.len;
    let nlocals = m.local_types.len;
    let labels = m.u32_pool.len;
    let catches = m.catches.len;
    let handlers = m.resume_handlers.len;
    let left = st.type_work_left;
    var locals: i64 = 0;
    m.budget = wdec::DecodeBudget {};
    m.saw_data_count_op = false;
    var e = wdec::decode_single_body_into(m.bytes, cfg.features, cfg.limits, m, bi, locals);
    if wtype::err_is_ok(e) { e = wdec::budget_error(m.budget); }
    if wtype::err_is_ok(e) && m.saw_data_count_op && !m.has_data_count {
        e = wtype::err_new(wtype::ErrorKind.Decode, "data count section required");
    }
    if wtype::err_is_ok(e) && (locals > cost.total_locals || m.budget.instructions > cost.insn_count
        || m.budget.immediates > cost.imm_elems) {
        e = wtype::err_new(wtype::ErrorKind.ResourceLimit, "cached body reservation exceeded");
    }
    m.budget = budget;
    m.saw_data_count_op = m.saw_data_count_op || data_op;
    if wtype::err_is_ok(e) {
        e = validate_function_body(m, cfg.features, cfg.limits, bi, st);
        if st.type_work_left < 0 && st.instruction >= ops && st.instruction < m.insn_offsets.len {
            e = wtype::err_at(wtype::ErrorKind.ResourceLimit, "type validation work budget exhausted", m.insn_offsets[st.instruction]);
        }
    }
    if !wtype::err_is_ok(e) {
        m.bodies[bi] = body;
        m.insns.resize(ops, wdec::Instruction {});
        m.insn_offsets.resize(ops, 0);
        m.val_types.resize(types, wtype::ValType {});
        m.local_types.resize(nlocals, wtype::ValType {});
        m.u32_pool.resize(labels, 0);
        m.catches.resize(catches, wdec::CatchRec {});
        m.resume_handlers.resize(handlers, wdec::ResumeHandlerRec {});
        m.saw_data_count_op = data_op;
        st.type_work_left = left;
    }
    return e;
}
