//! Deterministic WIT-to-Rust source code generator targeting `wtime-component-host`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use wtime_component::canon;
use wtime_component::types::{
    ComponentFuncType, ComponentType, InstanceType, ResourceTypeId, ValType, VariantCase,
};
use wtime_component::wit::WitDocument;

use crate::ident::{
    strip_raw_prefix, to_module_ident, to_screaming_snake_ident, to_snake_ident,
    to_upper_camel_ident, wit_func_to_rust_method,
};
use crate::{BindgenError, BindgenOptions};

/// Origin metadata for a named Rust type emitted in the generated crate/module.
#[derive(Clone, Debug)]
pub(crate) struct TypeOrigin {
    /// Module name if emitted inside `pub mod <module>`, or `None` if emitted at the root.
    pub(crate) module: Option<String>,
    /// Rust `UpperCamelCase` type name.
    pub(crate) rust_name: String,
    /// Deterministic document-local resource ID (`1..`) for resources, or `0` for value types.
    pub(crate) deterministic_resource_id: u32,
}

pub(crate) type WorldEntry<'a> = (
    &'a str,
    &'a BTreeMap<String, ComponentType>,
    &'a BTreeMap<String, ComponentType>,
);

/// Global registry resolving structural [`ValType`]s and nominal [`ResourceTypeId`]s back to
/// their canonical generated Rust type paths.
#[derive(Default)]
pub(crate) struct TypeRegistry {
    pub(crate) resources: BTreeMap<ResourceTypeId, TypeOrigin>,
    /// Canonical primary definition for each nominal structural type (`Record`/`Variant`/`Enum`/`Flags`).
    pub(crate) named_vals: Vec<(ValType, TypeOrigin)>,
    /// Synthesized root definitions for any anonymous inline compound types not named in WIT.
    pub(crate) anon_vals: Vec<(ValType, String)>,
    /// Tracks whether async handle wrappers (`FutureHandle`, `StreamHandle`, `ErrorContextHandle`)
    /// are needed anywhere in the document.
    pub(crate) needs_future_handle: bool,
    pub(crate) needs_stream_handle: bool,
    pub(crate) needs_error_context_handle: bool,
}

impl TypeRegistry {
    pub(crate) fn lookup_val(&self, vt: &ValType) -> Option<&TypeOrigin> {
        self.named_vals
            .iter()
            .find(|(candidate, _)| candidate == vt)
            .map(|(_, origin)| origin)
    }

    pub(crate) fn lookup_anon(&self, vt: &ValType) -> Option<&str> {
        self.anon_vals
            .iter()
            .find(|(candidate, _)| candidate == vt)
            .map(|(_, name)| name.as_str())
    }

    pub(crate) fn register_resource(&mut self, id: ResourceTypeId, mut origin: TypeOrigin) {
        if !self.resources.contains_key(&id) {
            let det_id = (self.resources.len() as u32) + 1;
            origin.deterministic_resource_id = det_id;
            self.resources.insert(id, origin);
        }
    }

    pub(crate) fn deterministic_resource_id(&self, id: ResourceTypeId) -> u32 {
        self.resources
            .get(&id)
            .map_or(id.0, |origin| origin.deterministic_resource_id)
    }

