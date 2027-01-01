namespace waot;

import std;
import os;
import binary;
import wasi.tool_files;
import types.types;
import types.parallel;
import runtime.digest;

const MERKLE_JOB: i64 = 0x40000000;
const ENTRY_JOB: i64 = 0x50000000;

fn merkle256k_worker(slot: i64, total: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    out.clear();
    if input.len <= 0 || total <= 0 { return false; }
    let nleaves = (input.len + 262143) / 262144;
    let start = (slot * nleaves) / total;
    let end = ((slot + 1) * nleaves) / total;
    for li in start..end {
        let lo = li * 262144;
        let hi = if lo + 262144 < input.len { lo + 262144 } else { input.len };
        sha256_pair_fast(input[lo..hi], [], out);
    }
    return true;
}

// Cache keys, instruction selection and entry checks share this profile.
fn x64_profile(cpu: const u8[:]) -> i32 {
    if cpu == "native" {
        let mask = wpath::host_cpu_mask();
        if mask >= 0 {
            if (mask & 7) != 7 { return 2; }
            if (mask & 15) != 15 { return 3; }
            return 4;
        }
        var flags: u8[>..] = [];
        if !env("WTIME_HOST_FLAGS", flags) { return 2; }
        flags.push(' ');
        // Linux reports LZCNT as ABM.
        if (find(flags, " abm ") < 0 && find(flags, " lzcnt ") < 0) ||
            find(flags, " bmi1 ") < 0 || find(flags, " bmi2 ") < 0 || find(flags, " avx2 ") < 0 { return 2; }
        if find(flags, " avx512f ") < 0 || find(flags, " avx512dq ") < 0 ||
            find(flags, " avx512bw ") < 0 || find(flags, " avx512vl ") < 0 { return 3; }
        return 4;
    }
    if cpu == "generic" || cpu == "x86-64-v2" { return 2; }
    if cpu == "x86-64-v3" || cpu == "haswell" || cpu == "broadwell" ||
        cpu == "skylake" || cpu == "alderlake" || cpu == "raptorlake" { return 3; }
    if cpu == "x86-64-v4" || cpu == "skylake-avx512" || cpu == "cascadelake" ||
        cpu == "cooperlake" || cpu == "cannonlake" || cpu == "icelake-client" ||
        cpu == "icelake-server" || cpu == "tigerlake" || cpu == "rocketlake" ||
        cpu == "sapphirerapids" || cpu == "emeraldrapids" || cpu == "graniterapids" { return 4; }
    if cpu.len > 5 && cpu[..5] == "znver" {
        var n: u64 = 0;
        for b in cpu[5..] {
            if b < '0' || b > '9' { return 0; }
            if n <= 0xffffffff { n = n * 10 + (b - '0'); }
        }
        if n >= 4 && n <= 0xffffffff { return 4; }
        return 3;
    }
    return 0;
}

fn sha256_pair_fast(part1: const u8[:], part2: const u8[:], out: u8[>..]&) {
    if !wpath::NATIVE_HOST || part1.len + part2.len < 64 {
        wrt::sha256_pair(part1, part2, out);
        return;
    }
    var st: u8[32] = [0; 32];
    let iv = "\x67\xe6\x09\x6a\x85\xae\x67\xbb\x72\xf3\x6e\x3c\x3a\xf5\x4f\xa5\x7f\x52\x0e\x51\x8c\x68\x05\x9b\xab\xd9\x83\x1f\x19\xcd\xe0\x5b";
    for i in 0..32 { st[i] = iv[i]; }
    var hw_checked = false;
    let n1 = part1.len & ~63;
    if n1 > 0 {
        if !wpath::host_sha256_blocks(st, part1[..n1]) {
            wrt::sha256_pair(part1, part2, out);
            return;
        }
        hw_checked = true;
    }
    var tail: u8[128] = [0; 128];
    var tlen: i64 = 0;
    for i in n1..part1.len { tail[tlen] = part1[i]; tlen += 1; }
    var at2: i64 = 0;
    if tlen > 0 {
        while tlen < 64 && at2 < part2.len { tail[tlen] = part2[at2]; tlen += 1; at2 += 1; }
        if tlen == 64 {
            if !wpath::host_sha256_blocks(st, tail[..64]) {
                wrt::sha256_pair(part1, part2, out);
                return;
            }
            hw_checked = true;
            tlen = 0;
        }
    }
    let rem2 = part2.len - at2;
    let n2 = rem2 & ~63;
    if n2 > 0 {
        if !wpath::host_sha256_blocks(st, part2[at2..at2 + n2]) {
            wrt::sha256_pair(part1, part2, out);
            return;
        }
        hw_checked = true;
        at2 += n2;
    }
    for i in at2..part2.len { tail[tlen] = part2[i]; tlen += 1; }
    tail[tlen] = 0x80;
    tlen += 1;
    let final_len: i64 = if tlen <= 56 { 64 } else { 128 };
    while tlen < final_len - 8 { tail[tlen] = 0; tlen += 1; }
    let bits: u64 = ((part1.len as u64) + (part2.len as u64)) * 8;
    tail[final_len - 8] = (bits >> 56) as! u8;
    tail[final_len - 7] = (bits >> 48) as! u8;
    tail[final_len - 6] = (bits >> 40) as! u8;
    tail[final_len - 5] = (bits >> 32) as! u8;
    tail[final_len - 4] = (bits >> 24) as! u8;
    tail[final_len - 3] = (bits >> 16) as! u8;
    tail[final_len - 2] = (bits >> 8) as! u8;
    tail[final_len - 1] = bits as! u8;
    if !wpath::host_sha256_blocks(st, tail[..final_len]) {
        if !hw_checked {
            wrt::sha256_pair(part1, part2, out);
            return;
        }
    }
    for i in 0..8 { binary::write_u32be(out, binary::u32le(st, i * 4)); }
}

