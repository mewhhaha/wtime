import std;
import os;
import types.error;
import component.compose;

fn check(ok: bool, label: const u8[:]) {
    if !ok { write_stderr(label); exit(1); }
}

fn success(err: wtype::Error) {
    check(wtype::err_is_ok(err),err.msg);
}

fn add(g: wcomp::Composer&, name: const u8[:], path: const u8[:]) {
    var raw: u8[>..] = [];
    check(read_file(path,raw),"read child");
    success(wcomp::add_named_component(g,name,raw));
}

fn main() {
    let a = args();
    check(a.len == 10,"expected seven children and two output paths");
    var g = wcomp::Composer {};
    var out: u8[>..] = [];
    check(wcomp::compose_bytes(g,out).kind == wtype::ErrorKind.Link,"empty graph");
    add(g,"backend",a[1]);
    add(g,"frontend",a[2]);
    add(g,"middle",a[3]);
    add(g,"app",a[4]);
    add(g,"mid",a[5]);
    add(g,"a",a[6]);
    add(g,"b",a[7]);
    check(wcomp::add_named_component(g,"a","").msg == "duplicate component name 'a' in composer","duplicate");
    check(wcomp::set_root(g,"missing").msg == "unknown component 'missing' in composer","unknown root");
    success(wcomp::set_root(g,"frontend"));
    let step = "demo:pipe/step@0.1.0";
    check(wcomp::wire(g,"frontend",step,"frontend",step).kind == wtype::ErrorKind.Link,"self wiring");
    check(wcomp::wire(g,"frontend",step,"backend","wrong").kind == wtype::ErrorKind.Link,"missing export");
    let stages: const u8[:][3] = ["frontend","middle","backend"];
    success(wcomp::chain_interface(g,step,stages));
    var plan = wcomp::ComposedComponentPlan {};
    success(wcomp::compose_plan(g,plan));
    check(g.order.len == 3 && wcomp::child_name(g,g.order[0]) == "backend" &&
        wcomp::child_name(g,g.order[1]) == "middle" && wcomp::child_name(g,g.order[2]) == "frontend","chain order");
    check(write_file(a[8],plan.bytes),"write chain");
    success(wcomp::set_root(g,"app"));
    let first, connected = wcomp::plug(g,"app","mid");
    success(connected);
    let more, repeated = wcomp::plug(g,"app","mid");
    success(repeated);
    check(first == 1 && more == 0,"plug only open imports");
    success(wcomp::compose_bytes(g,out));
    check(g.order.len == 2 && g.order[0] == 4 && g.order[1] == 3,"diamond order");
    let middle = plan.ordered_components[1];
    check(plan.names[middle.start..middle.end] == "middle","independent plan metadata");
    check(write_file(a[9],out),"write diamond");
    let one = "demo:cyc/a@0.1.0";
    let two = "demo:cyc/b@0.1.0";
    success(wcomp::wire(g,"a",two,"b",two));
    success(wcomp::wire(g,"b",one,"a",one));
    check(wcomp::compose_bytes(g,out).msg == "dependency cycle detected among composed components: a -> b","unreachable cycle");
    success(wcomp::set_root(g,"a"));
    check(wcomp::compose_bytes(g,out).kind == wtype::ErrorKind.Link,"reachable cycle");
    success(wcomp::wire(g,"a",two,"backend",step));
    success(wcomp::compose_bytes(g,out));
    check(g.order.len == 2 && g.order[0] == 0 && g.order[1] == 5,"renamed export after rewiring");
}
