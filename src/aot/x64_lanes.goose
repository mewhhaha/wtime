namespace waot;

import std;
import decode.module;

// Compilers often move half a vector to or from memory through an integer.
// Name the lane in the memory access instead, so that the value never leaves
// the vector registers:
//   T.load  TxN.splat  const 0  TxN.replace_lane 1   ->  v128.loadN_zero
//   const 0  local.get p  i64.load  i64x2.replace_lane k
//                       ->  local.get p  const 0  v128.load64_lane k
//   TxN.extract_lane k  T.store                      ->  v128.storeN_lane k
// Addresses, checks and traps stay as they are.
fn x64_lane_body(m: wdec::Module&, bi: i64) -> bool {
    let start = m.bodies[bi].insns_start;
    let end = start + m.bodies[bi].insns_len;
    var out = start;
    var ip = start;
    // The local last set to a pair of i64 values. Code generation keeps such
    // a pair in two general registers, so its lanes are stored from there.
    var pair: i64 = -1;
    while ip < end {
        let op = m.insns[ip].opcode;
        // Most instructions are none of these.
        if op != 0x21 && op != 0x22 && op != 0x29 && op < 0xFD00 {
            if op >= 0x02 && op <= 0x11 { pair = -1; }
            if out != ip { m.insns[out] = m.insns[ip]; }
            out += 1;
            ip += 1;
            continue;
        }
        let ins = m.insns[ip];
        if op == 0x21 || op == 0x22 {
            if out > start && m.insns[out - 1].opcode == 0xFD1E { pair = ins.a as i64; }
            else if pair == ins.a as i64 { pair = -1; }
        }
        if op == 0x29 && ip + 3 < end && m.insns[ip + 1].opcode == 0xFD12 && m.insns[ip + 2].opcode == 0x42
            && m.insns[ip + 2].u64_val == 0 && m.insns[ip + 3].opcode == 0xFD1E && m.insns[ip + 3].a == 1 {
            m.insns[out] = ins;
            m.insns[out].opcode = 0xFD5D;
            out += 1;
            ip += 4;
            continue;
        }
        if op == 0xFD0C && ip + 3 < end && m.insns[ip + 1].opcode == 0x20 && m.insns[ip + 2].opcode == 0x29
            && m.insns[ip + 3].opcode == 0xFD1E {
            let get = m.insns[ip + 1];
            var load = m.insns[ip + 2];
            load.opcode = 0xFD57;
            load.imm_kind = wdec::IMM_MEMLANE;
            load.aux = m.insns[ip + 3].a as! u8;
            m.insns[out] = get;
            m.insns[out + 1] = ins;
            m.insns[out + 2] = load;
            out += 3;
            ip += 4;
            continue;
        }
        if ip + 1 < end {
            let next = m.insns[ip + 1].opcode;
            let paired = out > start && m.insns[out - 1].opcode == 0x20 && m.insns[out - 1].a as i64 == pair;
            let wide = op == 0xFD1D && next == 0x37 && !paired || op == 0xFD21 && next == 0x39;
            if wide || op == 0xFD1B && next == 0x36 || op == 0xFD1F && next == 0x38 {
                var store = m.insns[ip + 1];
                store.opcode = if wide { 0xFD5B } else { 0xFD5A };
                store.imm_kind = wdec::IMM_MEMLANE;
                store.aux = ins.a as! u8;
                m.insns[out] = store;
                out += 1;
                ip += 2;
                continue;
            }
        }
        if out != ip { m.insns[out] = ins; }
        out += 1;
        ip += 1;
    }
    if out == end { return false; }
    m.bodies[bi].insns_len = out - start;
    return true;
}
