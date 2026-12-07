//! Zero-recompilation native AOT multi-component composer ([`NativeComponentComposer`]).
//!
//! Wraps [`wtime_component::ComponentComposer`] to statically wire already-compiled
//! [`NativeComponent`]s into a single composed [`NativeComponent`] ready for
//! [`crate::NativeComponentLinker::instantiate_pre`], `serve_wasi_http`, `serve_wasi_p3_http`,
//! or `.cwasm` serialization — reusing every child component's compiled native core modules with
//! zero AOT recompilation.

use std::collections::BTreeMap;
use std::sync::Arc;

use wtime_aot_host::{Engine, Result};
use wtime_component::{Component, ComponentComposer, ComponentError, ComponentLimits};

use crate::instance::{CompiledComponent, DecodedNodeRef, NativeComponent};
use crate::resource::component_err;

/// Static native AOT multi-component composer that wires pre-compiled [`NativeComponent`]s into
/// a single self-contained [`NativeComponent`] without recompiling embedded core WebAssembly
/// modules.
pub struct NativeComponentComposer {
    engine: Engine,
    limits: ComponentLimits,
    inner: ComponentComposer,
    nodes: BTreeMap<String, NativeComponent>,
}

impl NativeComponentComposer {
    /// Creates a new composer bound to `engine` using default [`ComponentLimits`].
    pub fn new(engine: &Engine) -> Self {
        Self::with_limits(engine, ComponentLimits::default())
    }

    /// Creates a new composer bound to `engine` enforcing explicit [`ComponentLimits`].
    pub fn with_limits(engine: &Engine, limits: ComponentLimits) -> Self {
        Self {
            engine: engine.clone(),
            limits,
            inner: ComponentComposer::with_limits(limits),
            nodes: BTreeMap::new(),
        }
    }

    /// Registers a pre-compiled [`NativeComponent`] under `name` (zero AOT recompilation).
    ///
    /// The first registered component becomes the default root unless overridden via
    /// [`Self::set_root`].
    pub fn add_component(
        &mut self,
        name: impl Into<String>,
        component: &NativeComponent,
    ) -> Result<&mut Self> {
        if !Engine::same(&self.engine, component.engine()) {
            return Err(component_err(ComponentError::link(
                "NativeComponent was compiled with a different Engine than NativeComponentComposer",
            )));
        }
        let name = name.into();
        self.inner
            .add_component(name.clone(), component.raw_bytes().to_vec())
            .map_err(component_err)?;
        self.nodes.insert(name, component.clone());
        Ok(self)
    }

    /// Decodes, validates, compiles, and registers a component binary under `name`.
    pub fn add_binary(&mut self, name: impl Into<String>, bytes: &[u8]) -> Result<&mut Self> {
        let comp = NativeComponent::from_binary_with_limits(&self.engine, bytes, self.limits)?;
        self.add_component(name, &comp)
    }

    /// Sets the root component whose exports become the top-level exports of the composed
    /// [`NativeComponent`].
    pub fn set_root(&mut self, name: &str) -> Result<&mut Self> {
        self.inner.set_root(name).map_err(component_err)?;
        Ok(self)
    }

    /// Explicitly satisfies `consumer`'s import `consumer_import` using `provider`'s export
    /// `provider_export` (supporting exact and SemVer-compatible versioned interface matching).
    pub fn wire(
        &mut self,
        consumer: &str,
        consumer_import: &str,
        provider: &str,
        provider_export: &str,
    ) -> Result<&mut Self> {
        self.inner
            .wire(consumer, consumer_import, provider, provider_export)
            .map_err(component_err)?;
        Ok(self)
    }

    /// Automatically wires every still-unsatisfied import of `consumer` matching an export of
    /// `provider`, returning the number of newly wired imports.
    pub fn plug(&mut self, consumer: &str, provider: &str) -> Result<usize> {
        self.inner.plug(consumer, provider).map_err(component_err)
    }

    /// Wires a linear middleware chain for `interface` across `stages` (from outermost entry
    /// component `stages[0]` down to innermost backend `stages[n - 1]`).
    pub fn chain_interface(&mut self, interface: &str, stages: &[&str]) -> Result<&mut Self> {
        self.inner
            .chain_interface(interface, stages)
            .map_err(component_err)?;
        Ok(self)
    }

    /// Emits the composed standard WebAssembly Component Model binary bytes without assembling a
    /// [`NativeComponent`].
    pub fn compose_bytes(&self) -> Result<Vec<u8>> {
        self.inner.compose_bytes().map_err(component_err)
    }

    /// Assembles a single composed [`NativeComponent`] reusing the already-compiled native core
    /// modules of every reachable child component with zero AOT recompilation.
    pub fn compose(&self) -> Result<NativeComponent> {
        let plan = self.inner.compose_plan().map_err(component_err)?;
        let component =
            Component::from_binary_with_limits(&plan.bytes, self.limits).map_err(component_err)?;

        let mut nested_components = Vec::with_capacity(plan.ordered_components.len());
        for name in &plan.ordered_components {
            let child = self.nodes.get(name).ok_or_else(|| {
                component_err(ComponentError::link(format!(
                    "internal error: missing compiled node '{name}' in composer"
                )))
            })?;
            nested_components.push(child.compiled().clone());
        }

        let compiled = Arc::new(CompiledComponent {
            decoded: DecodedNodeRef::root(component.decoded_arc()),
            core_modules: Arc::from([]),
            nested_components: Arc::from(nested_components),
        });

        Ok(NativeComponent::from_precompiled_parts(
            self.engine.clone(),
            Arc::from(plan.bytes),
            component,
            compiled,
        ))
    }
}
