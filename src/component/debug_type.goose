namespace wcomp;

import std;
import component.linker;

fn debug_label(l: const ComponentLinker&, field: TypeField, out: u8[>..]&) {
    out.push(34);
    for b in l.names[field.name.start..field.name.end] {
        if out.len >= 256 { break; }
        if b == 34 || b == 92 { out.push(92); }
        out.push(b);
    }
    out.push(34);
}

// Render Rust's ComponentFuncType debug syntax. Bound expansion by the
// ComponentError message size even when a nested type is reused many times.
recursive fn debug_component_type(l: const ComponentLinker&, id: i64, optional: bool, out: u8[>..]&) {
    if out.len >= 256 { return; }
    if id == 0 { out.append("None"); return; }
    if optional { out.append("Some("); }
    if id < 128 {
        let primitives: const u8[:][13] = ["Bool","S8","U8","S16","U16","S32","U32","S64","U64","F32","F64","Char","String"];
        if id >= STRING { out.append(primitives[BOOL-id]); }
        else { out.append("ErrorContext"); }
    } else {
        let t = l.types[id-128];
        let k = t.tag;
        let func = k == 0x40 || k == 0x43;
        if func { out.append("ComponentFuncType { params: ["); }
        else if k == 0x72 { out.append("Record(["); }
        else if k == 0x71 { out.append("Variant(["); }
        else if k == 0x70 { out.append("List("); }
        else if k == 0x6f { out.append("Tuple(["); }
        else if k == 0x6e { out.append("Flags(["); }
        else if k == 0x6d { out.append("Enum(["); }
        else if k == 0x6b { out.append("Option("); }
        else if k == 0x6a { out.append("Result { "); }
        else if k == 0x68 || k == 0x69 { format(out, if k == 0x69 { "Own(" } else { "Borrow(" }, "ResourceTypeId(", t.resource, ")"); }
        else if k == 0x65 { out.append("Future("); }
        else if k == 0x66 { out.append("Stream("); }
        if (k == 0x65 || k == 0x66) && t.first == t.end { out.append("None"); }
        for i in t.first..t.end {
            if out.len >= 256 { return; }
            let field = l.fields[i];
            if i != t.first { out.append(", "); }
            if k == 0x6e || k == 0x6d { debug_label(l,field,out); continue; }
            if func || k == 0x72 {
                out.push(40);
                debug_label(l,field,out);
                out.append(", ");
            } else if k == 0x71 {
                out.append("VariantCase { name: ");
                debug_label(l,field,out);
                out.append(", ty: ");
            } else if k == 0x6a { out.append(if i == t.first { "ok: " } else { "err: " }); }
            debug_component_type(l,field.ty,k == 0x71 || k == 0x6a || k == 0x65 || k == 0x66,out);
            if func || k == 0x72 { out.push(41); }
            else if k == 0x71 { out.append(" }"); }
        }
        if func {
            out.append("], result: ");
            debug_component_type(l,t.result,true,out);
            out.append(if k == 0x43 { ", is_async: true }" } else { ", is_async: false }" });
        } else if k == 0x6a { out.append(" }"); }
        else {
            if k == 0x72 || k == 0x71 || k == 0x6f || k == 0x6e || k == 0x6d { out.push(93); }
            out.push(41);
        }
    }
    if optional { out.push(41); }
}
