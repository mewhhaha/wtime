//! Zero-dependency recursive-descent WIT (WebAssembly Interface Types) text parser.
//!
//! Parses WIT packages, interfaces, worlds, records, variants, enums, flags, type aliases,
//! resources (`constructor`, methods, `static func`), imports, exports, and `use` declarations
//! into the shared [`ComponentType`] / [`InstanceType`] / [`ComponentFuncType`] / [`ValType`] AST.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::linker::{SemVer, lookup_semver_compatible, split_versioned_interface};
use crate::resource::fresh_resource_type_id;
use crate::types::{
    ComponentError, ComponentFuncType, ComponentResult, ComponentType, InstanceType,
    ResourceTypeId, ValType, VariantCase,
};

/// Parsed WIT package identifier (`namespace:name@version`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitPackageName {
    /// Namespace segment (e.g. `"wasi"`).
    pub namespace: String,
    /// Package name segment (e.g. `"io"`).
    pub name: String,
    /// Optional semver string (e.g. `Some("0.2.0")`).
    pub version: Option<String>,
}

impl WitPackageName {
    /// Formats the package name as `namespace:name` or `namespace:name@version`.
    pub fn display_name(&self) -> String {
        match &self.version {
            Some(v) => format!("{}:{}@{v}", self.namespace, self.name),
            None => format!("{}:{}", self.namespace, self.name),
        }
    }

    /// Formats an interface inside this package as `namespace:name/iface@version`.
    pub fn interface_id(&self, iface_name: &str) -> String {
        match &self.version {
            Some(v) => format!("{}:{}/{iface_name}@{v}", self.namespace, self.name),
            None => format!("{}:{}/{iface_name}", self.namespace, self.name),
        }
    }
}

/// Parsed WIT document containing optional package header, interfaces, and worlds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WitDocument {
    /// Optional package declaration (`package ns:name@ver;`).
    pub package: Option<WitPackageName>,
    /// Resolved interfaces keyed by local interface name.
    pub interfaces: BTreeMap<String, InstanceType>,
    /// Resolved worlds keyed by world name, represented as [`ComponentType::Component`].
    pub worlds: BTreeMap<String, ComponentType>,
    /// Named types declared or `use`d directly inside each world body, keyed by world name.
    pub world_types: BTreeMap<String, BTreeMap<String, ComponentType>>,
}

impl WitDocument {
    /// Looks up a parsed interface by local name (e.g. `"streams"`).
    pub fn interface(&self, name: &str) -> Option<&InstanceType> {
        self.interfaces.get(name)
    }

    /// Looks up a parsed world by name (e.g. `"command"`).
    pub fn world(&self, name: &str) -> Option<&ComponentType> {
        self.worlds.get(name)
    }

    /// Looks up named types declared inside a parsed world by world name.
    pub fn world_types(&self, name: &str) -> Option<&BTreeMap<String, ComponentType>> {
        self.world_types.get(name)
    }

    /// Converts every interface and world into top-level [`ComponentType`] entries keyed by
    /// qualified package path (when a `package` header is present) or local name.
    pub fn to_component_types(&self) -> BTreeMap<String, ComponentType> {
        let mut out = BTreeMap::new();
        for (name, iface) in &self.interfaces {
            let key = match &self.package {
                Some(pkg) => pkg.interface_id(name),
                None => name.clone(),
            };
            out.insert(key, ComponentType::Instance(iface.clone()));
        }
        for (name, world) in &self.worlds {
            out.insert(name.clone(), world.clone());
        }
        out
    }
}

/// Resolved multi-file WIT package set loaded from a `wit/` directory (including `wit/deps/`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WitPackageSet {
    /// Merged root package document built from all `*.wit` files in the root directory.
    pub root: WitDocument,
    /// Dependency package documents loaded from `wit/deps/`, keyed by canonical package display
    /// name (e.g. `"wasi:io@0.2.0"`).
    pub dependencies: BTreeMap<String, WitDocument>,
    /// Deterministic sorted list of every `.wit` file loaded from the root directory and
    /// `wit/deps/`, suitable for Cargo rebuild tracking (`include_bytes!`).
    pub source_files: Vec<PathBuf>,
}

/// Alias for [`WitPackageSet`] returned by directory-based WIT resolution APIs.
pub type ResolvedWitDir = WitPackageSet;

impl WitPackageSet {
    /// Looks up a resolved dependency package document by display name (e.g. `"wasi:io@0.2.0"`).
    pub fn dependency(&self, package_name: &str) -> Option<&WitDocument> {
        self.dependencies.get(package_name)
    }

    /// Returns all resolved interfaces across dependencies and the root package, keyed by
    /// canonical interface ID (`ns:pkg/iface@ver` when packaged, or local name otherwise).
    pub fn all_interfaces(&self) -> BTreeMap<String, InstanceType> {
        let mut out = BTreeMap::new();
        for doc in self.dependencies.values() {
            for (name, iface) in &doc.interfaces {
                let key = match &doc.package {
                    Some(pkg) => pkg.interface_id(name),
                    None => name.clone(),
                };
                out.insert(key, iface.clone());
            }
        }
        for (name, iface) in &self.root.interfaces {
            let key = match &self.root.package {
                Some(pkg) => pkg.interface_id(name),
                None => name.clone(),
            };
            out.insert(key, iface.clone());
        }
        out
    }

    /// Returns all resolved worlds across dependencies and the root package, keyed by
    /// canonical world ID (`ns:pkg/world@ver` when packaged, or local name otherwise).
    pub fn all_worlds(&self) -> BTreeMap<String, ComponentType> {
        let mut out = BTreeMap::new();
        for doc in self.dependencies.values() {
            for (name, world) in &doc.worlds {
                let key = match &doc.package {
                    Some(pkg) => pkg.interface_id(name),
                    None => name.clone(),
                };
                out.insert(key, world.clone());
            }
        }
        for (name, world) in &self.root.worlds {
            let key = match &self.root.package {
                Some(pkg) => pkg.interface_id(name),
                None => name.clone(),
            };
            out.insert(key, world.clone());
        }
        out
    }
}

/// Parses a WIT source string into a resolved [`WitDocument`].
pub fn parse_wit(source: &str) -> ComponentResult<WitDocument> {
    parse_wit_with_context(source, &BTreeMap::new())
}

/// Parses a WIT source string, resolving cross-package `use` and `import` references against
/// previously parsed interfaces in `external_interfaces`.
pub fn parse_wit_with_context(
    source: &str,
    external_interfaces: &BTreeMap<String, InstanceType>,
) -> ComponentResult<WitDocument> {
    let tokens = Lexer::new(source).tokenize()?;
    let scanned = scan_wit_file(tokens, Path::new("<input>"), true)?;
    check_duplicate_items(&scanned.items)?;

    let mut ctx = DirResolveCtx::default();
    for (k, v) in external_interfaces {
        ctx.known_interfaces.insert(k.clone(), v.clone());
        ctx.declared.qualified_interfaces.insert(k.clone());
    }
    ctx.register_declared_items(&scanned.items);

    let (iface_items, world_items): (Vec<_>, Vec<_>) = scanned
        .items
        .into_iter()
        .partition(|item| item.kind == PendingKind::Interface);

    let resolved_ifaces = resolve_interface_items(iface_items, &mut ctx, true)?;
    let resolved_worlds = resolve_world_items(world_items, &mut ctx, true)?;

    let mut doc = WitDocument {
        package: scanned.file_package.clone(),
        ..WitDocument::default()
    };
    for (_, pkg, name, iface) in resolved_ifaces {
        if pkg == doc.package || doc.package.is_none() {
            doc.interfaces.insert(name, iface);
        }
    }
    for (_, pkg, name, world, wtypes) in resolved_worlds {
        if pkg == doc.package || doc.package.is_none() {
            doc.worlds.insert(name.clone(), world);
            if !wtypes.is_empty() {
                doc.world_types.insert(name, wtypes);
            }
        }
    }
    Ok(doc)
}

/// Resolves a multi-file WIT directory (`wit/` and optional `wit/deps/` tree) into a merged
/// [`WitPackageSet`].
///
/// - Loads all `*.wit` files directly inside `path` in deterministic sorted order and merges them
///   into the root package, verifying consistent `package` declarations across sibling files.
/// - Recursively loads dependency packages from `wit/deps/*.wit` and `wit/deps/<pkg-dir>/*.wit`
///   (supporting standard `wkg` / `cargo-component` / `wit-bindgen` layouts).
/// - Resolves cross-package `use`, `import`, `export`, and world `include` statements with exact
///   and SemVer-compatible version fallback (including version-omitted package references).
/// - Records every loaded `.wit` file path in [`WitPackageSet::source_files`].
pub fn parse_wit_dir(path: &Path) -> ComponentResult<WitPackageSet> {
    resolve_wit_dir_impl(path)
}

/// Alias for [`parse_wit_dir`] resolving a multi-file `wit/` + `wit/deps/` directory.
pub fn resolve_wit_dir(path: &Path) -> ComponentResult<ResolvedWitDir> {
    parse_wit_dir(path)
}

/// Parses either a single `.wit` file or a multi-file `wit/` directory (including `wit/deps/`)
/// into a [`WitPackageSet`].
pub fn parse_wit_path(path: &Path) -> ComponentResult<WitPackageSet> {
    let meta = fs::metadata(path).map_err(|err| {
        ComponentError::wit(format!(
            "failed to read WIT path '{}': {err}",
            path.display()
        ))
    })?;
    if meta.is_dir() {
        return parse_wit_dir(path);
    }
    if meta.is_file() {
        let source = fs::read_to_string(path).map_err(|err| {
            ComponentError::wit(format!(
                "failed to read WIT file '{}': {err}",
                path.display()
            ))
        })?;
        let root = parse_wit(&source)?;
        return Ok(WitPackageSet {
            root,
            dependencies: BTreeMap::new(),
            source_files: vec![path.to_path_buf()],
        });
    }
    Err(ComponentError::wit(format!(
        "WIT path '{}' is neither a file nor a directory",
        path.display()
    )))
}

