namespace wrt;

import std;
import decode.module;
import runtime.store;

// Conservative provenance for candidate execution plans. Metadata never
// grants permission to skip validation or run untrusted instructions.
enum EffectFamily {
    Numeric,
    NumericTrap,
    Local,
    ReadMemory,
    WriteMemory,
    Call,
    Control,
    Barrier,
}

struct Effect {
    family: EffectFamily,
    may_trap: bool,
    roots: bool,
    materialize: bool,
    logical_call: bool,
}

fn source_effect(op: u16) -> Effect {
    var family = EffectFamily.Barrier;
    if (op >= 0x6d && op <= 0x70) || (op >= 0x7f && op <= 0x82)
        || (op >= 0xa8 && op <= 0xab) || (op >= 0xae && op <= 0xb1) {
        family = EffectFamily.NumericTrap;
    } else if op == 1 || (op >= 0x41 && op <= 0xc4) || (op >= 0xfc00 && op <= 0xfc07) {
        family = EffectFamily.Numeric;
    } else if (op >= 0x1a && op <= 0x1c) || (op >= 0x20 && op <= 0x22) {
        family = EffectFamily.Local;
    } else if op >= 0x28 && op <= 0x35 { family = EffectFamily.ReadMemory; }
    else if op >= 0x36 && op <= 0x3e { family = EffectFamily.WriteMemory; }
    else if op >= 0x10 && op <= 0x15 { family = EffectFamily.Call; }
    else if (op >= 2 && op <= 5) || op == 0x0b || op == 0x1f { family = EffectFamily.Control; }
    let numeric = family == EffectFamily.Numeric;
    let call = family == EffectFamily.Call;
    let local_or_control = family == EffectFamily.Local || family == EffectFamily.Control;
    return Effect {
        family: family, may_trap: !numeric && !local_or_control,
        roots: local_or_control || call || family == EffectFamily.Barrier,
        materialize: !numeric, logical_call: call,
    };
}

struct SourceEvent {
    pc: i64,
    opcode: u16,
    effect: Effect,
    fuel_charge: u8 = 1,
    cancellation_checkpoint: bool = true,
    materialization_point: bool,
    transient_stack_peak: i64 = -1,
    destinations: ControlEntry,
}

root struct PreparedEffect {
    source: SourceEvent[>..<] = [],
}

fn module_body_index(eng: const Engine&, m: ModuleHandle, body: i64) -> i64 {
    if !module_handle_valid(eng,m) || body < 0 || body >= eng.modules[m.index].bodies_len { return -1; }
    return eng.modules[m.index].bodies_start+body;
}

// Charge the 64-bit reference layout, including the vector header.
fn effect_metadata_bytes(count: i64) -> i64 {
    if count < 0 || count > (0x7fffffffffffffff-24)/72 { return -1; }
    return 24+72*count;
}

fn verify_effects(eng: const Engine&, m: ModuleHandle, body: i64, events: const PreparedEffect&) -> bool {
    let bi = module_body_index(eng,m,body);
    if bi < 0 { return false; }
    let b = eng.pool.bodies[bi];
    let base = eng.fast_fns[bi].control_start;
    if events.source.len != b.insns_len || base < 0 { return false; }
    for event,pc in events.source {
        let op = eng.pool.insns[b.insns_start+pc].opcode;
        let expected = source_effect(op);
        // Only a per-instruction proof could justify a transient bound.
        // Validation supplies an aggregate peak, so no such proof exists.
        if event.pc != pc || event.opcode != op || event.effect != expected
            || event.fuel_charge != 1 || !event.cancellation_checkpoint
            || (expected.materialize && !event.materialization_point)
            || event.transient_stack_peak != -1 || event.destinations != eng.controls[base+pc] {
            return false;
        }
    }
    return true;
}

fn prepare_effects(eng: Engine&, m: ModuleHandle, body: i64, max_work: i64, max_bytes: i64,
    events: PreparedEffect&) -> bool {
    let bi = module_body_index(eng,m,body);
    if bi < 0 { return false; }
    let b = eng.pool.bodies[bi];
    let bytes = effect_metadata_bytes(b.insns_len);
    if bytes < 0 || bytes > max_bytes || 2*b.insns_len > max_work { return false; }
    ensure_controls(eng,bi);
    let base = eng.fast_fns[bi].control_start;
    events.source.clear();
    for pc in b.insns_len {
        let op = eng.pool.insns[b.insns_start+pc].opcode;
        let effect = source_effect(op);
        events.source.push(SourceEvent {
            pc: pc, opcode: op, effect: effect, materialization_point: effect.materialize,
            destinations: eng.controls[base+pc], ..
        });
    }
    return verify_effects(eng,m,body,events);
}

// Verification currently declines every claimed transient peak. A
// numeric group therefore cannot yet use this metadata to elide checks.
fn numeric_region_eligible(eng: const Engine&, m: ModuleHandle, body: i64, events: const PreparedEffect&) -> bool {
    if events.source.len == 0 || !verify_effects(eng,m,body,events) { return false; }
    for event in events.source {
        if event.effect.family != EffectFamily.Numeric || event.transient_stack_peak < 0 { return false; }
    }
    return true;
}
