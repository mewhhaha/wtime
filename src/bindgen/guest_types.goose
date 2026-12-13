namespace wbind;

import std;
import component.wit;
import component.layout;
import bindgen.ident;
import bindgen.world;
import bindgen.flags;

fn wit_generic(ty: const u8[:], name: const u8[:]) -> bool {
    return ty.len > name.len+2 && ty[..name.len] == name && ty[name.len] == '<' && ty[ty.len-1] == '>';
}

fn guest_handle(ty: const u8[:]) -> bool {
    return ty == "future" || ty == "stream" || ty == "error-context" || wit_generic(ty, "future") || wit_generic(ty, "stream");
}

fn guest_scalar(ty: const u8[:]) -> bool {
    if !guest_handle(ty) { return primitive(ty); }
    return ty.len <= 6 || ty == "error-context" || primitive(ty[7..ty.len-1]);
}

fn guest_handle_decl(out: u8[>..]&, ty: const u8[:], name: const u8[:]) {
    let generic = ty != "error-context";
    format(out, "/// Typed guest handle wrapper for Component Model Async \x60", ty);
    if generic { out.append("<T>"); }
    out.append("\x60.\n#[derive(");
    if !generic { out.append("::core::clone::Clone, ::core::marker::Copy, "); }
    format(out, "::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]\npub struct ", name);
    if generic {
        out.append("<T = ()>(pub u32, ::core::marker::PhantomData<fn() -> T>);\n");
        format(out, "impl<T> ::core::clone::Clone for ", name, "<T> {\n    fn clone(&self) -> Self { *self }\n}\n");
        format(out, "impl<T> ::core::marker::Copy for ", name, "<T> {}\nimpl<T> ", name, "<T> {\n");
    } else { format(out, "(pub u32);\nimpl ", name, " {\n"); }
    let label = if generic { ty } else { "\x60error-context\x60" };
    format(out, "    /// Wraps a raw numeric ", label, " handle ID.\n    pub const fn new(handle: u32) -> Self { Self(handle");
    if generic { out.append(", ::core::marker::PhantomData"); }
    format(out, ") }\n    /// Returns the raw numeric ", label, " handle ID.\n    pub const fn raw(self) -> u32 { self.0 }\n}\n\n");
}

fn guest_scalar_type(out: u8[>..]&, ty: const u8[:], nested: bool) {
    if !guest_handle(ty) { rust_type(out, ty); return; }
    if nested { out.append("super::"); }
    if ty == "error-context" { out.append("ErrorContextHandle"); return; }
    out.append(if ty[..6] == "future" { "FutureHandle<" } else { "StreamHandle<" });
    if ty.len == 6 { out.append("()"); }
    else { rust_type(out, ty[7..ty.len-1]); }
    out.push('>');
}