// -----------------------------------------------------------------------------
// Lexer
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    EscapedIdent(String),
    Integer(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LAngle,
    RAngle,
    Comma,
    Semicolon,
    Colon,
    Dot,
    Equals,
    Slash,
    At,
    Arrow,
    Underscore,
    Star,
    Plus,
    Minus,
    Eof,
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    offset: usize,
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_next(&self) -> Option<u8> {
        self.bytes.get(self.pos + 1).copied()
    }

    fn skip_ws_and_comments(&mut self) -> ComponentResult<()> {
        loop {
            while let Some(b) = self.peek() {
                if b.is_ascii_whitespace() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.peek() == Some(b'/') && self.peek_next() == Some(b'/') {
                self.pos += 2;
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                continue;
            }
            if self.peek() == Some(b'/') && self.peek_next() == Some(b'*') {
                let start = self.pos;
                self.pos += 2;
                let mut depth = 1usize;
                while depth > 0 {
                    match (self.peek(), self.peek_next()) {
                        (Some(b'/'), Some(b'*')) => {
                            self.pos += 2;
                            depth += 1;
                        }
                        (Some(b'*'), Some(b'/')) => {
                            self.pos += 2;
                            depth -= 1;
                        }
                        (Some(_), _) => self.pos += 1,
                        (None, _) => {
                            return Err(ComponentError::wit("unterminated block comment").at(start));
                        }
                    }
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn tokenize(mut self) -> ComponentResult<Vec<Token>> {
        let mut tokens = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            let offset = self.pos;
            let Some(b) = self.peek() else {
                tokens.push(Token {
                    kind: TokenKind::Eof,
                    offset,
                });
                break;
            };
            match b {
                b'{' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::LBrace,
                        offset,
                    });
                }
                b'}' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::RBrace,
                        offset,
                    });
                }
                b'(' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::LParen,
                        offset,
                    });
                }
                b')' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::RParen,
                        offset,
                    });
                }
                b'<' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::LAngle,
                        offset,
                    });
                }
                b'>' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::RAngle,
                        offset,
                    });
                }
                b',' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Comma,
                        offset,
                    });
                }
                b';' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Semicolon,
                        offset,
                    });
                }
                b':' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Colon,
                        offset,
                    });
                }
                b'.' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Dot,
                        offset,
                    });
                }
                b'=' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Equals,
                        offset,
                    });
                }
                b'/' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Slash,
                        offset,
                    });
                }
                b'@' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::At,
                        offset,
                    });
                }
                b'*' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Star,
                        offset,
                    });
                }
                b'+' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Plus,
                        offset,
                    });
                }
                b'-' if self.peek_next() == Some(b'>') => {
                    self.pos += 2;
                    tokens.push(Token {
                        kind: TokenKind::Arrow,
                        offset,
                    });
                }
                b'-' => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Minus,
                        offset,
                    });
                }
                b'_' if !self.peek_next().is_some_and(is_ident_cont) => {
                    self.pos += 1;
                    tokens.push(Token {
                        kind: TokenKind::Underscore,
                        offset,
                    });
                }
                b'%' => {
                    self.pos += 1;
                    let start = self.pos;
                    while let Some(c) = self.peek() {
                        if is_ident_cont(c) {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if self.pos == start {
                        return Err(ComponentError::wit("expected identifier after '%'").at(offset));
                    }
                    tokens.push(Token {
                        kind: TokenKind::EscapedIdent(self.src[start..self.pos].to_owned()),
                        offset,
                    });
                }
                b'0'..=b'9' => {
                    let start = self.pos;
                    while let Some(c) = self.peek() {
                        if c.is_ascii_digit() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    tokens.push(Token {
                        kind: TokenKind::Integer(self.src[start..self.pos].to_owned()),
                        offset,
                    });
                }
                c if is_ident_start(c) => {
                    let start = self.pos;
                    while let Some(ch) = self.peek() {
                        if is_ident_cont(ch) {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    tokens.push(Token {
                        kind: TokenKind::Ident(self.src[start..self.pos].to_owned()),
                        offset,
                    });
                }
                other => {
                    return Err(ComponentError::wit(format!(
                        "unexpected character '{}' in WIT source",
                        other as char
                    ))
                    .at(offset));
                }
            }
        }
        Ok(tokens)
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic()
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

/// Selects the canonical target ID from a complete set of declared WIT interface or world IDs:
/// 1. Exact match (`declared.get(path)`).
/// 2. SemVer-compatible version match (highest full SemVer 2.0.0 precedence + deterministic
///    tie-breaker).
/// 3. Version-omitted qualified path (`ns:pkg/item`) matching the highest SemVer-versioned entry
///    (`ns:pkg/item@ver`) using full SemVer 2.0.0 precedence (including prerelease ordering) and a
///    deterministic tie-breaker for build metadata.
fn select_declared_wit_id<'a>(declared: &'a BTreeSet<String>, path: &str) -> Option<&'a str> {
    if let Some(exact) = declared.get(path) {
        return Some(exact.as_str());
    }
    if let Some((req_prefix, req_ver)) = split_versioned_interface(path) {
        let search_prefix = &path[..req_prefix.len() + 1];
        let mut best: Option<(SemVer<'a>, &'a str)> = None;
        for k in declared.range::<str, _>((
            std::ops::Bound::Included(search_prefix),
            std::ops::Bound::Unbounded,
        )) {
            if !k.starts_with(search_prefix) {
                break;
            }
            let Some((cand_prefix, cand_ver)) = split_versioned_interface(k) else {
                continue;
            };
            if cand_prefix != req_prefix || !req_ver.is_compatible_with(&cand_ver) {
                continue;
            }
            let is_better = match &best {
                None => true,
                Some((best_v, best_k)) => {
                    cand_ver
                        .cmp_precedence_deterministic(best_v)
                        .then_with(|| k.as_str().cmp(*best_k))
                        == std::cmp::Ordering::Greater
                }
            };
            if is_better {
                best = Some((cand_ver, k.as_str()));
            }
        }
        return best.map(|(_, k)| k);
    }
    if !path.contains('@') && path.contains(':') && path.contains('/') {
        let search_prefix = format!("{path}@");
        let mut best: Option<(SemVer<'a>, &'a str)> = None;
        for k in declared.range::<str, _>((
            std::ops::Bound::Included(search_prefix.as_str()),
            std::ops::Bound::Unbounded,
        )) {
            if !k.starts_with(&search_prefix) {
                break;
            }
            let Some((cand_prefix, cand_ver)) = split_versioned_interface(k) else {
                continue;
            };
            if cand_prefix != path {
                continue;
            }
            let is_better = match &best {
                None => true,
                Some((best_v, best_k)) => {
                    cand_ver
                        .cmp_precedence_deterministic(best_v)
                        .then_with(|| k.as_str().cmp(*best_k))
                        == std::cmp::Ordering::Greater
                }
            };
            if is_better {
                best = Some((cand_ver, k.as_str()));
            }
        }
        return best.map(|(_, k)| k);
    }
    None
}

/// Looks up a WIT interface or world path in `map`:
/// 1. Exact match (`map.get_key_value(path)`).
/// 2. SemVer-compatible version match (`lookup_semver_compatible`).
/// 3. Version-omitted qualified path (`ns:pkg/item`) matching the highest SemVer-versioned
///    entry (`ns:pkg/item@ver`) using full SemVer 2.0.0 precedence.
fn lookup_wit_item<'a, V>(map: &'a BTreeMap<String, V>, path: &str) -> Option<(&'a str, &'a V)> {
    if let Some((k, v)) = lookup_semver_compatible(map, path) {
        return Some((k, v));
    }
    if !path.contains('@') && path.contains(':') && path.contains('/') {
        let search_prefix = format!("{path}@");
        let mut best: Option<(SemVer<'a>, &'a str, &'a V)> = None;
        for (k, v) in map.range::<str, _>((
            std::ops::Bound::Included(search_prefix.as_str()),
            std::ops::Bound::Unbounded,
        )) {
            if !k.starts_with(&search_prefix) {
                break;
            }
            let Some((cand_prefix, cand_ver)) = split_versioned_interface(k) else {
                continue;
            };
            if cand_prefix != path {
                continue;
            }
            let is_better = match &best {
                None => true,
                Some((best_v, best_k, _)) => {
                    cand_ver
                        .cmp_precedence_deterministic(best_v)
                        .then_with(|| k.as_str().cmp(*best_k))
                        == std::cmp::Ordering::Greater
                }
            };
            if is_better {
                best = Some((cand_ver, k.as_str(), v));
            }
        }
        return best.map(|(_, k, v)| (k, v));
    }
    None
}

// -----------------------------------------------------------------------------
// Recursive-Descent Parser
// -----------------------------------------------------------------------------

type WorldTypesMap = BTreeMap<String, BTreeMap<String, ComponentType>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnresolvedRefKind {
    Interface,
    WorldInclude,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UnresolvedRef {
    kind: UnresolvedRefKind,
    /// Alias-expanded target path.
    target: String,
    /// Raw path written in WIT source.
    raw: String,
}

#[derive(Default)]
struct DeclaredIndex {
    qualified_interfaces: BTreeSet<String>,
    per_pkg_interfaces: BTreeMap<String, BTreeSet<String>>,
    qualified_worlds: BTreeSet<String>,
    per_pkg_worlds: BTreeMap<String, BTreeSet<String>>,
}

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    external_interfaces: &'a BTreeMap<String, InstanceType>,
    external_worlds: &'a BTreeMap<String, ComponentType>,
    external_world_types: &'a WorldTypesMap,
    declared: Option<&'a DeclaredIndex>,
    local_interfaces: BTreeMap<String, InstanceType>,
    qualified_interfaces: BTreeMap<String, InstanceType>,
    local_worlds: BTreeMap<String, ComponentType>,
    qualified_worlds: BTreeMap<String, ComponentType>,
    local_world_types: WorldTypesMap,
    qualified_world_types: WorldTypesMap,
    /// Top-level `use ns:pkg/iface@ver as alias;` mappings (`alias -> target path`).
    top_use_aliases: BTreeMap<String, String>,
    current_package: Option<WitPackageName>,
    /// When `true`, unresolved interface/world references append to `deferred_refs` so fixed-point
    /// resolution can retry once dependencies are parsed.
    strict_refs: bool,
    deferred_refs: Vec<UnresolvedRef>,
}

impl<'a> Parser<'a> {
    fn new(
        tokens: Vec<Token>,
        external_interfaces: &'a BTreeMap<String, InstanceType>,
        external_worlds: &'a BTreeMap<String, ComponentType>,
        external_world_types: &'a WorldTypesMap,
    ) -> Self {
        Self {
            tokens,
            pos: 0,
            external_interfaces,
            external_worlds,
            external_world_types,
            declared: None,
            local_interfaces: BTreeMap::new(),
            qualified_interfaces: BTreeMap::new(),
            local_worlds: BTreeMap::new(),
            qualified_worlds: BTreeMap::new(),
            local_world_types: BTreeMap::new(),
            qualified_world_types: BTreeMap::new(),
            top_use_aliases: BTreeMap::new(),
            current_package: None,
            strict_refs: false,
            deferred_refs: Vec::new(),
        }
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_at(&self, delta: usize) -> &Token {
        let idx = (self.pos + delta).min(self.tokens.len() - 1);
        &self.tokens[idx]
    }

    fn bump(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn is_keyword(&self, kw: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Ident(s) if s == kw)
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        if self.is_keyword(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> ComponentResult<()> {
        if self.eat_keyword(kw) {
            Ok(())
        } else {
            let tok = self.peek();
            Err(
                ComponentError::wit(format!("expected keyword '{kw}', found {:?}", tok.kind))
                    .at(tok.offset),
            )
        }
    }

    fn eat(&mut self, expected: TokenKind) -> bool {
        if self.peek().kind == expected {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: TokenKind) -> ComponentResult<()> {
        if self.eat(expected.clone()) {
            Ok(())
        } else {
            let tok = self.peek();
            Err(
                ComponentError::wit(format!("expected {expected:?}, found {:?}", tok.kind))
                    .at(tok.offset),
            )
        }
    }

    fn expect_ident(&mut self) -> ComponentResult<String> {
        let tok = self.bump();
        match tok.kind {
            TokenKind::Ident(s) | TokenKind::EscapedIdent(s) => Ok(s),
            other => Err(
                ComponentError::wit(format!("expected identifier, found {other:?}")).at(tok.offset),
            ),
        }
    }

    /// Skips optional WIT feature gate annotations (`@since(...)`, `@unstable(...)`, `@deprecated(...)`).
    fn skip_gates(&mut self) -> ComponentResult<()> {
        while self.peek().kind == TokenKind::At {
            self.bump(); // '@'
            let _gate = self.expect_ident()?;
            if self.eat(TokenKind::LParen) {
                let mut depth = 1usize;
                while depth > 0 {
                    match self.bump().kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => depth -= 1,
                        TokenKind::Eof => {
                            return Err(ComponentError::wit("unterminated gate annotation"));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn parse_semver(&mut self) -> ComponentResult<String> {
        let start_offset = self.peek().offset;
        let mut ver = String::new();
        let mut last_end: Option<usize> = None;
        loop {
            let tok = self.peek();
            if let Some(end) = last_end
                && tok.offset != end
            {
                break;
            }
            match &tok.kind {
                TokenKind::Integer(s) | TokenKind::Ident(s) => {
                    let end = tok.offset + s.len();
                    ver.push_str(s);
                    last_end = Some(end);
                    self.bump();
                }
                TokenKind::Dot => {
                    if matches!(
                        self.peek_at(1).kind,
                        TokenKind::Integer(_) | TokenKind::Ident(_)
                    ) && self.peek_at(1).offset == tok.offset + 1
                    {
                        let end = tok.offset + 1;
                        ver.push('.');
                        last_end = Some(end);
                        self.bump();
                    } else {
                        break;
                    }
                }
                TokenKind::Plus => {
                    let end = tok.offset + 1;
                    ver.push('+');
                    last_end = Some(end);
                    self.bump();
                }
                TokenKind::Minus => {
                    let end = tok.offset + 1;
                    ver.push('-');
                    last_end = Some(end);
                    self.bump();
                }
                _ => break,
            }
        }
        if ver.is_empty() {
            return Err(ComponentError::wit("expected semver version after '@'").at(start_offset));
        }
        if SemVer::parse(&ver).is_none() {
            return Err(
                ComponentError::wit(format!("invalid semver version '{ver}' after '@'"))
                    .at(start_offset),
            );
        }
        Ok(ver)
    }

    fn parse_package_name(&mut self) -> ComponentResult<WitPackageName> {
        let namespace = self.expect_ident()?;
        self.expect(TokenKind::Colon)?;
        let mut name = self.expect_ident()?;
        while self.eat(TokenKind::Colon) {
            name.push(':');
            name.push_str(&self.expect_ident()?);
        }
        let version = if self.eat(TokenKind::At) {
            Some(self.parse_semver()?)
        } else {
            None
        };
        Ok(WitPackageName {
            namespace,
            name,
            version,
        })
    }

    /// Parses either a local interface name (`streams`) or a qualified path (`wasi:io/streams@0.2.0`).
    fn parse_use_path(&mut self) -> ComponentResult<String> {
        let first = self.expect_ident()?;
        if self.eat(TokenKind::Colon) {
            let mut path = first;
            path.push(':');
            path.push_str(&self.expect_ident()?);
            while self.eat(TokenKind::Colon) {
                path.push(':');
                path.push_str(&self.expect_ident()?);
            }
            self.expect(TokenKind::Slash)?;
            path.push('/');
            path.push_str(&self.expect_ident()?);
            if self.eat(TokenKind::At) {
                path.push('@');
                path.push_str(&self.parse_semver()?);
            }
            Ok(path)
        } else {
            Ok(first)
        }
    }

    fn resolve_alias_path<'b>(&'b self, path: &'b str) -> &'b str {
        if !path.contains(':')
            && !path.contains('/')
            && let Some(target) = self.top_use_aliases.get(path)
        {
            return target.as_str();
        }
        path
    }

    fn lookup_interface_with_key(&self, raw_path: &str) -> Option<(String, &InstanceType)> {
        let path = self.resolve_alias_path(raw_path);
        if let Some(declared) = self.declared {
            let pkey = package_key(&self.current_package);
            if !path.contains(':') && !path.contains('/') {
                if declared
                    .per_pkg_interfaces
                    .get(&pkey)
                    .is_some_and(|set| set.contains(path))
                {
                    return self.local_interfaces.get_key_value(path).map(|(k, v)| {
                        let canonical = match &self.current_package {
                            Some(pkg) => pkg.interface_id(k),
                            None => k.clone(),
                        };
                        (canonical, v)
                    });
                }
                if let Some(target_id) =
                    select_declared_wit_id(&declared.qualified_interfaces, path)
                {
                    if let Some((k, v)) = self.qualified_interfaces.get_key_value(target_id) {
                        return Some((k.clone(), v));
                    }
                    if let Some((k, v)) = self.external_interfaces.get_key_value(target_id) {
                        return Some((k.clone(), v));
                    }
                }
                return None;
            }
            let target_id = select_declared_wit_id(&declared.qualified_interfaces, path)?;
            if let Some((k, v)) = self.qualified_interfaces.get_key_value(target_id) {
                return Some((k.clone(), v));
            }
            if let Some((k, v)) = self.external_interfaces.get_key_value(target_id) {
                return Some((k.clone(), v));
            }
            return None;
        }
        if let Some((k, v)) = self.local_interfaces.get_key_value(path) {
            let canonical = match &self.current_package {
                Some(pkg) => pkg.interface_id(k),
                None => k.clone(),
            };
            return Some((canonical, v));
        }
        if let Some((k, v)) = lookup_wit_item(&self.qualified_interfaces, path) {
            return Some((k.to_owned(), v));
        }
        if let Some((k, v)) = lookup_wit_item(self.external_interfaces, path) {
            return Some((k.to_owned(), v));
        }
        None
    }

    fn lookup_world(
        &self,
        raw_path: &str,
    ) -> Option<(&ComponentType, Option<&BTreeMap<String, ComponentType>>)> {
        let path = self.resolve_alias_path(raw_path);
        if let Some(declared) = self.declared {
            let pkey = package_key(&self.current_package);
            if !path.contains(':') && !path.contains('/') {
                if declared
                    .per_pkg_worlds
                    .get(&pkey)
                    .is_some_and(|set| set.contains(path))
                {
                    return self
                        .local_worlds
                        .get(path)
                        .map(|w| (w, self.local_world_types.get(path)));
                }
                if let Some(target_id) = select_declared_wit_id(&declared.qualified_worlds, path) {
                    if let Some(w) = self.qualified_worlds.get(target_id) {
                        return Some((w, self.qualified_world_types.get(target_id)));
                    }
                    if let Some(w) = self.external_worlds.get(target_id) {
                        return Some((w, self.external_world_types.get(target_id)));
                    }
                }
                return None;
            }
            let target_id = select_declared_wit_id(&declared.qualified_worlds, path)?;
            if let Some(w) = self.qualified_worlds.get(target_id) {
                return Some((w, self.qualified_world_types.get(target_id)));
            }
            if let Some(w) = self.external_worlds.get(target_id) {
                return Some((w, self.external_world_types.get(target_id)));
            }
            return None;
        }
        if let Some(w) = self.local_worlds.get(path) {
            return Some((w, self.local_world_types.get(path)));
        }
        if let Some((k, w)) = lookup_wit_item(&self.qualified_worlds, path) {
            return Some((w, self.qualified_world_types.get(k)));
        }
        if let Some((k, w)) = lookup_wit_item(self.external_worlds, path) {
            return Some((w, self.external_world_types.get(k)));
        }
        None
    }

    fn parse_use_decl(
        &mut self,
        type_env: &mut BTreeMap<String, ComponentType>,
    ) -> ComponentResult<()> {
        let path = self.parse_use_path()?;
        self.expect(TokenKind::Dot)?;
        self.expect(TokenKind::LBrace)?;
        let source_iface = self
            .lookup_interface_with_key(&path)
            .map(|(_, iface)| iface.clone());
        if source_iface.is_none() && self.strict_refs {
            let expanded = self.resolve_alias_path(&path).to_owned();
            self.deferred_refs.push(UnresolvedRef {
                kind: UnresolvedRefKind::Interface,
                target: expanded,
                raw: path.clone(),
            });
        }
        loop {
            if self.peek().kind == TokenKind::RBrace {
                break;
            }
            let item = self.expect_ident()?;
            let alias = if self.eat_keyword("as") {
                self.expect_ident()?
            } else {
                item.clone()
            };
            let resolved = if let Some(iface) = &source_iface {
                iface.types.get(&item).cloned().ok_or_else(|| {
                    ComponentError::wit(format!("interface '{path}' does not export type '{item}'"))
                })?
            } else {
                // Standalone snippet referencing an external package interface: bind an opaque
                // resource/type identity so single-file WASI P2 interface snippets parse cleanly.
                ComponentType::Resource(fresh_resource_type_id())
            };
            type_env.insert(alias, resolved);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RBrace)?;
        self.expect(TokenKind::Semicolon)?;
        Ok(())
    }

    fn parse_interface_body(&mut self) -> ComponentResult<InstanceType> {
        self.expect(TokenKind::LBrace)?;
        let mut iface = InstanceType::default();

        loop {
            self.skip_gates()?;
            if self.eat(TokenKind::RBrace) {
                break;
            }
            self.parse_interface_item(&mut iface)?;
        }

        Ok(iface)
    }

    fn parse_interface_item(&mut self, iface: &mut InstanceType) -> ComponentResult<()> {
        if self.eat_keyword("use") {
            self.parse_use_decl(&mut iface.types)?;
        } else if self.eat_keyword("record") {
            let name = self.expect_ident()?;
            let ty = self.parse_record_body(&iface.types)?;
            iface.types.insert(name, ComponentType::Val(ty));
        } else if self.eat_keyword("variant") {
            let name = self.expect_ident()?;
            let ty = self.parse_variant_body(&iface.types)?;
            iface.types.insert(name, ComponentType::Val(ty));
        } else if self.eat_keyword("enum") {
            let name = self.expect_ident()?;
            let ty = self.parse_enum_body()?;
            iface.types.insert(name, ComponentType::Val(ty));
        } else if self.eat_keyword("flags") {
            let name = self.expect_ident()?;
            let ty = self.parse_flags_body()?;
            iface.types.insert(name, ComponentType::Val(ty));
        } else if self.eat_keyword("type") {
            let name = self.expect_ident()?;
            self.expect(TokenKind::Equals)?;
            let ty = self.parse_valtype(&iface.types)?;
            self.expect(TokenKind::Semicolon)?;
            iface.types.insert(name, ComponentType::Val(ty));
        } else if self.eat_keyword("resource") {
            let name = self.expect_ident()?;
            self.parse_resource_item(&name, iface)?;
        } else {
            // Function item: `name: [async] func(...) -> ...;`
            let name = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let is_async = self.eat_keyword("async");
            self.expect_keyword("func")?;
            let fty = self.parse_func_sig(&iface.types, is_async)?;
            self.expect(TokenKind::Semicolon)?;
            iface.funcs.insert(name, fty);
        }
        Ok(())
    }

    fn parse_resource_item(
        &mut self,
        res_name: &str,
        iface: &mut InstanceType,
    ) -> ComponentResult<()> {
        let res_id = fresh_resource_type_id();
        iface
            .types
            .insert(res_name.to_owned(), ComponentType::Resource(res_id));

        if self.eat(TokenKind::Semicolon) {
            return Ok(());
        }

        self.expect(TokenKind::LBrace)?;
        loop {
            self.skip_gates()?;
            if self.eat(TokenKind::RBrace) {
                break;
            }
            if self.eat_keyword("constructor") {
                let params = self.parse_param_list(&iface.types)?;
                self.expect(TokenKind::Semicolon)?;
                let cname = format!("[constructor]{res_name}");
                iface.funcs.insert(
                    cname,
                    ComponentFuncType::new(params, Some(ValType::Own(res_id))),
                );
            } else {
                let item_name = self.expect_ident()?;
                self.expect(TokenKind::Colon)?;
                if self.eat_keyword("static") {
                    let is_async = self.eat_keyword("async");
                    self.expect_keyword("func")?;
                    let sig = self.parse_func_sig(&iface.types, is_async)?;
                    self.expect(TokenKind::Semicolon)?;
                    let sname = format!("[static]{res_name}.{item_name}");
                    iface.funcs.insert(sname, sig);
                } else {
                    let is_async = self.eat_keyword("async");
                    if self.eat_keyword("static") {
                        self.expect_keyword("func")?;
                        let sig = self.parse_func_sig(&iface.types, is_async)?;
                        self.expect(TokenKind::Semicolon)?;
                        let sname = format!("[static]{res_name}.{item_name}");
                        iface.funcs.insert(sname, sig);
                    } else {
                        self.expect_keyword("func")?;
                        let mut sig = self.parse_func_sig(&iface.types, is_async)?;
                        self.expect(TokenKind::Semicolon)?;
                        sig.params
                            .insert(0, ("self".to_owned(), ValType::Borrow(res_id)));
                        let mname = format!("[method]{res_name}.{item_name}");
                        iface.funcs.insert(mname, sig);
                    }
                }
            }
        }
        Ok(())
    }

    fn parse_world_body(
        &mut self,
    ) -> ComponentResult<(ComponentType, BTreeMap<String, ComponentType>)> {
        self.expect(TokenKind::LBrace)?;
        let mut type_env = BTreeMap::new();
        let mut imports = BTreeMap::new();
        let mut exports = BTreeMap::new();

        loop {
            self.skip_gates()?;
            if self.eat(TokenKind::RBrace) {
                break;
            }
            if self.eat_keyword("use") {
                self.parse_use_decl(&mut type_env)?;
            } else if self.eat_keyword("record") {
                let name = self.expect_ident()?;
                let ty = self.parse_record_body(&type_env)?;
                type_env.insert(name, ComponentType::Val(ty));
            } else if self.eat_keyword("variant") {
                let name = self.expect_ident()?;
                let ty = self.parse_variant_body(&type_env)?;
                type_env.insert(name, ComponentType::Val(ty));
            } else if self.eat_keyword("enum") {
                let name = self.expect_ident()?;
                let ty = self.parse_enum_body()?;
                type_env.insert(name, ComponentType::Val(ty));
            } else if self.eat_keyword("flags") {
                let name = self.expect_ident()?;
                let ty = self.parse_flags_body()?;
                type_env.insert(name, ComponentType::Val(ty));
            } else if self.eat_keyword("type") {
                let name = self.expect_ident()?;
                self.expect(TokenKind::Equals)?;
                let ty = self.parse_valtype(&type_env)?;
                self.expect(TokenKind::Semicolon)?;
                type_env.insert(name, ComponentType::Val(ty));
            } else if self.eat_keyword("import") {
                let (name, item) = self.parse_world_extern(&type_env)?;
                imports.insert(name, item);
            } else if self.eat_keyword("export") {
                let (name, item) = self.parse_world_extern(&type_env)?;
                exports.insert(name, item);
            } else if self.eat_keyword("include") {
                let path = self.parse_use_path()?;
                let mut renames: BTreeMap<String, String> = BTreeMap::new();
                if self.eat_keyword("with") {
                    self.expect(TokenKind::LBrace)?;
                    while !self.eat(TokenKind::RBrace) {
                        let old_name = self.expect_ident()?;
                        self.expect_keyword("as")?;
                        let new_name = self.expect_ident()?;
                        if renames.insert(old_name.clone(), new_name).is_some() {
                            return Err(ComponentError::wit(format!(
                                "duplicate rename entry '{old_name}' in 'include {path} with {{ ... }}'"
                            )));
                        }
                        if !self.eat(TokenKind::Comma) {
                            self.expect(TokenKind::RBrace)?;
                            break;
                        }
                    }
                    let _ = self.eat(TokenKind::Semicolon);
                } else {
                    self.expect(TokenKind::Semicolon)?;
                }
                if let Some((
                    ComponentType::Component {
                        imports: inc_imports,
                        exports: inc_exports,
                    },
                    inc_types,
                )) = self.lookup_world(&path)
                {
                    let inc_imports = inc_imports.clone();
                    let inc_exports = inc_exports.clone();
                    let inc_types = inc_types.cloned();

                    // Validate every `with { src as dst }` source exists in the included world.
                    for src_name in renames.keys() {
                        let exists = inc_imports.contains_key(src_name)
                            || inc_exports.contains_key(src_name)
                            || inc_types
                                .as_ref()
                                .is_some_and(|wt| wt.contains_key(src_name));
                        if !exists {
                            return Err(ComponentError::wit(format!(
                                "world '{path}' does not declare '{src_name}' referenced in 'include ... with'"
                            )));
                        }
                    }

                    // Validate and merge included imports (detecting destination collisions).
                    let mut seen_imp_dst = BTreeSet::new();
                    let mut staged_imports = Vec::with_capacity(inc_imports.len());
                    for (k, v) in inc_imports {
                        let was_renamed = renames.contains_key(&k);
                        let renamed = renames.get(&k).cloned().unwrap_or(k);
                        if !seen_imp_dst.insert(renamed.clone()) {
                            return Err(ComponentError::wit(format!(
                                "conflicting import destination '{renamed}' in 'include {path} with'"
                            )));
                        }
                        if let Some(existing) = imports.get(&renamed) {
                            let allow_interface_union = !was_renamed
                                && matches!(existing, ComponentType::Instance(_))
                                && existing == &v;
                            if !allow_interface_union {
                                return Err(ComponentError::wit(format!(
                                    "conflicting import '{renamed}' when including world '{path}'"
                                )));
                            }
                        }
                        staged_imports.push((renamed, v));
                    }

                    // Validate and merge included exports (detecting destination collisions).
                    let mut seen_exp_dst = BTreeSet::new();
                    let mut staged_exports = Vec::with_capacity(inc_exports.len());
                    for (k, v) in inc_exports {
                        let renamed = renames.get(&k).cloned().unwrap_or(k);
                        if !seen_exp_dst.insert(renamed.clone()) {
                            return Err(ComponentError::wit(format!(
                                "conflicting export destination '{renamed}' in 'include {path} with'"
                            )));
                        }
                        if exports.contains_key(&renamed) {
                            return Err(ComponentError::wit(format!(
                                "conflicting export '{renamed}' when including world '{path}'"
                            )));
                        }
                        staged_exports.push((renamed, v));
                    }

                    // Validate and merge included world types.
                    let mut staged_types = Vec::new();
                    if let Some(wt) = inc_types {
                        let mut seen_type_dst = BTreeSet::new();
                        for (k, v) in wt {
                            let was_renamed = renames.contains_key(&k);
                            let renamed = renames.get(&k).cloned().unwrap_or(k);
                            if !seen_type_dst.insert(renamed.clone()) {
                                return Err(ComponentError::wit(format!(
                                    "conflicting type destination '{renamed}' in 'include {path} with'"
                                )));
                            }
                            if let Some(existing) = type_env.get(&renamed)
                                && (was_renamed || existing != &v)
                            {
                                return Err(ComponentError::wit(format!(
                                    "conflicting type '{renamed}' when including world '{path}'"
                                )));
                            }
                            staged_types.push((renamed, v));
                        }
                    }

                    for (k, v) in staged_imports {
                        imports.entry(k).or_insert(v);
                    }
                    for (k, v) in staged_exports {
                        exports.insert(k, v);
                    }
                    for (k, v) in staged_types {
                        type_env.entry(k).or_insert(v);
                    }
                } else if self.strict_refs {
                    let expanded = self.resolve_alias_path(&path).to_owned();
                    self.deferred_refs.push(UnresolvedRef {
                        kind: UnresolvedRefKind::WorldInclude,
                        target: expanded,
                        raw: path,
                    });
                } else {
                    return Err(ComponentError::wit(format!(
                        "unresolved WIT world include '{path}'"
                    )));
                }
            } else {
                let tok = self.peek();
                return Err(ComponentError::wit(format!(
                    "unexpected token {:?} in world body",
                    tok.kind
                ))
                .at(tok.offset));
            }
        }

        Ok((ComponentType::Component { imports, exports }, type_env))
    }

    fn parse_world_extern(
        &mut self,
        type_env: &BTreeMap<String, ComponentType>,
    ) -> ComponentResult<(String, ComponentType)> {
        // Distinguish `name: [async] func(...)` / `name: interface { ... }` from `pkg:name/iface@ver;`
        let is_named_inline = matches!(self.peek_at(1).kind, TokenKind::Colon)
            && (matches!(
                &self.peek_at(2).kind,
                TokenKind::Ident(k) if k == "func" || k == "interface"
            ) || (matches!(&self.peek_at(2).kind, TokenKind::Ident(k) if k == "async")
                && matches!(&self.peek_at(3).kind, TokenKind::Ident(k) if k == "func")));

        if is_named_inline {
            let name = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let is_async = self.eat_keyword("async");
            if is_async || self.is_keyword("func") {
                self.expect_keyword("func")?;
                let fty = self.parse_func_sig(type_env, is_async)?;
                self.expect(TokenKind::Semicolon)?;
                return Ok((name, ComponentType::Func(fty)));
            }
            self.expect_keyword("interface")?;
            let iface = self.parse_interface_body()?;
            return Ok((name, ComponentType::Instance(iface)));
        }

        let path = self.parse_use_path()?;
        self.expect(TokenKind::Semicolon)?;
        let resolved = self
            .lookup_interface_with_key(&path)
            .map(|(k, iface)| (k, iface.clone()));
        if resolved.is_none() && self.strict_refs {
            let expanded = self.resolve_alias_path(&path).to_owned();
            self.deferred_refs.push(UnresolvedRef {
                kind: UnresolvedRefKind::Interface,
                target: expanded,
                raw: path.clone(),
            });
        }
        let effective = self.resolve_alias_path(&path).to_owned();
        let (canonical_name, iface) = match resolved {
            Some((resolved_key, iface)) => {
                // Preserve explicitly versioned qualified paths; otherwise adopt the canonical
                // resolved key (which fills in package prefix / SemVer version / alias target).
                let canonical = if effective.contains(':')
                    && effective.contains('/')
                    && effective.contains('@')
                {
                    effective
                } else {
                    resolved_key
                };
                (canonical, iface)
            }
            None => {
                let canonical = if !effective.contains(':') && !effective.contains('/') {
                    match &self.current_package {
                        Some(pkg) => pkg.interface_id(&effective),
                        None => effective,
                    }
                } else {
                    effective
                };
                (canonical, InstanceType::default())
            }
        };
        Ok((canonical_name, ComponentType::Instance(iface)))
    }

    fn parse_record_body(
        &mut self,
        type_env: &BTreeMap<String, ComponentType>,
    ) -> ComponentResult<ValType> {
        self.expect(TokenKind::LBrace)?;
        let mut fields = Vec::new();
        loop {
            if self.eat(TokenKind::RBrace) {
                break;
            }
            let fname = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let fty = self.parse_valtype(type_env)?;
            fields.push((fname, fty));
            if !self.eat(TokenKind::Comma) {
                self.expect(TokenKind::RBrace)?;
                break;
            }
        }
        if fields.is_empty() {
            return Err(ComponentError::wit("record must have at least one field"));
        }
        Ok(ValType::Record(fields))
    }

    fn parse_variant_body(
        &mut self,
        type_env: &BTreeMap<String, ComponentType>,
    ) -> ComponentResult<ValType> {
        self.expect(TokenKind::LBrace)?;
        let mut cases = Vec::new();
        loop {
            if self.eat(TokenKind::RBrace) {
                break;
            }
            let cname = self.expect_ident()?;
            let ty = if self.eat(TokenKind::LParen) {
                let t = self.parse_valtype(type_env)?;
                self.expect(TokenKind::RParen)?;
                Some(t)
            } else {
                None
            };
            cases.push(VariantCase { name: cname, ty });
            if !self.eat(TokenKind::Comma) {
                self.expect(TokenKind::RBrace)?;
                break;
            }
        }
        if cases.is_empty() {
            return Err(ComponentError::wit("variant must have at least one case"));
        }
        Ok(ValType::Variant(cases))
    }

    fn parse_enum_body(&mut self) -> ComponentResult<ValType> {
        self.expect(TokenKind::LBrace)?;
        let mut cases = Vec::new();
        loop {
            if self.eat(TokenKind::RBrace) {
                break;
            }
            cases.push(self.expect_ident()?);
            if !self.eat(TokenKind::Comma) {
                self.expect(TokenKind::RBrace)?;
                break;
            }
        }
        if cases.is_empty() {
            return Err(ComponentError::wit("enum must have at least one case"));
        }
        Ok(ValType::Enum(cases))
    }

    fn parse_flags_body(&mut self) -> ComponentResult<ValType> {
        self.expect(TokenKind::LBrace)?;
        let mut labels = Vec::new();
        loop {
            if self.eat(TokenKind::RBrace) {
                break;
            }
            labels.push(self.expect_ident()?);
            if !self.eat(TokenKind::Comma) {
                self.expect(TokenKind::RBrace)?;
                break;
            }
        }
        if labels.is_empty() {
            return Err(ComponentError::wit("flags must have at least one flag"));
        }
        Ok(ValType::Flags(labels))
    }

    fn parse_param_list(
        &mut self,
        type_env: &BTreeMap<String, ComponentType>,
    ) -> ComponentResult<Vec<(String, ValType)>> {
        self.expect(TokenKind::LParen)?;
        let mut params = Vec::new();
        loop {
            if self.eat(TokenKind::RParen) {
                break;
            }
            let pname = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let pty = self.parse_valtype(type_env)?;
            params.push((pname, pty));
            if !self.eat(TokenKind::Comma) {
                self.expect(TokenKind::RParen)?;
                break;
            }
        }
        Ok(params)
    }

    fn parse_func_sig(
        &mut self,
        type_env: &BTreeMap<String, ComponentType>,
        is_async: bool,
    ) -> ComponentResult<ComponentFuncType> {
        let params = self.parse_param_list(type_env)?;
        let result = if self.eat(TokenKind::Arrow) {
            if self.peek().kind == TokenKind::LParen {
                let named = self.parse_param_list(type_env)?;
                if named.is_empty() {
                    None
                } else if named.len() == 1 {
                    Some(named.into_iter().next().unwrap().1)
                } else {
                    Some(ValType::Record(named))
                }
            } else {
                Some(self.parse_valtype(type_env)?)
            }
        } else {
            None
        };
        Ok(ComponentFuncType::new(params, result).with_async(is_async))
    }

    fn parse_valtype(
        &mut self,
        type_env: &BTreeMap<String, ComponentType>,
    ) -> ComponentResult<ValType> {
        let tok = self.bump();
        let name = match tok.kind {
            TokenKind::Ident(s) => s,
            TokenKind::EscapedIdent(s) => {
                return resolve_named_type(&s, type_env, tok.offset);
            }
            other => {
                return Err(
                    ComponentError::wit(format!("expected type name, found {other:?}"))
                        .at(tok.offset),
                );
            }
        };

        match name.as_str() {
            "bool" => Ok(ValType::Bool),
            "s8" => Ok(ValType::S8),
            "u8" => Ok(ValType::U8),
            "s16" => Ok(ValType::S16),
            "u16" => Ok(ValType::U16),
            "s32" => Ok(ValType::S32),
            "u32" => Ok(ValType::U32),
            "s64" => Ok(ValType::S64),
            "u64" => Ok(ValType::U64),
            "f32" | "float32" => Ok(ValType::F32),
            "f64" | "float64" => Ok(ValType::F64),
            "char" => Ok(ValType::Char),
            "string" => Ok(ValType::String),
            "list" => {
                self.expect(TokenKind::LAngle)?;
                let elem = self.parse_valtype(type_env)?;
                self.expect(TokenKind::RAngle)?;
                Ok(ValType::list(elem))
            }
            "option" => {
                self.expect(TokenKind::LAngle)?;
                let inner = self.parse_valtype(type_env)?;
                self.expect(TokenKind::RAngle)?;
                Ok(ValType::option(inner))
            }
            "result" => {
                if !self.eat(TokenKind::LAngle) {
                    return Ok(ValType::result(None, None));
                }
                let ok = if self.eat(TokenKind::Underscore) {
                    None
                } else {
                    Some(self.parse_valtype(type_env)?)
                };
                let err = if self.eat(TokenKind::Comma) {
                    if self.eat(TokenKind::Underscore) {
                        None
                    } else {
                        Some(self.parse_valtype(type_env)?)
                    }
                } else {
                    None
                };
                self.expect(TokenKind::RAngle)?;
                Ok(ValType::result(ok, err))
            }
            "tuple" => {
                self.expect(TokenKind::LAngle)?;
                let mut elems = Vec::new();
                loop {
                    if self.eat(TokenKind::RAngle) {
                        break;
                    }
                    elems.push(self.parse_valtype(type_env)?);
                    if !self.eat(TokenKind::Comma) {
                        self.expect(TokenKind::RAngle)?;
                        break;
                    }
                }
                if elems.is_empty() {
                    return Err(
                        ComponentError::wit("tuple must have at least one element").at(tok.offset)
                    );
                }
                Ok(ValType::Tuple(elems))
            }
            "own" => {
                self.expect(TokenKind::LAngle)?;
                let rname = self.expect_ident()?;
                self.expect(TokenKind::RAngle)?;
                let id = resolve_resource_id(&rname, type_env, tok.offset)?;
                Ok(ValType::Own(id))
            }
            "borrow" => {
                self.expect(TokenKind::LAngle)?;
                let rname = self.expect_ident()?;
                self.expect(TokenKind::RAngle)?;
                let id = resolve_resource_id(&rname, type_env, tok.offset)?;
                Ok(ValType::Borrow(id))
            }
            "future" => {
                if self.eat(TokenKind::LAngle) {
                    let inner = self.parse_valtype(type_env)?;
                    self.expect(TokenKind::RAngle)?;
                    if inner.contains_borrow() {
                        return Err(ComponentError::wit(
                            "future payload type cannot transitively contain a borrow handle",
                        )
                        .at(tok.offset));
                    }
                    Ok(ValType::future(Some(inner)))
                } else {
                    Ok(ValType::future(None))
                }
            }
            "stream" => {
                if self.eat(TokenKind::LAngle) {
                    let inner = self.parse_valtype(type_env)?;
                    self.expect(TokenKind::RAngle)?;
                    if inner.contains_borrow() {
                        return Err(ComponentError::wit(
                            "stream payload type cannot transitively contain a borrow handle",
                        )
                        .at(tok.offset));
                    }
                    Ok(ValType::stream(Some(inner)))
                } else {
                    Ok(ValType::stream(None))
                }
            }
            "error-context" => Ok(ValType::ErrorContext),
            other => resolve_named_type(other, type_env, tok.offset),
        }
    }
}

fn resolve_named_type(
    name: &str,
    type_env: &BTreeMap<String, ComponentType>,
    offset: usize,
) -> ComponentResult<ValType> {
    match type_env.get(name) {
        Some(ComponentType::Val(vt)) => Ok(vt.clone()),
        Some(ComponentType::Resource(id)) => Ok(ValType::Own(*id)),
        _ => Err(ComponentError::wit(format!("unknown WIT type '{name}'")).at(offset)),
    }
}

fn resolve_resource_id(
    name: &str,
    type_env: &BTreeMap<String, ComponentType>,
    offset: usize,
) -> ComponentResult<ResourceTypeId> {
    match type_env.get(name) {
        Some(ComponentType::Resource(id)) => Ok(*id),
        _ => Err(ComponentError::wit(format!("'{name}' is not a resource type")).at(offset)),
    }
}

fn local_name_from_wit_path(path: &str) -> &str {
    let without_ver = path.split('@').next().unwrap_or(path);
    without_ver.rsplit('/').next().unwrap_or(without_ver)
}

// -----------------------------------------------------------------------------
// Multi-file `wit/` + `wit/deps/` Directory Resolver
// -----------------------------------------------------------------------------

const MAX_WIT_DEPS_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingKind {
    Interface,
    World,
}

#[derive(Clone, Debug)]
struct PendingTopItem {
    kind: PendingKind,
    package: Option<WitPackageName>,
    name: String,
    body_tokens: Vec<Token>,
    source_path: PathBuf,
    top_use_aliases: BTreeMap<String, String>,
    is_root: bool,
}

struct ScannedFile {
    file_package: Option<WitPackageName>,
    items: Vec<PendingTopItem>,
}

/// Scans a single tokenized WIT file into its optional file-level `package ns:name@ver;` header
/// and individual top-level `interface` / `world` body token slices with complete block-scoped
/// top-level `use` aliases attached.
fn scan_wit_file(
    tokens: Vec<Token>,
    source_path: &Path,
    is_root: bool,
) -> ComponentResult<ScannedFile> {
    let empty_ifaces = BTreeMap::new();
    let empty_worlds = BTreeMap::new();
    let empty_world_types = BTreeMap::new();
    let mut scanner = Parser::new(tokens, &empty_ifaces, &empty_worlds, &empty_world_types);
    scanner.skip_gates()?;

    let mut file_package: Option<WitPackageName> = None;
    let mut items = Vec::new();

    if scanner.eat_keyword("package") {
        let pkg = scanner.parse_package_name()?;
        if scanner.eat(TokenKind::LBrace) {
            file_package = Some(pkg.clone());
            scan_package_block_items(&mut scanner, Some(pkg), source_path, is_root, &mut items)?;
            scanner.expect(TokenKind::RBrace)?;
            // Support additional top-level `package ... { ... }` blocks in the same file.
            loop {
                scanner.skip_gates()?;
                if !scanner.eat_keyword("package") {
                    break;
                }
                let next_pkg = scanner.parse_package_name()?;
                scanner.expect(TokenKind::LBrace)?;
                scan_package_block_items(
                    &mut scanner,
                    Some(next_pkg),
                    source_path,
                    is_root,
                    &mut items,
                )?;
                scanner.expect(TokenKind::RBrace)?;
            }
        } else {
            scanner.expect(TokenKind::Semicolon)?;
            file_package = Some(pkg.clone());
            scan_package_block_items(&mut scanner, Some(pkg), source_path, is_root, &mut items)?;
        }
    } else {
        scan_package_block_items(&mut scanner, None, source_path, is_root, &mut items)?;
    }

    if scanner.peek().kind != TokenKind::Eof {
        let tok = scanner.peek();
        return Err(ComponentError::wit(format!(
            "unexpected token {:?} at top level in '{}'",
            tok.kind,
            source_path.display()
        ))
        .at(tok.offset));
    }

    Ok(ScannedFile {
        file_package,
        items,
    })
}

fn scan_package_block_items(
    scanner: &mut Parser<'_>,
    current_pkg: Option<WitPackageName>,
    source_path: &Path,
    is_root: bool,
    out: &mut Vec<PendingTopItem>,
) -> ComponentResult<()> {
    let mut block_aliases = BTreeMap::new();
    let mut block_items = Vec::new();
    loop {
        scanner.skip_gates()?;
        if scanner.peek().kind == TokenKind::Eof || scanner.peek().kind == TokenKind::RBrace {
            break;
        }
        if scanner.eat_keyword("interface") {
            let name = scanner.expect_ident()?;
            let body_tokens = capture_braced_tokens(scanner, source_path)?;
            block_items.push(PendingTopItem {
                kind: PendingKind::Interface,
                package: current_pkg.clone(),
                name,
                body_tokens,
                source_path: source_path.to_path_buf(),
                top_use_aliases: BTreeMap::new(),
                is_root,
            });
        } else if scanner.eat_keyword("world") {
            let name = scanner.expect_ident()?;
            let body_tokens = capture_braced_tokens(scanner, source_path)?;
            block_items.push(PendingTopItem {
                kind: PendingKind::World,
                package: current_pkg.clone(),
                name,
                body_tokens,
                source_path: source_path.to_path_buf(),
                top_use_aliases: BTreeMap::new(),
                is_root,
            });
        } else if scanner.eat_keyword("use") {
            let path = scanner.parse_use_path()?;
            let alias = if scanner.eat_keyword("as") {
                scanner.expect_ident()?
            } else {
                local_name_from_wit_path(&path).to_owned()
            };
            scanner.expect(TokenKind::Semicolon)?;
            block_aliases.insert(alias, path);
        } else if scanner.eat_keyword("package") {
            let nested_pkg = scanner.parse_package_name()?;
            scanner.expect(TokenKind::LBrace)?;
            scan_package_block_items(scanner, Some(nested_pkg), source_path, is_root, out)?;
            scanner.expect(TokenKind::RBrace)?;
        } else {
            let tok = scanner.peek();
            return Err(ComponentError::wit(format!(
                "expected 'interface', 'world', or 'package', found {:?} in '{}'",
                tok.kind,
                source_path.display()
            ))
            .at(tok.offset));
        }
    }
    // Attach the complete package-block alias map so aliases declared after an interface or
    // world remain visible everywhere in the same file/package block.
    for item in &mut block_items {
        item.top_use_aliases = block_aliases.clone();
    }
    out.extend(block_items);
    Ok(())
}

fn capture_braced_tokens(
    scanner: &mut Parser<'_>,
    source_path: &Path,
) -> ComponentResult<Vec<Token>> {
    let start_pos = scanner.pos;
    if scanner.peek().kind != TokenKind::LBrace {
        let tok = scanner.peek();
        return Err(ComponentError::wit(format!(
            "expected '{{' in '{}', found {:?}",
            source_path.display(),
            tok.kind
        ))
        .at(tok.offset));
    }
    let mut depth = 0usize;
    loop {
        let tok = scanner.bump();
        match tok.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            TokenKind::Eof => {
                return Err(ComponentError::wit(format!(
                    "unterminated '{{' block in '{}'",
                    source_path.display()
                ))
                .at(tok.offset));
            }
            _ => {}
        }
    }
    let mut slice = scanner.tokens[start_pos..scanner.pos].to_vec();
    let eof_offset = slice.last().map_or(0, |t| t.offset);
    slice.push(Token {
        kind: TokenKind::Eof,
        offset: eof_offset,
    });
    Ok(slice)
}

fn collect_wit_files_in_dir(dir: &Path) -> ComponentResult<Vec<PathBuf>> {
    let entries = fs::read_dir(dir).map_err(|err| {
        ComponentError::wit(format!(
            "failed to read WIT directory '{}': {err}",
            dir.display()
        ))
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            ComponentError::wit(format!(
                "failed to read entry in WIT directory '{}': {err}",
                dir.display()
            ))
        })?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("wit") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn collect_dep_wit_groups(
    deps_root: &Path,
    cur_dir: &Path,
    depth: usize,
    flat_files: &mut Vec<PathBuf>,
    dir_groups: &mut BTreeMap<PathBuf, Vec<PathBuf>>,
) -> ComponentResult<()> {
    if depth > MAX_WIT_DEPS_DEPTH {
        return Err(ComponentError::wit(format!(
            "WIT deps directory nesting exceeds maximum depth ({MAX_WIT_DEPS_DEPTH}) at '{}'",
            cur_dir.display()
        )));
    }
    let entries = fs::read_dir(cur_dir).map_err(|err| {
        ComponentError::wit(format!(
            "failed to read WIT deps directory '{}': {err}",
            cur_dir.display()
        ))
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            ComponentError::wit(format!(
                "failed to read entry in WIT deps directory '{}': {err}",
                cur_dir.display()
            ))
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        let meta = fs::metadata(&path).map_err(|err| {
            ComponentError::wit(format!(
                "failed to inspect WIT dep path '{}': {err}",
                path.display()
            ))
        })?;
        if meta.is_dir() {
            collect_dep_wit_groups(deps_root, &path, depth + 1, flat_files, dir_groups)?;
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("wit") {
            if cur_dir == deps_root {
                flat_files.push(path);
            } else {
                dir_groups
                    .entry(cur_dir.to_path_buf())
                    .or_default()
                    .push(path);
            }
        }
    }
    Ok(())
}

fn scan_directory_package_group(
    dir_label: &Path,
    files: &[PathBuf],
    is_root: bool,
) -> ComponentResult<(Option<WitPackageName>, Vec<PendingTopItem>)> {
    let mut consistent_pkg: Option<(WitPackageName, PathBuf)> = None;
    let mut scanned_files: Vec<(PathBuf, ScannedFile)> = Vec::with_capacity(files.len());

    for file in files {
        let source = fs::read_to_string(file).map_err(|err| {
            ComponentError::wit(format!(
                "failed to read WIT file '{}': {err}",
                file.display()
            ))
        })?;
        let tokens = Lexer::new(&source).tokenize().map_err(|err| {
            ComponentError::wit(format!("in '{}': {}", file.display(), err.message))
        })?;
        let scanned = scan_wit_file(tokens, file, is_root)?;
        if let Some(pkg) = &scanned.file_package {
            if let Some((prev_pkg, prev_file)) = &consistent_pkg {
                if prev_pkg != pkg {
                    return Err(ComponentError::wit(format!(
                        "inconsistent package declarations in '{}': '{}' declares '{}' while '{}' declares '{}'",
                        dir_label.display(),
                        prev_file.display(),
                        prev_pkg.display_name(),
                        file.display(),
                        pkg.display_name()
                    )));
                }
            } else {
                consistent_pkg = Some((pkg.clone(), file.clone()));
            }
        }
        scanned_files.push((file.clone(), scanned));
    }

    let resolved_pkg = consistent_pkg.map(|(pkg, _)| pkg);
    let mut all_items = Vec::new();
    for (_, mut scanned) in scanned_files {
        for item in &mut scanned.items {
            if item.package.is_none() {
                item.package = resolved_pkg.clone();
            }
        }
        all_items.extend(scanned.items);
    }

    Ok((resolved_pkg, all_items))
}

fn package_key(pkg: &Option<WitPackageName>) -> String {
    match pkg {
        Some(p) => p.display_name(),
        None => String::new(),
    }
}

#[derive(Default)]
struct DirResolveCtx {
    declared: DeclaredIndex,
    known_interfaces: BTreeMap<String, InstanceType>,
    per_pkg_interfaces: BTreeMap<String, BTreeMap<String, InstanceType>>,
    known_worlds: BTreeMap<String, ComponentType>,
    known_world_types: WorldTypesMap,
    per_pkg_worlds: BTreeMap<String, BTreeMap<String, ComponentType>>,
    per_pkg_world_types: BTreeMap<String, WorldTypesMap>,
    known_packages: BTreeSet<String>,
}

impl DirResolveCtx {
    fn register_declared_items(&mut self, items: &[PendingTopItem]) {
        for item in items {
            let pkey = package_key(&item.package);
            if let Some(pkg) = &item.package {
                self.known_packages.insert(pkg.display_name());
            }
            match item.kind {
                PendingKind::Interface => {
                    self.declared
                        .per_pkg_interfaces
                        .entry(pkey)
                        .or_default()
                        .insert(item.name.clone());
                    if let Some(pkg) = &item.package {
                        self.declared
                            .qualified_interfaces
                            .insert(pkg.interface_id(&item.name));
                    }
                }
                PendingKind::World => {
                    self.declared
                        .per_pkg_worlds
                        .entry(pkey)
                        .or_default()
                        .insert(item.name.clone());
                    if let Some(pkg) = &item.package {
                        self.declared
                            .qualified_worlds
                            .insert(pkg.interface_id(&item.name));
                    }
                }
            }
        }
    }
}

fn is_local_wit_ref(target: &str) -> bool {
    !target.contains(':') && !target.contains('/')
}

fn is_known_package_ref(target: &str, known_packages: &BTreeSet<String>) -> bool {
    let target_pkg = target.split('/').next().unwrap_or("");
    if target_pkg.is_empty() {
        return false;
    }
    let prefix = format!("{target_pkg}@");
    known_packages
        .iter()
        .any(|p| p == target_pkg || p.starts_with(&prefix))
}

fn is_stubbable_ref(uref: &UnresolvedRef, ctx: &DirResolveCtx, allow_external_stub: bool) -> bool {
    allow_external_stub
        && uref.kind == UnresolvedRefKind::Interface
        && !is_local_wit_ref(&uref.target)
        && !is_known_package_ref(&uref.target, &ctx.known_packages)
}

fn format_unresolved_ref_error(
    item: &PendingTopItem,
    scope_kind: &str,
    uref: &UnresolvedRef,
) -> ComponentError {
    let what = match uref.kind {
        UnresolvedRefKind::Interface => "WIT interface reference",
        UnresolvedRefKind::WorldInclude => "WIT world include",
    };
    if uref.raw == uref.target {
        ComponentError::wit(format!(
            "in '{}' ({scope_kind} '{}'): unresolved {what} '{}'",
            item.source_path.display(),
            item.name,
            uref.target
        ))
    } else {
        ComponentError::wit(format!(
            "in '{}' ({scope_kind} '{}'): unresolved {what} '{}' (aliased to '{}')",
            item.source_path.display(),
            item.name,
            uref.raw,
            uref.target
        ))
    }
}

type ResolvedInterfaceEntry = (bool, Option<WitPackageName>, String, InstanceType);

fn resolve_interface_items(
    items: Vec<PendingTopItem>,
    ctx: &mut DirResolveCtx,
    allow_external_stub: bool,
) -> ComponentResult<Vec<ResolvedInterfaceEntry>> {
    let empty_worlds = BTreeMap::new();
    let empty_world_types = BTreeMap::new();
    let mut pending = items;
    let mut resolved = Vec::new();

    // Outer loop alternates strict fixed-point passes with stubbing ONLY items whose EVERY
    // unresolved reference is an out-of-tree external interface (never local/known-pkg cycles).
    loop {
        // Strict fixed-point passes using the pre-indexed declaration set so file order never
        // causes an early fallback version to override an exact or higher declared version.
        loop {
            let mut next_pending = Vec::new();
            let mut made_progress = false;

            for item in pending {
                let pkey = package_key(&item.package);
                let mut parser = Parser::new(
                    item.body_tokens.clone(),
                    &ctx.known_interfaces,
                    &empty_worlds,
                    &empty_world_types,
                );
                parser.declared = Some(&ctx.declared);
                parser.current_package = item.package.clone();
                parser.top_use_aliases = item.top_use_aliases.clone();
                if let Some(locals) = ctx.per_pkg_interfaces.get(&pkey) {
                    parser.local_interfaces = locals.clone();
                }
                parser.strict_refs = true;

                match parser.parse_interface_body() {
                    Ok(iface) => {
                        if !parser.deferred_refs.is_empty() {
                            next_pending.push(item);
                        } else {
                            if let Some(pkg) = &item.package {
                                ctx.known_interfaces
                                    .insert(pkg.interface_id(&item.name), iface.clone());
                            }
                            ctx.per_pkg_interfaces
                                .entry(pkey)
                                .or_default()
                                .insert(item.name.clone(), iface.clone());
                            resolved.push((item.is_root, item.package, item.name, iface));
                            made_progress = true;
                        }
                    }
                    Err(err) => {
                        if !parser.deferred_refs.is_empty() {
                            next_pending.push(item);
                        } else {
                            let mut wrapped = ComponentError::wit(format!(
                                "in '{}' (interface '{}'): {}",
                                item.source_path.display(),
                                item.name,
                                err.message
                            ));
                            wrapped.offset = err.offset;
                            return Err(wrapped);
                        }
                    }
                }
            }

            pending = next_pending;
            if pending.is_empty() || !made_progress {
                break;
            }
        }

        if pending.is_empty() {
            break;
        }

        // Probe every remaining pending item to see if ALL of its unresolved references are
        // stubbable out-of-tree external interfaces.
        let mut still_pending = Vec::new();
        let mut stub_progress = false;
        let mut first_error: Option<ComponentError> = None;

        for item in pending {
            let pkey = package_key(&item.package);
            let mut probe = Parser::new(
                item.body_tokens.clone(),
                &ctx.known_interfaces,
                &empty_worlds,
                &empty_world_types,
            );
            probe.declared = Some(&ctx.declared);
            probe.current_package = item.package.clone();
            probe.top_use_aliases = item.top_use_aliases.clone();
            if let Some(locals) = ctx.per_pkg_interfaces.get(&pkey) {
                probe.local_interfaces = locals.clone();
            }
            probe.strict_refs = true;
            let probe_res = probe.parse_interface_body();

            if probe.deferred_refs.is_empty() {
                if let Err(err) = probe_res {
                    let mut wrapped = ComponentError::wit(format!(
                        "in '{}' (interface '{}'): {}",
                        item.source_path.display(),
                        item.name,
                        err.message
                    ));
                    wrapped.offset = err.offset;
                    return Err(wrapped);
                }
            } else if let Some(bad_ref) = probe
                .deferred_refs
                .iter()
                .find(|uref| !is_stubbable_ref(uref, ctx, allow_external_stub))
            {
                if first_error.is_none() {
                    first_error = Some(format_unresolved_ref_error(&item, "interface", bad_ref));
                }
                still_pending.push(item);
                continue;
            }

            let mut parser = Parser::new(
                item.body_tokens,
                &ctx.known_interfaces,
                &empty_worlds,
                &empty_world_types,
            );
            parser.declared = Some(&ctx.declared);
            parser.current_package = item.package.clone();
            parser.top_use_aliases = item.top_use_aliases;
            if let Some(locals) = ctx.per_pkg_interfaces.get(&pkey) {
                parser.local_interfaces = locals.clone();
            }
            let iface = parser.parse_interface_body().map_err(|err| {
                let mut wrapped = ComponentError::wit(format!(
                    "in '{}' (interface '{}'): {}",
                    item.source_path.display(),
                    item.name,
                    err.message
                ));
                wrapped.offset = err.offset;
                wrapped
            })?;
            if let Some(pkg) = &item.package {
                ctx.known_interfaces
                    .insert(pkg.interface_id(&item.name), iface.clone());
            }
            ctx.per_pkg_interfaces
                .entry(pkey)
                .or_default()
                .insert(item.name.clone(), iface.clone());
            resolved.push((item.is_root, item.package, item.name, iface));
            stub_progress = true;
        }

        pending = still_pending;
        if pending.is_empty() {
            break;
        }
        if !stub_progress {
            return Err(first_error.unwrap_or_else(|| {
                ComponentError::wit("unable to resolve cyclic or missing WIT interface references")
            }));
        }
    }

    Ok(resolved)
}

type ResolvedWorldEntry = (
    bool,
    Option<WitPackageName>,
    String,
    ComponentType,
    BTreeMap<String, ComponentType>,
);

fn resolve_world_items(
    items: Vec<PendingTopItem>,
    ctx: &mut DirResolveCtx,
    allow_external_stub: bool,
) -> ComponentResult<Vec<ResolvedWorldEntry>> {
    let mut pending = items;
    let mut resolved = Vec::new();

    loop {
        loop {
            let mut next_pending = Vec::new();
            let mut made_progress = false;

            for item in pending {
                let pkey = package_key(&item.package);
                let mut parser = Parser::new(
                    item.body_tokens.clone(),
                    &ctx.known_interfaces,
                    &ctx.known_worlds,
                    &ctx.known_world_types,
                );
                parser.declared = Some(&ctx.declared);
                parser.current_package = item.package.clone();
                parser.top_use_aliases = item.top_use_aliases.clone();
                if let Some(locals) = ctx.per_pkg_interfaces.get(&pkey) {
                    parser.local_interfaces = locals.clone();
                }
                if let Some(lw) = ctx.per_pkg_worlds.get(&pkey) {
                    parser.local_worlds = lw.clone();
                }
                if let Some(lwt) = ctx.per_pkg_world_types.get(&pkey) {
                    parser.local_world_types = lwt.clone();
                }
                parser.strict_refs = true;

                match parser.parse_world_body() {
                    Ok((world, wtypes)) => {
                        if !parser.deferred_refs.is_empty() {
                            next_pending.push(item);
                        } else {
                            if let Some(pkg) = &item.package {
                                let qname = pkg.interface_id(&item.name);
                                ctx.known_worlds.insert(qname.clone(), world.clone());
                                if !wtypes.is_empty() {
                                    ctx.known_world_types.insert(qname, wtypes.clone());
                                }
                            }
                            ctx.per_pkg_worlds
                                .entry(pkey.clone())
                                .or_default()
                                .insert(item.name.clone(), world.clone());
                            if !wtypes.is_empty() {
                                ctx.per_pkg_world_types
                                    .entry(pkey)
                                    .or_default()
                                    .insert(item.name.clone(), wtypes.clone());
                            }
                            resolved.push((item.is_root, item.package, item.name, world, wtypes));
                            made_progress = true;
                        }
                    }
                    Err(err) => {
                        if !parser.deferred_refs.is_empty() {
                            next_pending.push(item);
                        } else {
                            let mut wrapped = ComponentError::wit(format!(
                                "in '{}' (world '{}'): {}",
                                item.source_path.display(),
                                item.name,
                                err.message
                            ));
                            wrapped.offset = err.offset;
                            return Err(wrapped);
                        }
                    }
                }
            }

            pending = next_pending;
            if pending.is_empty() || !made_progress {
                break;
            }
        }

        if pending.is_empty() {
            break;
        }

        let mut still_pending = Vec::new();
        let mut stub_progress = false;
        let mut first_error: Option<ComponentError> = None;

        for item in pending {
            let pkey = package_key(&item.package);
            let mut probe = Parser::new(
                item.body_tokens.clone(),
                &ctx.known_interfaces,
                &ctx.known_worlds,
                &ctx.known_world_types,
            );
            probe.declared = Some(&ctx.declared);
            probe.current_package = item.package.clone();
            probe.top_use_aliases = item.top_use_aliases.clone();
            if let Some(locals) = ctx.per_pkg_interfaces.get(&pkey) {
                probe.local_interfaces = locals.clone();
            }
            if let Some(lw) = ctx.per_pkg_worlds.get(&pkey) {
                probe.local_worlds = lw.clone();
            }
            if let Some(lwt) = ctx.per_pkg_world_types.get(&pkey) {
                probe.local_world_types = lwt.clone();
            }
            probe.strict_refs = true;
            let probe_res = probe.parse_world_body();

            if probe.deferred_refs.is_empty() {
                if let Err(err) = probe_res {
                    let mut wrapped = ComponentError::wit(format!(
                        "in '{}' (world '{}'): {}",
                        item.source_path.display(),
                        item.name,
                        err.message
                    ));
                    wrapped.offset = err.offset;
                    return Err(wrapped);
                }
            } else if let Some(bad_ref) = probe
                .deferred_refs
                .iter()
                .find(|uref| !is_stubbable_ref(uref, ctx, allow_external_stub))
            {
                if first_error.is_none() {
                    first_error = Some(format_unresolved_ref_error(&item, "world", bad_ref));
                }
                still_pending.push(item);
                continue;
            }

            let mut parser = Parser::new(
                item.body_tokens,
                &ctx.known_interfaces,
                &ctx.known_worlds,
                &ctx.known_world_types,
            );
            parser.declared = Some(&ctx.declared);
            parser.current_package = item.package.clone();
            parser.top_use_aliases = item.top_use_aliases;
            if let Some(locals) = ctx.per_pkg_interfaces.get(&pkey) {
                parser.local_interfaces = locals.clone();
            }
            if let Some(lw) = ctx.per_pkg_worlds.get(&pkey) {
                parser.local_worlds = lw.clone();
            }
            if let Some(lwt) = ctx.per_pkg_world_types.get(&pkey) {
                parser.local_world_types = lwt.clone();
            }
            let (world, wtypes) = parser.parse_world_body().map_err(|err| {
                let mut wrapped = ComponentError::wit(format!(
                    "in '{}' (world '{}'): {}",
                    item.source_path.display(),
                    item.name,
                    err.message
                ));
                wrapped.offset = err.offset;
                wrapped
            })?;
            if let Some(pkg) = &item.package {
                let qname = pkg.interface_id(&item.name);
                ctx.known_worlds.insert(qname.clone(), world.clone());
                if !wtypes.is_empty() {
                    ctx.known_world_types.insert(qname, wtypes.clone());
                }
            }
            ctx.per_pkg_worlds
                .entry(pkey.clone())
                .or_default()
                .insert(item.name.clone(), world.clone());
            if !wtypes.is_empty() {
                ctx.per_pkg_world_types
                    .entry(pkey)
                    .or_default()
                    .insert(item.name.clone(), wtypes.clone());
            }
            resolved.push((item.is_root, item.package, item.name, world, wtypes));
            stub_progress = true;
        }

        pending = still_pending;
        if pending.is_empty() {
            break;
        }
        if !stub_progress {
            return Err(first_error.unwrap_or_else(|| {
                ComponentError::wit("unable to resolve cyclic or missing WIT world references")
            }));
        }
    }

    Ok(resolved)
}

fn check_duplicate_items(items: &[PendingTopItem]) -> ComponentResult<()> {
    let mut seen: BTreeMap<(String, String), (PendingKind, PathBuf)> = BTreeMap::new();
    for item in items {
        let pkey = package_key(&item.package);
        if let Some((prev_kind, prev_path)) = seen.insert(
            (pkey.clone(), item.name.clone()),
            (item.kind, item.source_path.clone()),
        ) {
            let cur_label = match item.kind {
                PendingKind::Interface => "interface",
                PendingKind::World => "world",
            };
            if prev_kind == item.kind {
                return Err(ComponentError::wit(format!(
                    "duplicate {cur_label} '{}' in package '{pkey}' (files '{}' and '{}')",
                    item.name,
                    prev_path.display(),
                    item.source_path.display()
                )));
            }
            let prev_label = match prev_kind {
                PendingKind::Interface => "interface",
                PendingKind::World => "world",
            };
            return Err(ComponentError::wit(format!(
                "duplicate item '{}' in package '{pkey}': {cur_label} in '{}' collides with {prev_label} in '{}'",
                item.name,
                item.source_path.display(),
                prev_path.display()
            )));
        }
    }
    Ok(())
}

fn resolve_wit_dir_impl(dir: &Path) -> ComponentResult<WitPackageSet> {
    let meta = fs::metadata(dir).map_err(|err| {
        ComponentError::wit(format!(
            "failed to read WIT directory '{}': {err}",
            dir.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(ComponentError::wit(format!(
            "WIT path '{}' is not a directory",
            dir.display()
        )));
    }

    let root_files = collect_wit_files_in_dir(dir)?;
    if root_files.is_empty() {
        return Err(ComponentError::wit(format!(
            "WIT directory '{}' contains no .wit files",
            dir.display()
        )));
    }

    let mut source_files = root_files.clone();
    let (root_pkg, root_items) = scan_directory_package_group(dir, &root_files, true)?;

    // Collect and scan all dependency packages under `wit/deps/`.
    let mut dep_items = Vec::new();
    let deps_dir = dir.join("deps");
    if deps_dir.is_dir() {
        let mut flat_dep_files = Vec::new();
        let mut dep_dir_groups = BTreeMap::new();
        collect_dep_wit_groups(
            &deps_dir,
            &deps_dir,
            0,
            &mut flat_dep_files,
            &mut dep_dir_groups,
        )?;
        for flat_file in &flat_dep_files {
            source_files.push(flat_file.clone());
            let (_, items) =
                scan_directory_package_group(flat_file, std::slice::from_ref(flat_file), false)?;
            dep_items.extend(items);
        }
        for (group_dir, files) in &dep_dir_groups {
            source_files.extend(files.iter().cloned());
            let (_, items) = scan_directory_package_group(group_dir, files, false)?;
            dep_items.extend(items);
        }
    }
    source_files.sort();
    source_files.dedup();

    // Check one unified `(package_id, item_name)` namespace across interfaces, worlds, root, and
    // `deps/` before resolving any bodies.
    let mut all_items = Vec::with_capacity(dep_items.len() + root_items.len());
    all_items.extend(dep_items);
    all_items.extend(root_items);
    check_duplicate_items(&all_items)?;

    let mut ctx = DirResolveCtx::default();
    ctx.register_declared_items(&all_items);

    let (all_iface_items, all_world_items): (Vec<_>, Vec<_>) = all_items
        .into_iter()
        .partition(|item| item.kind == PendingKind::Interface);

    let resolved_ifaces = resolve_interface_items(all_iface_items, &mut ctx, true)?;
    let resolved_worlds = resolve_world_items(all_world_items, &mut ctx, true)?;

    let mut root = WitDocument {
        package: root_pkg.clone(),
        ..WitDocument::default()
    };
    let mut dependencies: BTreeMap<String, WitDocument> = BTreeMap::new();

    for (is_root, pkg, name, iface) in resolved_ifaces {
        if is_root && (pkg == root_pkg || root_pkg.is_none()) {
            root.interfaces.insert(name, iface);
        } else {
            let key = package_key(&pkg);
            let doc = dependencies.entry(key).or_insert_with(|| WitDocument {
                package: pkg.clone(),
                ..WitDocument::default()
            });
            doc.interfaces.insert(name, iface);
        }
    }
    for (is_root, pkg, name, world, wtypes) in resolved_worlds {
        if is_root && (pkg == root_pkg || root_pkg.is_none()) {
            root.worlds.insert(name.clone(), world);
            if !wtypes.is_empty() {
                root.world_types.insert(name, wtypes);
            }
        } else {
            let key = package_key(&pkg);
            let doc = dependencies.entry(key).or_insert_with(|| WitDocument {
                package: pkg.clone(),
                ..WitDocument::default()
            });
            doc.worlds.insert(name.clone(), world);
            if !wtypes.is_empty() {
                doc.world_types.insert(name, wtypes);
            }
        }
    }

    Ok(WitPackageSet {
        root,
        dependencies,
        source_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempWitDir(PathBuf);

    impl TempWitDir {
        fn new(label: &str) -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("wtime_wit_dir_{label}_{}_{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp wit dir");
            Self(path)
        }

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let full = self.0.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create parent dirs");
            }
            fs::write(&full, content).expect("write wit fixture");
            full
        }
    }

    impl Drop for TempWitDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolves_multi_file_root_and_deps_with_semver_and_world_include() {
        let tmp = TempWitDir::new("multi_pkg");

        // Dependency package in subdirectory `wit/deps/wasi-io-0.2.3/` with reverse alphabetical order
        let dep_streams = tmp.write(
            "deps/wasi-io-0.2.3/a-streams.wit",
            r#"
            package wasi:io@0.2.3;
            interface streams {
                use error.{error};
                resource input-stream {
                    read: func(len: u64) -> result<list<u8>, error>;
                }
            }
            "#,
        );
        let dep_error = tmp.write(
            "deps/wasi-io-0.2.3/z-error.wit",
            r#"
            package wasi:io@0.2.3;
            interface error {
                resource error {
                    to-debug-string: func() -> string;
                }
            }
            "#,
        );
        // Flat dependency file `wit/deps/base.wit` defining a reusable world & type package
        let dep_base = tmp.write(
            "deps/base.wit",
            r#"
            package acme:shared@1.2.0;

            interface model {
                record token { id: u64, label: string }
                enum level { info, warn, fatal }
            }

            world base-imports {
                use model.{level};
                import wasi:io/streams@0.2.0;
                import log: func(lvl: level, msg: string);
            }
            "#,
        );

        // Root package split across 3 files in reverse alphabetical dependency order;
        // `z-types.wit` omits the `package` header and inherits `acme:app@0.1.0`.
        let root_app = tmp.write(
            "a-app.wit",
            r#"
            package acme:app@0.1.0;

            world service {
                use types.{envelope};
                include acme:shared/base-imports@1.0.0 with { log as audit-log }
                import acme:shared/model;
                import ops;
                export handle: func(req: envelope) -> result<string, u32>;
            }
            "#,
        );
        let root_ops = tmp.write(
            "m-ops.wit",
            r#"
            package acme:app@0.1.0;

            interface ops {
                use acme:shared/model@1.0.0.{token as auth-token, level};
                use wasi:io/streams.{input-stream};
                use types.{envelope};

                verify: func(tok: auth-token, lvl: level, body: borrow<input-stream>) -> envelope;
            }
            "#,
        );
        let root_types = tmp.write(
            "z-types.wit",
            r#"
            interface types {
                use acme:shared/model@1.2.0.{token};
                record envelope {
                    tok: token,
                    payload: list<u8>,
                }
            }
            "#,
        );

        let resolved = parse_wit_dir(&tmp.0).expect("resolve multi-file wit dir");
        assert_eq!(
            resolved.root.package.as_ref().unwrap().display_name(),
            "acme:app@0.1.0"
        );
        assert!(resolved.dependency("wasi:io@0.2.3").is_some());
        assert!(resolved.dependency("acme:shared@1.2.0").is_some());

        // Verify exact sorted source_files list includes every root and deps `.wit` file.
        let mut expected_files = vec![
            root_app,
            root_ops,
            root_types,
            dep_base,
            dep_streams,
            dep_error,
        ];
        expected_files.sort();
        assert_eq!(resolved.source_files, expected_files);

        // Verify cross-package `use` resolved the concrete `token` record (NOT an opaque resource!)
        let ops = resolved.root.interface("ops").expect("ops interface");
        let verify = &ops.funcs["verify"];
        assert!(
            matches!(verify.params[0].1, ValType::Record(ref f) if f.len() == 2 && f[0].0 == "id"),
            "expected resolved token record, got {:?}",
            verify.params[0].1
        );
        assert!(
            matches!(verify.params[1].1, ValType::Enum(ref c) if c.len() == 3),
            "expected resolved level enum, got {:?}",
            verify.params[1].1
        );
        // Verify version-omitted `use wasi:io/streams.{input-stream}` unified the exact ResourceTypeId
        let wasi_streams = resolved
            .dependency("wasi:io@0.2.3")
            .unwrap()
            .interface("streams")
            .unwrap();
        let ComponentType::Resource(stream_res_id) = wasi_streams.types["input-stream"] else {
            panic!("expected input-stream resource");
        };
        assert_eq!(verify.params[2].1, ValType::Borrow(stream_res_id));

        // Verify world `include ... with { log as audit-log }` and SemVer imports merged properly!
        let ComponentType::Component { imports, exports } =
            resolved.root.world("service").expect("service world")
        else {
            panic!("expected component world");
        };
        assert!(imports.contains_key("audit-log"));
        assert!(!imports.contains_key("log"));
        assert!(imports.contains_key("wasi:io/streams@0.2.0"));
        // Version-omitted `import acme:shared/model;` adopted canonical `acme:shared/model@1.2.0`
        assert!(imports.contains_key("acme:shared/model@1.2.0"));
        assert!(imports.contains_key("acme:app/ops@0.1.0"));
        assert!(exports.contains_key("handle"));
        // Included `streams` import has real `input-stream` resource and `read` method
        let ComponentType::Instance(imp_streams) = &imports["wasi:io/streams@0.2.0"] else {
            panic!("expected instance");
        };
        assert!(imp_streams.funcs.contains_key("[method]input-stream.read"));
    }

    #[test]
    fn rejects_inconsistent_package_declarations_in_directory() {
        let tmp = TempWitDir::new("inconsistent_pkg");
        tmp.write("a.wit", "package acme:one@0.1.0;\ninterface a {}\n");
        tmp.write("b.wit", "package acme:two@0.1.0;\ninterface b {}\n");

        let err = parse_wit_dir(&tmp.0).expect_err("must reject conflicting packages");
        assert!(
            err.to_string()
                .contains("inconsistent package declarations"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_duplicate_interface_names_across_sibling_files() {
        let tmp = TempWitDir::new("dup_iface");
        tmp.write("a.wit", "package acme:dup@0.1.0;\ninterface shared {}\n");
        tmp.write("b.wit", "package acme:dup@0.1.0;\ninterface shared {}\n");

        let err = parse_wit_dir(&tmp.0).expect_err("must reject duplicate interfaces");
        assert!(
            err.to_string().contains("duplicate interface 'shared'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_wit_path_supports_both_single_file_and_directory() {
        let tmp = TempWitDir::new("path_both");
        let single = tmp.write(
            "single.wit",
            "package demo:one@0.1.0;\ninterface math { add: func(a: u32, b: u32) -> u32; }\n",
        );
        let from_file = parse_wit_path(&single).expect("parse single file");
        assert_eq!(from_file.source_files, vec![single]);
        assert!(from_file.root.interface("math").is_some());

        let from_dir = parse_wit_path(&tmp.0).expect("parse directory");
        assert_eq!(from_dir.source_files.len(), 1);
        assert!(from_dir.root.interface("math").is_some());
    }

    #[test]
    fn exact_version_match_beats_earlier_compatible_dependency_regardless_of_file_order() {
        let tmp = TempWitDir::new("version_order");
        // `a-v100.wit` resolves first, `m-consumer.wit` is scanned before `z-v110.wit`!
        tmp.write(
            "deps/a-v100.wit",
            r#"
            package dep:pkg@1.0.0;
            interface api {
                record item { old-field: u32 }
            }
            world base {
                export from-v100: func() -> u32;
            }
            "#,
        );
        tmp.write(
            "deps/m-consumer.wit",
            r#"
            package mid:use@1.0.0;
            interface consumer {
                use dep:pkg/api@1.1.0.{item};
                take: func(x: item) -> item;
            }
            world wrapped {
                include dep:pkg/base@1.1.0;
            }
            "#,
        );
        tmp.write(
            "deps/z-v110.wit",
            r#"
            package dep:pkg@1.1.0;
            interface api {
                use dep:pkg/helper@1.1.0.{tag};
                record item { new-field: tag }
            }
            interface helper {
                type tag = u64;
            }
            world base {
                export from-v110: func() -> u64;
            }
            "#,
        );
        tmp.write(
            "root.wit",
            r#"
            package app:main@0.1.0;
            world app {
                include mid:use/wrapped@1.0.0;
                import mid:use/consumer@1.0.0;
            }
            "#,
        );

        let resolved = parse_wit_dir(&tmp.0).expect("resolve version-ordered deps");
        let consumer = resolved
            .dependency("mid:use@1.0.0")
            .unwrap()
            .interface("consumer")
            .unwrap();
        let take = &consumer.funcs["take"];
        assert_eq!(
            take.params[0].1,
            ValType::Record(vec![("new-field".to_owned(), ValType::U64)]),
            "consumer must bind to exact @1.1.0, not earlier @1.0.0"
        );
        let ComponentType::Component { exports, .. } = resolved.root.world("app").unwrap() else {
            panic!("expected component world");
        };
        assert!(exports.contains_key("from-v110"));
        assert!(!exports.contains_key("from-v100"));
    }

    #[test]
    fn forward_declarations_and_later_top_level_aliases_match_between_file_and_dir() {
        let src = r#"
            package demo:order@0.1.0;

            world entry {
                include base-world;
                import aliased-api;
            }

            interface consumer {
                use late-types.{point};
                origin: func() -> point;
            }

            interface late-types {
                record point { x: u32, y: u32 }
            }

            world base-world {
                export run: func() -> u32;
            }

            use consumer as aliased-api;
        "#;

        let tmp = TempWitDir::new("file_vs_dir_parity");
        let single = tmp.write("all.wit", src);

        let from_str = parse_wit(src).expect("single string parses forward refs & later aliases");
        let from_file = parse_wit_path(&single).expect("single file parses identically");
        let from_dir = parse_wit_dir(&tmp.0).expect("directory parses identically");

        assert_eq!(from_str, from_file.root);
        assert_eq!(from_str, from_dir.root);

        let ComponentType::Component { imports, exports } = from_str.world("entry").unwrap() else {
            panic!("expected world");
        };
        assert!(exports.contains_key("run"));
        assert!(imports.contains_key("demo:order/consumer@0.1.0"));
        let ComponentType::Instance(imp) = &imports["demo:order/consumer@0.1.0"] else {
            panic!("expected instance");
        };
        assert!(imp.funcs.contains_key("origin"));
    }

    #[test]
    fn rejects_unified_package_namespace_collisions_across_kinds_and_deps() {
        // 1. Interface and world with the same name in the same package.
        let same_pkg = r#"
            package acme:collide@0.1.0;
            interface shared {}
            world shared {}
        "#;
        let err = parse_wit(same_pkg).expect_err("interface and world must not share name");
        assert!(
            err.to_string().contains("duplicate item 'shared'"),
            "unexpected error: {err}"
        );

        // 2. Root and deps defining the same qualified interface.
        let tmp = TempWitDir::new("root_vs_dep_dup");
        tmp.write(
            "deps/shared.wit",
            "package acme:shared@1.0.0;\ninterface api { a: func(); }\n",
        );
        tmp.write(
            "root.wit",
            "package acme:shared@1.0.0;\ninterface api { b: func(); }\n",
        );
        let err2 = parse_wit_dir(&tmp.0).expect_err("root and deps collision must fail");
        assert!(
            err2.to_string().contains("duplicate interface 'api'"),
            "unexpected error: {err2}"
        );
    }

    #[test]
    fn rejects_unresolved_world_includes_and_cycles_even_with_later_external_refs() {
        // 1. Missing external world include must NEVER be silently dropped.
        let err_missing = parse_wit(
            r#"
            package demo:inc@0.1.0;
            world app {
                include missing:pkg/base@1.0.0;
            }
            "#,
        )
        .expect_err("unresolved external include must fail");
        assert!(
            err_missing
                .to_string()
                .contains("unresolved WIT world include"),
            "unexpected error: {err_missing}"
        );

        // 2. Self-include cycle followed by an absent external interface ref must still fail.
        let err_cycle = parse_wit(
            r#"
            package demo:cycle@0.1.0;
            world self-loop {
                include self-loop;
                import absent:ext/iface@1.0.0;
            }
            "#,
        )
        .expect_err("self-include cycle must not be masked by later external ref");
        assert!(
            err_cycle.to_string().contains("self-loop"),
            "unexpected error: {err_cycle}"
        );

        // 3. Local interface cycle followed by an absent external interface ref must still fail.
        let err_iface_cycle = parse_wit(
            r#"
            package demo:icycle@0.1.0;
            interface a {
                use b.{t};
                use absent:ext/foo@1.0.0.{ext};
                f: func(x: t, y: ext);
            }
            interface b {
                use a.{u};
                record t { v: u32 }
            }
            "#,
        )
        .expect_err("local interface cycle must not be masked by later external ref");
        assert!(
            err_iface_cycle.to_string().contains("unresolved"),
            "unexpected error: {err_iface_cycle}"
        );
    }

    #[test]
    fn validates_include_with_renames_and_rejects_missing_or_colliding_entries() {
        // Missing source name in `with`.
        let err_missing_src = parse_wit(
            r#"
            package demo:ren@0.1.0;
            world base { export a: func(); }
            world derived { include base with { missing as renamed } }
            "#,
        )
        .expect_err("missing rename source must fail");
        assert!(
            err_missing_src
                .to_string()
                .contains("does not declare 'missing'"),
            "unexpected error: {err_missing_src}"
        );

        // Duplicate source rename entry.
        let err_dup_src = parse_wit(
            r#"
            package demo:ren@0.1.0;
            world base { export a: func(); }
            world derived { include base with { a as x, a as y } }
            "#,
        )
        .expect_err("duplicate rename entry must fail");
        assert!(
            err_dup_src
                .to_string()
                .contains("duplicate rename entry 'a'"),
            "unexpected error: {err_dup_src}"
        );

        // Destination collision within included world (`a as b` when `b` also exists).
        let err_collision = parse_wit(
            r#"
            package demo:ren@0.1.0;
            world base {
                export a: func() -> u32;
                export b: func() -> string;
            }
            world derived { include base with { a as b } }
            "#,
        )
        .expect_err("rename destination collision must fail");
        assert!(
            err_collision
                .to_string()
                .contains("conflicting export destination 'b'"),
            "unexpected error: {err_collision}"
        );

        // Destination collision against enclosing world export.
        let err_outer = parse_wit(
            r#"
            package demo:ren@0.1.0;
            world base { export a: func() -> u32; }
            world derived {
                export target: func() -> string;
                include base with { a as target }
            }
            "#,
        )
        .expect_err("rename collision with outer export must fail");
        assert!(
            err_outer
                .to_string()
                .contains("conflicting export 'target'"),
            "unexpected error: {err_outer}"
        );
    }

    #[test]
    fn version_omitted_lookup_uses_full_semver_precedence_and_rejects_malformed_versions() {
        // Malformed SemVer version after '@' rejected cleanly.
        let bad = parse_wit("package demo:bad@1.0;\ninterface a {}\n")
            .expect_err("malformed semver must fail");
        assert!(
            bad.to_string().contains("invalid semver version"),
            "unexpected error: {bad}"
        );

        // Full SemVer prerelease precedence: alpha.2 < alpha.10 < beta < rc.1.
        let tmp = TempWitDir::new("semver_prerelease");
        tmp.write(
            "deps/v1.wit",
            "package dep:pre@1.2.3-alpha.2;\ninterface api { record tag { a2: u32 } }\n",
        );
        tmp.write(
            "deps/v2.wit",
            "package dep:pre@1.2.3-alpha.10;\ninterface api { record tag { a10: u32 } }\n",
        );
        tmp.write(
            "deps/v3.wit",
            "package dep:pre@1.2.3-beta;\ninterface api { record tag { b: u32 } }\n",
        );
        tmp.write(
            "deps/v4.wit",
            "package dep:pre@1.2.3-rc.1;\ninterface api { record tag { rc1: u32 } }\n",
        );
        tmp.write(
            "root.wit",
            r#"
            package app:pre@0.1.0;
            interface use-latest {
                use dep:pre/api.{tag};
                get: func() -> tag;
            }
            "#,
        );

        let resolved = parse_wit_dir(&tmp.0).expect("resolve prerelease semver dir");
        let iface = resolved.root.interface("use-latest").unwrap();
        assert_eq!(
            iface.funcs["get"].result,
            Some(ValType::Record(vec![("rc1".to_owned(), ValType::U32)])),
            "version-omitted lookup must select highest SemVer prerelease (1.2.3-rc.1)"
        );
    }
}
