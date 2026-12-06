#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Zero-dependency WIT-to-Rust host trait and zero-allocation `TypedComponentFunc<P, R>`
//! bindings generator targeting `wtime-component-host`.
//!
//! `wtime-bindgen` parses WebAssembly Interface Types (`.wit`, including WASI `0.2` and
//! Component Model Async `0.3` syntax) via [`wtime_component::wit`] and generates idiomatic,
//! deterministic, `#![forbid(unsafe_code)]`-compatible Rust source code containing:
//! - Strongly-typed Rust definitions for WIT `record`, `enum`, `variant`, `flags`, `resource`,
//!   `future<T>`, `stream<T>`, and `error-context` types with bidirectional `ComponentVal`
//!   conversions (plus `ComponentLower`/`ComponentLift` impls for eligible flat records).
//! - Dyn-compatible `Host` (and `AsyncHost`) import traits with `add_to_linker` /
//!   `add_to_linker_async` helpers wired directly to `NativeComponentLinker<T>`.
//! - Pre-bound `<WorldName><T>` export wrappers that store `TypedComponentFunc<P, R>` handles
//!   for all natively supported signatures (zero `ComponentVal` allocation per call) alongside
//!   typed wrapper methods for complex compound types and async exports.
//!
//! # Example
//!
//! ```
//! use wtime_bindgen::{BindgenOptions, generate_bindings};
//!
//! let wit = r#"
//!     package demo:math@0.1.0;
//!     interface calc {
//!         record point { x: u32, y: u32 }
//!         add: func(a: u32, b: u32) -> u32;
//!     }
//!     world app {
//!         import calc;
//!         export run: func(x: u32, y: u32) -> u32;
//!     }
//! "#;
//! let code = generate_bindings(wit, &BindgenOptions::default())?;
//! assert!(code.contains("pub struct Point"));
//! assert!(code.contains("pub trait Host"));
//! assert!(code.contains("pub struct App<T>"));
//! assert!(code.contains("TypedComponentFunc<(u32, u32), u32>"));
//! # Ok::<(), wtime_bindgen::BindgenError>(())
//! ```

use std::fmt;
use std::path::{Path, PathBuf};

use wtime_component::types::ComponentError;
use wtime_component::wit::{WitDocument, parse_wit, parse_wit_path};

pub mod codegen;
pub mod guest;
pub mod ident;

/// Configuration options controlling Rust binding code generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindgenOptions {
    /// Optional target WIT world name. When `None`, bindings are generated for every world in the
    /// document (or only the interface modules if the document defines no worlds).
    pub world: Option<String>,
    /// When `true`, emits `*_async` export methods for every exported function (even synchronous
    /// WIT functions), in addition to WIT `async func` exports.
    pub async_exports: bool,
    /// When `true`, emits `AsyncHost` and `add_to_linker_async` for every imported interface and
    /// world import (even when no WIT import uses `async func`).
    pub async_imports: bool,
    /// When `true`, derives `serde::Serialize` and `serde::Deserialize` on eligible generated data
    /// types (`record`, `enum`, `variant`, `flags`).
    pub derive_serde: bool,
    /// Rust path prefix for the component host runtime crate (defaults to
    /// `"wtime_component_host"`).
    pub module_prefix: String,
    /// When `true`, emits zero-dependency guest-side Rust bindings (`wasm32` Canonical ABI import
    /// wrappers, `Guest` traits, and `export!` / `export_<world>!` macros) instead of host
    /// `wtime-component-host` bindings.
    pub guest: bool,
}

impl Default for BindgenOptions {
    fn default() -> Self {
        Self {
            world: None,
            async_exports: false,
            async_imports: false,
            derive_serde: false,
            module_prefix: "wtime_component_host".to_owned(),
            guest: false,
        }
    }
}

/// Generated Rust bindings together with all `.wit` source file paths loaded during resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedBindings {
    /// Generated Rust source code.
    pub code: String,
    /// Deterministic sorted list of every `.wit` file loaded (including root package files and
    /// `wit/deps/` files), suitable for Cargo rebuild tracking via `include_bytes!`.
    pub source_files: Vec<PathBuf>,
}

/// Error returned when parsing WIT input or generating Rust bindings fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindgenError {
    /// Underlying WIT lexing, parsing, or type resolution error from [`wtime_component::wit`].
    WitParse(ComponentError),
    /// Requested `--world` name was not found in the parsed [`WitDocument`].
    UnknownWorld {
        /// World name requested via [`BindgenOptions::world`].
        requested: String,
        /// Available world names discovered in the WIT document.
        available: Vec<String>,
    },
    /// Invalid code generation option (e.g., empty `module_prefix`).
    InvalidOption(String),
    /// WIT construct is not supported by the selected code generator (e.g., `async func` in
    /// guest bindings).
    Unsupported(String),
}

impl From<ComponentError> for BindgenError {
    fn from(err: ComponentError) -> Self {
        Self::WitParse(err)
    }
}

impl fmt::Display for BindgenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WitParse(err) => write!(f, "WIT parse error: {err}"),
            Self::UnknownWorld {
                requested,
                available,
            } => {
                if available.is_empty() {
                    write!(
                        f,
                        "unknown WIT world '{requested}' (document defines no worlds)"
                    )
                } else {
                    write!(
                        f,
                        "unknown WIT world '{requested}' (available: {})",
                        available.join(", ")
                    )
                }
            }
            Self::InvalidOption(msg) => write!(f, "invalid bindgen option: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported WIT feature: {msg}"),
        }
    }
}

impl std::error::Error for BindgenError {}

/// Parses `wit_source` and generates idiomatic Rust bindings according to `opts`.
pub fn generate_bindings(wit_source: &str, opts: &BindgenOptions) -> Result<String, BindgenError> {
    let doc = parse_wit(wit_source)?;
    generate_bindings_from_doc(&doc, opts)
}

/// Generates idiomatic Rust bindings from a pre-parsed [`WitDocument`] according to `opts`.
pub fn generate_bindings_from_doc(
    doc: &WitDocument,
    opts: &BindgenOptions,
) -> Result<String, BindgenError> {
    codegen::emit_bindings(doc, opts)
}

/// Loads either a single `.wit` file or a multi-file `wit/` directory (including `wit/deps/`),
/// resolves all package references, and generates idiomatic Rust host or guest bindings along with
/// the sorted list of resolved `.wit` source files.
pub fn generate_bindings_from_path(
    path: &Path,
    opts: &BindgenOptions,
) -> Result<GeneratedBindings, BindgenError> {
    let pkg_set = parse_wit_path(path)?;
    let code = generate_bindings_from_doc(&pkg_set.root, opts)?;
    Ok(GeneratedBindings {
        code,
        source_files: pkg_set.source_files,
    })
}
