//! Deterministic WIT-to-Rust **guest** source code generator for compiling zero-dependency
//! `wasm32-unknown-unknown` / `wasm32-wasip2` WebAssembly Components.
//!
//! Generates:
//! - Idiomatic Rust data types (`record`, `enum`, `variant`, `flags`, `resource`, `future`,
//!   `stream`, `error-context`) matching the host bindgen layout with zero external dependencies.
//! - Safe Rust wrapper functions for imported WIT interfaces and functions backed by standard
//!   Component Model Canonical ABI `#[link(wasm_import_module = "...")] unsafe extern "C"` shims.
//! - `Guest` traits for exported interfaces and worlds plus an `export!(MyImpl)` macro (and
//!   world-named `export_<world>!(MyImpl)` alias) emitting `cabi_realloc`,
//!   `#[unsafe(export_name = "...")] pub unsafe extern "C"` entry points, and `cabi_post_*`
//!   post-return cleanup shims.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use wtime_component::canon;
use wtime_component::types::{
    ComponentFuncType, ComponentType, InstanceType, ResourceTypeId, ValType,
};
use wtime_component::wit::WitDocument;

use crate::codegen::{TypeOrigin, TypeRegistry, WorldEntry, alloc_unique_ident};
use crate::ident::{
    strip_raw_prefix, to_module_ident, to_screaming_snake_ident, to_snake_ident,
    to_upper_camel_ident, wit_func_to_rust_method,
};
use crate::{BindgenError, BindgenOptions};

/// Core WebAssembly scalar ABI type used by Canonical ABI flattening (`CanonicalABI.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlatTy {
    I32,
    I64,
    F32,
    F64,
}

impl FlatTy {
    const fn rust_name(self) -> &'static str {
        match self {
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }

    const fn zero_lit(self) -> &'static str {
        match self {
            Self::I32 => "0i32",
            Self::I64 => "0i64",
            Self::F32 => "0.0f32",
            Self::F64 => "0.0f64",
        }
    }

    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::I32, Self::I32) => Self::I32,
            (Self::I64, Self::I64) => Self::I64,
            (Self::F32, Self::F32) => Self::F32,
            (Self::F64, Self::F64) => Self::F64,
            (Self::I32, Self::F32) | (Self::F32, Self::I32) => Self::I32,
            _ => Self::I64,
        }
    }
}

fn flat_types_of(vt: &ValType) -> Vec<FlatTy> {
    match vt {
        ValType::Bool
        | ValType::S8
        | ValType::U8
        | ValType::S16
        | ValType::U16
        | ValType::S32
        | ValType::U32
        | ValType::Char
        | ValType::Enum(_)
        | ValType::Own(_)
        | ValType::Borrow(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => vec![FlatTy::I32],
        ValType::S64 | ValType::U64 => vec![FlatTy::I64],
        ValType::F32 => vec![FlatTy::F32],
        ValType::F64 => vec![FlatTy::F64],
        ValType::String | ValType::List(_) => vec![FlatTy::I32, FlatTy::I32],
        ValType::Flags(labels) => vec![FlatTy::I32; canon::flags_u32_count(labels.len())],
        ValType::Record(fields) => fields.iter().flat_map(|(_, t)| flat_types_of(t)).collect(),
        ValType::Tuple(elems) => elems.iter().flat_map(flat_types_of).collect(),
        ValType::Option(inner) => {
            let mut out = vec![FlatTy::I32];
            out.extend(flat_types_of(inner));
            out
        }
        ValType::Result { ok, err } => {
            let mut out = vec![FlatTy::I32];
            out.extend(join_variant_payload_flats([ok.as_deref(), err.as_deref()]));
            out
        }
        ValType::Variant(cases) => {
            let mut out = vec![FlatTy::I32];
            out.extend(join_variant_payload_flats(
                cases.iter().map(|c| c.ty.as_ref()),
            ));
            out
        }
    }
}

fn join_variant_payload_flats<'a>(
    payloads: impl IntoIterator<Item = Option<&'a ValType>>,
) -> Vec<FlatTy> {
    let mut joined: Vec<FlatTy> = Vec::new();
    for ty in payloads.into_iter().flatten() {
        for (i, ft) in flat_types_of(ty).into_iter().enumerate() {
            if i < joined.len() {
                joined[i] = joined[i].join(ft);
            } else {
                joined.push(ft);
            }
        }
    }
    joined
}

fn coerce_to_joined(expr: &str, src: FlatTy, dst: FlatTy) -> String {
    if src == dst {
        return expr.to_owned();
    }
    match (src, dst) {
        (FlatTy::F32, FlatTy::I32) => format!("f32::to_bits({expr}) as i32"),
        (FlatTy::I32, FlatTy::I64) => format!("i64::from(({expr}) as u32)"),
        (FlatTy::F32, FlatTy::I64) => format!("i64::from(f32::to_bits({expr}))"),
        (FlatTy::F64, FlatTy::I64) => format!("f64::to_bits({expr}) as i64"),
        _ => expr.to_owned(),
    }
}

fn coerce_from_joined(expr: &str, src: FlatTy, dst: FlatTy) -> String {
    if src == dst {
        return expr.to_owned();
    }
    match (src, dst) {
        (FlatTy::I32, FlatTy::F32) => format!("f32::from_bits(({expr}) as u32)"),
        (FlatTy::I64, FlatTy::I32) => format!("({expr}) as i32"),
        (FlatTy::I64, FlatTy::F32) => format!("f32::from_bits(({expr}) as u32)"),
        (FlatTy::I64, FlatTy::F64) => format!("f64::from_bits(({expr}) as u64)"),
        _ => expr.to_owned(),
    }
}

fn needs_post_return(vt: &ValType) -> bool {
    match vt {
        ValType::String | ValType::List(_) => true,
        ValType::Option(inner) => needs_post_return(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_some_and(needs_post_return)
                || err.as_deref().is_some_and(needs_post_return)
        }
        ValType::Record(fields) => fields.iter().any(|(_, t)| needs_post_return(t)),
        ValType::Tuple(elems) => elems.iter().any(needs_post_return),
        ValType::Variant(cases) => cases
            .iter()
            .any(|c| c.ty.as_ref().is_some_and(needs_post_return)),
        _ => false,
    }
}

/// Direction of a world-scoped inline interface declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IfaceDirection {
    Import,
    Export,
}

/// Canonical identity for an interface module in guest codegen.
///
/// Named package/top-level interfaces share one module across worlds by their canonical WIT link
/// name, whereas inline world interfaces (`import api: interface { ... }`, `export logger:
/// interface { ... }`) are keyed by `(world_name, direction, iface_name)` so distinct worlds or
/// opposite directions never overwrite each other.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IfaceIdentity {
    Named(String),
    Inline {
        world: String,
        direction: IfaceDirection,
        name: String,
    },
}

struct GuestIfaceModule {
    identity: IfaceIdentity,
    link_name: String,
    iface: InstanceType,
    emit_imports: bool,
    emit_exports: bool,
}

fn classify_iface_identity(
    doc: &WitDocument,
    world_name: &str,
    direction: IfaceDirection,
    ext_name: &str,
    iface: &InstanceType,
) -> IfaceIdentity {
    if ext_name.contains(':') || ext_name.contains('/') {
        return IfaceIdentity::Named(ext_name.to_owned());
    }
    if doc.package.is_none() && doc.interfaces.get(ext_name) == Some(iface) {
        return IfaceIdentity::Named(ext_name.to_owned());
    }
    IfaceIdentity::Inline {
        world: world_name.to_owned(),
        direction,
        name: ext_name.to_owned(),
    }
}

fn alloc_unique_guest_mod_name(
    world_name: &str,
    direction: IfaceDirection,
    wit_name: &str,
    existing: &BTreeMap<String, GuestIfaceModule>,
) -> String {
    let candidate = to_module_ident(wit_name);
    if !existing.contains_key(&candidate) {
        return candidate;
    }
    let prefixed = to_snake_ident(&format!("{world_name}-{wit_name}"));
    if !existing.contains_key(&prefixed) {
        return prefixed;
    }
    let dir_suffix = match direction {
        IfaceDirection::Import => "import",
        IfaceDirection::Export => "export",
    };
    let dir_prefixed = to_snake_ident(&format!("{world_name}-{wit_name}-{dir_suffix}"));
    if !existing.contains_key(&dir_prefixed) {
        return dir_prefixed;
    }
    let mut suffix = 2usize;
    loop {
        let next = format!("{}_{suffix}", strip_raw_prefix(&dir_prefixed));
        if !existing.contains_key(&next) {
            return next;
        }
        suffix += 1;
    }
}

/// Export shim metadata collected so `export!` can emit `#[unsafe(export_name = "...")]` items.
struct ExportShimMeta {
    /// Canonical Component Model core export name (e.g. `"run"` or `"ns:pkg/iface@0.1.0#op"`).
    export_name: String,
    /// Relative path inside generated bindings to the `_export_*` helper (e.g. `"_export_run"` or `"ops::_export_add"`).
    helper_path: String,
    /// Relative path to `_post_return_*` helper if the result is spilled in linear memory.
    post_return_path: Option<String>,
    /// Rust symbol identifier for the `extern "C"` wrapper function.
    fn_ident: String,
    /// Flat core parameter types (`i32`/`i64`/`f32`/`f64`).
    core_params: Vec<FlatTy>,
    /// Optional flat core return type (`Some(FlatTy::I32)` for spilled result pointer or single flat scalar).
    core_result: Option<FlatTy>,
}

/// Generates complete zero-dependency Rust **guest** bindings from a parsed [`WitDocument`].
pub fn emit_guest_bindings(
    doc: &WitDocument,
    opts: &BindgenOptions,
) -> Result<String, BindgenError> {
    let selected_worlds: Vec<WorldEntry<'_>> = if let Some(wanted) = &opts.world {
        let Some(ComponentType::Component { imports, exports }) = doc.worlds.get(wanted) else {
            return Err(BindgenError::UnknownWorld {
                requested: wanted.clone(),
                available: doc.worlds.keys().cloned().collect(),
            });
        };
        vec![(wanted.as_str(), imports, exports)]
    } else {
        doc.worlds
            .iter()
            .filter_map(|(name, ct)| match ct {
                ComponentType::Component { imports, exports } => {
                    Some((name.as_str(), imports, exports))
                }
                _ => None,
            })
            .collect()
    };

    // Key: unique Rust module name -> interface module metadata.
    let mut iface_modules: BTreeMap<String, GuestIfaceModule> = BTreeMap::new();
    let mut identity_to_mod: BTreeMap<IfaceIdentity, String> = BTreeMap::new();

    for (local_name, iface) in &doc.interfaces {
        let mod_name = to_module_ident(local_name);
        let link_name = match &doc.package {
            Some(pkg) => pkg.interface_id(local_name),
            None => local_name.clone(),
        };
        let identity = IfaceIdentity::Named(link_name.clone());
        identity_to_mod.insert(identity.clone(), mod_name.clone());
        iface_modules.insert(
            mod_name,
            GuestIfaceModule {
                identity,
                link_name,
                iface: iface.clone(),
                emit_imports: false,
                emit_exports: false,
            },
        );
    }

    for &(world_name, imports, exports) in &selected_worlds {
        for (imp_name, imp_ct) in imports {
            if let ComponentType::Instance(iface) = imp_ct {
                let identity = classify_iface_identity(
                    doc,
                    world_name,
                    IfaceDirection::Import,
                    imp_name,
                    iface,
                );
                if let Some(mod_name) = identity_to_mod.get(&identity) {
                    if let Some(entry) = iface_modules.get_mut(mod_name) {
                        entry.emit_imports = true;
                    }
                } else {
                    let mod_name = alloc_unique_guest_mod_name(
                        world_name,
                        IfaceDirection::Import,
                        imp_name,
                        &iface_modules,
                    );
                    identity_to_mod.insert(identity.clone(), mod_name.clone());
                    iface_modules.insert(
                        mod_name,
                        GuestIfaceModule {
                            identity,
                            link_name: imp_name.clone(),
                            iface: iface.clone(),
                            emit_imports: true,
                            emit_exports: false,
                        },
                    );
                }
            }
        }
        for (exp_name, exp_ct) in exports {
            if let ComponentType::Instance(iface) = exp_ct {
                let identity = classify_iface_identity(
                    doc,
                    world_name,
                    IfaceDirection::Export,
                    exp_name,
                    iface,
                );
                if let Some(mod_name) = identity_to_mod.get(&identity) {
                    if let Some(entry) = iface_modules.get_mut(mod_name) {
                        entry.emit_exports = true;
                    }
                } else {
                    let mod_name = alloc_unique_guest_mod_name(
                        world_name,
                        IfaceDirection::Export,
                        exp_name,
                        &iface_modules,
                    );
                    identity_to_mod.insert(identity.clone(), mod_name.clone());
                    iface_modules.insert(
                        mod_name,
                        GuestIfaceModule {
                            identity,
                            link_name: exp_name.clone(),
                            iface: iface.clone(),
                            emit_imports: false,
                            emit_exports: true,
                        },
                    );
                }
            }
        }
    }

    let mut reg = TypeRegistry::default();
    let mut iface_owner_order: Vec<(&String, &InstanceType)> = iface_modules
        .iter()
        .map(|(mod_name, entry)| (mod_name, &entry.iface))
        .collect();
    iface_owner_order.sort_by(|(name_a, iface_a), (name_b, iface_b)| {
        iface_a
            .funcs
            .len()
            .cmp(&iface_b.funcs.len())
            .then_with(|| name_a.cmp(name_b))
    });
    for (mod_name, iface) in iface_owner_order {
        for (wit_name, ct) in &iface.types {
            let rust_name = to_upper_camel_ident(wit_name);
            let origin = TypeOrigin {
                module: Some(mod_name.clone()),
                rust_name,
                deterministic_resource_id: 0,
            };
            match ct {
                ComponentType::Resource(id) => reg.register_resource(*id, origin),
                ComponentType::Val(vt) => reg.register_val(vt.clone(), origin),
                _ => {}
            }
        }
        reg.scan_async_handles_in_iface(iface);
    }

    let mut root_world_types: BTreeMap<String, ComponentType> = BTreeMap::new();
    for &(world_name, imports, exports) in &selected_worlds {
        if let Some(wtypes) = doc.world_types.get(world_name) {
            for (wit_name, ct) in wtypes {
                let rust_name = to_upper_camel_ident(wit_name);
                let origin = TypeOrigin {
                    module: None,
                    rust_name,
                    deterministic_resource_id: 0,
                };
                match ct {
                    ComponentType::Resource(id) => reg.register_resource(*id, origin),
                    ComponentType::Val(vt) => {
                        reg.scan_async_handles_in_val(vt);
                        reg.register_val(vt.clone(), origin);
                    }
                    _ => {}
                }
                root_world_types
                    .entry(wit_name.clone())
                    .or_insert_with(|| ct.clone());
            }
        }
        for ct in imports.values().chain(exports.values()) {
            match ct {
                ComponentType::Func(f) => reg.scan_async_handles_in_func(f),
                ComponentType::Instance(i) => reg.scan_async_handles_in_iface(i),
                ComponentType::Val(vt) => reg.scan_async_handles_in_val(vt),
                _ => {}
            }
        }
    }

    for entry in iface_modules.values() {
        reg.ensure_anon_compounds_in_iface(&entry.iface);
    }
    for &(_, imports, exports) in &selected_worlds {
        for ct in imports.values().chain(exports.values()) {
            match ct {
                ComponentType::Func(f) => reg.ensure_anon_compounds_in_func(f),
                ComponentType::Instance(i) => reg.ensure_anon_compounds_in_iface(i),
                ComponentType::Val(vt) => reg.ensure_anon_compounds_in_val(vt),
                _ => {}
            }
        }
    }

    let mut out = String::with_capacity(8192);
    writeln!(
        out,
        "// @generated by wtime-bindgen v{} (guest bindings)",
        env!("CARGO_PKG_VERSION")
    )
    .unwrap();
    if let Some(pkg) = &doc.package {
        writeln!(out, "// WIT package: {}", pkg.display_name()).unwrap();
    }
    writeln!(out, "// Do not edit by hand.").unwrap();
    writeln!(out).unwrap();

    // Emit internal Canonical ABI runtime helper module `_rt`.
    emit_guest_rt_module(&mut out);

    // Emit async handle wrappers when needed (zero external dependencies).
    emit_guest_async_handles(&mut out, &reg);

    // Emit anonymous compound types at root.
    let anon_snapshot = reg.anon_vals.clone();
    for (vt, rust_name) in &anon_snapshot {
        emit_guest_named_val_type(&mut out, rust_name, rust_name, vt, None, &reg, opts, "")?;
    }

    // Emit root world-scoped types.
    for (wit_name, ct) in &root_world_types {
        let rust_name = to_upper_camel_ident(wit_name);
        match ct {
            ComponentType::Resource(id) => {
                if let Some(origin) = reg.resources.get(id) {
                    if origin.module.is_none() && origin.rust_name == rust_name {
                        emit_guest_resource_wrapper(&mut out, &rust_name, wit_name, "$root", "");
                    } else if let Some(m) = &origin.module {
                        if origin.rust_name == rust_name {
                            writeln!(out, "pub use {m}::{};", origin.rust_name).unwrap();
                            writeln!(out, "pub use {m}::{}Borrow;", origin.rust_name).unwrap();
                        } else {
                            writeln!(out, "pub type {rust_name} = {m}::{};", origin.rust_name)
                                .unwrap();
                            writeln!(
                                out,
                                "pub type {rust_name}Borrow<'a> = {m}::{}Borrow<'a>;",
                                origin.rust_name
                            )
                            .unwrap();
                        }
                        writeln!(out).unwrap();
                    }
                }
            }
            ComponentType::Val(vt) => {
                emit_guest_type_decl(&mut out, wit_name, &rust_name, vt, None, &reg, opts, "")?;
            }
            _ => {}
        }
    }

    let has_worlds = !selected_worlds.is_empty();
    let mut iface_export_shims: BTreeMap<IfaceIdentity, Vec<ExportShimMeta>> = BTreeMap::new();

    // Emit interface modules (types + safe import wrappers + Guest trait/export shims).
    for (mod_name, entry) in &iface_modules {
        let emit_imports = entry.emit_imports || !has_worlds;
        let emit_exports = entry.emit_exports || !has_worlds;
        let shims = emit_guest_interface_module(
            &mut out,
            mod_name,
            &entry.link_name,
            &entry.iface,
            emit_imports,
            emit_exports,
            &reg,
            opts,
        )?;
        if !shims.is_empty() {
            iface_export_shims.insert(entry.identity.clone(), shims);
        }
    }

    // Emit world-level imports, `Guest` trait(s), and `export!` / `export_<world>!` macro(s).
    if has_worlds {
        let multiple_worlds = selected_worlds.len() > 1;
        for (world_idx, &(world_name, imports, exports)) in selected_worlds.iter().enumerate() {
            emit_guest_world_bindings(
                &mut out,
                doc,
                world_name,
                imports,
                exports,
                &iface_export_shims,
                &reg,
                world_idx == 0,
                multiple_worlds,
            )?;
        }
    } else if !iface_export_shims.is_empty() {
        // Document with interfaces only: emit an `export!` macro wiring all interface Guests.
        let all_shims: Vec<&ExportShimMeta> =
            iface_export_shims.values().flat_map(|v| v.iter()).collect();
        emit_export_macro(&mut out, "export", None, &all_shims);
    }

    Ok(out)
}

