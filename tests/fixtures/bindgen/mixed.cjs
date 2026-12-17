const assert = require("node:assert/strict");
const wasm = new WebAssembly.Module(require("node:fs").readFileSync("guest.wasm"));
const bytes = (p, n) => Buffer.from(guest.memory.buffer, p, n);
const words = (p, n) => new Uint32Array(guest.memory.buffer, p, n);
const alloc = (buf, align=1) => {
    const ptr = guest.cabi_realloc(0, 0, align, buf.length);
    bytes(ptr, buf.length).set(buf);
    return ptr;
};
const text = s => [alloc(Buffer.from(s)), Buffer.byteLength(s)];
const read = ptr => bytes(...words(ptr, 2)).toString();
const args = Array.from({length: 17}, (_, i) => i+1);
let calls = 0, tag = 0;
const guest = new WebAssembly.Instance(wasm, {
    $root: {log: (ptr,n) => assert.equal(bytes(ptr,n).toString(), "greeting test")},
    "demo:guest/host-api@0.1.0": {
        add: (x,y) => x+y,
        echo(ptr,n,ret) {
            const copy = text(bytes(ptr,n).toString());
            words(ret,2).set(copy);
        },
        "many-params"(ptr,ret) {
            assert.deepEqual([...words(ptr,17)], args);
            words(ret,2).set([7,13]);
            calls++;
        },
        transform(p,n,xs,m,b,k,present,value,mode,caps,ret) {
            assert.equal(bytes(p,n).toString(), "abc");
            assert.deepEqual([...words(xs,2*m)], [1,2,3,4]);
            assert.deepEqual([...bytes(b,k)], [5,6]);
            assert.deepEqual([present,value,mode,caps], [1,123n,1,3]);
            bytes(ret,1)[0] = tag === 4 ? 1 : 0;
            if (tag < 4) bytes(ret+8,1)[0] = tag;
            if (tag === 1) words(ret+16,2).set([7,8]);
            if (tag === 2 || tag === 4) {
                const payload = text("β");
                words(ret+(tag===2 ? 16 : 8),2).set(payload);
            }
            if (tag === 3) bytes(ret+16,8).writeDoubleLE(1.25);
        }
    }
}).exports;
const greet = guest.greet(...text("test"));
assert.equal(read(greet), "hello test");
guest.cabi_post_greet(greet);
assert.equal(calls, 1);
const spill = guest.cabi_realloc(0, 0, 4, 68);
words(spill,17).set(args);
assert.equal(guest["spilled-export"](spill), 153);
const points = () => {
    const ptr = guest.cabi_realloc(0, 0, 4, 16);
    words(ptr,4).set([1,2,3,4]);
    return ptr;
};
const sum = guest["sum-points"](points(),2);
assert.deepEqual([...words(sum,2)], [4,6]);
guest["cabi_post_sum-points"](sum);
const worker = "demo:guest/worker@0.1.0#";
assert.equal(guest[worker+"distance-sq"](1,2,4,6),25n);
for (tag=0; tag<=4; tag++) {
    const ret = guest[worker+"process"](...text("abc"),points(),2,alloc([5,6]),2,1,123n);
    assert.equal(bytes(ret,1)[0], tag===4 ? 1 : 0);
    if (tag<4) assert.equal(bytes(ret+8,1)[0],tag);
    if (tag===1) assert.deepEqual([...words(ret+16,2)], [7,8]);
    if (tag===2) assert.equal(read(ret+16),"β");
    if (tag===3) assert.equal(bytes(ret+16,8).readDoubleLE(),1.25);
    if (tag===4) assert.equal(read(ret+8),"β");
    guest["cabi_post_"+worker+"process"](ret);
}