    pub(crate) fn register_val(&mut self, vt: ValType, origin: TypeOrigin) {
        if !matches!(
            vt,
            ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_)
        ) {
            return;
        }
        if self.lookup_val(&vt).is_none() {
            self.named_vals.push((vt, origin));
        }
    }

    pub(crate) fn scan_async_handles_in_val(&mut self, vt: &ValType) {
        match vt {
            ValType::Future(inner) => {
                self.needs_future_handle = true;
                if let Some(t) = inner {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Stream(inner) => {
                self.needs_stream_handle = true;
                if let Some(t) = inner {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::ErrorContext => {
                self.needs_error_context_handle = true;
            }
            ValType::List(inner) | ValType::Option(inner) => self.scan_async_handles_in_val(inner),
            ValType::Result { ok, err } => {
                if let Some(t) = ok {
                    self.scan_async_handles_in_val(t);
                }
                if let Some(t) = err {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Record(fields) => {
                for (_, t) in fields {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Tuple(elems) => {
                for t in elems {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Variant(cases) => {
                for c in cases {
                    if let Some(t) = &c.ty {
                        self.scan_async_handles_in_val(t);
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn scan_async_handles_in_func(&mut self, f: &ComponentFuncType) {
        for (_, t) in &f.params {
            self.scan_async_handles_in_val(t);
        }
        if let Some(r) = &f.result {
            self.scan_async_handles_in_val(r);
        }
    }

    pub(crate) fn scan_async_handles_in_iface(&mut self, iface: &InstanceType) {
        for ty in iface.types.values() {
            if let ComponentType::Val(vt) = ty {
                self.scan_async_handles_in_val(vt);
            }
        }
        for f in iface.funcs.values() {
            self.scan_async_handles_in_func(f);
        }
        for sub in iface.instances.values() {
            self.scan_async_handles_in_iface(sub);
        }
    }

    pub(crate) fn ensure_anon_compounds_in_val(&mut self, vt: &ValType) {
        match vt {
            ValType::Record(fields) => {
                for (_, t) in fields {
                    self.ensure_anon_compounds_in_val(t);
                }
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals
                        .push((vt.clone(), format!("AnonRecord{idx}")));
                }
            }
            ValType::Variant(cases) => {
                for c in cases {
                    if let Some(t) = &c.ty {
                        self.ensure_anon_compounds_in_val(t);
                    }
                }
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals
                        .push((vt.clone(), format!("AnonVariant{idx}")));
                }
            }
            ValType::Enum(_) => {
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals.push((vt.clone(), format!("AnonEnum{idx}")));
                }
            }
            ValType::Flags(_) => {
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals.push((vt.clone(), format!("AnonFlags{idx}")));
                }
            }
            ValType::List(inner) | ValType::Option(inner) => {
                self.ensure_anon_compounds_in_val(inner);
            }
            ValType::Result { ok, err } => {
                if let Some(t) = ok {
                    self.ensure_anon_compounds_in_val(t);
                }
                if let Some(t) = err {
                    self.ensure_anon_compounds_in_val(t);
                }
            }
            ValType::Tuple(elems) => {
                for t in elems {
                    self.ensure_anon_compounds_in_val(t);
                }
            }
            ValType::Future(inner) | ValType::Stream(inner) => {
                if let Some(t) = inner {
                    self.ensure_anon_compounds_in_val(t);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn ensure_anon_compounds_in_func(&mut self, f: &ComponentFuncType) {
        for (_, t) in &f.params {
            self.ensure_anon_compounds_in_val(t);
        }
        if let Some(r) = &f.result {
            self.ensure_anon_compounds_in_val(r);
        }
    }

    pub(crate) fn ensure_anon_compounds_in_iface(&mut self, iface: &InstanceType) {
        for ty in iface.types.values() {
            if let ComponentType::Val(vt) = ty {
                self.ensure_anon_compounds_in_val(vt);
            }
        }
        for f in iface.funcs.values() {
            self.ensure_anon_compounds_in_func(f);
        }
    }

    pub(crate) fn path_for_origin(&self, origin: &TypeOrigin, current_mod: Option<&str>) -> String {
        match (&origin.module, current_mod) {
            (None, None) => origin.rust_name.clone(),
            (None, Some(_)) => format!("super::{}", origin.rust_name),
            (Some(m), None) => format!("{m}::{}", origin.rust_name),
            (Some(m), Some(cur)) if m == cur => origin.rust_name.clone(),
            (Some(m), Some(_)) => format!("super::{m}::{}", origin.rust_name),
        }
    }

    pub(crate) fn path_for_root_item(&self, name: &str, current_mod: Option<&str>) -> String {
        match current_mod {
            None => name.to_owned(),
            Some(_) => format!("super::{name}"),
        }
    }
}

pub(crate) fn alloc_unique_ident(base: &str, used: &mut BTreeSet<String>) -> String {
    let mut candidate = base.to_owned();
    let mut suffix = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!("{}_{suffix}", strip_raw_prefix(base));
        suffix += 1;
    }
    candidate
}

pub(crate) fn alloc_unique_module_name(
    world_name: &str,
    wit_name: &str,
    existing: &BTreeMap<String, (String, InstanceType, bool)>,
) -> String {
    let candidate = to_module_ident(wit_name);
    if !existing.contains_key(&candidate) {
        return candidate;
    }
    let prefixed = to_snake_ident(&format!("{world_name}-{wit_name}"));
    if !existing.contains_key(&prefixed) {
        return prefixed;
    }
    let mut suffix = 2usize;
    loop {
        let next = format!("{}_{suffix}", strip_raw_prefix(&prefixed));
        if !existing.contains_key(&next) {
            return next;
        }
        suffix += 1;
    }
}

/// Generates complete Rust host or guest bindings source code from a parsed [`WitDocument`].
pub fn emit_bindings(doc: &WitDocument, opts: &BindgenOptions) -> Result<String, BindgenError> {
    if opts.guest {
        return crate::guest::emit_guest_bindings(doc, opts);
    }
    if opts.module_prefix.trim().is_empty() {
        return Err(BindgenError::InvalidOption(
            "module_prefix must not be empty".to_owned(),
        ));
    }

    // Select worlds to generate.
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

    // Collect all interfaces to emit as modules (top-level interfaces + any inline world interfaces).
    // Key: rust module name -> (canonical_wit_link_name, InstanceType, is_imported_by_world)
    let mut iface_modules: BTreeMap<String, (String, InstanceType, bool)> = BTreeMap::new();

    for (local_name, iface) in &doc.interfaces {
        let mod_name = to_module_ident(local_name);
        let link_name = match &doc.package {
            Some(pkg) => pkg.interface_id(local_name),
            None => local_name.clone(),
        };
        iface_modules.insert(mod_name, (link_name, iface.clone(), false));
    }

    // Match world imports and exports by exact canonical link name first so package-qualified
    // interfaces (`demo:api/ops@0.3.0`) never have their link ID overwritten by local names, while
    // inline interfaces with colliding local names receive distinct module names.
    for &(world_name, imports, exports) in &selected_worlds {
        for (imp_name, imp_ct) in imports {
            if let ComponentType::Instance(iface) = imp_ct {
                if let Some((_, existing)) = iface_modules
                    .iter_mut()
                    .find(|(_, (link, _, _))| link == imp_name)
                {
                    existing.2 = true;
                } else {
                    let mod_name = alloc_unique_module_name(world_name, imp_name, &iface_modules);
                    iface_modules.insert(mod_name, (imp_name.clone(), iface.clone(), true));
                }
            }
        }
        for (exp_name, exp_ct) in exports {
            if let ComponentType::Instance(iface) = exp_ct
                && !iface_modules.values().any(|(link, _, _)| link == exp_name)
            {
                let mod_name = alloc_unique_module_name(world_name, exp_name, &iface_modules);
                iface_modules.insert(mod_name, (exp_name.clone(), iface.clone(), false));
            }
        }
    }

    // Build global type registry deterministically.
    let mut reg = TypeRegistry::default();

    // First register types owned by interfaces, preferring type-definition interfaces (fewer
    // functions) as primary owners so `use types.{foo}` interfaces re-export from `types`.
    let mut iface_owner_order: Vec<(&String, &InstanceType)> = iface_modules
        .iter()
        .map(|(mod_name, (_, iface, _))| (mod_name, iface))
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

    // Next register world-level types at root scope.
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

    // Synthesize any unnamed compound types referenced in function signatures.
    for (_, iface, _) in iface_modules.values() {
        reg.ensure_anon_compounds_in_iface(iface);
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
    let prefix = opts.module_prefix.trim();

    writeln!(
        out,
        "// @generated by wtime-bindgen v{}",
        env!("CARGO_PKG_VERSION")
    )
    .unwrap();
    if let Some(pkg) = &doc.package {
        writeln!(out, "// WIT package: {}", pkg.display_name()).unwrap();
    }
    writeln!(out, "// Do not edit by hand.").unwrap();
    writeln!(out).unwrap();

    // Emit Component Model Async handle wrappers if used.
    emit_async_handle_wrappers(&mut out, &reg, prefix);

    // Emit any synthesized anonymous compound types at root.
    let anon_snapshot = reg.anon_vals.clone();
    for (vt, rust_name) in &anon_snapshot {
        emit_named_val_type(&mut out, rust_name, rust_name, vt, None, &reg, opts, "");
    }

    // Emit root world-scoped types that are owned at root (not already owned by an interface).
    for (wit_name, ct) in &root_world_types {
        let rust_name = to_upper_camel_ident(wit_name);
        match ct {
            ComponentType::Resource(id) => {
                if let Some(origin) = reg.resources.get(id) {
                    if origin.module.is_none() && origin.rust_name == rust_name {
                        emit_resource_wrapper(
                            &mut out,
                            &rust_name,
                            wit_name,
                            origin.deterministic_resource_id,
                            prefix,
                            "",
                        );
                    } else if let Some(m) = &origin.module {
                        if origin.rust_name == rust_name {
                            writeln!(out, "pub use {m}::{};", origin.rust_name).unwrap();
                        } else {
                            writeln!(out, "pub type {rust_name} = {m}::{};", origin.rust_name)
                                .unwrap();
                        }
                        writeln!(out).unwrap();
                    }
                }
            }
            ComponentType::Val(vt) => {
                emit_type_decl(&mut out, wit_name, &rust_name, vt, None, &reg, opts, "");
            }
            _ => {}
        }
    }

    // Emit each interface module.
    for (mod_name, (link_name, iface, _is_imported)) in &iface_modules {
        emit_interface_module(&mut out, mod_name, link_name, iface, &reg, opts);
    }

    // Emit world wrapper structs and world-level host import traits.
    for &(world_name, imports, exports) in &selected_worlds {
        emit_world_bindings(&mut out, world_name, imports, exports, &reg, opts);
    }

    Ok(out)
}

fn emit_async_handle_wrappers(out: &mut String, reg: &TypeRegistry, prefix: &str) {
    if reg.needs_future_handle {
        writeln!(
            out,
            "/// Typed handle wrapper for Component Model Async `future<T>`."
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
        writeln!(
            out,
            "    /// Wraps a raw Component Model Async future handle ID."
        )
        .unwrap();
        writeln!(out, "    pub const fn new(handle: u32) -> Self {{").unwrap();
        writeln!(out, "        Self(handle, ::core::marker::PhantomData)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "    /// Returns the raw numeric future handle ID.").unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> ::core::convert::TryFrom<{prefix}::ComponentVal> for FutureHandle<T> {{"
        )
        .unwrap();
        writeln!(out, "    type Error = {prefix}::ComponentError;").unwrap();
        writeln!(
            out,
            "    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
        )
        .unwrap();
        writeln!(out, "        match __wtime_val {{").unwrap();
        writeln!(
            out,
            "            {prefix}::ComponentVal::Future(__wtime_h) => ::core::result::Result::Ok(Self::new(__wtime_h)),"
        )
        .unwrap();
        writeln!(
            out,
            "            _ => ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::Future\")),"
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> ::core::convert::From<FutureHandle<T>> for {prefix}::ComponentVal {{"
        )
        .unwrap();
        writeln!(out, "    fn from(__wtime_h: FutureHandle<T>) -> Self {{").unwrap();
        writeln!(out, "        {prefix}::ComponentVal::Future(__wtime_h.0)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }

    if reg.needs_stream_handle {
        writeln!(
            out,
            "/// Typed handle wrapper for Component Model Async `stream<T>`."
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
        writeln!(
            out,
            "    /// Wraps a raw Component Model Async stream handle ID."
        )
        .unwrap();
        writeln!(out, "    pub const fn new(handle: u32) -> Self {{").unwrap();
        writeln!(out, "        Self(handle, ::core::marker::PhantomData)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "    /// Returns the raw numeric stream handle ID.").unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> ::core::convert::TryFrom<{prefix}::ComponentVal> for StreamHandle<T> {{"
        )
        .unwrap();
        writeln!(out, "    type Error = {prefix}::ComponentError;").unwrap();
        writeln!(
            out,
            "    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
        )
        .unwrap();
        writeln!(out, "        match __wtime_val {{").unwrap();
        writeln!(
            out,
            "            {prefix}::ComponentVal::Stream(__wtime_h) => ::core::result::Result::Ok(Self::new(__wtime_h)),"
        )
        .unwrap();
        writeln!(
            out,
            "            _ => ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::Stream\")),"
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> ::core::convert::From<StreamHandle<T>> for {prefix}::ComponentVal {{"
        )
        .unwrap();
        writeln!(out, "    fn from(__wtime_h: StreamHandle<T>) -> Self {{").unwrap();
        writeln!(out, "        {prefix}::ComponentVal::Stream(__wtime_h.0)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }

    if reg.needs_error_context_handle {
        writeln!(
            out,
            "/// Typed handle wrapper for Component Model Async `error-context`."
        )
        .unwrap();
        writeln!(
            out,
            "#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
        )
        .unwrap();
        writeln!(out, "pub struct ErrorContextHandle(pub u32);").unwrap();
        writeln!(out, "impl ErrorContextHandle {{").unwrap();
        writeln!(out, "    /// Wraps a raw `error-context` handle ID.").unwrap();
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
        writeln!(
            out,
            "impl ::core::convert::TryFrom<{prefix}::ComponentVal> for ErrorContextHandle {{"
        )
        .unwrap();
        writeln!(out, "    type Error = {prefix}::ComponentError;").unwrap();
        writeln!(
            out,
            "    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
        )
        .unwrap();
        writeln!(out, "        match __wtime_val {{").unwrap();
        writeln!(
            out,
            "            {prefix}::ComponentVal::ErrorContext(__wtime_h) => ::core::result::Result::Ok(Self(__wtime_h)),"
        )
        .unwrap();
        writeln!(
            out,
            "            _ => ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::ErrorContext\")),"
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl ::core::convert::From<ErrorContextHandle> for {prefix}::ComponentVal {{"
        )
        .unwrap();
        writeln!(out, "    fn from(__wtime_h: ErrorContextHandle) -> Self {{").unwrap();
        writeln!(
            out,
            "        {prefix}::ComponentVal::ErrorContext(__wtime_h.0)"
        )
        .unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }
}

fn emit_interface_module(
    out: &mut String,
    mod_name: &str,
    link_name: &str,
    iface: &InstanceType,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
) {
    let prefix = opts.module_prefix.trim();
    writeln!(
        out,
        "/// Generated bindings for WIT interface `{link_name}`."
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

    // Emit types declared in this interface.
    for (wit_name, ct) in &iface.types {
        let rust_name = to_upper_camel_ident(wit_name);
        match ct {
            ComponentType::Resource(id) => {
                if let Some(origin) = reg.resources.get(id) {
                    if origin.module.as_deref() == Some(mod_name) && origin.rust_name == rust_name {
                        emit_resource_wrapper(
                            out,
                            &rust_name,
                            wit_name,
                            origin.deterministic_resource_id,
                            prefix,
                            "    ",
                        );
                    } else {
                        let target = reg.path_for_origin(origin, Some(mod_name));
                        if origin.rust_name == rust_name {
                            writeln!(out, "    pub use {target};").unwrap();
                        } else {
                            writeln!(out, "    pub type {rust_name} = {target};").unwrap();
                        }
                        writeln!(out).unwrap();
                    }
                } else {
                    emit_resource_wrapper(
                        out,
                        &rust_name,
                        wit_name,
                        reg.deterministic_resource_id(*id),
                        prefix,
                        "    ",
                    );
                }
            }
            ComponentType::Val(vt) => {
                emit_type_decl(
                    out,
                    wit_name,
                    &rust_name,
                    vt,
                    Some(mod_name),
                    reg,
                    opts,
                    "    ",
                );
            }
            _ => {}
        }
    }

    // Emit Host trait and add_to_linker (with type/resource registrations).
    if !iface.funcs.is_empty() {
        let has_async = opts.async_imports || iface.funcs.values().any(|f| f.is_async);
        emit_host_trait_and_linker(
            out,
            "Host",
            "add_to_linker",
            Some(link_name),
            &iface.types,
            &iface.funcs,
            Some(mod_name),
            reg,
            prefix,
            "    ",
        );
        if has_async {
            emit_async_host_trait_and_linker(
                out,
                "AsyncHost",
                "add_to_linker_async",
                Some(link_name),
                &iface.types,
                &iface.funcs,
                Some(mod_name),
                reg,
                prefix,
                "    ",
            );
        }
    } else if !iface.types.is_empty() {
        emit_type_only_linker_fn(
            out,
            "add_to_linker",
            Some(link_name),
            &iface.types,
            reg,
            prefix,
            "    ",
        );
    }

    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_type_decl(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) {
    match vt {
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            if let Some(origin) = reg.lookup_val(vt) {
                if origin.module.as_deref() == current_mod && origin.rust_name == rust_name {
                    emit_named_val_type(
                        out,
                        wit_name,
                        rust_name,
                        vt,
                        current_mod,
                        reg,
                        opts,
                        indent,
                    );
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
                emit_named_val_type(out, wit_name, rust_name, vt, current_mod, reg, opts, indent);
            }
        }
        other => {
            let rhs = rust_type_for_val(other, current_mod, reg);
            writeln!(out, "{indent}/// Type alias for WIT `{wit_name}`.").unwrap();
            writeln!(out, "{indent}pub type {rust_name} = {rhs};").unwrap();
            writeln!(out).unwrap();
        }
    }
}

fn emit_resource_wrapper(
    out: &mut String,
    rust_name: &str,
    wit_name: &str,
    raw_id: u32,
    prefix: &str,
    indent: &str,
) {
    writeln!(
        out,
        "{indent}/// Typed resource handle wrapper for WIT resource `{wit_name}`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash)]"
    )
    .unwrap();
    writeln!(out, "{indent}pub struct {rust_name}(pub u32);").unwrap();
    writeln!(out, "{indent}impl {rust_name} {{").unwrap();
    writeln!(
        out,
        "{indent}    /// Nominal resource type ID assigned during WIT parsing."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const TYPE_ID: {prefix}::ResourceTypeId = {prefix}::ResourceTypeId({raw_id});"
    )
    .unwrap();
    writeln!(out, "{indent}    /// Wraps a raw resource table handle ID.").unwrap();
    writeln!(
        out,
        "{indent}    pub const fn new(handle: u32) -> Self {{ Self(handle) }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Returns the raw resource table handle ID."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn raw(self) -> u32 {{ self.0 }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Converts this handle into an owned [`{prefix}::ComponentVal::Own`]."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn into_own(self) -> {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        {prefix}::ComponentVal::Own({prefix}::ResourceHandle::own(Self::TYPE_ID, self.0, self.0))"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(
        out,
        "{indent}    /// Converts this handle into a borrowed [`{prefix}::ComponentVal::Borrow`]."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn into_borrow(self) -> {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        {prefix}::ComponentVal::Borrow({prefix}::ResourceHandle::borrow(Self::TYPE_ID, self.0, self.0))"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl ::core::convert::TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
    writeln!(
        out,
        "{indent}    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
    )
    .unwrap();
    writeln!(out, "{indent}        match __wtime_val {{").unwrap();
    writeln!(
        out,
        "{indent}            {prefix}::ComponentVal::Own(__wtime_h) | {prefix}::ComponentVal::Borrow(__wtime_h) => ::core::result::Result::Ok(Self(if __wtime_h.table_id != 0 {{ __wtime_h.table_id }} else {{ __wtime_h.rep }})),"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            _ => ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected resource handle for {wit_name}\")),"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl ::core::convert::From<{rust_name}> for {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    fn from(__wtime_h: {rust_name}) -> Self {{ __wtime_h.into_own() }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_named_val_type(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) {
    let prefix = opts.module_prefix.trim();
    let serde_attr = if opts.derive_serde && is_serde_eligible(vt) {
        ", serde::Serialize, serde::Deserialize"
    } else {
        ""
    };

    match vt {
        ValType::Record(fields) => {
            writeln!(out, "{indent}/// Generated from WIT record `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive(::core::clone::Clone, ::core::fmt::Debug, ::core::cmp::PartialEq{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}pub struct {rust_name} {{").unwrap();
            let mut field_rust_names = Vec::with_capacity(fields.len());
            for (fname, fty) in fields {
                let rname = to_snake_ident(fname);
                let rty = rust_type_for_val(fty, current_mod, reg);
                writeln!(out, "{indent}    /// Field `{fname}`.").unwrap();
                writeln!(out, "{indent}    pub {rname}: {rty},").unwrap();
                field_rust_names.push(rname);
            }
            writeln!(out, "{indent}}}").unwrap();

            // TryFrom<ComponentVal>
            writeln!(
                out,
                "{indent}impl ::core::convert::TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
            writeln!(
                out,
                "{indent}    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        let {prefix}::ComponentVal::Record(__wtime_fields) = __wtime_val else {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}            return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::Record for {wit_name}\"));"
            )
            .unwrap();
            writeln!(out, "{indent}        }};").unwrap();
            writeln!(
                out,
                "{indent}        let mut __wtime_iter = __wtime_fields.into_iter();"
            )
            .unwrap();
            for (idx, (fname, fty)) in fields.iter().enumerate() {
                writeln!(
                    out,
                    "{indent}        let (_, __wtime_raw_{idx}) = __wtime_iter.next().ok_or_else(|| {prefix}::ComponentError::canon(\"missing record field '{fname}'\"))?;"
                )
                .unwrap();
                let conv =
                    val_to_rust_expr(&format!("__wtime_raw_{idx}"), fty, current_mod, reg, prefix);
                writeln!(out, "{indent}        let __wtime_f_{idx} = {conv};").unwrap();
            }
            writeln!(out, "{indent}        ::core::result::Result::Ok(Self {{").unwrap();
            for (idx, rname) in field_rust_names.iter().enumerate() {
                writeln!(out, "{indent}            {rname}: __wtime_f_{idx},").unwrap();
            }
            writeln!(out, "{indent}        }})").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            // From<Self> for ComponentVal
            writeln!(
                out,
                "{indent}impl ::core::convert::From<{rust_name}> for {prefix}::ComponentVal {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}    fn from(__wtime_v: {rust_name}) -> Self {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        {prefix}::ComponentVal::Record(::std::vec!["
            )
            .unwrap();
            for ((fname, fty), rname) in fields.iter().zip(&field_rust_names) {
                let expr = rust_to_val_expr(&format!("__wtime_v.{rname}"), fty, reg, prefix);
                writeln!(
                    out,
                    "{indent}            (::std::string::String::from({fname:?}), {expr}),"
                )
                .unwrap();
            }
            writeln!(out, "{indent}        ])").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            // Emit ComponentLower + ComponentLift for eligible flat/structured records!
            if is_record_lower_lift_eligible(fields, reg)
                && let Ok((offsets, total_size, total_align)) =
                    canon::elem_offsets(fields.iter().map(|(_, t)| t))
            {
                let total_flat_len: usize =
                    fields.iter().map(|(_, t)| canon::flat_types(t).len()).sum();
                emit_record_lower_lift_impls(
                    out,
                    rust_name,
                    fields,
                    &field_rust_names,
                    &offsets,
                    total_size,
                    total_align,
                    total_flat_len,
                    current_mod,
                    reg,
                    prefix,
                    indent,
                );
            }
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
            let mut case_rust_names = Vec::with_capacity(cases.len());
            for (idx, cname) in cases.iter().enumerate() {
                let rname = to_upper_camel_ident(cname);
                writeln!(out, "{indent}    /// Case `{cname}`.").unwrap();
                writeln!(out, "{indent}    {rname} = {idx},").unwrap();
                case_rust_names.push(rname);
            }
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl ::core::convert::TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
            writeln!(
                out,
                "{indent}    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        let {prefix}::ComponentVal::Enum {{ discriminant: __wtime_disc, .. }} = __wtime_val else {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}            return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::Enum for {wit_name}\"));"
            )
            .unwrap();
            writeln!(out, "{indent}        }};").unwrap();
            writeln!(out, "{indent}        match __wtime_disc {{").unwrap();
            for (idx, rname) in case_rust_names.iter().enumerate() {
                writeln!(
                    out,
                    "{indent}            {idx} => ::core::result::Result::Ok(Self::{rname}),"
                )
                .unwrap();
            }
            writeln!(
                out,
                "{indent}            __wtime_other => ::core::result::Result::Err({prefix}::ComponentError::canon(::std::format!(\"invalid enum discriminant {{__wtime_other}} for {wit_name}\"))),"
            )
            .unwrap();
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl ::core::convert::From<{rust_name}> for {prefix}::ComponentVal {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}    fn from(__wtime_v: {rust_name}) -> Self {{"
            )
            .unwrap();
            writeln!(out, "{indent}        match __wtime_v {{").unwrap();
            for (idx, (cname, rname)) in cases.iter().zip(&case_rust_names).enumerate() {
                writeln!(
                    out,
                    "{indent}            {rust_name}::{rname} => {prefix}::ComponentVal::enum_val({idx}, {cname:?}),"
                )
                .unwrap();
            }
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Variant(cases) => {
            writeln!(out, "{indent}/// Generated from WIT variant `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive(::core::clone::Clone, ::core::fmt::Debug, ::core::cmp::PartialEq{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}pub enum {rust_name} {{").unwrap();
            let mut case_rust_names = Vec::with_capacity(cases.len());
            for case in cases {
                let rname = to_upper_camel_ident(&case.name);
                writeln!(out, "{indent}    /// Variant case `{}`.", case.name).unwrap();
                match &case.ty {
                    Some(pty) => {
                        let rty = rust_type_for_val(pty, current_mod, reg);
                        writeln!(out, "{indent}    {rname}({rty}),").unwrap();
                    }
                    None => {
                        writeln!(out, "{indent}    {rname},").unwrap();
                    }
                }
                case_rust_names.push(rname);
            }
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl ::core::convert::TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
            writeln!(
                out,
                "{indent}    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        let {prefix}::ComponentVal::Variant {{ discriminant: __wtime_disc, payload: __wtime_payload, .. }} = __wtime_val else {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}            return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::Variant for {wit_name}\"));"
            )
            .unwrap();
            writeln!(out, "{indent}        }};").unwrap();
            writeln!(out, "{indent}        match __wtime_disc {{").unwrap();
            for (idx, (case, rname)) in cases.iter().zip(&case_rust_names).enumerate() {
                match &case.ty {
                    Some(pty) => {
                        let conv =
                            val_to_rust_expr("__wtime_raw_payload", pty, current_mod, reg, prefix);
                        writeln!(out, "{indent}            {idx} => {{").unwrap();
                        writeln!(
                            out,
                            "{indent}                let __wtime_raw_payload = *__wtime_payload.ok_or_else(|| {prefix}::ComponentError::canon(\"missing payload for variant case '{}'\"))?;",
                            case.name
                        )
                        .unwrap();
                        writeln!(
                            out,
                            "{indent}                ::core::result::Result::Ok(Self::{rname}({conv}))"
                        )
                        .unwrap();
                        writeln!(out, "{indent}            }}").unwrap();
                    }
                    None => {
                        writeln!(
                            out,
                            "{indent}            {idx} => ::core::result::Result::Ok(Self::{rname}),"
                        )
                        .unwrap();
                    }
                }
            }
            writeln!(
                out,
                "{indent}            __wtime_other => ::core::result::Result::Err({prefix}::ComponentError::canon(::std::format!(\"invalid variant discriminant {{__wtime_other}} for {wit_name}\"))),"
            )
            .unwrap();
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl ::core::convert::From<{rust_name}> for {prefix}::ComponentVal {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}    fn from(__wtime_v: {rust_name}) -> Self {{"
            )
            .unwrap();
            writeln!(out, "{indent}        match __wtime_v {{").unwrap();
            for (idx, (case, rname)) in cases.iter().zip(&case_rust_names).enumerate() {
                match &case.ty {
                    Some(pty) => {
                        let expr = rust_to_val_expr("__wtime_p", pty, reg, prefix);
                        writeln!(
                            out,
                            "{indent}            {rust_name}::{rname}(__wtime_p) => {prefix}::ComponentVal::variant({idx}, {:?}, ::core::option::Option::Some({expr})),",
                            case.name
                        )
                        .unwrap();
                    }
                    None => {
                        writeln!(
                            out,
                            "{indent}            {rust_name}::{rname} => {prefix}::ComponentVal::variant({idx}, {:?}, ::core::option::Option::None),",
                            case.name
                        )
                        .unwrap();
                    }
                }
            }
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Flags(labels) => {
            emit_flags_type(out, wit_name, rust_name, labels, prefix, serde_attr, indent);
        }
        _ => {}
    }
}

fn emit_flags_type(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    labels: &[String],
    prefix: &str,
    serde_attr: &str,
    indent: &str,
) {
    let use_u64 = labels.len() > 32 && labels.len() <= 64;
    let repr = if use_u64 { "u64" } else { "u32" };
    writeln!(out, "{indent}/// Generated from WIT flags `{wit_name}`.").unwrap();
    writeln!(
        out,
        "{indent}#[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::default::Default, ::core::cmp::PartialEq, ::core::cmp::Eq, ::core::hash::Hash{serde_attr})]"
    )
    .unwrap();
    writeln!(out, "{indent}pub struct {rust_name}(pub {repr});").unwrap();
    writeln!(out, "{indent}impl {rust_name} {{").unwrap();
    for (i, label) in labels
        .iter()
        .enumerate()
        .take(if use_u64 { 64 } else { 32 })
    {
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

    writeln!(
        out,
        "{indent}impl ::core::convert::TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
    writeln!(
        out,
        "{indent}    fn try_from(__wtime_val: {prefix}::ComponentVal) -> ::core::result::Result<Self, {prefix}::ComponentError> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        let {prefix}::ComponentVal::Flags(__wtime_words) = __wtime_val else {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected ComponentVal::Flags for {wit_name}\"));"
    )
    .unwrap();
    writeln!(out, "{indent}        }};").unwrap();
    if use_u64 {
        writeln!(
            out,
            "{indent}        let __wtime_lo = u64::from(__wtime_words.first().copied().unwrap_or(0));"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        let __wtime_hi = u64::from(__wtime_words.get(1).copied().unwrap_or(0));"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        ::core::result::Result::Ok(Self(__wtime_lo | (__wtime_hi << 32)))"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{indent}        ::core::result::Result::Ok(Self(__wtime_words.first().copied().unwrap_or(0)))"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();

    writeln!(
        out,
        "{indent}impl ::core::convert::From<{rust_name}> for {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    fn from(__wtime_v: {rust_name}) -> Self {{"
    )
    .unwrap();
    if use_u64 {
        writeln!(
            out,
            "{indent}        {prefix}::ComponentVal::Flags(::std::vec![__wtime_v.0 as u32, (__wtime_v.0 >> 32) as u32])"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{indent}        {prefix}::ComponentVal::flags_u32(__wtime_v.0)"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_record_lower_lift_impls(
    out: &mut String,
    rust_name: &str,
    fields: &[(String, ValType)],
    field_rust_names: &[String],
    offsets: &[u32],
    total_size: u32,
    total_align: u32,
    total_flat_len: usize,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    let field_rust_tys: Vec<String> = fields
        .iter()
        .map(|(_, fty)| rust_type_for_val(fty, current_mod, reg))
        .collect();

    // impl ComponentLower
    writeln!(
        out,
        "{indent}impl {prefix}::ComponentLower for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    const FLAT_LEN: usize = {total_flat_len};").unwrap();
    writeln!(out, "{indent}    const MEM_ALIGN: u32 = {total_align};").unwrap();
    writeln!(out, "{indent}    const MEM_SIZE: u32 = {total_size};").unwrap();
    writeln!(out, "{indent}    type FastScalar = i32;").unwrap();
    writeln!(out, "{indent}    type DirectCoreParams = ();").unwrap();
    writeln!(
        out,
        "{indent}    fn matches_val_type(__wtime_ty: &{prefix}::ValType) -> bool {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        let {prefix}::ValType::Record(__wtime_fields) = __wtime_ty else {{ return false; }};"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        if __wtime_fields.len() != {} {{ return false; }}",
        fields.len()
    )
    .unwrap();
    for (i, ((fname, _), rty)) in fields.iter().zip(&field_rust_tys).enumerate() {
        writeln!(
            out,
            "{indent}        if __wtime_fields[{i}].0 != {fname:?} || !<{rty} as {prefix}::ComponentLower>::matches_val_type(&__wtime_fields[{i}].1) {{ return false; }}"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        true").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(
        out,
        "{indent}    fn push_flat_types(__wtime_out: &mut {prefix}::FlatTypeBuf) {{"
    )
    .unwrap();
    for rty in &field_rust_tys {
        writeln!(
            out,
            "{indent}        <{rty} as {prefix}::ComponentLower>::push_flat_types(__wtime_out);"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn lower_flat<T>(").unwrap();
    writeln!(out, "{indent}        self,").unwrap();
    writeln!(
        out,
        "{indent}        __wtime_store: &mut {prefix}::StoreContextMut<'_, T>,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_opts: &{prefix}::NativeCanonOptions,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_realloc: ::core::option::Option<{prefix}::TypedFunc<(i32, i32, i32, i32), i32>>,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_out: &mut {prefix}::FlatValBuf,"
    )
    .unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<()> {{").unwrap();
    for rname in field_rust_names {
        writeln!(
            out,
            "{indent}        self.{rname}.lower_flat(__wtime_store, __wtime_opts, __wtime_realloc, __wtime_out)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        ::core::result::Result::Ok(())").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn store_mem<T>(").unwrap();
    writeln!(out, "{indent}        self,").unwrap();
    writeln!(
        out,
        "{indent}        __wtime_store: &mut {prefix}::StoreContextMut<'_, T>,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_opts: &{prefix}::NativeCanonOptions,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_realloc: ::core::option::Option<{prefix}::TypedFunc<(i32, i32, i32, i32), i32>>,"
    )
    .unwrap();
    writeln!(out, "{indent}        __wtime_ptr: u32,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<()> {{").unwrap();
    writeln!(
        out,
        "{indent}        if !__wtime_ptr.is_multiple_of(Self::MEM_ALIGN) {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            return ::core::result::Result::Err({prefix}::component_err({prefix}::ComponentError::canon(\"unaligned record pointer\")));"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    for (rname, &off) in field_rust_names.iter().zip(offsets) {
        writeln!(
            out,
            "{indent}        let __wtime_field_ptr = __wtime_ptr.checked_add({off}).ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"record field pointer overflow\")))?;"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        self.{rname}.store_mem(__wtime_store, __wtime_opts, __wtime_realloc, __wtime_field_ptr)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        ::core::result::Result::Ok(())").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn collect_guest_allocs(").unwrap();
    writeln!(out, "{indent}        &self,").unwrap();
    writeln!(
        out,
        "{indent}        __wtime_opts: &{prefix}::NativeCanonOptions,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_out: &mut ::std::vec::Vec<(u32, u32)>,"
    )
    .unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<()> {{").unwrap();
    for rname in field_rust_names {
        writeln!(
            out,
            "{indent}        self.{rname}.collect_guest_allocs(__wtime_opts, __wtime_out)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        ::core::result::Result::Ok(())").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();

    // impl ComponentLift
    writeln!(
        out,
        "{indent}impl {prefix}::ComponentLift for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    const FLAT_LEN: usize = {total_flat_len};").unwrap();
    writeln!(out, "{indent}    const MEM_ALIGN: u32 = {total_align};").unwrap();
    writeln!(out, "{indent}    const MEM_SIZE: u32 = {total_size};").unwrap();
    if total_flat_len == 1 && fields.len() == 1 {
        let f0_ty = &field_rust_tys[0];
        writeln!(
            out,
            "{indent}    type CoreResult = <{f0_ty} as {prefix}::ComponentLift>::CoreResult;"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    type CoreResult = i32;").unwrap();
    }
    writeln!(
        out,
        "{indent}    fn matches_val_type(__wtime_ty: &{prefix}::ValType) -> bool {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        let {prefix}::ValType::Record(__wtime_fields) = __wtime_ty else {{ return false; }};"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        if __wtime_fields.len() != {} {{ return false; }}",
        fields.len()
    )
    .unwrap();
    for (i, ((fname, _), rty)) in fields.iter().zip(&field_rust_tys).enumerate() {
        writeln!(
            out,
            "{indent}        if __wtime_fields[{i}].0 != {fname:?} || !<{rty} as {prefix}::ComponentLift>::matches_val_type(&__wtime_fields[{i}].1) {{ return false; }}"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        true").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn lift_core_result<T>(").unwrap();
    writeln!(
        out,
        "{indent}        __wtime_store: {prefix}::StoreContext<'_, T>,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_opts: &{prefix}::NativeCanonOptions,"
    )
    .unwrap();
    writeln!(out, "{indent}        __wtime_raw: Self::CoreResult,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<Self> {{").unwrap();
    if total_flat_len == 1 && fields.len() == 1 {
        let f0_name = &field_rust_names[0];
        let f0_ty = &field_rust_tys[0];
        writeln!(
            out,
            "{indent}        let __wtime_f_0 = <{f0_ty} as {prefix}::ComponentLift>::lift_core_result(__wtime_store, __wtime_opts, __wtime_raw)?;"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        ::core::result::Result::Ok(Self {{ {f0_name}: __wtime_f_0 }})"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{indent}        Self::load_mem(__wtime_store, __wtime_opts, __wtime_raw as u32)"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn load_mem<T>(").unwrap();
    writeln!(
        out,
        "{indent}        __wtime_store: {prefix}::StoreContext<'_, T>,"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        __wtime_opts: &{prefix}::NativeCanonOptions,"
    )
    .unwrap();
    writeln!(out, "{indent}        __wtime_ptr: u32,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<Self> {{").unwrap();
    writeln!(
        out,
        "{indent}        if !__wtime_ptr.is_multiple_of(Self::MEM_ALIGN) {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            return ::core::result::Result::Err({prefix}::component_err({prefix}::ComponentError::canon(\"unaligned record pointer\")));"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    for (idx, (rty, &off)) in field_rust_tys.iter().zip(offsets).enumerate() {
        writeln!(
            out,
            "{indent}        let __wtime_field_ptr = __wtime_ptr.checked_add({off}).ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"record field pointer overflow\")))?;"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        let __wtime_f_{idx} = <{rty} as {prefix}::ComponentLift>::load_mem(__wtime_store, __wtime_opts, __wtime_field_ptr)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        ::core::result::Result::Ok(Self {{").unwrap();
    for (idx, rname) in field_rust_names.iter().enumerate() {
        writeln!(out, "{indent}            {rname}: __wtime_f_{idx},").unwrap();
    }
    writeln!(out, "{indent}        }})").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
}

fn emit_type_registrations(
    out: &mut String,
    types: &BTreeMap<String, ComponentType>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    for (wit_tname, ct) in types {
        match ct {
            ComponentType::Val(vt) => {
                let vt_expr = valtype_expr(vt, reg, prefix);
                writeln!(
                    out,
                    "{indent}    __wtime_target.ty({wit_tname:?}, {prefix}::ComponentType::Val({vt_expr}));"
                )
                .unwrap();
            }
            ComponentType::Resource(id) => {
                let det_id = reg.deterministic_resource_id(*id);
                writeln!(
                    out,
                    "{indent}    __wtime_target.resource({wit_tname:?}, {prefix}::ResourceTypeId({det_id}), {prefix}::NativeResourceDestructor::None)?;"
                )
                .unwrap();
            }
            _ => {}
        }
    }
}

fn emit_type_only_linker_fn(
    out: &mut String,
    linker_fn_name: &str,
    interface_key: Option<&str>,
    types: &BTreeMap<String, ComponentType>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    writeln!(
        out,
        "{indent}/// Registers all named types and resources from this interface onto `linker`."
    )
    .unwrap();
    writeln!(out, "{indent}pub fn {linker_fn_name}<T: 'static>(").unwrap();
    writeln!(
        out,
        "{indent}    linker: &mut {prefix}::NativeComponentLinker<T>,"
    )
    .unwrap();
    writeln!(out, "{indent}) -> {prefix}::Result<()> {{").unwrap();
    if let Some(key) = interface_key {
        writeln!(
            out,
            "{indent}    let __wtime_target = linker.instance({key:?});"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    let __wtime_target = linker;").unwrap();
    }
    emit_type_registrations(out, types, reg, prefix, indent);
    writeln!(out, "{indent}    ::core::result::Result::Ok(())").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_host_trait_and_linker(
    out: &mut String,
    trait_name: &str,
    linker_fn_name: &str,
    interface_key: Option<&str>,
    types: &BTreeMap<String, ComponentType>,
    funcs: &BTreeMap<String, ComponentFuncType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    let method_names = assign_unique_method_names(funcs.keys());

    writeln!(
        out,
        "{indent}/// Host implementation trait for imported functions."
    )
    .unwrap();
    writeln!(out, "{indent}pub trait {trait_name} {{").unwrap();
    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let param_idents = assign_unique_param_idents(&fty.params, &["self"]);
        let params_sig = format_param_sig_with_idents(&fty.params, &param_idents, current_mod, reg);
        let ret_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
        writeln!(
            out,
            "{indent}    /// Host callback for WIT function `{wit_fname}`."
        )
        .unwrap();
        if params_sig.is_empty() {
            writeln!(out, "{indent}    fn {mname}(&mut self) -> {ret_ty};").unwrap();
        } else {
            writeln!(
                out,
                "{indent}    fn {mname}(&mut self, {params_sig}) -> {ret_ty};"
            )
            .unwrap();
        }
    }
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "{indent}/// Registers every imported type, resource, and function from [`{trait_name}`] onto `linker`."
    )
    .unwrap();
    writeln!(out, "{indent}pub fn {linker_fn_name}<T, F>(").unwrap();
    writeln!(
        out,
        "{indent}    linker: &mut {prefix}::NativeComponentLinker<T>,"
    )
    .unwrap();
    writeln!(out, "{indent}    get_host: F,").unwrap();
    writeln!(out, "{indent}) -> {prefix}::Result<()>").unwrap();
    writeln!(out, "{indent}where").unwrap();
    writeln!(out, "{indent}    T: ::core::marker::Send + 'static,").unwrap();
    writeln!(
        out,
        "{indent}    F: for<'h> Fn(&'h mut T) -> &'h mut (dyn {trait_name} + 'h) + ::core::marker::Send + ::core::marker::Sync + ::core::clone::Clone + 'static,"
    )
    .unwrap();
    writeln!(out, "{indent}{{").unwrap();

    if let Some(key) = interface_key {
        writeln!(
            out,
            "{indent}    let __wtime_target = linker.instance({key:?});"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    let __wtime_target = linker;").unwrap();
    }

    emit_type_registrations(out, types, reg, prefix, indent);

    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let func_ty_expr = component_func_type_expr(fty, reg, prefix);
        writeln!(out, "{indent}    {{").unwrap();
        writeln!(
            out,
            "{indent}        let __wtime_get_host = ::core::clone::Clone::clone(&get_host);"
        )
        .unwrap();
        writeln!(out, "{indent}        __wtime_target.func(").unwrap();
        writeln!(out, "{indent}            {wit_fname:?},").unwrap();
        writeln!(out, "{indent}            {func_ty_expr},").unwrap();
        writeln!(
            out,
            "{indent}            move |__wtime_ctx, __wtime_args| {{"
        )
        .unwrap();
        let mut arg_vars = Vec::with_capacity(fty.params.len());
        for (i, (_, pty)) in fty.params.iter().enumerate() {
            writeln!(
                out,
                "{indent}                let __wtime_raw_arg_{i} = __wtime_args.get({i}).cloned().ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"missing argument {i} for '{wit_fname}'\")))?;"
            )
            .unwrap();
            let conv = val_to_rust_expr(
                &format!("__wtime_raw_arg_{i}"),
                pty,
                current_mod,
                reg,
                prefix,
            );
            writeln!(
                out,
                "{indent}                let __wtime_arg_{i} = (|| -> ::core::result::Result<_, {prefix}::ComponentError> {{ ::core::result::Result::Ok({conv}) }})().map_err({prefix}::component_err)?;"
            )
            .unwrap();
            arg_vars.push(format!("__wtime_arg_{i}"));
        }
        writeln!(
            out,
            "{indent}                let __wtime_host = __wtime_get_host(__wtime_ctx.data_mut());"
        )
        .unwrap();
        let call_args = arg_vars.join(", ");
        match &fty.result {
            None => {
                writeln!(
                    out,
                    "{indent}                __wtime_host.{mname}({call_args});"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}                ::core::result::Result::Ok(::core::option::Option::None)"
                )
                .unwrap();
            }
            Some(rty) => {
                writeln!(
                    out,
                    "{indent}                let __wtime_res = __wtime_host.{mname}({call_args});"
                )
                .unwrap();
                let lowered = rust_to_val_expr("__wtime_res", rty, reg, prefix);
                writeln!(
                    out,
                    "{indent}                ::core::result::Result::Ok(::core::option::Option::Some({lowered}))"
                )
                .unwrap();
            }
        }
        writeln!(out, "{indent}            }},").unwrap();
        writeln!(out, "{indent}        )?;").unwrap();
        writeln!(out, "{indent}    }}").unwrap();
    }

    writeln!(out, "{indent}    ::core::result::Result::Ok(())").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_async_host_trait_and_linker(
    out: &mut String,
    trait_name: &str,
    linker_fn_name: &str,
    interface_key: Option<&str>,
    types: &BTreeMap<String, ComponentType>,
    funcs: &BTreeMap<String, ComponentFuncType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    let method_names = assign_unique_method_names(funcs.keys());

    writeln!(
        out,
        "{indent}/// Asynchronous host implementation trait for imported functions."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}pub trait {trait_name}: ::core::marker::Send {{"
    )
    .unwrap();
    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let param_idents = assign_unique_param_idents(&fty.params, &["self"]);
        let params_sig = format_param_sig_with_idents(&fty.params, &param_idents, current_mod, reg);
        let ret_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
        writeln!(
            out,
            "{indent}    /// Async host callback for WIT function `{wit_fname}`."
        )
        .unwrap();
        if params_sig.is_empty() {
            writeln!(
                out,
                "{indent}    fn {mname}<'a>(&'a mut self) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = {ret_ty}> + ::core::marker::Send + 'a>>;"
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "{indent}    fn {mname}<'a>(&'a mut self, {params_sig}) -> ::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = {ret_ty}> + ::core::marker::Send + 'a>>;"
            )
            .unwrap();
        }
    }
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "{indent}/// Registers every imported type, resource, and function from [`{trait_name}`] onto `linker` using async host callbacks."
    )
    .unwrap();
    writeln!(out, "{indent}pub fn {linker_fn_name}<T, F>(").unwrap();
    writeln!(
        out,
        "{indent}    linker: &mut {prefix}::NativeComponentLinker<T>,"
    )
    .unwrap();
    writeln!(out, "{indent}    get_host: F,").unwrap();
    writeln!(out, "{indent}) -> {prefix}::Result<()>").unwrap();
    writeln!(out, "{indent}where").unwrap();
    writeln!(out, "{indent}    T: ::core::marker::Send + 'static,").unwrap();
    writeln!(
        out,
        "{indent}    F: for<'h> Fn(&'h mut T) -> &'h mut (dyn {trait_name} + 'h) + ::core::marker::Send + ::core::marker::Sync + ::core::clone::Clone + 'static,"
    )
    .unwrap();
    writeln!(out, "{indent}{{").unwrap();

    if let Some(key) = interface_key {
        writeln!(
            out,
            "{indent}    let __wtime_target = linker.instance({key:?});"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    let __wtime_target = linker;").unwrap();
    }

    emit_type_registrations(out, types, reg, prefix, indent);

    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let func_ty_expr = component_func_type_expr(fty, reg, prefix);
        writeln!(out, "{indent}    {{").unwrap();
        writeln!(
            out,
            "{indent}        let __wtime_get_host = ::core::clone::Clone::clone(&get_host);"
        )
        .unwrap();
        writeln!(out, "{indent}        __wtime_target.func_async(").unwrap();
        writeln!(out, "{indent}            {wit_fname:?},").unwrap();
        writeln!(out, "{indent}            {func_ty_expr},").unwrap();
        writeln!(
            out,
            "{indent}            move |mut __wtime_ctx, __wtime_args| {{"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}                let __wtime_get_host = ::core::clone::Clone::clone(&__wtime_get_host);"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}                ::std::boxed::Box::pin(async move {{"
        )
        .unwrap();
        let mut arg_vars = Vec::with_capacity(fty.params.len());
        for (i, (_, pty)) in fty.params.iter().enumerate() {
            writeln!(
                out,
                "{indent}                    let __wtime_raw_arg_{i} = __wtime_args.get({i}).cloned().ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"missing argument {i} for '{wit_fname}'\")))?;"
            )
            .unwrap();
            let conv = val_to_rust_expr(
                &format!("__wtime_raw_arg_{i}"),
                pty,
                current_mod,
                reg,
                prefix,
            );
            writeln!(
                out,
                "{indent}                    let __wtime_arg_{i} = (|| -> ::core::result::Result<_, {prefix}::ComponentError> {{ ::core::result::Result::Ok({conv}) }})().map_err({prefix}::component_err)?;"
            )
            .unwrap();
            arg_vars.push(format!("__wtime_arg_{i}"));
        }
        let call_args = arg_vars.join(", ");
        match &fty.result {
            None => {
                writeln!(out, "{indent}                    {{").unwrap();
                writeln!(
                    out,
                    "{indent}                        let __wtime_host = __wtime_get_host(__wtime_ctx.data_mut());"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}                        __wtime_host.{mname}({call_args}).await;"
                )
                .unwrap();
                writeln!(out, "{indent}                    }}").unwrap();
                writeln!(
                    out,
                    "{indent}                    ::core::result::Result::Ok((__wtime_ctx, ::core::option::Option::None))"
                )
                .unwrap();
            }
            Some(rty) => {
                writeln!(out, "{indent}                    let __wtime_res = {{").unwrap();
                writeln!(
                    out,
                    "{indent}                        let __wtime_host = __wtime_get_host(__wtime_ctx.data_mut());"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}                        __wtime_host.{mname}({call_args}).await"
                )
                .unwrap();
                writeln!(out, "{indent}                    }};").unwrap();
                let lowered = rust_to_val_expr("__wtime_res", rty, reg, prefix);
                writeln!(
                    out,
                    "{indent}                    ::core::result::Result::Ok((__wtime_ctx, ::core::option::Option::Some({lowered})))"
                )
                .unwrap();
            }
        }
        writeln!(out, "{indent}                }})").unwrap();
        writeln!(out, "{indent}            }},").unwrap();
        writeln!(out, "{indent}        )?;").unwrap();
        writeln!(out, "{indent}    }}").unwrap();
    }

    writeln!(out, "{indent}    ::core::result::Result::Ok(())").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

struct ExportMethodSlot<'a> {
    wit_fname: &'a str,
    fty: &'a ComponentFuncType,
    sync_method: String,
    async_method: Option<String>,
    typed_field: Option<(String, String, String)>, // (field_ident, p_ty, r_ty)
}

fn emit_world_bindings(
    out: &mut String,
    world_name: &str,
    imports: &BTreeMap<String, ComponentType>,
    exports: &BTreeMap<String, ComponentType>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
) {
    let prefix = opts.module_prefix.trim();
    let world_struct = to_upper_camel_ident(world_name);

    // 1) World-level imported functions and standalone types/resources (if any).
    let world_import_funcs: BTreeMap<String, ComponentFuncType> = imports
        .iter()
        .filter_map(|(name, ct)| match ct {
            ComponentType::Func(f) => Some((name.clone(), f.clone())),
            _ => None,
        })
        .collect();
    let world_import_types: BTreeMap<String, ComponentType> = imports
        .iter()
        .filter_map(|(name, ct)| match ct {
            ComponentType::Val(_) | ComponentType::Resource(_) => Some((name.clone(), ct.clone())),
            _ => None,
        })
        .collect();

    if !world_import_funcs.is_empty() || !world_import_types.is_empty() {
        let imports_mod = to_snake_ident(&format!("{world_name}-imports"));
        writeln!(
            out,
            "/// World-level host imports for WIT world `{world_name}`."
        )
        .unwrap();
        writeln!(
            out,
            "#[allow(dead_code, unused_imports, unused_variables, clippy::all)]"
        )
        .unwrap();
        writeln!(out, "pub mod {imports_mod} {{").unwrap();
        if !world_import_funcs.is_empty() {
            let has_async = opts.async_imports || world_import_funcs.values().any(|f| f.is_async);
            emit_host_trait_and_linker(
                out,
                "Host",
                "add_to_linker",
                None,
                &world_import_types,
                &world_import_funcs,
                Some(&imports_mod),
                reg,
                prefix,
                "    ",
            );
            if has_async {
                emit_async_host_trait_and_linker(
                    out,
                    "AsyncHost",
                    "add_to_linker_async",
                    None,
                    &world_import_types,
                    &world_import_funcs,
                    Some(&imports_mod),
                    reg,
                    prefix,
                    "    ",
                );
            }
        } else {
            emit_type_only_linker_fn(
                out,
                "add_to_linker",
                None,
                &world_import_types,
                reg,
                prefix,
                "    ",
            );
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }

    // 2) Partition world exports into top-level funcs and exported interfaces.
    let mut top_export_funcs: Vec<(&str, &ComponentFuncType)> = Vec::new();
    let mut export_ifaces: Vec<(&str, &InstanceType)> = Vec::new();
    for (name, ct) in exports {
        match ct {
            ComponentType::Func(f) => top_export_funcs.push((name.as_str(), f)),
            ComponentType::Instance(i) => export_ifaces.push((name.as_str(), i)),
            _ => {}
        }
    }

    // Shared method/field/type allocators for this world so NO two methods, accessors, async
    // companions, or struct fields can ever collide!
    let mut used_world_methods: BTreeSet<String> = BTreeSet::new();
    used_world_methods.insert("instantiate".to_owned());
    used_world_methods.insert("instance".to_owned());

    let mut used_world_fields: BTreeSet<String> = BTreeSet::new();
    used_world_fields.insert("instance".to_owned());

    let mut used_iface_structs: BTreeSet<String> = BTreeSet::new();

    // Emit pre-bound sub-structs for exported interfaces.
    struct ExportIfaceSpec<'a> {
        iface_key: &'a str,
        field_name: String,
        accessor_name: String,
        struct_name: String,
        ref_struct_name: String,
        slots: Vec<ExportMethodSlot<'a>>,
    }
    let mut iface_specs: Vec<ExportIfaceSpec<'_>> = Vec::new();

    for &(iface_key, iface) in &export_ifaces {
        let local_snake = to_module_ident(iface_key);
        let local_camel = to_upper_camel_ident(strip_raw_prefix(&local_snake));
        let struct_name = alloc_unique_ident(
            &format!("{world_struct}{local_camel}Exports"),
            &mut used_iface_structs,
        );
        let ref_struct_name = format!("{struct_name}Ref");
        let field_name = alloc_unique_ident(
            &format!("exports_{}", strip_raw_prefix(&local_snake)),
            &mut used_world_fields,
        );
        let accessor_name = if used_world_methods.insert(local_snake.clone()) {
            local_snake.clone()
        } else {
            alloc_unique_ident(
                &format!("export_{}", strip_raw_prefix(&local_snake)),
                &mut used_world_methods,
            )
        };

        // Allocate sync + async companion method names in ONE shared scope for this interface ref!
        let mut used_iface_methods: BTreeSet<String> = BTreeSet::new();
        let mut used_iface_fields: BTreeSet<String> = BTreeSet::new();
        let mut sync_names: Vec<(&str, &ComponentFuncType, String)> = Vec::new();
        for (wit_fname, fty) in &iface.funcs {
            let base = wit_func_to_rust_method(wit_fname);
            let mname = alloc_unique_ident(&base, &mut used_iface_methods);
            sync_names.push((wit_fname.as_str(), fty, mname));
        }

        let mut slots: Vec<ExportMethodSlot<'_>> = Vec::with_capacity(sync_names.len());
        for (wit_fname, fty, sync_method) in sync_names {
            let async_method = if fty.is_async || opts.async_exports {
                let async_base = format!("{}_async", strip_raw_prefix(&sync_method));
                Some(alloc_unique_ident(&async_base, &mut used_iface_methods))
            } else {
                None
            };
            let typed_field = typed_func_signature(fty, None, reg).map(|(p_ty, r_ty)| {
                let field_ident = alloc_unique_ident(
                    &format!("fn_{}", strip_raw_prefix(&sync_method)),
                    &mut used_iface_fields,
                );
                (field_ident, p_ty, r_ty)
            });
            slots.push(ExportMethodSlot {
                wit_fname,
                fty,
                sync_method,
                async_method,
                typed_field,
            });
        }

        writeln!(
            out,
            "/// Pre-bound typed handles for exported interface `{iface_key}` on `{world_struct}`."
        )
        .unwrap();
        writeln!(out, "#[allow(dead_code, clippy::all)]").unwrap();
        writeln!(out, "pub struct {struct_name} {{").unwrap();
        for slot in &slots {
            if let Some((field_ident, p_ty, r_ty)) = &slot.typed_field {
                writeln!(
                    out,
                    "    {field_ident}: ::core::option::Option<{prefix}::TypedComponentFunc<{p_ty}, {r_ty}>>,"
                )
                .unwrap();
            }
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        writeln!(
            out,
            "/// Borrowed accessor for exported interface `{iface_key}` on `{world_struct}`."
        )
        .unwrap();
        writeln!(out, "#[allow(dead_code, clippy::all)]").unwrap();
        writeln!(out, "pub struct {ref_struct_name}<'a, T> {{").unwrap();
        writeln!(
            out,
            "    instance: &'a {prefix}::NativeComponentInstance<T>,"
        )
        .unwrap();
        writeln!(out, "    funcs: &'a {struct_name},").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        writeln!(out, "#[allow(dead_code, unused_variables, clippy::all)]").unwrap();
        writeln!(
            out,
            "impl<'a, T: ::core::marker::Send + 'static> {ref_struct_name}<'a, T> {{"
        )
        .unwrap();
        for slot in &slots {
            emit_export_method(
                out,
                slot.wit_fname,
                &slot.sync_method,
                slot.async_method.as_deref(),
                slot.fty,
                Some(iface_key),
                slot.typed_field
                    .as_ref()
                    .map(|(fi, _, _)| format!("self.funcs.{fi}")),
                None,
                reg,
                opts,
                "    ",
            );
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        iface_specs.push(ExportIfaceSpec {
            iface_key,
            field_name,
            accessor_name,
            struct_name,
            ref_struct_name,
            slots,
        });
    }

    // Allocate top-level export sync methods, then async companion methods in the SAME
    // `used_world_methods` scope so `export instance: func()`, `export request: async func()`,
    // `export request-async: func()`, and interface accessors NEVER collide!
    let mut top_sync_names: Vec<(&str, &ComponentFuncType, String)> = Vec::new();
    for &(wit_fname, fty) in &top_export_funcs {
        let base = wit_func_to_rust_method(wit_fname);
        let mname = alloc_unique_ident(&base, &mut used_world_methods);
        top_sync_names.push((wit_fname, fty, mname));
    }

    let mut top_slots: Vec<ExportMethodSlot<'_>> = Vec::with_capacity(top_sync_names.len());
    for (wit_fname, fty, sync_method) in top_sync_names {
        let async_method = if fty.is_async || opts.async_exports {
            let async_base = format!("{}_async", strip_raw_prefix(&sync_method));
            Some(alloc_unique_ident(&async_base, &mut used_world_methods))
        } else {
            None
        };
        let typed_field = typed_func_signature(fty, None, reg).map(|(p_ty, r_ty)| {
            let field_ident = alloc_unique_ident(
                &format!("fn_{}", strip_raw_prefix(&sync_method)),
                &mut used_world_fields,
            );
            (field_ident, p_ty, r_ty)
        });
        top_slots.push(ExportMethodSlot {
            wit_fname,
            fty,
            sync_method,
            async_method,
            typed_field,
        });
    }

    // Emit World Struct
    writeln!(
        out,
        "/// Strongly-typed instantiated wrapper for WIT world `{world_name}`."
    )
    .unwrap();
    writeln!(out, "#[allow(dead_code, clippy::all)]").unwrap();
    writeln!(out, "pub struct {world_struct}<T> {{").unwrap();
    writeln!(out, "    instance: {prefix}::NativeComponentInstance<T>,").unwrap();
    for slot in &top_slots {
        if let Some((field_ident, p_ty, r_ty)) = &slot.typed_field {
            writeln!(
                out,
                "    {field_ident}: ::core::option::Option<{prefix}::TypedComponentFunc<{p_ty}, {r_ty}>>,"
            )
            .unwrap();
        }
    }
    for spec in &iface_specs {
        writeln!(out, "    {}: {},", spec.field_name, spec.struct_name).unwrap();
    }
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();

    writeln!(out, "#[allow(dead_code, unused_variables, clippy::all)]").unwrap();
    writeln!(
        out,
        "impl<T: ::core::marker::Send + 'static> {world_struct}<T> {{"
    )
    .unwrap();
    writeln!(
        out,
        "    /// Instantiates `component` using `linker` and pre-binds all eligible zero-allocation `TypedComponentFunc` handles."
    )
    .unwrap();
    writeln!(out, "    pub fn instantiate(").unwrap();
    writeln!(out, "        store: &mut {prefix}::Store<T>,").unwrap();
    writeln!(out, "        component: &{prefix}::NativeComponent,").unwrap();
    writeln!(out, "        linker: &{prefix}::NativeComponentLinker<T>,").unwrap();
    writeln!(out, "    ) -> {prefix}::Result<Self> {{").unwrap();
    writeln!(
        out,
        "        let instance = linker.instantiate(&mut *store, component)?;"
    )
    .unwrap();
    for slot in &top_slots {
        if let Some((field_ident, p_ty, r_ty)) = &slot.typed_field {
            writeln!(
                out,
                "        let {field_ident} = instance.get_typed_func::<{p_ty}, {r_ty}>(&*store, {:?}).ok();",
                slot.wit_fname
            )
            .unwrap();
        }
    }
    for spec in &iface_specs {
        writeln!(
            out,
            "        let {} = {} {{",
            spec.field_name, spec.struct_name
        )
        .unwrap();
        for slot in &spec.slots {
            if let Some((field_ident, p_ty, r_ty)) = &slot.typed_field {
                writeln!(
                    out,
                    "            {field_ident}: instance.get_interface_typed_func::<{p_ty}, {r_ty}>(&*store, {:?}, {:?}).ok(),",
                    spec.iface_key, slot.wit_fname
                )
                .unwrap();
            }
        }
        writeln!(out, "        }};").unwrap();
    }
    writeln!(out, "        ::core::result::Result::Ok(Self {{").unwrap();
    writeln!(out, "            instance,").unwrap();
    for slot in &top_slots {
        if let Some((field_ident, _, _)) = &slot.typed_field {
            writeln!(out, "            {field_ident},").unwrap();
        }
    }
    for spec in &iface_specs {
        writeln!(out, "            {},", spec.field_name).unwrap();
    }
    writeln!(out, "        }})").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "    /// Returns the underlying [`{prefix}::NativeComponentInstance`]."
    )
    .unwrap();
    writeln!(
        out,
        "    pub fn instance(&self) -> &{prefix}::NativeComponentInstance<T> {{"
    )
    .unwrap();
    writeln!(out, "        &self.instance").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out).unwrap();

    // Accessor methods for exported interfaces.
    for spec in &iface_specs {
        writeln!(
            out,
            "    /// Returns a typed accessor for the exported interface `{}`.",
            spec.iface_key
        )
        .unwrap();
        writeln!(
            out,
            "    pub fn {}(&self) -> {}<'_, T> {{",
            spec.accessor_name, spec.ref_struct_name
        )
        .unwrap();
        writeln!(out, "        {} {{", spec.ref_struct_name).unwrap();
        writeln!(out, "            instance: &self.instance,").unwrap();
        writeln!(out, "            funcs: &self.{},", spec.field_name).unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out).unwrap();
    }

    // Exported top-level methods.
    for slot in &top_slots {
        emit_export_method(
            out,
            slot.wit_fname,
            &slot.sync_method,
            slot.async_method.as_deref(),
            slot.fty,
            None,
            slot.typed_field
                .as_ref()
                .map(|(fi, _, _)| format!("self.{fi}")),
            None,
            reg,
            opts,
            "    ",
        );
    }

    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_export_method(
    out: &mut String,
    wit_fname: &str,
    method_name: &str,
    async_method_name: Option<&str>,
    fty: &ComponentFuncType,
    interface_key: Option<&str>,
    typed_field_expr: Option<String>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) {
    let prefix = opts.module_prefix.trim();
    let param_idents = assign_unique_param_idents(&fty.params, &["self", "store"]);
    let params_sig = format_param_sig_with_idents(&fty.params, &param_idents, current_mod, reg);
    let ret_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);

    // Sync method
    writeln!(
        out,
        "{indent}/// Invokes exported WIT function `{wit_fname}` synchronously."
    )
    .unwrap();
    if params_sig.is_empty() {
        writeln!(
            out,
            "{indent}pub fn {method_name}(&self, store: &mut {prefix}::Store<T>) -> {prefix}::Result<{ret_ty}> {{"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{indent}pub fn {method_name}(&self, store: &mut {prefix}::Store<T>, {params_sig}) -> {prefix}::Result<{ret_ty}> {{"
        )
        .unwrap();
    }

    if let Some(tf_expr) = &typed_field_expr {
        let arg_tuple = format_typed_call_arg(&param_idents);
        writeln!(
            out,
            "{indent}    if let ::core::option::Option::Some(ref __wtime_tf) = {tf_expr} {{"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        return __wtime_tf.call(store, {arg_tuple});"
        )
        .unwrap();
        writeln!(out, "{indent}    }}").unwrap();
    }
    emit_dynamic_arg_lowering(out, &fty.params, &param_idents, reg, prefix, indent);
    match interface_key {
        Some(ikey) => {
            writeln!(
                out,
                "{indent}    let __wtime_raw_ret = self.instance.call_interface(store, {ikey:?}, {wit_fname:?}, &__wtime_args)?;"
            )
            .unwrap();
        }
        None => {
            writeln!(
                out,
                "{indent}    let __wtime_raw_ret = self.instance.call(store, {wit_fname:?}, &__wtime_args)?;"
            )
            .unwrap();
        }
    }
    emit_dynamic_ret_lifting(
        out,
        wit_fname,
        fty.result.as_ref(),
        current_mod,
        reg,
        prefix,
        indent,
    );
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    // Async method when async function or --async-exports
    if let Some(async_method) = async_method_name {
        writeln!(
            out,
            "{indent}/// Invokes exported WIT function `{wit_fname}` asynchronously on a managed guest fiber."
        )
        .unwrap();
        if params_sig.is_empty() {
            writeln!(
                out,
                "{indent}pub async fn {async_method}(&self, store: &mut {prefix}::Store<T>) -> {prefix}::Result<{ret_ty}> {{"
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "{indent}pub async fn {async_method}(&self, store: &mut {prefix}::Store<T>, {params_sig}) -> {prefix}::Result<{ret_ty}> {{"
            )
            .unwrap();
        }
        if let Some(tf_expr) = &typed_field_expr {
            let arg_tuple = format_typed_call_arg(&param_idents);
            writeln!(
                out,
                "{indent}    if let ::core::option::Option::Some(ref __wtime_tf) = {tf_expr} {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        return __wtime_tf.call_async(store, {arg_tuple}).await;"
            )
            .unwrap();
            writeln!(out, "{indent}    }}").unwrap();
        }
        emit_dynamic_arg_lowering(out, &fty.params, &param_idents, reg, prefix, indent);
        match interface_key {
            Some(ikey) => {
                writeln!(
                    out,
                    "{indent}    let __wtime_raw_ret = self.instance.call_interface_async(store, {ikey:?}, {wit_fname:?}, &__wtime_args).await?;"
                )
                .unwrap();
            }
            None => {
                writeln!(
                    out,
                    "{indent}    let __wtime_raw_ret = self.instance.call_async(store, {wit_fname:?}, &__wtime_args).await?;"
                )
                .unwrap();
            }
        }
        emit_dynamic_ret_lifting(
            out,
            wit_fname,
            fty.result.as_ref(),
            current_mod,
            reg,
            prefix,
            indent,
        );
        writeln!(out, "{indent}}}").unwrap();
        writeln!(out).unwrap();
    }
}

fn emit_dynamic_arg_lowering(
    out: &mut String,
    params: &[(String, ValType)],
    param_idents: &[String],
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    if params.is_empty() {
        writeln!(
            out,
            "{indent}    let __wtime_args: [{prefix}::ComponentVal; 0] = [];"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    let __wtime_args = [").unwrap();
        for ((_, pty), ident) in params.iter().zip(param_idents) {
            let expr = rust_to_val_expr(ident, pty, reg, prefix);
            writeln!(out, "{indent}        {expr},").unwrap();
        }
        writeln!(out, "{indent}    ];").unwrap();
    }
}

fn emit_dynamic_ret_lifting(
    out: &mut String,
    wit_fname: &str,
    result: Option<&ValType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    match result {
        None => {
            writeln!(out, "{indent}    let _ = __wtime_raw_ret;").unwrap();
            writeln!(out, "{indent}    ::core::result::Result::Ok(())").unwrap();
        }
        Some(rty) => {
            writeln!(
                out,
                "{indent}    let __wtime_raw_val = __wtime_raw_ret.ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"missing return value from '{wit_fname}'\")))?;"
            )
            .unwrap();
            let conv = val_to_rust_expr("__wtime_raw_val", rty, current_mod, reg, prefix);
            writeln!(
                out,
                "{indent}    (|| -> ::core::result::Result<_, {prefix}::ComponentError> {{ ::core::result::Result::Ok({conv}) }})().map_err({prefix}::component_err)"
            )
            .unwrap();
        }
    }
}

// -----------------------------------------------------------------------------
// Type & Expression Rendering Helpers
// -----------------------------------------------------------------------------

fn assign_unique_method_names<S: AsRef<str>>(
    wit_names: impl IntoIterator<Item = S>,
) -> BTreeMap<String, String> {
    let mut used = BTreeSet::new();
    let mut out = BTreeMap::new();
    for wname in wit_names {
        let wname = wname.as_ref();
        let base = wit_func_to_rust_method(wname);
        let candidate = alloc_unique_ident(&base, &mut used);
        out.insert(wname.to_owned(), candidate);
    }
    out
}

fn assign_unique_param_idents(params: &[(String, ValType)], reserved: &[&str]) -> Vec<String> {
    let mut used: BTreeSet<String> = reserved.iter().map(|s| (*s).to_owned()).collect();
    params
        .iter()
        .enumerate()
        .map(|(i, (pname, _))| {
            let base = if pname.is_empty() {
                format!("arg_{i}")
            } else {
                to_snake_ident(pname)
            };
            alloc_unique_ident(&base, &mut used)
        })
        .collect()
}

fn format_param_sig_with_idents(
    params: &[(String, ValType)],
    param_idents: &[String],
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
    params
        .iter()
        .zip(param_idents)
        .map(|((_, pty), ident)| {
            let ty = rust_type_for_val(pty, current_mod, reg);
            format!("{ident}: {ty}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_ret_type(
    result: Option<&ValType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
    match result {
        None => "()".to_owned(),
        Some(vt) => rust_type_for_val(vt, current_mod, reg),
    }
}

fn format_typed_call_arg(param_idents: &[String]) -> String {
    match param_idents.len() {
        0 => "()".to_owned(),
        1 => param_idents[0].clone(),
        _ => format!("({})", param_idents.join(", ")),
    }
}

/// Returns `true` iff `vt` is natively supported by `wtime_component_host::TypedComponentFunc`
/// without `ComponentVal` boxing.
fn is_typed_func_native_valtype(vt: &ValType) -> bool {
    match vt {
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
        | ValType::String => true,
        ValType::List(inner) => **inner == ValType::U8,
        ValType::Option(inner) => is_typed_func_native_valtype(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_none_or(is_typed_func_native_valtype)
                && err.as_deref().is_none_or(is_typed_func_native_valtype)
        }
        ValType::Tuple(elems) => {
            (1..=4).contains(&elems.len()) && elems.iter().all(is_typed_func_native_valtype)
        }
        _ => false,
    }
}

/// Returns `true` iff every field of a `record` supports `ComponentLower` + `ComponentLift`.
fn is_record_lower_lift_eligible(fields: &[(String, ValType)], reg: &TypeRegistry) -> bool {
    !fields.is_empty()
        && fields
            .iter()
            .all(|(_, fty)| is_val_lower_lift_eligible(fty, reg))
}

fn is_val_lower_lift_eligible(vt: &ValType, reg: &TypeRegistry) -> bool {
    if is_typed_func_native_valtype(vt) {
        return true;
    }
    match vt {
        ValType::Record(fields) => {
            reg.lookup_val(vt).is_some() && is_record_lower_lift_eligible(fields, reg)
        }
        ValType::Option(inner) => is_val_lower_lift_eligible(inner, reg),
        ValType::Result { ok, err } => {
            ok.as_deref()
                .is_none_or(|t| is_val_lower_lift_eligible(t, reg))
                && err
                    .as_deref()
                    .is_none_or(|t| is_val_lower_lift_eligible(t, reg))
        }
        ValType::Tuple(elems) => {
            (1..=4).contains(&elems.len())
                && elems.iter().all(|e| is_val_lower_lift_eligible(e, reg))
        }
        _ => false,
    }
}

/// Returns `Some((P_rust_type, R_rust_type))` when `fty` is a synchronous export eligible for
/// optional pre-bound `TypedComponentFunc<P, R>` dispatch.
fn typed_func_signature(
    fty: &ComponentFuncType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> Option<(String, String)> {
    if fty.is_async {
        return None;
    }
    if fty.params.len() > 4 {
        return None;
    }
    if !fty
        .params
        .iter()
        .all(|(_, t)| is_typed_func_native_valtype(t))
    {
        return None;
    }
    if !fty.result.as_ref().is_none_or(is_typed_func_native_valtype) {
        return None;
    }
    let p_ty = match fty.params.len() {
        0 => "()".to_owned(),
        1 => rust_type_for_val(&fty.params[0].1, current_mod, reg),
        _ => {
            let inner: Vec<String> = fty
                .params
                .iter()
                .map(|(_, t)| rust_type_for_val(t, current_mod, reg))
                .collect();
            format!("({})", inner.join(", "))
        }
    };
    let r_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
    Some((p_ty, r_ty))
}

pub(crate) fn is_serde_eligible(vt: &ValType) -> bool {
    match vt {
        ValType::Future(_) | ValType::Stream(_) => false,
        ValType::List(inner) | ValType::Option(inner) => is_serde_eligible(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_none_or(is_serde_eligible)
                && err.as_deref().is_none_or(is_serde_eligible)
        }
        ValType::Record(fields) => fields.iter().all(|(_, t)| is_serde_eligible(t)),
        ValType::Tuple(elems) => elems.iter().all(is_serde_eligible),
        ValType::Variant(cases) => cases
            .iter()
            .all(|c| c.ty.as_ref().is_none_or(is_serde_eligible)),
        _ => true,
    }
}

pub(crate) fn rust_type_for_val(
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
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
                rust_type_for_val(inner, current_mod, reg)
            )
        }
        ValType::Option(inner) => {
            format!(
                "::core::option::Option<{}>",
                rust_type_for_val(inner, current_mod, reg)
            )
        }
        ValType::Result { ok, err } => {
            let ok_ty = ok.as_deref().map_or_else(
                || "()".to_owned(),
                |t| rust_type_for_val(t, current_mod, reg),
            );
            let err_ty = err.as_deref().map_or_else(
                || "()".to_owned(),
                |t| rust_type_for_val(t, current_mod, reg),
            );
            format!("::core::result::Result<{ok_ty}, {err_ty}>")
        }
        ValType::Tuple(elems) => {
            if elems.len() == 1 {
                format!("({},)", rust_type_for_val(&elems[0], current_mod, reg))
            } else {
                let parts: Vec<String> = elems
                    .iter()
                    .map(|e| rust_type_for_val(e, current_mod, reg))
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
        ValType::Own(id) | ValType::Borrow(id) => {
            if let Some(origin) = reg.resources.get(id) {
                reg.path_for_origin(origin, current_mod)
            } else {
                "u32".to_owned()
            }
        }
        ValType::Future(inner) => {
            let path = reg.path_for_root_item("FutureHandle", current_mod);
            match inner {
                None => format!("{path}<()>"),
                Some(t) => format!("{path}<{}>", rust_type_for_val(t, current_mod, reg)),
            }
        }
        ValType::Stream(inner) => {
            let path = reg.path_for_root_item("StreamHandle", current_mod);
            match inner {
                None => format!("{path}<()>"),
                Some(t) => format!("{path}<{}>", rust_type_for_val(t, current_mod, reg)),
            }
        }
        ValType::ErrorContext => reg.path_for_root_item("ErrorContextHandle", current_mod),
    }
}

/// Emits a Rust expression converting `val_expr` (of type `{prefix}::ComponentVal`) into the
/// Rust type corresponding to `vt`, returning `Err({prefix}::ComponentError)` via `?`.
fn val_to_rust_expr(
    val_expr: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
) -> String {
    match vt {
        ValType::Bool => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::Bool(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected bool\")) }}"
        ),
        ValType::S8 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S8(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected s8\")) }}"
        ),
        ValType::U8 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U8(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected u8\")) }}"
        ),
        ValType::S16 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S16(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected s16\")) }}"
        ),
        ValType::U16 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U16(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected u16\")) }}"
        ),
        ValType::S32 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S32(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected s32\")) }}"
        ),
        ValType::U32 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U32(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected u32\")) }}"
        ),
        ValType::S64 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S64(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected s64\")) }}"
        ),
        ValType::U64 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U64(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected u64\")) }}"
        ),
        ValType::F32 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::F32(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected f32\")) }}"
        ),
        ValType::F64 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::F64(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected f64\")) }}"
        ),
        ValType::Char => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::Char(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected char\")) }}"
        ),
        ValType::String => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::String(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected string\")) }}"
        ),
        ValType::List(inner) if **inner == ValType::U8 => format!("{val_expr}.as_bytes()?"),
        ValType::List(inner) => {
            let elem_conv = val_to_rust_expr("__wtime_item", inner, current_mod, reg, prefix);
            format!(
                "{{ let {prefix}::ComponentVal::List(__wtime_items) = {val_expr} else {{ return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected list\")); }}; let mut __wtime_out = ::std::vec::Vec::with_capacity(__wtime_items.len()); for __wtime_item in __wtime_items {{ __wtime_out.push({elem_conv}); }} __wtime_out }}"
            )
        }
        ValType::Option(inner) => {
            let inner_conv = val_to_rust_expr("__wtime_inner", inner, current_mod, reg, prefix);
            format!(
                "match {val_expr} {{ {prefix}::ComponentVal::Option(::core::option::Option::None) => ::core::option::Option::None, {prefix}::ComponentVal::Option(::core::option::Option::Some(__wtime_b)) => {{ let __wtime_inner = *__wtime_b; ::core::option::Option::Some({inner_conv}) }}, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected option\")) }}"
            )
        }
        ValType::Result { ok, err } => {
            let ok_arm = match ok {
                None => "::core::result::Result::Ok(())".to_owned(),
                Some(t) => {
                    let c = val_to_rust_expr("__wtime_ok", t, current_mod, reg, prefix);
                    format!(
                        "{{ let __wtime_ok = *__wtime_b.ok_or_else(|| {prefix}::ComponentError::canon(\"missing ok payload\"))?; ::core::result::Result::Ok({c}) }}"
                    )
                }
            };
            let err_arm = match err {
                None => "::core::result::Result::Err(())".to_owned(),
                Some(t) => {
                    let c = val_to_rust_expr("__wtime_err", t, current_mod, reg, prefix);
                    format!(
                        "{{ let __wtime_err = *__wtime_b.ok_or_else(|| {prefix}::ComponentError::canon(\"missing err payload\"))?; ::core::result::Result::Err({c}) }}"
                    )
                }
            };
            format!(
                "match {val_expr} {{ {prefix}::ComponentVal::Result(::core::result::Result::Ok(__wtime_b)) => {{ let _ = &__wtime_b; {ok_arm} }}, {prefix}::ComponentVal::Result(::core::result::Result::Err(__wtime_b)) => {{ let _ = &__wtime_b; {err_arm} }}, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected result\")) }}"
            )
        }
        ValType::Tuple(elems) => {
            let mut body = format!(
                "{{ let {prefix}::ComponentVal::Tuple(__wtime_elems) = {val_expr} else {{ return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected tuple\")); }}; let mut __wtime_iter = __wtime_elems.into_iter();"
            );
            let mut vars = Vec::with_capacity(elems.len());
            for (i, ety) in elems.iter().enumerate() {
                let raw_name = format!("__wtime_t_raw_{i}");
                let conv = val_to_rust_expr(&raw_name, ety, current_mod, reg, prefix);
                write!(
                    body,
                    " let {raw_name} = __wtime_iter.next().ok_or_else(|| {prefix}::ComponentError::canon(\"tuple too short\"))?; let __wtime_t_{i} = {conv};"
                )
                .unwrap();
                vars.push(format!("__wtime_t_{i}"));
            }
            if vars.len() == 1 {
                write!(body, " ({},) }}", vars[0]).unwrap();
            } else {
                write!(body, " ({}) }}", vars.join(", ")).unwrap();
            }
            body
        }
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            let ty = rust_type_for_val(vt, current_mod, reg);
            format!(
                "<{ty} as ::core::convert::TryFrom<{prefix}::ComponentVal>>::try_from({val_expr})?"
            )
        }
        ValType::Own(id) | ValType::Borrow(id) => {
            if reg.resources.contains_key(id) {
                let ty = rust_type_for_val(vt, current_mod, reg);
                format!(
                    "<{ty} as ::core::convert::TryFrom<{prefix}::ComponentVal>>::try_from({val_expr})?"
                )
            } else {
                format!(
                    "match {val_expr} {{ {prefix}::ComponentVal::Own(__wtime_h) | {prefix}::ComponentVal::Borrow(__wtime_h) => if __wtime_h.table_id != 0 {{ __wtime_h.table_id }} else {{ __wtime_h.rep }}, _ => return ::core::result::Result::Err({prefix}::ComponentError::canon(\"expected resource handle\")) }}"
                )
            }
        }
        ValType::Future(_) | ValType::Stream(_) | ValType::ErrorContext => {
            let ty = rust_type_for_val(vt, current_mod, reg);
            format!(
                "<{ty} as ::core::convert::TryFrom<{prefix}::ComponentVal>>::try_from({val_expr})?"
            )
        }
    }
}

/// Emits a Rust expression converting `rust_expr` (of Rust type for `vt`) into `{prefix}::ComponentVal`.
fn rust_to_val_expr(rust_expr: &str, vt: &ValType, reg: &TypeRegistry, prefix: &str) -> String {
    match vt {
        ValType::Bool => format!("{prefix}::ComponentVal::Bool({rust_expr})"),
        ValType::S8 => format!("{prefix}::ComponentVal::S8({rust_expr})"),
        ValType::U8 => format!("{prefix}::ComponentVal::U8({rust_expr})"),
        ValType::S16 => format!("{prefix}::ComponentVal::S16({rust_expr})"),
        ValType::U16 => format!("{prefix}::ComponentVal::U16({rust_expr})"),
        ValType::S32 => format!("{prefix}::ComponentVal::S32({rust_expr})"),
        ValType::U32 => format!("{prefix}::ComponentVal::U32({rust_expr})"),
        ValType::S64 => format!("{prefix}::ComponentVal::S64({rust_expr})"),
        ValType::U64 => format!("{prefix}::ComponentVal::U64({rust_expr})"),
        ValType::F32 => format!("{prefix}::ComponentVal::F32({rust_expr})"),
        ValType::F64 => format!("{prefix}::ComponentVal::F64({rust_expr})"),
        ValType::Char => format!("{prefix}::ComponentVal::Char({rust_expr})"),
        ValType::String => format!("{prefix}::ComponentVal::String({rust_expr})"),
        ValType::List(inner) if **inner == ValType::U8 => {
            format!("{prefix}::ComponentVal::bytes(&{rust_expr})")
        }
        ValType::List(inner) => {
            let elem_expr = rust_to_val_expr("__wtime_item", inner, reg, prefix);
            format!(
                "{prefix}::ComponentVal::List(({rust_expr}).into_iter().map(|__wtime_item| {elem_expr}).collect())"
            )
        }
        ValType::Option(inner) => {
            let inner_expr = rust_to_val_expr("__wtime_inner", inner, reg, prefix);
            format!(
                "match {rust_expr} {{ ::core::option::Option::None => {prefix}::ComponentVal::none(), ::core::option::Option::Some(__wtime_inner) => {prefix}::ComponentVal::some({inner_expr}) }}"
            )
        }
        ValType::Result { ok, err } => {
            let ok_arm = match ok {
                None => format!("{prefix}::ComponentVal::ok(::core::option::Option::None)"),
                Some(t) => {
                    let e = rust_to_val_expr("__wtime_ok", t, reg, prefix);
                    format!("{prefix}::ComponentVal::ok(::core::option::Option::Some({e}))")
                }
            };
            let err_arm = match err {
                None => format!("{prefix}::ComponentVal::err(::core::option::Option::None)"),
                Some(t) => {
                    let e = rust_to_val_expr("__wtime_err", t, reg, prefix);
                    format!("{prefix}::ComponentVal::err(::core::option::Option::Some({e}))")
                }
            };
            format!(
                "match {rust_expr} {{ ::core::result::Result::Ok(__wtime_ok) => {{ let _ = &__wtime_ok; {ok_arm} }}, ::core::result::Result::Err(__wtime_err) => {{ let _ = &__wtime_err; {err_arm} }} }}"
            )
        }
        ValType::Tuple(elems) => {
            let mut parts = Vec::with_capacity(elems.len());
            for (i, ety) in elems.iter().enumerate() {
                let elem_expr = rust_to_val_expr(&format!("__wtime_tup.{i}"), ety, reg, prefix);
                parts.push(elem_expr);
            }
            format!(
                "{{ let __wtime_tup = {rust_expr}; {prefix}::ComponentVal::Tuple(::std::vec![{}]) }}",
                parts.join(", ")
            )
        }
        ValType::Record(_)
        | ValType::Variant(_)
        | ValType::Enum(_)
        | ValType::Flags(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => {
            format!("<{prefix}::ComponentVal as ::core::convert::From<_>>::from({rust_expr})")
        }
        ValType::Own(id) => {
            if reg.resources.contains_key(id) {
                format!("({rust_expr}).into_own()")
            } else {
                format!(
                    "{{ let __wtime_h = {rust_expr}; {prefix}::ComponentVal::Own({prefix}::ResourceHandle::own({prefix}::ResourceTypeId({}), __wtime_h, __wtime_h)) }}",
                    reg.deterministic_resource_id(*id)
                )
            }
        }
        ValType::Borrow(id) => {
            if reg.resources.contains_key(id) {
                format!("({rust_expr}).into_borrow()")
            } else {
                format!(
                    "{{ let __wtime_h = {rust_expr}; {prefix}::ComponentVal::Borrow({prefix}::ResourceHandle::borrow({prefix}::ResourceTypeId({}), __wtime_h, __wtime_h)) }}",
                    reg.deterministic_resource_id(*id)
                )
            }
        }
    }
}

fn component_func_type_expr(fty: &ComponentFuncType, reg: &TypeRegistry, prefix: &str) -> String {
    let ctor = if fty.is_async { "new_async" } else { "new" };
    let params: Vec<String> = fty
        .params
        .iter()
        .map(|(name, vt)| {
            format!(
                "(::std::string::String::from({name:?}), {})",
                valtype_expr(vt, reg, prefix)
            )
        })
        .collect();
    let result = match &fty.result {
        None => "::core::option::Option::None".to_owned(),
        Some(vt) => format!(
            "::core::option::Option::Some({})",
            valtype_expr(vt, reg, prefix)
        ),
    };
    format!(
        "{prefix}::ComponentFuncType::{ctor}(::std::vec![{}], {result})",
        params.join(", ")
    )
}

fn valtype_expr(vt: &ValType, reg: &TypeRegistry, prefix: &str) -> String {
    match vt {
        ValType::Bool => format!("{prefix}::ValType::Bool"),
        ValType::S8 => format!("{prefix}::ValType::S8"),
        ValType::U8 => format!("{prefix}::ValType::U8"),
        ValType::S16 => format!("{prefix}::ValType::S16"),
        ValType::U16 => format!("{prefix}::ValType::U16"),
        ValType::S32 => format!("{prefix}::ValType::S32"),
        ValType::U32 => format!("{prefix}::ValType::U32"),
        ValType::S64 => format!("{prefix}::ValType::S64"),
        ValType::U64 => format!("{prefix}::ValType::U64"),
        ValType::F32 => format!("{prefix}::ValType::F32"),
        ValType::F64 => format!("{prefix}::ValType::F64"),
        ValType::Char => format!("{prefix}::ValType::Char"),
        ValType::String => format!("{prefix}::ValType::String"),
        ValType::List(inner) => {
            format!(
                "{prefix}::ValType::list({})",
                valtype_expr(inner, reg, prefix)
            )
        }
        ValType::Option(inner) => {
            format!(
                "{prefix}::ValType::option({})",
                valtype_expr(inner, reg, prefix)
            )
        }
        ValType::Result { ok, err } => {
            let ok_s = ok.as_deref().map_or_else(
                || "::core::option::Option::None".to_owned(),
                |t| {
                    format!(
                        "::core::option::Option::Some({})",
                        valtype_expr(t, reg, prefix)
                    )
                },
            );
            let err_s = err.as_deref().map_or_else(
                || "::core::option::Option::None".to_owned(),
                |t| {
                    format!(
                        "::core::option::Option::Some({})",
                        valtype_expr(t, reg, prefix)
                    )
                },
            );
            format!("{prefix}::ValType::result({ok_s}, {err_s})")
        }
        ValType::Record(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(n, t)| {
                    format!(
                        "(::std::string::String::from({n:?}), {})",
                        valtype_expr(t, reg, prefix)
                    )
                })
                .collect();
            format!(
                "{prefix}::ValType::Record(::std::vec![{}])",
                parts.join(", ")
            )
        }
        ValType::Tuple(elems) => {
            let parts: Vec<String> = elems.iter().map(|t| valtype_expr(t, reg, prefix)).collect();
            format!(
                "{prefix}::ValType::Tuple(::std::vec![{}])",
                parts.join(", ")
            )
        }
        ValType::Flags(labels) => {
            let parts: Vec<String> = labels
                .iter()
                .map(|l| format!("::std::string::String::from({l:?})"))
                .collect();
            format!(
                "{prefix}::ValType::Flags(::std::vec![{}])",
                parts.join(", ")
            )
        }
        ValType::Enum(cases) => {
            let parts: Vec<String> = cases
                .iter()
                .map(|c| format!("::std::string::String::from({c:?})"))
                .collect();
            format!("{prefix}::ValType::Enum(::std::vec![{}])", parts.join(", "))
        }
        ValType::Variant(cases) => {
            let parts: Vec<String> = cases
                .iter()
                .map(|VariantCase { name, ty }| {
                    let ty_s = ty.as_ref().map_or_else(
                        || "::core::option::Option::None".to_owned(),
                        |t| {
                            format!(
                                "::core::option::Option::Some({})",
                                valtype_expr(t, reg, prefix)
                            )
                        },
                    );
                    format!(
                        "{prefix}::VariantCase {{ name: ::std::string::String::from({name:?}), ty: {ty_s} }}"
                    )
                })
                .collect();
            format!(
                "{prefix}::ValType::Variant(::std::vec![{}])",
                parts.join(", ")
            )
        }
        ValType::Own(id) => {
            format!(
                "{prefix}::ValType::Own({prefix}::ResourceTypeId({}))",
                reg.deterministic_resource_id(*id)
            )
        }
        ValType::Borrow(id) => format!(
            "{prefix}::ValType::Borrow({prefix}::ResourceTypeId({}))",
            reg.deterministic_resource_id(*id)
        ),
        ValType::Future(inner) => {
            let s = inner.as_deref().map_or_else(
                || "::core::option::Option::None".to_owned(),
                |t| {
                    format!(
                        "::core::option::Option::Some({})",
                        valtype_expr(t, reg, prefix)
                    )
                },
            );
            format!("{prefix}::ValType::future({s})")
        }
        ValType::Stream(inner) => {
            let s = inner.as_deref().map_or_else(
                || "::core::option::Option::None".to_owned(),
                |t| {
                    format!(
                        "::core::option::Option::Some({})",
                        valtype_expr(t, reg, prefix)
                    )
                },
            );
            format!("{prefix}::ValType::stream({s})")
        }
        ValType::ErrorContext => format!("{prefix}::ValType::ErrorContext"),
    }
}
