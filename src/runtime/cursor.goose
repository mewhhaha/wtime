namespace wrt;

import std;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import runtime.gc;

// The caller owns its copy. A second request or a subsequent collection
// cannot change the contents or retain guest objects through this view.
fn execution_snapshot(s: const Store&, out: DiagnosticSnapshot&) -> bool {
    if !s.snapshot_ready { return false; }
    out.cursor = s.snapshot.cursor;
    out.frames.clear();
    out.frames.append(s.snapshot_frames);
    out.frame_count = s.snapshot.frame_count;
    out.locals.clear();
    out.locals.append(s.snapshot_locals);
    out.labels.clear();
    out.labels.append(s.snapshot_labels);
    out.operands.clear();
    out.operands.append(s.snapshot_operands);
    out.operand_count = s.snapshot.operand_count;
    out.prompt_depths.clear();
    out.prompt_depths.append(s.snapshot_prompt_depths);
    out.prompt_count = s.snapshot.prompt_count;
    out.has_fuel = s.snapshot.has_fuel;
    out.remaining_fuel = s.snapshot.remaining_fuel;
    out.pending_boundary_charged = s.snapshot.pending_boundary_charged;
    out.memory_lengths.clear();
    out.memory_lengths.append(s.snapshot_memory_lengths);
    out.memory_prefixes.clear();
    out.memory_prefixes.append(s.snapshot_memory_prefixes);
    out.globals.clear();
    out.globals.append(s.snapshot_globals);
    out.table_prefixes.clear();
    out.table_prefixes.append(s.snapshot_table_prefixes);
    out.table_prefix_lengths.clear();
    out.table_prefix_lengths.append(s.snapshot_table_prefix_lengths);
    out.active_root_groups = s.snapshot.active_root_groups;
    out.published_value_count = s.snapshot.published_value_count;
    out.truncated = s.snapshot.truncated;
    return true;
}

fn materialization_roundtrips(s: const Store&) -> u64 { s.roundtrips }

fn reset_snapshot(s: Store&) {
    s.snapshot_ready = false;
    s.snapshot = DiagnosticHeader {};
    s.snapshot_frames.clear();
    s.snapshot_locals.clear();
    s.snapshot_labels.clear();
    s.snapshot_operands.clear();
    s.snapshot_prompt_depths.clear();
    s.snapshot_memory_lengths.clear();
    s.snapshot_memory_prefixes.clear();
    s.snapshot_globals.clear();
    s.snapshot_table_prefixes.clear();
    s.snapshot_table_prefix_lengths.clear();
}

// A detached invocation keeps absolute indices. A reentrant invocation
// leaves its caller's frames and roots on the Store during the roundtrip.
root struct MaterializedState {
    frames: CallFrame[>..] = [],
    locals: wtype::Value[>..] = [],
    labels: LabelFrame[>..] = [],
    operands: wtype::Value[>..] = [],
    has_fuel: bool = false,
    fuel: u64 = 0,
}

fn diagnostic_cursor(s: const Store&, f: CallFrame) -> ExecutionCursor {
    let pc = f.ip-f.entry_ip;
    return ExecutionCursor { f.inst_id,s.funcs[f.func_addr].local_idx,pc,pc };
}

fn diagnostic_fingerprint(eng: const Engine&, mod_id: i64) -> u64 {
    let m = eng.modules[mod_id];
    var hash: u64 = 0xcbf29ce484222325;
    for i in 0..min(m.bytes_len,256) {
        hash = (hash ^ (eng.pool.bytes[m.bytes_start+i] as u64))*0x100000001b3;
    }
    return hash ^ (m.bytes_len as u64);
}

fn diagnostic_value(s: const Store&, identities: wtype::RefVal[>..]&, v: wtype::Value,
        out: DiagnosticValue[>..]&) -> wtype::Error {
    var value = DiagnosticValue { kind: v.kind,lo: v.lo,hi: v.hi,.. };
    if v.kind == wtype::ValKind.Ref {
        let r = v.ref_val;
        let err = validate_reference(s,r);
        if !wtype::err_is_ok(err) { return err; }
        value.category = r.kind;
        if r.kind != wtype::RefKind.Null {
            if r.external { value.category = wtype::RefKind.Extern; }
            var id: i64 = 0;
            while id < identities.len && identities[id] != r { id += 1; }
            if id == identities.len { identities.push(r); }
            value.identity = id;
        }
    }
    out.push(value);
    return wtype::err_ok();
}