fn emit_guest_rt_module(out: &mut String) {
    out.push_str(
        r#"/// Internal Component Model Canonical ABI runtime helpers for `wasm32` guest bindings.
#[doc(hidden)]
#[allow(dead_code, unused_imports, unused_variables, clippy::all)]
pub mod _rt {
    use ::core::cell::UnsafeCell;
    use ::std::alloc::{Layout, alloc, dealloc, handle_alloc_error, realloc};

    /// 8-byte aligned scratch area used for spilled Canonical ABI parameter and return buffers.
    #[repr(C, align(8))]
    pub struct RetArea<const N: usize>(pub [u8; N]);

    /// Static-compatible aligned return buffer for exported functions returning spilled values.
    pub struct SyncRetArea<const N: usize>(UnsafeCell<RetArea<N>>);

    // SAFETY: Component Model guest exports execute on a single linear-memory thread.
    unsafe impl<const N: usize> Sync for SyncRetArea<N> {}

    impl<const N: usize> SyncRetArea<N> {
        /// Creates a zero-initialized static return area.
        pub const fn new() -> Self {
            Self(UnsafeCell::new(RetArea([0u8; N])))
        }

        /// Returns a raw mutable pointer to the start of the aligned return buffer.
        pub fn as_mut_ptr(&self) -> *mut u8 {
            self.0.get().cast::<u8>()
        }
    }

    /// Standard Canonical ABI `cabi_realloc` implementation backed by Rust's global allocator.
    ///
    /// # Safety
    /// Caller must satisfy the Component Model Canonical ABI `cabi_realloc` contract.
    pub unsafe fn cabi_realloc(
        old_ptr: *mut u8,
        old_size: usize,
        align: usize,
        new_size: usize,
    ) -> *mut u8 {
        let align = align.max(1);
        if new_size == 0 {
            return align as *mut u8;
        }
        let Ok(layout) = Layout::from_size_align(new_size, align) else {
            ::core::panic!("invalid cabi_realloc layout");
        };
        let ptr = if old_size == 0 {
            // SAFETY: `new_size > 0` and `layout` is valid.
            unsafe { alloc(layout) }
        } else {
            let Ok(old_layout) = Layout::from_size_align(old_size, align) else {
                ::core::panic!("invalid cabi_realloc old layout");
            };
            // SAFETY: `old_ptr` was allocated with `old_layout` and `new_size > 0`.
            unsafe { realloc(old_ptr, old_layout, new_size) }
        };
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        ptr
    }

    /// Allocates `size` bytes with alignment `align` via Rust's global allocator.
    ///
    /// # Safety
    /// `align` must be a non-zero power of two.
    pub unsafe fn alloc_bytes(size: usize, align: usize) -> *mut u8 {
        let align = align.max(1);
        if size == 0 {
            return align as *mut u8;
        }
        let Ok(layout) = Layout::from_size_align(size, align) else {
            ::core::panic!("invalid Canonical ABI allocation layout");
        };
        // SAFETY: `size > 0` and `layout` is valid.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        ptr
    }

    /// Deallocates a buffer previously allocated with `alloc_bytes` / `cabi_realloc`.
    ///
    /// # Safety
    /// When `size > 0`, `ptr` must have been allocated with `(size, align)`.
    pub unsafe fn dealloc_bytes(ptr: *mut u8, size: usize, align: usize) {
        if size == 0 || ptr.is_null() {
            return;
        }
        let align = align.max(1);
        if let Ok(layout) = Layout::from_size_align(size, align) {
            // SAFETY: Caller guarantees `ptr` was allocated with `layout`.
            unsafe { dealloc(ptr, layout) };
        }
    }

    /// Validates a Canonical ABI list length and computes its total byte size `len * elem_size`.
    ///
    /// Ensures `len` fits in `u32`, `len * elem_size` does not overflow `usize`, and
    /// `Layout::from_size_align(total, elem_align.max(1))` succeeds so subsequent allocation and
    /// pointer arithmetic remain within `isize::MAX` and cannot wrap in release builds.
    pub fn checked_list_byte_len(len: usize, elem_size: usize, elem_align: usize) -> (i32, usize) {
        let abi_len = match u32::try_from(len) {
            Ok(v) => v as i32,
            Err(_) => ::core::panic!("Canonical ABI list length exceeds u32::MAX"),
        };
        let Some(total) = len.checked_mul(elem_size) else {
            ::core::panic!("Canonical ABI list byte length overflow");
        };
        let align = elem_align.max(1);
        if Layout::from_size_align(total, align).is_err() {
            ::core::panic!("Canonical ABI list allocation exceeds valid layout");
        }
        (abi_len, total)
    }

    /// Transfers an owned `String` into an exact-sized leaked UTF-8 byte buffer `(ptr, len)`
    /// suitable for freeing later via `dealloc_bytes(ptr, len, 1)` in `cabi_post_*`.
    pub fn leak_string(s: ::std::string::String) -> (i32, i32) {
        leak_bytes(s.into_bytes())
    }

    /// Transfers an owned `Vec<u8>` into an exact-sized leaked byte buffer `(ptr, len)`
    /// suitable for freeing later via `dealloc_bytes(ptr, len, 1)` in `cabi_post_*`.
    pub fn leak_bytes(v: ::std::vec::Vec<u8>) -> (i32, i32) {
        let (abi_len, _) = checked_list_byte_len(v.len(), 1, 1);
        if v.is_empty() {
            return (1, 0);
        }
        let mut boxed = v.into_boxed_slice();
        let ptr = boxed.as_mut_ptr();
        ::core::mem::forget(boxed);
        (ptr as usize as i32, abi_len)
    }

    /// Lifts a Canonical ABI UTF-8 string `(ptr, len)` allocated via `cabi_realloc` into an owned `String`.
    ///
    /// # Safety
    /// When `len > 0`, `ptr` must point to an allocation of `len` bytes with alignment 1.
    pub unsafe fn lift_string(ptr: i32, len: i32) -> ::std::string::String {
        // SAFETY: Propagated from caller.
        let bytes = unsafe { lift_bytes(ptr, len) };
        ::std::string::String::from_utf8(bytes)
            .unwrap_or_else(|err| ::std::string::String::from_utf8_lossy(err.as_bytes()).into_owned())
    }

    /// Lifts a Canonical ABI byte list `(ptr, len)` allocated via `cabi_realloc` into an owned `Vec<u8>`.
    ///
    /// # Safety
    /// When `len > 0`, `ptr` must point to an allocation of `len` bytes with alignment 1.
    pub unsafe fn lift_bytes(ptr: i32, len: i32) -> ::std::vec::Vec<u8> {
        let len = len as u32 as usize;
        let _ = checked_list_byte_len(len, 1, 1);
        if len == 0 {
            return ::std::vec::Vec::new();
        }
        // SAFETY: Host allocated exactly `len` bytes at alignment 1 via `cabi_realloc`.
        unsafe { ::std::vec::Vec::from_raw_parts(ptr as u32 as usize as *mut u8, len, len) }
    }

    /// Converts a Canonical ABI `i32` scalar to a Unicode `char`.
    pub fn char_from_i32(v: i32) -> char {
        ::core::char::from_u32(v as u32).unwrap_or('\u{FFFD}')
    }

    /// Reads an unaligned `u8` from `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for reads of 1 byte.
    pub unsafe fn read_u8(ptr: *const u8) -> u8 {
        // SAFETY: Caller guarantees `ptr` is valid for 1-byte read.
        unsafe { ::core::ptr::read(ptr) }
    }

    /// Reads an unaligned little-endian `u16` from `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for reads of 2 bytes.
    pub unsafe fn read_u16(ptr: *const u8) -> u16 {
        let mut buf = [0u8; 2];
        // SAFETY: Caller guarantees `ptr` is valid for 2-byte read.
        unsafe { ::core::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), 2) };
        u16::from_le_bytes(buf)
    }

    /// Reads an unaligned little-endian `u32` from `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for reads of 4 bytes.
    pub unsafe fn read_u32(ptr: *const u8) -> u32 {
        let mut buf = [0u8; 4];
        // SAFETY: Caller guarantees `ptr` is valid for 4-byte read.
        unsafe { ::core::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), 4) };
        u32::from_le_bytes(buf)
    }

    /// Reads an unaligned little-endian `u64` from `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for reads of 8 bytes.
    pub unsafe fn read_u64(ptr: *const u8) -> u64 {
        let mut buf = [0u8; 8];
        // SAFETY: Caller guarantees `ptr` is valid for 8-byte read.
        unsafe { ::core::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), 8) };
        u64::from_le_bytes(buf)
    }

    /// Writes a `u8` to `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for writes of 1 byte.
    pub unsafe fn write_u8(ptr: *mut u8, val: u8) {
        // SAFETY: Caller guarantees `ptr` is valid for 1-byte write.
        unsafe { ::core::ptr::write(ptr, val) };
    }

    /// Writes a little-endian `u16` to `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for writes of 2 bytes.
    pub unsafe fn write_u16(ptr: *mut u8, val: u16) {
        let buf = val.to_le_bytes();
        // SAFETY: Caller guarantees `ptr` is valid for 2-byte write.
        unsafe { ::core::ptr::copy_nonoverlapping(buf.as_ptr(), ptr, 2) };
    }

    /// Writes a little-endian `u32` to `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for writes of 4 bytes.
    pub unsafe fn write_u32(ptr: *mut u8, val: u32) {
        let buf = val.to_le_bytes();
        // SAFETY: Caller guarantees `ptr` is valid for 4-byte write.
        unsafe { ::core::ptr::copy_nonoverlapping(buf.as_ptr(), ptr, 4) };
    }

    /// Writes a little-endian `u64` to `ptr`.
    ///
    /// # Safety
    /// `ptr` must be valid for writes of 8 bytes.
    pub unsafe fn write_u64(ptr: *mut u8, val: u64) {
        let buf = val.to_le_bytes();
        // SAFETY: Caller guarantees `ptr` is valid for 8-byte write.
        unsafe { ::core::ptr::copy_nonoverlapping(buf.as_ptr(), ptr, 8) };
    }
}

"#,
    );
}

