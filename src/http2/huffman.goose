namespace wh2;

import http2.tables;

// HTTP/2 connection error codes carried by GOAWAY.
let COMPRESSION_ERROR: i64 = 9;
let ENHANCE_YOUR_CALM: i64 = 11;

struct HuffmanTree {
    // Internal nodes are positive indices. Leaves store -(symbol+1).
    edges: i16[512] = [0;512],
}

fn init_tree(tree: HuffmanTree&) {
    var next: i16 = 1;
    for sym in 257 {
        var node: i16 = 0;
        var bits = HUFFMAN_BITS[sym];
        while bits > 0 {
            bits -= 1;
            let bit = ((HUFFMAN_CODES[sym] >> bits) & 1) as i16;
            let index = 2*node+bit;
            if bits == 0 { tree.edges[index] = (-1-sym) as i16; }
            else if tree.edges[index] == 0 {
                tree.edges[index] = next;
                next += 1;
            }
            node = tree.edges[index];
        }
    }
}

fn huffman_decode(tree: HuffmanTree&, data: const u8[:], out: u8[>..]&, limit: i64) -> i64 {
    if tree.edges[0] == 0 { init_tree(tree); }
    let base = out.len;
    var node: i16 = 0;
    var suffix: u32 = 1;
    for b in data {
        for j in 8 {
            let bit = (b >> (7-j)) & 1;
            suffix = (suffix << 1) | (bit as u32);
            node = tree.edges[2*node+(bit as i16)];
            if node < 0 {
                if node == -257 { return COMPRESSION_ERROR; }
                if out.len-base >= limit { return ENHANCE_YOUR_CALM; }
                out.push((-1-node) as u8);
                node = 0;
                suffix = 1;
            }
        }
    }
    // A legal suffix is the initial marker followed by 0..7 one bits.
    if suffix > 255 || (suffix & (suffix+1)) != 0 { return COMPRESSION_ERROR; }
    return 0;
}

fn huffman_size(data: const u8[:]) -> i64 {
    var bits: i64 = 0;
    for b in data { bits += HUFFMAN_BITS[b]; }
    return (bits+7)/8;
}

fn huffman_encode(data: const u8[:], out: u8[>..]&) {
    var buffer: u64 = 0;
    var count: u8 = 0;
    for b in data {
        let n = HUFFMAN_BITS[b];
        buffer = (buffer << n) | (HUFFMAN_CODES[b] as u64);
        count += n;
        while count >= 8 {
            count -= 8;
            out.push((buffer >> count) as! u8);
        }
    }
    if count != 0 {
        let n = 8-count;
        out.push(((buffer << n) | ((1 as u64) << n)-1) as! u8);
    }
}
