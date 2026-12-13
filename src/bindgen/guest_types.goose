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
    // Nested field names resolve in the declaration's interface, even
    // when the world imports just the enclosing type.
    members: i64 = -1,
    size: i64 = 0,
    align: i64 = 1,
    flat: i64 = 0,
    cleanup: bool = false,
    optional: bool = false,
    flags: bool = false,
    resource: bool = false,
    owns: bool = false,
    record: bool = false,
    enumeration: bool = false,
    choice: bool = false,
    tag: i64 = 0,
}

fn abi_align(n: i64, alignment: i64) -> i64 { (n+alignment-1) & (0-alignment) }

// List elements always travel through memory, so nested options use
// their discriminant and payload layout even when the list travels flat.
recursive fn guest_layout(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:], depth: i64 = 0) -> GuestLayout {
    var layout = GuestLayout {};
    if ty.len == 0 || depth > 48 { return layout; }
    if wit_generic(ty, "list") || (depth > 0 && wit_generic(ty, "option")) {
        let element = type_arg(ty, 0);
        let item = guest_layout(doc, scope, element, depth+1);
        if item.flat == 0 || item.flags { return layout; }
        if ty[0] == 'l' { return GuestLayout { size: 8, align: 4, flat: 2, cleanup: true, owns: item.owns, .. }; }
        return GuestLayout { size: item.size+item.align, align: item.align, flat: item.flat+1, cleanup: item.cleanup, optional: true, owns: item.owns, .. };
    }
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
    let resource = resource_type(doc, scope, ty);
    if resource >= 0 {
        return GuestLayout { definition: resource, size: 4, align: 4, flat: 1, resource: true, owns: !wit_generic(ty, "borrow"), .. };
    }
    let result = wit_generic(ty, "result");
    layout.definition = resolve_type(doc, scope, ty);
    layout.members = if layout.definition >= 0 { definition_scope(doc, layout.definition) } else { scope };
    if !result && layout.definition < 0 { return layout; }
    var td = wcomp::WitTypeDef {};
    if !result { td = doc.typedefs[layout.definition]; }
    if result || td.kind == wcomp::WitItemKind.Enum || td.kind == wcomp::WitItemKind.Variant {
        let count = if result { 2 } else { td.fields_len };
        layout.tag = if count <= 256 { 1 } else if count <= 65536 { 2 } else { 4 };
        layout.align = layout.tag;
        layout.enumeration = !result && td.kind == wcomp::WitItemKind.Enum;
        layout.choice = !layout.enumeration;
        for i in count {
            let item = guest_case_type(doc, layout, ty, i);
            if item.len == 0 { continue; }
            let payload = guest_layout(doc, layout.members, item, depth+1);
            if payload.flat == 0 || payload.flags { return GuestLayout {}; }
            if payload.size > layout.size { layout.size = payload.size; }
            if payload.align > layout.align { layout.align = payload.align; }
            if payload.flat > layout.flat { layout.flat = payload.flat; }
            if payload.cleanup { layout.cleanup = true; }
            if payload.owns { layout.owns = true; }
        }
        layout.size = layout.align + abi_align(layout.size, layout.align);
        layout.flat += 1;
    } else if td.kind == wcomp::WitItemKind.Flags && td.fields_len > 0 {
        layout.flags = true;
        layout.flat = (td.fields_len+31)/32;
        layout.align = if td.fields_len <= 8 { 1 } else { if td.fields_len <= 16 { 2 } else { 4 } };
        layout.size = layout.align * layout.flat;
    } else if td.kind == wcomp::WitItemKind.Record {
        layout.record = true;
        for i in td.fields_start..td.fields_start+td.fields_len {
            let field = guest_layout(doc, layout.members, wcomp::wit_str(doc, doc.params[i].ty), depth+1);
            if field.flat == 0 { return GuestLayout {}; }
            if field.align > layout.align { layout.align = field.align; }
            layout.size = abi_align(layout.size, field.align) + field.size;
            layout.flat += field.flat;
            if field.cleanup { layout.cleanup = true; }
            if field.owns { layout.owns = true; }
        }
        layout.size = abi_align(layout.size, layout.align);
    }
    return layout;
}

fn guest_case_type(doc: const wcomp::WitDoc&, layout: GuestLayout, ty: const u8[:], i: i64) -> const u8[:] {
    if layout.definition >= 0 { return wcomp::wit_str(doc, doc.params[doc.typedefs[layout.definition].fields_start+i].ty); }
    let item = type_arg(ty, i);
    return if item == "_" { "" } else { item };
}

fn guest_case(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, layout: GuestLayout, i: i64) {
    if layout.definition < 0 {
        out.append(if i == 0 { "::core::result::Result::Ok" } else { "::core::result::Result::Err" });
        return;
    }
    type_path(out, doc, scope, type_origin(doc, layout.definition));
    out.append("::");
    let field = doc.params[doc.typedefs[layout.definition].fields_start+i];
    rust_ident(out, wcomp::wit_str(doc, field.name), IdentCase.Camel);
}

