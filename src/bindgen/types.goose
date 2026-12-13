namespace wbind;

import std;
import bindgen.ident;
import bindgen.codegen;
import component.wit;

struct Options {
    prefix: const u8[:] = "wtime_component_host",
    world: const u8[:] = "",
    selected: bool = false,
    async_exports: bool = false,
    async_imports: bool = false,
    guest: bool = false,
    serde: bool = false,
}

fn earlier(a: const u8[:], b: const u8[:]) -> bool {
    for i in a.len {
        if i >= b.len { return false; }
        if a[i] != b[i] { return a[i] < b[i]; }
    }
    return a.len < b.len;
}

fn primitive(ty: const u8[:]) -> bool {
    return ty == "bool" || ty == "string" || ty == "char" || ty == "f32" || ty == "f64"
        || ty == "s8" || ty == "u8" || ty == "s16" || ty == "u16"
        || ty == "s32" || ty == "u32" || ty == "s64" || ty == "u64";
}

fn rust_type(out: u8[>..]&, ty: const u8[:]) {
    if ty == "string" { out.append("::std::string::String"); }
    else if ty.len == 0 { out.append("()"); }
    else { map_wit_type_rust(out, ty); }
}

fn wit_generic(ty: const u8[:], name: const u8[:]) -> bool {
    return ty.len > name.len+2 && ty[..name.len] == name && ty[name.len] == '<' && ty[ty.len-1] == '>';
}

fn resolve_type(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) -> i64 {
    if scope >= 0 {
        let iface = doc.interfaces[scope];
        for i in iface.types_start..iface.types_start+iface.types_len {
            if wcomp::wit_str(doc, doc.typedefs[i].name) == ty { return i; }
        }
        for i in iface.uses_start..iface.uses_start+iface.uses_len {
            if wcomp::wit_str(doc, doc.uses[i].local) == ty { return doc.uses[i].definition; }
        }
    } else {
        let w = doc.worlds[-1-scope];
        for i in w.uses_start..w.uses_start+w.uses_len {
            let item = doc.world_uses[i];
            if wcomp::wit_str(doc, item.local) == ty {
                return item.definition;
            }
        }
    }
    return -1;
}

fn definition_scope(doc: const wcomp::WitDoc&, id: i64) -> i64 {
    for i in doc.interfaces.len {
        let iface = doc.interfaces[i];
        if id >= iface.types_start && id < iface.types_start+iface.types_len { return i; }
    }
    return -1;
}

// Records are structural WIT types. Share one Rust definition among
// equivalent declarations and imports, including differently named aliases.
struct TypeOrigin {
    owner: i64 = -1,
    name: wcomp::WitSpan = wcomp::WitSpan {},
}

fn same_named_type(doc: const wcomp::WitDoc&, left: i64, right: i64) -> bool {
    if left < 0 || right < 0 { return false; }
    if left == right { return true; }
    let a = doc.typedefs[left];
    let b = doc.typedefs[right];
    if a.kind == wcomp::WitItemKind.Resource || a.kind == wcomp::WitItemKind.TypeAlias || b.kind != a.kind || a.fields_len != b.fields_len { return false; }
    for i in a.fields_len {
        let x = doc.params[a.fields_start+i];
        let y = doc.params[b.fields_start+i];
        if wcomp::wit_str(doc, x.name) != wcomp::wit_str(doc, y.name) || wcomp::wit_str(doc, x.ty) != wcomp::wit_str(doc, y.ty) { return false; }
    }
    return true;
}

// Bindings include root interfaces and dependency interfaces exposed by
// root worlds. Other packages can supply definitions without owning a
// generated module.
fn emitted_interface(doc: const wcomp::WitDoc&, idx: i64) -> bool {
    let root = wcomp::wit_str(doc, doc.package_name);
    if wcomp::wit_str(doc, doc.interfaces[idx].package_name) == root { return true; }
    for w in doc.worlds {
        if wcomp::wit_str(doc, w.package_name) != root { continue; }
        for i in w.imports_start..w.exports_start+w.exports_len {
            if doc.world_items[i].iface == idx { return true; }
        }
    }
    return false;
}

