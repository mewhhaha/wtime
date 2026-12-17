// Recursive type identity tests from wtime-runtime/src/canonical.rs.
// Exercise the decoder, validator and persistent engine together where possible.
import std;
import os;
import binary;
import types.error;
import types.features;
import decode.module;
import runtime.engine;
import runtime.canonical;
import runtime.store;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("canonical types: ", label); exit(1); }
}

fn compile(eng: wrt::Engine&, section: const u8[:], rejection: const u8[:] = "") -> i64 {
    var bytes: u8[>..] = [0,97,115,109,1,0,0,0,1];
    bytes.push(section.len as u8);
    bytes.append(section);
    let mid, err = wrt::engine_compile_index(eng, bytes);
    if rejection.len == 0 {
        if !wtype::err_is_ok(err) { print("unexpected error ", err.kind, " ", err.msg); exit(1); }
    } else if err.kind != wtype::ErrorKind.ResourceLimit || err.msg != rejection || mid != -1 {
        print("expected ", rejection, " got ", err.kind, " ", err.msg);
        exit(1);
    }
    check(eng.canonical_ids.len == eng.pool.subtypes.len, "module to canonical mapping");
    return mid;
}

fn recursive_groups() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let _ = compile(eng, [1,0x4e,0]);
    check(eng.canonical_parents.len == 0, "empty group");
    let a = compile(eng, [1,0x4e,1,0x5f,1,0x63,0,0]);
    let b = compile(eng, [2,0x60,0,0,0x4e,1,0x5f,1,0x63,1,0]);
    let id = wrt::canonical_id(eng, a, 0);
    check(id == wrt::canonical_id(eng, b, 1), "renumbered recursive reference");
    let c = compile(eng, [1,0x4e,1,0x5f,1,0x63,0,1]);
    check(id != wrt::canonical_id(eng, c, 0), "mutability");
    let d = compile(eng, [1,0x4e,2,0x5f,1,0x63,0,0,0x60,0,0]);
    check(id != wrt::canonical_id(eng, d, 0), "whole group participates");
    let e = compile(eng, [2,0x5f,1,0x63,0,0,0x5f,1,0x63,0,0]);
    check(id != wrt::canonical_id(eng, e, 1), "external reference differs from relative reference");
    var other_pool = wdec::Module {};
    var other = wrt::Engine { pool: other_pool, .. };
    let _ = wrt::engine_init(other, wtype::config_all_phase3());
    let _ = compile(other, [1,0x4e,1,0x5f,1,0x63,0,0]);
    let _, foreign = wrt::canonical_subtype(other, id, id, false, 10);
    check(foreign.kind == wtype::ErrorKind.Host, "foreign engine");
}

fn descriptor_edges() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let a = compile(eng, [1,0x4e,4,0x4d,2,0x5f,0,0x4d,3,0x5f,0,0x4c,0,0x5f,0,0x4c,1,0x5f,0]);
    let b = compile(eng, [2,0x60,0,0,0x4e,4,0x4d,3,0x5f,0,0x4d,4,0x5f,0,0x4c,1,0x5f,0,0x4c,2,0x5f,0]);
    let c = compile(eng, [1,0x4e,4,0x4d,3,0x5f,0,0x4d,2,0x5f,0,0x4c,1,0x5f,0,0x4c,0,0x5f,0]);
    for i in 0..4 {
        let id = wrt::canonical_id(eng, a, i as u32);
        check(id == wrt::canonical_id(eng, b, (i + 1) as u32), "renumbered descriptor");
        check(id != wrt::canonical_id(eng, c, i as u32), "swapped descriptor");
    }
}

fn subtype_chain() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let a = compile(eng, [2,0x50,0,0x60,0,0,0x4f,1,0,0x60,0,0]);
    let root = wrt::canonical_id(eng, a, 0);
    let child = wrt::canonical_id(eng, a, 1);
    let sub, ok = wrt::canonical_subtype(eng, child, root, false, 10);
    let exact, ok2 = wrt::canonical_subtype(eng, child, root, true, 10);
    check(sub && !exact && wtype::err_is_ok(ok) && wtype::err_is_ok(ok2), "exactness");
    for i in 2..50000 { eng.canonical_parents.push(i - 1); }
    let leaf = wrt::CanonicalTypeId { engine: eng.engine_id, index: 49999 };
    let _, limit = wrt::canonical_subtype(eng, leaf, root, false, 20);
    let found, complete = wrt::canonical_subtype(eng, leaf, root, false, 50000);
    let different, direct = wrt::canonical_subtype(eng, leaf, root, true, 0);
    check(limit.kind == wtype::ErrorKind.ResourceLimit && found && wtype::err_is_ok(complete), "bounded walk");
    check(!different && wtype::err_is_ok(direct), "exact comparison never walks");
}