fn sha256_pair_fast_hex(part1: const u8[:], part2: const u8[:], out: u8[>..]&) {
    var digest: u8[>..] = [];
    sha256_pair_fast(part1, part2, digest);
    wrt::digest_hex(digest, out);
}

fn merkle256k_fast(src: const u8[:], out: u8[>..]&) {
    if !wpath::NATIVE_HOST { wrt::merkle256k(src, out); return; }
    var root: u8[>..] = [];
    root.append("WTIME-MERKLE256K-1");
    binary::write_u64le(root, src.len as u64);
    var at: i64 = 0;
    while true {
        let end = if at + 262144 < src.len { at + 262144 } else { src.len };
        sha256_pair_fast(src[at..end], [], root);
        if end == src.len { break; }
        at = end;
    }
    sha256_pair_fast(root, [], out);
}

fn sidecar_digest(artifact: const u8[:], digest: u8[>..]&, allow_parallel: bool = false) {
    if artifact.len <= 262144 { sha256_pair_fast_hex(artifact, [], digest); return; }
    var root: u8[>..] = [];
    // Only parallelize very large artifacts (>= 8 MiB) where leaf hashing outweighs worker input copy.
    if allow_parallel && artifact.len >= 8388608 {
        let nleaves = (artifact.len + 262143) / 262144;
        let avail = wtype::map_available();
        if nleaves >= 2 && avail >= 2 {
            var lanes = if nleaves < avail { nleaves } else { avail };
            if lanes > 8 { lanes = 8; }
            var workers: i64[>..] = [];
            let handle = wtype::spawn_blob_workers(artifact, MERKLE_JOB, lanes, workers);
            if handle > 0 {
                var tree: u8[>..] = [];
                tree.append("WTIME-MERKLE256K-1");
                binary::write_u64le(tree, artifact.len as u64);
                var leaf0: u8[>..] = [];
                var ok = merkle256k_worker(0, lanes, artifact, MERKLE_JOB, leaf0);
                let joined = wtype::join_blob_workers(workers);
                ok = ok && joined;
                if ok { tree.append(leaf0); }
                for slot in 1..lanes {
                    if !ok { break; }
                    let expected = (((slot + 1) * nleaves) / lanes - (slot * nleaves) / lanes) * 32;
                    let sz = wtype::blob_take(tree, handle, slot);
                    if sz != expected { ok = false; break; }
                }
                let _ = wtype::blob_close(handle);
                if ok && tree.len == 26 + nleaves * 32 {
                    sha256_pair_fast(tree, [], root);
                    digest.append("merkle256k:");
                    wrt::digest_hex(root, digest);
                    return;
                }
            }
        }
    }
    merkle256k_fast(artifact, root);
    digest.append("merkle256k:");
    wrt::digest_hex(root, digest);
}

// The input holds the lengths of the directory and the key, then the directory, the key and the file name.
fn cache_entry_worker(slot: i64, total: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    let _ = tag;
    out.clear();
    if input.len < 8 { return false; }
    let key = 8 + (binary::u32le(input, 0) as i64);
    let name = key + (binary::u32le(input, 4) as i64);
    if name > input.len || total <= 0 { return false; }
    return wpath::cache_entry_leaves(input[8..key], input[key..name], input[name..], slot, total, out) > 0;
}

