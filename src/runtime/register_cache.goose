namespace wrt;

import std;
import runtime.store;
import runtime.plan;
import runtime.register_ir;
import runtime.register_exec;

let REG_CACHE_MAX_ENTRIES: i64 = 64;
let REG_CACHE_HOT_THRESHOLD: u64 = 16;
let REG_CACHE_COOLDOWN: u64 = 128;
let REG_CACHE_MAX_ATTEMPTS: u8 = 2;

// Exact Rust 64-bit layout constants verified on rust-2fe6f48 (--all-features):
// Cache(176) + ARC_HEADER(16) + Mutex<Ledger>(40) + ARC_HEADER(16) = 248.
// Entry = 40; CachedFunction(400) - PreparedFunction(384) + ARC_HEADER(16) = 32.
let REG_CACHE_BASE_BYTES: i64 = 248;
let REG_CACHE_ENTRY_BYTES: i64 = 40;
let REG_CACHE_WRAPPER_BYTES: i64 = 32;

let RCE_COLD: u8 = 0;
let RCE_COMPILING: u8 = 1;
let RCE_READY: u8 = 2;
let RCE_COOLDOWN: u8 = 3;
let RCE_NEGATIVE: u8 = 4;

fn sat_add_u64(a: u64, b: u64) -> u64 {
    if a > 0xffffffffffffffff - b { return 0xffffffffffffffff; }
    return a + b;
}

fn sat_add_u8(a: u8, b: u8) -> u8 {
    if a > 255 - b { return 255; }
    return a + b;
}

struct RegCacheLifecycle {
    preparation_starts: u64 = 0,
    builder_starts: u64 = 0,
    completed: u64 = 0,
    published: u64 = 0,
    publication_failures: u64 = 0,
    declined: u64 = 0,
    exhausted: u64 = 0,
    invalid: u64 = 0,
    aborted: u64 = 0,
    evictions: u64 = 0,
}

struct RegCacheEntry {
    body: i64 = -1,
    entries: u64 = 0,
    attempts: u8 = 0,
    state: u8 = 0,
    cooldown: u64 = 0,
    artifact_id: i64 = -1,
}

struct RegCacheArtifact {
    pin_count: i64 = 0,
    retained_bytes: i64 = 0,
    body: i64 = -1,
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    type_index: i64 = -1,
    slot: RegPreparedSlot = RegPreparedSlot {},
}

struct RegCacheEntrySnap {
    body: i64 = -1,
    entries: u64 = 0,
    attempts: u8 = 0,
    state: u8 = 0,
    cooldown: u64 = 0,
    retained_bytes: i64 = 0,
}

root struct RegCacheSnapshot {
    engine: u64 = 0,
    threshold: u64 = 0,
    entry_limit: i64 = 0,
    active_body: i64 = -1,
    entries: RegCacheEntrySnap[>..<] = [],
    remaining_attempted_work: i64 = 0,
    remaining_retained_work: i64 = 0,
    retained_bytes: i64 = 0,
    byte_limit: i64 = 0,
    lifecycle: RegCacheLifecycle = RegCacheLifecycle {},
}

root struct RegCache {
    owner_engine: u64 = 0,
    owner_source: ModuleHandle = ModuleHandle {},
    entry_limit: i64 = 0,
    threshold: u64 = 0,
    active_body: i64 = -1,
    state_poisoned: bool = false,
    ledger_poisoned: bool = false,
    attempted: i64 = 0,
    work: i64 = 0,
    bytes: i64 = 0,
    byte_limit: i64 = 0,
    lifecycle: RegCacheLifecycle = RegCacheLifecycle {},
    entries: RegCacheEntry[>..<] = [],
    artifacts: RegCacheArtifact[>..<] = [],
    // Flat pools backing compiled artifacts
    locals: RegNumericType[>..<] = [],
    results_ty: RegNumericType[>..<] = [],
    operations: RegOperation[>..<] = [],
    events: RegSourceEvent[>..<] = [],
    stack_slots: RegStackSlot[>..<] = [],
    targets: u32[>..<] = [],
    constants: RegConstant[>..<] = [],
    memory: RegMemoryArg[>..<] = [],
    result_slots: u32[>..<] = [],
    pc_edges: RegPcEdges[>..<] = [],
    edge_plans: RegEdgePlan[>..<] = [],
    move_steps: RegMoveStep[>..<] = [],
}

