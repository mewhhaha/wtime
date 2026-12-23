namespace wrt;

import std;
import decode.module;
import runtime.store;
import runtime.plan;
import runtime.compact;

struct SuccessorRange {
    first: i64,
    count: i64,
}

root struct CompactMap {
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    body: i64 = -1,
    work: i64 = 0,
    retained_bytes: i64 = 0,
    source_to_compact: i64[>..<] = [],
    compact_to_source: i64[>..<] = [],
    successors: SuccessorRange[>..<] = [],
    targets: i64[>..<] = [],
}

fn clear_compact_map(map: CompactMap&) {
    map.engine = 0;
    map.source = ModuleHandle {};
    map.body = -1;
    map.work = 0;
    map.retained_bytes = 0;
    map.source_to_compact.clear();
    map.compact_to_source.clear();
    map.successors.clear();
    map.targets.clear();
}

// Terminal has a destination in both directions and no source event.
fn compact_destination(map: const CompactMap&, pc: i64) -> i64 {
    return if pc < 0 || pc >= map.source_to_compact.len { -1 } else { map.source_to_compact[pc] };
}

fn compact_next_source(map: const CompactMap&, pc: i64) -> i64 {
    return if pc < 0 || pc >= map.compact_to_source.len { -1 } else { map.compact_to_source[pc] };
}

fn compact_events(map: const CompactMap&, pc: i64) -> i64,i64,bool {
    if pc < 0 || pc >= map.successors.len { return 0,0,false; }
    return pc,pc+1,true;
}

fn compact_targets(map: const CompactMap&, pc: i64) -> const i64[:],bool {
    if pc < 0 || pc >= map.successors.len { return map.targets[..0],false; }
    let span = map.successors[pc];
    if span.first < 0 || span.count < 0 || span.count > map.targets.len-span.first {
        return map.targets[..0],false;
    }
    return map.targets[span.first..span.first+span.count],true;
}

struct CompactLabel {
    branch: i64,
    end: i64,
}

fn compact_branch(labels: const CompactLabel[:], depth: u32, terminal: i64) -> i64 {
    if depth > labels.len { return -1; }
    if depth == labels.len { return terminal; }
    return labels[labels.len-1-depth].branch;
}

fn compact_edges(eng: Engine&, bi: i64, c: const CompactFunction&, map: CompactMap&) -> CompactStatus {
    let n = c.ops.len;
    var labels: CompactLabel[>..<] = [];
    for i in 0..n+1 {
        map.source_to_compact.push(i);
        map.compact_to_source.push(i);
    }
    for op,pc in c.ops {
        let first = map.targets.len;
        let next = pc+1;
        let code = op.opcode;
        if code >= 2 && code <= 4 {
            ensure_controls(eng,bi);
            let edge = eng.controls[eng.fast_fns[bi].control_start+pc];
            let end = edge.end as i64;
            let other = edge.other as i64;
            if end < pc || end >= n || (other != 0xffffffff && (other <= pc || other >= end)) {
                return CompactStatus.Verification;
            }
            map.targets.push(next);
            if code == 4 { map.targets.push(if other == 0xffffffff { end } else { other+1 }); }
            labels.push(CompactLabel { if code == 3 { next } else { end+1 },end });
        } else if code == 5 {
            if labels.len == 0 { return CompactStatus.Verification; }
            map.targets.push(labels[labels.len-1].end);
        } else if code == 0xb {
            if labels.len > 0 { let _ = labels.pop(); }
            map.targets.push(next);
        } else if code == 0xc || code == 0xd {
            if code == 0xd { map.targets.push(next); }
            map.targets.push(compact_branch(labels,op.aux,n));
        } else if code == 0xe {
            let table = c.sides[op.aux];
            for depth in c.targets[wdec::pool_start(table)..wdec::pool_start(table)+wdec::pool_len(table)] {
                map.targets.push(compact_branch(labels,depth,n));
            }
            map.targets.push(compact_branch(labels,table.b,n));
        } else if code == 0xf || code == 0x12 || code == 0x13 || code == 0x15 {
            map.targets.push(n);
        } else if code == 0xd5 || code == 0xd6 {
            return CompactStatus.Unsupported;
        } else if code != 0 { map.targets.push(next); }
        for target in map.targets[first..] {
            if target < 0 || target > n { return CompactStatus.Verification; }
        }
        map.successors.push(SuccessorRange { first,map.targets.len-first });
    }
    return if labels.len == 0 { CompactStatus.Ready } else { CompactStatus.Verification };
}

