// Port of wtime-types t004–t006. Exercise the flat type representation
// by decoding real groups and checking the extracted fields and indices.
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.subtype;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}

fn valid(p: wtype::FeatureSet) -> bool {
    let e = wtype::features_validate(p);
    return wtype::err_is_ok(e);
}

fn policies() {
    var p = wtype::features_mvp();
    let stable = wtype::features_stable_core();
    let all = wtype::features_all_phase3_core();
    let worker = wtype::config_untrusted_worker();
    require(!p.multi_value && stable.multi_value && !stable.stack_switching && all.stack_switching, "profiles");
    require(!worker.features.threads && valid(worker.features), "worker features");
    let l = worker.limits;
    require(l.compile_threads == 1 && wtype::body_threads(l, 10485760, 16) == 1, "worker compilation");
    require(l.has_fuel && l.fuel == 10000000 && l.max_memory_bytes <= 67108864, "worker limits");
    require(l.max_canonical_types == 65536 && l.max_canonical_type_bytes == 16777216 && l.max_gc_mark_work == 1000000, "worker type and GC limits");
    p.custom_descriptors = true;
    require(!valid(p) && valid(all), "descriptors");
    require(valid(stable) && !stable.custom_descriptors && !stable.wide_arithmetic && !stable.threads, "stable gates");
    p = wtype::features_mvp();
    p.relaxed_simd = true;
    require(!valid(p), "relaxed SIMD without SIMD");
    p.simd128 = true;
    require(valid(p), "SIMD enabled");
    p.stack_switching = true;
    require(!valid(p), "continuation dependencies");
}

fn errors() {
    let bad = wtype::err_at(wtype::ErrorKind.Decode, "truncated section", 17);
    var out: u8[>..] = [];
    wtype::format_error(out, bad);
    require(bad.kind == wtype::ErrorKind.Decode && bad.has_offset && bad.offset == 17 && out == "Decode: truncated section at byte 17", "absolute offset");
    let ctx = wtype::err_in_context(bad, wtype::ErrorContext.Function, 2);
    out.clear();
    wtype::format_error(out, ctx);
    require(out == "Decode: truncated section at byte 17 (Function(2))", "context");
    let host = wtype::err_new(wtype::ErrorKind.Host, "host failure");
    require(host.kind != wtype::ErrorKind.Trap && host.trap_code == wtype::TrapCode.None, "host error");
    let trap = wtype::err_trap(wtype::TrapCode.Unreachable, "unreachable");
    require(trap.frames.len == 0 && trap.trap_code == wtype::TrapCode.Unreachable, "trap error");
    let frames: wtype::BacktraceFrame[2] = [
        wtype::BacktraceFrame { func_index: 2, instance: 0, func_name: "boom", module_name: "mod_a", has_func_name: true, has_module_name: true },
        wtype::BacktraceFrame { func_index: 0, instance: 1, .. },
    ];
    let traced = wtype::err_with_backtrace(trap, frames);
    out.clear();
    wtype::format_error(out, traced);
    require(traced.frames.len == 2 && traced.frames[0].func_name == "boom", "structured frames");
    require(out == "Trap: unreachable\nwasm backtrace:\n  0: mod_a::boom (func 2, instance 0)\n  1: func[0] (instance 1)", "frame formatting");
    out.clear();
    let empty = wtype::err_with_backtrace(traced, wtype::EMPTY_TRACE);
    wtype::format_error(out, empty);
    require(empty.frames.len == 0 && out == "Trap: unreachable", "detach frames");
}

fn wire_types() {
    let max: u64 = 0xffffffffffffffff;
    require(wtype::limits_is_valid(wtype::Limits { min: max, has_max: true, max: max }), "maximum limits");
    require(!wtype::limits_is_valid(wtype::Limits { min: 2, has_max: true, max: 1 }), "inverted limits");
    let vector = wtype::val_v128(max, max);
    require(vector.lo == max && vector.hi == max && wtype::val_v128(1, 0).lo == 1, "vector bits");
    let def = wtype::MemoryType {};
    require(def.page_size_log2 == 16 && wtype::memory_addressable_pages(def) == 65536, "default page size");
    let wide = wtype::MemoryType { limits: wtype::Limits { min: 3, has_max: true, max: 9 }, index_type: wtype::IndexType.I64, page_size_log2: 0, .. };
    let table = wtype::TableType { limits: wtype::Limits { min: 4294967296, has_max: true, max: 8589934592 }, index_type: wtype::IndexType.I64, element: wtype::ref_funcref() };
    require(wtype::memory_addressable_pages(wide) == max && table.limits.min == 4294967296 && table.index_type == wtype::IndexType.I64, "64-bit indices");
    require(wtype::heap_exact(7) != wtype::heap_abstract(wtype::HeapKind.Func) && wtype::heap_exact(7) != wtype::heap_defined(7), "exactness");

    // (rec (type (func (param i32) (result i64))))
    // (rec (type (struct (field (mut (ref null 0))))))
    let bytes: u8[>..] = [0,97,115,109,1,0,0,0, 1,15,2, 0x4e,1,0x60,1,0x7f,1,0x7e, 0x4e,1,0x5f,1,0x63,0,1];
    var m = wdec::Module {};
    let cfg = wtype::config_all_phase3();
    let e = wdec::decode_module(bytes, cfg.features, cfg.limits, m);
    require(wtype::err_is_ok(e) && m.type_groups.len == 2 && m.subtypes.len == 2, "recursion groups");
    let f = m.subtypes[m.type_groups[0].start];
    require(m.type_groups[0].explicit && m.type_groups[0].len == 1 && f.final_ && f.comp_kind == wtype::CompositeKind.Func, "function group");
    require(m.val_types[f.start1] == wtype::vt_i32() && m.val_types[f.start2] == wtype::vt_i64(), "signature");
    let rec = m.subtypes[m.type_groups[1].start];
    let field = m.fields[rec.start1];
    require(m.type_groups[1].explicit && rec.comp_kind == wtype::CompositeKind.Struct && field.mutable, "struct group");
    require(wtype::storage_unpacked(field.storage) == wtype::vt_ref(wtype::RefType { nullable: true, heap: wtype::heap_defined(0) }), "field reference");
}