fn guest_handles(out: u8[>..]&, doc: const wcomp::WitDoc&, order: const i64[:]) {
    var fut = false;
    var stream = false;
    var context = false;
    var spans: wcomp::WitSpan[>..] = [];
    for f in doc.funcs {
        if f.scope < 0 {
            var selected = false;
            for i in order { if -1-f.scope == i { selected = true; break; } }
            if !selected { continue; }
        }
        spans.push(f.result_ty);
        for i in f.params_start..f.params_start+f.params_len { spans.push(doc.params[i].ty); }
    }
    for td in doc.typedefs {
        for i in td.fields_start..td.fields_start+td.fields_len { spans.push(doc.params[i].ty); }
    }
    for span in spans {
        let ty = wcomp::wit_str(doc, span);
        if ty == "future" || wit_generic(ty, "future") { fut = true; }
        if ty == "stream" || wit_generic(ty, "stream") { stream = true; }
        if ty == "error-context" { context = true; }
    }
    if fut { guest_handle_decl(out, "future", "FutureHandle"); }
    if stream { guest_handle_decl(out, "stream", "StreamHandle"); }
    if context { guest_handle_decl(out, "error-context", "ErrorContextHandle"); }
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
    if scope >= 0 {
        let iface = doc.interfaces[scope];
        for i in iface.types_start..iface.types_start+iface.types_len {
            if wcomp::wit_str(doc, doc.typedefs[i].name) == ty { layout.definition = i; }
        }
        for i in iface.uses_start..iface.uses_start+iface.uses_len {
            if wcomp::wit_str(doc, doc.uses[i].local) == ty { layout.definition = doc.uses[i].definition; }
        }
    } else {
        let w = doc.worlds[-1-scope];
        for i in w.uses_start..w.uses_start+w.uses_len {
            let item = doc.world_uses[i];
            if wcomp::wit_str(doc, item.local) == ty {
                layout.definition = item.definition;
            }
        }
    }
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

// Records are structural WIT types. Share one Rust definition among
// equivalent declarations and imports, including differently named aliases.
struct GuestOrigin {
    owner: i64 = -1,
    name: wcomp::WitSpan = wcomp::WitSpan {},
}

fn same_guest_type(doc: const wcomp::WitDoc&, left: i64, right: i64) -> bool {
    if left < 0 || right < 0 { return false; }
    if left == right { return true; }
    let a = doc.typedefs[left];
    let b = doc.typedefs[right];
    if (a.kind != wcomp::WitItemKind.Record && a.kind != wcomp::WitItemKind.Flags) || b.kind != a.kind || a.fields_len != b.fields_len { return false; }
    for i in a.fields_len {
        let x = doc.params[a.fields_start+i];
        let y = doc.params[b.fields_start+i];
        if wcomp::wit_str(doc, x.name) != wcomp::wit_str(doc, y.name) || wcomp::wit_str(doc, x.ty) != wcomp::wit_str(doc, y.ty) { return false; }
    }
    return true;
}

fn guest_origin(doc: const wcomp::WitDoc&, definition: i64) -> GuestOrigin {
    // Match the reference order by function count, module and WIT name.
    var best = GuestOrigin {};
    var best_module: u8[>..] = [];
    for idx in doc.interfaces.len {
        let iface = doc.interfaces[idx];
        if wcomp::wit_str(doc, iface.package_name) != wcomp::wit_str(doc, doc.package_name) { continue; }
        var label = wcomp::WitSpan {};
        for i in iface.types_start..iface.types_start+iface.types_len {
            if !same_guest_type(doc, definition, i) { continue; }
            let name = doc.typedefs[i].name;
            if label.len == 0 || earlier(wcomp::wit_str(doc, name), wcomp::wit_str(doc, label)) { label = name; }
        }
        for i in iface.uses_start..iface.uses_start+iface.uses_len {
            if !same_guest_type(doc, definition, doc.uses[i].definition) { continue; }
            let name = doc.uses[i].local;
            if label.len == 0 || earlier(wcomp::wit_str(doc, name), wcomp::wit_str(doc, label)) { label = name; }
        }
        if label.len == 0 { continue; }
        var candidate: u8[>..] = [];
        module_ident(candidate, wcomp::wit_str(doc, iface.name));
        if best.owner >= 0 {
            let count = doc.interfaces[best.owner].funcs_len;
            if count < iface.funcs_len || (count == iface.funcs_len && !earlier(candidate, best_module)) { continue; }
        }
        best_module.clear();
        best_module.append(candidate);
        best = GuestOrigin { owner: idx, name: label };
    }
    return best;
}

fn guest_type_path(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, origin: GuestOrigin) {
    if scope != origin.owner {
        if scope >= 0 { out.append("super::"); }
        module_ident(out, wcomp::wit_str(doc, doc.interfaces[origin.owner].name));
        out.append("::");
    }
    rust_ident(out, wcomp::wit_str(doc, origin.name), IdentCase.Camel);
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
    let origin = guest_origin(doc, layout.definition);
    if origin.owner >= 0 { guest_type_path(out, doc, scope, origin); }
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
        if (guest_handle(field) && field != "error-context") || (leaf.flags && leaf.flat > 2) { eligible = false; }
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
    let iface = doc.interfaces[scope];
    var ids: i64[>..] = [];
    var labels: wcomp::WitSpan[>..] = [];
    for i in iface.types_start..iface.types_start+iface.types_len {
        ids.push(i);
        labels.push(doc.typedefs[i].name);
    }
    for i in iface.uses_start..iface.uses_start+iface.uses_len {
        let item = doc.uses[i];
        if item.definition < 0 { err.append("unresolved WIT type import"); return; }
        ids.push(item.definition);
        labels.push(item.local);
    }
    for i in ids.len {
        var j = i;
        while j > 0 && earlier(wcomp::wit_str(doc, labels[j]), wcomp::wit_str(doc, labels[j-1])) {
            let id = ids[j];
            let label = labels[j];
            ids[j] = ids[j-1];
            labels[j] = labels[j-1];
            ids[j-1] = id;
            labels[j-1] = label;
            j -= 1;
        }
    }
    for i in ids.len {
        let origin = guest_origin(doc, ids[i]);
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
            guest_type_path(out, doc, scope, origin);
            out.append(";\n\n");
        }
        if err.len > 0 { return; }
    }
}

fn guest_world_types(out: u8[>..]&, doc: const wcomp::WitDoc&, order: const i64[:], err: u8[>..]&) {
    var ids: i64[>..] = [];
    for idx in order {
        let w = doc.worlds[idx];
        for i in w.uses_start..w.uses_start+w.uses_len {
            let name = wcomp::wit_str(doc, doc.world_uses[i].local);
            var j: i64 = 0;
            while j < ids.len && earlier(wcomp::wit_str(doc, doc.world_uses[ids[j]].local), name) { j += 1; }
            if j < ids.len && wcomp::wit_str(doc, doc.world_uses[ids[j]].local) == name { continue; }
            ids.push(i);
            var k = ids.len-1;
            while k > j { ids[k] = ids[k-1]; k -= 1; }
            ids[j] = i;
        }
    }
    for i in ids {
        let item = doc.world_uses[i];
        let origin = guest_origin(doc, item.definition);
        if origin.owner < 0 { err.append("unsupported WIT feature: root guest type definition"); return; }
        let alias = wcomp::wit_str(doc, item.local) != wcomp::wit_str(doc, origin.name);
        if alias {
            out.append("pub type ");
            rust_ident(out, wcomp::wit_str(doc, item.local), IdentCase.Camel);
            out.append(" = ");
        } else { out.append("pub use "); }
        guest_type_path(out, doc, -1, origin);
        out.append(";\n\n");
    }
}
