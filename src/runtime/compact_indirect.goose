namespace wrt;

import std;
import types.error;
import decode.module;
import runtime.store;
import runtime.canonical;
import runtime.perf;
import runtime.invoke;
import runtime.compact;
import runtime.compact_calls;

const COMPACT_MAX_SITES: i64 = 256;

struct CompactSiteKey {
    body: i64,
    pc: i64,
    opcode: u16,
    type_index: u32,
}

struct CompactSite {
    key: CompactSiteKey,
    expected: CanonicalTypeId,
    entries: CompactTarget[2] = [CompactTarget {},CompactTarget {}],
    next: i64 = 0,
}

root struct CompactSites {
    store: u64 = 0,
    engine: u64 = 0,
    source: ModuleHandle = ModuleHandle {},
    work: i64 = 0,
    bytes: i64 = 0,
    sites: CompactSite[>..<] = [],
}

fn indirect_opcode(op: u16) -> bool {
    op == 0x11 || op == 0x13 || op == 0x14 || op == 0x15
}

// Charge two complete walks of the decoded instructions. Count and bound
// sites before allocating. Iteration order gives the binary search key.
fn prepare_compact_sites(eng: const Engine&, s: const Store&, m: ModuleHandle, out: CompactSites&,
        work_limit: i64 = COMPACT_WORK, byte_limit: i64 = COMPACT_BYTES) -> bool {
    out.sites.clear();
    out.store = 0;
    out.engine = 0;
    out.source = ModuleHandle {};
    out.work = 0;
    out.bytes = 0;
    if eng.engine_id != s.engine_id || !module_handle_valid(eng,m) { return false; }
    let me = eng.modules[m.index];
    let bodies = eng.pool.bodies[me.bodies_start..me.bodies_start+me.bodies_len];
    let limit = min(work_limit,COMPACT_WORK);
    var work = me.bodies_len;
    for b in bodies {
        work += 2*b.insns_len;
        if work > limit { return false; }
    }
    var count: i64 = 0;
    for b in bodies {
        for ins in eng.pool.insns[b.insns_start..b.insns_start+b.insns_len] {
            if !indirect_opcode(ins.opcode) { continue; }
            let kind = if ins.opcode < 0x14 { wdec::IMM_PAIR } else { wdec::IMM_INDEX };
            if ins.imm_kind != kind || ins.a >= me.subtypes_len { return false; }
            let ty = eng_subtype(eng,m.index,ins.a);
            count += 1;
            work += ty.len1+ty.len2;
            if work > limit || count > COMPACT_MAX_SITES { return false; }
        }
    }
    let bytes = 72+184*count;
    if count == 0 || bytes > min(byte_limit,COMPACT_BYTES) { return false; }
    for b,body in bodies {
        for ins,pc in eng.pool.insns[b.insns_start..b.insns_start+b.insns_len] {
            if !indirect_opcode(ins.opcode) { continue; }
            let key = CompactSiteKey {body,pc,ins.opcode,ins.a};
            out.sites.push(CompactSite {key:key,expected:canonical_id(eng,m.index,ins.a),..});
        }
    }
    out.store = s.store_id;
    out.engine = eng.engine_id;
    out.source = m;
    out.work = work;
    out.bytes = bytes;
    return true;
}

enum CompactLookup { Declined, Miss, Hit }

fn compact_site_index(cache: const CompactSites&, key: CompactSiteKey) -> i64 {
    var lo: i64 = 0;
    var hi = cache.sites.len;
    while lo < hi {
        let mid = lo+(hi-lo)/2;
        let k = cache.sites[mid].key;
        if k.body == key.body && k.pc == key.pc { return mid; }
        if k.body < key.body || (k.body == key.body && k.pc < key.pc) { lo = mid+1; }
        else { hi = mid; }
    }
    return -1;
}

// Call with the function currently selected by the table or reference.
// Never consult the cache before checking the live function generation.
// An empty directory still performs the ordinary registry query.
fn compact_indirect_compatible(eng: const Engine&, s: const Store&, cache: CompactSites&,
        m: ModuleHandle, key: CompactSiteKey, f: FuncHandle) -> bool,CompactLookup,wtype::Error {
    if !func_handle_valid(s,f) {
        return false,CompactLookup.Declined,wtype::err_new(wtype::ErrorKind.Host,"foreign or stale handle");
    }
    if eng.engine_id != s.engine_id || !module_handle_valid(eng,m) || cache.work < 0 ||
       cache.work > COMPACT_WORK || cache.bytes > COMPACT_BYTES || cache.sites.len > COMPACT_MAX_SITES ||
       (cache.sites.len != 0 && (cache.store != s.store_id || cache.engine != eng.engine_id ||
        cache.source != m || cache.bytes != 72+184*cache.sites.len)) {
        return false,CompactLookup.Declined,wtype::err_trap(wtype::TrapCode.Other,"compact indirect cache identity");
    }
    let i = compact_site_index(cache,key);
    if key.type_index >= eng.modules[m.index].subtypes_len {
        let msg = if i < 0 { "indirect call expected signature" } else { "compact indirect cache source signature" };
        return false,CompactLookup.Declined,wtype::err_trap(wtype::TrapCode.Other,msg);
    }
    let target = compact_target(eng,s,f);
    let expected = canonical_id(eng,m.index,key.type_index);
    let counters = s.perf;
    if i < 0 {
        let ok,e = canonical_subtype(eng,target.actual,expected,false,eng.config.limits.max_type_work);
        return ok,CompactLookup.Declined,e;
    }
    let site = cache.sites[i];
    if site.key != key || site.expected != expected || site.next < 0 || site.next > 1 {
        return false,CompactLookup.Declined,wtype::err_trap(wtype::TrapCode.Other,"compact indirect cache source signature");
    }
    if site.entries[0] == target || site.entries[1] == target {
        if counters { counter_add(counters.compact_indirect_hits,1); }
        return true,CompactLookup.Hit,wtype::err_ok();
    }
    if counters { counter_add(counters.compact_indirect_misses,1); }
    let ok,e = canonical_subtype(eng,target.actual,expected,false,eng.config.limits.max_type_work);
    if ok && wtype::err_is_ok(e) {
        if site.entries[site.next].function.store != 0 {
            if counters { counter_add(counters.compact_indirect_evictions,1); }
        }
        cache.sites[i].entries[site.next] = target;
        cache.sites[i].next = 1-site.next;
    }
    return ok,CompactLookup.Miss,e;
}
