//! RFC 7541 Appendix B static Huffman encoder and strict decoder for HTTP/2 HPACK.
//!
//! All 257 symbols (`0..=255` plus `EOS = 256`) match RFC 7541 Appendix B bit-for-bit.
//! The decoder enforces every RFC 7541 §5.2 validity requirement:
//! - Padding MUST be at most 7 bits.
//! - Every padding bit MUST be `1` (prefix of the 30-bit all-ones `EOS` symbol).
//! - The `EOS` symbol (`256`) MUST NOT appear in an encoded string.
//! - Truncated symbol codes are rejected.
//! - Output length is bounded during decoding to prevent decompression bombs.

use std::sync::OnceLock;

use super::{H2Error, H2ErrorCode};

/// EOS symbol index in RFC 7541 Appendix B.
const EOS_SYMBOL: u16 = 256;

/// RFC 7541 Appendix B static Huffman code table: `(code, bit_length)` for symbols `0..=256`.
pub(crate) const HUFFMAN_TABLE: [(u32, u8); 257] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
    (0x3fffffff, 30),
];

#[derive(Clone, Copy, Debug)]
struct TrieNode {
    children: [u16; 2],
    symbol: Option<u16>,
}

impl TrieNode {
    const EMPTY: Self = Self {
        children: [0, 0],
        symbol: None,
    };
}

fn decode_trie() -> &'static [TrieNode] {
    static TRIE: OnceLock<Vec<TrieNode>> = OnceLock::new();
    TRIE.get_or_init(|| {
        let mut nodes = Vec::with_capacity(514);
        nodes.push(TrieNode::EMPTY);
        for (sym, &(code, bit_len)) in HUFFMAN_TABLE.iter().enumerate() {
            let mut idx = 0usize;
            for shift in (0..bit_len).rev() {
                let bit = ((code >> shift) & 1) as usize;
                let next = nodes[idx].children[bit] as usize;
                if next == 0 {
                    let new_idx = nodes.len();
                    nodes.push(TrieNode::EMPTY);
                    nodes[idx].children[bit] = new_idx as u16;
                    idx = new_idx;
                } else {
                    idx = next;
                }
            }
            nodes[idx].symbol = Some(sym as u16);
        }
        nodes
    })
}

/// Computes the exact encoded byte length of `input` using RFC 7541 Appendix B Huffman coding.
pub fn huffman_encoded_len(input: &[u8]) -> usize {
    let mut whole_bytes: usize = 0;
    let mut rem_bits: usize = 0;
    for &b in input {
        rem_bits += usize::from(HUFFMAN_TABLE[usize::from(b)].1);
        whole_bytes = whole_bytes.saturating_add(rem_bits / 8);
        rem_bits %= 8;
    }
    if rem_bits > 0 {
        whole_bytes = whole_bytes.saturating_add(1);
    }
    whole_bytes
}

/// Encodes `input` into `out` using RFC 7541 Appendix B Huffman coding, padding any final partial
/// octet with `1` bits (the MSB prefix of `EOS`).
pub fn huffman_encode_into(input: &[u8], out: &mut Vec<u8>) {
    out.reserve(huffman_encoded_len(input));
    let mut acc: u64 = 0;
    let mut bits: u32 = 0;

    for &b in input {
        let (code, len) = HUFFMAN_TABLE[usize::from(b)];
        let len_u32 = u32::from(len);
        acc = (acc << len_u32) | u64::from(code);
        bits += len_u32;
        while bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }

    if bits > 0 {
        let pad_bits = 8 - bits;
        let pad_mask = (1u64 << pad_bits) - 1;
        let last_byte = (((acc << pad_bits) | pad_mask) & 0xff) as u8;
        out.push(last_byte);
    }
}

/// Encodes `input` using RFC 7541 Appendix B Huffman coding.
pub fn huffman_encode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(huffman_encoded_len(input));
    huffman_encode_into(input, &mut out);
    out
}

/// Strictly decodes an RFC 7541 Appendix B Huffman-encoded byte slice.
///
/// Rejects:
/// - Any occurrence of the `EOS` symbol (`256`).
/// - Padding longer than 7 bits.
/// - Non-`1` padding bits or truncated symbol codes.
/// - Decoded outputs exceeding `max_output_len`.
pub fn huffman_decode(input: &[u8], max_output_len: usize) -> Result<Vec<u8>, H2Error> {
    let trie = decode_trie();
    let mut out = Vec::with_capacity(input.len().min(max_output_len));
    let mut node_idx: usize = 0;
    let mut pending_bits: u8 = 0;
    let mut pending_all_ones = true;

    for &byte in input {
        for shift in (0..8).rev() {
            let bit = usize::from((byte >> shift) & 1);
            pending_bits = pending_bits.saturating_add(1);
            pending_all_ones &= bit == 1;

            let next = usize::from(trie[node_idx].children[bit]);
            if next == 0 {
                return Err(H2Error::connection(
                    H2ErrorCode::CompressionError,
                    "invalid HPACK Huffman code sequence",
                ));
            }
            node_idx = next;

            if let Some(sym) = trie[node_idx].symbol {
                if sym == EOS_SYMBOL {
                    return Err(H2Error::connection(
                        H2ErrorCode::CompressionError,
                        "HPACK Huffman stream contains forbidden EOS symbol",
                    ));
                }
                if out.len() >= max_output_len {
                    return Err(H2Error::connection(
                        H2ErrorCode::EnhanceYourCalm,
                        "HPACK Huffman decoded string exceeds header size limit",
                    ));
                }
                out.push(sym as u8);
                node_idx = 0;
                pending_bits = 0;
                pending_all_ones = true;
            }
        }
    }

    if node_idx != 0 {
        if pending_bits > 7 {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK Huffman padding exceeds 7 bits",
            ));
        }
        if !pending_all_ones {
            return Err(H2Error::connection(
                H2ErrorCode::CompressionError,
                "HPACK Huffman padding contains zero bit or truncated symbol",
            ));
        }
    }

    Ok(out)
}
