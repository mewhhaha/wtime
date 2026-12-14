namespace waot;

import std;
import os;
import types.types;
import runtime.digest;

// Resolve the target for cache identity. Generated code currently uses the
// common instruction subset across all three profiles.
fn x64_profile(cpu: const u8[:]) -> i32 {
    if cpu == "native" {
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
    if !read_file(sidecar, expected) || (expected.len != 65 && expected.len != 76) || !read_file(path, artifact) { return false; }
    var digest: u8[>..] = [];
    sidecar_digest(artifact, digest);
    digest.push('\n');
    return digest == expected;
}

// The Linux launcher finishes publication with chmod and rename. Pass one
// opaque filename after the fixed fields so whitespace is always literal.
fn publish(path: const u8[:], artifact: const u8[:], cached: bool, stage: bool) -> bool {
    var dest: u8[>..] = [];
    dest.append(path);
    var token: u8[>..] = [];
    if stage {
        var nonce: u8[>..] = []; nonce.resize(16, 0);
        if !random_bytes(nonce) { return false; }
        for b in nonce { wtype::append_hex_padded(token, b, 2); }
        format(dest, ".stage-", token);
    }
    if !write_file_atomic(dest, artifact) { return false; }
    if cached {
        var sidecar: u8[>..] = [];
        format(sidecar, dest, ".sha256");
        var digest: u8[>..] = [];
        sidecar_digest(artifact, digest);
        digest.push('\n');
        if !write_file_atomic(sidecar, digest) {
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
