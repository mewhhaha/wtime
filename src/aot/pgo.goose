namespace waot;

import std;
import os;
import aot.options;
import types.types;
import binary;
import decode.module;
import runtime.digest;

root struct Pgo {
    path: u8[>..] = [],
    mixed: bool = false,
    hot: bool[>..] = [],
    hot_count: i64 = 0,
    preferred: i64[>..] = [],
    next_site: i64 = 0,
    sites_offset: i64 = 0,
    image: u8[>..] = [],
    edges: i64 = 0,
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

// Decode only after checking the whole bounded layout. Counter values are
// hints. Code emission independently checks the module's actual signatures.
fn pgo_prepare(p: Pgo&, m: const wdec::Module&, raw: const u8[:], data: const u8[:]) -> bool {
    if p.path.len == 0 && data.len == 0 { return true; }
    var sites: i64 = 0;
    for body in m.bodies {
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
        if size > 16777216 { return false; }
        p.image.append("WTPGO2");
        p.image.resize(8, 0);
        binary::write_u32le(p.image, count as u32);
        binary::write_u32le(p.image, sites as u32);
        binary::write_u64le(p.image, hash);
        p.image.resize(size, 0);
        return true;
    }
    if data.len < 32 || data.len > 16777216 || data[6] != 0 || data[7] != 0 { return false; }
    let v2 = data[..6] == "WTPGO2";
    if !v2 && data[..6] != "WTPGO1" { return false; }
    if binary::u32le(data, 8) != count || binary::u32le(data, 12) != sites || binary::u64le(data, 16) != hash { return false; }
    var edges: i64 = 0;
    var start: i64 = 32;
    var width: i64 = 24;
    if v2 {
        start = 40;
        width = 64;
        if data.len < start || binary::u32le(data, 28) != 0 || binary::u64le(data, 32) != 0 { return false; }
        edges = binary::u32le(data, 24);
        if edges > 262144 { return false; }
    } else if binary::u64le(data, 24) != 0 { return false; }
    if data.len != start + count * 8 + sites * width + edges * 20 { return false; }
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
        let hits = binary::u64le(data, pos);
        let top = binary::u64le(data, pos + 8);
        let target = binary::u32le(data, pos + 16);
        let arms = binary::u32le(data, pos + 20);
        if v2 {
            if arms > 3 || binary::u32le(data, pos + 36) != 0 { return false; }
            for i in arms {
                if binary::u64le(data, pos + 40 + i * 8) > hits { return false; }
            }
        } // WTPGO1 treats the last four bytes as padding.
        let minimum = (hits / 5) * 3 + ((hits % 5) * 3 + 4) / 5;
        if hits >= 64 && top >= minimum && top <= hits && target < wdec::mod_total_funcs(m) {
            p.preferred.push(target);
        } else { p.preferred.push(-1); }
        pos += width;
    }
    var keys: ProfileEdge[>..] = [];
    for _ in edges {
        let bi = binary::u32le(data, pos);
        if bi >= count { return false; }
        keys.push(ProfileEdge { bi,binary::u64le(data,pos+4) });
        if binary::u64le(data, pos + 12) >= threshold { p.hot[bi] = true; }
        pos += 20;
    }
    if keys.len > 1 {
        sort(keys) { x,y => x.body < y.body || (x.body == y.body && x.blocks < y.blocks) }
        for i in 1..keys.len {
            if keys[i].body == keys[i-1].body && keys[i].blocks == keys[i-1].blocks { return false; }
        }
    }
    for hot in p.hot { if hot { p.hot_count += 1; } }
    return true;
}

fn read_pgo_file(path: const u8[:], build: bool, data: u8[>..]&) {
    var msg: u8[>..]=[];
    if is_dir(path) {
        format(msg,"pgo: ",path," must be a regular file");
    } else if !file_exists(path) || !read_file(path,data) {
        format(msg,"pgo: failed to open ",path,": No such file or directory (os error 2)");
    } else if data.len>16777216 {
        format(msg,"pgo: ",path," (",data.len," B) exceeds cap 16777216 B");
    } else if data.len<8 {
        format(msg,"pgo: truncated header (",data.len," B < 8 B)");
    } else if data[6]!=0 || data[7]!=0 || (data[..6]!="WTPGO1" && data[..6]!="WTPGO2") {
        msg.append("pgo: invalid WTPGO1/WTPGO2 magic header");
    } else {
        let v2=data[..6]=="WTPGO2";
        let size:i64=if v2 { 40 } else { 32 };
        if data.len<size {
            format(msg,"pgo: truncated ",data[..6]," header (",data.len," B < ",size," B)");
        }
    }
    if msg.len>0 { option_error(build,1,msg); }
}
