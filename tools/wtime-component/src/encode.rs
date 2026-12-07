//! WebAssembly Component Model binary encoder.
//!
//! Encodes [`DecodedComponent`] ASTs and individual Component Model sections (`0`–`11`) into
//! standard Component Model binary format (`\0asm`, version `0x0d 0x00`, layer `0x01 0x00`) that
//! round-trips cleanly through [`crate::binary::decode_and_validate`].

use wtime_types::{FuncType as CoreFuncType, IndexType, Limits, RefType, ValType as CoreValType};

use crate::binary::{COMPONENT_HEADER, CustomSection, DecodedComponent, DecodedSection};
use crate::types::{
    Alias, CanonFunc, CanonOpt, ComponentTypeDecl, CoreExternDesc, CoreInstanceExpr,
    CoreModuleDecl, CoreSort, CoreType, Export, ExternDesc, ExternName, Import, InstanceExpr,
    InstanceTypeDecl, RawComponentType, RawDefinedType, RawFuncType, RawValType, Sort,
    StartSection, TypeBound,
};

/// Encodes a complete [`DecodedComponent`] into standard Component Model binary bytes.
pub fn encode_component(component: &DecodedComponent) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&COMPONENT_HEADER);
    for section in &component.sections {
        match section {
            DecodedSection::Custom(custom) => encode_custom_section(&mut out, custom),
            DecodedSection::CoreModule(bytes) => encode_raw_section(&mut out, 1, bytes),
            DecodedSection::CoreInstances(exprs) => encode_core_instances_section(&mut out, exprs),
            DecodedSection::CoreTypes(types) => encode_core_types_section(&mut out, types),
            DecodedSection::Component(nested) => {
                let nested_bytes = encode_component(nested);
                encode_raw_component_section(&mut out, &nested_bytes);
            }
            DecodedSection::Instances(exprs) => encode_instances_section(&mut out, exprs),
            DecodedSection::Aliases(aliases) => encode_aliases_section(&mut out, aliases),
            DecodedSection::Types(types) => encode_types_section(&mut out, types),
            DecodedSection::Canonicals(canons) => encode_canonicals_section(&mut out, canons),
            DecodedSection::Start(start) => encode_start_section(&mut out, start),
            DecodedSection::Imports(imports) => encode_imports_section(&mut out, imports),
            DecodedSection::Exports(exports) => encode_exports_section(&mut out, exports),
        }
    }
    out
}

/// Appends a raw Component Model section (`id`, LEB128 length, `payload`).
pub(crate) fn encode_raw_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    write_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

/// Appends Section 0 (Custom section).
pub(crate) fn encode_custom_section(out: &mut Vec<u8>, custom: &CustomSection) {
    let mut payload = Vec::with_capacity(custom.name.len() + custom.data.len() + 5);
    write_string(&mut payload, &custom.name);
    payload.extend_from_slice(&custom.data);
    encode_raw_section(out, 0, &payload);
}

/// Appends Section 2 (Core instances).
pub(crate) fn encode_core_instances_section(out: &mut Vec<u8>, exprs: &[CoreInstanceExpr]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, exprs.len() as u32);
    for expr in exprs {
        match expr {
            CoreInstanceExpr::Instantiate { module, args } => {
                payload.push(0x00);
                write_u32(&mut payload, *module);
                write_u32(&mut payload, args.len() as u32);
                for (name, inst_idx) in args {
                    write_string(&mut payload, name);
                    payload.push(0x12);
                    write_u32(&mut payload, *inst_idx);
                }
            }
            CoreInstanceExpr::FromExports(exports) => {
                payload.push(0x01);
                write_u32(&mut payload, exports.len() as u32);
                for (name, sort, idx) in exports {
                    write_string(&mut payload, name);
                    write_core_sort(&mut payload, *sort);
                    write_u32(&mut payload, *idx);
                }
            }
        }
    }
    encode_raw_section(out, 2, &payload);
}

/// Appends Section 3 (Core types).
pub(crate) fn encode_core_types_section(out: &mut Vec<u8>, types: &[CoreType]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, types.len() as u32);
    for ty in types {
        write_core_type(&mut payload, ty);
    }
    encode_raw_section(out, 3, &payload);
}