fn emit_guest_async_handles(out: &mut String, reg: &TypeRegistry) {
    if reg.needs_future_handle {
        writeln!(
            out,
            "/// Typed guest handle wrapper for Component Model Async `future<T>`."
        )
        .unwrap();
        writeln!(
            out,
            "#[derive(::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
        )
        .unwrap();
        writeln!(
            out,
            "pub struct FutureHandle<T = ()>(pub u32, ::core::marker::PhantomData<fn() -> T>);"
        )
        .unwrap();
        writeln!(out, "impl<T> ::core::clone::Clone for FutureHandle<T> {{").unwrap();
        writeln!(out, "    fn clone(&self) -> Self {{ *self }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out, "impl<T> ::core::marker::Copy for FutureHandle<T> {{}}").unwrap();
        writeln!(out, "impl<T> FutureHandle<T> {{").unwrap();
        writeln!(out, "    /// Wraps a raw numeric future handle ID.").unwrap();
        writeln!(
            out,
            "    pub const fn new(handle: u32) -> Self {{ Self(handle, ::core::marker::PhantomData) }}"
        )
        .unwrap();
        writeln!(out, "    /// Returns the raw numeric future handle ID.").unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }
    if reg.needs_stream_handle {
        writeln!(
            out,
            "/// Typed guest handle wrapper for Component Model Async `stream<T>`."
        )
        .unwrap();
        writeln!(
            out,
            "#[derive(::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
        )
        .unwrap();
        writeln!(
            out,
            "pub struct StreamHandle<T = ()>(pub u32, ::core::marker::PhantomData<fn() -> T>);"
        )
        .unwrap();
        writeln!(out, "impl<T> ::core::clone::Clone for StreamHandle<T> {{").unwrap();
        writeln!(out, "    fn clone(&self) -> Self {{ *self }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out, "impl<T> ::core::marker::Copy for StreamHandle<T> {{}}").unwrap();
        writeln!(out, "impl<T> StreamHandle<T> {{").unwrap();
        writeln!(out, "    /// Wraps a raw numeric stream handle ID.").unwrap();
        writeln!(
            out,
            "    pub const fn new(handle: u32) -> Self {{ Self(handle, ::core::marker::PhantomData) }}"
        )
        .unwrap();
        writeln!(out, "    /// Returns the raw numeric stream handle ID.").unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }
    if reg.needs_error_context_handle {
        writeln!(
            out,
            "/// Typed guest handle wrapper for Component Model Async `error-context`."
        )
        .unwrap();
        writeln!(
            out,
            "#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
        )
        .unwrap();
        writeln!(out, "pub struct ErrorContextHandle(pub u32);").unwrap();
        writeln!(out, "impl ErrorContextHandle {{").unwrap();
        writeln!(
            out,
            "    /// Wraps a raw numeric `error-context` handle ID."
        )
        .unwrap();
        writeln!(
            out,
            "    pub const fn new(handle: u32) -> Self {{ Self(handle) }}"
        )
        .unwrap();
        writeln!(
            out,
            "    /// Returns the raw numeric `error-context` handle ID."
        )
        .unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }
}

fn emit_guest_resource_wrapper(
    out: &mut String,
    rust_name: &str,
    wit_name: &str,
    drop_module: &str,
    indent: &str,
) {
    let drop_link_name = format!("[resource-drop]{wit_name}");
    writeln!(
        out,
        "{indent}/// Owned guest resource handle for WIT resource `{wit_name}` (`own<{wit_name}>`)."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}/// Dropping this handle invokes the canonical `{drop_link_name}` intrinsic."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}#[derive(::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
    )
    .unwrap();
    writeln!(out, "{indent}pub struct {rust_name} {{").unwrap();
    writeln!(out, "{indent}    handle: u32,").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out, "{indent}impl {rust_name} {{").unwrap();
    writeln!(
        out,
        "{indent}    /// Wraps a raw owned Component Model resource table handle ID."
    )
    .unwrap();
    writeln!(out, "{indent}    ///").unwrap();
    writeln!(out, "{indent}    /// # Safety").unwrap();
    writeln!(
        out,
        "{indent}    /// `handle` must be a valid, uniquely owned handle for WIT resource `{wit_name}`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const unsafe fn from_handle(handle: u32) -> Self {{ Self {{ handle }} }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Returns the raw resource table handle ID without transferring ownership."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn handle(&self) -> u32 {{ self.handle }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Borrows this owned handle for passing to `borrow<{wit_name}>` parameters."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn borrow(&self) -> {rust_name}Borrow<'_> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        {rust_name}Borrow {{ handle: self.handle, _marker: ::core::marker::PhantomData }}"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(
        out,
        "{indent}    /// Consumes this owned handle and returns the raw handle ID without calling `Drop`."
    )
    .unwrap();
    writeln!(out, "{indent}    pub fn into_handle(self) -> u32 {{").unwrap();
    writeln!(
        out,
        "{indent}        let this = ::core::mem::ManuallyDrop::new(self);"
    )
    .unwrap();
    writeln!(out, "{indent}        this.handle").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out, "{indent}impl ::core::ops::Drop for {rust_name} {{").unwrap();
    writeln!(out, "{indent}    fn drop(&mut self) {{").unwrap();
    writeln!(
        out,
        "{indent}        #[link(wasm_import_module = {drop_module:?})]"
    )
    .unwrap();
    writeln!(out, "{indent}        unsafe extern \"C\" {{").unwrap();
    writeln!(out, "{indent}            #[link_name = {drop_link_name:?}]").unwrap();
    writeln!(
        out,
        "{indent}            fn __wtime_resource_drop(handle: u32);"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    writeln!(
        out,
        "{indent}        // SAFETY: `self` exclusively owns this resource handle until drop."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        unsafe {{ __wtime_resource_drop(self.handle) }};"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "{indent}/// Borrowed guest resource handle for WIT resource `{wit_name}` (`borrow<{wit_name}>`)."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}/// Does not own the resource and never invokes `{drop_link_name}` on drop."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
    )
    .unwrap();
    writeln!(out, "{indent}pub struct {rust_name}Borrow<'a> {{").unwrap();
    writeln!(out, "{indent}    handle: u32,").unwrap();
    writeln!(
        out,
        "{indent}    _marker: ::core::marker::PhantomData<&'a {rust_name}>,"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out, "{indent}impl<'a> {rust_name}Borrow<'a> {{").unwrap();
    writeln!(
        out,
        "{indent}    /// Wraps a raw borrowed Component Model resource handle ID."
    )
    .unwrap();
    writeln!(out, "{indent}    ///").unwrap();
    writeln!(out, "{indent}    /// # Safety").unwrap();
    writeln!(
        out,
        "{indent}    /// `handle` must remain valid for at least the lifetime `'a`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const unsafe fn from_handle(handle: u32) -> Self {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        Self {{ handle, _marker: ::core::marker::PhantomData }}"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(
        out,
        "{indent}    /// Returns the raw resource table handle ID."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn handle(self) -> u32 {{ self.handle }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl<'a> ::core::convert::From<&'a {rust_name}> for {rust_name}Borrow<'a> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    fn from(owned: &'a {rust_name}) -> Self {{ owned.borrow() }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_guest_type_decl(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) -> Result<(), BindgenError> {
    if contains_borrow(vt) {
        return Err(BindgenError::Unsupported(format!(
            "guest bindings do not support `borrow<T>` inside named WIT type `{wit_name}`"
        )));
    }
    match vt {
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            if let Some(origin) = reg.lookup_val(vt) {
                if origin.module.as_deref() == current_mod && origin.rust_name == rust_name {
                    emit_guest_named_val_type(
                        out,
                        wit_name,
                        rust_name,
                        vt,
                        current_mod,
                        reg,
                        opts,
                        indent,
                    )?;
                } else {
                    let target = reg.path_for_origin(origin, current_mod);
                    if origin.rust_name == rust_name && origin.module.as_deref() != current_mod {
                        writeln!(out, "{indent}pub use {target};").unwrap();
                    } else {
                        writeln!(out, "{indent}pub type {rust_name} = {target};").unwrap();
                    }
                    writeln!(out).unwrap();
                }
            } else {
                emit_guest_named_val_type(
                    out,
                    wit_name,
                    rust_name,
                    vt,
                    current_mod,
                    reg,
                    opts,
                    indent,
                )?;
            }
        }
        other => {
            let rhs = guest_rust_type_for_val(other, current_mod, reg);
            writeln!(out, "{indent}/// Type alias for WIT `{wit_name}`.").unwrap();
            writeln!(out, "{indent}pub type {rust_name} = {rhs};").unwrap();
            writeln!(out).unwrap();
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_guest_named_val_type(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) -> Result<(), BindgenError> {
    if contains_borrow(vt) {
        return Err(BindgenError::Unsupported(format!(
            "guest bindings do not support `borrow<T>` inside named WIT type `{wit_name}`"
        )));
    }
    let clone_derive = if is_clone_valtype(vt) {
        "::core::clone::Clone, "
    } else {
        ""
    };
    let serde_attr = if opts.derive_serde && is_guest_serde_eligible(vt) {
        ", serde::Serialize, serde::Deserialize"
    } else {
        ""
    };

    match vt {
        ValType::Record(fields) => {
            writeln!(out, "{indent}/// Generated from WIT record `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive({clone_derive}::core::fmt::Debug, ::core::cmp::PartialEq{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}pub struct {rust_name} {{").unwrap();
            for (fname, fty) in fields {
                let rname = to_snake_ident(fname);
                let rty = guest_rust_type_for_val(fty, current_mod, reg);
                writeln!(out, "{indent}    /// Field `{fname}`.").unwrap();
                writeln!(out, "{indent}    pub {rname}: {rty},").unwrap();
            }
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Enum(cases) => {
            writeln!(out, "{indent}/// Generated from WIT enum `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}#[repr(u32)]").unwrap();
            writeln!(out, "{indent}pub enum {rust_name} {{").unwrap();
            for (idx, cname) in cases.iter().enumerate() {
                let rname = to_upper_camel_ident(cname);
                writeln!(out, "{indent}    /// Case `{cname}`.").unwrap();
                writeln!(out, "{indent}    {rname} = {idx},").unwrap();
            }
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Variant(cases) => {
            writeln!(out, "{indent}/// Generated from WIT variant `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive({clone_derive}::core::fmt::Debug, ::core::cmp::PartialEq{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}pub enum {rust_name} {{").unwrap();
            for case in cases {
                let rname = to_upper_camel_ident(&case.name);
                writeln!(out, "{indent}    /// Variant case `{}`.", case.name).unwrap();
                match &case.ty {
                    Some(pty) => {
                        let rty = guest_rust_type_for_val(pty, current_mod, reg);
                        writeln!(out, "{indent}    {rname}({rty}),").unwrap();
                    }
                    None => writeln!(out, "{indent}    {rname},").unwrap(),
                }
            }
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Flags(labels) => {
            if labels.len() > 64 {
                let nwords = canon::flags_u32_count(labels.len());
                writeln!(out, "{indent}/// Generated from WIT flags `{wit_name}`.").unwrap();
                writeln!(
                    out,
                    "{indent}#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
                )
                .unwrap();
                writeln!(out, "{indent}pub struct {rust_name}(pub [u32; {nwords}]);").unwrap();
                writeln!(
                    out,
                    "{indent}impl ::core::default::Default for {rust_name} {{"
                )
                .unwrap();
                writeln!(out, "{indent}    fn default() -> Self {{ Self::empty() }}").unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out, "{indent}impl {rust_name} {{").unwrap();
                for (i, label) in labels.iter().enumerate() {
                    let cname = to_screaming_snake_ident(label);
                    let mut words = vec!["0u32".to_owned(); nwords];
                    words[i / 32] = format!("1u32 << {}", i % 32);
                    writeln!(out, "{indent}    /// Flag `{label}` (bit {i}).").unwrap();
                    writeln!(
                        out,
                        "{indent}    pub const {cname}: Self = Self([{}]);",
                        words.join(", ")
                    )
                    .unwrap();
                }
                writeln!(out, "{indent}    /// Returns an empty flags set.").unwrap();
                writeln!(
                    out,
                    "{indent}    pub const fn empty() -> Self {{ Self([0u32; {nwords}]) }}"
                )
                .unwrap();
                writeln!(out, "{indent}    /// Returns the raw bit words.").unwrap();
                writeln!(
                    out,
                    "{indent}    pub const fn bits(self) -> [u32; {nwords}] {{ self.0 }}"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    /// Returns `true` if all bits in `other` are set in `self`."
                )
                .unwrap();
                let contains_expr: Vec<String> = (0..nwords)
                    .map(|w| format!("(self.0[{w}] & other.0[{w}]) == other.0[{w}]"))
                    .collect();
                writeln!(
                    out,
                    "{indent}    pub const fn contains(self, other: Self) -> bool {{ {} }}",
                    contains_expr.join(" && ")
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    /// Inserts all bits from `other` into `self`."
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    pub fn insert(&mut self, other: Self) {{ let mut i = 0; while i < {nwords} {{ self.0[i] |= other.0[i]; i += 1; }} }}"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    /// Removes all bits in `other` from `self`."
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    pub fn remove(&mut self, other: Self) {{ let mut i = 0; while i < {nwords} {{ self.0[i] &= !other.0[i]; i += 1; }} }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out, "{indent}impl ::core::ops::BitOr for {rust_name} {{").unwrap();
                writeln!(out, "{indent}    type Output = Self;").unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitor(mut self, rhs: Self) -> Self {{ self.insert(rhs); self }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(
                    out,
                    "{indent}impl ::core::ops::BitOrAssign for {rust_name} {{"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitor_assign(&mut self, rhs: Self) {{ self.insert(rhs); }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out, "{indent}impl ::core::ops::BitAnd for {rust_name} {{").unwrap();
                writeln!(out, "{indent}    type Output = Self;").unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitand(mut self, rhs: Self) -> Self {{ let mut i = 0; while i < {nwords} {{ self.0[i] &= rhs.0[i]; i += 1; }} self }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(
                    out,
                    "{indent}impl ::core::ops::BitAndAssign for {rust_name} {{"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitand_assign(&mut self, rhs: Self) {{ let mut i = 0; while i < {nwords} {{ self.0[i] &= rhs.0[i]; i += 1; }} }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out).unwrap();
            } else {
                let use_u64 = labels.len() > 32;
                let repr = if use_u64 { "u64" } else { "u32" };
                writeln!(out, "{indent}/// Generated from WIT flags `{wit_name}`.").unwrap();
                writeln!(
                    out,
                    "{indent}#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::default::Default, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash{serde_attr})]"
                )
                .unwrap();
                writeln!(out, "{indent}pub struct {rust_name}(pub {repr});").unwrap();
                writeln!(out, "{indent}impl {rust_name} {{").unwrap();
                for (i, label) in labels.iter().enumerate() {
                    let cname = to_screaming_snake_ident(label);
                    writeln!(out, "{indent}    /// Flag `{label}` (bit {i}).").unwrap();
                    writeln!(
                        out,
                        "{indent}    pub const {cname}: Self = Self(1{repr} << {i});"
                    )
                    .unwrap();
                }
                writeln!(out, "{indent}    /// Returns an empty flags set.").unwrap();
                writeln!(
                    out,
                    "{indent}    pub const fn empty() -> Self {{ Self(0) }}"
                )
                .unwrap();
                writeln!(out, "{indent}    /// Returns the raw bit representation.").unwrap();
                writeln!(
                    out,
                    "{indent}    pub const fn bits(self) -> {repr} {{ self.0 }}"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    /// Returns `true` if all bits in `other` are set in `self`."
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    pub const fn contains(self, other: Self) -> bool {{ (self.0 & other.0) == other.0 }}"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    /// Inserts all bits from `other` into `self`."
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    pub fn insert(&mut self, other: Self) {{ self.0 |= other.0; }}"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    /// Removes all bits in `other` from `self`."
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    pub fn remove(&mut self, other: Self) {{ self.0 &= !other.0; }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out, "{indent}impl ::core::ops::BitOr for {rust_name} {{").unwrap();
                writeln!(out, "{indent}    type Output = Self;").unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitor(self, rhs: Self) -> Self {{ Self(self.0 | rhs.0) }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(
                    out,
                    "{indent}impl ::core::ops::BitOrAssign for {rust_name} {{"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitor_assign(&mut self, rhs: Self) {{ self.0 |= rhs.0; }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out, "{indent}impl ::core::ops::BitAnd for {rust_name} {{").unwrap();
                writeln!(out, "{indent}    type Output = Self;").unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitand(self, rhs: Self) -> Self {{ Self(self.0 & rhs.0) }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(
                    out,
                    "{indent}impl ::core::ops::BitAndAssign for {rust_name} {{"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}    fn bitand_assign(&mut self, rhs: Self) {{ self.0 &= rhs.0; }}"
                )
                .unwrap();
                writeln!(out, "{indent}}}").unwrap();
                writeln!(out).unwrap();
            }
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_guest_interface_module(
    out: &mut String,
    mod_name: &str,
    link_name: &str,
    iface: &InstanceType,
    emit_imports: bool,
    emit_exports: bool,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
) -> Result<Vec<ExportShimMeta>, BindgenError> {
    writeln!(
        out,
        "/// Generated guest bindings for WIT interface `{link_name}`."
    )
    .unwrap();
    writeln!(
        out,
        "#[allow(dead_code, unused_imports, unused_variables, clippy::all)]"
    )
    .unwrap();
    writeln!(out, "pub mod {mod_name} {{").unwrap();
    writeln!(
        out,
        "    /// Canonical WIT interface identifier used during component linking."
    )
    .unwrap();
    writeln!(out, "    pub const INTERFACE_NAME: &str = {link_name:?};").unwrap();
    writeln!(out).unwrap();

    let drop_module = if !emit_imports && emit_exports {
        format!("[export]{link_name}")
    } else {
        link_name.to_owned()
    };

    for (wit_name, ct) in &iface.types {
        let rust_name = to_upper_camel_ident(wit_name);
        match ct {
            ComponentType::Resource(id) => {
                if let Some(origin) = reg.resources.get(id) {
                    if origin.module.as_deref() == Some(mod_name) && origin.rust_name == rust_name {
                        emit_guest_resource_wrapper(
                            out,
                            &rust_name,
                            wit_name,
                            &drop_module,
                            "    ",
                        );
                    } else {
                        let target = reg.path_for_origin(origin, Some(mod_name));
                        if origin.rust_name == rust_name {
                            writeln!(out, "    pub use {target};").unwrap();
                            writeln!(out, "    pub use {target}Borrow;").unwrap();
                        } else {
                            writeln!(out, "    pub type {rust_name} = {target};").unwrap();
                            writeln!(
                                out,
                                "    pub type {rust_name}Borrow<'a> = {target}Borrow<'a>;"
                            )
                            .unwrap();
                        }
                        writeln!(out).unwrap();
                    }
                } else {
                    emit_guest_resource_wrapper(out, &rust_name, wit_name, &drop_module, "    ");
                }
            }
            ComponentType::Val(vt) => {
                emit_guest_type_decl(
                    out,
                    wit_name,
                    &rust_name,
                    vt,
                    Some(mod_name),
                    reg,
                    opts,
                    "    ",
                )?;
            }
            _ => {}
        }
    }

    let mut used_imp_names = BTreeSet::new();
    if emit_imports {
        for (wit_func_name, fty) in &iface.funcs {
            let rust_fn =
                alloc_unique_ident(&wit_func_to_rust_method(wit_func_name), &mut used_imp_names);
            emit_guest_import_wrapper(
                out,
                link_name,
                wit_func_name,
                &rust_fn,
                fty,
                Some(mod_name),
                reg,
                "    ",
            )?;
        }
    }

    let mut export_shims = Vec::new();
    if emit_exports && !iface.funcs.is_empty() {
        for (wit_func_name, fty) in &iface.funcs {
            validate_guest_func_sig(&format!("{link_name}#{wit_func_name}"), fty)?;
        }
        let mut used_trait_names = BTreeSet::new();
        writeln!(
            out,
            "    /// Guest implementation trait for exported WIT interface `{link_name}`."
        )
        .unwrap();
        writeln!(out, "    pub trait Guest {{").unwrap();
        let mut method_names = Vec::with_capacity(iface.funcs.len());
        for (wit_func_name, fty) in &iface.funcs {
            let rust_method = alloc_unique_ident(
                &wit_func_to_rust_method(wit_func_name),
                &mut used_trait_names,
            );
            let params_sig = format_rust_params(fty, Some(mod_name), reg);
            let ret_sig = format_rust_ret(fty, Some(mod_name), reg);
            writeln!(out, "        /// Exported WIT function `{wit_func_name}`.").unwrap();
            writeln!(out, "        fn {rust_method}({params_sig}){ret_sig};").unwrap();
            method_names.push((wit_func_name.as_str(), rust_method, fty));
        }
        writeln!(out, "    }}").unwrap();
        writeln!(out).unwrap();

        for (wit_func_name, rust_method, fty) in method_names {
            let export_name = format!("{link_name}#{wit_func_name}");
            let shim_suffix = strip_raw_prefix(&rust_method);
            let helper_name = format!("_export_{shim_suffix}");
            let post_name = format!("_post_return_{shim_suffix}");
            let (core_params, core_result, has_post) = emit_guest_export_helpers(
                out,
                &export_name,
                &helper_name,
                &post_name,
                "Guest",
                &rust_method,
                fty,
                Some(mod_name),
                reg,
                "    ",
            )?;
            let fn_ident = format!("__wtime_exp_{}_{}", strip_raw_prefix(mod_name), shim_suffix);
            export_shims.push(ExportShimMeta {
                export_name,
                helper_path: format!("{mod_name}::{helper_name}"),
                post_return_path: has_post.then(|| format!("{mod_name}::{post_name}")),
                fn_ident,
                core_params,
                core_result,
            });
        }
    }

    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();
    Ok(export_shims)
}

#[allow(clippy::too_many_arguments)]
fn emit_guest_world_bindings(
    out: &mut String,
    doc: &WitDocument,
    world_name: &str,
    imports: &BTreeMap<String, ComponentType>,
    exports: &BTreeMap<String, ComponentType>,
    iface_export_shims: &BTreeMap<IfaceIdentity, Vec<ExportShimMeta>>,
    reg: &TypeRegistry,
    is_primary_world: bool,
    multiple_worlds: bool,
) -> Result<(), BindgenError> {
    let world_snake = to_snake_ident(world_name);
    let world_camel = to_upper_camel_ident(world_name);

    // Emit safe wrapper functions for direct world-level function imports.
    let mut used_imp = BTreeSet::new();
    for (imp_name, ct) in imports {
        if let ComponentType::Func(fty) = ct {
            let base = if multiple_worlds && !is_primary_world {
                to_snake_ident(&format!("{world_name}-{imp_name}"))
            } else {
                wit_func_to_rust_method(imp_name)
            };
            let rust_fn = alloc_unique_ident(&base, &mut used_imp);
            emit_guest_import_wrapper(out, "$root", imp_name, &rust_fn, fty, None, reg, "")?;
        }
    }

    // Collect direct world function exports.
    let direct_exports: Vec<(&String, &ComponentFuncType)> = exports
        .iter()
        .filter_map(|(name, ct)| match ct {
            ComponentType::Func(fty) => Some((name, fty)),
            _ => None,
        })
        .collect();

    let mut all_shims: Vec<ExportShimMeta> = Vec::new();
    if !direct_exports.is_empty() {
        for &(wit_func_name, fty) in &direct_exports {
            validate_guest_func_sig(&format!("{world_name}#{wit_func_name}"), fty)?;
        }
        let trait_name = if is_primary_world {
            "Guest".to_owned()
        } else {
            format!("{world_camel}Guest")
        };
        let mut used_methods = BTreeSet::new();
        writeln!(
            out,
            "/// Guest implementation trait for direct exports of WIT world `{world_name}`."
        )
        .unwrap();
        writeln!(out, "pub trait {trait_name} {{").unwrap();
        let mut methods = Vec::with_capacity(direct_exports.len());
        for &(wit_func_name, fty) in &direct_exports {
            let rust_method =
                alloc_unique_ident(&wit_func_to_rust_method(wit_func_name), &mut used_methods);
            let params_sig = format_rust_params(fty, None, reg);
            let ret_sig = format_rust_ret(fty, None, reg);
            writeln!(out, "    /// Exported WIT function `{wit_func_name}`.").unwrap();
            writeln!(out, "    fn {rust_method}({params_sig}){ret_sig};").unwrap();
            methods.push((wit_func_name.as_str(), rust_method, fty));
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        for (wit_func_name, rust_method, fty) in methods {
            let raw_suffix = strip_raw_prefix(&rust_method);
            let helper_prefix = if is_primary_world {
                raw_suffix.to_owned()
            } else {
                format!("{}_{raw_suffix}", strip_raw_prefix(&world_snake))
            };
            let helper_name = format!("_export_{helper_prefix}");
            let post_name = format!("_post_return_{helper_prefix}");
            let (core_params, core_result, has_post) = emit_guest_export_helpers(
                out,
                &format!("{world_name}#{wit_func_name}"),
                &helper_name,
                &post_name,
                &trait_name,
                &rust_method,
                fty,
                None,
                reg,
                "",
            )?;
            all_shims.push(ExportShimMeta {
                export_name: wit_func_name.to_owned(),
                helper_path: helper_name,
                post_return_path: has_post.then_some(post_name),
                fn_ident: format!("__wtime_exp_root_{helper_prefix}"),
                core_params,
                core_result,
            });
        }
    }

    // Collect exported interface shims belonging to this world.
    let mut shim_refs: Vec<&ExportShimMeta> = all_shims.iter().collect();
    for (exp_name, ct) in exports {
        if let ComponentType::Instance(iface) = ct {
            let identity =
                classify_iface_identity(doc, world_name, IfaceDirection::Export, exp_name, iface);
            if let Some(if_shims) = iface_export_shims.get(&identity) {
                shim_refs.extend(if_shims.iter());
            }
        }
    }

    let world_macro_name = format!("export_{}", strip_raw_prefix(&world_snake));
    if is_primary_world {
        emit_export_macro(out, "export", Some(&world_macro_name), &shim_refs);
    } else {
        emit_export_macro(out, &world_macro_name, None, &shim_refs);
    }

    Ok(())
}

fn emit_export_macro(
    out: &mut String,
    macro_name: &str,
    alias_name: Option<&str>,
    shims: &[&ExportShimMeta],
) {
    writeln!(
        out,
        "/// Exports a guest implementation type `$ty` using Component Model Canonical ABI shims"
    )
    .unwrap();
    writeln!(
        out,
        "/// (`cabi_realloc`, exported entry points, and `cabi_post_*` cleanup shims)."
    )
    .unwrap();
    writeln!(out, "#[allow(unused_macros)]").unwrap();
    writeln!(out, "macro_rules! {macro_name} {{").unwrap();
    writeln!(out, "    ($ty:ty) => {{").unwrap();
    writeln!(out, "        {macro_name}!($ty, with_types_in self);").unwrap();
    writeln!(out, "    }};").unwrap();
    writeln!(out, "    ($ty:ty, with_types_in $($path:tt)*) => {{").unwrap();
    writeln!(out, "        #[unsafe(export_name = \"cabi_realloc\")]").unwrap();
    writeln!(out, "        #[allow(clippy::missing_safety_doc)]").unwrap();
    writeln!(
        out,
        "        pub unsafe extern \"C\" fn __wtime_cabi_realloc("
    )
    .unwrap();
    writeln!(out, "            old_ptr: *mut u8,").unwrap();
    writeln!(out, "            old_size: usize,").unwrap();
    writeln!(out, "            align: usize,").unwrap();
    writeln!(out, "            new_size: usize,").unwrap();
    writeln!(out, "        ) -> *mut u8 {{").unwrap();
    writeln!(
        out,
        "            // SAFETY: Delegates to generated Canonical ABI allocator helper."
    )
    .unwrap();
    writeln!(
        out,
        "            unsafe {{ $($path)*::_rt::cabi_realloc(old_ptr, old_size, align, new_size) }}"
    )
    .unwrap();
    writeln!(out, "        }}").unwrap();

    for shim in shims {
        let param_list: Vec<String> = shim
            .core_params
            .iter()
            .enumerate()
            .map(|(i, ft)| format!("arg{i}: {}", ft.rust_name()))
            .collect();
        let arg_names: Vec<String> = (0..shim.core_params.len())
            .map(|i| format!("arg{i}"))
            .collect();
        let ret_sig = match shim.core_result {
            Some(ft) => format!(" -> {}", ft.rust_name()),
            None => String::new(),
        };
        writeln!(
            out,
            "        #[unsafe(export_name = {:?})]",
            shim.export_name
        )
        .unwrap();
        writeln!(out, "        #[allow(clippy::missing_safety_doc)]").unwrap();
        writeln!(
            out,
            "        pub unsafe extern \"C\" fn {}({}){ret_sig} {{",
            shim.fn_ident,
            param_list.join(", ")
        )
        .unwrap();
        writeln!(
            out,
            "            // SAFETY: Host invokes this Canonical ABI export with valid core arguments."
        )
        .unwrap();
        writeln!(
            out,
            "            unsafe {{ $($path)*::{}::<$ty>({}) }}",
            shim.helper_path,
            arg_names.join(", ")
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();

        if let Some(post_path) = &shim.post_return_path {
            let post_export = format!("cabi_post_{}", shim.export_name);
            writeln!(out, "        #[unsafe(export_name = {post_export:?})]").unwrap();
            writeln!(out, "        #[allow(clippy::missing_safety_doc)]").unwrap();
            writeln!(
                out,
                "        pub unsafe extern \"C\" fn {}_post(ret_ptr: i32) {{",
                shim.fn_ident
            )
            .unwrap();
            writeln!(
                out,
                "            // SAFETY: Host invokes `cabi_post_*` with the pointer returned by the export."
            )
            .unwrap();
            writeln!(
                out,
                "            unsafe {{ $($path)*::{post_path}(ret_ptr) }}"
            )
            .unwrap();
            writeln!(out, "        }}").unwrap();
        }
    }

    writeln!(out, "    }};").unwrap();
    writeln!(out, "}}").unwrap();
    writeln!(out, "#[allow(unused_imports)]").unwrap();
    writeln!(out, "pub(crate) use {macro_name};").unwrap();
    writeln!(out).unwrap();

    if let Some(alias) = alias_name
        && alias != macro_name
    {
        writeln!(out, "/// World-specific alias for [`{macro_name}!`].").unwrap();
        writeln!(out, "#[allow(unused_macros)]").unwrap();
        writeln!(out, "macro_rules! {alias} {{").unwrap();
        writeln!(out, "    ($($t:tt)*) => {{ {macro_name}!($($t)*); }};").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out, "#[allow(unused_imports)]").unwrap();
        writeln!(out, "pub(crate) use {alias};").unwrap();
        writeln!(out).unwrap();
    }
}

fn validate_guest_func_sig(
    display_name: &str,
    fty: &ComponentFuncType,
) -> Result<(), BindgenError> {
    if fty.is_async {
        return Err(BindgenError::Unsupported(format!(
            "guest bindings do not yet support Component Model async function `{display_name}` (`async func`)"
        )));
    }
    if fty.result.as_ref().is_some_and(contains_borrow) {
        return Err(BindgenError::Unsupported(format!(
            "guest bindings do not support returning borrowed resource handles in `{display_name}`"
        )));
    }
    Ok(())
}

fn format_rust_params(
    fty: &ComponentFuncType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
    let mut used = BTreeSet::new();
    let mut parts = Vec::with_capacity(fty.params.len());
    for (pname, pty) in &fty.params {
        let rname = alloc_unique_ident(&to_snake_ident(pname), &mut used);
        let rty = guest_rust_type_for_val(pty, current_mod, reg);
        parts.push(format!("{rname}: {rty}"));
    }
    parts.join(", ")
}

fn format_rust_ret(
    fty: &ComponentFuncType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
    match &fty.result {
        None => String::new(),
        Some(rty) => format!(" -> {}", guest_rust_type_for_val(rty, current_mod, reg)),
    }
}

fn rt_path(current_mod: Option<&str>) -> &'static str {
    if current_mod.is_some() {
        "super::_rt"
    } else {
        "_rt"
    }
}

/// Emits a safe guest wrapper function calling a Canonical ABI imported core function.
#[allow(clippy::too_many_arguments)]
fn emit_guest_import_wrapper(
    out: &mut String,
    import_module: &str,
    wit_func_name: &str,
    rust_fn_name: &str,
    fty: &ComponentFuncType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    indent: &str,
) -> Result<(), BindgenError> {
    validate_guest_func_sig(&format!("{import_module}#{wit_func_name}"), fty)?;
    let rt = rt_path(current_mod);
    let mut used = BTreeSet::new();
    let mut param_names = Vec::with_capacity(fty.params.len());
    let mut param_sigs = Vec::with_capacity(fty.params.len());
    for (pname, pty) in &fty.params {
        let rname = alloc_unique_ident(&to_snake_ident(pname), &mut used);
        let rty = guest_rust_type_for_val(pty, current_mod, reg);
        param_sigs.push(format!("{rname}: {rty}"));
        param_names.push((rname, pty));
    }
    let ret_sig = format_rust_ret(fty, current_mod, reg);

    // Determine core ABI signature for the imported function.
    let all_param_flats: Vec<FlatTy> = fty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types_of(t))
        .collect();
    let spilled_params = all_param_flats.len() > canon::MAX_FLAT_PARAMS;

    let res_flats: Vec<FlatTy> = fty.result.as_ref().map(flat_types_of).unwrap_or_default();
    let spilled_result = res_flats.len() > canon::MAX_FLAT_RESULTS;

    let mut core_params: Vec<FlatTy> = if spilled_params {
        vec![FlatTy::I32]
    } else {
        all_param_flats
    };
    if spilled_result {
        core_params.push(FlatTy::I32);
    }
    let core_ret: Option<FlatTy> = if spilled_result {
        None
    } else {
        res_flats.first().copied()
    };

    writeln!(
        out,
        "{indent}/// Safe guest wrapper for imported WIT function `{wit_func_name}`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}#[allow(unused_parens, unused_mut, unused_variables, clippy::all)]"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}pub fn {rust_fn_name}({}){ret_sig} {{",
        param_sigs.join(", ")
    )
    .unwrap();

    // Inner extern "C" import declaration.
    let ext_params: Vec<String> = core_params
        .iter()
        .enumerate()
        .map(|(i, ft)| format!("a{i}: {}", ft.rust_name()))
        .collect();
    let ext_ret = match core_ret {
        Some(ft) => format!(" -> {}", ft.rust_name()),
        None => String::new(),
    };
    writeln!(
        out,
        "{indent}    #[link(wasm_import_module = {import_module:?})]"
    )
    .unwrap();
    writeln!(out, "{indent}    unsafe extern \"C\" {{").unwrap();
    writeln!(out, "{indent}        #[link_name = {wit_func_name:?}]").unwrap();
    writeln!(
        out,
        "{indent}        fn __wtime_imp({}){ext_ret};",
        ext_params.join(", ")
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    let mut tmp_id = 0usize;
    let body_indent = format!("{indent}    ");
    writeln!(
        out,
        "{body_indent}let mut __wtime_cleanup: ::std::vec::Vec<(*mut u8, usize, usize)> = ::std::vec::Vec::new();"
    )
    .unwrap();

    // Lower parameters.
    let mut call_args: Vec<String> = Vec::new();
    if spilled_params {
        let (offsets, total_size, total_align) =
            canon::elem_offsets(fty.params.iter().map(|(_, t)| t))?;
        let alloc_size = (total_size as usize).max(1);
        let alloc_align = (total_align as usize).max(1);
        writeln!(
            out,
            "{body_indent}// SAFETY: Allocate temporary Canonical ABI spilled parameter buffer."
        )
        .unwrap();
        writeln!(
            out,
            "{body_indent}let __wtime_pbuf = unsafe {{ {rt}::alloc_bytes({alloc_size}, {alloc_align}) }};"
        )
        .unwrap();
        writeln!(
            out,
            "{body_indent}__wtime_cleanup.push((__wtime_pbuf, {alloc_size}, {alloc_align}));"
        )
        .unwrap();
        for ((rname, pty), off) in param_names.iter().zip(offsets) {
            let param_ownership = if contains_own(pty) {
                StoreOwnership::ConsumeWithCleanup
            } else {
                StoreOwnership::BorrowWithCleanup
            };
            emit_store_mem(
                out,
                &format!("unsafe {{ __wtime_pbuf.add({off}) }}"),
                rname,
                pty,
                current_mod,
                reg,
                rt,
                param_ownership,
                &mut tmp_id,
                &body_indent,
            )?;
        }
        call_args.push("__wtime_pbuf as usize as i32".to_owned());
    } else {
        for (rname, pty) in &param_names {
            let param_ownership = if contains_own(pty) {
                StoreOwnership::ConsumeWithCleanup
            } else {
                StoreOwnership::BorrowWithCleanup
            };
            let lowered = emit_lower_flat(
                out,
                rname,
                pty,
                current_mod,
                reg,
                rt,
                param_ownership,
                &mut tmp_id,
                &body_indent,
            )?;
            call_args.extend(lowered);
        }
    }

    // Prepare spilled return area if needed.
    if spilled_result {
        let res_ty = fty.result.as_ref().expect("spilled result has type");
        let res_size = (canon::byte_size(res_ty)? as usize).max(1);
        writeln!(
            out,
            "{body_indent}let mut __wtime_ret_area = {rt}::RetArea::<{res_size}>([0u8; {res_size}]);"
        )
        .unwrap();
        call_args.push("__wtime_ret_area.0.as_mut_ptr() as usize as i32".to_owned());
    }

    // Invoke host import.
    writeln!(
        out,
        "{body_indent}// SAFETY: All Canonical ABI arguments and return area pointers are valid for this call."
    )
    .unwrap();
    if core_ret.is_some() {
        writeln!(
            out,
            "{body_indent}let __wtime_raw_ret = unsafe {{ __wtime_imp({}) }};",
            call_args.join(", ")
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{body_indent}unsafe {{ __wtime_imp({}) }};",
            call_args.join(", ")
        )
        .unwrap();
    }

    // Free any temporary Canonical ABI buffers allocated while lowering params.
    writeln!(
        out,
        "{body_indent}for (__wtime_ptr, __wtime_sz, __wtime_al) in __wtime_cleanup {{"
    )
    .unwrap();
    writeln!(
        out,
        "{body_indent}    // SAFETY: Buffer was allocated by `{rt}::alloc_bytes` for this call."
    )
    .unwrap();
    writeln!(
        out,
        "{body_indent}    unsafe {{ {rt}::dealloc_bytes(__wtime_ptr, __wtime_sz, __wtime_al) }};"
    )
    .unwrap();
    writeln!(out, "{body_indent}}}").unwrap();

    // Lift result if any.
    if let Some(res_ty) = &fty.result {
        if spilled_result {
            let lifted = emit_lift_mem(
                out,
                "__wtime_ret_area.0.as_ptr()",
                res_ty,
                current_mod,
                reg,
                rt,
                &mut tmp_id,
                &body_indent,
            )?;
            writeln!(out, "{body_indent}{lifted}").unwrap();
        } else if res_flats.is_empty() {
            writeln!(out, "{body_indent}()").unwrap();
        } else {
            let lifted = emit_lift_flat(
                out,
                &["__wtime_raw_ret".to_owned()],
                res_ty,
                current_mod,
                reg,
                rt,
                &mut tmp_id,
                &body_indent,
            )?;
            writeln!(out, "{body_indent}{lifted}").unwrap();
        }
    }

    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
    Ok(())
}

/// Emits `#[doc(hidden)] pub unsafe fn _export_<name>` and optional `_post_return_<name>`.
#[allow(clippy::too_many_arguments)]
fn emit_guest_export_helpers(
    out: &mut String,
    display_name: &str,
    helper_name: &str,
    post_name: &str,
    trait_name: &str,
    rust_method: &str,
    fty: &ComponentFuncType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    indent: &str,
) -> Result<(Vec<FlatTy>, Option<FlatTy>, bool), BindgenError> {
    validate_guest_func_sig(display_name, fty)?;
    let rt = rt_path(current_mod);
    let all_param_flats: Vec<FlatTy> = fty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types_of(t))
        .collect();
    let spilled_params = all_param_flats.len() > canon::MAX_FLAT_PARAMS;

    let res_flats: Vec<FlatTy> = fty.result.as_ref().map(flat_types_of).unwrap_or_default();
    let spilled_result = res_flats.len() > canon::MAX_FLAT_RESULTS;

    let core_params: Vec<FlatTy> = if spilled_params {
        vec![FlatTy::I32]
    } else {
        all_param_flats
    };
    let core_ret: Option<FlatTy> = if spilled_result {
        Some(FlatTy::I32)
    } else {
        res_flats.first().copied()
    };

    let param_decls: Vec<String> = core_params
        .iter()
        .enumerate()
        .map(|(i, ft)| format!("__wtime_arg{i}: {}", ft.rust_name()))
        .collect();
    let ret_sig = match core_ret {
        Some(ft) => format!(" -> {}", ft.rust_name()),
        None => String::new(),
    };

    writeln!(out, "{indent}#[doc(hidden)]").unwrap();
    writeln!(
        out,
        "{indent}#[allow(unused_parens, unused_mut, unused_variables, clippy::all)]"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}pub unsafe fn {helper_name}<__WtimeT: {trait_name}>({}){ret_sig} {{",
        param_decls.join(", ")
    )
    .unwrap();

    let body_indent = format!("{indent}    ");
    let mut tmp_id = 0usize;
    let mut rust_call_args = Vec::with_capacity(fty.params.len());

    if spilled_params {
        let (offsets, total_size, total_align) =
            canon::elem_offsets(fty.params.iter().map(|(_, t)| t))?;
        writeln!(
            out,
            "{body_indent}let __wtime_pptr = __wtime_arg0 as u32 as usize as *const u8;"
        )
        .unwrap();
        for ((_, pty), off) in fty.params.iter().zip(offsets) {
            let lifted = emit_lift_mem(
                out,
                &format!("unsafe {{ __wtime_pptr.add({off}) }}"),
                pty,
                current_mod,
                reg,
                rt,
                &mut tmp_id,
                &body_indent,
            )?;
            let var = format!("__wtime_param_{tmp_id}");
            tmp_id += 1;
            writeln!(out, "{body_indent}let {var} = {lifted};").unwrap();
            rust_call_args.push(var);
        }
        writeln!(
            out,
            "{body_indent}// SAFETY: Free spilled parameter buffer allocated by host via `cabi_realloc`."
        )
        .unwrap();
        writeln!(
            out,
            "{body_indent}unsafe {{ {rt}::dealloc_bytes(__wtime_pptr as *mut u8, {}, {}) }};",
            total_size,
            total_align.max(1)
        )
        .unwrap();
    } else {
        let mut flat_cursor = 0usize;
        for (_, pty) in &fty.params {
            let n = flat_types_of(pty).len();
            let slice: Vec<String> = (flat_cursor..flat_cursor + n)
                .map(|idx| format!("__wtime_arg{idx}"))
                .collect();
            flat_cursor += n;
            let lifted = emit_lift_flat(
                out,
                &slice,
                pty,
                current_mod,
                reg,
                rt,
                &mut tmp_id,
                &body_indent,
            )?;
            let var = format!("__wtime_param_{tmp_id}");
            tmp_id += 1;
            writeln!(out, "{body_indent}let {var} = {lifted};").unwrap();
            rust_call_args.push(var);
        }
    }

    // Invoke guest trait implementation.
    if fty.result.is_some() {
        writeln!(
            out,
            "{body_indent}let __wtime_res = <__WtimeT as {trait_name}>::{rust_method}({});",
            rust_call_args.join(", ")
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{body_indent}<__WtimeT as {trait_name}>::{rust_method}({});",
            rust_call_args.join(", ")
        )
        .unwrap();
    }

    // Lower return value.
    if let Some(res_ty) = &fty.result {
        if spilled_result {
            let res_size = (canon::byte_size(res_ty)? as usize).max(1);
            writeln!(
                out,
                "{body_indent}static __WTIME_RET: {rt}::SyncRetArea<{res_size}> = {rt}::SyncRetArea::new();"
            )
            .unwrap();
            writeln!(
                out,
                "{body_indent}let __wtime_rptr = __WTIME_RET.as_mut_ptr();"
            )
            .unwrap();
            emit_store_mem(
                out,
                "__wtime_rptr",
                "__wtime_res",
                res_ty,
                current_mod,
                reg,
                rt,
                StoreOwnership::TransferLeak,
                &mut tmp_id,
                &body_indent,
            )?;
            writeln!(out, "{body_indent}__wtime_rptr as usize as i32").unwrap();
        } else if !res_flats.is_empty() {
            let lowered = emit_lower_flat(
                out,
                "__wtime_res",
                res_ty,
                current_mod,
                reg,
                rt,
                StoreOwnership::TransferLeak,
                &mut tmp_id,
                &body_indent,
            )?;
            writeln!(out, "{body_indent}{}", lowered[0]).unwrap();
        }
    }

    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    if spilled_result {
        let res_ty = fty.result.as_ref().expect("spilled result has type");
        writeln!(out, "{indent}#[doc(hidden)]").unwrap();
        writeln!(
            out,
            "{indent}#[allow(unused_parens, unused_mut, unused_variables, clippy::all)]"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}pub unsafe fn {post_name}(__wtime_ret_ptr: i32) {{"
        )
        .unwrap();
        if needs_post_return(res_ty) {
            writeln!(
                out,
                "{body_indent}let __wtime_ptr = __wtime_ret_ptr as u32 as usize as *const u8;"
            )
            .unwrap();
            let mut post_tmp = 0usize;
            emit_post_return_mem(out, "__wtime_ptr", res_ty, rt, &mut post_tmp, &body_indent)?;
        } else {
            writeln!(out, "{body_indent}let _ = __wtime_ret_ptr;").unwrap();
        }
        writeln!(out, "{indent}}}").unwrap();
        writeln!(out).unwrap();
    }

    Ok((core_params, core_ret, spilled_result))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreOwnership {
    /// Borrow `String`/`Vec<u8>` directly (zero copy) and record temporary list buffers in `__wtime_cleanup`.
    BorrowWithCleanup,
    /// Move values by ownership (consuming `own<T>` via `into_handle()`), transferring any nested
    /// `String`/`Vec<u8>`/list buffers into `__wtime_cleanup` so they stay valid across the call
    /// and are freed immediately afterward.
    ConsumeWithCleanup,
    /// Transfer ownership into leaked exact-sized heap buffers freed later by `cabi_post_*`.
    TransferLeak,
}

/// Lowers a Rust value `val_expr` of type `vt` into a list of flat core expressions (`i32`/`i64`/`f32`/`f64`).
#[allow(clippy::too_many_arguments)]
fn emit_lower_flat(
    out: &mut String,
    val_expr: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    rt: &str,
    ownership: StoreOwnership,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<Vec<String>, BindgenError> {
    match vt {
        ValType::Bool => Ok(vec![format!("i32::from({val_expr})")]),
        ValType::S8 | ValType::U8 | ValType::S16 | ValType::U16 | ValType::S32 | ValType::U32 => {
            Ok(vec![format!("({val_expr}) as i32")])
        }
        ValType::S64 | ValType::U64 => Ok(vec![format!("({val_expr}) as i64")]),
        ValType::F32 | ValType::F64 => Ok(vec![val_expr.to_owned()]),
        ValType::Char => Ok(vec![format!("({val_expr}) as u32 as i32")]),
        ValType::Enum(_) => Ok(vec![format!("({val_expr}) as u32 as i32")]),
        ValType::Own(id) => {
            if reg.resources.contains_key(id) {
                Ok(vec![format!("({val_expr}).into_handle() as i32")])
            } else {
                Ok(vec![format!("({val_expr}) as i32")])
            }
        }
        ValType::Borrow(id) => {
            if reg.resources.contains_key(id) {
                Ok(vec![format!("({val_expr}).handle() as i32")])
            } else {
                Ok(vec![format!("({val_expr}) as i32")])
            }
        }
        ValType::Future(_) | ValType::Stream(_) | ValType::ErrorContext => {
            Ok(vec![format!("({val_expr}).raw() as i32")])
        }
        ValType::Flags(labels) => {
            let nwords = canon::flags_u32_count(labels.len());
            if nwords == 0 {
                Ok(vec![])
            } else if nwords == 1 {
                Ok(vec![format!("({val_expr}).bits() as i32")])
            } else if nwords == 2 {
                let v = format!("__wtime_fl_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {v} = ({val_expr}).bits();").unwrap();
                Ok(vec![
                    format!("{v} as u32 as i32"),
                    format!("({v} >> 32) as u32 as i32"),
                ])
            } else {
                let v = format!("__wtime_fl_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {v} = ({val_expr}).bits();").unwrap();
                Ok((0..nwords).map(|w| format!("{v}[{w}] as i32")).collect())
            }
        }
        ValType::String => {
            let p = format!("__wtime_sp_{}", *tmp_id);
            let l = format!("__wtime_sl_{}", *tmp_id);
            let sv = format!("__wtime_sv_{}", *tmp_id);
            *tmp_id += 1;
            match ownership {
                StoreOwnership::BorrowWithCleanup => {
                    writeln!(out, "{indent}let {sv} = {val_expr};").unwrap();
                    writeln!(
                        out,
                        "{indent}let ({l}, _) = {rt}::checked_list_byte_len({sv}.len(), 1, 1);"
                    )
                    .unwrap();
                    writeln!(out, "{indent}let {p} = {sv}.as_ptr() as usize as i32;").unwrap();
                }
                StoreOwnership::ConsumeWithCleanup => {
                    writeln!(
                        out,
                        "{indent}let ({p}, {l}) = {rt}::leak_string({val_expr});"
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{indent}__wtime_cleanup.push(({p} as u32 as usize as *mut u8, {l} as u32 as usize, 1));"
                    )
                    .unwrap();
                }
                StoreOwnership::TransferLeak => {
                    writeln!(
                        out,
                        "{indent}let ({p}, {l}) = {rt}::leak_string({val_expr});"
                    )
                    .unwrap();
                }
            }
            Ok(vec![p, l])
        }
        ValType::List(inner) => {
            let (p, l) = emit_lower_list_pair(
                out,
                val_expr,
                inner,
                current_mod,
                reg,
                rt,
                ownership,
                tmp_id,
                indent,
            )?;
            Ok(vec![p, l])
        }
        ValType::Record(fields) => {
            let rvar = format!("__wtime_rec_{}", *tmp_id);
            *tmp_id += 1;
            let bind_prefix = match ownership {
                StoreOwnership::BorrowWithCleanup => "&",
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => "",
            };
            writeln!(out, "{indent}let {rvar} = {bind_prefix}({val_expr});").unwrap();
            let mut flats = Vec::new();
            for (fname, fty) in fields {
                let field_rust = to_snake_ident(fname);
                let field_expr = match ownership {
                    StoreOwnership::BorrowWithCleanup if is_copy_valtype(fty) => {
                        format!("{rvar}.{field_rust}")
                    }
                    StoreOwnership::BorrowWithCleanup => format!("(&{rvar}.{field_rust})"),
                    StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                        format!("{rvar}.{field_rust}")
                    }
                };
                flats.extend(emit_lower_flat(
                    out,
                    &field_expr,
                    fty,
                    current_mod,
                    reg,
                    rt,
                    ownership,
                    tmp_id,
                    indent,
                )?);
            }
            Ok(flats)
        }
        ValType::Tuple(elems) => {
            let tvar = format!("__wtime_tup_{}", *tmp_id);
            *tmp_id += 1;
            let bind_prefix = match ownership {
                StoreOwnership::BorrowWithCleanup => "&",
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => "",
            };
            writeln!(out, "{indent}let {tvar} = {bind_prefix}({val_expr});").unwrap();
            let mut flats = Vec::new();
            for (i, ety) in elems.iter().enumerate() {
                let elem_expr = match ownership {
                    StoreOwnership::BorrowWithCleanup if is_copy_valtype(ety) => {
                        format!("{tvar}.{i}")
                    }
                    StoreOwnership::BorrowWithCleanup => format!("(&{tvar}.{i})"),
                    StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                        format!("{tvar}.{i}")
                    }
                };
                flats.extend(emit_lower_flat(
                    out,
                    &elem_expr,
                    ety,
                    current_mod,
                    reg,
                    rt,
                    ownership,
                    tmp_id,
                    indent,
                )?);
            }
            Ok(flats)
        }
        ValType::Option(inner) => {
            let payload_flats = flat_types_of(inner);
            let out_vars: Vec<String> = (0..=payload_flats.len())
                .map(|i| {
                    let v = format!("__wtime_opt_{}_{i}", *tmp_id);
                    v
                })
                .collect();
            *tmp_id += 1;
            let tuple_lhs = if out_vars.len() == 1 {
                out_vars[0].clone()
            } else {
                format!("({})", out_vars.join(", "))
            };
            let match_expr = match ownership {
                StoreOwnership::BorrowWithCleanup => format!("&({val_expr})"),
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                    val_expr.to_owned()
                }
            };
            writeln!(out, "{indent}let {tuple_lhs} = match {match_expr} {{").unwrap();
            let none_zeros: Vec<&str> = payload_flats.iter().map(|ft| ft.zero_lit()).collect();
            if none_zeros.is_empty() {
                writeln!(out, "{indent}    ::core::option::Option::None => 0i32,").unwrap();
            } else {
                writeln!(
                    out,
                    "{indent}    ::core::option::Option::None => (0i32, {}),",
                    none_zeros.join(", ")
                )
                .unwrap();
            }
            writeln!(
                out,
                "{indent}    ::core::option::Option::Some(__wtime_inner) => {{"
            )
            .unwrap();
            let inner_indent = format!("{indent}        ");
            let inner_expr = match ownership {
                StoreOwnership::BorrowWithCleanup if is_copy_valtype(inner) => "*__wtime_inner",
                _ => "__wtime_inner",
            };
            let lowered = emit_lower_flat(
                out,
                inner_expr,
                inner,
                current_mod,
                reg,
                rt,
                ownership,
                tmp_id,
                &inner_indent,
            )?;
            if lowered.is_empty() {
                writeln!(out, "{inner_indent}1i32").unwrap();
            } else {
                writeln!(out, "{inner_indent}(1i32, {})", lowered.join(", ")).unwrap();
            }
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(out_vars)
        }
        ValType::Result { ok, err } => {
            let joined = join_variant_payload_flats([ok.as_deref(), err.as_deref()]);
            let out_vars: Vec<String> = (0..=joined.len())
                .map(|i| format!("__wtime_res_{}_{i}", *tmp_id))
                .collect();
            *tmp_id += 1;
            let tuple_lhs = if out_vars.len() == 1 {
                out_vars[0].clone()
            } else {
                format!("({})", out_vars.join(", "))
            };
            let match_expr = match ownership {
                StoreOwnership::BorrowWithCleanup => format!("&({val_expr})"),
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                    val_expr.to_owned()
                }
            };
            writeln!(out, "{indent}let {tuple_lhs} = match {match_expr} {{").unwrap();
            for (disc, pat, payload_ty) in [
                (0i32, "::core::result::Result::Ok(__wtime_p)", ok.as_deref()),
                (
                    1i32,
                    "::core::result::Result::Err(__wtime_p)",
                    err.as_deref(),
                ),
            ] {
                writeln!(out, "{indent}    {pat} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                let mut slots = Vec::with_capacity(joined.len());
                if let Some(pty) = payload_ty {
                    let p_flats = flat_types_of(pty);
                    let p_expr = match ownership {
                        StoreOwnership::BorrowWithCleanup if is_copy_valtype(pty) => "*__wtime_p",
                        _ => "__wtime_p",
                    };
                    let lowered = emit_lower_flat(
                        out,
                        p_expr,
                        pty,
                        current_mod,
                        reg,
                        rt,
                        ownership,
                        tmp_id,
                        &arm_indent,
                    )?;
                    for (i, dst_ft) in joined.iter().enumerate() {
                        if let Some(expr) = lowered.get(i) {
                            slots.push(coerce_to_joined(expr, p_flats[i], *dst_ft));
                        } else {
                            slots.push(dst_ft.zero_lit().to_owned());
                        }
                    }
                } else {
                    writeln!(out, "{arm_indent}let _ = __wtime_p;").unwrap();
                    for dst_ft in &joined {
                        slots.push(dst_ft.zero_lit().to_owned());
                    }
                }
                if slots.is_empty() {
                    writeln!(out, "{arm_indent}{disc}i32").unwrap();
                } else {
                    writeln!(out, "{arm_indent}({disc}i32, {})", slots.join(", ")).unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(out, "{indent}}};").unwrap();
            Ok(out_vars)
        }
        ValType::Variant(cases) => {
            let joined = join_variant_payload_flats(cases.iter().map(|c| c.ty.as_ref()));
            let out_vars: Vec<String> = (0..=joined.len())
                .map(|i| format!("__wtime_var_{}_{i}", *tmp_id))
                .collect();
            *tmp_id += 1;
            let tuple_lhs = if out_vars.len() == 1 {
                out_vars[0].clone()
            } else {
                format!("({})", out_vars.join(", "))
            };
            let ty_path = guest_rust_type_for_val(vt, current_mod, reg);
            let match_expr = match ownership {
                StoreOwnership::BorrowWithCleanup => format!("&({val_expr})"),
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                    val_expr.to_owned()
                }
            };
            writeln!(out, "{indent}let {tuple_lhs} = match {match_expr} {{").unwrap();
            for (disc, case) in cases.iter().enumerate() {
                let cname = to_upper_camel_ident(&case.name);
                let pat = if case.ty.is_some() {
                    format!("{ty_path}::{cname}(__wtime_p)")
                } else {
                    format!("{ty_path}::{cname}")
                };
                writeln!(out, "{indent}    {pat} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                let mut slots = Vec::with_capacity(joined.len());
                if let Some(pty) = &case.ty {
                    let p_flats = flat_types_of(pty);
                    let p_expr = match ownership {
                        StoreOwnership::BorrowWithCleanup if is_copy_valtype(pty) => "*__wtime_p",
                        _ => "__wtime_p",
                    };
                    let lowered = emit_lower_flat(
                        out,
                        p_expr,
                        pty,
                        current_mod,
                        reg,
                        rt,
                        ownership,
                        tmp_id,
                        &arm_indent,
                    )?;
                    for (i, dst_ft) in joined.iter().enumerate() {
                        if let Some(expr) = lowered.get(i) {
                            slots.push(coerce_to_joined(expr, p_flats[i], *dst_ft));
                        } else {
                            slots.push(dst_ft.zero_lit().to_owned());
                        }
                    }
                } else {
                    for dst_ft in &joined {
                        slots.push(dst_ft.zero_lit().to_owned());
                    }
                }
                if slots.is_empty() {
                    writeln!(out, "{arm_indent}{disc}i32").unwrap();
                } else {
                    writeln!(out, "{arm_indent}({disc}i32, {})", slots.join(", ")).unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(out, "{indent}}};").unwrap();
            Ok(out_vars)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_lower_list_pair(
    out: &mut String,
    val_expr: &str,
    inner: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    rt: &str,
    ownership: StoreOwnership,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<(String, String), BindgenError> {
    let p = format!("__wtime_lp_{}", *tmp_id);
    let l = format!("__wtime_ll_{}", *tmp_id);
    *tmp_id += 1;

    if *inner == ValType::U8 {
        match ownership {
            StoreOwnership::BorrowWithCleanup => {
                let bv = format!("__wtime_bv_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {bv} = {val_expr};").unwrap();
                writeln!(
                    out,
                    "{indent}let ({l}, _) = {rt}::checked_list_byte_len({bv}.len(), 1, 1);"
                )
                .unwrap();
                writeln!(out, "{indent}let {p} = {bv}.as_ptr() as usize as i32;").unwrap();
            }
            StoreOwnership::ConsumeWithCleanup => {
                writeln!(
                    out,
                    "{indent}let ({p}, {l}) = {rt}::leak_bytes({val_expr});"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}__wtime_cleanup.push(({p} as u32 as usize as *mut u8, {l} as u32 as usize, 1));"
                )
                .unwrap();
            }
            StoreOwnership::TransferLeak => {
                writeln!(
                    out,
                    "{indent}let ({p}, {l}) = {rt}::leak_bytes({val_expr});"
                )
                .unwrap();
            }
        }
        return Ok((p, l));
    }

    let elem_size = canon::byte_size(inner)? as usize;
    let elem_align = (canon::alignment(inner) as usize).max(1);
    let vec_var = format!("__wtime_vec_{}", *tmp_id);
    let total_var = format!("__wtime_total_{}", *tmp_id);
    let buf_var = format!("__wtime_buf_{}", *tmp_id);
    *tmp_id += 1;
    writeln!(out, "{indent}let {vec_var} = {val_expr};").unwrap();
    writeln!(
        out,
        "{indent}let ({l}, {total_var}) = {rt}::checked_list_byte_len({vec_var}.len(), {elem_size}, {elem_align});"
    )
    .unwrap();
    writeln!(out, "{indent}let {p} = if {vec_var}.is_empty() {{").unwrap();
    writeln!(out, "{indent}    {elem_align}i32").unwrap();
    writeln!(out, "{indent}}} else {{").unwrap();
    let inner_indent = format!("{indent}    ");
    writeln!(
        out,
        "{inner_indent}// SAFETY: `{total_var}` and `{elem_align}` were validated by `checked_list_byte_len`."
    )
    .unwrap();
    writeln!(
        out,
        "{inner_indent}let {buf_var} = unsafe {{ {rt}::alloc_bytes({total_var}, {elem_align}) }};"
    )
    .unwrap();
    if matches!(
        ownership,
        StoreOwnership::BorrowWithCleanup | StoreOwnership::ConsumeWithCleanup
    ) {
        writeln!(
            out,
            "{inner_indent}__wtime_cleanup.push(({buf_var}, {total_var}, {elem_align}));"
        )
        .unwrap();
    }
    let iter_expr = match ownership {
        StoreOwnership::BorrowWithCleanup => format!("{vec_var}.iter().enumerate()"),
        StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
            format!("{vec_var}.into_iter().enumerate()")
        }
    };
    let elem_var = format!("__wtime_el_{}", *tmp_id);
    let idx_var = format!("__wtime_idx_{}", *tmp_id);
    let off_var = format!("__wtime_off_{}", *tmp_id);
    *tmp_id += 1;
    writeln!(
        out,
        "{inner_indent}for ({idx_var}, {elem_var}) in {iter_expr} {{"
    )
    .unwrap();
    let loop_indent = format!("{inner_indent}    ");
    writeln!(
        out,
        "{loop_indent}let {off_var} = match {idx_var}.checked_mul({elem_size}) {{ ::core::option::Option::Some(v) if v <= {total_var} => v, _ => ::core::panic!(\"Canonical ABI list offset overflow\") }};"
    )
    .unwrap();
    let elem_val = match ownership {
        StoreOwnership::BorrowWithCleanup if is_copy_valtype(inner) => format!("*{elem_var}"),
        _ => elem_var,
    };
    emit_store_mem(
        out,
        &format!("unsafe {{ {buf_var}.add({off_var}) }}"),
        &elem_val,
        inner,
        current_mod,
        reg,
        rt,
        ownership,
        tmp_id,
        &loop_indent,
    )?;
    writeln!(out, "{inner_indent}}}").unwrap();
    writeln!(out, "{inner_indent}{buf_var} as usize as i32").unwrap();
    writeln!(out, "{indent}}};").unwrap();
    Ok((p, l))
}

/// Stores a Rust value `val_expr` into Canonical ABI linear memory at `ptr_expr`.
#[allow(clippy::too_many_arguments)]
fn emit_store_mem(
    out: &mut String,
    ptr_expr: &str,
    val_expr: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    rt: &str,
    ownership: StoreOwnership,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<(), BindgenError> {
    let base = format!("__wtime_dst_{}", *tmp_id);
    *tmp_id += 1;
    writeln!(out, "{indent}let {base}: *mut u8 = {ptr_expr};").unwrap();

    match vt {
        ValType::Bool => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u8({base}, u8::from({val_expr})) }};"
            )
            .unwrap();
        }
        ValType::S8 | ValType::U8 => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u8({base}, ({val_expr}) as u8) }};"
            )
            .unwrap();
        }
        ValType::S16 | ValType::U16 => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u16({base}, ({val_expr}) as u16) }};"
            )
            .unwrap();
        }
        ValType::S32 | ValType::U32 => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, ({val_expr}) as u32) }};"
            )
            .unwrap();
        }
        ValType::S64 | ValType::U64 => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u64({base}, ({val_expr}) as u64) }};"
            )
            .unwrap();
        }
        ValType::F32 => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, f32::to_bits({val_expr})) }};"
            )
            .unwrap();
        }
        ValType::F64 => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u64({base}, f64::to_bits({val_expr})) }};"
            )
            .unwrap();
        }
        ValType::Char => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, ({val_expr}) as u32) }};"
            )
            .unwrap();
        }
        ValType::Own(id) => {
            let raw = if reg.resources.contains_key(id) {
                format!("({val_expr}).into_handle()")
            } else {
                val_expr.to_owned()
            };
            writeln!(out, "{indent}unsafe {{ {rt}::write_u32({base}, {raw}) }};").unwrap();
        }
        ValType::Borrow(id) => {
            let raw = if reg.resources.contains_key(id) {
                format!("({val_expr}).handle()")
            } else {
                val_expr.to_owned()
            };
            writeln!(out, "{indent}unsafe {{ {rt}::write_u32({base}, {raw}) }};").unwrap();
        }
        ValType::Future(_) | ValType::Stream(_) | ValType::ErrorContext => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, ({val_expr}).raw()) }};"
            )
            .unwrap();
        }
        ValType::Enum(cases) => match canon::discriminant_size(cases.len()) {
            1 => writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u8({base}, ({val_expr}) as u32 as u8) }};"
            )
            .unwrap(),
            2 => writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u16({base}, ({val_expr}) as u32 as u16) }};"
            )
            .unwrap(),
            _ => writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, ({val_expr}) as u32) }};"
            )
            .unwrap(),
        },
        ValType::Flags(labels) => match canon::flags_byte_size(labels.len()) {
            0 => {}
            1 => writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u8({base}, ({val_expr}).bits() as u8) }};"
            )
            .unwrap(),
            2 => writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u16({base}, ({val_expr}).bits() as u16) }};"
            )
            .unwrap(),
            4 => writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, ({val_expr}).bits() as u32) }};"
            )
            .unwrap(),
            _ => {
                let nwords = canon::flags_u32_count(labels.len());
                let v = format!("__wtime_flm_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {v} = ({val_expr}).bits();").unwrap();
                if nwords == 2 {
                    writeln!(
                        out,
                        "{indent}unsafe {{ {rt}::write_u32({base}, {v} as u32); {rt}::write_u32({base}.add(4), ({v} >> 32) as u32); }}"
                    )
                    .unwrap();
                } else {
                    let mut writes = String::new();
                    for w in 0..nwords {
                        if w == 0 {
                            write!(writes, "{rt}::write_u32({base}, {v}[0]); ").unwrap();
                        } else {
                            write!(writes, "{rt}::write_u32({base}.add({}), {v}[{w}]); ", w * 4)
                                .unwrap();
                        }
                    }
                    writeln!(out, "{indent}unsafe {{ {writes}}}").unwrap();
                }
            }
        },
        ValType::String => {
            let (p, l) = match ownership {
                StoreOwnership::BorrowWithCleanup => {
                    let sv = format!("__wtime_msv_{}", *tmp_id);
                    let lv = format!("__wtime_msl_{}", *tmp_id);
                    *tmp_id += 1;
                    writeln!(out, "{indent}let {sv} = {val_expr};").unwrap();
                    writeln!(
                        out,
                        "{indent}let ({lv}, _) = {rt}::checked_list_byte_len({sv}.len(), 1, 1);"
                    )
                    .unwrap();
                    (
                        format!("{sv}.as_ptr() as usize as u32"),
                        format!("{lv} as u32"),
                    )
                }
                StoreOwnership::ConsumeWithCleanup => {
                    let pv = format!("__wtime_msp_{}", *tmp_id);
                    let lv = format!("__wtime_msl_{}", *tmp_id);
                    *tmp_id += 1;
                    writeln!(
                        out,
                        "{indent}let ({pv}, {lv}) = {rt}::leak_string({val_expr});"
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{indent}__wtime_cleanup.push(({pv} as u32 as usize as *mut u8, {lv} as u32 as usize, 1));"
                    )
                    .unwrap();
                    (format!("{pv} as u32"), format!("{lv} as u32"))
                }
                StoreOwnership::TransferLeak => {
                    let pv = format!("__wtime_msp_{}", *tmp_id);
                    let lv = format!("__wtime_msl_{}", *tmp_id);
                    *tmp_id += 1;
                    writeln!(
                        out,
                        "{indent}let ({pv}, {lv}) = {rt}::leak_string({val_expr});"
                    )
                    .unwrap();
                    (format!("{pv} as u32"), format!("{lv} as u32"))
                }
            };
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, {p}); {rt}::write_u32({base}.add(4), {l}); }}"
            )
            .unwrap();
        }
        ValType::List(inner) => {
            let (p, l) = emit_lower_list_pair(
                out,
                val_expr,
                inner,
                current_mod,
                reg,
                rt,
                ownership,
                tmp_id,
                indent,
            )?;
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::write_u32({base}, {p} as u32); {rt}::write_u32({base}.add(4), {l} as u32); }}"
            )
            .unwrap();
        }
        ValType::Record(fields) => {
            let (offsets, _, _) = canon::elem_offsets(fields.iter().map(|(_, t)| t))?;
            let rvar = format!("__wtime_mrec_{}", *tmp_id);
            *tmp_id += 1;
            let bind_prefix = match ownership {
                StoreOwnership::BorrowWithCleanup => "&",
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => "",
            };
            writeln!(out, "{indent}let {rvar} = {bind_prefix}({val_expr});").unwrap();
            for ((fname, fty), off) in fields.iter().zip(offsets) {
                let field_rust = to_snake_ident(fname);
                let field_expr = match ownership {
                    StoreOwnership::BorrowWithCleanup if is_copy_valtype(fty) => {
                        format!("{rvar}.{field_rust}")
                    }
                    StoreOwnership::BorrowWithCleanup => format!("(&{rvar}.{field_rust})"),
                    StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                        format!("{rvar}.{field_rust}")
                    }
                };
                emit_store_mem(
                    out,
                    &format!("unsafe {{ {base}.add({off}) }}"),
                    &field_expr,
                    fty,
                    current_mod,
                    reg,
                    rt,
                    ownership,
                    tmp_id,
                    indent,
                )?;
            }
        }
        ValType::Tuple(elems) => {
            let (offsets, _, _) = canon::elem_offsets(elems.iter())?;
            let tvar = format!("__wtime_mtup_{}", *tmp_id);
            *tmp_id += 1;
            let bind_prefix = match ownership {
                StoreOwnership::BorrowWithCleanup => "&",
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => "",
            };
            writeln!(out, "{indent}let {tvar} = {bind_prefix}({val_expr});").unwrap();
            for ((i, ety), off) in elems.iter().enumerate().zip(offsets) {
                let elem_expr = match ownership {
                    StoreOwnership::BorrowWithCleanup if is_copy_valtype(ety) => {
                        format!("{tvar}.{i}")
                    }
                    StoreOwnership::BorrowWithCleanup => format!("(&{tvar}.{i})"),
                    StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                        format!("{tvar}.{i}")
                    }
                };
                emit_store_mem(
                    out,
                    &format!("unsafe {{ {base}.add({off}) }}"),
                    &elem_expr,
                    ety,
                    current_mod,
                    reg,
                    rt,
                    ownership,
                    tmp_id,
                    indent,
                )?;
            }
        }
        ValType::Option(inner) => {
            let payload_off = canon::variant_payload_offset(2, [None, Some(inner.as_ref())])?;
            let match_expr = match ownership {
                StoreOwnership::BorrowWithCleanup => format!("&({val_expr})"),
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                    val_expr.to_owned()
                }
            };
            writeln!(out, "{indent}match {match_expr} {{").unwrap();
            writeln!(
                out,
                "{indent}    ::core::option::Option::None => unsafe {{ {rt}::write_u8({base}, 0) }},"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}    ::core::option::Option::Some(__wtime_p) => {{"
            )
            .unwrap();
            let arm_indent = format!("{indent}        ");
            writeln!(out, "{arm_indent}unsafe {{ {rt}::write_u8({base}, 1) }};").unwrap();
            let p_expr = match ownership {
                StoreOwnership::BorrowWithCleanup if is_copy_valtype(inner) => "*__wtime_p",
                _ => "__wtime_p",
            };
            emit_store_mem(
                out,
                &format!("unsafe {{ {base}.add({payload_off}) }}"),
                p_expr,
                inner,
                current_mod,
                reg,
                rt,
                ownership,
                tmp_id,
                &arm_indent,
            )?;
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
        }
        ValType::Result { ok, err } => {
            let payload_off = canon::variant_payload_offset(2, [ok.as_deref(), err.as_deref()])?;
            let match_expr = match ownership {
                StoreOwnership::BorrowWithCleanup => format!("&({val_expr})"),
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                    val_expr.to_owned()
                }
            };
            writeln!(out, "{indent}match {match_expr} {{").unwrap();
            for (disc, pat, pty) in [
                (0u8, "::core::result::Result::Ok(__wtime_p)", ok.as_deref()),
                (
                    1u8,
                    "::core::result::Result::Err(__wtime_p)",
                    err.as_deref(),
                ),
            ] {
                writeln!(out, "{indent}    {pat} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                writeln!(
                    out,
                    "{arm_indent}unsafe {{ {rt}::write_u8({base}, {disc}) }};"
                )
                .unwrap();
                if let Some(t) = pty {
                    let p_expr = match ownership {
                        StoreOwnership::BorrowWithCleanup if is_copy_valtype(t) => "*__wtime_p",
                        _ => "__wtime_p",
                    };
                    emit_store_mem(
                        out,
                        &format!("unsafe {{ {base}.add({payload_off}) }}"),
                        p_expr,
                        t,
                        current_mod,
                        reg,
                        rt,
                        ownership,
                        tmp_id,
                        &arm_indent,
                    )?;
                } else {
                    writeln!(out, "{arm_indent}let _ = __wtime_p;").unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(out, "{indent}}}").unwrap();
        }
        ValType::Variant(cases) => {
            let disc_size = canon::discriminant_size(cases.len());
            let payload_off =
                canon::variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))?;
            let ty_path = guest_rust_type_for_val(vt, current_mod, reg);
            let match_expr = match ownership {
                StoreOwnership::BorrowWithCleanup => format!("&({val_expr})"),
                StoreOwnership::ConsumeWithCleanup | StoreOwnership::TransferLeak => {
                    val_expr.to_owned()
                }
            };
            writeln!(out, "{indent}match {match_expr} {{").unwrap();
            for (disc, case) in cases.iter().enumerate() {
                let cname = to_upper_camel_ident(&case.name);
                let pat = if case.ty.is_some() {
                    format!("{ty_path}::{cname}(__wtime_p)")
                } else {
                    format!("{ty_path}::{cname}")
                };
                writeln!(out, "{indent}    {pat} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                match disc_size {
                    1 => writeln!(
                        out,
                        "{arm_indent}unsafe {{ {rt}::write_u8({base}, {disc}u8) }};"
                    )
                    .unwrap(),
                    2 => writeln!(
                        out,
                        "{arm_indent}unsafe {{ {rt}::write_u16({base}, {disc}u16) }};"
                    )
                    .unwrap(),
                    _ => writeln!(
                        out,
                        "{arm_indent}unsafe {{ {rt}::write_u32({base}, {disc}u32) }};"
                    )
                    .unwrap(),
                }
                if let Some(t) = &case.ty {
                    let p_expr = match ownership {
                        StoreOwnership::BorrowWithCleanup if is_copy_valtype(t) => "*__wtime_p",
                        _ => "__wtime_p",
                    };
                    emit_store_mem(
                        out,
                        &format!("unsafe {{ {base}.add({payload_off}) }}"),
                        p_expr,
                        t,
                        current_mod,
                        reg,
                        rt,
                        ownership,
                        tmp_id,
                        &arm_indent,
                    )?;
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(out, "{indent}}}").unwrap();
        }
    }
    Ok(())
}

