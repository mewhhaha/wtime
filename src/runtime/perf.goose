namespace wrt;

import std;
import decode.module;

// Event names and JSON order follow the 64-bit Decoded diagnostic API.
// Allocation and clone events describe logical transfers in that API,
// not heap traffic in this implementation.
struct CounterSnapshot {
    register_steps: u64 = 0,
    register_fallback_frames: u64 = 0,
    compact_indirect_hits: u64 = 0,
    compact_indirect_misses: u64 = 0,
    compact_indirect_evictions: u64 = 0,
    compact_memory_accesses: u64 = 0,
    compact_shared_memory_accesses: u64 = 0,
    compact_bound_calls: u64 = 0,
    compact_steps: u64 = 0,
    compact_fallback_frames: u64 = 0,
    compact_result_moves: u64 = 0,
    source_dispatches: u64 = 0,
    module_deep_copy_events: u64 = 0,
    module_deep_copy_bytes: u64 = 0,
    instruction_clone_events: u64 = 0,
    instruction_clone_bytes: u64 = 0,
    read_vec_operations: u64 = 0,
    read_fixed_operations: u64 = 0,
    frame_entries: u64 = 0,
    argument_allocations: u64 = 0,
    root_snapshot_allocations: u64 = 0,
    subtype_probes: u64 = 0,
    continuation_scan_entries: u64 = 0,
    branch_result_allocations: u64 = 0,
    table_copy_snapshot_chunks: u64 = 0,
    bulk_slice_chunks: u64 = 0,
}

fn counter_snapshot_json(c: CounterSnapshot, out: u8[>..]&) {
    format(out,"{\"register_steps\":",c.register_steps);
    format(out,",\"register_fallback_frames\":",c.register_fallback_frames);
    format(out,",\"compact_indirect_hits\":",c.compact_indirect_hits);
    format(out,",\"compact_indirect_misses\":",c.compact_indirect_misses);
    format(out,",\"compact_indirect_evictions\":",c.compact_indirect_evictions);
    format(out,",\"compact_memory_accesses\":",c.compact_memory_accesses);
    format(out,",\"compact_shared_memory_accesses\":",c.compact_shared_memory_accesses);
    format(out,",\"compact_bound_calls\":",c.compact_bound_calls);
    format(out,",\"compact_steps\":",c.compact_steps);
    format(out,",\"compact_fallback_frames\":",c.compact_fallback_frames);
    format(out,",\"compact_result_moves\":",c.compact_result_moves);
    format(out,",\"source_dispatches\":",c.source_dispatches);
    format(out,",\"module_deep_copy_events\":",c.module_deep_copy_events);
    format(out,",\"module_deep_copy_bytes\":",c.module_deep_copy_bytes);
    format(out,",\"instruction_clone_events\":",c.instruction_clone_events);
    format(out,",\"instruction_clone_bytes\":",c.instruction_clone_bytes);
    format(out,",\"read_vec_operations\":",c.read_vec_operations);
    format(out,",\"read_fixed_operations\":",c.read_fixed_operations);
    format(out,",\"frame_entries\":",c.frame_entries);
    format(out,",\"argument_allocations\":",c.argument_allocations);
    format(out,",\"root_snapshot_allocations\":",c.root_snapshot_allocations);
    format(out,",\"subtype_probes\":",c.subtype_probes);
    format(out,",\"continuation_scan_entries\":",c.continuation_scan_entries);
    format(out,",\"branch_result_allocations\":",c.branch_result_allocations);
    format(out,",\"table_copy_snapshot_chunks\":",c.table_copy_snapshot_chunks);
    format(out,",\"bulk_slice_chunks\":",c.bulk_slice_chunks);
    out.push('}');
}

fn counter_add(n: u64&, delta: u64) {
    let limit: u64 = 0xffffffffffffffff;
    n += min(limit-n,delta);
}

// Logical bytes for the reference immediate layout. Goose keeps the
// variable-length parts in pools and the 16-byte SIMD payload inline.
fn record_dispatch(c: CounterSnapshot&, ins: const wdec::Instruction&) {
    counter_add(c.source_dispatches,1);
    counter_add(c.instruction_clone_events,1);
    var bytes: u64 = 0;
    if ins.imm_kind == wdec::IMM_BR_TABLE { bytes = (wdec::pool_len(ins) as u64)*4; }
    else if ins.imm_kind == wdec::IMM_TYPES { bytes = (wdec::pool_len(ins) as u64)*12; }
    else if ins.imm_kind == wdec::IMM_BYTES16 { bytes = 16; }
    else if ins.imm_kind == wdec::IMM_TRY_TABLE { bytes = 48+(wdec::pool_len(ins) as u64)*16; }
    else if ins.imm_kind == wdec::IMM_RESUME { bytes = 40+(wdec::pool_len(ins) as u64)*12; }
    if bytes != 0 { counter_add(c.instruction_clone_bytes,bytes); }
}