/// Appends Section 4 (Embedded nested component) from already-encoded raw component bytes.
pub(crate) fn encode_raw_component_section(out: &mut Vec<u8>, component_bytes: &[u8]) {
    encode_raw_section(out, 4, component_bytes);
}

/// Appends Section 5 (Component instances).
pub(crate) fn encode_instances_section(out: &mut Vec<u8>, exprs: &[InstanceExpr]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, exprs.len() as u32);
    for expr in exprs {
        match expr {
            InstanceExpr::Instantiate { component, args } => {
                payload.push(0x00);
                write_u32(&mut payload, *component);
                write_u32(&mut payload, args.len() as u32);
                for (name, sort, idx) in args {
                    write_string(&mut payload, name);
                    write_sort(&mut payload, *sort);
                    write_u32(&mut payload, *idx);
                }
            }
            InstanceExpr::FromExports(exports) => {
                payload.push(0x01);
                write_u32(&mut payload, exports.len() as u32);
                for (name, sort, idx) in exports {
                    write_extern_name(&mut payload, name);
                    write_sort(&mut payload, *sort);
                    write_u32(&mut payload, *idx);
                }
            }
        }
    }
    encode_raw_section(out, 5, &payload);
}

/// Appends Section 6 (Aliases).
pub(crate) fn encode_aliases_section(out: &mut Vec<u8>, aliases: &[Alias]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, aliases.len() as u32);
    for alias in aliases {
        write_alias(&mut payload, alias);
    }
    encode_raw_section(out, 6, &payload);
}

/// Appends Section 7 (Component types).
pub(crate) fn encode_types_section(out: &mut Vec<u8>, types: &[RawComponentType]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, types.len() as u32);
    for ty in types {
        write_component_type(&mut payload, ty);
    }
    encode_raw_section(out, 7, &payload);
}

/// Appends Section 8 (Canonical functions).
pub(crate) fn encode_canonicals_section(out: &mut Vec<u8>, canons: &[CanonFunc]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, canons.len() as u32);
    for canon in canons {
        write_canon(&mut payload, canon);
    }
    encode_raw_section(out, 8, &payload);
}

/// Appends Section 9 (Component start section).
pub(crate) fn encode_start_section(out: &mut Vec<u8>, start: &StartSection) {
    let mut payload = Vec::new();
    write_u32(&mut payload, start.func);
    write_u32(&mut payload, start.args.len() as u32);
    for &arg in &start.args {
        write_u32(&mut payload, arg);
    }
    write_u32(&mut payload, start.results);
    encode_raw_section(out, 9, &payload);
}

/// Appends Section 10 (Component imports).
pub(crate) fn encode_imports_section(out: &mut Vec<u8>, imports: &[Import]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, imports.len() as u32);
    for imp in imports {
        write_extern_name(&mut payload, &imp.name);
        write_extern_desc(&mut payload, imp.desc);
    }
    encode_raw_section(out, 10, &payload);
}

/// Appends Section 11 (Component exports).
pub(crate) fn encode_exports_section(out: &mut Vec<u8>, exports: &[Export]) {
    let mut payload = Vec::new();
    write_u32(&mut payload, exports.len() as u32);
    for exp in exports {
        write_extern_name(&mut payload, &exp.name);
        write_sort(&mut payload, exp.sort);
        write_u32(&mut payload, exp.index);
        match exp.desc {
            None => payload.push(0x00),
            Some(desc) => {
                payload.push(0x01);
                write_extern_desc(&mut payload, desc);
            }
        }
    }
    encode_raw_section(out, 11, &payload);
}

// -----------------------------------------------------------------------------
// Primitive LEB128 and type encoders
// -----------------------------------------------------------------------------

