namespace wbind;

import std;
import component.wit;
import component.layout;
import bindgen.ident;
import bindgen.types;
import bindgen.host_values;
import bindgen.flags;

fn emit_host_types(out: u8[>..]&, registrations: u8[>..]&, doc: const wcomp::WitDoc&, index: i64, opts: Options, err: u8[>..]&) {
    var ids: i64[>..] = [];
    var labels: wcomp::WitSpan[>..] = [];
    interface_types(doc, index, ids, labels, err);
    if err.len > 0 { return; }
    for i in ids.len {
        let td = doc.typedefs[ids[i]];
        let origin = type_origin(doc, ids[i]);
        if origin.owner < 0 { err.append("unresolved WIT type import"); return; }
        let name = wcomp::wit_str(doc, labels[i]);
        if origin.owner == index && name == wcomp::wit_str(doc, origin.name) {
            var rust: u8[>..] = [];
            rust_ident(rust, name, IdentCase.Camel);
            let scope = HostScope { source: definition_scope(doc, ids[i]), target: index };
            for j in td.fields_start..td.fields_start+td.fields_len {
                let field = wcomp::wit_str(doc, doc.params[j].ty);
                if field.len > 0 && !host_supported(doc, scope.source, field) {
                    format(err, "unsupported WIT feature: host field type ", field);
                    return;
                }
            }
            if td.kind == wcomp::WitItemKind.Resource {
                host_resource(out, opts.prefix, name, rust, resource_number(doc, ids[i]));
            } else if td.kind == wcomp::WitItemKind.TypeAlias {
                format(out, "    /// Type alias for WIT \x60", name, "\x60.\n    pub type ", rust, " = ");
                host_type(out, doc, scope, wcomp::wit_str(doc, doc.params[td.fields_start].ty));
                out.append(";\n");
            } else if td.kind == wcomp::WitItemKind.Flags {
                var exposed = td;
                if exposed.fields_len > 64 { exposed.fields_len = 32; }
                emit_flags(out, doc, exposed, name, opts.serde);
                host_flags_conversion(out, opts.prefix, name, rust, exposed.fields_len > 32);
            } else if td.kind == wcomp::WitItemKind.Record {
                host_record(out, doc, scope, td, opts, name, rust);
            } else if td.kind == wcomp::WitItemKind.Enum || td.kind == wcomp::WitItemKind.Variant {
                host_cases(out, doc, scope, td, opts, name, rust);
            } else { err.append("unsupported WIT feature: host type"); return; }
            out.push('\n');
        } else {
            if name == wcomp::wit_str(doc, origin.name) { out.append("    pub use "); }
            else {
                out.append("    pub type ");
                rust_ident(out, name, IdentCase.Camel);
                out.append(" = ");
            }
            type_path(out, doc, index, origin);
            out.append(";\n\n");
        }
        if td.kind == wcomp::WitItemKind.Resource {
            format(registrations, "        __wtime_target.resource(\"", name, "\", ", opts.prefix, "::ResourceTypeId(", resource_number(doc, ids[i]), "), ", opts.prefix, "::NativeResourceDestructor::None)?;\n");
            continue;
        }
        format(registrations, "        __wtime_target.ty(\"", name, "\", ", opts.prefix, "::ComponentType::Val(");
        host_valtype(registrations, doc, index, opts.prefix, name, 0, ids[i]);
        registrations.append("));\n");
    }
}

fn host_try_from(out: u8[>..]&, p: const u8[:], name: const u8[:], rust: const u8[:], kind: const u8[:], fields: const u8[:]) {
    format(out, "    impl ::core::convert::TryFrom<", p, "::ComponentVal> for ", rust, " {\n        type Error = ", p, "::ComponentError;\n");
    format(out, "        fn try_from(__wtime_val: ", p, "::ComponentVal) -> ::core::result::Result<Self, ", p, "::ComponentError> {\n");
    format(out, "            let ", p, "::ComponentVal::", kind, fields, " = __wtime_val else {\n");
    format(out, "                return ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected ComponentVal::", kind, " for ", name, "\"));\n            };\n");
}

fn host_from(out: u8[>..]&, p: const u8[:], rust: const u8[:]) {
    format(out, "        }\n    }\n    impl ::core::convert::From<", rust, "> for ", p, "::ComponentVal {\n        fn from(__wtime_v: ", rust, ") -> Self {\n");
}