/// Lifts a Rust value of type `vt` from flat core values `flat_exprs`.
#[allow(clippy::too_many_arguments)]
fn emit_lift_flat(
    out: &mut String,
    flat_exprs: &[String],
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    rt: &str,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<String, BindgenError> {
    match vt {
        ValType::Bool => Ok(format!("({}) != 0", flat_exprs[0])),
        ValType::S8 => Ok(format!("({}) as i8", flat_exprs[0])),
        ValType::U8 => Ok(format!("({}) as u8", flat_exprs[0])),
        ValType::S16 => Ok(format!("({}) as i16", flat_exprs[0])),
        ValType::U16 => Ok(format!("({}) as u16", flat_exprs[0])),
        ValType::S32 => Ok(flat_exprs[0].clone()),
        ValType::U32 => Ok(format!("({}) as u32", flat_exprs[0])),
        ValType::S64 => Ok(flat_exprs[0].clone()),
        ValType::U64 => Ok(format!("({}) as u64", flat_exprs[0])),
        ValType::F32 | ValType::F64 => Ok(flat_exprs[0].clone()),
        ValType::Char => Ok(format!("{rt}::char_from_i32({})", flat_exprs[0])),
        ValType::Own(id) => {
            if reg.resources.contains_key(id) {
                let ty = guest_rust_type_for_val(vt, current_mod, reg);
                Ok(format!(
                    "unsafe {{ {ty}::from_handle(({}) as u32) }}",
                    flat_exprs[0]
                ))
            } else {
                Ok(format!("({}) as u32", flat_exprs[0]))
            }
        }
        ValType::Borrow(id) => {
            if let Some(ty) = guest_borrow_path_no_lifetime(*id, current_mod, reg) {
                Ok(format!(
                    "unsafe {{ {ty}::from_handle(({}) as u32) }}",
                    flat_exprs[0]
                ))
            } else {
                Ok(format!("({}) as u32", flat_exprs[0]))
            }
        }
        ValType::Future(_) | ValType::Stream(_) | ValType::ErrorContext => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            Ok(format!("<{ty}>::new(({}) as u32)", flat_exprs[0]))
        }
        ValType::Enum(cases) => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let mut body = format!("match ({}) as u32 {{ ", flat_exprs[0]);
            for (idx, cname) in cases.iter().enumerate() {
                let rname = to_upper_camel_ident(cname);
                write!(body, "{idx} => {ty}::{rname}, ").unwrap();
            }
            write!(
                body,
                "_ => ::core::panic!(\"invalid enum discriminant\") }}"
            )
            .unwrap();
            Ok(body)
        }
        ValType::Flags(labels) => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let nwords = canon::flags_u32_count(labels.len());
            if nwords == 0 {
                Ok(format!("{ty}::empty()"))
            } else if nwords == 1 {
                Ok(format!("{ty}(({}) as u32)", flat_exprs[0]))
            } else if nwords == 2 {
                Ok(format!(
                    "{ty}(u64::from(({}) as u32) | (u64::from(({}) as u32) << 32))",
                    flat_exprs[0], flat_exprs[1]
                ))
            } else {
                let words: Vec<String> = (0..nwords)
                    .map(|w| format!("({}) as u32", flat_exprs[w]))
                    .collect();
                Ok(format!("{ty}([{}])", words.join(", ")))
            }
        }
        ValType::String => Ok(format!(
            "unsafe {{ {rt}::lift_string({}, {}) }}",
            flat_exprs[0], flat_exprs[1]
        )),
        ValType::List(inner) => emit_lift_list_pair(
            out,
            &flat_exprs[0],
            &flat_exprs[1],
            inner,
            current_mod,
            reg,
            rt,
            tmp_id,
            indent,
        ),
        ValType::Record(fields) => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let mut cursor = 0usize;
            let mut inits = Vec::with_capacity(fields.len());
            for (fname, fty) in fields {
                let n = flat_types_of(fty).len();
                let lifted = emit_lift_flat(
                    out,
                    &flat_exprs[cursor..cursor + n],
                    fty,
                    current_mod,
                    reg,
                    rt,
                    tmp_id,
                    indent,
                )?;
                cursor += n;
                let var = format!("__wtime_rf_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {var} = {lifted};").unwrap();
                inits.push(format!("{}: {var}", to_snake_ident(fname)));
            }
            Ok(format!("{ty} {{ {} }}", inits.join(", ")))
        }
        ValType::Tuple(elems) => {
            let mut cursor = 0usize;
            let mut vars = Vec::with_capacity(elems.len());
            for ety in elems {
                let n = flat_types_of(ety).len();
                let lifted = emit_lift_flat(
                    out,
                    &flat_exprs[cursor..cursor + n],
                    ety,
                    current_mod,
                    reg,
                    rt,
                    tmp_id,
                    indent,
                )?;
                cursor += n;
                let var = format!("__wtime_tf_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {var} = {lifted};").unwrap();
                vars.push(var);
            }
            if vars.len() == 1 {
                Ok(format!("({},)", vars[0]))
            } else {
                Ok(format!("({})", vars.join(", ")))
            }
        }
        ValType::Option(inner) => {
            let var = format!("__wtime_lopt_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {var} = match ({}) as u32 {{",
                flat_exprs[0]
            )
            .unwrap();
            writeln!(out, "{indent}    0 => ::core::option::Option::None,").unwrap();
            writeln!(out, "{indent}    1 => {{").unwrap();
            let arm_indent = format!("{indent}        ");
            let lifted = emit_lift_flat(
                out,
                &flat_exprs[1..],
                inner,
                current_mod,
                reg,
                rt,
                tmp_id,
                &arm_indent,
            )?;
            writeln!(out, "{arm_indent}::core::option::Option::Some({lifted})").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(
                out,
                "{indent}    _ => ::core::panic!(\"invalid option discriminant\"),"
            )
            .unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(var)
        }
        ValType::Result { ok, err } => {
            let joined = join_variant_payload_flats([ok.as_deref(), err.as_deref()]);
            let var = format!("__wtime_lres_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {var} = match ({}) as u32 {{",
                flat_exprs[0]
            )
            .unwrap();
            for (disc, ctor, pty) in [
                (0u32, "::core::result::Result::Ok", ok.as_deref()),
                (1u32, "::core::result::Result::Err", err.as_deref()),
            ] {
                writeln!(out, "{indent}    {disc} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                if let Some(t) = pty {
                    let p_flats = flat_types_of(t);
                    let coerced: Vec<String> = p_flats
                        .iter()
                        .enumerate()
                        .map(|(i, dst)| coerce_from_joined(&flat_exprs[1 + i], joined[i], *dst))
                        .collect();
                    let lifted = emit_lift_flat(
                        out,
                        &coerced,
                        t,
                        current_mod,
                        reg,
                        rt,
                        tmp_id,
                        &arm_indent,
                    )?;
                    writeln!(out, "{arm_indent}{ctor}({lifted})").unwrap();
                } else {
                    writeln!(out, "{arm_indent}{ctor}(())").unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(
                out,
                "{indent}    _ => ::core::panic!(\"invalid result discriminant\"),"
            )
            .unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(var)
        }
        ValType::Variant(cases) => {
            let joined = join_variant_payload_flats(cases.iter().map(|c| c.ty.as_ref()));
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let var = format!("__wtime_lvar_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {var} = match ({}) as u32 {{",
                flat_exprs[0]
            )
            .unwrap();
            for (disc, case) in cases.iter().enumerate() {
                let cname = to_upper_camel_ident(&case.name);
                writeln!(out, "{indent}    {disc} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                if let Some(t) = &case.ty {
                    let p_flats = flat_types_of(t);
                    let coerced: Vec<String> = p_flats
                        .iter()
                        .enumerate()
                        .map(|(i, dst)| coerce_from_joined(&flat_exprs[1 + i], joined[i], *dst))
                        .collect();
                    let lifted = emit_lift_flat(
                        out,
                        &coerced,
                        t,
                        current_mod,
                        reg,
                        rt,
                        tmp_id,
                        &arm_indent,
                    )?;
                    writeln!(out, "{arm_indent}{ty}::{cname}({lifted})").unwrap();
                } else {
                    writeln!(out, "{arm_indent}{ty}::{cname}").unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(
                out,
                "{indent}    _ => ::core::panic!(\"invalid variant discriminant\"),"
            )
            .unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(var)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_lift_list_pair(
    out: &mut String,
    ptr_expr: &str,
    len_expr: &str,
    inner: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    rt: &str,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<String, BindgenError> {
    if *inner == ValType::U8 {
        return Ok(format!(
            "unsafe {{ {rt}::lift_bytes({ptr_expr}, {len_expr}) }}"
        ));
    }
    let elem_size = canon::byte_size(inner)? as usize;
    let elem_align = (canon::alignment(inner) as usize).max(1);
    let out_var = format!("__wtime_list_{}", *tmp_id);
    let len_var = format!("__wtime_len_{}", *tmp_id);
    let total_var = format!("__wtime_ltot_{}", *tmp_id);
    let ptr_var = format!("__wtime_ptr_{}", *tmp_id);
    let idx_var = format!("__wtime_i_{}", *tmp_id);
    let off_var = format!("__wtime_loff_{}", *tmp_id);
    *tmp_id += 1;
    writeln!(out, "{indent}let {len_var} = ({len_expr}) as u32 as usize;").unwrap();
    writeln!(
        out,
        "{indent}let (_, {total_var}) = {rt}::checked_list_byte_len({len_var}, {elem_size}, {elem_align});"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}let {ptr_var} = ({ptr_expr}) as u32 as usize as *const u8;"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}let mut {out_var} = ::std::vec::Vec::with_capacity({len_var});"
    )
    .unwrap();
    writeln!(out, "{indent}for {idx_var} in 0..{len_var} {{").unwrap();
    let loop_indent = format!("{indent}    ");
    writeln!(
        out,
        "{loop_indent}let {off_var} = match {idx_var}.checked_mul({elem_size}) {{ ::core::option::Option::Some(v) if v <= {total_var} => v, _ => ::core::panic!(\"Canonical ABI list offset overflow\") }};"
    )
    .unwrap();
    let lifted = emit_lift_mem(
        out,
        &format!("unsafe {{ {ptr_var}.add({off_var}) }}"),
        inner,
        current_mod,
        reg,
        rt,
        tmp_id,
        &loop_indent,
    )?;
    writeln!(out, "{loop_indent}{out_var}.push({lifted});").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}unsafe {{ {rt}::dealloc_bytes({ptr_var} as *mut u8, {total_var}, {elem_align}) }};"
    )
    .unwrap();
    Ok(out_var)
}

/// Lifts a Rust value of type `vt` from Canonical ABI linear memory at `ptr_expr`.
#[allow(clippy::too_many_arguments)]
fn emit_lift_mem(
    out: &mut String,
    ptr_expr: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    rt: &str,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<String, BindgenError> {
    let base = format!("__wtime_src_{}", *tmp_id);
    *tmp_id += 1;
    writeln!(out, "{indent}let {base}: *const u8 = {ptr_expr};").unwrap();

    match vt {
        ValType::Bool => Ok(format!("unsafe {{ {rt}::read_u8({base}) }} != 0")),
        ValType::S8 => Ok(format!("unsafe {{ {rt}::read_u8({base}) }} as i8")),
        ValType::U8 => Ok(format!("unsafe {{ {rt}::read_u8({base}) }}")),
        ValType::S16 => Ok(format!("unsafe {{ {rt}::read_u16({base}) }} as i16")),
        ValType::U16 => Ok(format!("unsafe {{ {rt}::read_u16({base}) }}")),
        ValType::S32 => Ok(format!("unsafe {{ {rt}::read_u32({base}) }} as i32")),
        ValType::U32 => Ok(format!("unsafe {{ {rt}::read_u32({base}) }}")),
        ValType::S64 => Ok(format!("unsafe {{ {rt}::read_u64({base}) }} as i64")),
        ValType::U64 => Ok(format!("unsafe {{ {rt}::read_u64({base}) }}")),
        ValType::F32 => Ok(format!(
            "f32::from_bits(unsafe {{ {rt}::read_u32({base}) }})"
        )),
        ValType::F64 => Ok(format!(
            "f64::from_bits(unsafe {{ {rt}::read_u64({base}) }})"
        )),
        ValType::Char => Ok(format!(
            "{rt}::char_from_i32(unsafe {{ {rt}::read_u32({base}) }} as i32)"
        )),
        ValType::Own(id) => {
            if reg.resources.contains_key(id) {
                let ty = guest_rust_type_for_val(vt, current_mod, reg);
                Ok(format!(
                    "unsafe {{ {ty}::from_handle({rt}::read_u32({base})) }}"
                ))
            } else {
                Ok(format!("unsafe {{ {rt}::read_u32({base}) }}"))
            }
        }
        ValType::Borrow(id) => {
            if let Some(ty) = guest_borrow_path_no_lifetime(*id, current_mod, reg) {
                Ok(format!(
                    "unsafe {{ {ty}::from_handle({rt}::read_u32({base})) }}"
                ))
            } else {
                Ok(format!("unsafe {{ {rt}::read_u32({base}) }}"))
            }
        }
        ValType::Future(_) | ValType::Stream(_) | ValType::ErrorContext => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            Ok(format!("<{ty}>::new(unsafe {{ {rt}::read_u32({base}) }})"))
        }
        ValType::Enum(cases) => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let disc_expr = match canon::discriminant_size(cases.len()) {
                1 => format!("u32::from(unsafe {{ {rt}::read_u8({base}) }})"),
                2 => format!("u32::from(unsafe {{ {rt}::read_u16({base}) }})"),
                _ => format!("unsafe {{ {rt}::read_u32({base}) }}"),
            };
            let mut body = format!("match {disc_expr} {{ ");
            for (idx, cname) in cases.iter().enumerate() {
                let rname = to_upper_camel_ident(cname);
                write!(body, "{idx} => {ty}::{rname}, ").unwrap();
            }
            write!(
                body,
                "_ => ::core::panic!(\"invalid enum discriminant\") }}"
            )
            .unwrap();
            Ok(body)
        }
        ValType::Flags(labels) => {
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            match canon::flags_byte_size(labels.len()) {
                0 => Ok(format!("{ty}::empty()")),
                1 => Ok(format!(
                    "{ty}(u32::from(unsafe {{ {rt}::read_u8({base}) }}))"
                )),
                2 => Ok(format!(
                    "{ty}(u32::from(unsafe {{ {rt}::read_u16({base}) }}))"
                )),
                4 => Ok(format!("{ty}(unsafe {{ {rt}::read_u32({base}) }})")),
                _ => {
                    let nwords = canon::flags_u32_count(labels.len());
                    if nwords == 2 {
                        Ok(format!(
                            "{ty}(u64::from(unsafe {{ {rt}::read_u32({base}) }}) | (u64::from(unsafe {{ {rt}::read_u32({base}.add(4)) }}) << 32))"
                        ))
                    } else {
                        let words: Vec<String> = (0..nwords)
                            .map(|w| {
                                if w == 0 {
                                    format!("unsafe {{ {rt}::read_u32({base}) }}")
                                } else {
                                    format!("unsafe {{ {rt}::read_u32({base}.add({})) }}", w * 4)
                                }
                            })
                            .collect();
                        Ok(format!("{ty}([{}])", words.join(", ")))
                    }
                }
            }
        }
        ValType::String => Ok(format!(
            "unsafe {{ {rt}::lift_string({rt}::read_u32({base}) as i32, {rt}::read_u32({base}.add(4)) as i32) }}"
        )),
        ValType::List(inner) => {
            let p_var = format!("__wtime_mlp_{}", *tmp_id);
            let l_var = format!("__wtime_mll_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {p_var} = unsafe {{ {rt}::read_u32({base}) }} as i32;"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}let {l_var} = unsafe {{ {rt}::read_u32({base}.add(4)) }} as i32;"
            )
            .unwrap();
            emit_lift_list_pair(
                out,
                &p_var,
                &l_var,
                inner,
                current_mod,
                reg,
                rt,
                tmp_id,
                indent,
            )
        }
        ValType::Record(fields) => {
            let (offsets, _, _) = canon::elem_offsets(fields.iter().map(|(_, t)| t))?;
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let mut inits = Vec::with_capacity(fields.len());
            for ((fname, fty), off) in fields.iter().zip(offsets) {
                let lifted = emit_lift_mem(
                    out,
                    &format!("unsafe {{ {base}.add({off}) }}"),
                    fty,
                    current_mod,
                    reg,
                    rt,
                    tmp_id,
                    indent,
                )?;
                let var = format!("__wtime_mrf_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {var} = {lifted};").unwrap();
                inits.push(format!("{}: {var}", to_snake_ident(fname)));
            }
            Ok(format!("{ty} {{ {} }}", inits.join(", ")))
        }
        ValType::Tuple(elems) => {
            let (offsets, _, _) = canon::elem_offsets(elems.iter())?;
            let mut vars = Vec::with_capacity(elems.len());
            for (ety, off) in elems.iter().zip(offsets) {
                let lifted = emit_lift_mem(
                    out,
                    &format!("unsafe {{ {base}.add({off}) }}"),
                    ety,
                    current_mod,
                    reg,
                    rt,
                    tmp_id,
                    indent,
                )?;
                let var = format!("__wtime_mtf_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}let {var} = {lifted};").unwrap();
                vars.push(var);
            }
            if vars.len() == 1 {
                Ok(format!("({},)", vars[0]))
            } else {
                Ok(format!("({})", vars.join(", ")))
            }
        }
        ValType::Option(inner) => {
            let payload_off = canon::variant_payload_offset(2, [None, Some(inner.as_ref())])?;
            let var = format!("__wtime_mlopt_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {var} = match unsafe {{ {rt}::read_u8({base}) }} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    0 => ::core::option::Option::None,").unwrap();
            writeln!(out, "{indent}    1 => {{").unwrap();
            let arm_indent = format!("{indent}        ");
            let lifted = emit_lift_mem(
                out,
                &format!("unsafe {{ {base}.add({payload_off}) }}"),
                inner,
                current_mod,
                reg,
                rt,
                tmp_id,
                &arm_indent,
            )?;
            writeln!(out, "{arm_indent}::core::option::Option::Some({lifted})").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(
                out,
                "{indent}    _ => ::core::panic!(\"invalid option discriminant\"),"
            )
            .unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(var)
        }
        ValType::Result { ok, err } => {
            let payload_off = canon::variant_payload_offset(2, [ok.as_deref(), err.as_deref()])?;
            let var = format!("__wtime_mlres_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {var} = match unsafe {{ {rt}::read_u8({base}) }} {{"
            )
            .unwrap();
            for (disc, ctor, pty) in [
                (0u8, "::core::result::Result::Ok", ok.as_deref()),
                (1u8, "::core::result::Result::Err", err.as_deref()),
            ] {
                writeln!(out, "{indent}    {disc} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                if let Some(t) = pty {
                    let lifted = emit_lift_mem(
                        out,
                        &format!("unsafe {{ {base}.add({payload_off}) }}"),
                        t,
                        current_mod,
                        reg,
                        rt,
                        tmp_id,
                        &arm_indent,
                    )?;
                    writeln!(out, "{arm_indent}{ctor}({lifted})").unwrap();
                } else {
                    writeln!(out, "{arm_indent}{ctor}(())").unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(
                out,
                "{indent}    _ => ::core::panic!(\"invalid result discriminant\"),"
            )
            .unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(var)
        }
        ValType::Variant(cases) => {
            let disc_size = canon::discriminant_size(cases.len());
            let payload_off =
                canon::variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))?;
            let ty = guest_rust_type_for_val(vt, current_mod, reg);
            let disc_expr = match disc_size {
                1 => format!("u32::from(unsafe {{ {rt}::read_u8({base}) }})"),
                2 => format!("u32::from(unsafe {{ {rt}::read_u16({base}) }})"),
                _ => format!("unsafe {{ {rt}::read_u32({base}) }}"),
            };
            let var = format!("__wtime_mlvar_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(out, "{indent}let {var} = match {disc_expr} {{").unwrap();
            for (disc, case) in cases.iter().enumerate() {
                let cname = to_upper_camel_ident(&case.name);
                writeln!(out, "{indent}    {disc} => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                if let Some(t) = &case.ty {
                    let lifted = emit_lift_mem(
                        out,
                        &format!("unsafe {{ {base}.add({payload_off}) }}"),
                        t,
                        current_mod,
                        reg,
                        rt,
                        tmp_id,
                        &arm_indent,
                    )?;
                    writeln!(out, "{arm_indent}{ty}::{cname}({lifted})").unwrap();
                } else {
                    writeln!(out, "{arm_indent}{ty}::{cname}").unwrap();
                }
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(
                out,
                "{indent}    _ => ::core::panic!(\"invalid variant discriminant\"),"
            )
            .unwrap();
            writeln!(out, "{indent}}};").unwrap();
            Ok(var)
        }
    }
}

/// Emits recursive post-return deallocation statements for a spilled return value at `ptr_expr`.
fn emit_post_return_mem(
    out: &mut String,
    ptr_expr: &str,
    vt: &ValType,
    rt: &str,
    tmp_id: &mut usize,
    indent: &str,
) -> Result<(), BindgenError> {
    if !needs_post_return(vt) {
        return Ok(());
    }
    let base = format!("__wtime_pp_{}", *tmp_id);
    *tmp_id += 1;
    writeln!(out, "{indent}let {base}: *const u8 = {ptr_expr};").unwrap();

    match vt {
        ValType::String => {
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::dealloc_bytes({rt}::read_u32({base}) as usize as *mut u8, {rt}::read_u32({base}.add(4)) as usize, 1) }};"
            )
            .unwrap();
        }
        ValType::List(inner) => {
            let elem_size = canon::byte_size(inner)? as usize;
            let elem_align = (canon::alignment(inner) as usize).max(1);
            let lp = format!("__wtime_plp_{}", *tmp_id);
            let ll = format!("__wtime_pll_{}", *tmp_id);
            let ptot = format!("__wtime_ptot_{}", *tmp_id);
            *tmp_id += 1;
            writeln!(
                out,
                "{indent}let {lp} = unsafe {{ {rt}::read_u32({base}) }} as usize as *mut u8;"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}let {ll} = unsafe {{ {rt}::read_u32({base}.add(4)) }} as usize;"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}let (_, {ptot}) = {rt}::checked_list_byte_len({ll}, {elem_size}, {elem_align});"
            )
            .unwrap();
            if needs_post_return(inner) {
                let idx = format!("__wtime_pi_{}", *tmp_id);
                let poff = format!("__wtime_poff_{}", *tmp_id);
                *tmp_id += 1;
                writeln!(out, "{indent}for {idx} in 0..{ll} {{").unwrap();
                let loop_indent = format!("{indent}    ");
                writeln!(
                    out,
                    "{loop_indent}let {poff} = match {idx}.checked_mul({elem_size}) {{ ::core::option::Option::Some(v) if v <= {ptot} => v, _ => ::core::panic!(\"Canonical ABI list offset overflow\") }};"
                )
                .unwrap();
                emit_post_return_mem(
                    out,
                    &format!("unsafe {{ {lp}.add({poff}) }}"),
                    inner,
                    rt,
                    tmp_id,
                    &loop_indent,
                )?;
                writeln!(out, "{indent}}}").unwrap();
            }
            writeln!(
                out,
                "{indent}unsafe {{ {rt}::dealloc_bytes({lp}, {ptot}, {elem_align}) }};"
            )
            .unwrap();
        }
        ValType::Record(fields) => {
            let (offsets, _, _) = canon::elem_offsets(fields.iter().map(|(_, t)| t))?;
            for ((_, fty), off) in fields.iter().zip(offsets) {
                if needs_post_return(fty) {
                    emit_post_return_mem(
                        out,
                        &format!("unsafe {{ {base}.add({off}) }}"),
                        fty,
                        rt,
                        tmp_id,
                        indent,
                    )?;
                }
            }
        }
        ValType::Tuple(elems) => {
            let (offsets, _, _) = canon::elem_offsets(elems.iter())?;
            for (ety, off) in elems.iter().zip(offsets) {
                if needs_post_return(ety) {
                    emit_post_return_mem(
                        out,
                        &format!("unsafe {{ {base}.add({off}) }}"),
                        ety,
                        rt,
                        tmp_id,
                        indent,
                    )?;
                }
            }
        }
        ValType::Option(inner) => {
            let payload_off = canon::variant_payload_offset(2, [None, Some(inner.as_ref())])?;
            writeln!(out, "{indent}if unsafe {{ {rt}::read_u8({base}) }} == 1 {{").unwrap();
            let arm_indent = format!("{indent}    ");
            emit_post_return_mem(
                out,
                &format!("unsafe {{ {base}.add({payload_off}) }}"),
                inner,
                rt,
                tmp_id,
                &arm_indent,
            )?;
            writeln!(out, "{indent}}}").unwrap();
        }
        ValType::Result { ok, err } => {
            let payload_off = canon::variant_payload_offset(2, [ok.as_deref(), err.as_deref()])?;
            writeln!(out, "{indent}match unsafe {{ {rt}::read_u8({base}) }} {{").unwrap();
            if let Some(t) = ok.as_deref()
                && needs_post_return(t)
            {
                writeln!(out, "{indent}    0 => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                emit_post_return_mem(
                    out,
                    &format!("unsafe {{ {base}.add({payload_off}) }}"),
                    t,
                    rt,
                    tmp_id,
                    &arm_indent,
                )?;
                writeln!(out, "{indent}    }}").unwrap();
            }
            if let Some(t) = err.as_deref()
                && needs_post_return(t)
            {
                writeln!(out, "{indent}    1 => {{").unwrap();
                let arm_indent = format!("{indent}        ");
                emit_post_return_mem(
                    out,
                    &format!("unsafe {{ {base}.add({payload_off}) }}"),
                    t,
                    rt,
                    tmp_id,
                    &arm_indent,
                )?;
                writeln!(out, "{indent}    }}").unwrap();
            }
            writeln!(out, "{indent}    _ => {{}}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
        }
        ValType::Variant(cases) => {
            let disc_size = canon::discriminant_size(cases.len());
            let payload_off =
                canon::variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))?;
            let disc_expr = match disc_size {
                1 => format!("u32::from(unsafe {{ {rt}::read_u8({base}) }})"),
                2 => format!("u32::from(unsafe {{ {rt}::read_u16({base}) }})"),
                _ => format!("unsafe {{ {rt}::read_u32({base}) }}"),
            };
            writeln!(out, "{indent}match {disc_expr} {{").unwrap();
            for (disc, case) in cases.iter().enumerate() {
                if let Some(t) = &case.ty
                    && needs_post_return(t)
                {
                    writeln!(out, "{indent}    {disc} => {{").unwrap();
                    let arm_indent = format!("{indent}        ");
                    emit_post_return_mem(
                        out,
                        &format!("unsafe {{ {base}.add({payload_off}) }}"),
                        t,
                        rt,
                        tmp_id,
                        &arm_indent,
                    )?;
                    writeln!(out, "{indent}    }}").unwrap();
                }
            }
            writeln!(out, "{indent}    _ => {{}}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
        }
        _ => {}
    }
    Ok(())
}

fn is_copy_valtype(vt: &ValType) -> bool {
    matches!(
        vt,
        ValType::Bool
            | ValType::S8
            | ValType::U8
            | ValType::S16
            | ValType::U16
            | ValType::S32
            | ValType::U32
            | ValType::S64
            | ValType::U64
            | ValType::F32
            | ValType::F64
            | ValType::Char
            | ValType::Enum(_)
            | ValType::Flags(_)
            | ValType::Borrow(_)
            | ValType::Future(_)
            | ValType::Stream(_)
            | ValType::ErrorContext
    )
}

fn contains_own(vt: &ValType) -> bool {
    match vt {
        ValType::Own(_) => true,
        ValType::List(inner) | ValType::Option(inner) => contains_own(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_some_and(contains_own) || err.as_deref().is_some_and(contains_own)
        }
        ValType::Record(fields) => fields.iter().any(|(_, t)| contains_own(t)),
        ValType::Tuple(elems) => elems.iter().any(contains_own),
        ValType::Variant(cases) => cases
            .iter()
            .any(|c| c.ty.as_ref().is_some_and(contains_own)),
        _ => false,
    }
}

fn contains_borrow(vt: &ValType) -> bool {
    match vt {
        ValType::Borrow(_) => true,
        ValType::List(inner) | ValType::Option(inner) => contains_borrow(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_some_and(contains_borrow)
                || err.as_deref().is_some_and(contains_borrow)
        }
        ValType::Record(fields) => fields.iter().any(|(_, t)| contains_borrow(t)),
        ValType::Tuple(elems) => elems.iter().any(contains_borrow),
        ValType::Variant(cases) => cases
            .iter()
            .any(|c| c.ty.as_ref().is_some_and(contains_borrow)),
        ValType::Future(inner) | ValType::Stream(inner) => {
            inner.as_deref().is_some_and(contains_borrow)
        }
        _ => false,
    }
}

fn is_clone_valtype(vt: &ValType) -> bool {
    !contains_own(vt)
}

fn is_guest_serde_eligible(vt: &ValType) -> bool {
    match vt {
        ValType::Future(_) | ValType::Stream(_) | ValType::Own(_) | ValType::Borrow(_) => false,
        ValType::Flags(labels) => labels.len() <= 64,
        ValType::List(inner) | ValType::Option(inner) => is_guest_serde_eligible(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_none_or(is_guest_serde_eligible)
                && err.as_deref().is_none_or(is_guest_serde_eligible)
        }
        ValType::Record(fields) => fields.iter().all(|(_, t)| is_guest_serde_eligible(t)),
        ValType::Tuple(elems) => elems.iter().all(is_guest_serde_eligible),
        ValType::Variant(cases) => cases
            .iter()
            .all(|c| c.ty.as_ref().is_none_or(is_guest_serde_eligible)),
        _ => true,
    }
}

fn guest_borrow_path_no_lifetime(
    id: ResourceTypeId,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> Option<String> {
    reg.resources
        .get(&id)
        .map(|origin| format!("{}Borrow", reg.path_for_origin(origin, current_mod)))
}

fn guest_rust_type_for_val(vt: &ValType, current_mod: Option<&str>, reg: &TypeRegistry) -> String {
    match vt {
        ValType::Bool => "bool".to_owned(),
        ValType::S8 => "i8".to_owned(),
        ValType::U8 => "u8".to_owned(),
        ValType::S16 => "i16".to_owned(),
        ValType::U16 => "u16".to_owned(),
        ValType::S32 => "i32".to_owned(),
        ValType::U32 => "u32".to_owned(),
        ValType::S64 => "i64".to_owned(),
        ValType::U64 => "u64".to_owned(),
        ValType::F32 => "f32".to_owned(),
        ValType::F64 => "f64".to_owned(),
        ValType::Char => "char".to_owned(),
        ValType::String => "::std::string::String".to_owned(),
        ValType::List(inner) => {
            format!(
                "::std::vec::Vec<{}>",
                guest_rust_type_for_val(inner, current_mod, reg)
            )
        }
        ValType::Option(inner) => {
            format!(
                "::core::option::Option<{}>",
                guest_rust_type_for_val(inner, current_mod, reg)
            )
        }
        ValType::Result { ok, err } => {
            let ok_ty = ok.as_deref().map_or_else(
                || "()".to_owned(),
                |t| guest_rust_type_for_val(t, current_mod, reg),
            );
            let err_ty = err.as_deref().map_or_else(
                || "()".to_owned(),
                |t| guest_rust_type_for_val(t, current_mod, reg),
            );
            format!("::core::result::Result<{ok_ty}, {err_ty}>")
        }
        ValType::Tuple(elems) => {
            if elems.len() == 1 {
                format!(
                    "({},)",
                    guest_rust_type_for_val(&elems[0], current_mod, reg)
                )
            } else {
                let parts: Vec<String> = elems
                    .iter()
                    .map(|e| guest_rust_type_for_val(e, current_mod, reg))
                    .collect();
                format!("({})", parts.join(", "))
            }
        }
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            if let Some(origin) = reg.lookup_val(vt) {
                reg.path_for_origin(origin, current_mod)
            } else if let Some(anon) = reg.lookup_anon(vt) {
                reg.path_for_root_item(anon, current_mod)
            } else {
                "()".to_owned()
            }
        }
        ValType::Own(id) => {
            if let Some(origin) = reg.resources.get(id) {
                reg.path_for_origin(origin, current_mod)
            } else {
                "u32".to_owned()
            }
        }
        ValType::Borrow(id) => {
            if let Some(path) = guest_borrow_path_no_lifetime(*id, current_mod, reg) {
                format!("{path}<'_>")
            } else {
                "u32".to_owned()
            }
        }
        ValType::Future(inner) => {
            let path = reg.path_for_root_item("FutureHandle", current_mod);
            match inner {
                None => format!("{path}<()>"),
                Some(t) => format!("{path}<{}>", guest_rust_type_for_val(t, current_mod, reg)),
            }
        }
        ValType::Stream(inner) => {
            let path = reg.path_for_root_item("StreamHandle", current_mod);
            match inner {
                None => format!("{path}<()>"),
                Some(t) => format!("{path}<{}>", guest_rust_type_for_val(t, current_mod, reg)),
            }
        }
        ValType::ErrorContext => reg.path_for_root_item("ErrorContextHandle", current_mod),
    }
}
