namespace waot;

import std;
import os;
import wasi.tool_files;
import types.types;
import runtime.digest;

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

fn sidecar_digest(artifact: const u8[:], digest: u8[>..]&) {
    if artifact.len <= 262144 { wrt::sha256_hex(artifact, digest); return; }
    var root: u8[>..] = [];
    wrt::merkle256k(artifact, root);
    digest.append("merkle256k:");
    wrt::digest_hex(root, digest);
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