fn host_flags_conversion(out: u8[>..]&, p: const u8[:], name: const u8[:], rust: const u8[:], wide: bool) {
    host_try_from(out, p, name, rust, "Flags", "(__wtime_words)");
    if wide {
        out.append("            let __wtime_lo = u64::from(__wtime_words.first().copied().unwrap_or(0));\n");
        out.append("            let __wtime_hi = u64::from(__wtime_words.get(1).copied().unwrap_or(0));\n");
        out.append("            ::core::result::Result::Ok(Self(__wtime_lo | (__wtime_hi << 32)))\n");
    } else { out.append("            ::core::result::Result::Ok(Self(__wtime_words.first().copied().unwrap_or(0)))\n"); }
    host_from(out, p, rust);
    format(out, "            ", p, "::ComponentVal::");
    if wide { out.append("Flags(::std::vec![__wtime_v.0 as u32, (__wtime_v.0 >> 32) as u32])"); }
    else { out.append("flags_u32(__wtime_v.0)"); }
    out.append("\n        }\n    }\n");
}

fn host_cases(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, td: wcomp::WitTypeDef, opts: Options, name: const u8[:], rust: const u8[:]) {
    let p = opts.prefix;
    let variant = td.kind == wcomp::WitItemKind.Variant;
    let kind = if variant { "variant" } else { "enum" };
    format(out, "    /// Generated from WIT ", kind, " \x60", name, "\x60.\n    #[derive(::core::clone::Clone, ");
    if !variant { out.append("::core::marker::Copy, "); }
    out.append("::core::fmt::Debug, ::core::cmp::PartialEq");
    if !variant { out.append(", ::core::cmp::Eq, ::core::hash::Hash"); }
    if opts.serde { out.append(", serde::Serialize, serde::Deserialize"); }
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
            host_type(out, doc, scope, wcomp::wit_str(doc, f.ty));
            out.push(')');
        }
        out.append(",\n");
    }
    out.append("    }\n");
    host_try_from(out, p, name, rust, host_kind(td.kind), if variant { " { discriminant: __wtime_disc, payload: __wtime_payload, .. }" } else { " { discriminant: __wtime_disc, .. }" });
    out.append("            match __wtime_disc {\n");
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        let label = wcomp::wit_str(doc, f.name);
        format(out, "                ", i, " => ");
        if f.ty.len == 0 { format(out, "::core::result::Result::Ok(Self::", at_name(cases, i), "),\n"); }
        else {
            format(out, "{\n                    let __wtime_raw_payload = *__wtime_payload.ok_or_else(|| ", p, "::ComponentError::canon(\"missing payload for variant case '", label, "'\"))?;\n");
            format(out, "                    ::core::result::Result::Ok(Self::", at_name(cases, i), "(");
            host_lift(out, doc, scope, p, wcomp::wit_str(doc, f.ty), "__wtime_raw_payload");
            out.append("))\n                }\n");
        }
    }
    format(out, "                __wtime_other => ::core::result::Result::Err(", p, "::ComponentError::canon(::std::format!(\"invalid ", kind, " discriminant {__wtime_other} for ", name, "\"))),\n            }\n");
    host_from(out, p, rust);
    out.append("            match __wtime_v {\n");
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        format(out, "                ", rust, "::", at_name(cases, i));
        if f.ty.len > 0 { out.append("(__wtime_p)"); }
        format(out, " => ", p, "::ComponentVal::", if variant { "variant" } else { "enum_val" }, "(", i, ", \"", wcomp::wit_str(doc, f.name), "\"");
        if variant {
            out.append(", ::core::option::Option::");
            if f.ty.len == 0 { out.append("None"); }
            else {
                out.append("Some(");
                host_lower(out, doc, scope.source, p, wcomp::wit_str(doc, f.ty), "__wtime_p");
                out.push(')');
            }
        }
        out.append("),\n");
    }
    out.append("            }\n        }\n    }\n");
}

fn host_record_init(out: u8[>..]&, names: const Names&) {
    out.append("            ::core::result::Result::Ok(Self {\n");
    for i in names.ends.len { format(out, "                ", at_name(names, i), ": __wtime_f_", i, ",\n"); }
    out.append("            })\n");
}

