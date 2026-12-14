namespace wrt;

import std;
import types.types;
import types.error;
import runtime.store;
import runtime.gc;

fn checkpoint(s: const Store&) -> InstantiationCheckpoint {
    InstantiationCheckpoint {
        funcs: s.funcs.len, mems: s.mems.len, tables: s.tables.len, globals: s.globals.len,
        tags: s.tags.len, instances: s.instances.len, exceptions: s.exn_serial, elems: s.elems.len,
        elem_vals: s.elem_vals.len, datas: s.datas.len, exports: s.inst_exports.len,
        names: s.name_bytes.len, addresses: s.inst_u32s.len, slots: s.table_slots.len,
        chunks: s.mem_map_count, link_revision: s.link_revision, ..
    }
}

// Sparse pages for imported and private memories can be interleaved by
// active data segments or a start function. Preserve writes and growth
// in imported memories, compact the surviving pages and rebuild the map.
fn retire_memories(s: Store&, cp: InstantiationCheckpoint) {
    if s.mems.len == cp.mems { return; }
    for i in cp.mems..s.mems.len { s.total_mem_bytes -= s.mems[i].byte_len; }
    s.mems.resize(cp.mems, MemInst {});
    if cp.mems == 0 { s.fast_mem0.clear(); }
    if s.mem_map_count == cp.chunks { return; }
    var keys: u64[>..] = [];
    keys.resize(s.mem_map_count, 0);
    for i in s.mem_used.len {
        if s.mem_used[i] != 0 {
            keys[s.mem_vals[i] >> MEM_CHUNK_SHIFT] = s.mem_keys[i];
            s.mem_used[i] = 0;
        }
    }
    let mask = s.mem_used.len - 1;
    var n: i64 = 0;
    for i in keys.len {
        let key = keys[i];
        if (key >> 44) >= (cp.mems as u64) { continue; }
        let dest = n * MEM_CHUNK_SIZE;
        if i != n {
            let from = i * MEM_CHUNK_SIZE;
            for k in MEM_CHUNK_SIZE { s.mem_chunks[dest + k] = s.mem_chunks[from + k]; }
        }
        var bucket = (mem_map_hash(key) as i64) & mask;
        while s.mem_used[bucket] != 0 { bucket = (bucket + 1) & mask; }
        s.mem_used[bucket] = 1;
        s.mem_keys[bucket] = key;
        s.mem_vals[bucket] = dest;
        n += 1;
    }
    s.mem_map_count = n;
    s.mem_chunks.resize(n * MEM_CHUNK_SIZE, 0);
}

fn retire_tables(s: Store&, cp: InstantiationCheckpoint) {
    if s.tables.len == cp.tables { return; }
    for i in cp.tables..s.tables.len { s.total_table_elems -= s.tables[i].cur_len; }
    s.tables.resize(cp.tables, TableInst {});
    // A growing imported table moves into the newly allocated suffix.
    // Copy it before releasing any of that suffix.
    var grown: wtype::RefVal[>..] = [];
    for i in cp.tables {
        let t = s.tables[i];
        if t.slots_start < cp.slots || t.cur_len == 0 { continue; }
        s.tables[i].slots_start = cp.slots + grown.len;
        grown.append(s.table_slots[t.slots_start..t.slots_start + (t.cur_len as i64)]);
    }
    s.table_slots.resize(cp.slots, wtype::RefVal {});
    s.table_slots.append(grown);
}

fn rollback_instance(s: Store&, cp: InstantiationCheckpoint) {
    if cp.exposed {
        // Do not discard resources installed by a reentrant host. If
        // tracing runs out of work, conservatively retain the instance.
        if s.link_revision != cp.link_revision || s.instances.len != cp.instances + 1 || s.funcs.len != cp.end_funcs
            || s.mems.len != cp.end_mems || s.tables.len != cp.end_tables
            || s.globals.len != cp.end_globals || s.tags.len != cp.end_tags { return; }
        var escaped = false;
        let _, err = trace_store(s, cp, escaped);
        if escaped || !wtype::err_is_ok(err) { return; }
    }
    if s.exn_serial > cp.exceptions {
        var keep: u8[>..] = [];
        keep.resize(s.exns.len, 0);
        for idx in s.exn_order {
            if s.exns[idx].serial <= cp.exceptions { keep[idx] = 1; }
        }
        sweep_exceptions(s, keep);
    }
    if s.funcs.len > cp.funcs || s.mems.len > cp.mems || s.tables.len > cp.tables
        || s.globals.len > cp.globals || s.tags.len > cp.tags || s.instances.len > cp.instances {
        s.slot_generation += 1;
    }
    retire_memories(s, cp);
    retire_tables(s, cp);
    s.funcs.resize(cp.funcs, FuncInst {});
    s.globals.resize(cp.globals, GlobalInst {});
    s.tags.resize(cp.tags, TagInst {});
    s.instances.resize(cp.instances, InstanceRec {});
    s.elems.resize(cp.elems, ElemInst {});
    s.elem_vals.resize(cp.elem_vals, wtype::RefVal {});
    s.datas.resize(cp.datas, DataInst {});
    s.inst_exports.resize(cp.exports, InstExport {});
    s.name_bytes.resize(cp.names, 0);
    s.inst_u32s.resize(cp.addresses, 0);
}