fn collision_and_growth() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    // Start with just two buckets and verify the chain is exercised.
    eng.canonical_buckets.resize(2, -1);
    var collided = false;
    for round in 0..2 {
        for n in 0..96 {
            var section: u8[>..] = [1,0x60,n as u8];
            for _ in n { section.push(0x7f); }
            section.push(0);
            let m = compile(eng, section);
            check(wrt::canonical_id(eng, m, 0).index == n, "rehash lookup");
            if eng.canonical_groups[n].next >= 0 { collided = true; }
        }
        check(eng.canonical_groups.len == 96 && collided, "distinct keys in the same bucket");
    }
}

fn registry_limits() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_canonical_types = 1;
    let _ = wrt::engine_init(eng, cfg);
    let rec_bytes: u8[>..] = [1,0x4e,1,0x5f,1,0x63,0,0];
    let a = compile(eng, rec_bytes);
    let _ = compile(eng, [2,0x4e,1,0x5f,1,0x63,0,0,0x60,0,0], "canonical type identity limit");
    let b = compile(eng, rec_bytes);
    check(wrt::canonical_id(eng, a, 0) == wrt::canonical_id(eng, b, 0) && eng.canonical_parents.len == 1, "failed module rollback");
    check(eng.canonical_bytes == 136, "duplicate definitions cost no additional bytes");
}

// Thresholds independently checked with Rust Engine::compile, v0.15.0 on x64.
fn boundary(section: const u8[:], bytes: i64, work: i64, expected: const u8[:]) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_canonical_type_bytes = bytes;
    cfg.limits.max_type_work = work;
    let _ = wrt::engine_init(eng, cfg);
    let _ = compile(eng, section, expected);
    if expected.len > 0 {
        check(eng.canonical_bytes == 0 && eng.canonical_groups.len == 0 && eng.canonical_parents.len == 0, "unpublished group");
    }
}

fn word(r: binary::Reader&) -> i64 {
    let value,ok = binary::read_u16le(r);
    assert(ok);
    return value as i64;
}

// Each sequence has one registry. Preserve it across failed compilations
// so the comparison also observes the budget available to later modules.
fn replay(path: const u8[:]) {
    var data: u8[>..] = [];
    assert(read_file(path,data));
    var r = binary::reader(data);
    while r.pos < data.len {
        var pool = wdec::Module {};
        var eng = wrt::Engine { pool: pool, .. };
        var cfg = wtype::config_default();
        cfg.limits.max_type_work = word(r);
        cfg.limits.max_canonical_type_bytes = word(r);
        cfg.limits.max_canonical_types = word(r);
        let init = wrt::engine_init(eng,cfg);
        assert(wtype::err_is_ok(init));
        let count = word(r);
        for _ in count {
            let size = word(r);
            let module,ok = binary::read_bytes(r,size);
            assert(ok);
            let _,err = wrt::engine_compile_module(eng,module);
            assert(eng.canonical_ids.len == eng.pool.subtypes.len);
            if wtype::err_is_ok(err) { print("ok"); }
            else { print(wtype::error_kind_name(err.kind)," ",err.msg); }
        }
    }
}

fn main() {
    recursive_groups();
    descriptor_edges();
    subtype_chain();
    collision_and_growth();
    registry_limits();
    let empty: u8[>..] = [1,0x60,0,0];
    let pair: u8[>..] = [1,0x60,1,0x7f,1,0x7e];
    let rec: u8[>..] = [1,0x4e,1,0x5f,1,0x63,0,0];
    boundary(empty, 0, 10, "canonical registry byte limit");
    boundary(empty, 119, 10, "canonical registry byte limit");
    boundary(empty, 120, 2, "");
    boundary(pair, 143, 10, "canonical registry byte limit");
    boundary(pair, 144, 4, "");
    boundary(rec, 135, 10, "canonical registry byte limit");
    boundary(rec, 136, 1, "type validation work limit");
    boundary(rec, 136, 2, "canonical type work limit");
    boundary(rec, 136, 3, "canonical supertype work limit");
    boundary(rec, 136, 4, "");
    let argv = args();
    if argv.len > 1 { replay(argv[1]); }
}