pub(crate) fn write_u32(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_u64(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_s33(out: &mut Vec<u8>, mut value: i64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let done = (value == 0 && (byte & 0x40) == 0) || (value == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn write_string(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn write_extern_name(out: &mut Vec<u8>, name: &ExternName) {
    out.push(u8::from(name.is_interface));
    write_string(out, &name.name);
}

fn write_core_sort(out: &mut Vec<u8>, sort: CoreSort) {
    out.push(match sort {
        CoreSort::Func => 0x00,
        CoreSort::Table => 0x01,
        CoreSort::Memory => 0x02,
        CoreSort::Global => 0x03,
        CoreSort::Type => 0x10,
        CoreSort::Module => 0x11,
        CoreSort::Instance => 0x12,
    });
}

fn write_sort(out: &mut Vec<u8>, sort: Sort) {
    match sort {
        Sort::Core(cs) => {
            out.push(0x00);
            write_core_sort(out, cs);
        }
        Sort::Func => out.push(0x01),
        Sort::Value => out.push(0x02),
        Sort::Type => out.push(0x03),
        Sort::Component => out.push(0x04),
        Sort::Instance => out.push(0x05),
    }
}

fn write_core_valtype(out: &mut Vec<u8>, vt: CoreValType) {
    let byte = if vt == CoreValType::I32 {
        0x7f
    } else if vt == CoreValType::I64 {
        0x7e
    } else if vt == CoreValType::F32 {
        0x7d
    } else if vt == CoreValType::F64 {
        0x7c
    } else if vt == CoreValType::V128 {
        0x7b
    } else if vt == CoreValType::FUNCREF {
        0x70
    } else {
        0x6f
    };
    out.push(byte);
}

fn write_core_limits(out: &mut Vec<u8>, limits: Limits, index_type: IndexType, shared: bool) {
    let is_64 = index_type == IndexType::I64;
    let mut flags = 0u8;
    if limits.max.is_some() {
        flags |= 0x01;
    }
    if shared {
        flags |= 0x02;
    }
    if is_64 {
        flags |= 0x04;
    }
    out.push(flags);
    if is_64 {
        write_u64(out, limits.min);
        if let Some(max) = limits.max {
            write_u64(out, max);
        }
    } else {
        write_u32(out, limits.min as u32);
        if let Some(max) = limits.max {
            write_u32(out, max as u32);
        }
    }
}

fn write_core_extern_desc(out: &mut Vec<u8>, desc: CoreExternDesc) {
    match desc {
        CoreExternDesc::Func(idx) => {
            out.push(0x00);
            write_u32(out, idx);
        }
        CoreExternDesc::Table(tt) => {
            out.push(0x01);
            out.push(if tt.element == RefType::FUNCREF {
                0x70
            } else {
                0x6f
            });
            write_core_limits(out, tt.limits, tt.index_type, false);
        }
        CoreExternDesc::Memory(mt) => {
            out.push(0x02);
            write_core_limits(out, mt.limits, mt.index_type, mt.shared);
        }
        CoreExternDesc::Global(gt) => {
            out.push(0x03);
            write_core_valtype(out, gt.value);
            out.push(u8::from(gt.mutable));
        }
        CoreExternDesc::Tag(tt) => {
            out.push(0x04);
            out.push(0x00);
            write_u32(out, tt.function.0);
        }
    }
}

fn write_core_type(out: &mut Vec<u8>, ty: &CoreType) {
    match ty {
        CoreType::Func(CoreFuncType { params, results }) => {
            out.push(0x60);
            write_u32(out, params.len() as u32);
            for &p in params {
                write_core_valtype(out, p);
            }
            write_u32(out, results.len() as u32);
            for &r in results {
                write_core_valtype(out, r);
            }
        }
        CoreType::Module(decls) => {
            out.push(0x50);
            write_u32(out, decls.len() as u32);
            for decl in decls {
                match decl {
                    CoreModuleDecl::Import { module, name, desc } => {
                        out.push(0x00);
                        write_string(out, module);
                        write_string(out, name);
                        write_core_extern_desc(out, *desc);
                    }
                    CoreModuleDecl::Type(inner) => {
                        out.push(0x01);
                        write_core_type(out, inner);
                    }
                    CoreModuleDecl::OuterAlias { sort, count, index } => {
                        out.push(0x02);
                        write_core_sort(out, *sort);
                        out.push(0x01);
                        write_u32(out, *count);
                        write_u32(out, *index);
                    }
                    CoreModuleDecl::Export { name, desc } => {
                        out.push(0x03);
                        write_string(out, name);
                        write_core_extern_desc(out, *desc);
                    }
                }
            }
        }
    }
}

fn write_valtype(out: &mut Vec<u8>, vt: RawValType) {
    match vt {
        RawValType::Primitive(p) => out.push(p.opcode()),
        RawValType::TypeIdx(idx) => write_s33(out, i64::from(idx)),
    }
}

fn write_opt_valtype(out: &mut Vec<u8>, vt: Option<RawValType>) {
    match vt {
        None => out.push(0x00),
        Some(v) => {
            out.push(0x01);
            write_valtype(out, v);
        }
    }
}

fn write_result_list(
    out: &mut Vec<u8>,
    result: Option<RawValType>,
    named_results: &[(String, RawValType)],
) {
    if let Some(vt) = result {
        out.push(0x00);
        write_valtype(out, vt);
    } else {
        out.push(0x01);
        write_u32(out, named_results.len() as u32);
        for (name, vt) in named_results {
            write_string(out, name);
            write_valtype(out, *vt);
        }
    }
}

fn write_extern_desc(out: &mut Vec<u8>, desc: ExternDesc) {
    match desc {
        ExternDesc::CoreModule(idx) => {
            out.push(0x00);
            out.push(0x11);
            write_u32(out, idx);
        }
        ExternDesc::Func(idx) => {
            out.push(0x01);
            write_u32(out, idx);
        }
        ExternDesc::Value(vt) => {
            out.push(0x02);
            out.push(0x01);
            write_valtype(out, vt);
        }
        ExternDesc::Type(TypeBound::Eq(idx)) => {
            out.push(0x03);
            out.push(0x00);
            write_u32(out, idx);
        }
        ExternDesc::Type(TypeBound::SubResource) => {
            out.push(0x03);
            out.push(0x01);
        }
        ExternDesc::Component(idx) => {
            out.push(0x04);
            write_u32(out, idx);
        }
        ExternDesc::Instance(idx) => {
            out.push(0x05);
            write_u32(out, idx);
        }
    }
}

fn write_alias(out: &mut Vec<u8>, alias: &Alias) {
    match alias {
        Alias::InstanceExport {
            sort,
            instance,
            name,
        } => {
            write_sort(out, *sort);
            out.push(0x00);
            write_u32(out, *instance);
            write_string(out, name);
        }
        Alias::CoreInstanceExport {
            sort,
            instance,
            name,
        } => {
            write_sort(out, Sort::Core(*sort));
            out.push(0x01);
            write_u32(out, *instance);
            write_string(out, name);
        }
        Alias::Outer { sort, count, index } => {
            write_sort(out, *sort);
            out.push(0x02);
            write_u32(out, *count);
            write_u32(out, *index);
        }
    }
}

fn write_component_type(out: &mut Vec<u8>, ty: &RawComponentType) {
    match ty {
        RawComponentType::Defined(def) => match def {
            RawDefinedType::Primitive(p) => out.push(p.opcode()),
            RawDefinedType::ErrorContext => out.push(0x64),
            RawDefinedType::Record(fields) => {
                out.push(0x72);
                write_u32(out, fields.len() as u32);
                for (name, vt) in fields {
                    write_string(out, name);
                    write_valtype(out, *vt);
                }
            }
            RawDefinedType::Variant(cases) => {
                out.push(0x71);
                write_u32(out, cases.len() as u32);
                for case in cases {
                    write_string(out, &case.name);
                    write_opt_valtype(out, case.ty);
                    match case.refines {
                        None => out.push(0x00),
                        Some(idx) => {
                            out.push(0x01);
                            write_u32(out, idx);
                        }
                    }
                }
            }
            RawDefinedType::List(elem) => {
                out.push(0x70);
                write_valtype(out, *elem);
            }
            RawDefinedType::Tuple(elems) => {
                out.push(0x6f);
                write_u32(out, elems.len() as u32);
                for &e in elems {
                    write_valtype(out, e);
                }
            }
            RawDefinedType::Flags(labels) => {
                out.push(0x6e);
                write_u32(out, labels.len() as u32);
                for label in labels {
                    write_string(out, label);
                }
            }
            RawDefinedType::Enum(cases) => {
                out.push(0x6d);
                write_u32(out, cases.len() as u32);
                for case in cases {
                    write_string(out, case);
                }
            }
            RawDefinedType::Option(inner) => {
                out.push(0x6b);
                write_valtype(out, *inner);
            }
            RawDefinedType::Result { ok, err } => {
                out.push(0x6a);
                write_opt_valtype(out, *ok);
                write_opt_valtype(out, *err);
            }
            RawDefinedType::Own(idx) => {
                out.push(0x69);
                write_u32(out, *idx);
            }
            RawDefinedType::Borrow(idx) => {
                out.push(0x68);
                write_u32(out, *idx);
            }
            RawDefinedType::Stream(payload) => {
                out.push(0x66);
                write_opt_valtype(out, *payload);
            }
            RawDefinedType::Future(payload) => {
                out.push(0x65);
                write_opt_valtype(out, *payload);
            }
        },
        RawComponentType::Func(RawFuncType {
            params,
            result,
            named_results,
            is_async,
        }) => {
            out.push(if *is_async { 0x43 } else { 0x40 });
            write_u32(out, params.len() as u32);
            for (name, vt) in params {
                write_string(out, name);
                write_valtype(out, *vt);
            }
            write_result_list(out, *result, named_results);
        }
        RawComponentType::Component(decls) => {
            out.push(0x41);
            write_u32(out, decls.len() as u32);
            for decl in decls {
                match decl {
                    ComponentTypeDecl::CoreType(ct) => {
                        out.push(0x00);
                        write_core_type(out, ct);
                    }
                    ComponentTypeDecl::Type(ty) => {
                        out.push(0x01);
                        write_component_type(out, ty);
                    }
                    ComponentTypeDecl::Alias(alias) => {
                        out.push(0x02);
                        write_alias(out, alias);
                    }
                    ComponentTypeDecl::Import { name, desc } => {
                        out.push(0x03);
                        write_extern_name(out, name);
                        write_extern_desc(out, *desc);
                    }
                    ComponentTypeDecl::Export { name, desc } => {
                        out.push(0x04);
                        write_extern_name(out, name);
                        write_extern_desc(out, *desc);
                    }
                }
            }
        }
        RawComponentType::Instance(decls) => {
            out.push(0x42);
            write_u32(out, decls.len() as u32);
            for decl in decls {
                match decl {
                    InstanceTypeDecl::CoreType(ct) => {
                        out.push(0x00);
                        write_core_type(out, ct);
                    }
                    InstanceTypeDecl::Type(ty) => {
                        out.push(0x01);
                        write_component_type(out, ty);
                    }
                    InstanceTypeDecl::Alias(alias) => {
                        out.push(0x02);
                        write_alias(out, alias);
                    }
                    InstanceTypeDecl::Export { name, desc } => {
                        out.push(0x04);
                        write_extern_name(out, name);
                        write_extern_desc(out, *desc);
                    }
                }
            }
        }
        RawComponentType::Resource { rep, dtor } => {
            out.push(0x3f);
            write_core_valtype(out, *rep);
            match dtor {
                None => out.push(0x00),
                Some(idx) => {
                    out.push(0x01);
                    write_u32(out, *idx);
                }
            }
        }
    }
}

fn write_canon_opts(out: &mut Vec<u8>, opts: &[CanonOpt]) {
    write_u32(out, opts.len() as u32);
    for &opt in opts {
        match opt {
            CanonOpt::Utf8 => out.push(0x00),
            CanonOpt::Utf16 => out.push(0x01),
            CanonOpt::Latin1Utf16 => out.push(0x02),
            CanonOpt::Memory(idx) => {
                out.push(0x03);
                write_u32(out, idx);
            }
            CanonOpt::Realloc(idx) => {
                out.push(0x04);
                write_u32(out, idx);
            }
            CanonOpt::PostReturn(idx) => {
                out.push(0x05);
                write_u32(out, idx);
            }
            CanonOpt::Async => out.push(0x06),
            CanonOpt::Callback(idx) => {
                out.push(0x07);
                write_u32(out, idx);
            }
        }
    }
}

fn write_canon(out: &mut Vec<u8>, canon: &CanonFunc) {
    match canon {
        CanonFunc::Lift {
            core_func,
            options,
            func_type,
        } => {
            out.push(0x00);
            out.push(0x00);
            write_u32(out, *core_func);
            write_canon_opts(out, options);
            write_u32(out, *func_type);
        }
        CanonFunc::Lower { func, options } => {
            out.push(0x01);
            out.push(0x00);
            write_u32(out, *func);
            write_canon_opts(out, options);
        }
        CanonFunc::ResourceNew { resource_type } => {
            out.push(0x02);
            write_u32(out, *resource_type);
        }
        CanonFunc::ResourceDrop { resource_type } => {
            out.push(0x03);
            write_u32(out, *resource_type);
        }
        CanonFunc::ResourceRep { resource_type } => {
            out.push(0x04);
            write_u32(out, *resource_type);
        }
        CanonFunc::TaskCancel => out.push(0x05),
        CanonFunc::SubtaskCancel { is_async } => {
            out.push(0x06);
            out.push(u8::from(*is_async));
        }
        CanonFunc::TaskReturn {
            result,
            named_results,
            options,
        } => {
            out.push(0x09);
            write_result_list(out, *result, named_results);
            write_canon_opts(out, options);
        }
        CanonFunc::ContextGet { ty, slot } => {
            out.push(0x0a);
            write_core_valtype(out, *ty);
            write_u32(out, *slot);
        }
        CanonFunc::ContextSet { ty, slot } => {
            out.push(0x0b);
            write_core_valtype(out, *ty);
            write_u32(out, *slot);
        }
        CanonFunc::ThreadYield => {
            out.push(0x0c);
            out.push(0x00);
        }
        CanonFunc::SubtaskDrop => out.push(0x0d),
        CanonFunc::StreamNew { ty } => {
            out.push(0x0e);
            write_u32(out, *ty);
        }
        CanonFunc::StreamRead { ty, options } => {
            out.push(0x0f);
            write_u32(out, *ty);
            write_canon_opts(out, options);
        }
        CanonFunc::StreamWrite { ty, options } => {
            out.push(0x10);
            write_u32(out, *ty);
            write_canon_opts(out, options);
        }
        CanonFunc::StreamCancelRead { ty, is_async } => {
            out.push(0x11);
            write_u32(out, *ty);
            out.push(u8::from(*is_async));
        }
        CanonFunc::StreamCancelWrite { ty, is_async } => {
            out.push(0x12);
            write_u32(out, *ty);
            out.push(u8::from(*is_async));
        }
        CanonFunc::StreamDropReadable { ty } => {
            out.push(0x13);
            write_u32(out, *ty);
        }
        CanonFunc::StreamDropWritable { ty } => {
            out.push(0x14);
            write_u32(out, *ty);
        }
        CanonFunc::FutureNew { ty } => {
            out.push(0x15);
            write_u32(out, *ty);
        }
        CanonFunc::FutureRead { ty, options } => {
            out.push(0x16);
            write_u32(out, *ty);
            write_canon_opts(out, options);
        }
        CanonFunc::FutureWrite { ty, options } => {
            out.push(0x17);
            write_u32(out, *ty);
            write_canon_opts(out, options);
        }
        CanonFunc::FutureCancelRead { ty, is_async } => {
            out.push(0x18);
            write_u32(out, *ty);
            out.push(u8::from(*is_async));
        }
        CanonFunc::FutureCancelWrite { ty, is_async } => {
            out.push(0x19);
            write_u32(out, *ty);
            out.push(u8::from(*is_async));
        }
        CanonFunc::FutureDropReadable { ty } => {
            out.push(0x1a);
            write_u32(out, *ty);
        }
        CanonFunc::FutureDropWritable { ty } => {
            out.push(0x1b);
            write_u32(out, *ty);
        }
        CanonFunc::ErrorContextNew { options } => {
            out.push(0x1c);
            write_canon_opts(out, options);
        }
        CanonFunc::ErrorContextDebugMessage { options } => {
            out.push(0x1d);
            write_canon_opts(out, options);
        }
        CanonFunc::ErrorContextDrop => out.push(0x1e),
        CanonFunc::WaitableSetNew => out.push(0x1f),
        CanonFunc::WaitableSetWait { memory } => {
            out.push(0x20);
            out.push(0x00);
            write_u32(out, *memory);
        }
        CanonFunc::WaitableSetPoll { memory } => {
            out.push(0x21);
            out.push(0x00);
            write_u32(out, *memory);
        }
        CanonFunc::WaitableSetDrop => out.push(0x22),
        CanonFunc::WaitableJoin => out.push(0x23),
        CanonFunc::BackpressureInc => out.push(0x24),
        CanonFunc::BackpressureDec => out.push(0x25),
    }
}
