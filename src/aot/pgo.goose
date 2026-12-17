namespace waot;

import std;
import os;
import aot.options;
import types.types;
import binary;
import decode.module;
import runtime.digest;

// A profile is a hint. Keep the checked indirect call as the fallback
// and validate the signatures of ranked targets at the actual call site.
struct ProfileTargets {
    count: i64 = 0,
    ids: u32[3] = [0; 3],
}

fn profile_targets(data: const u8[:], pos: i64, v2: bool) -> ProfileTargets {
    var targets = ProfileTargets {};
    let total = binary::u64le(data,pos);
    if total < 64 { return targets; }
    var weights: u64[3] = [0; 3];
    let arms: i64 = if v2 { binary::u32le(data,pos+20) as i64 } else { 0 };
    // check_profile has bounded n_targets. Deduplicate by maximum weight
    // and order by decreasing count, then increasing function index.
    for k in arms {
        let id = binary::u32le(data,pos+24+4*k);
        let hits = binary::u64le(data,pos+40+8*k);
        if hits == 0 { continue; }
        var i = 0;
        while i < targets.count && targets.ids[i] != id { i += 1; }
        if i == targets.count { targets.count += 1; }
        else if weights[i] >= hits { continue; }
        while i > 0 && (weights[i-1] < hits || (weights[i-1] == hits && targets.ids[i-1] > id)) {
            targets.ids[i] = targets.ids[i-1];
            weights[i] = weights[i-1];
            i -= 1;
        }
        targets.ids[i] = id;
        weights[i] = hits;
    }
    if targets.count == 0 {
        targets.ids[0] = binary::u32le(data,pos+16);
        weights[0] = binary::u64le(data,pos+8);
    }
    // Compute ceil(total * ratio) without overflowing a 64-bit counter.
    // Two or three candidates need >=16 calls and >=15% each, >=75% together.
    let minimum = (total/20)*3 + ((total%20)*3+19)/20;
    var needed = total-total/4;
    var count: i64 = 0;
    for i in targets.count {
        let hits = weights[i];
        if hits < 16 || hits < minimum { break; }
        needed = if hits >= needed { 0 } else { needed-hits };
        count += 1;
    }
    if count >= 2 && needed == 0 { targets.count = count; }
    else {
        let dominant = (total/5)*3 + ((total%5)*3+4)/5;
        targets.count = if weights[0] >= dominant && weights[0] <= total { 1 } else { 0 };
    }
    return targets;
}

root struct Pgo {
    tiered: bool = false,
    tier_start: i64 = 0,
    tier_timeout: u64 = 0,
    tier_bytes: u64[>..] = [],
    path: u8[>..] = [],
    small: bool = false,
    mixed: bool = false,
    hot: bool[>..] = [],
    hot_count: i64 = 0,
    preferred: ProfileTargets[>..] = [],
    order: u32[>..] = [],
    body_sites: i64[>..] = [],
    next_site: i64 = 0,
    sites_offset: i64 = 0,
    image: u8[>..] = [],
    edges: i64 = 0,
}

// Keep call-site numbering in module order even when emitting hot code first.
fn pgo_body(p: Pgo&, ordinal: i64) -> i64 {
    if p.order.len == 0 { return ordinal; }
    let bi = p.order[ordinal] as i64;
    p.next_site = p.body_sites[bi];
    return bi;
}

// Rust assigns conditional counters after fully expanding tiny counted
// loops. Expand the straight-line, zero-initialized i32 case in the same
// way. Require a single entry, no other writes to the limit counter and
// no indirect sites in the repeated region. Keep original instruction
// offsets and encode the removed br_if as a drop of the test value.
fn pgo_unroll(m: const wdec::Module&, bi: i64, steps: i64[>..]&) {
    let body = m.bodies[bi];
    let start = body.insns_start;
    let end = start + body.insns_len;
    if body.insns_len > 8192 { return; }
    var header = start;
    while header < end && m.insns[header].opcode != 3 {
        let op = m.insns[header].opcode;
        if (op < 0x1a && op != 0x10 && op != 0x11 && op != 0x14) || op == 0x1f || op >= 0xd0 { return; }
        header += 1;
    }
    if header == end || (m.insns[header].u64_val as! i64) != -64 { return; }
    var branch = header+1;
    while branch < end && m.insns[branch].opcode != 0x0d {
        let op = m.insns[branch].opcode;
        if (op < 0x1a && op != 0x10) || op == 0x1f || op >= 0xd0 || branch-header > 32 { return; }
        branch += 1;
    }
    if branch+1 >= end || branch-header < 7 || m.insns[branch].a != 0 ||
        m.insns[branch+1].opcode != 0x0b { return; }
    let code = m.insns[branch-6..branch];
    let index = code[0].a;
    let trips = code[4].a;
    if code[0].opcode != 0x20 || index < m.subtypes[m.functions[bi]].len1 ||
        code[1].opcode != 0x41 || code[1].a != 1 || code[2].opcode != 0x6a ||
        code[3].opcode != 0x22 || code[3].a != index ||
        code[4].opcode != 0x41 || trips < 1 || trips > 4 ||
        (code[5].opcode != 0x49 && code[5].opcode != 0x48) { return; }
    for i in start..branch-6 {
        let ins = m.insns[i];
        if (ins.opcode == 0x21 || ins.opcode == 0x22) && ins.a == index { return; }
    }
    for i in start..header { steps.push(i); }
    for _ in trips {
        for i in header+1..branch+1 { steps.push(i); }
    }
    for i in branch+2..end { steps.push(i); }
}

