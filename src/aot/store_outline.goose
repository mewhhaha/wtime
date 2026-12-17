namespace waot;

import std;
import binary;
import runtime.digest;
import aot.x64_asm;

// Half-open offsets in the unlinked native body, before displacement
// patching. The entry bridge is outside the hashed bytes.
struct NativeOutlineSite {
    start: u32,
    end: u32,
    group: u32,
}

struct NativeOutlineFunction {
    defined_ordinal: u32,
    body_sha256: const u8[:],
    sites: const NativeOutlineSite[:],
}

struct NativeOutlinePlan {
    functions: const NativeOutlineFunction[:],
}

struct OutlineHelper {
    label: i64 = -1,
    start: i64 = 0,
    end: i64 = 0,
    ordinal: i64 = 0,
}

root struct OutlinePool {
    groups: OutlineHelper[>..] = [],
    bytes: u8[>..] = [],
    index: i64[>..] = [],
}

fn check_outlines(plan: const NativeOutlinePlan&, n: i64, pool: OutlinePool&, error: u8[>..]&) -> bool {
    if plan.functions.len == 0 { return true; }
    var prev: i64 = -1;
    var total: i64 = 0;
    var groups: i64 = 0;
    pool.index.resize(n,-1);
    for f,i in plan.functions {
        if f.defined_ordinal <= prev { error.append("native outline function ordinals must increase"); return false; }
        if f.defined_ordinal >= n { error.append("native outline plan references a missing definition"); return false; }
        prev = f.defined_ordinal;
        pool.index[prev] = i;
        total += f.sites.len;
        if f.sites.len == 0 || total > 1048576 {
            error.append("native outline plan has an empty function or too many sites");
            return false;
        }
        var end: i64 = 0;
        for site in f.sites {
            let len = (site.end as i64)-site.start;
            if site.start < end || len < 6 || len > 360 || site.end > 67108864 || site.group > 65535 {
                format(error,"invalid native outline site in definition ",prev);
                return false;
            }
            if groups <= site.group { groups = (site.group as i64)+1; }
            end = site.end;
        }
    }
    pool.groups.resize(groups,OutlineHelper {});
    return true;
}

fn outline_before(sites: const NativeOutlineSite[:], offset: i64) -> i64 {
    var lo: i64 = 0;
    var hi = sites.len;
    while lo < hi {
        let mid = (lo+hi)/2;
        if sites[mid].end <= offset { lo = mid+1; } else { hi = mid; }
    }
    return lo;
}

fn outline_entry(sites: const NativeOutlineSite[:], offset: i64) -> bool {
    let i = outline_before(sites,offset);
    return i < sites.len && sites[i].start < offset;
}

fn outline_move(sites: const NativeOutlineSite[:], removed: const i64[:], base: i64, pc: i64) -> i64 {
    return pc-removed[outline_before(sites,pc-base)];
}

// Only typed encoders for stack-neutral operations can contribute bytes.
// Calls and returns preserve flags. A helper may not change RSP,
// contain an interior target or move a collector return address off-site.
fn outline_body(a: X64Asm&, f: NativeOutlineFunction, pool: OutlinePool&, base: i64, labels: i64,
                fixes: i64, maps: i64, regions: i64, error: u8[>..]&) -> bool {
    a.outlining = false;
    var digest: u8[>..] = [];
    wrt::sha256(a.code[base..],digest);
    if digest != f.body_sha256 {
        format(error,"native outline digest mismatch for definition ",f.defined_ordinal);
        return false;
    }
    let sites = f.sites;
    var helper = X64Asm {};
    var cursor: i64 = 0;
    var removed: i64[>..] = [];
    removed.push(0);
    for site in sites {
        let start = base+site.start;
        let end = base+site.end;
        var pc = start;
        while cursor < a.leaf_instructions.len && a.leaf_instructions[cursor].start < pc { cursor += 1; }
        let first = cursor;
        while pc < end && cursor < a.leaf_instructions.len && a.leaf_instructions[cursor].start == pc {
            pc = a.leaf_instructions[cursor].end;
            cursor += 1;
        }
        if pc != end || cursor-first > 24 || end > a.frame_end {
            format(error,"unproved instruction, frame position or inconsistent group in native outline definition ",f.defined_ordinal);
            return false;
        }
        helper.code.clear();
        for ins in a.leaf_instructions[first..cursor] {
            if ins.stack_disp < 0 { helper.code.append(a.code[ins.start..ins.end]); }
            else if ins.store { x64_mov_mr(helper,ins.wide,RSP,ins.stack_disp,ins.reg); }
            else { x64_mov_rm(helper,ins.wide,ins.reg,RSP,ins.stack_disp); }
        }
        let h = pool.groups[site.group];
        if h.label < 0 {
            let at = pool.bytes.len;
            pool.bytes.append(helper.code);
            pool.groups[site.group] = OutlineHelper { x64_new_label(a),at,pool.bytes.len,f.defined_ordinal };
        } else if pool.bytes[h.start..h.end] != helper.code {
            if h.ordinal != f.defined_ordinal { error.append("conflicting native outline group across functions"); }
            else { format(error,"unproved instruction, frame position or inconsistent group in native outline definition ",f.defined_ordinal); }
            return false;
        }
        removed.push(removed[removed.len-1]+end-start-5);
    }
    var overlap = false;
    for pc in a.labels[labels..] { if outline_entry(sites,pc-base) { overlap = true; } }
    for i in maps/16..a.safepoints.len/16 {
        if outline_entry(sites,(binary::u32le(a.safepoints,i*16) as i64)-base) { overlap = true; }
    }
    for r in a.regions[regions..] { if outline_entry(sites,r.start-base) { overlap = true; } }
    for g in a.short_guards {
        let j = outline_before(sites,g.start-base);
        if j < sites.len && base+sites[j].start < g.end { overlap = true; }
    }
    if overlap { error.append("native outline site crosses a label, safepoint, branch or relocation"); return false; }
    for i in labels..a.labels.len { a.labels[i] = outline_move(sites,removed,base,a.labels[i]); }
    for i in fixes..a.fixups.len { a.fixups[i].pos = outline_move(sites,removed,base,a.fixups[i].pos); }
    for i in regions..a.regions.len { a.regions[i].start = outline_move(sites,removed,base,a.regions[i].start); }
    for i in maps/16..a.safepoints.len/16 {
        let pc = outline_move(sites,removed,base,binary::u32le(a.safepoints,i*16) as i64) as u32;
        for j in 4 { a.safepoints[i*16+j] = (pc>>(j*8)) as! u8; }
    }
    a.frame_end = outline_move(sites,removed,base,a.frame_end);
    a.frame_push = outline_move(sites,removed,base,a.frame_push);
    var code: u8[>..] = [];
    var from = base;
    for site in sites {
        code.append(a.code[from..base+site.start]);
        code.push(0xe8);
        a.fixups.push(X64Fixup { base+code.len,pool.groups[site.group].label,0 });
        binary::write_u32le(code,0);
        from = base+site.end;
    }
    code.append(a.code[from..]);
    a.code.resize(base,0);
    a.code.append(code);
    return true;
}

fn emit_outline_pool(a: X64Asm&, pool: const OutlinePool&) {
    for h in pool.groups {
        if h.label < 0 { continue; }
        x64_bind(a,h.label);
        a.code.append(pool.bytes[h.start..h.end]);
        x64_ret(a);
    }
}