fn host_record(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, td: wcomp::WitTypeDef, opts: Options, name: const u8[:], rust: const u8[:]) {
    let p = opts.prefix;
    format(out, "    /// Generated from WIT record \x60", name, "\x60.\n    #[derive(::core::clone::Clone, ::core::fmt::Debug, ::core::cmp::PartialEq");
    if opts.serde { out.append(", serde::Serialize, serde::Deserialize"); }
    format(out, ")]\n    pub struct ", rust, " {\n");
    var names = Names {};
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        let label = wcomp::wit_str(doc, f.name);
        var base: u8[>..] = [];
        rust_ident(base, label);
        unique(names, base);
        format(out, "        /// Field \x60", label, "\x60.\n        pub ", at_name(names, i), ": ");
        host_type(out, doc, scope, wcomp::wit_str(doc, f.ty));
        out.append(",\n");
    }
    out.append("    }\n");
    host_try_from(out, p, name, rust, "Record", "(__wtime_fields)");
    out.append("            let mut __wtime_iter = __wtime_fields.into_iter();\n");
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        var arg: u8[>..] = [];
        format(arg, "__wtime_raw_", i);
        format(out, "            let (_, ", arg, ") = __wtime_iter.next().ok_or_else(|| ", p, "::ComponentError::canon(\"missing record field '", wcomp::wit_str(doc, f.name), "'\"))?;\n");
        format(out, "            let __wtime_f_", i, " = ");
        host_lift(out, doc, scope, p, wcomp::wit_str(doc, f.ty), arg);
        out.append(";\n");
    }
    host_record_init(out, names);
    host_from(out, p, rust);
    format(out, "            ", p, "::ComponentVal::Record(::std::vec![\n");
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        var arg: u8[>..] = [];
        format(arg, "__wtime_v.", at_name(names, i));
        format(out, "                (::std::string::String::from(\"", wcomp::wit_str(doc, f.name), "\"), ");
        host_lower(out, doc, scope.source, p, wcomp::wit_str(doc, f.ty), arg);
        out.append("),\n");
    }
    out.append("            ])\n        }\n    }\n");
    host_record_abi(out, doc, scope, td, names, p, rust);
}

// Zero alignment marks a type that cannot use the typed host traits.
struct RecordLayout {
    align: i64 = 0,
    size: i64 = 0,
    flat: i64 = 0,
}

fn aligned_size(n: i64, alignment: i64) -> i64 { (n+alignment-1) & (0-alignment) }

fn append_field(total: RecordLayout&, field: RecordLayout) -> i64 {
    let offset = aligned_size(total.size, field.align);
    if field.align > total.align { total.align = field.align; }
    total.size = offset+field.size;
    total.flat += field.flat;
    return offset;
}

recursive fn host_layout(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:], depth: i64 = 0) -> RecordLayout {
    if depth > 128 { return RecordLayout {}; }
    if ty.len == 0 || ty == "_" { return RecordLayout { align: 1, .. }; }
    if ty == "string" || ty == "list<u8>" { return RecordLayout { align: 4, size: 8, flat: 2 }; }
    if primitive(ty) {
        let n = wcomp::canon_prim_size(ty) as i64;
        return RecordLayout { align: n, size: n, flat: 1 };
    }
    let alias = host_alias(doc, scope, ty);
    if alias >= 0 { return host_layout(doc, definition_scope(doc, alias), alias_target(doc, alias), depth+1); }
    var layout = RecordLayout {};
    if result_type(ty) || wit_generic(ty, "option") {
        for i in 2 {
            let item = host_layout(doc, scope, type_arg(ty, i), depth+1);
            if item.align == 0 { return RecordLayout {}; }
            if item.align > layout.align { layout.align = item.align; }
            if item.size > layout.size { layout.size = item.size; }
            if item.flat > layout.flat { layout.flat = item.flat; }
        }
        layout.flat += 1;
        layout.size += layout.align;
    } else if wit_generic(ty, "tuple") {
        for i in 5 {
            let arg = type_arg(ty, i);
            if arg.len == 0 { break; }
            if i == 4 { return RecordLayout {}; }
            let item = host_layout(doc, scope, arg, depth+1);
            if item.align == 0 { return RecordLayout {}; }
            append_field(layout, item);
        }
    } else {
        let id = resolve_type(doc, scope, ty);
        if id < 0 { return RecordLayout {}; }
        let td = doc.typedefs[id];
        if td.kind != wcomp::WitItemKind.Record { return RecordLayout {}; }
        let owner = definition_scope(doc, id);
        for i in td.fields_start..td.fields_start+td.fields_len {
            let item = host_layout(doc, owner, wcomp::wit_str(doc, doc.params[i].ty), depth+1);
            if item.align == 0 { return RecordLayout {}; }
            append_field(layout, item);
        }
    }
    if layout.align > 0 { layout.size = aligned_size(layout.size, layout.align); }
    return layout;
}

