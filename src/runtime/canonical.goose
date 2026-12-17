namespace wrt;

import std;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.engine;

// A key describes a complete recursion group in declaration order. Earlier
// groups are referenced by engine ID index. Within the current group, the
// high bit distinguishes a relative member position from an earlier ID.
struct GroupContext {
    module_base: i64,
    group: wtype::TypeGroupRec,
    remaining: i64,
    invalid_ref: bool = false,
    canonical_refs: bool = false,
}

fn key_index(eng: const Engine&, ctx: GroupContext&, key: u8[>..]&, index: u32) {
    ctx.remaining -= 1;
    if ctx.canonical_refs {
        if index >= eng.canonical_parents.len { ctx.invalid_ref = true; return; }
        binary::write_u32le(key, index);
    } else if index < ctx.group.start {
        binary::write_u32le(key, eng.canonical_ids[ctx.module_base + index]);
    } else if index < ctx.group.start + ctx.group.len {
        binary::write_u32le(key, 0x80000000 | ((index - ctx.group.start) as u32));
    } else {
        ctx.invalid_ref = true;
    }
}

fn key_value(eng: const Engine&, ctx: GroupContext&, key: u8[>..]&, vt: wtype::ValType) {
    let kind: u8 = match vt.kind {
        I32 => 0, I64 => 1, F32 => 2, F64 => 3, V128 => 4, Ref => 5,
    };
    key.push(kind);
    if vt.kind != wtype::ValKind.Ref { return; }
    let h = vt.ref_type.heap;
    let heap: u8 = match h.kind {
        Func => 0, Extern => 1, Any => 2, Eq => 3, I31 => 4, Struct => 5,
        Array => 6, None => 7, NoFunc => 8, NoExtern => 9, Exn => 10,
        NoExn => 11, Cont => 12, NoCont => 13, Defined => 14, ExactDefined => 15,
    };
    key.push(if vt.ref_type.nullable { heap | 16 } else { heap });
    if h.kind == wtype::HeapKind.Defined || h.kind == wtype::HeapKind.ExactDefined {
        key_index(eng, ctx, key, h.idx);
    }
}

// Use the release x64 policy units measured in Rust v0.15.0. These are
// logical charges, independent of capacity growth in the Goose arenas.
let TYPE_BYTES: i64 = 80 + 24 + 16; // SubType, entry, CanonicalTypeId
let VALUE_BYTES: i64 = 12;
let FIELD_BYTES: i64 = 16;

fn group_key(eng: const Engine&, m: const wdec::Module&, ctx: GroupContext&, key: u8[>..]&) -> i64 {
    let g = ctx.group;
    var retained = g.len * TYPE_BYTES;
    ctx.remaining -= g.len;
    for i in g.start..g.start + g.len {
        let t = m.subtypes[i];
        var flags: u8 = match t.comp_kind { Func => 0, Struct => 1, Array => 2, Cont => 3 };
        if t.final_ { flags |= 4; }
        if t.has_super { flags |= 8; }
        if t.has_descriptor { flags |= 16; }
        if t.has_describes { flags |= 32; }
        key.push(flags);
        if t.has_super { key_index(eng, ctx, key, t.supertype); }
        if t.has_descriptor { key_index(eng, ctx, key, t.descriptor); }
        if t.has_describes { key_index(eng, ctx, key, t.describes); }
        if t.comp_kind == wtype::CompositeKind.Cont {
            ctx.remaining -= 1;
            key_index(eng, ctx, key, t.cont_func);
        } else {
            ctx.remaining -= t.len1 + t.len2;
            if ctx.remaining < 0 { return 0; }
            binary::write_u32le(key, t.len1 as u32);
            if t.comp_kind == wtype::CompositeKind.Func {
                retained += (t.len1 + t.len2) * VALUE_BYTES;
                binary::write_u32le(key, t.len2 as u32);
                for j in t.start1..t.start1 + t.len1 { key_value(eng, ctx, key, m.val_types[j]); }
                for j in t.start2..t.start2 + t.len2 { key_value(eng, ctx, key, m.val_types[j]); }
            } else {
                if t.comp_kind == wtype::CompositeKind.Struct { retained += t.len1 * FIELD_BYTES; }
                for j in t.start1..t.start1 + t.len1 {
                    let field = m.fields[j];
                    let storage: u8 = match field.storage.kind { I8 => 0, I16 => 1, Val => 2 };
                    key.push(if field.mutable { storage | 4 } else { storage });
                    if field.storage.kind == wtype::StorageKind.Val { key_value(eng, ctx, key, field.storage.val_type); }
                }
            }
        }
        if ctx.remaining < 0 || ctx.invalid_ref { return 0; }
    }
    return retained;
}

fn group_bucket(key: const u8[:], len: i64) -> i64 {
    (hash(key) & ((len - 1) as u64)) as i64
}

