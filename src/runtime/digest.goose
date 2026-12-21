namespace wrt;

import std;
import binary;

const SHA256_K: u32[64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_pair(part1: const u8[:], part2: const u8[:], out: u8[>..]&) {
    var h0: u32 = 0x6a09e667; var h1: u32 = 0xbb67ae85;
    var h2: u32 = 0x3c6ef372; var h3: u32 = 0xa54ff53a;
    var h4: u32 = 0x510e527f; var h5: u32 = 0x9b05688c;
    var h6: u32 = 0x1f83d9ab; var h7: u32 = 0x5be0cd19;
    var w: u32[64] = [0; 64];
    var tail: u8[128] = [0; 128];
    var tlen: i64 = 0;
    var at1: i64 = 0;
    var at2: i64 = 0;
    var phase: i64 = 0;

    loop {
        var mode: i64 = 0; // 0=part1, 1=part2, 2=tail
        var off: i64 = 0;
        if phase == 0 {
            if at1 + 64 <= part1.len {
                mode = 0; off = at1; at1 += 64;
            } else {
                while at1 < part1.len { tail[tlen] = part1[at1]; tlen += 1; at1 += 1; }
                phase = 1;
                continue;
            }
        } else if phase == 1 {
            if tlen > 0 && part2.len > 0 {
                while tlen < 64 && at2 < part2.len { tail[tlen] = part2[at2]; tlen += 1; at2 += 1; }
                if tlen == 64 {
                    mode = 2; off = 0; tlen = 0; phase = 2;
                } else {
                    phase = 3;
                    continue;
                }
            } else {
                phase = 2;
                continue;
            }
        } else if phase == 2 {
            if at2 + 64 <= part2.len {
                mode = 1; off = at2; at2 += 64;
            } else {
                while at2 < part2.len { tail[tlen] = part2[at2]; tlen += 1; at2 += 1; }
                phase = 3;
                continue;
            }
        } else if phase == 3 {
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
            mode = 2; off = 0;
            phase = if final_len == 128 { 4 } else { 5 };
        } else if phase == 4 {
            mode = 2; off = 64; phase = 5;
        } else {
            break;
        }

        var p = off;
        if mode == 0 {
            for i in 0..16 {
                w[i] = ((part1[p] as u32) << 24) | ((part1[p + 1] as u32) << 16)
                     | ((part1[p + 2] as u32) << 8) | (part1[p + 3] as u32);
                p += 4;
            }
        } else if mode == 1 {
            for i in 0..16 {
                w[i] = ((part2[p] as u32) << 24) | ((part2[p + 1] as u32) << 16)
                     | ((part2[p + 2] as u32) << 8) | (part2[p + 3] as u32);
                p += 4;
            }
        } else {
            for i in 0..16 {
                w[i] = ((tail[p] as u32) << 24) | ((tail[p + 1] as u32) << 16)
                     | ((tail[p + 2] as u32) << 8) | (tail[p + 3] as u32);
                p += 4;
            }
        }
        for i in 16..64 {
            let x = w[i - 15];
            let y = w[i - 2];
            let s0 = ((x >> 7) | (x << 25)) ^ ((x >> 18) | (x << 14)) ^ (x >> 3);
            let s1 = ((y >> 17) | (y << 15)) ^ ((y >> 19) | (y << 13)) ^ (y >> 10);
            w[i] = w[i - 16] + s0 + w[i - 7] + s1;
        }
        var a = h0; var b = h1; var c = h2; var d = h3;
        var e = h4; var f = h5; var g = h6; var h = h7;
        var r: i64 = 0;
        while r < 64 {
            var t: u32 = h + (((e >> 6) | (e << 26)) ^ ((e >> 11) | (e << 21)) ^ ((e >> 25) | (e << 7)))
                + (g ^ (e & (f ^ g))) + SHA256_K[r] + w[r];
            d += t;
            h = t + (((a >> 2) | (a << 30)) ^ ((a >> 13) | (a << 19)) ^ ((a >> 22) | (a << 10)))
                + ((a & b) | (c & (a | b)));

            t = g + (((d >> 6) | (d << 26)) ^ ((d >> 11) | (d << 21)) ^ ((d >> 25) | (d << 7)))
                + (f ^ (d & (e ^ f))) + SHA256_K[r + 1] + w[r + 1];
            c += t;
            g = t + (((h >> 2) | (h << 30)) ^ ((h >> 13) | (h << 19)) ^ ((h >> 22) | (h << 10)))
                + ((h & a) | (b & (h | a)));

            t = f + (((c >> 6) | (c << 26)) ^ ((c >> 11) | (c << 21)) ^ ((c >> 25) | (c << 7)))
                + (e ^ (c & (d ^ e))) + SHA256_K[r + 2] + w[r + 2];
            b += t;
            f = t + (((g >> 2) | (g << 30)) ^ ((g >> 13) | (g << 19)) ^ ((g >> 22) | (g << 10)))
                + ((g & h) | (a & (g | h)));

            t = e + (((b >> 6) | (b << 26)) ^ ((b >> 11) | (b << 21)) ^ ((b >> 25) | (b << 7)))
                + (d ^ (b & (c ^ d))) + SHA256_K[r + 3] + w[r + 3];
            a += t;
            e = t + (((f >> 2) | (f << 30)) ^ ((f >> 13) | (f << 19)) ^ ((f >> 22) | (f << 10)))
                + ((f & g) | (h & (f | g)));

            t = d + (((a >> 6) | (a << 26)) ^ ((a >> 11) | (a << 21)) ^ ((a >> 25) | (a << 7)))
                + (c ^ (a & (b ^ c))) + SHA256_K[r + 4] + w[r + 4];
            h += t;
            d = t + (((e >> 2) | (e << 30)) ^ ((e >> 13) | (e << 19)) ^ ((e >> 22) | (e << 10)))
                + ((e & f) | (g & (e | f)));

            t = c + (((h >> 6) | (h << 26)) ^ ((h >> 11) | (h << 21)) ^ ((h >> 25) | (h << 7)))
                + (b ^ (h & (a ^ b))) + SHA256_K[r + 5] + w[r + 5];
            g += t;
            c = t + (((d >> 2) | (d << 30)) ^ ((d >> 13) | (d << 19)) ^ ((d >> 22) | (d << 10)))
                + ((d & e) | (f & (d | e)));

            t = b + (((g >> 6) | (g << 26)) ^ ((g >> 11) | (g << 21)) ^ ((g >> 25) | (g << 7)))
                + (a ^ (g & (h ^ a))) + SHA256_K[r + 6] + w[r + 6];
            f += t;
            b = t + (((c >> 2) | (c << 30)) ^ ((c >> 13) | (c << 19)) ^ ((c >> 22) | (c << 10)))
                + ((c & d) | (e & (c | d)));

            t = a + (((f >> 6) | (f << 26)) ^ ((f >> 11) | (f << 21)) ^ ((f >> 25) | (f << 7)))
                + (h ^ (f & (g ^ h))) + SHA256_K[r + 7] + w[r + 7];
            e += t;
            a = t + (((b >> 2) | (b << 30)) ^ ((b >> 13) | (b << 19)) ^ ((b >> 22) | (b << 10)))
                + ((b & c) | (d & (b | c)));

            r += 8;
        }
        h0 += a; h1 += b; h2 += c; h3 += d;
        h4 += e; h5 += f; h6 += g; h7 += h;
    }

    binary::write_u32be(out, h0); binary::write_u32be(out, h1);
    binary::write_u32be(out, h2); binary::write_u32be(out, h3);
    binary::write_u32be(out, h4); binary::write_u32be(out, h5);
    binary::write_u32be(out, h6); binary::write_u32be(out, h7);
}

fn sha256(src: const u8[:], out: u8[>..]&) {
    sha256_pair(src, [], out);
}

fn digest_hex(digest: const u8[:], out: u8[>..]&) {
    let hex = "0123456789abcdef";
    for b in digest { out.push(hex[b >> 4]); out.push(hex[b & 15]); }
}

fn sha256_hex(src: const u8[:], out: u8[>..]&) {
    var digest: u8[>..] = [];
    sha256_pair(src, [], digest);
    digest_hex(digest, out);
}

fn sha256_pair_hex(part1: const u8[:], part2: const u8[:], out: u8[>..]&) {
    var digest: u8[>..] = [];
    sha256_pair(part1, part2, digest);
    digest_hex(digest, out);
}

// Rust wtime binds profiles and large artifact sidecars to an ordered
// tree of 256 KiB leaves. Even a single leaf gets the domain and length.
fn merkle256k(src: const u8[:], out: u8[>..]&) {
    var root: u8[>..] = [];
    root.append("WTIME-MERKLE256K-1");
    binary::write_u64le(root, src.len as u64);
    var at: i64 = 0;
    while true {
        let end = if at + 262144 < src.len { at + 262144 } else { src.len };
        sha256(src[at..end], root);
        if end == src.len { break; }
        at = end;
    }
    sha256(root, out);
}