fn reference(kind: wtype::HeapKind, nullable: bool) -> wtype::ValType {
    return wtype::vt_ref(wtype::RefType { heap: wtype::heap_abstract(kind), nullable: nullable });
}

// t107. Build the transitive closure from the direct edges of the spec
// lattice independently of the validator's heap family classification.
fn subtype_matrix() {
    let m = wdec::Module {};
    let kinds: wtype::HeapKind[14] = [
        wtype::HeapKind.Any, wtype::HeapKind.Eq, wtype::HeapKind.I31, wtype::HeapKind.Struct,
        wtype::HeapKind.Array, wtype::HeapKind.None, wtype::HeapKind.Func, wtype::HeapKind.NoFunc,
        wtype::HeapKind.Extern, wtype::HeapKind.NoExtern, wtype::HeapKind.Exn,
        wtype::HeapKind.NoExn, wtype::HeapKind.Cont, wtype::HeapKind.NoCont,
    ];
    let from_idx: i64[11] = [5, 5, 5, 2, 3, 4, 1, 7, 9, 11, 13];
    let to_idx: i64[11] = [2, 3, 4, 1, 1, 1, 0, 6, 8, 10, 12];
    for a in kinds.len {
        var seen: bool[14] = [false, false, false, false, false, false, false, false, false, false, false, false, false, false];
        seen[a] = true;
        for _ in kinds.len {
            for j in from_idx.len {
                if seen[from_idx[j]] { seen[to_idx[j]] = true; }
            }
        }
        for b in kinds.len {
            for i in 4 {
                let na = (i & 1) != 0;
                let nb = (i & 2) != 0;
                let matches = wval::val_matches(m, reference(kinds[a], na), reference(kinds[b], nb));
                require(matches == (seen[b] && (!na || nb)), "t107 reference lattice");
            }
        }
    }
    let scalars: wtype::ValType[5] = [wtype::vt_i32(), wtype::vt_i64(), wtype::vt_f32(), wtype::vt_f64(), wtype::vt_v128()];
    for a in scalars.len {
        for b in scalars.len {
            require(wval::val_matches(m, scalars[a], scalars[b]) == (a == b), "t107 scalar lattice");
        }
    }
    let eq = wtype::StorageType { val_type: reference(wtype::HeapKind.Eq, true), .. };
    let any = wtype::StorageType { val_type: reference(wtype::HeapKind.Any, true), .. };
    let fields: wtype::FieldType[4] = [
        wtype::FieldType { storage: eq, mutable: false }, wtype::FieldType { storage: any, mutable: false },
        wtype::FieldType { storage: eq, mutable: true }, wtype::FieldType { storage: any, mutable: true },
    ];
    for a in fields.len {
        for b in fields.len {
            let e = wval::validate_field_subtype(m, fields[a], fields[b]);
            require(wtype::err_is_ok(e) == (a == b || (a == 0 && b == 1)), "t107 field variance");
        }
    }
    let byte = wtype::FieldType { storage: wtype::StorageType { kind: wtype::StorageKind.I8, .. }, .. };
    let short = wtype::FieldType { storage: wtype::StorageType { kind: wtype::StorageKind.I16, .. }, .. };
    let word = wtype::FieldType { storage: wtype::StorageType { val_type: wtype::vt_i32(), .. }, .. };
    let widths = wval::validate_field_subtype(m, byte, short);
    require(!wtype::err_is_ok(widths), "t107 packed widths");
    let packed = wval::validate_field_subtype(m, byte, word);
    require(!wtype::err_is_ok(packed), "t107 packed and unpacked");
}

fn main() {
    policies();
    subtype_matrix();
    errors();
    wire_types();
}
