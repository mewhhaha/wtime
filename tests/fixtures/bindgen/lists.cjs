const assert = require("node:assert/strict");
const wasm = new WebAssembly.Module(require("node:fs").readFileSync("guest.wasm"));
let expected, calls = 0;
const u32 = (ptr, n) => new Uint32Array(guest.memory.buffer, ptr, n);
const bytes = (ptr, n) => new Uint8Array(guest.memory.buffer, ptr, n);
const nested = (ptr, n) => {
    const data = bytes(ptr, 3*n);
    return Array.from({length: n}, (_, i) =>
        data[i*3] === 0 ? null : data[i*3+1] === 0 ? [] : [data[i*3+2]]);
};
const guest = new WebAssembly.Instance(wasm, {"demo:lists/sink@0.1.0": {
    "nested-opt"(ptr, n) {
        assert.deepEqual(nested(ptr, n), expected);
        calls++;
        return n;
    },
    "nested-lists"(ptr, n) {
        const headers = u32(ptr, n*2);
        const items = Array.from({length:n}, (_, i) => [...u32(headers[i*2], headers[i*2+1])]);
        assert.deepEqual(items, expected);
        calls++;
        return n;
    }
}}).exports;
for (const n of [0, 4, 4097, 1]) {
    const ptr = guest.cabi_realloc(0, 0, 1, n*3);
    const data = bytes(ptr, n*3);
    for (let i=0; i<n; i++) data.set([[0,0,0],[1,0,0],[1,1,0],[1,1,1]][i%4], i*3);
    expected = nested(ptr, n);
    const result = guest.roundtrip(ptr, n);
    assert.deepEqual(nested(...u32(result, 2)), expected);
    guest.cabi_post_roundtrip(result);
}
expected = [[], [3, 5], [7, 11, 13]];
const ptr = guest.cabi_realloc(0, 0, 4, 8*expected.length);
expected.forEach((v, i) => {
    const data = guest.cabi_realloc(0, 0, 4, v.length*4);
    u32(data, v.length).set(v);
    u32(ptr+i*8, 2).set([data, v.length]);
});
assert.equal(guest["sum-nested"](ptr, expected.length), 39);
assert.equal(calls, 5);
