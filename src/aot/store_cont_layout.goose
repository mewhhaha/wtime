namespace waot;

import types.types;
import decode.module;

fn cont_slots(m: const wdec::Module&, start: i64, count: i64) -> i64 {
    var slots = count;
    for j in count {
        if m.val_types[start+j].kind == wtype::ValKind.V128 { slots += 1; }
    }
    return slots;
}

struct ContLayout {
    at: i64,
    n: i64,
    out: i64,
    count: i64,
    first: i64,
    handle: i64,
    inputs: i64,
    outputs: i64,
    words: i64,
}

// The callback receives the payload address and word count. Word zero
// points at the guest return address. Handlers precede the arguments.
fn cont_layout(m: const wdec::Module&, ins: wdec::Instruction) -> ContLayout {
    let op = ins.opcode;
    let resume = op >= 0xe3 && op <= 0xe5;
    let suspend = op == 0xe2;
    let handlers = if resume { wdec::pool_len(ins) } else { 0 };
    let handle = if suspend { 0 } else { 1 };
    let first = 1+handle+(if resume { 1+2*handlers } else { 0 });
    var at: i64 = 0;
    var n: i64 = 0;
    var out: i64 = 0;
    var count: i64 = 0;
    if suspend {
        let tag,_ = wdec::mod_tag_type(m,ins.a);
        let t = m.subtypes[tag.function];
        at = t.start1;
        n = t.len1;
        out = t.start2;
        count = t.len2;
    } else {
        let ft = m.subtypes[m.subtypes[ins.a].cont_func];
        at = ft.start1;
        if op == 0xe1 {
            n = ft.len1-m.subtypes[m.subtypes[ins.b].cont_func].len1;
        } else if op == 0xe6 {
            n = ft.len1-1;
            let peer = m.val_types[at+n].ref_type.heap.idx;
            let reply = m.subtypes[m.subtypes[peer].cont_func];
            out = reply.start1;
            count = reply.len1;
        } else if resume {
            out = ft.start2;
            count = ft.len2;
            if op == 0xe3 { n = ft.len1; }
            if op == 0xe4 {
                let tag,_ = wdec::mod_tag_type(m,ins.b);
                let exn = m.subtypes[tag.function];
                at = exn.start1;
                n = exn.len1;
            }
        }
    }
    let inputs = if op == 0xe5 { 1 } else { cont_slots(m,at,n) };
    var outputs = if op <= 0xe1 { 1 } else { cont_slots(m,out,count) };
    for i in handlers {
        if m.resume_handlers[wdec::pool_start(ins)+i].is_switch { continue; }
        let tag,_ = wdec::mod_tag_type(m,m.resume_handlers[wdec::pool_start(ins)+i].tag);
        let t = m.subtypes[tag.function];
        let words = 1+cont_slots(m,t.start1,t.len1);
        if words > outputs { outputs = words; }
    }
    let words = if first+inputs > 1+outputs { first+inputs } else { 1+outputs };
    return ContLayout { at,n,out,count,first,handle,inputs,outputs,words };
}