// Return the byte offset of the unaligned counter in this packed edge record.
fn pgo_edge(p: Pgo&, body: i64, src: i64, dst: i64) -> i64 {
    if p.edges >= 65536 || p.image.len + 20 > PGO_LIMIT - 4095 { return -1; }
    binary::write_u32le(p.image, body as u32);
    binary::write_u32le(p.image, src as u32);
    binary::write_u32le(p.image, dst as u32);
    let offset = p.image.len;
    binary::write_u64le(p.image, 0);
    p.edges += 1;
    for i in 4 { p.image[24 + i] = ((p.edges >> ((i * 8) as u32)) & 255) as u8; }
    return offset;
}

// Both native emitters number the entry block zero. Keep a label per
// structured control frame. A loop branch reaches its header, while a
// branch out of a block reaches the join after its end.
struct ProfileLabel {
    target: i64 = -1,
    alternative: i64 = -1,
    loop_header: bool = false,
}

root struct ProfileFlow {
    labels: ProfileLabel[>..<] = [],
    current: i64 = 0,
    next: i64 = 1,
    taken: i64 = -1,
    skipped: i64 = -1,
}

fn profile_next(flow: ProfileFlow&) -> i64 {
    flow.next += 1;
    return flow.next-1;
}

fn profile_control(p: Pgo&, flow: ProfileFlow&, bi: i64, op: u16, depth: u32) {
    if op == 2 || op == 0x1f {
        flow.labels.push(ProfileLabel {});
    } else if op == 3 {
        flow.current = profile_next(flow);
        flow.labels.push(ProfileLabel { target: flow.current, loop_header: true, .. });
    } else if op == 4 {
        let yes = profile_next(flow);
        let no = profile_next(flow);
        flow.taken = pgo_edge(p,bi,flow.current,yes);
        flow.skipped = pgo_edge(p,bi,flow.current,no);
        flow.current = yes;
        flow.labels.push(ProfileLabel { alternative: no, .. });
    } else if op == 5 {
        let i = flow.labels.len-1;
        flow.current = flow.labels[i].alternative;
        flow.labels[i].alternative = -1;
        if flow.labels[i].target < 0 {
            let join = profile_next(flow);
            flow.labels[i].target = join;
        }
    } else if op == 0x0b && flow.labels.len > 0 {
        let frame = flow.labels.pop();
        if frame.alternative >= 0 { flow.current = frame.alternative; }
        else if !frame.loop_header && frame.target >= 0 { flow.current = frame.target; }
    } else if op == 0x0d {
        let i = flow.labels.len-1-(depth as i64);
        var target: i64 = -1;
        if i >= 0 { target = flow.labels[i].target; }
        if target < 0 {
            target = profile_next(flow);
            if i >= 0 { flow.labels[i].target = target; }
        }
        let next = profile_next(flow);
        flow.taken = pgo_edge(p,bi,flow.current,target);
        flow.skipped = pgo_edge(p,bi,flow.current,next);
        flow.current = next;
    }
}

fn pgo_hash(raw: const u8[:]) -> u64 {
    var digest: u8[>..] = [];
    wrt::merkle256k(raw, digest);
    return binary::u64le(digest, 0);
}

struct ProfileCount {
    calls: u64,
    ordinal: u32,
}

struct ProfileEdge {
    body: u32,
    blocks: u64,
    pos: i64,
}

// Use definition counts only after pgo_prepare verifies the source hash,
// indirect sites and profile layout. Resolve ties in declaration order.
fn pgo_text_order(data: const u8[:], order: u32[>..]&) {
    let start: i64 = if data[..6] == "WTPGO2" { 40 } else { 32 };
    var counts: ProfileCount[>..] = [];
    for i in binary::u32le(data,8) as i64 {
        counts.push(ProfileCount { binary::u64le(data,start+8*i),i as u32 });
    }
    sort(counts) { x,y => x.calls > y.calls || (x.calls == y.calls && x.ordinal < y.ordinal) }
    for entry in counts { order.push(entry.ordinal); }
}