fn reg_cache_clear(c: RegCache&) {
    c.owner_engine = 0;
    c.owner_source = ModuleHandle {};
    c.entry_limit = 0;
    c.threshold = 0;
    c.active_body = -1;
    c.state_poisoned = false;
    c.ledger_poisoned = false;
    c.attempted = 0;
    c.work = 0;
    c.bytes = 0;
    c.byte_limit = 0;
    c.lifecycle = RegCacheLifecycle {};
    c.entries.clear();
    c.artifacts.clear();
    c.locals.clear();
    c.results_ty.clear();
    c.operations.clear();
    c.events.clear();
    c.stack_slots.clear();
    c.targets.clear();
    c.constants.clear();
    c.memory.clear();
    c.result_slots.clear();
    c.pc_edges.clear();
    c.edge_plans.clear();
    c.move_steps.clear();
}

fn reg_cache_init(eng: const Engine&, m: ModuleHandle, entries: i64, threshold: u64,
        work: i64, bytes: i64, out: RegCache&) -> bool {
    reg_cache_clear(out);
    if !module_handle_valid(eng, m) || eng.modules[m.index].plan_index < 0 { return false; }
    if entries <= 0 || entries > REG_CACHE_MAX_ENTRIES || threshold == 0 ||
       work < 0 || work > MAX_REG_WORK || bytes < 0 || bytes > MAX_REG_BYTES { return false; }
    let eb, ok0 = reg_mul(entries, REG_CACHE_ENTRY_BYTES);
    if !ok0 { return false; }
    let overhead, ok1 = reg_add(eb, REG_CACHE_BASE_BYTES);
    if !ok1 || overhead > bytes || work < entries { return false; }
    out.owner_engine = eng.engine_id;
    out.owner_source = m;
    out.entry_limit = entries;
    out.threshold = threshold;
    out.attempted = work - entries;
    out.work = work - entries;
    out.bytes = overhead;
    out.byte_limit = bytes;
    return true;
}

fn reg_cache_owner_matches(c: const RegCache&, eng: const Engine&, m: ModuleHandle) -> bool {
    return c.owner_engine == eng.engine_id && c.owner_source == m && module_handle_valid(eng, m);
}

fn reg_cache_pin_count(c: const RegCache&, art_id: i64) -> i64 {
    if art_id < 0 || art_id >= c.artifacts.len { return 0; }
    return c.artifacts[art_id].pin_count;
}

fn reg_cache_artifact_bytes(c: const RegCache&, art_id: i64) -> i64 {
    if art_id < 0 || art_id >= c.artifacts.len { return 0; }
    return c.artifacts[art_id].retained_bytes;
}

fn reg_cache_release_pin(c: RegCache&, art_id: i64) {
    if art_id < 0 || art_id >= c.artifacts.len || c.artifacts[art_id].pin_count <= 0 { return; }
    c.artifacts[art_id].pin_count -= 1;
    if c.artifacts[art_id].pin_count == 0 && !c.ledger_poisoned {
        let rb = c.artifacts[art_id].retained_bytes;
        if rb <= c.bytes { c.bytes -= rb; }
    }
}

