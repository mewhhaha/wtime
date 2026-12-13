import std;
import os;
import types.error;
import types.features;
import decode.decoder;
import decode.module;
import validate.validator;
import validate.incremental;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}

// Rust fast_call_budget_exhaustion_reports_resource_limit_not_validation.
// The first function returns a pair. The cached caller drops both results.
fn check(limit: i64, bad: bool) {
    var bytes: u8[44] = [
        0, 0x61, 0x73, 0x6d, 1, 0, 0, 0,
        1, 10, 2, 0x60, 1, 0x7f, 2, 0x7f, 0x7f, 0x60, 0, 0,
        3, 3, 2, 0, 1, 10, 17, 2,
        6, 0, 0x41, 0, 0x41, 0, 0x0b,
        8, 0, 0x41, 1, 0x10, 0, 0x1a, 0x1a, 0x0b,
    ];
    if bad { bytes[40] = 2; }
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_type_work = limit;
    var m = wdec::Module {};
    var state = wval::ValState {};
    var inc = wval::IncrementalModule { decoded: m, state: state, .. };
    let cache: wdec::CachedBodyMetrics[2] = [
        wdec::CachedBodyMetrics {}, wdec::CachedBodyMetrics { hit: true, insn_count: 5, .. },
    ];
    let e = wval::validate_incremental(inc, bytes, cfg, cache);
    if limit < 5 {
        require(e.kind == wtype::ErrorKind.ResourceLimit && !inc.ready, "type limit");
        return;
    }
    require(wtype::err_is_ok(e) && wval::is_body_validated(inc, 0) && !wval::is_body_validated(inc, 1), "initial state");
    require(m.insns.len == 3 && m.bodies[1].insns_len == 0, "body deferred");
    cfg.limits.max_type_work = 0;
    bytes[40] = 1;
    let oob = wval::ensure_body_validated(inc, 2);
    require(!wval::is_body_validated(inc, 2) && oob.kind == wtype::ErrorKind.Validation, "bounds");
    for _ in 2 {
        let v = wval::ensure_body_validated(inc, 1);
        if bad || limit < 7 {
            if bad { require(v.kind == wtype::ErrorKind.Validation, "deferred invalid call"); }
            else { require(v.kind == wtype::ErrorKind.ResourceLimit && v.has_offset && v.offset == 39, "work limit"); }
            require(m.insns.len == 3 && m.bodies[1].insns_len == 0 && !wval::is_body_validated(inc, 1), "failed body rollback");
        } else {
            require(wtype::err_is_ok(v) && wval::is_body_validated(inc, 1), "deferred call");
            require(m.insns.len == 8 && m.bodies[1].insns_len == 5 && m.budget.instructions == 8, "one materialization");
        }
    }
}

fn main() {
    for limit in 1..21 { check(limit, false); }
    check(20, true);
}