fn grow_group_index(eng: Engine&) {
    let count = if eng.canonical_buckets.len == 0 { 16 } else { eng.canonical_buckets.len * 2 };
    eng.canonical_buckets.clear();
    eng.canonical_buckets.resize(count, -1);
    for i in eng.canonical_groups.len {
        let g = eng.canonical_groups[i];
        let b = group_bucket(eng.canonical_keys[g.key_start..g.key_start + g.key_len], count);
        eng.canonical_groups[i].next = eng.canonical_buckets[b];
        eng.canonical_buckets[b] = i;
    }
}

fn intern_group(eng: Engine&, m: const wdec::Module&, base: i64, g: wtype::TypeGroupRec, key: u8[>..]&, canonical_refs: bool = false) -> u32, wtype::Error {
    if g.len == 0 { return 0, wtype::err_ok(); }
    let limits = eng.config.limits;
    var ctx = GroupContext { module_base: base, group: g, remaining: limits.max_type_work, canonical_refs: canonical_refs, .. };
    key.clear();
    let retained = group_key(eng, m, ctx, key);
    if ctx.remaining < 0 { return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "canonical type work limit"); }
    if ctx.invalid_ref { return 0, wtype::err_new(wtype::ErrorKind.Validation, "type reference outside recursion group"); }

    if eng.canonical_buckets.len > 0 {
        let b = group_bucket(key, eng.canonical_buckets.len);
        var id = eng.canonical_buckets[b];
        while id >= 0 {
            let group = eng.canonical_groups[id];
            if key == eng.canonical_keys[group.key_start..group.key_start + group.key_len] {
                return group.first, wtype::err_ok();
            }
            id = group.next;
        }
    }

    // Only publish a group after all budget checks, even for long chains
    // crossing multiple group boundaries. Validation guarantees parents
    // precede their children.
    let first = eng.canonical_parents.len;
    if eng.canonical_bytes + retained > limits.max_canonical_type_bytes {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "canonical registry byte limit");
    }
    if first + g.len > limits.max_canonical_types || first + g.len >= 0x80000000 {
        return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "canonical type identity limit");
    }
    for i in g.start..g.start + g.len {
        var current = i;
        while true {
            if ctx.remaining <= 0 { return 0, wtype::err_new(wtype::ErrorKind.ResourceLimit, "canonical supertype work limit"); }
            ctx.remaining -= 1;
            let t = m.subtypes[current];
            if !t.has_super { break; }
            if t.supertype >= current { return 0, wtype::err_new(wtype::ErrorKind.Validation, "cyclic declared supertypes"); }
            current = t.supertype;
        }
    }
    if eng.canonical_groups.len >= eng.canonical_buckets.len { grow_group_index(eng); }
    let bucket = group_bucket(key, eng.canonical_buckets.len);
    let next = eng.canonical_buckets[bucket];
    eng.canonical_buckets[bucket] = eng.canonical_groups.len;
    eng.canonical_groups.push(CanonicalGroup { key_start: eng.canonical_keys.len, key_len: key.len, first: first as u32, next: next });
    eng.canonical_keys.append(key);
    eng.canonical_bytes += retained;
    for i in g.start..g.start + g.len {
        let t = m.subtypes[i];
        let parent: i64 = if !t.has_super { -1 } else if t.supertype < g.start {
            eng.canonical_ids[base + t.supertype] as i64
        } else {
            first + t.supertype - g.start
        };
        eng.canonical_parents.push(parent);
    }
    return first as u32, wtype::err_ok();
}

fn intern_module_types(eng: Engine&, m: const wdec::Module&) -> wtype::Error {
    let base = eng.canonical_ids.len;
    var key: u8[>..] = [];
    for g in m.type_groups {
        let first, err = intern_group(eng, m, base, g, key);
        if !wtype::err_is_ok(err) {
            // Previous successful groups stay interned. No source index
            // from the rejected module can become part of the next module.
            eng.canonical_ids.resize(base, 0);
            return err;
        }
        for j in g.len { eng.canonical_ids.push(first + (j as u32)); }
    }
    return wtype::err_ok();
}

