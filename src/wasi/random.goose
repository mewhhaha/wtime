namespace wwasi;

import std;
import binary;
import runtime.store;
import component.linker;
import component.error;
import wasi.clock;

let P2_RANDOM_BYTES: u32 = 32;
let P2_RANDOM_WORD: u32 = 33;
let P2_INSECURE_BYTES: u32 = 34;
let P2_INSECURE_WORD: u32 = 35;
let P2_INSECURE_SEED: u32 = 36;
let MAX_RANDOM_BYTES: u64 = 16777216;

fn add_random(l: wcomp::ComponentLinker&, bytes: i64, pair: i64&, preview3: bool = false) -> wcomp::ComponentError {
    let size: i64[1] = [wcomp::U64];
    let unit: i64[0] = [];
    for i in 2 {
        let group = wcomp::linker_instance(l, 0,
            if preview3 {
                if i == 0 { "wasi:random/random@0.3.0" } else { "wasi:random/insecure@0.3.0" }
            } else if i == 0 { "wasi:random/random@0.2.0" } else { "wasi:random/insecure@0.2.0" });
        let get_bytes = wcomp::linker_func(l, group,
            if i == 0 { "get-random-bytes" } else { "get-insecure-random-bytes" },
            size, bytes, if i == 0 { P2_RANDOM_BYTES } else { P2_INSECURE_BYTES });
        if get_bytes.kind != wcomp::ComponentErrorKind.None { return get_bytes; }
        let get_word = wcomp::linker_func(l, group,
            if i == 0 { "get-random-u64" } else { "get-insecure-random-u64" },
            unit, wcomp::U64, if i == 0 { P2_RANDOM_WORD } else { P2_INSECURE_WORD });
        if get_word.kind != wcomp::ComponentErrorKind.None { return get_word; }
    }
    let seed = wcomp::linker_instance(l, 0, if preview3 { "wasi:random/insecure-seed@0.3.0" } else { "wasi:random/insecure-seed@0.2.0" });
    let start = l.fields.len;
    for _ in 2 { l.fields.push(wcomp::TypeField { ty: wcomp::U64, .. }); }
    pair = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6f, first: start, end: l.fields.len, .. });
    return wcomp::linker_func(l, seed, if preview3 { "get-insecure-seed" } else { "insecure-seed" }, unit, pair, P2_INSECURE_SEED);
}

fn random_error() -> wcomp::ComponentError {
    return wcomp::canon_error("random_get failed: Io");
}

// Preview 2's insecure stream mixes the old state and then increments.
// The Store's deterministic source increments before mixing.
fn insecure_word(s: wrt::Store&) -> u64 {
    let value = splitmix64(s.wasi_insecure_state);
    s.wasi_insecure_state += 0x9e3779b97f4a7c15;
    return value;
}

fn p2_random(s: wrt::Store&, inst: wcomp::ComponentInstance&, bytes: i64, pair: i64,
    id: u32, args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if id == P2_INSECURE_SEED {
        if !s.wasi_has_seed_pair {
            var raw: u8[16] = [0; 16];
            if !wasi_random_fill(s, raw) { return random_error(); }
            for i in 2 {
                let v, _ = binary::read_u64le(raw, i*8);
                s.wasi_seed_pair[i] = v;
            }
            s.wasi_has_seed_pair = true;
        }
        result = wcomp::ComponentVal { ty: pair, length: 2, first: inst.children.len, .. };
        for v in s.wasi_seed_pair { inst.children.push(wcomp::ComponentVal { ty: wcomp::U64, bits: v, .. }); }
        return wcomp::ComponentError {};
    }
    let weak = id == P2_INSECURE_BYTES || id == P2_INSECURE_WORD;
    let word = id == P2_RANDOM_WORD || id == P2_INSECURE_WORD;
    let length: u64 = if word { 8 } else { args[0].bits };
    if length > MAX_RANDOM_BYTES {
        var msg: u8[..128] = "";
        format(msg, "random byte ", if weak { "length " } else { "request " }, length, " exceeds cap ", MAX_RANDOM_BYTES);
        return wcomp::component_error(wcomp::ComponentErrorKind.LimitExceeded, msg);
    }
    var raw: u8[8] = [0; 8];
    if weak && s.wasi_insecure_state == 0 {
        if !wasi_random_fill(s, raw) { return random_error(); }
        let seed, _ = binary::read_u64le(raw, 0);
        s.wasi_insecure_state = seed | 1;
    }
    if word {
        result.ty = wcomp::U64;
        if weak { result.bits = insecure_word(s); }
        else {
            if !wasi_random_fill(s, raw) { return random_error(); }
            let v, _ = binary::read_u64le(raw, 0);
            result.bits = v;
        }
        return wcomp::ComponentError {};
    }
    let start = inst.bytes.len;
    inst.bytes.resize(start+(length as i64), 0);
    if weak {
        var bits: u64 = 0;
        for i in (length as i64) {
            if (i & 7) == 0 { bits = insecure_word(s); }
            inst.bytes[start+i] = bits as! u8;
            bits >>= 8;
        }
    } else if !wasi_random_fill(s, inst.bytes[start..]) {
        inst.bytes.resize(start, 0);
        return random_error();
    }
    result = wcomp::ComponentVal { ty: bytes, bits: start as u64, length: length as i64, .. };
    return wcomp::ComponentError {};
}