fn reg_cache_load_artifact(c: const RegCache&, art_id: i64, out: RegPreparedFn&) -> bool {
    reg_clear_prepared_fn(out);
    if art_id < 0 || art_id >= c.artifacts.len || c.artifacts[art_id].pin_count <= 0 { return false; }
    let s = c.artifacts[art_id].slot;
    out.engine = s.engine;
    out.source = s.source;
    out.body = s.body;
    out.type_index = s.type_index;
    out.stack_peak = s.stack_peak;
    out.slots = s.slots;
    out.locals.append(c.locals[s.locals_start..s.locals_start + s.locals_len]);
    out.results_ty.append(c.results_ty[s.results_ty_start..s.results_ty_start + s.results_ty_len]);
    out.operations.append(c.operations[s.ops_start..s.ops_start + s.ops_len]);
    out.events.append(c.events[s.ops_start..s.ops_start + s.ops_len]);
    out.stack_slots.append(c.stack_slots[s.stack_slots_start..s.stack_slots_start + s.stack_slots_len]);
    out.targets.append(c.targets[s.targets_start..s.targets_start + s.targets_len]);
    out.constants.append(c.constants[s.consts_start..s.consts_start + s.consts_len]);
    out.memory.append(c.memory[s.mem_start..s.mem_start + s.mem_len]);
    out.result_slots.append(c.result_slots[s.res_slots_start..s.res_slots_start + s.res_slots_len]);
    out.pc_edges.append(c.pc_edges[s.pc_edges_start..s.pc_edges_start + s.pc_edges_len]);
    out.edge_plans.append(c.edge_plans[s.edge_plans_start..s.edge_plans_start + s.edge_plans_len]);
    out.move_steps.append(c.move_steps[s.move_steps_start..s.move_steps_start + s.move_steps_len]);
    out.program_work = s.program_work;
    out.program_bytes = s.program_bytes;
    out.lowered_work = s.lowered_work;
    out.lowered_bytes = s.lowered_bytes;
    return true;
}

fn reg_cache_store_artifact(c: RegCache&, f: const RegPreparedFn&, retained_bytes: i64) -> i64 {
    let slot = RegPreparedSlot {
        present: true,
        engine: f.engine, source: f.source, body: f.body, type_index: f.type_index,
        stack_peak: f.stack_peak, slots: f.slots,
        locals_start: c.locals.len, locals_len: f.locals.len,
        results_ty_start: c.results_ty.len, results_ty_len: f.results_ty.len,
        ops_start: c.operations.len, ops_len: f.operations.len,
        stack_slots_start: c.stack_slots.len, stack_slots_len: f.stack_slots.len,
        targets_start: c.targets.len, targets_len: f.targets.len,
        consts_start: c.constants.len, consts_len: f.constants.len,
        mem_start: c.memory.len, mem_len: f.memory.len,
        res_slots_start: c.result_slots.len, res_slots_len: f.result_slots.len,
        pc_edges_start: c.pc_edges.len, pc_edges_len: f.pc_edges.len,
        edge_plans_start: c.edge_plans.len, edge_plans_len: f.edge_plans.len,
        move_steps_start: c.move_steps.len, move_steps_len: f.move_steps.len,
        program_work: f.program_work, program_bytes: f.program_bytes,
        lowered_work: f.lowered_work, lowered_bytes: f.lowered_bytes,
    };
    c.locals.append(f.locals[..]);
    c.results_ty.append(f.results_ty[..]);
    c.operations.append(f.operations[..]);
    c.events.append(f.events[..]);
    c.stack_slots.append(f.stack_slots[..]);
    c.targets.append(f.targets[..]);
    c.constants.append(f.constants[..]);
    c.memory.append(f.memory[..]);
    c.result_slots.append(f.result_slots[..]);
    c.pc_edges.append(f.pc_edges[..]);
    c.edge_plans.append(f.edge_plans[..]);
    c.move_steps.append(f.move_steps[..]);
    let id = c.artifacts.len;
    // Pin count starts at 2: one held by cache entry, one returned to caller.
    c.artifacts.push(RegCacheArtifact {
        pin_count: 2, retained_bytes: retained_bytes,
        body: f.body, engine: f.engine, source: f.source, type_index: f.type_index, slot: slot,
    });
    return id;
}

fn reg_cache_snapshot(c: const RegCache&, eng: const Engine&, m: ModuleHandle, out: RegCacheSnapshot&) -> bool {
    out.entries.clear();
    if !reg_cache_owner_matches(c, eng, m) || c.state_poisoned || c.ledger_poisoned { return false; }
    out.engine = c.owner_engine;
    out.threshold = c.threshold;
    out.entry_limit = c.entry_limit;
    out.active_body = c.active_body;
    out.remaining_attempted_work = c.attempted;
    out.remaining_retained_work = c.work;
    out.retained_bytes = c.bytes;
    out.byte_limit = c.byte_limit;
    out.lifecycle = c.lifecycle;
    for e in c.entries {
        let rb = if e.state == RCE_READY && e.artifact_id >= 0 { c.artifacts[e.artifact_id].retained_bytes } else { 0 };
        out.entries.push(RegCacheEntrySnap {
            body: e.body, entries: e.entries, attempts: e.attempts,
            state: e.state, cooldown: e.cooldown, retained_bytes: rb,
        });
    }
    return true;
}