let PGO_LIMIT: i64 = 16777216;
let EDGE_LIMIT: i64 = 262144;

fn profile_hex(out: u8[>..]&, value: u64) {
    var width: i64 = 1;
    var n = value;
    while n > 15 { n >>= 4; width += 1; }
    wtype::append_hex_padded(out,value,width);
}

// Validate the file independently of the input module. On the CLI a
// malformed profile is reported even if the module could not be opened.
fn check_profile(data: const u8[:], msg: u8[>..]&) {
    if data.len < 8 {
        format(msg,"pgo: truncated header (",data.len," B < 8 B)");
        return;
    }
    let version = data[..6];
    let v2 = version == "WTPGO2";
    if data[6] != 0 || data[7] != 0 || (!v2 && version != "WTPGO1") {
        msg.append("pgo: invalid WTPGO1/WTPGO2 magic header");
        return;
    }
    let header: i64 = if v2 { 40 } else { 32 };
    if data.len < header {
        format(msg,"pgo: truncated ",version," header (",data.len," B < ",header," B)");
        return;
    }
    let count = binary::u32le(data,8) as i64;
    let sites = binary::u32le(data,12) as i64;
    let flags = if v2 { binary::u32le(data,28) as u64 } else { binary::u64le(data,24) };
    let reserved: u64 = if v2 { binary::u64le(data,32) } else { 0 };
    if flags != 0 || reserved != 0 {
        format(msg,"pgo: unsupported ",version," flags 0x");
        profile_hex(msg,flags);
        if v2 { msg.append(" / 0x"); profile_hex(msg,reserved); }
        return;
    }
    let edges: i64 = if v2 { binary::u32le(data,24) as i64 } else { 0 };
    if edges > EDGE_LIMIT {
        format(msg,"pgo: WTPGO2 edge count (",edges,") exceeds cap ",EDGE_LIMIT);
        return;
    }
    // Counts are u32 on disk. Widen them before computing any byte offsets.
    let size = header + count*8 + sites*(if v2 { 64 } else { 24 }) + edges*20;
    if size > PGO_LIMIT {
        if v2 { format(msg,"pgo: WTPGO2 profile (",size," B) exceeds cap ",PGO_LIMIT," B"); }
        else { format(msg,"pgo: profile buffer (",(size+4095)&~4095," B) exceeds cap ",PGO_LIMIT," B"); }
        return;
    }
    if data.len != size {
        format(msg,"pgo: ",version," size mismatch (got ",data.len," B, expected ",size,
            " B for n_defs=",count,", n_ci_sites=",sites);
        if v2 { format(msg,", n_edges=",edges); }
        msg.push(')');
        return;
    }
    if !v2 { return; } // Version 1 ignores the last four bytes of each site.
    var pos = header + count*8;
    for site in sites {
        let arms = binary::u32le(data,pos+20);
        if arms > 3 {
            format(msg,"pgo: WTPGO2 site ",site," n_targets=",arms," exceeds 3");
            return;
        }
        if binary::u32le(data,pos+36) != 0 {
            format(msg,"pgo: WTPGO2 site ",site," non-zero padding");
            return;
        }
        let total = binary::u64le(data,pos);
        for k in arms {
            let hits = binary::u64le(data,pos+40+k*8);
            if hits > total {
                format(msg,"pgo: WTPGO2 site ",site," target[",k,"] hits ",hits," > total_hits ",total);
                return;
            }
        }
        pos += 64;
    }
    // Retain original positions so a file with several errors reports
    // the first bad edge in file order, even after sorting for duplicates.
    var keys: ProfileEdge[>..] = [];
    var bad = data.len;
    for _ in edges {
        let bi = binary::u32le(data,pos);
        if bi >= count { bad = pos; break; }
        keys.push(ProfileEdge { bi,binary::u64le(data,pos+4),pos });
        pos += 20;
    }
    if keys.len > 1 {
        sort(keys) { x,y => x.body < y.body || (x.body == y.body && (x.blocks < y.blocks ||
            (x.blocks == y.blocks && x.pos < y.pos))) }
        for i in 1..keys.len {
            if keys[i].body == keys[i-1].body && keys[i].blocks == keys[i-1].blocks && keys[i].pos < bad {
                bad = keys[i].pos;
            }
        }
    }
    if bad < data.len {
        let bi = binary::u32le(data,bad);
        if bi >= count {
            format(msg,"pgo: WTPGO2 edge ",keys.len," func_bi=",bi," out of bounds for n_defs=",count);
        } else {
            format(msg,"pgo: WTPGO2 duplicate edge (",bi,", ",binary::u32le(data,bad+4),", ",binary::u32le(data,bad+8),")");
        }
    }
}