fn guest_params(doc: const wcomp::WitDoc&, f: wcomp::WitFunc) -> GuestLayout {
    var layout = GuestLayout {};
    for i in f.params_start..f.params_start+f.params_len {
        let field = guest_layout(doc, f.scope, wcomp::wit_str(doc, doc.params[i].ty));
        if field.align > layout.align { layout.align = field.align; }
        layout.size = abi_align(layout.size, field.align) + field.size;
        layout.flat += field.flat;
    }
    layout.size = abi_align(layout.size, layout.align);
    return layout;
}

recursive fn guest_type(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) {
    if wit_generic(ty, "list") || wit_generic(ty, "option") {
        out.append(if ty[0] == 'l' { "::std::vec::Vec<" } else { "::core::option::Option<" });
        guest_type(out, doc, scope, type_arg(ty, 0));
        out.push('>');
        return;
    }
    let layout = guest_layout(doc, scope, ty);
    if wit_generic(ty, "result") {
        out.append("::core::result::Result<");
        for i in 2 {
            if i > 0 { out.append(", "); }
            let arm = guest_case_type(doc, layout, ty, i);
            if arm.len == 0 { out.append("()"); }
            else { guest_type(out, doc, scope, arm); }
        }
        out.push('>');
        return;
    }
    if layout.definition < 0 { guest_scalar_type(out, ty, scope >= 0); return; }
    let origin = type_origin(doc, layout.definition);
    if origin.owner >= 0 { type_path(out, doc, scope, origin); }
    else { rust_ident(out, ty, IdentCase.Camel); }
    if layout.resource && !layout.owns { out.append("Borrow<'_>"); }
}

