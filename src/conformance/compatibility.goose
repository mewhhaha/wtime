namespace wconf;

import std;
import binary;
import runtime.numeric;

// Source identities must match the reference runner exactly, including
// comments and whitespace. The locked inputs are never edited.
fn script_sha256(src: const u8[:], out: u8[>..]&) {
    let k: u32[>..] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    var state: u32[>..] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                            0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    var data: u8[>..] = [];
    data.append(src);
    data.push(0x80);
    while data.len % 64 != 56 { data.push(0); }
    binary::write_u64be(data, (src.len as u64) * 8);
    var w: u32[>..] = [];
    w.resize(64, 0);
    for chunk in 0..(data.len / 64) {
        for i in 0..16 { w[i] = binary::u32be(data, chunk * 64 + i * 4); }
        for i in 16..64 {
            let x = w[i - 15];
            let y = w[i - 2];
            let s0 = wrt::rotr32(x, 7) ^ wrt::rotr32(x, 18) ^ (x >> 3);
            let s1 = wrt::rotr32(y, 17) ^ wrt::rotr32(y, 19) ^ (y >> 10);
            w[i] = w[i - 16] + s0 + w[i - 7] + s1;
        }
        var a = state[0]; var b = state[1]; var c = state[2]; var d = state[3];
        var e = state[4]; var f = state[5]; var g = state[6]; var h = state[7];
        for i in 0..64 {
            let s1 = wrt::rotr32(e, 6) ^ wrt::rotr32(e, 11) ^ wrt::rotr32(e, 25);
            let ch = (e & f) ^ ((~e) & g);
            let t1 = h + s1 + ch + k[i] + w[i];
            let s0 = wrt::rotr32(a, 2) ^ wrt::rotr32(a, 13) ^ wrt::rotr32(a, 22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            h = g; g = f; f = e; e = d + t1;
            d = c; c = b; b = a; a = t1 + s0 + maj;
        }
        state[0] += a; state[1] += b; state[2] += c; state[3] += d;
        state[4] += e; state[5] += f; state[6] += g; state[7] += h;
    }
    let hex = "0123456789abcdef";
    for word in state {
        for i in 0..8 { out.push(hex[(word >> ((7 - i) * 4)) & 15]); }
    }
}

// Matches the revisions in Rust v0.15.0 tools/wtime-conformance/src/script.rs.
// Every revised assertion still executes and must pass its current expectation.
enum Expectation {
    Original,
    Compile,
    Validation,
    TableWrite,
    MemoryWrite,
}

fn current_expectation(hash: const u8[:], offset: i64, legacy: bool, switching: bool) -> Expectation {
    // With stack switching, tags may have results.
    if switching && hash == "15a8c36165de51b8d006f5d2afb3a6e9b69ea4d9915451c86a1a62b74843957f"
        && (offset == 271 || offset == 349) { return Expectation.Compile; }
    if !legacy { return Expectation.Original; }
    if hash == "ac1071bbc99e1885db61fdc4fe5dc85b9c9173fc57d06b065124fb42b399560a" {
        // Reserved bytes became indices, and padded u32 encodings are legal.
        if offset == 2557 || offset == 5329 || offset == 8254 { return Expectation.Validation; }
        if offset == 5964 || offset == 6566 || offset == 7114 || offset == 7662
            || offset == 8843 || offset == 9399 || offset == 9901 || offset == 10403 { return Expectation.Compile; }
    }
    // A polymorphic unreachable operand stack now validates.
    if hash == "572b32f9ed9b29385b9150a68115946049d79c85d4b5ac494237d23cba0fac3f"
        && offset == 13566 { return Expectation.Compile; }
    // Instantiation leaves prior writes visible when a later segment traps.
    if hash == "4428e0ebb12381a510162708397e8cd8a5cfb98991503c27b8e8ff1e150ec264" {
        if offset == 7508 || offset == 7817 { return Expectation.TableWrite; }
        if offset == 10371 || offset == 10648 { return Expectation.MemoryWrite; }
    }
    return Expectation.Original;
}