fn pgo_prepare(p: Pgo&, m: const wdec::Module&, raw: const u8[:], data: const u8[:]) -> bool {
    var msg: u8[>..] = [];
    if data.len > 0 { check_profile(data,msg); }
    if msg.len == 0 { bind_profile(p,m,raw,data,msg); }
    return msg.len == 0;
}

// Bind a validated profile to its module before using any counts as hints.
fn bind_profile(p: Pgo&, m: const wdec::Module&, raw: const u8[:], data: const u8[:], msg: u8[>..]&) {
    if p.path.len == 0 && data.len == 0 { return; }
    var sites: i64 = 0;
    for body in m.bodies {
        if data.len != 0 { p.body_sites.push(sites); }
        for ip in body.insns_start..body.insns_start + body.insns_len {
            let op = m.insns[ip].opcode;
            if op == 0x11 || op == 0x14 { sites += 1; }
        }
    }
    let count = m.bodies.len;
    let hash = pgo_hash(raw);
    if p.path.len != 0 {
        p.sites_offset = 40 + count * 8;
        let size = p.sites_offset + sites * 64;
        if size > PGO_LIMIT {
            format(msg,"pgo: WTPGO2 profile (",size," B) exceeds cap ",PGO_LIMIT," B");
            return;
        }
        p.image.append("WTPGO2");
        p.image.resize(8, 0);
        binary::write_u32le(p.image, count as u32);
        binary::write_u32le(p.image, sites as u32);
        binary::write_u64le(p.image, hash);
        p.image.resize(size, 0);
        return;
    }
    if binary::u64le(data,16) != hash {
        msg.append("pgo: profile module hash 0x");
        wtype::append_hex_padded(msg,binary::u64le(data,16),16);
        msg.append(" does not match wasm module 0x");
        wtype::append_hex_padded(msg,hash,16);
        return;
    }
    if binary::u32le(data,8) != count {
        format(msg,"pgo: profile n_defs (",binary::u32le(data,8),") does not match wasm module (",count,")");
        return;
    }
    if binary::u32le(data,12) != sites {
        format(msg,"pgo: profile n_ci_sites (",binary::u32le(data,12),") does not match wasm module (",sites,")");
        return;
    }
    let v2 = data[..6] == "WTPGO2";
    let edges: i64 = if v2 { binary::u32le(data,24) as i64 } else { 0 };
    let start: i64 = if v2 { 40 } else { 32 };
    let width: i64 = if v2 { 64 } else { 24 };
    var total: u64 = 0;
    for i in count {
        let n = binary::u64le(data, start + i * 8);
        if n > 0xffffffffffffffff - total { total = 0xffffffffffffffff; }
        else { total += n; }
    }
    let threshold = if total / 200 < 64 { 64 as u64 } else { total / 200 };
    for i in count { p.hot.push(binary::u64le(data, start + i * 8) >= threshold); }
    var pos = start + count * 8;
    for _ in sites {
        p.preferred.push(profile_targets(data,pos,v2));
        pos += width;
    }
    for _ in edges {
        let bi = binary::u32le(data,pos);
        if binary::u64le(data,pos+12) >= threshold { p.hot[bi] = true; }
        pos += 20;
    }
    for hot in p.hot { if hot { p.hot_count += 1; } }
}

fn read_pgo_file(path: const u8[:], build: bool, meta: const u8[:], data: u8[>..]&) {
    var msg: u8[>..]=[];
    var size: u64 = 0;
    for b in meta {
        if b < '0' || b > '9' { break; }
        size = size*10+(b-'0');
    }
    if size > (PGO_LIMIT as u64) {
        format(msg,"pgo: ",path," (",size," B) exceeds cap ",PGO_LIMIT," B");
    } else if meta=="nonregular" || is_dir(path) {
        format(msg,"pgo: ",path," must be a regular file");
    } else if !file_exists(path) || !read_file(path,data) {
        format(msg,"pgo: failed to open ",path,": No such file or directory (os error 2)");
    } else if data.len > PGO_LIMIT {
        format(msg,"pgo: ",path," (",data.len," B) exceeds cap ",PGO_LIMIT," B");
    } else { check_profile(data,msg); }
    if msg.len > 0 { option_error(build,1,msg); }
}