fn guest_record(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, td: wcomp::WitTypeDef, name: const u8[:], serde: bool, err: u8[>..]&) {
    if td.kind != wcomp::WitItemKind.Record { err.append("unsupported WIT feature: guest type declaration"); return; }
    format(out, "    /// Generated from WIT record \x60", name, "\x60.\n");
    var owned = false;
    var eligible = serde;
    for i in td.fields_start..td.fields_start+td.fields_len {
        let field = wcomp::wit_str(doc, doc.params[i].ty);
        let leaf = guest_layout(doc, scope, field);
        if leaf.owns { owned = true; }
        if leaf.resource || leaf.owns { eligible = false; }
        if (async_handle(field) && field != "error-context") || (leaf.flags && leaf.flat > 2) { eligible = false; }
    }
    out.append("    #[derive(");
    if !owned { out.append("::core::clone::Clone, "); }
    out.append("::core::fmt::Debug, ::core::cmp::PartialEq");
    if eligible { out.append(", serde::Serialize, serde::Deserialize"); }
    out.append(")]\n    pub struct ");
    rust_ident(out, name, IdentCase.Camel);
    out.append(" {\n");
    for i in td.fields_start..td.fields_start+td.fields_len {
        let field = doc.params[i];
        let ty = wcomp::wit_str(doc, field.ty);
        if guest_layout(doc, scope, ty).flat == 0 { err.append("unsupported WIT feature: guest record field"); return; }
        let label = wcomp::wit_str(doc, field.name);
        if label.len > 4000 { err.append("unsupported WIT feature: guest field name too long"); return; }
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
            if td.kind == wcomp::WitItemKind.Resource {
                guest_resource(out, doc, scope, name);
            } else if td.kind == wcomp::WitItemKind.Enum || td.kind == wcomp::WitItemKind.Variant {
                guest_enum(out, doc, scope, td, name, serde);
            } else if td.kind == wcomp::WitItemKind.Flags {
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

// The owned Rust type has a destructor and no Clone implementation. The
// borrow type carries a lifetime and never releases the underlying handle.
fn guest_resource(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, wit_name: const u8[:]) {
    var rust_name: u8[>..] = [];
    rust_ident(rust_name, wit_name, IdentCase.Camel);
    var drop_module: u8[>..] = [];
    wcomp::wit_interface_id(doc, doc.interfaces[scope], drop_module);
    var drop_link_name: u8[>..] = [];
    format(drop_link_name, "[resource-drop]", wit_name);
    format(out, "    /// Owned guest resource handle for WIT resource \x60", wit_name, "\x60 (\x60own<", wit_name, ">\x60).\n");
    format(out, "    /// Dropping this handle invokes the canonical \x60", drop_link_name, "\x60 intrinsic.\n");
    out.append("    #[derive(::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]\n");
    format(out, "    pub struct ", rust_name, " {\n");
    out.append("        handle: u32,\n");
    out.append("    }\n");
    format(out, "    impl ", rust_name, " {\n");
    out.append("        /// Wraps a raw owned Component Model resource table handle ID.\n");
    out.append("        ///\n");
    out.append("        /// # Safety\n");
    format(out, "        /// \x60handle\x60 must be a valid, uniquely owned handle for WIT resource \x60", wit_name, "\x60.\n");
    out.append("        pub const unsafe fn from_handle(handle: u32) -> Self { Self { handle } }\n");
    out.append("        /// Returns the raw resource table handle ID without transferring ownership.\n");
    out.append("        pub const fn handle(&self) -> u32 { self.handle }\n");
    format(out, "        /// Borrows this owned handle for passing to \x60borrow<", wit_name, ">\x60 parameters.\n");
    format(out, "        pub const fn borrow(&self) -> ", rust_name, "Borrow<'_> {\n");
    format(out, "            ", rust_name, "Borrow { handle: self.handle, _marker: ::core::marker::PhantomData }\n");
    out.append("        }\n");
    out.append("        /// Consumes this owned handle and returns the raw handle ID without calling \x60Drop\x60.\n");
    out.append("        pub fn into_handle(self) -> u32 {\n");
    out.append("            let this = ::core::mem::ManuallyDrop::new(self);\n");
    out.append("            this.handle\n");
    out.append("        }\n");
    out.append("    }\n");
    format(out, "    impl ::core::ops::Drop for ", rust_name, " {\n");
    out.append("        fn drop(&mut self) {\n");
    format(out, "            #[link(wasm_import_module = \"", drop_module, "\")]\n");
    out.append("            unsafe extern \"C\" {\n");
    format(out, "                #[link_name = \"", drop_link_name, "\"]\n");
    out.append("                fn __wtime_resource_drop(handle: u32);\n");
    out.append("            }\n");
    out.append("            // SAFETY: \x60self\x60 exclusively owns this resource handle until drop.\n");
    out.append("            unsafe { __wtime_resource_drop(self.handle) };\n");
    out.append("        }\n");
    out.append("    }\n");
    out.append("\n");
    format(out, "    /// Borrowed guest resource handle for WIT resource \x60", wit_name, "\x60 (\x60borrow<", wit_name, ">\x60).\n");
    format(out, "    /// Does not own the resource and never invokes \x60", drop_link_name, "\x60 on drop.\n");
    out.append("    #[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]\n");
    format(out, "    pub struct ", rust_name, "Borrow<'a> {\n");
    out.append("        handle: u32,\n");
    format(out, "        _marker: ::core::marker::PhantomData<&'a ", rust_name, ">,\n");
    out.append("    }\n");
    format(out, "    impl<'a> ", rust_name, "Borrow<'a> {\n");
    out.append("        /// Wraps a raw borrowed Component Model resource handle ID.\n");
    out.append("        ///\n");
    out.append("        /// # Safety\n");
    out.append("        /// \x60handle\x60 must remain valid for at least the lifetime \x60'a\x60.\n");
    out.append("        pub const unsafe fn from_handle(handle: u32) -> Self {\n");
    out.append("            Self { handle, _marker: ::core::marker::PhantomData }\n");
    out.append("        }\n");
    out.append("        /// Returns the raw resource table handle ID.\n");
    out.append("        pub const fn handle(self) -> u32 { self.handle }\n");
    out.append("    }\n");
    format(out, "    impl<'a> ::core::convert::From<&'a ", rust_name, "> for ", rust_name, "Borrow<'a> {\n");
    format(out, "        fn from(owned: &'a ", rust_name, ") -> Self { owned.borrow() }\n");
    out.append("    }\n");
    out.append("\n");
}

fn guest_enum(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, td: wcomp::WitTypeDef, name: const u8[:], serde: bool) {
    var rust: u8[>..] = [];
    rust_ident(rust, name, IdentCase.Camel);
    let variant = td.kind == wcomp::WitItemKind.Variant;
    let kind = if variant { "variant" } else { "enum" };
    format(out, "    /// Generated from WIT ", kind, " \x60", name, "\x60.\n    #[derive(::core::clone::Clone, ");
    if !variant { out.append("::core::marker::Copy, "); }
    out.append("::core::fmt::Debug, ::core::cmp::PartialEq");
    if !variant { out.append(", ::core::cmp::Eq, ::core::hash::Hash"); }
    if serde { out.append(", serde::Serialize, serde::Deserialize"); }
    out.append(")]\n");
    if !variant { out.append("    #[repr(u32)]\n"); }
    format(out, "    pub enum ", rust, " {\n");
    var cases = Names {};
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        let label = wcomp::wit_str(doc, f.name);
        var base: u8[>..] = [];
        rust_ident(base, label, IdentCase.Camel);
        unique(cases, base);
        format(out, "        /// ", if variant { "Variant case" } else { "Case" }, " \x60", label, "\x60.\n        ", at_name(cases, i));
        if !variant { format(out, " = ", i); }
        else if f.ty.len > 0 {
            out.push('(');
            guest_type(out, doc, scope, wcomp::wit_str(doc, f.ty));
            out.push(')');
        }
        out.append(",\n");
    }
    out.append("    }\n");
    out.push('\n');
}