fn observe_state(eng: const Engine&, s: Store&, state: const MaterializedState&,
        start_stack: i64, start_locals: i64, start_labels: i64) -> wtype::Error {
    var ids: wtype::RefVal[>..] = [];
    var h = DiagnosticHeader {
        cursor: diagnostic_cursor(s,state.frames[state.frames.len-1]),
        frame_count: state.frames.len,
        operand_count: state.operands.len,
        has_fuel: state.has_fuel,
        remaining_fuel: state.fuel,
        pending_boundary_charged: true,
        active_root_groups: s.active_root_groups,
        published_value_count: s.published.len,
        truncated: state.frames.len > 64 || state.operands.len > 64 || s.mems.len > 8 ||
                   s.tables.len > 8 || s.globals.len > 64,
        ..
    };
    for i in state.frames.len {
        let f = state.frames[i];
        if f.is_cont_root {
            if h.prompt_count < 64 { s.snapshot_prompt_depths.push(PromptDepth {i,f.stack_base-start_stack}); }
            h.prompt_count += 1;
        }
        if i >= 64 { continue; }
        // Exclude the interpreter's synthetic function label.
        let first = f.labels_base-start_labels+1;
        let end = if i+1 == state.frames.len { state.labels.len } else { state.frames[i+1].labels_base-start_labels };
        if end-first > 64 || f.locals_count > 64 { h.truncated = true; }
        s.snapshot_frames.push(DiagnosticFrame {
            cursor: diagnostic_cursor(s,f),base: f.stack_base-start_stack,
            locals_start: s.snapshot_locals.len,local_count: f.locals_count,
            labels_start: s.snapshot_labels.len,label_count: end-first,
            module_fingerprint: diagnostic_fingerprint(eng,f.mod_id),
        });
        for j in min(f.locals_count,64) {
            let e = diagnostic_value(s,ids,state.locals[f.locals_base-start_locals+j],s.snapshot_locals);
            if !wtype::err_is_ok(e) { return e; }
        }
        for j in first..min(end,first+64) {
            let l = state.labels[j];
            let ins = eng.pool.insns[l.open_ip];
            let params,results = block_param_result_counts(eng,f.mod_id,ins);
            s.snapshot_labels.push(DiagnosticLabel {
                start: l.open_ip+1-f.entry_ip,end: control_end(eng,frame_body(eng,s,f),l.open_ip)-f.entry_ip,
                height: l.stack_height-start_stack,params: params,results: results,
                is_loop: l.opcode == 0x03,catches: if l.opcode == 0x1f { wdec::pool_len(ins) } else { 0 },
            });
        }
    }
    for i in min(s.mems.len,8) {
        let n = mem_byte_length(s,i as u32);
        s.snapshot_memory_lengths.push(n);
        if n > 64 { h.truncated = true; }
        let e = mem_read_slice(s,i as u32,0,min(n,64),s.snapshot_memory_prefixes);
        if !wtype::err_is_ok(e) { return e; }
    }
    // Reference numbering follows the Rust observer's traversal order.
    for i in min(s.tables.len,8) {
        let t = s.tables[i];
        if t.ty.limits.min > 64 { h.truncated = true; }
        let n = min(t.ty.limits.min,64) as i64;
        s.snapshot_table_prefix_lengths.push(n);
        for j in n {
            let e = diagnostic_value(s,ids,wtype::val_ref(s.table_slots[t.slots_start+j]),s.snapshot_table_prefixes);
            if !wtype::err_is_ok(e) { return e; }
        }
    }
    for i in min(state.operands.len,64) {
        let e = diagnostic_value(s,ids,state.operands[i],s.snapshot_operands);
        if !wtype::err_is_ok(e) { return e; }
    }
    for i in min(s.globals.len,64) {
        let e = diagnostic_value(s,ids,s.globals[i].val,s.snapshot_globals);
        if !wtype::err_is_ok(e) { return e; }
    }
    s.snapshot = h;
    return wtype::err_ok();
}

// Called after source accounting, before advancing the pending PC. No
// callback or collection is allowed between detach and unconditional restore.
fn materialization_boundary(eng: const Engine&, s: Store&, start_stack: i64,
        start_frames: i64, start_locals: i64, start_labels: i64) -> wtype::Error {
    let f = s.frames[s.frames.len-1];
    let request = s.cursor_request;
    if request.addr != f.func_addr || request.pc != f.ip-f.entry_ip ||
            request.generation != s.funcs[f.func_addr].generation { return wtype::err_ok(); }
    if request.skip > 0 {
        s.cursor_request.skip -= 1;
        return wtype::err_ok();
    }
    s.cursor_request.pending = false;
    var state = MaterializedState {};
    state.frames.append(s.frames[start_frames..]);
    state.locals.append(s.locals[start_locals..]);
    state.labels.append(s.labels[start_labels..]);
    state.operands.append(s.stack[start_stack..]);
    state.has_fuel = s.fuel_active;
    state.fuel = s.fuel_remaining;
    s.frames.resize(start_frames,CallFrame {});
    s.locals.resize(start_locals,wtype::Value {});
    s.labels.resize(start_labels,LabelFrame {});
    s.stack.resize(start_stack,wtype::Value {});
    s.fuel_active = false;
    s.fuel_remaining = 0;

    let err = observe_state(eng,s,state,start_stack,start_locals,start_labels);

    s.frames.append(state.frames);
    s.locals.append(state.locals);
    s.labels.append(state.labels);
    s.stack.append(state.operands);
    s.fuel_active = state.has_fuel;
    s.fuel_remaining = state.fuel;
    if wtype::err_is_ok(err) {
        s.snapshot_ready = true;
        if s.roundtrips < 0xffffffffffffffff { s.roundtrips += 1; }
    }
    return err;
}
