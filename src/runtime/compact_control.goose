namespace wrt;

import std;
import types.types;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.compact;

struct CompactBlock {
    present: bool = false,
    params: u32 = 0,
    results: u32 = 0,
    end: u32 = 0xffffffff,
    other: u32 = 0xffffffff,
}

root struct CompactControls {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    work: i64 = 0,
    retained_bytes: i64 = 0,
    blocks: CompactBlock[>..<] = [],
}

// Restrict every result and parameter to the types supported by the
// consumer. An indexed signature must fit the remaining work before
// looking at any of its members, even when the first one would decline.
fn compact_arities<Allowed>(eng: const Engine&, mid: i64, ins: wdec::Instruction,
                            remaining: i64&) -> CompactStatus,u32,u32 {
    if ins.imm_kind == wdec::IMM_BLOCK_TYPE {
        if Allowed(wdec::block_ref_type(ins)) { return CompactStatus.Ready,0,1; }
        return CompactStatus.Unsupported,0,0;
    }
    if ins.imm_kind != wdec::IMM_BLOCK { return CompactStatus.Unsupported,0,0; }
    let index = ins.u64_val as! i64;
    if index == -64 { return CompactStatus.Ready,0,0; }
    if index < 0 {
        if index < -5 { return CompactStatus.Unsupported,0,0; }
        let ty = if index == -1 { wtype::vt_i32() } else if index == -2 { wtype::vt_i64() }
            else if index == -3 { wtype::vt_f32() } else if index == -4 { wtype::vt_f64() }
            else { wtype::vt_v128() };
        if !Allowed(ty) { return CompactStatus.Unsupported,0,0; }
        return CompactStatus.Ready,0,1;
    }
    if index >= eng.modules[mid].subtypes_len { return CompactStatus.Plan,0,0; }
    let ty = eng_subtype(eng,mid,index as u32);
    if ty.comp_kind != wtype::CompositeKind.Func { return CompactStatus.Plan,0,0; }
    if remaining < ty.len1+ty.len2 { return CompactStatus.Budget,0,0; }
    remaining -= ty.len1+ty.len2;
    for vt in eng.pool.val_types[ty.start1..ty.start1+ty.len1] {
        if !Allowed(vt) { return CompactStatus.Unsupported,0,0; }
    }
    for vt in eng.pool.val_types[ty.start2..ty.start2+ty.len2] {
        if !Allowed(vt) { return CompactStatus.Unsupported,0,0; }
    }
    return CompactStatus.Ready,ty.len1 as u32,ty.len2 as u32;
}

fn prepare_compact_controls<Allowed>(eng: Engine&, m: ModuleHandle, c: const CompactFunction&,
                                      out: CompactControls&, work_limit: i64, byte_limit: i64) -> CompactStatus {
    out.blocks.clear();
    out.source = ModuleHandle {};
    out.body = -1;
    out.engine = 0;
    out.work = 0;
    out.retained_bytes = 0;
    let bi = module_body_index(eng,m,c.body);
    if bi < 0 || c.engine != eng.engine_id || c.source != m { return CompactStatus.Plan; }
    let b = eng.pool.bodies[bi];
    let work = if work_limit < COMPACT_WORK { work_limit } else { COMPACT_WORK };
    let bytes = 72+20*b.insns_len;
    if 2*b.insns_len > work || bytes > COMPACT_BYTES || bytes > byte_limit { return CompactStatus.Budget; }
    var remaining = work-2*b.insns_len;
    for pc in b.insns_len {
        let ins = eng.pool.insns[b.insns_start+pc];
        if ins.opcode < 2 || ins.opcode > 4 { out.blocks.push(CompactBlock {}); continue; }
        let status,p,r = compact_arities(eng,m.index,ins,remaining,Allowed);
        if status != CompactStatus.Ready { out.blocks.clear(); return status; }
        ensure_controls(eng,bi);
        let edge = eng.controls[eng.fast_fns[bi].control_start+pc];
        if edge.end < pc || edge.end >= b.insns_len ||
            (edge.other != 0xffffffff && (edge.other <= pc || edge.other >= edge.end)) {
            out.blocks.clear();
            return CompactStatus.Plan;
        }
        out.blocks.push(CompactBlock { true,p,r,edge.end,edge.other });
    }
    out.engine = eng.engine_id;
    out.source = m;
    out.body = c.body;
    out.work = work-remaining;
    out.retained_bytes = bytes;
    return CompactStatus.Ready;
}

fn verify_compact_controls<Allowed>(eng: Engine&, m: ModuleHandle, c: const CompactFunction&,
                                    controls: const CompactControls&, work_limit: i64, byte_limit: i64) -> bool {
    if controls.engine != eng.engine_id || controls.source != m || controls.body != c.body ||
        controls.blocks.len != c.ops.len || controls.retained_bytes != 72+20*controls.blocks.len { return false; }
    let work = if work_limit < COMPACT_WORK { work_limit } else { COMPACT_WORK };
    let bytes = if byte_limit < COMPACT_BYTES { byte_limit } else { COMPACT_BYTES };
    if controls.work < 0 || controls.work > work || controls.retained_bytes > bytes { return false; }
    var expected = CompactControls {};
    let status = prepare_compact_controls(eng,m,c,expected,work-controls.work-controls.blocks.len,
                                          bytes-controls.retained_bytes,Allowed);
    return status == CompactStatus.Ready && controls.work == expected.work && controls.blocks[..] == expected.blocks[..];
}