fn record_match(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, td: wcomp::WitTypeDef, p: const u8[:], operation: const u8[:]) {
    format(out, "        fn matches_val_type(__wtime_ty: &", p, "::ValType) -> bool {\n");
    format(out, "            let ", p, "::ValType::Record(__wtime_fields) = __wtime_ty else { return false; };\n");
    format(out, "            if __wtime_fields.len() != ", td.fields_len, " { return false; }\n");
    for i in td.fields_len {
        let f = doc.params[td.fields_start+i];
        format(out, "            if __wtime_fields[", i, "].0 != \"", wcomp::wit_str(doc, f.name), "\" || !<");
        host_type(out, doc, scope, wcomp::wit_str(doc, f.ty));
        format(out, " as ", p, "::", operation, ">::matches_val_type(&__wtime_fields[", i, "].1) { return false; }\n");
    }
    out.append("            true\n        }\n");
}

fn record_store_params(out: u8[>..]&, p: const u8[:], loading: bool) {
    format(out, "            __wtime_store: ", if loading { "" } else { "&mut " }, p, if loading { "::StoreContext" } else { "::StoreContextMut" }, "<'_, T>,\n");
    format(out, "            __wtime_opts: &", p, "::NativeCanonOptions,\n");
    if !loading {
        format(out, "            __wtime_realloc: ::core::option::Option<", p, "::TypedFunc<(i32, i32, i32, i32), i32>>,\n");
    }
}

fn host_record_abi(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, td: wcomp::WitTypeDef, names: const Names&, p: const u8[:], rust: const u8[:]) {
    if td.fields_len == 0 { return; }
    var offsets: i64[>..] = [];
    var layout = RecordLayout {};
    for i in td.fields_start..td.fields_start+td.fields_len {
        let field = host_layout(doc, scope.source, wcomp::wit_str(doc, doc.params[i].ty));
        if field.align == 0 { return; }
        offsets.push(append_field(layout, field));
    }
    layout.size = aligned_size(layout.size, layout.align);
    let single = td.fields_len == 1 && layout.flat == 1;
    let first = wcomp::wit_str(doc, doc.params[td.fields_start].ty);
    for pass in 2 {
        let lift = pass == 1;
        let operation = if lift { "ComponentLift" } else { "ComponentLower" };
        format(out, "    impl ", p, "::", operation, " for ", rust, " {\n        const FLAT_LEN: usize = ", layout.flat, ";\n");
        format(out, "        const MEM_ALIGN: u32 = ", layout.align, ";\n        const MEM_SIZE: u32 = ", layout.size, ";\n");
        if !lift { out.append("        type FastScalar = i32;\n        type DirectCoreParams = ();\n"); }
        else if single {
            out.append("        type CoreResult = <");
            host_type(out, doc, scope, first);
            format(out, " as ", p, "::ComponentLift>::CoreResult;\n");
        } else { out.append("        type CoreResult = i32;\n"); }
        record_match(out, doc, scope, td, p, operation);
        if !lift {
            format(out, "        fn push_flat_types(__wtime_out: &mut ", p, "::FlatTypeBuf) {\n");
            for i in td.fields_start..td.fields_start+td.fields_len {
                out.append("            <");
                host_type(out, doc, scope, wcomp::wit_str(doc, doc.params[i].ty));
                format(out, " as ", p, "::ComponentLower>::push_flat_types(__wtime_out);\n");
            }
            out.append("        }\n        fn lower_flat<T>(\n            self,\n");
            record_store_params(out, p, false);
            format(out, "            __wtime_out: &mut ", p, "::FlatValBuf,\n        ) -> ", p, "::Result<()> {\n");
            for i in td.fields_len {
                format(out, "            self.", at_name(names, i), ".lower_flat(__wtime_store, __wtime_opts, __wtime_realloc, __wtime_out)?;\n");
            }
            out.append("            ::core::result::Result::Ok(())\n        }\n        fn store_mem<T>(\n            self,\n");
        } else {
            out.append("        fn lift_core_result<T>(\n");
            record_store_params(out, p, true);
            format(out, "            __wtime_raw: Self::CoreResult,\n        ) -> ", p, "::Result<Self> {\n");
            if single {
                out.append("            let __wtime_f_0 = <");
                host_type(out, doc, scope, first);
                format(out, " as ", p, "::ComponentLift>::lift_core_result(__wtime_store, __wtime_opts, __wtime_raw)?;\n");
                format(out, "            ::core::result::Result::Ok(Self { ", at_name(names, 0), ": __wtime_f_0 })\n");
            } else { out.append("            Self::load_mem(__wtime_store, __wtime_opts, __wtime_raw as u32)\n"); }
            out.append("        }\n        fn load_mem<T>(\n");
        }
        record_store_params(out, p, lift);
        format(out, "            __wtime_ptr: u32,\n        ) -> ", p, "::Result<", if lift { "Self" } else { "()" }, "> {\n");
        format(out, "            if !__wtime_ptr.is_multiple_of(Self::MEM_ALIGN) {\n                return ::core::result::Result::Err(", p, "::component_err(", p, "::ComponentError::canon(\"unaligned record pointer\")));\n            }\n");
        for i in td.fields_len {
            format(out, "            let __wtime_field_ptr = __wtime_ptr.checked_add(", offsets[i], ").ok_or_else(|| ", p, "::component_err(", p, "::ComponentError::canon(\"record field pointer overflow\")))?;\n");
            if lift {
                format(out, "            let __wtime_f_", i, " = <");
                host_type(out, doc, scope, wcomp::wit_str(doc, doc.params[td.fields_start+i].ty));
                format(out, " as ", p, "::ComponentLift>::load_mem(__wtime_store, __wtime_opts, __wtime_field_ptr)?;\n");
            } else { format(out, "            self.", at_name(names, i), ".store_mem(__wtime_store, __wtime_opts, __wtime_realloc, __wtime_field_ptr)?;\n"); }
        }
        if lift { host_record_init(out, names); }
        else {
            out.append("            ::core::result::Result::Ok(())\n        }\n        fn collect_guest_allocs(\n            &self,\n");
            format(out, "            __wtime_opts: &", p, "::NativeCanonOptions,\n            __wtime_out: &mut ::std::vec::Vec<(u32, u32)>,\n        ) -> ", p, "::Result<()> {\n");
            for i in td.fields_len {
                format(out, "            self.", at_name(names, i), ".collect_guest_allocs(__wtime_opts, __wtime_out)?;\n");
            }
            out.append("            ::core::result::Result::Ok(())\n");
        }
        out.append("        }\n    }\n");
    }
}

