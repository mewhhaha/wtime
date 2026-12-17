const assert = require("node:assert/strict");
const wasm = new WebAssembly.Module(require("node:fs").readFileSync("guest.wasm"));
const drops = [], consumed = [];
const handles = (p, n) => [...new Uint32Array(guest.memory.buffer, p, n)];
const bytes = (p, n) => Buffer.from(guest.memory.buffer, p, n);
const guest = new WebAssembly.Instance(wasm, {"demo:res/store@0.1.0": {
    "[resource-drop]token": h => drops.push(h),
    "[constructor]token": seed => seed,
    "[method]token.read": h => h + 1,
    make: seed => seed,
    peek: h => h,
    "peek-many"(ptr, n) {
        assert.deepEqual(handles(ptr, n), [20, 21]);
        return n;
    },
    consume(h) { consumed.push(h); return h; },
    "consume-bundle"(h, p, n, data, size) {
        assert.equal(bytes(p, n).toString(), "owned-bundle");
        assert.deepEqual([...bytes(data, size)], [1, 2, 3]);
        consumed.push(h);
        return h;
    },
    "consume-many"(ptr, n) { consumed.push(...handles(ptr, n)); return n; }
}}).exports;
assert.equal(guest.inspect(7), 15);
assert.equal(guest["pass-through"](8), 8);
assert.deepEqual(drops, []);
assert.equal(guest["take-and-drop"](9), 9);
assert.equal(guest.workflow(20), 44);
assert.deepEqual(drops, [9]);
assert.deepEqual(consumed, [20, 21, 22]);