// Zero-allocation fast check for metadata-only commands (`check` / `exports`):
// proves `intern_module_types` on a fresh Engine will succeed without building an Engine.
fn module_types_fit_simple(m: const wdec::Module&, limits: const wtype::ResourceLimits&) -> bool {
    if m.subtypes.len > limits.max_canonical_types || m.subtypes.len >= 0x80000000 { return false; }
    var total_bytes: i64 = 0;
    for g in m.type_groups {
        if g.len == 0 { continue; }
        var work = limits.max_type_work - g.len;
        total_bytes += g.len * TYPE_BYTES;
        if total_bytes > limits.max_canonical_type_bytes { return false; }
        for i in g.start..g.start + g.len {
            let t = m.subtypes[i];
            if t.comp_kind != wtype::CompositeKind.Func || t.has_super || t.has_descriptor || t.has_describes {
                return false;
            }
            work -= t.len1 + t.len2 + 1;
            if work < 0 { return false; }
            total_bytes += (t.len1 + t.len2) * VALUE_BYTES;
            if total_bytes > limits.max_canonical_type_bytes { return false; }
            for j in t.start1..t.start1 + t.len1 {
                let v = m.val_types[j];
                if v.kind == wtype::ValKind.Ref && (v.ref_type.heap.kind == wtype::HeapKind.Defined || v.ref_type.heap.kind == wtype::HeapKind.ExactDefined) {
                    return false;
                }
            }
            for j in t.start2..t.start2 + t.len2 {
                let v = m.val_types[j];
                if v.kind == wtype::ValKind.Ref && (v.ref_type.heap.kind == wtype::HeapKind.Defined || v.ref_type.heap.kind == wtype::HeapKind.ExactDefined) {
                    return false;
                }
            }
        }
    }
    return true;
}

fn canonical_id(eng: const Engine&, mod_id: i64, idx: u32) -> CanonicalTypeId {
    let me = eng.modules[mod_id];
    return CanonicalTypeId { engine: eng.engine_id, index: eng.canonical_ids[me.subtypes_start + idx] };
}

fn canonical_subtype(eng: const Engine&, actual: CanonicalTypeId, expected: CanonicalTypeId, exact: bool, budget: i64) -> bool, wtype::Error {
    if actual.engine != eng.engine_id || expected.engine != eng.engine_id
        || actual.index >= eng.canonical_parents.len || expected.index >= eng.canonical_parents.len {
        return false, wtype::err_new(wtype::ErrorKind.Host, "foreign or unknown canonical type");
    }
    var cursor: i64 = actual.index;
    var remaining = budget;
    while cursor >= 0 {
        if cursor == expected.index { return true, wtype::err_ok(); }
        if exact { break; }
        if remaining <= 0 { return false, wtype::err_new(wtype::ErrorKind.ResourceLimit, "subtype work limit"); }
        remaining -= 1;
        cursor = eng.canonical_parents[cursor];
    }
    return false, wtype::err_ok();
}

// Untyped host callbacks use a single final function in its own group.
// Only compiled modules contribute entries to the source index mapping.
fn intern_host_signature(eng: Engine&, params: const wtype::ValType[:], results: const wtype::ValType[:]) -> u32, wtype::Error {
    var m = wdec::Module {};
    m.val_types.append(params);
    m.val_types.append(results);
    for v in m.val_types {
        if v.kind == wtype::ValKind.Ref && (v.ref_type.heap.kind == wtype::HeapKind.Defined || v.ref_type.heap.kind == wtype::HeapKind.ExactDefined) {
            return 0, wtype::err_new(wtype::ErrorKind.Host, "concrete host reference types require create_typed_host_func with an Instance");
        }
    }
    m.subtypes.push(wtype::SubTypeRec { len1: params.len, start2: params.len, len2: results.len, .. });
    var key: u8[>..] = [];
    return intern_group(eng, m, 0, wtype::TypeGroupRec { len: 1, .. }, key);
}

// A host-visible suspension has no source type index. Its parameters come
// from the tag's results and its results from the outermost guest function.
// Resolve each concrete reference in its own module before interning either
// of the two synthetic groups. The module-to-ID map remains unchanged.
fn intern_suspension(eng: Engine&, param_module: i64, params: const wtype::ValType[:],
    result_module: i64, results: const wtype::ValType[:]) -> u32, wtype::Error {
    var m = wdec::Module {};
    for i in params.len + results.len {
        var vt = if i < params.len { params[i] } else { results[i - params.len] };
        let h = vt.ref_type.heap;
        if vt.kind == wtype::ValKind.Ref && (h.kind == wtype::HeapKind.Defined || h.kind == wtype::HeapKind.ExactDefined) {
            let owner = if i < params.len { param_module } else { result_module };
            if owner < 0 || h.idx >= eng.modules[owner].subtypes_len {
                return 0, wtype::err_new(wtype::ErrorKind.Host, "continuation type relocation");
            }
            vt.ref_type.heap.idx = canonical_id(eng, owner, h.idx).index;
        }
        m.val_types.push(vt);
    }
    let group = wtype::TypeGroupRec { len: 1, .. };
    var key: u8[>..] = [];
    m.subtypes.push(wtype::SubTypeRec { len1: params.len, start2: params.len, len2: results.len, .. });
    let function, err = intern_group(eng, m, 0, group, key, true);
    if !wtype::err_is_ok(err) { return 0, err; }
    m.subtypes[0] = wtype::SubTypeRec { comp_kind: wtype::CompositeKind.Cont, cont_func: function, .. };
    return intern_group(eng, m, 0, group, key, true);
}
