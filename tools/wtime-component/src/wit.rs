//! Zero-dependency recursive-descent WIT (WebAssembly Interface Types) text parser.
//!
//! Parses WIT packages, interfaces, worlds, records, variants, enums, flags, type aliases,
//! resources (`constructor`, methods, `static func`), imports, exports, and `use` declarations
//! into the shared [`ComponentType`] / [`InstanceType`] / [`ComponentFuncType`] / [`ValType`] AST.

use std::collections::BTreeMap;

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
    let mut parser = Parser::new(tokens, external_interfaces);
    parser.parse_document()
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

// -----------------------------------------------------------------------------
// Recursive-Descent Parser
// -----------------------------------------------------------------------------

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    external_interfaces: &'a BTreeMap<String, InstanceType>,
    local_interfaces: BTreeMap<String, InstanceType>,
    qualified_interfaces: BTreeMap<String, InstanceType>,
    current_package: Option<WitPackageName>,
}

impl<'a> Parser<'a> {
    fn new(tokens: Vec<Token>, external_interfaces: &'a BTreeMap<String, InstanceType>) -> Self {
        Self {
            tokens,
            pos: 0,
            external_interfaces,
            local_interfaces: BTreeMap::new(),
            qualified_interfaces: BTreeMap::new(),
            current_package: None,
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
        let mut ver = String::new();
        loop {
            match &self.peek().kind {
                TokenKind::Integer(s) | TokenKind::Ident(s) => {
                    ver.push_str(s);
                    self.bump();
                }
                TokenKind::Dot => {
                    if matches!(
                        self.peek_at(1).kind,
                        TokenKind::Integer(_) | TokenKind::Ident(_)
                    ) {
                        ver.push('.');
                        self.bump();
                    } else {
                        break;
                    }
                }
                TokenKind::Plus => {
                    ver.push('+');
                    self.bump();
                }
                TokenKind::Minus => {
                    ver.push('-');
                    self.bump();
                }
                _ => break,
            }
        }
        if ver.is_empty() {
            return Err(
                ComponentError::wit("expected semver version after '@'").at(self.peek().offset)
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

    fn parse_document(&mut self) -> ComponentResult<WitDocument> {
        let mut doc = WitDocument::default();

        self.skip_gates()?;
        if self.eat_keyword("package") {
            let pkg = self.parse_package_name()?;
            self.current_package = Some(pkg.clone());
            doc.package = Some(pkg);
            if self.eat(TokenKind::LBrace) {
                self.parse_package_items(&mut doc)?;
                self.expect(TokenKind::RBrace)?;
                return Ok(doc);
            } else {
                self.expect(TokenKind::Semicolon)?;
            }
        }

        self.parse_package_items(&mut doc)?;
        if self.peek().kind != TokenKind::Eof {
            let tok = self.peek();
            return Err(ComponentError::wit(format!(
                "unexpected token {:?} at top level",
                tok.kind
            ))
            .at(tok.offset));
        }
        Ok(doc)
    }

    fn parse_package_items(&mut self, doc: &mut WitDocument) -> ComponentResult<()> {
        loop {
            self.skip_gates()?;
            if self.peek().kind == TokenKind::Eof || self.peek().kind == TokenKind::RBrace {
                break;
            }
            if self.eat_keyword("interface") {
                let name = self.expect_ident()?;
                let iface = self.parse_interface_body()?;
                self.local_interfaces.insert(name.clone(), iface.clone());
                if let Some(pkg) = &self.current_package {
                    self.qualified_interfaces
                        .insert(pkg.interface_id(&name), iface.clone());
                }
                doc.interfaces.insert(name, iface);
            } else if self.eat_keyword("world") {
                let name = self.expect_ident()?;
                let (world, types) = self.parse_world_body()?;
                doc.worlds.insert(name.clone(), world);
                if !types.is_empty() {
                    doc.world_types.insert(name, types);
                }
            } else if self.eat_keyword("use") {
                // Top-level use alias (`use pkg/iface as alias;`)
                let _path = self.parse_use_path()?;
                if self.eat_keyword("as") {
                    let _alias = self.expect_ident()?;
                }
                self.expect(TokenKind::Semicolon)?;
            } else if self.eat_keyword("package") {
                let pkg = self.parse_package_name()?;
                self.current_package = Some(pkg);
                self.expect(TokenKind::LBrace)?;
                self.parse_package_items(doc)?;
                self.expect(TokenKind::RBrace)?;
            } else {
                let tok = self.peek();
                return Err(ComponentError::wit(format!(
                    "expected 'interface', 'world', or 'package', found {:?}",
                    tok.kind
                ))
                .at(tok.offset));
            }
        }
        Ok(())
    }

    fn lookup_interface(&self, path: &str) -> Option<&InstanceType> {
        self.local_interfaces
            .get(path)
            .or_else(|| self.qualified_interfaces.get(path))
            .or_else(|| self.external_interfaces.get(path))
    }

    fn parse_use_decl(
        &mut self,
        type_env: &mut BTreeMap<String, ComponentType>,
    ) -> ComponentResult<()> {
        let path = self.parse_use_path()?;
        self.expect(TokenKind::Dot)?;
        self.expect(TokenKind::LBrace)?;
        let source_iface = self.lookup_interface(&path).cloned();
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
                let _path = self.parse_use_path()?;
                if self.eat_keyword("with") {
                    self.expect(TokenKind::LBrace)?;
                    while !self.eat(TokenKind::RBrace) {
                        let _a = self.expect_ident()?;
                        self.expect_keyword("as")?;
                        let _b = self.expect_ident()?;
                        let _ = self.eat(TokenKind::Comma);
                    }
                } else {
                    self.expect(TokenKind::Semicolon)?;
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
        let iface = self.lookup_interface(&path).cloned().unwrap_or_default();
        let canonical_name = if !path.contains(':') && !path.contains('/') {
            match &self.current_package {
                Some(pkg) => pkg.interface_id(&path),
                None => path,
            }
        } else {
            path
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