// Checks a large cache entry on several threads, each of which reads its own share of the file. False means that the
// caller has to check it: the entry is small or wrong, or there is only one processor.
fn cache_entry_intact(dir: const u8[:], key: const u8[:], name: const u8[:]) -> bool {
    var expected: u8[>..] = [];
    let size = wpath::cache_entry_leaves(dir, key, name, 0, 0, expected);
    if size < 2097152 || expected.len != 76 { return false; }
    let nleaves = (size + 262143) / 262144;
    var lanes = wtype::map_available();
    if lanes > 8 { lanes = 8; }
    if lanes > nleaves / 4 { lanes = nleaves / 4; }
    if lanes < 2 { return false; }
    var input: u8[>..] = [];
    binary::write_u32le(input, dir.len as u32);
    binary::write_u32le(input, key.len as u32);
    input.append(dir);
    input.append(key);
    input.append(name);
    var workers: i64[>..] = [];
    let handle = wtype::spawn_blob_workers(input, ENTRY_JOB, lanes, workers);
    if handle <= 0 { return false; }
    var tree: u8[>..] = [];
    tree.append("WTIME-MERKLE256K-1");
    binary::write_u64le(tree, size as u64);
    var own: u8[>..] = [];
    var ok = cache_entry_worker(0, lanes, input, ENTRY_JOB, own);
    let joined = wtype::join_blob_workers(workers);
    ok = ok && joined;
    tree.append(own);
    for slot in 1..lanes {
        if ok && wtype::blob_take(tree, handle, slot) <= 0 { ok = false; }
    }
    let _ = wtype::blob_close(handle);
    if !ok || tree.len != 26 + nleaves * 32 { return false; }
    var root: u8[>..] = [];
    sha256_pair_fast(tree, [], root);
    var digest: u8[>..] = [];
    digest.append("merkle256k:");
    wrt::digest_hex(root, digest);
    digest.push('\n');
    return digest == expected;
}

fn cache_hit(path: const u8[:]) -> bool {
    var sidecar: u8[>..] = [];
    format(sidecar, path, ".sha256");
    var expected: u8[>..] = [];
    var artifact: u8[>..] = [];
    if !file_exists(sidecar) || !file_exists(path) { return false; }
    if wpath::DESKTOP {
        var size: u64 = 0;
        if wpath::read_regular(sidecar,76,expected,size) != 0 ||
            (expected.len != 65 && expected.len != 76) ||
            wpath::read_regular(path,2147483647,artifact,size) != 0 || artifact.len == 0 { return false; }
    } else if !read_file(sidecar,expected) || (expected.len != 65 && expected.len != 76) ||
              !read_file(path,artifact) { return false; }
    var digest: u8[>..] = [];
    sidecar_digest(artifact, digest);
    digest.push('\n');
    return digest == expected;
}

// The Linux launcher finishes publication with chmod and rename. Pass one
// opaque filename after the fixed fields so whitespace is always literal.
fn publish(path: const u8[:], artifact: const u8[:], cached: bool, stage: bool) -> bool {
    if !cached && !stage {
        // Direct -o output uses atomic temp-write + rename without fsync,
        // matching Rust wtime-aot's publication path while preserving dest on failure.
        if path.len <= 460 {
            var buf: u8[512] = [0; 512];
            for i in 0..path.len { buf[i] = path[i]; }
            var n = path.len;
            buf[n] = '.'; buf[n + 1] = 't'; buf[n + 2] = 'm'; buf[n + 3] = 'p'; buf[n + 4] = '.';
            n += 5;
            var ts = clock_ns() as! u64;
            var digits: u8[24] = [0; 24];
            var nd: i64 = 0;
            if ts == 0 { digits[0] = '0'; nd = 1; }
            else {
                while ts > 0 { digits[nd] = (('0' as u64) + (ts % 10)) as! u8; ts /= 10; nd += 1; }
            }
            while nd > 0 { nd -= 1; buf[n] = digits[nd]; n += 1; }
            let tmp = buf[..n];
            if !write_file(tmp, artifact) { return false; }
            if !rename_file(tmp, path) {
                let _ = delete_file(tmp);
                return false;
            }
            return true;
        }
        var tmp: u8[>..] = [];
        format(tmp, path, ".tmp.", clock_ns());
        if !write_file(tmp, artifact) { return false; }
        if !rename_file(tmp, path) {
            let _ = delete_file(tmp);
            return false;
        }
        return true;
    }
    var dest: u8[>..] = [];
    dest.append(path);
    var token: u8[>..] = [];
    if stage {
        var nonce: u8[>..] = []; nonce.resize(16, 0);
        if !random_bytes(nonce) { return false; }
        for b in nonce { wtype::append_hex_padded(token, b, 2); }
        format(dest, ".stage-", token);
    }
    if !wpath::replace_file(dest,artifact,true) { return false; }
    if cached {
        var sidecar: u8[>..] = [];
        format(sidecar, dest, ".sha256");
        var digest: u8[>..] = [];
        sidecar_digest(artifact, digest);
        digest.push('\n');
        if !wpath::replace_file(sidecar, digest) {
            if stage { let _ = delete_file(dest); }
            return false;
        }
    }
    var reply: u8[>..] = [];
    if stage {
        format(reply, if cached { "cache " } else { "native " }, token, " ", path);
    } else if cached {
        format(reply, path, "\n");
    }
    write_stdout(reply);
    return true;
}