fn type_origin(doc: const wcomp::WitDoc&, definition: i64) -> TypeOrigin {
    // Match the reference order by function count, module and WIT name.
    var best = TypeOrigin {};
    var best_module: u8[>..] = [];
    for idx in doc.interfaces.len {
        let iface = doc.interfaces[idx];
        if !emitted_interface(doc, idx) { continue; }
        var label = wcomp::WitSpan {};
        for i in iface.types_start..iface.types_start+iface.types_len {
            if !same_named_type(doc, definition, i) { continue; }
            let name = doc.typedefs[i].name;
            if label.len == 0 || earlier(wcomp::wit_str(doc, name), wcomp::wit_str(doc, label)) { label = name; }
        }
        for i in iface.uses_start..iface.uses_start+iface.uses_len {
            if !same_named_type(doc, definition, doc.uses[i].definition) { continue; }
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
        best = TypeOrigin { owner: idx, name: label };
    }
    return best;
}

fn type_path(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, origin: TypeOrigin) {
    if scope != origin.owner {
        if scope >= 0 { out.append("super::"); }
        module_ident(out, wcomp::wit_str(doc, doc.interfaces[origin.owner].name));
        out.append("::");
    }
    rust_ident(out, wcomp::wit_str(doc, origin.name), IdentCase.Camel);
}

fn interface_types(doc: const wcomp::WitDoc&, scope: i64, ids: i64[>..]&, labels: wcomp::WitSpan[>..]&, err: u8[>..]&) {
    let iface = doc.interfaces[scope];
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
}

fn world_types(out: u8[>..]&, doc: const wcomp::WitDoc&, order: const i64[:], err: u8[>..]&, guest: bool = false) {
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
        let origin = type_origin(doc, item.definition);
        if origin.owner < 0 { err.append("unsupported WIT feature: root type definition"); return; }
        let alias = wcomp::wit_str(doc, item.local) != wcomp::wit_str(doc, origin.name);
        if alias {
            out.append("pub type ");
            rust_ident(out, wcomp::wit_str(doc, item.local), IdentCase.Camel);
            out.append(" = ");
        } else { out.append("pub use "); }
        type_path(out, doc, -1, origin);
        if guest && doc.typedefs[item.definition].kind == wcomp::WitItemKind.Resource {
            if alias {
                out.append(";\npub type ");
                rust_ident(out, wcomp::wit_str(doc, item.local), IdentCase.Camel);
                out.append("Borrow<'a> = ");
            } else { out.append(";\npub use "); }
            type_path(out, doc, -1, origin);
            out.append(if alias { "Borrow<'a>" } else { "Borrow" });
        }
        out.append(";\n\n");
    }
}

// Read one argument at a time so nested tuples and results keep their commas.
fn type_arg(ty: const u8[:], index: i64) -> const u8[:] {
    var start: i64 = 0;
    while start < ty.len && ty[start] != '<' { start += 1; }
    if start == ty.len { return ""; }
    start += 1;
    var depth: i64 = 0;
    var arg: i64 = 0;
    for i in start..ty.len {
        let c = ty[i];
        if depth == 0 && (c == ',' || c == '>') {
            if arg == index {
                var end = i;
                while start < end && ty[start] <= 32 { start += 1; }
                while end > start && ty[end-1] <= 32 { end -= 1; }
                return ty[start..end];
            }
            start = i+1;
            arg += 1;
        } else if c == '<' { depth += 1; }
        else if c == '>' { depth -= 1; }
    }
    return "";
}

fn resource_type(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) -> i64 {
    let name = if wit_generic(ty, "borrow") || wit_generic(ty, "own") { type_arg(ty, 0) } else { ty };
    let id = resolve_type(doc, scope, name);
    if id < 0 || doc.typedefs[id].kind != wcomp::WitItemKind.Resource { return -1; }
    return id;
}

