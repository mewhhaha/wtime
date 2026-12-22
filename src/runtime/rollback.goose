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
        chunks: s.mem_pages.len, link_revision: s.link_revision, ..
    }
}

// Sparse pages for imported and private memories can be interleaved by
// active data segments or a start function. Preserve writes and growth
// in imported memories, compact the surviving pages and rebuild the map.
fn retire_memories(s: Store&, cp: InstantiationCheckpoint) {
    if s.mems.len == cp.mems { return; }
    for i in cp.mems..s.mems.len { s.total_mem_bytes -= s.mems[i].byte_len; }
    s.mems.resize(cp.mems, MemInst {});
    if cp.mems == 0 { s.fast_mem0.clear(); s.mem0_pages.clear(); }
    if s.mem_pages.len == cp.chunks { return; }
    var dest: i64 = 0;
    var n: i64 = 0;
    for i in s.mem_pages.len {
        let page = s.mem_pages[i];
        if page.addr >= cp.mems { continue; }
        let end = mem_page_end(s,i);
        let size = end - page.start;
        if page.start != dest {
            s.mem_chunks[dest..dest+size].move_from(s.mem_chunks[page.start..end]);
            s.mem_pages[n] = SparsePage {page.addr,page.index,dest};
        }
        dest += size;
        n += 1;
    }
    s.mem_pages.resize(n,SparsePage {0,0,0});
    s.mem_chunks.resize(dest,0);
    rebuild_mem_map(s,s.mem_buckets.len);
    s.mem0_pages.clear();
    for page in s.mem_pages {
        if page.addr == 0 { mem0_page_set(s, page.index, page.start); }
    }
}

fn retire_tables(s: Store&, cp: InstantiationCheckpoint) {
    if s.tables.len == cp.tables { return; }
    for i in cp.tables..s.tables.len { s.total_table_elems -= s.tables[i].ty.limits.min; }
    s.tables.resize(cp.tables, TableInst {});
    // A pre-existing table can extend across the checkpoint in place.
    // Keep that prefix and gather any relocated imports after it.
    var keep = cp.slots;
    for t in s.tables {
        if t.slots_start < cp.slots { keep = max(keep,t.slots_end); }
    }
    var grown: wtype::RefVal[>..] = [];
    for i in cp.tables {
        let t = s.tables[i];
        if t.slots_start < cp.slots || t.ty.limits.min == 0 { continue; }
        s.tables[i].slots_start = keep + grown.len;
        // Preserve the reservation across repeated failures of the same start.
        grown.append(s.table_slots[t.slots_start..t.slots_end]);
        s.tables[i].slots_end = keep + grown.len;
    }
    s.table_slots.resize(keep, wtype::RefVal {});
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