fn reg_cache_settle_work(c: RegCache&, init_att: i64, cur_att: i64, init_work: i64, cur_work: i64) -> bool {
    if cur_att > init_att || cur_work > init_work { return false; }
    let spent_att = init_att - cur_att;
    let spent_work = init_work - cur_work;
    if spent_att > c.attempted || spent_work > c.work { return false; }
    c.attempted -= spent_att;
    c.work -= spent_work;
    return true;
}

root struct RegLeaseState {
    budget: RegBudget = RegBudget {},
    attempted: i64 = 0,
}

fn reg_cache_enter_with<Build>(c: RegCache&, eng: Engine&, m: ModuleHandle, body: i64) -> i64 {
    if !reg_cache_owner_matches(c, eng, m) || c.state_poisoned || c.ledger_poisoned { return -1; }
    if module_body_index(eng, m, body) < 0 || function_plan_index(eng, m, body) < 0 { return -1; }

    var idx: i64 = -1;
    for e, i in c.entries {
        if e.body == body { idx = i; break; }
    }
    if idx < 0 {
        if c.active_body >= 0 { return -1; }
        if c.entries.len == c.entry_limit {
            var oldest: i64 = -1;
            for e, i in c.entries {
                if e.state == RCE_COLD || e.state == RCE_READY { oldest = i; break; }
            }
            if oldest < 0 { return -1; }
            let ev_art = c.entries[oldest].artifact_id;
            let ev_ready = c.entries[oldest].state == RCE_READY;
            for k in oldest..c.entries.len - 1 { c.entries[k] = c.entries[k + 1]; }
            let _ = c.entries.pop();
            if ev_ready && ev_art >= 0 { reg_cache_release_pin(c, ev_art); }
            c.lifecycle.evictions = sat_add_u64(c.lifecycle.evictions, 1);
        }
        idx = c.entries.len;
        c.entries.push(RegCacheEntry { body: body, entries: 0, attempts: 0, state: RCE_COLD, cooldown: 0, artifact_id: -1 });
    }
    c.entries[idx].entries = sat_add_u64(c.entries[idx].entries, 1);
    let st = c.entries[idx].state;
    if st == RCE_READY {
        let aid = c.entries[idx].artifact_id;
        if aid >= 0 && aid < c.artifacts.len {
            let art = c.artifacts[aid];
            if art.body == body && reg_admission_matches(eng, m, art.engine, art.source, art.body, art.type_index) {
                c.artifacts[aid].pin_count += 1;
                return aid;
            }
        }
        return -1;
    }
    if st == RCE_NEGATIVE || st == RCE_COMPILING { return -1; }
    if st == RCE_COLD && c.entries[idx].entries < c.threshold { return -1; }
    if st == RCE_COOLDOWN {
        if c.entries[idx].cooldown > 0 { c.entries[idx].cooldown -= 1; }
        if c.entries[idx].cooldown != 0 { return -1; }
    }
    if c.active_body >= 0 { return -1; }
    if c.bytes > c.byte_limit { return -1; }

    let avail_bytes = c.byte_limit - c.bytes;
    var lease = RegLeaseState { budget: reg_budget_new(c.work, avail_bytes), attempted: c.attempted };
    let init_work = lease.budget.work;
    let init_bytes = lease.budget.bytes;
    let init_att = lease.attempted;

    c.entries[idx].attempts = sat_add_u8(c.entries[idx].attempts, 1);
    c.entries[idx].state = RCE_COMPILING;
    c.active_body = body;
    c.lifecycle.preparation_starts = sat_add_u64(c.lifecycle.preparation_starts, 1);

    var built = RegPreparedFn {};
    var kind = RegPrepKind.Exhausted;
    if reg_budget_reserve(lease.budget, 0, REG_CACHE_WRAPPER_BYTES) == RegDeclined.Ok {
        c.lifecycle.builder_starts = sat_add_u64(c.lifecycle.builder_starts, 1);
        kind = Build(eng, m, body, lease, built);
    }

    // Handle builder abort (models Lease::drop on panic/unwind)
    if kind == RegPrepKind.Aborted {
        if c.state_poisoned {
            if !c.ledger_poisoned { c.attempted = 0; c.work = 0; }
            return -1;
        }
        if c.active_body == body {
            if !c.ledger_poisoned && !reg_cache_settle_work(c, init_att, lease.attempted, init_work, lease.budget.work) {
                c.attempted = 0;
                c.work = 0;
            }
            for i in c.entries.len {
                if c.entries[i].body == body { c.entries[i].state = RCE_NEGATIVE; break; }
            }
            c.active_body = -1;
            c.lifecycle.aborted = sat_add_u64(c.lifecycle.aborted, 1);
        }
        return -1;
    }

    if c.state_poisoned || c.ledger_poisoned || c.active_body != body { return -1; }
    var cur_idx: i64 = -1;
    for e, i in c.entries {
        if e.body == body && e.state == RCE_COMPILING { cur_idx = i; break; }
    }
    if cur_idx < 0 { return -1; }
    if !reg_cache_settle_work(c, init_att, lease.attempted, init_work, lease.budget.work) { return -1; }
    c.active_body = -1;

    if kind == RegPrepKind.Complete { c.lifecycle.completed = sat_add_u64(c.lifecycle.completed, 1); }
    else if kind == RegPrepKind.Declined { c.lifecycle.declined = sat_add_u64(c.lifecycle.declined, 1); }
    else if kind == RegPrepKind.Exhausted { c.lifecycle.exhausted = sat_add_u64(c.lifecycle.exhausted, 1); }
    else { c.lifecycle.invalid = sat_add_u64(c.lifecycle.invalid, 1); }

    if kind == RegPrepKind.Complete && reg_cache_owner_matches(c, eng, m) && reg_prepared_fn_matches(eng, m, built, body) {
        if lease.budget.bytes <= init_bytes {
            let retained = init_bytes - lease.budget.bytes;
            let total, okt = reg_add(c.bytes, retained);
            if okt && total <= c.byte_limit {
                c.bytes = total;
                let aid = reg_cache_store_artifact(c, built, retained);
                c.lifecycle.published = sat_add_u64(c.lifecycle.published, 1);
                c.entries[cur_idx].state = RCE_READY;
                c.entries[cur_idx].artifact_id = aid;
                return aid;
            }
        }
        c.entries[cur_idx].state = RCE_NEGATIVE;
        c.lifecycle.publication_failures = sat_add_u64(c.lifecycle.publication_failures, 1);
        return -1;
    }
    if kind == RegPrepKind.Complete {
        c.entries[cur_idx].state = RCE_NEGATIVE;
        c.lifecycle.publication_failures = sat_add_u64(c.lifecycle.publication_failures, 1);
        return -1;
    }
    if kind == RegPrepKind.Declined && c.entries[cur_idx].attempts < REG_CACHE_MAX_ATTEMPTS {
        c.entries[cur_idx].state = RCE_COOLDOWN;
        c.entries[cur_idx].cooldown = REG_CACHE_COOLDOWN;
    } else {
        c.entries[cur_idx].state = RCE_NEGATIVE;
    }
    return -1;
}

fn reg_cache_enter(c: RegCache&, eng: Engine&, m: ModuleHandle, body: i64) -> i64 {
    return reg_cache_enter_with(c, eng, m, body) { e, modh, b, lease, out =>
        reg_prepare_function(e, modh, b, lease.budget, lease.attempted, out)
    };
}

fn reg_cache_evict_all_entries(c: RegCache&) {
    for e in c.entries {
        if e.state == RCE_READY && e.artifact_id >= 0 {
            reg_cache_release_pin(c, e.artifact_id);
        }
    }
    c.entries.clear();
}