fn host_resource(out: u8[>..]&, p: const u8[:], name: const u8[:], rust: const u8[:], id: i64) {
    format(out, "    /// Typed resource handle wrapper for WIT resource \x60", name, "\x60.\n");
    out.append("    #[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]\n");
    format(out, "    pub struct ", rust, "(pub u32);\n    impl ", rust, " {\n        /// Nominal resource type ID assigned during WIT parsing.\n");
    format(out, "        pub const TYPE_ID: ", p, "::ResourceTypeId = ", p, "::ResourceTypeId(", id, ");\n");
    out.append("        /// Wraps a raw resource table handle ID.\n        pub const fn new(handle: u32) -> Self { Self(handle) }\n");
    out.append("        /// Returns the raw resource table handle ID.\n        pub const fn raw(self) -> u32 { self.0 }\n");
    for i in 2 {
        let kind = if i == 0 { "Own" } else { "Borrow" };
        let method = if i == 0 { "own" } else { "borrow" };
        format(out, "        /// Converts this handle into ", if i == 0 { "an owned" } else { "a borrowed" }, " [\x60", p, "::ComponentVal::", kind, "\x60].\n");
        format(out, "        pub const fn into_", method, "(self) -> ", p, "::ComponentVal {\n            ", p, "::ComponentVal::", kind, "(", p, "::ResourceHandle::", method, "(Self::TYPE_ID, self.0, self.0))\n        }\n");
    }
    format(out, "    }\n    impl ::core::convert::TryFrom<", p, "::ComponentVal> for ", rust, " {\n        type Error = ", p, "::ComponentError;\n");
    format(out, "        fn try_from(__wtime_val: ", p, "::ComponentVal) -> ::core::result::Result<Self, ", p, "::ComponentError> {\n            match __wtime_val {\n");
    format(out, "                ", p, "::ComponentVal::Own(__wtime_h) | ", p, "::ComponentVal::Borrow(__wtime_h) => ::core::result::Result::Ok(Self(if __wtime_h.table_id != 0 { __wtime_h.table_id } else { __wtime_h.rep })),\n");
    format(out, "                _ => ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected resource handle for ", name, "\")),\n            }\n        }\n    }\n");
    format(out, "    impl ::core::convert::From<", rust, "> for ", p, "::ComponentVal {\n        fn from(__wtime_h: ", rust, ") -> Self { __wtime_h.into_own() }\n    }\n");
}
