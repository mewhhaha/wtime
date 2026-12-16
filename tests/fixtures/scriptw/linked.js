// Exercise JS features that require a linked runtime and host imports.
class Counter {
    constructor(start) { this.value = start; }
    next() { return this.value++; }
}
const counter = new Counter(40);
const proxy = new Proxy(counter, { get(t, key) { return t[key]; } });
const weak = new WeakMap([[counter, 7]]);
for (let i = 0; i < 4000; ++i) {
    const node = { i };
    node.next = node;
    weak.set(node, new Uint8Array(64));
}
const view = new Int32Array(new SharedArrayBuffer(16));
Atomics.store(view, 0, proxy.next());
Atomics.add(view, 0, 2);
const compute = new Function("x", "return x * 2 + 1;");
const answer = compute(Atomics.load(view, 0)) + weak.get(counter);
if (answer !== 92 || counter.value !== 41) throw new Error("state mismatch");
const big = (1n << 100n) + 42n;
const formatted = new Intl.NumberFormat("en-US").format(1234567);
print([answer, big.toString(), formatted].join("|"));