// The two directions include the terminal. The successor spans do not.
// Use the reference layout for the directory, spans, PCs and label stack.
fn compact_map_bytes(n: i64, edges: i64) -> i64 { 144+16*(n+1)+16*n+8*edges }

fn prepare_compact_map(eng: Engine&, m: ModuleHandle, c: const CompactFunction&, map: CompactMap&,
                       work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> CompactStatus {
    clear_compact_map(map);
    let work_cap = if work_limit < COMPACT_WORK { work_limit } else { COMPACT_WORK };
    let byte_cap = if byte_limit < COMPACT_BYTES { byte_limit } else { COMPACT_BYTES };
    if c.work > work_cap || c.retained_bytes > byte_cap { return CompactStatus.Budget; }
    if !verify_compact(eng,m,c) { return CompactStatus.Verification; }
    let n = c.ops.len;
    // Preparation includes rechecking the function. Its original cost
    // remains part of the aggregate limit as well.
    let base = c.work+8*n;
    if c.work+base > work_cap { return CompactStatus.Budget; }
    var edges: i64 = 0;
    for op in c.ops {
        let code = op.opcode;
        if (code >= 6 && code <= 10) || code == 0x18 || code == 0x19 || code == 0x1f ||
            (code >= 0xe0 && code <= 0xe6) || code == 0xfb18 || code == 0xfb19 ||
            code == 0xfb25 || code == 0xfb26 { return CompactStatus.Unsupported; }
        if code == 0xe { edges += wdec::pool_len(c.sides[op.aux])+1; }
        else if code == 4 || code == 0xd { edges += 2; }
        else if code != 0 { edges += 1; }
        if c.work+base+3*edges > work_cap { return CompactStatus.Budget; }
    }
    let bytes = compact_map_bytes(n,edges);
    if c.retained_bytes+bytes+24*n > byte_cap { return CompactStatus.Budget; }
    let status = compact_edges(eng,module_body_index(eng,m,c.body),c,map);
    if status != CompactStatus.Ready || map.targets.len != edges {
        clear_compact_map(map);
        return if status == CompactStatus.Ready { CompactStatus.Verification } else { status };
    }
    map.engine = c.engine;
    map.source = m;
    map.body = c.body;
    map.work = base+3*edges;
    map.retained_bytes = bytes;
    return CompactStatus.Ready;
}

fn verify_compact_map(eng: Engine&, m: ModuleHandle, c: const CompactFunction&, map: const CompactMap&,
                      work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    if map.engine != eng.engine_id || map.source != m || map.body != c.body { return false; }
    let n = map.successors.len;
    if n != c.ops.len || map.source_to_compact.len != n+1 || map.compact_to_source.len != n+1 { return false; }
    let work = if work_limit < COMPACT_WORK { work_limit } else { COMPACT_WORK };
    let bytes = if byte_limit < COMPACT_BYTES { byte_limit } else { COMPACT_BYTES };
    let compare = 3*n+2+map.targets.len;
    if map.work > work || compare > work || map.retained_bytes > bytes ||
        map.retained_bytes != compact_map_bytes(n,map.targets.len) { return false; }
    var expected = CompactMap {};
    let status = prepare_compact_map(eng,m,c,expected,work-compare,bytes-map.retained_bytes);
    return status == CompactStatus.Ready && expected.work == map.work &&
        expected.source_to_compact[..] == map.source_to_compact[..] &&
        expected.compact_to_source[..] == map.compact_to_source[..] &&
        expected.successors[..] == map.successors[..] && expected.targets[..] == map.targets[..];
}
