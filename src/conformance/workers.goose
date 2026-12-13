namespace wconf;

import std;
import os;
import types.types;
import runtime.store;
import runtime.workers;
import conformance.sexpr;

// Each script scope has its own registrations, module bindings and invocation
// state. Only explicitly shared memories can be registered across scopes.
struct ScriptBinding {
    scope: i64,
    name: i64,
    id: i64,
    definition: bool = false,
}

let WORKER_WATCHDOG_MS: i64 = 30000;

struct Worker {
    deadline: i64 = -1,
    parent: i64 = -1,
    name: i64 = -1,
    next: i64 = -1,
    joining: i64 = -1,
    joined: bool = false,
    children: i64 = 0,
    finished: bool = false,
    last_inst: i64 = -1,
    last_definition: i64 = -1,
    stack: wrt::ParkedStack = wrt::ParkedStack {},
}

root struct Script {
    watchdog_ms: i64 = WORKER_WATCHDOG_MS,
    workers: Worker[>..] = [],
    bindings: ScriptBinding[>..] = [],
    frames: wrt::CallFrame[>..] = [],
    labels: wrt::LabelFrame[>..] = [],
}

fn lookup_binding(doc: const SExprDoc&, sc: const Script&, scope: i64, name: i64, definition: bool) -> i64 {
    var i = sc.bindings.len;
    while i > 0 {
        i -= 1;
        let b = sc.bindings[i];
        if b.scope == scope && b.definition == definition && snode_text(doc, b.name) == snode_text(doc, name) {
            return b.id;
        }
    }
    return -1;
}

fn script_child(doc: const SExprDoc&, sc: const Script&, scope: i64, name: i64) -> i64 {
    for i in 1..sc.workers.len {
        let w = sc.workers[i];
        if w.parent == scope && !w.joined && snode_text(doc, w.name) == snode_text(doc, name) { return i; }
    }
    return -1;
}

fn spawn_worker(doc: const SExprDoc&, sc: Script&, s: wrt::Store&, node: i64) -> bool {
    let name = snode_child(doc, node, 1);
    if name < 0 || !starts_with(snode_text(doc, name), "$") || script_child(doc, sc, s.scope, name) >= 0 { return false; }
    var next = doc.nodes[name].next_sibling;
    let id = sc.workers.len;
    if next >= 0 && snode_head_atom(doc, next, "shared") {
        let m = snode_child(doc, next, 1);
        if m < 0 || !snode_head_atom(doc, m, "module") || snode_child_count(doc, m) != 2 || snode_child_count(doc, next) != 2 { return false; }
        let key = snode_child(doc, m, 1);
        let iid = lookup_binding(doc, sc, s.scope, key, false);
        if iid < 0 { return false; }
        let inst = s.instances[iid];
        for i in inst.exports_start..inst.exports_start + inst.exports_len {
            let item = s.inst_exports[i].val;
            if item.kind != wtype::ExternalKind.Memory || !s.mems[item.addr].ty.shared { return false; }
        }
        sc.bindings.push(ScriptBinding { scope: id, name: key, id: iid, .. });
        next = doc.nodes[next].next_sibling;
    }
    sc.workers[s.scope].children += 1;
    sc.workers.push(Worker { deadline: clock_ns() + sc.watchdog_ms * 1000000, parent: s.scope, name: name, next: next, .. });
    s.waiters.push(wrt::AtomicWaiter {});
    return true;
}

fn park_worker(sc: Script&, s: wrt::Store&, node: i64) {
    sc.workers[s.scope].next = node;
    wrt::park_stack(s, sc.workers[s.scope].stack, sc.frames, sc.labels);
}

fn restore_worker(sc: Script&, s: wrt::Store&) {
    wrt::restore_stack(s, sc.workers[s.scope].stack, sc.frames, sc.labels);
}

// Return the next runnable directive in round-robin order. Completion
// implicitly joins all remaining children, including nested workers.
fn select_worker(sc: Script&, s: wrt::Store&) -> i64 {
    while true {
        var changed = false;
        var earliest: i64 = -1;
        for step in sc.workers.len {
            let id = (s.scope + step + 1) % sc.workers.len;
            let w = sc.workers[id];
            if w.finished { continue; }
            // Suspended workers keep their deadline while waiting on memory
            // or on another worker. Parked frames are owned by the script.
            if w.deadline >= 0 {
                if clock_ns() >= w.deadline {
                    // Stop dispatching this invocation. Its children still
                    // join through the ordinary completion path.
                    sc.workers[id].next = -1;
                    sc.workers[id].deadline = -1;
                    s.waiters[id].parked_len = 0;
                    s.waiters[id].blocked = false;
                    s.scope = id;
                    return -3;
                }
                if earliest < 0 || w.deadline < earliest { earliest = w.deadline; }
            }
            if w.next < 0 {
                if w.children == 0 {
                    sc.workers[id].finished = true;
                    if id == 0 { return -1; }
                    sc.workers[w.parent].children -= 1;
                    changed = true;
                }
                continue;
            }
            if w.joining >= 0 && !sc.workers[w.joining].finished { continue; }
            let waiter = s.waiters[id];
            if waiter.blocked {
                if waiter.deadline < 0 { continue; }
                if clock_ns() < waiter.deadline {
                    if earliest < 0 || waiter.deadline < earliest { earliest = waiter.deadline; }
                    continue;
                }
                s.waiters[id].blocked = false;
                s.waiters[id].result = 2;
            }
            s.scope = id;
            sc.workers[id].next = -1;
            return w.next;
        }
        if changed { continue; }
        if earliest < 0 { return -2; }
        let delay = earliest - clock_ns();
        if delay >= 1000000 { sleep_ms(delay / 1000000); }
    }
    return -2;
}
