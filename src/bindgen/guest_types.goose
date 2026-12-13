namespace wbind;

import std;
import component.wit;
import component.layout;
import bindgen.ident;
import bindgen.types;
import bindgen.flags;

fn guest_scalar(ty: const u8[:]) -> bool {
    if !async_handle(ty) { return primitive(ty); }
    return ty.len <= 6 || ty == "error-context" || primitive(ty[7..ty.len-1]);
}

fn guest_scalar_type(out: u8[>..]&, ty: const u8[:], nested: bool) {
    if !async_handle(ty) { rust_type(out, ty); return; }
    if nested { out.append("super::"); }
    if ty == "error-context" { out.append("ErrorContextHandle"); return; }
    out.append(if ty[..6] == "future" { "FutureHandle<" } else { "StreamHandle<" });
    if ty.len == 6 { out.append("()"); }
    else { rust_type(out, ty[7..ty.len-1]); }
    out.push('>');
}


struct GuestLayout {
    definition: i64 = -1,
    size: i64 = 0,
    align: i64 = 1,
    flat: i64 = 0,
    cleanup: bool = false,
    optional: bool = false,
    flags: bool = false,
}

fn abi_align(n: i64, alignment: i64) -> i64 { (n+alignment-1) & (0-alignment) }

fn guest_leaf(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) -> GuestLayout {
    var layout = GuestLayout {};
    if ty.len == 0 { return layout; }
    if wit_generic(ty, "option") && primitive(ty[7..ty.len-1]) {
        let inner = ty[7..ty.len-1];
        layout.optional = true;
        layout.cleanup = inner == "string";
        layout.flat = if layout.cleanup { 3 } else { 2 };
        layout.align = wcomp::canon_prim_align(inner) as i64;
        layout.size = layout.align + (wcomp::canon_prim_size(inner) as i64);
        return layout;
    }
    if guest_scalar(ty) {
        layout.flat = if ty == "string" { 2 } else { 1 };
        layout.size = wcomp::canon_prim_size(ty) as i64;
        layout.align = wcomp::canon_prim_align(ty) as i64;
        layout.cleanup = ty == "string";
        return layout;
    }
    layout.definition = resolve_type(doc, scope, ty);
    if layout.definition < 0 { return layout; }
    let td = doc.typedefs[layout.definition];
    if td.kind == wcomp::WitItemKind.Flags && td.fields_len > 0 {
        layout.flags = true;
        layout.flat = (td.fields_len+31)/32;
        layout.align = if td.fields_len <= 8 { 1 } else { if td.fields_len <= 16 { 2 } else { 4 } };
        layout.size = layout.align * layout.flat;
    }
    return layout;
}

fn guest_layout(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) -> GuestLayout {
    var layout = guest_leaf(doc, scope, ty);
    if layout.definition < 0 || layout.flags { return layout; }
    let td = doc.typedefs[layout.definition];
    if td.kind != wcomp::WitItemKind.Record { return GuestLayout {}; }
    for i in td.fields_start..td.fields_start+td.fields_len {
        let field = guest_leaf(doc, scope, wcomp::wit_str(doc, doc.params[i].ty));
        if field.flat == 0 || field.optional { return GuestLayout {}; }
        if field.align > layout.align { layout.align = field.align; }
        layout.size = abi_align(layout.size, field.align) + field.size;
        layout.flat += field.flat;
        if field.cleanup { layout.cleanup = true; }
    }
    layout.size = abi_align(layout.size, layout.align);
    return layout;
}

fn guest_type(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) {
    let layout = guest_layout(doc, scope, ty);
    if layout.optional {
        out.append("::core::option::Option<");
        rust_type(out, ty[7..ty.len-1]);
        out.push('>');
        return;
    }
    if layout.definition < 0 { guest_scalar_type(out, ty, scope >= 0); return; }
    let origin = type_origin(doc, layout.definition);
    if origin.owner >= 0 { type_path(out, doc, scope, origin); }
    else { rust_ident(out, ty, IdentCase.Camel); }
}

fn guest_record(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, td: wcomp::WitTypeDef, name: const u8[:], serde: bool, err: u8[>..]&) {
    if td.kind != wcomp::WitItemKind.Record { err.append("unsupported WIT feature: guest type declaration"); return; }
    format(out, "    /// Generated from WIT record \x60", name, "\x60.\n");
    out.append("    #[derive(::core::clone::Clone, ::core::fmt::Debug, ::core::cmp::PartialEq");
    var eligible = serde;
    for i in td.fields_start..td.fields_start+td.fields_len {
        let field = wcomp::wit_str(doc, doc.params[i].ty);
        let leaf = guest_leaf(doc, scope, field);
        if (async_handle(field) && field != "error-context") || (leaf.flags && leaf.flat > 2) { eligible = false; }
    }
    if eligible { out.append(", serde::Serialize, serde::Deserialize"); }
    out.append(")]\n    pub struct ");
    rust_ident(out, name, IdentCase.Camel);
    out.append(" {\n");
    for i in td.fields_start..td.fields_start+td.fields_len {
        let field = doc.params[i];
        let ty = wcomp::wit_str(doc, field.ty);
        if !guest_scalar(ty) && !guest_leaf(doc, scope, ty).flags { err.append("unsupported WIT feature: guest record field"); return; }
        let label = wcomp::wit_str(doc, field.name);
        format(out, "        /// Field \x60", label, "\x60.\n        pub ");
        rust_ident(out, label);
        out.append(": ");
        guest_type(out, doc, scope, ty);
        out.append(",\n");
    }
    out.append("    }\n\n");
}

fn guest_types(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, serde: bool, err: u8[>..]&) {
    var ids: i64[>..] = [];
    var labels: wcomp::WitSpan[>..] = [];
    interface_types(doc, scope, ids, labels, err);
    if err.len > 0 { return; }
    for i in ids.len {
        let origin = type_origin(doc, ids[i]);
        let name = wcomp::wit_str(doc, labels[i]);
        if origin.owner == scope && wcomp::wit_str(doc, origin.name) == name {
            let td = doc.typedefs[ids[i]];
            if td.kind == wcomp::WitItemKind.Flags {
                emit_flags(out, doc, td, name, serde && td.fields_len <= 64);
                out.push('\n');
            } else { guest_record(out, doc, scope, td, name, serde, err); }
        } else if origin.owner >= 0 {
            if wcomp::wit_str(doc, origin.name) == name { out.append("    pub use "); }
            else {
                out.append("    pub type ");
                rust_ident(out, name, IdentCase.Camel);
                out.append(" = ");
            }
            type_path(out, doc, scope, origin);
            out.append(";\n\n");
        }
        if err.len > 0 { return; }
    }
}