// Resource IDs follow the same ordering as type ownership, independent of
// the input file order or the runtime's process-wide resource counter.
fn resource_number(doc: const wcomp::WitDoc&, id: i64) -> i64 {
    let origin = type_origin(doc, id);
    if origin.owner < 0 { return 0; }
    let owner = doc.interfaces[origin.owner];
    var module_name: u8[>..] = [];
    module_ident(module_name, wcomp::wit_str(doc, owner.name));
    var n: i64 = 1;
    for i in doc.typedefs.len {
        if i == id || doc.typedefs[i].kind != wcomp::WitItemKind.Resource { continue; }
        let other = type_origin(doc, i);
        if other.owner < 0 { continue; }
        let iface = doc.interfaces[other.owner];
        if iface.funcs_len != owner.funcs_len {
            if iface.funcs_len < owner.funcs_len { n += 1; }
        } else if other.owner == origin.owner {
            if earlier(wcomp::wit_str(doc, other.name), wcomp::wit_str(doc, origin.name)) { n += 1; }
        } else {
            var other_module: u8[>..] = [];
            module_ident(other_module, wcomp::wit_str(doc, iface.name));
            if earlier(other_module, module_name) { n += 1; }
        }
    }
    return n;
}

fn async_handle(ty: const u8[:]) -> bool {
    return ty == "future" || ty == "stream" || ty == "error-context" || wit_generic(ty, "future") || wit_generic(ty, "stream");
}

fn async_handle_decl(out: u8[>..]&, ty: const u8[:], name: const u8[:], p: const u8[:]) {
    let generic = ty != "error-context";
    let guest = p.len == 0;
    format(out, "/// Typed ", if guest { "guest " } else { "" }, "handle wrapper for Component Model Async \x60", ty);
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
    let description = if guest { "numeric " } else if generic { "Component Model Async " } else { "" };
    format(out, "    /// Wraps a raw ", description, label, " handle ID.\n    pub const fn new(handle: u32) -> Self {");
    let multiline = generic && !guest;
    out.append(if multiline { "\n        Self(handle" } else { " Self(handle" });
    if generic { out.append(", ::core::marker::PhantomData"); }
    out.append(if multiline { ")\n    }" } else { ") }" });
    format(out, "\n    /// Returns the raw numeric ", label, " handle ID.\n    pub const fn raw(self) -> u32 { self.0 }\n}\n");
    if guest { out.push('\n'); return; }
    let g = if generic { "<T>" } else { "" };
    let kind = name[..name.len-6];
    format(out, "impl", g, " ::core::convert::TryFrom<", p, "::ComponentVal> for ", name, g, " {\n    type Error = ", p, "::ComponentError;\n");
    format(out, "    fn try_from(__wtime_val: ", p, "::ComponentVal) -> ::core::result::Result<Self, ", p, "::ComponentError> {\n        match __wtime_val {\n");
    format(out, "            ", p, "::ComponentVal::", kind, "(__wtime_h) => ::core::result::Result::Ok(Self", if generic { "::new" } else { "" }, "(__wtime_h)),\n");
    format(out, "            _ => ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected ComponentVal::", kind, "\")),\n        }\n    }\n}\n");
    format(out, "impl", g, " ::core::convert::From<", name, g, "> for ", p, "::ComponentVal {\n    fn from(__wtime_h: ", name, g, ") -> Self {\n");
    format(out, "        ", p, "::ComponentVal::", kind, "(__wtime_h.0)\n    }\n}\n\n");
}

fn async_handles(out: u8[>..]&, doc: const wcomp::WitDoc&, order: const i64[:], prefix: const u8[:] = "") {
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
    var work: const u8[:][>..] = [];
    for span in spans { work.push(wcomp::wit_str(doc, span)); }
    while work.len > 0 {
        let ty = work[work.len-1];
        work.resize(work.len-1);
        var i: i64 = 0;
        while true {
            let item = type_arg(ty, i);
            if item.len == 0 { break; }
            work.push(item);
            i += 1;
        }
        if ty == "future" || wit_generic(ty, "future") { fut = true; }
        if ty == "stream" || wit_generic(ty, "stream") { stream = true; }
        if ty == "error-context" { context = true; }
    }
    if fut { async_handle_decl(out, "future", "FutureHandle", prefix); }
    if stream { async_handle_decl(out, "stream", "StreamHandle", prefix); }
    if context { async_handle_decl(out, "error-context", "ErrorContextHandle", prefix); }
}
