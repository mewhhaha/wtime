//! Safe serialization and precompiled bundle (`.cwasm`) consumption for [`NativeComponent`].
//!
//! This module stays 100% `#![forbid(unsafe_code)]`: the native machine-code trust boundary lives
//! exclusively on `unsafe` [`PrecompiledBundle::deserialize`] and
//! [`PrecompiledBundle::deserialize_file`] in `wtime-aot-host`. Once a caller explicitly asserts
//! trust by constructing a [`PrecompiledBundle`] for an [`Engine`],
//! [`NativeComponent::from_precompiled_bundle`] validates the component binary, verifies exact
//! 1-to-1 SHA-256 identity between every embedded core WebAssembly module and the bundle's
//! precompiled [`wtime_aot_host::Module`]s in DFS section order, and reconstructs the component
//! tree with zero AOT compilation.

use std::sync::Arc;

use wtime_aot_host::{Engine, Error, PrecompiledBundle, Result};
use wtime_component::{Component, ComponentLimits};

use crate::instance::{
    DecodedNodeRef, NativeComponent, collect_compiled_modules_dfs, reconstruct_compiled_tree_dfs,
};
use crate::resource::component_err;

impl NativeComponent {
    /// Serializes this compiled component and all of its natively compiled core WebAssembly
    /// modules (including inside nested components) into a self-contained `WTCMP01\0` precompiled
    /// bundle (`.cwasm`).
    ///
    /// The resulting bytes are integrity-protected with SHA-256 and bound to this [`Engine`]'s
    /// full configuration, target, ABI, and PGO fingerprint. Load them later via `unsafe`
    /// [`PrecompiledBundle::deserialize`] (or [`PrecompiledBundle::deserialize_file`]) followed
    /// by [`Self::from_precompiled_bundle`].
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let mut modules = Vec::new();
        collect_compiled_modules_dfs(self.compiled(), &mut modules)?;
        PrecompiledBundle::serialize(self.engine(), self.raw_bytes(), &modules)
    }

    /// Reconstructs a [`NativeComponent`] from an already-deserialized [`PrecompiledBundle`]
    /// using default [`ComponentLimits`] and performing zero AOT compilation.
    ///
    /// Verifies [`Engine`] identity, decodes and validates the component binary, asserts exact
    /// 1-to-1 SHA-256 equality for every embedded core module in DFS section order, and rejects
    /// missing or extra core module entries.
    pub fn from_precompiled_bundle(engine: &Engine, bundle: PrecompiledBundle) -> Result<Self> {
        Self::from_precompiled_bundle_with_limits(engine, bundle, ComponentLimits::default())
    }

    /// Reconstructs a [`NativeComponent`] from an already-deserialized [`PrecompiledBundle`]
    /// using explicit [`ComponentLimits`] and performing zero AOT compilation.
    ///
    /// Verifies [`Engine`] identity, decodes and validates the component binary under `limits`,
    /// asserts exact 1-to-1 SHA-256 equality for every embedded core module in DFS section order,
    /// and rejects missing or extra core module entries.
    pub fn from_precompiled_bundle_with_limits(
        engine: &Engine,
        bundle: PrecompiledBundle,
        limits: ComponentLimits,
    ) -> Result<Self> {
        if !Engine::same(engine, bundle.engine()) {
            return Err(Error::msg(
                "PrecompiledBundle was deserialized for a different Engine",
            ));
        }

        let (bundle_engine, component_bytes, modules) = bundle.into_parts();
        for (_, module) in &modules {
            if !Engine::same(engine, module.engine()) {
                return Err(Error::msg(
                    "PrecompiledBundle contains a core Module from a different Engine",
                ));
            }
        }

        let component =
            Component::from_binary_with_limits(&component_bytes, limits).map_err(component_err)?;
        let mut mod_iter = modules.into_iter();
        let compiled = reconstruct_compiled_tree_dfs(
            DecodedNodeRef::root(component.decoded_arc()),
            &mut mod_iter,
        )?;
        if mod_iter.next().is_some() {
            return Err(Error::msg(
                "precompiled component bundle contains extra unused core modules",
            ));
        }

        Ok(Self::from_precompiled_parts(
            bundle_engine,
            component_bytes,
            component,
            Arc::new(compiled),
        ))
    }
}
