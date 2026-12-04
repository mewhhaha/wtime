//! WebAssembly Component Model binary decoder and static validator.
//!
//! Decodes standard Component Model binaries (`\0asm`, version `0x0d 0x00`, layer `0x01 0x00`)
//! covering sections `0` through `11`, enforcing configurable anti-DoS [`ComponentLimits`],
//! section ordering/index-space bounds, and Canonical ABI option constraints.

use std::collections::{BTreeMap, HashSet};

use wtime_decode::{DecodedModule, ExternalKind, ImportKind};
use wtime_types::{
    FeatureSet, FuncType as CoreFuncType, GlobalType, IndexType, Limits, MemoryType, RefType,
    ResourceLimits, TableType, TagType, TypeIdx, ValType as CoreValType,
};

use crate::types::{
    Alias, CanonFunc, CanonOpt, CanonOptions, ComponentError, ComponentLimits, ComponentResult,
    ComponentTypeDecl, CoreExternDesc, CoreInstanceExpr, CoreModuleDecl, CoreSort, CoreType,
    Export, ExternDesc, ExternName, Import, InstanceExpr, InstanceTypeDecl, PrimitiveType,
    RawComponentType, RawDefinedType, RawFuncType, RawValType, RawVariantCase, Sort, StartSection,
    StringEncoding, TypeBound,
};

/// Standard 8-byte WebAssembly Component Model binary header:
/// magic `\0asm`, version `0x0d 0x00`, layer `0x01 0x00`.
pub const COMPONENT_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];

/// A decoded custom section (Section 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomSection {
    /// UTF-8 custom section name.
    pub name: String,
    /// Raw payload bytes following the name.
    pub data: Vec<u8>,
}

/// A single decoded section in appearance order inside a [`DecodedComponent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedSection {
    /// Section 0: Custom section.
    Custom(CustomSection),
    /// Section 1: Embedded core WebAssembly module raw binary bytes.
    CoreModule(Vec<u8>),
    /// Section 2: Core instance definitions.
    CoreInstances(Vec<CoreInstanceExpr>),
    /// Section 3: Core type definitions.
    CoreTypes(Vec<CoreType>),
    /// Section 4: Nested WebAssembly component.
    Component(Box<DecodedComponent>),
    /// Section 5: Component instance definitions.
    Instances(Vec<InstanceExpr>),
    /// Section 6: Alias definitions.
    Aliases(Vec<Alias>),
    /// Section 7: Component type definitions.
    Types(Vec<RawComponentType>),
    /// Section 8: Canonical ABI definitions (`lift`, `lower`, `resource.*`, and async built-ins).
    Canonicals(Vec<CanonFunc>),
    /// Section 9: Component start function.
    Start(StartSection),
    /// Section 10: Component imports.
    Imports(Vec<Import>),
    /// Section 11: Component exports.
    Exports(Vec<Export>),
}

/// Complete decoded representation of a WebAssembly Component Model binary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecodedComponent {
    /// All sections in exact binary appearance order.
    pub sections: Vec<DecodedSection>,
}

impl DecodedComponent {
    /// Returns an iterator over all custom sections in appearance order.
    pub fn custom_sections(&self) -> impl Iterator<Item = &CustomSection> {
        self.sections.iter().filter_map(|s| match s {
            DecodedSection::Custom(c) => Some(c),
            _ => None,
        })
    }
}

/// Decodes a WebAssembly Component Model binary without running static validation.
pub fn decode_component(
    bytes: &[u8],
    limits: &ComponentLimits,
) -> ComponentResult<DecodedComponent> {
    decode_component_depth(bytes, limits, 0)
}

/// Decodes and statically validates a WebAssembly Component Model binary.
pub fn decode_and_validate(
    bytes: &[u8],
    limits: &ComponentLimits,
) -> ComponentResult<DecodedComponent> {
    let decoded = decode_component(bytes, limits)?;
    validate_component(&decoded, limits)?;
    Ok(decoded)
}

/// Validates a canonical option list for either `canon lift` (`is_lift = true`) or `canon lower`.
pub fn validate_canon_options(
    options: &[CanonOpt],
    is_lift: bool,
    core_memory_count: usize,
    core_func_count: usize,
) -> ComponentResult<CanonOptions> {
    let mut encoding: Option<StringEncoding> = None;
    let mut memory: Option<u32> = None;
    let mut realloc: Option<u32> = None;
    let mut post_return: Option<u32> = None;
    let mut is_async = false;
    let mut callback: Option<u32> = None;

    for &opt in options {
        match opt {
            CanonOpt::Utf8 => {
                if encoding.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate string encoding canonical option",
                    ));
                }
                encoding = Some(StringEncoding::Utf8);
            }
            CanonOpt::Utf16 => {
                if encoding.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate string encoding canonical option",
                    ));
                }
                encoding = Some(StringEncoding::Utf16);
            }
            CanonOpt::Latin1Utf16 => {
                if encoding.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate string encoding canonical option",
                    ));
                }
                encoding = Some(StringEncoding::Latin1Utf16);
            }
            CanonOpt::Memory(idx) => {
                if memory.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate memory canonical option",
                    ));
                }
                if (idx as usize) >= core_memory_count {
                    return Err(ComponentError::validation(format!(
                        "canonical memory index {idx} out of bounds (have {core_memory_count})"
                    )));
                }
                memory = Some(idx);
            }
            CanonOpt::Realloc(idx) => {
                if realloc.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate realloc canonical option",
                    ));
                }
                if (idx as usize) >= core_func_count {
                    return Err(ComponentError::validation(format!(
                        "canonical realloc func index {idx} out of bounds (have {core_func_count})"
                    )));
                }
                realloc = Some(idx);
            }
            CanonOpt::PostReturn(idx) => {
                if !is_lift {
                    return Err(ComponentError::validation(
                        "post-return canonical option is only valid on canon lift",
                    ));
                }
                if post_return.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate post-return canonical option",
                    ));
                }
                if (idx as usize) >= core_func_count {
                    return Err(ComponentError::validation(format!(
                        "canonical post-return func index {idx} out of bounds (have {core_func_count})"
                    )));
                }
                post_return = Some(idx);
            }
            CanonOpt::Async => {
                if is_async {
                    return Err(ComponentError::validation(
                        "duplicate async canonical option",
                    ));
                }
                is_async = true;
            }
            CanonOpt::Callback(idx) => {
                if !is_lift {
                    return Err(ComponentError::validation(
                        "callback canonical option is only valid on canon lift",
                    ));
                }
                if callback.is_some() {
                    return Err(ComponentError::validation(
                        "duplicate callback canonical option",
                    ));
                }
                if (idx as usize) >= core_func_count {
                    return Err(ComponentError::validation(format!(
                        "canonical callback func index {idx} out of bounds (have {core_func_count})"
                    )));
                }
                callback = Some(idx);
            }
        }
    }

    if callback.is_some() && !is_async {
        return Err(ComponentError::validation(
            "callback canonical option requires async canonical option",
        ));
    }
    if post_return.is_some() && is_async {
        return Err(ComponentError::validation(
            "post-return canonical option cannot be combined with async canonical option",
        ));
    }

    Ok(CanonOptions {
        encoding: encoding.unwrap_or(StringEncoding::Utf8),
        memory,
        realloc,
        post_return,
        is_async,
        callback,
    })
}

/// Validates canonical options on Component Model Async built-ins (`task.return`,
/// `stream.{read,write}`, `future.{read,write}`, `error-context.{new,debug-message}`).
pub fn validate_async_builtin_options(
    builtin_name: &str,
    options: &[CanonOpt],
    allow_realloc: bool,
    allow_async: bool,
    core_memory_count: usize,
    core_func_count: usize,
) -> ComponentResult<CanonOptions> {
    let mut encoding: Option<StringEncoding> = None;
    let mut memory: Option<u32> = None;
    let mut realloc: Option<u32> = None;
    let mut is_async = false;

    for &opt in options {
        match opt {
            CanonOpt::Utf8 => {
                if encoding.is_some() {
                    return Err(ComponentError::validation(format!(
                        "duplicate string encoding option on {builtin_name}"
                    )));
                }
                encoding = Some(StringEncoding::Utf8);
            }
            CanonOpt::Utf16 => {
                if encoding.is_some() {
                    return Err(ComponentError::validation(format!(
                        "duplicate string encoding option on {builtin_name}"
                    )));
                }
                encoding = Some(StringEncoding::Utf16);
            }
            CanonOpt::Latin1Utf16 => {
                if encoding.is_some() {
                    return Err(ComponentError::validation(format!(
                        "duplicate string encoding option on {builtin_name}"
                    )));
                }
                encoding = Some(StringEncoding::Latin1Utf16);
            }
            CanonOpt::Memory(idx) => {
                if memory.is_some() {
                    return Err(ComponentError::validation(format!(
                        "duplicate memory option on {builtin_name}"
                    )));
                }
                if (idx as usize) >= core_memory_count {
                    return Err(ComponentError::validation(format!(
                        "{builtin_name} memory index {idx} out of bounds (have {core_memory_count})"
                    )));
                }
                memory = Some(idx);
            }
            CanonOpt::Realloc(idx) => {
                if !allow_realloc {
                    return Err(ComponentError::validation(format!(
                        "realloc canonical option is not valid on {builtin_name}"
                    )));
                }
                if realloc.is_some() {
                    return Err(ComponentError::validation(format!(
                        "duplicate realloc option on {builtin_name}"
                    )));
                }
                if (idx as usize) >= core_func_count {
                    return Err(ComponentError::validation(format!(
                        "{builtin_name} realloc func index {idx} out of bounds (have {core_func_count})"
                    )));
                }
                realloc = Some(idx);
            }
            CanonOpt::Async => {
                if !allow_async {
                    return Err(ComponentError::validation(format!(
                        "async canonical option is not valid on {builtin_name}"
                    )));
                }
                if is_async {
                    return Err(ComponentError::validation(format!(
                        "duplicate async option on {builtin_name}"
                    )));
                }
                is_async = true;
            }
            CanonOpt::PostReturn(_) => {
                return Err(ComponentError::validation(format!(
                    "post-return canonical option is not valid on {builtin_name}"
                )));
            }
            CanonOpt::Callback(_) => {
                return Err(ComponentError::validation(format!(
                    "callback canonical option is not valid on {builtin_name}"
                )));
            }
        }
    }

    Ok(CanonOptions {
        encoding: encoding.unwrap_or(StringEncoding::Utf8),
        memory,
        realloc,
        post_return: None,
        is_async,
        callback: None,
    })
}

// -----------------------------------------------------------------------------
// Binary Reader
// -----------------------------------------------------------------------------

type RawResultList = (Option<RawValType>, Vec<(String, RawValType)>);

struct BinaryReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    base_offset: usize,
    limits: ComponentLimits,
}

impl<'a> BinaryReader<'a> {
    fn new(bytes: &'a [u8], base_offset: usize, limits: ComponentLimits) -> Self {
        Self {
            bytes,
            pos: 0,
            base_offset,
            limits,
        }
    }

    fn abs_offset(&self) -> usize {
        self.base_offset + self.pos
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn read_byte(&mut self) -> ComponentResult<u8> {
        let b = *self.bytes.get(self.pos).ok_or_else(|| {
            ComponentError::decode("unexpected end of component binary").at(self.abs_offset())
        })?;
        self.pos += 1;
        Ok(b)
    }

    fn read_bytes(&mut self, len: usize) -> ComponentResult<&'a [u8]> {
        let start = self.pos;
        let end = start.checked_add(len).ok_or_else(|| {
            ComponentError::decode("byte slice length overflow").at(self.abs_offset())
        })?;
        if end > self.bytes.len() {
            return Err(
                ComponentError::decode("unexpected end of component binary").at(self.abs_offset())
            );
        }
        self.pos = end;
        Ok(&self.bytes[start..end])
    }

    fn read_u32(&mut self) -> ComponentResult<u32> {
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        let start_offset = self.abs_offset();
        for i in 0..5 {
            let byte = self.read_byte()?;
            if i == 4 && (byte & 0xf0) != 0 {
                return Err(ComponentError::decode("u32 LEB128 overflow").at(start_offset));
            }
            result |= u32::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(ComponentError::decode("unterminated u32 LEB128").at(start_offset))
    }

    fn read_u64(&mut self) -> ComponentResult<u64> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        let start_offset = self.abs_offset();
        for i in 0..10 {
            let byte = self.read_byte()?;
            if i == 9 && (byte & 0xfe) != 0 {
                return Err(ComponentError::decode("u64 LEB128 overflow").at(start_offset));
            }
            result |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(ComponentError::decode("unterminated u64 LEB128").at(start_offset))
    }

    /// Reads a signed 33-bit LEB128 integer (`s33`) used by Component Model `valtype`.
    fn read_s33(&mut self) -> ComponentResult<i64> {
        let mut result: i64 = 0;
        let mut shift: u32 = 0;
        let start_offset = self.abs_offset();
        for i in 0..5 {
            let byte = self.read_byte()?;
            if i == 4 {
                // Only 5 bits remain (33 - 28 = 5): bit 4 is sign bit, bits 5..7 must match sign.
                if (byte & 0x80) != 0 {
                    return Err(ComponentError::decode("s33 LEB128 overflow").at(start_offset));
                }
                let sign = (byte & 0x10) != 0;
                let upper = byte & 0xe0;
                if (!sign && upper != 0) || (sign && upper != 0xe0) {
                    return Err(ComponentError::decode("s33 LEB128 non-canonical sign bits")
                        .at(start_offset));
                }
            }
            result |= i64::from(byte & 0x7f) << shift;
            shift += 7;
            if (byte & 0x80) == 0 {
                if shift < 64 && (byte & 0x40) != 0 {
                    result |= !0i64 << shift;
                }
                // Check s33 range [-2^32, 2^32 - 1]
                if !(-(1i64 << 32)..(1i64 << 32)).contains(&result) {
                    return Err(ComponentError::decode("s33 LEB128 out of range").at(start_offset));
                }
                return Ok(result);
            }
        }
        Err(ComponentError::decode("unterminated s33 LEB128").at(start_offset))
    }

    fn read_count(&mut self) -> ComponentResult<usize> {
        let start = self.abs_offset();
        let n = self.read_u32()? as usize;
        if n > self.limits.max_items_per_section {
            return Err(ComponentError::limit(format!(
                "vector length {n} exceeds limit {}",
                self.limits.max_items_per_section
            ))
            .at(start));
        }
        Ok(n)
    }

    fn read_string(&mut self) -> ComponentResult<String> {
        let start = self.abs_offset();
        let len = self.read_u32()? as usize;
        if len > self.limits.max_string_bytes {
            return Err(ComponentError::limit(format!(
                "string length {len} exceeds limit {}",
                self.limits.max_string_bytes
            ))
            .at(start));
        }
        let raw = self.read_bytes(len)?;
        std::str::from_utf8(raw)
            .map(ToOwned::to_owned)
            .map_err(|_| ComponentError::decode("invalid UTF-8 string in component").at(start))
    }

    fn read_extern_name(&mut self) -> ComponentResult<ExternName> {
        let offset = self.abs_offset();
        let disc = self.read_byte()?;
        match disc {
            0x00 => Ok(ExternName::plain(self.read_string()?)),
            0x01 => Ok(ExternName::interface(self.read_string()?)),
            other => Err(ComponentError::decode(format!(
                "invalid externname discriminator 0x{other:02x}"
            ))
            .at(offset)),
        }
    }

    fn read_core_sort(&mut self) -> ComponentResult<CoreSort> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => Ok(CoreSort::Func),
            0x01 => Ok(CoreSort::Table),
            0x02 => Ok(CoreSort::Memory),
            0x03 => Ok(CoreSort::Global),
            0x10 => Ok(CoreSort::Type),
            0x11 => Ok(CoreSort::Module),
            0x12 => Ok(CoreSort::Instance),
            other => {
                Err(ComponentError::decode(format!("invalid core sort 0x{other:02x}")).at(offset))
            }
        }
    }

    fn read_sort(&mut self) -> ComponentResult<Sort> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => Ok(Sort::Core(self.read_core_sort()?)),
            0x01 => Ok(Sort::Func),
            0x02 => Ok(Sort::Value),
            0x03 => Ok(Sort::Type),
            0x04 => Ok(Sort::Component),
            0x05 => Ok(Sort::Instance),
            other => Err(ComponentError::decode(format!("invalid sort 0x{other:02x}")).at(offset)),
        }
    }

    fn read_core_valtype(&mut self) -> ComponentResult<CoreValType> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x7f => Ok(CoreValType::I32),
            0x7e => Ok(CoreValType::I64),
            0x7d => Ok(CoreValType::F32),
            0x7c => Ok(CoreValType::F64),
            0x7b => Ok(CoreValType::V128),
            0x70 => Ok(CoreValType::FUNCREF),
            0x6f => Ok(CoreValType::EXTERNREF),
            other => Err(
                ComponentError::decode(format!("unsupported core valtype 0x{other:02x}"))
                    .at(offset),
            ),
        }
    }

    fn read_core_limits(&mut self) -> ComponentResult<(Limits, IndexType, bool)> {
        let offset = self.abs_offset();
        let flags = self.read_byte()?;
        let has_max = (flags & 0x01) != 0;
        let shared = (flags & 0x02) != 0;
        let is_64 = (flags & 0x04) != 0;
        if (flags & !0x07) != 0 {
            return Err(
                ComponentError::decode(format!("invalid core limits flags 0x{flags:02x}"))
                    .at(offset),
            );
        }
        let min = if is_64 {
            self.read_u64()?
        } else {
            u64::from(self.read_u32()?)
        };
        let max = if has_max {
            Some(if is_64 {
                self.read_u64()?
            } else {
                u64::from(self.read_u32()?)
            })
        } else {
            None
        };
        let index_type = if is_64 {
            IndexType::I64
        } else {
            IndexType::I32
        };
        Ok((Limits::new(min, max), index_type, shared))
    }

    fn read_core_extern_desc(&mut self) -> ComponentResult<CoreExternDesc> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => Ok(CoreExternDesc::Func(self.read_u32()?)),
            0x01 => {
                let elem_byte = self.read_byte()?;
                let element = match elem_byte {
                    0x70 => RefType::FUNCREF,
                    0x6f => RefType::EXTERNREF,
                    other => {
                        return Err(ComponentError::decode(format!(
                            "unsupported core table elemtype 0x{other:02x}"
                        ))
                        .at(offset));
                    }
                };
                let (limits, index_type, _) = self.read_core_limits()?;
                Ok(CoreExternDesc::Table(TableType {
                    limits,
                    index_type,
                    element,
                }))
            }
            0x02 => {
                let (limits, index_type, shared) = self.read_core_limits()?;
                Ok(CoreExternDesc::Memory(MemoryType {
                    limits,
                    index_type,
                    shared,
                    page_size_log2: 16,
                }))
            }
            0x03 => {
                let value = self.read_core_valtype()?;
                let mut_byte = self.read_byte()?;
                let mutable = match mut_byte {
                    0x00 => false,
                    0x01 => true,
                    other => {
                        return Err(ComponentError::decode(format!(
                            "invalid global mutability 0x{other:02x}"
                        ))
                        .at(offset));
                    }
                };
                Ok(CoreExternDesc::Global(GlobalType { value, mutable }))
            }
            0x04 => {
                let attr = self.read_byte()?;
                if attr != 0x00 {
                    return Err(ComponentError::decode(format!(
                        "invalid core tag attribute 0x{attr:02x}"
                    ))
                    .at(offset));
                }
                Ok(CoreExternDesc::Tag(TagType {
                    function: TypeIdx(self.read_u32()?),
                }))
            }
            other => Err(ComponentError::decode(format!(
                "invalid core import/export desc 0x{other:02x}"
            ))
            .at(offset)),
        }
    }

    fn read_core_type(&mut self, depth: usize) -> ComponentResult<CoreType> {
        let offset = self.abs_offset();
        if depth > self.limits.max_type_depth {
            return Err(ComponentError::limit("core type nesting depth exceeded").at(offset));
        }
        match self.read_byte()? {
            0x60 => {
                let param_count = self.read_count()?;
                let mut params = Vec::with_capacity(param_count);
                for _ in 0..param_count {
                    params.push(self.read_core_valtype()?);
                }
                let result_count = self.read_count()?;
                let mut results = Vec::with_capacity(result_count);
                for _ in 0..result_count {
                    results.push(self.read_core_valtype()?);
                }
                Ok(CoreType::Func(CoreFuncType::new(params, results)))
            }
            0x50 => {
                let decl_count = self.read_count()?;
                let mut decls = Vec::with_capacity(decl_count);
                for _ in 0..decl_count {
                    let decl_off = self.abs_offset();
                    match self.read_byte()? {
                        0x00 => {
                            let module = self.read_string()?;
                            let name = self.read_string()?;
                            let desc = self.read_core_extern_desc()?;
                            decls.push(CoreModuleDecl::Import { module, name, desc });
                        }
                        0x01 => {
                            decls.push(CoreModuleDecl::Type(self.read_core_type(depth + 1)?));
                        }
                        0x02 => {
                            let sort = self.read_core_sort()?;
                            let target = self.read_byte()?;
                            if target != 0x01 {
                                return Err(ComponentError::decode(format!(
                                    "invalid core module alias target 0x{target:02x}"
                                ))
                                .at(decl_off));
                            }
                            let count = self.read_u32()?;
                            let index = self.read_u32()?;
                            decls.push(CoreModuleDecl::OuterAlias { sort, count, index });
                        }
                        0x03 => {
                            let name = self.read_string()?;
                            let desc = self.read_core_extern_desc()?;
                            decls.push(CoreModuleDecl::Export { name, desc });
                        }
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid core module decl 0x{other:02x}"
                            ))
                            .at(decl_off));
                        }
                    }
                }
                Ok(CoreType::Module(decls))
            }
            other => Err(
                ComponentError::decode(format!("invalid core type opcode 0x{other:02x}"))
                    .at(offset),
            ),
        }
    }

    fn read_valtype(&mut self) -> ComponentResult<RawValType> {
        let offset = self.abs_offset();
        let v = self.read_s33()?;
        if v >= 0 {
            let idx = u32::try_from(v)
                .map_err(|_| ComponentError::decode("valtype index out of u32 range").at(offset))?;
            Ok(RawValType::TypeIdx(idx))
        } else {
            let byte = (v & 0x7f) as u8;
            PrimitiveType::from_opcode(byte)
                .map(RawValType::Primitive)
                .ok_or_else(|| {
                    ComponentError::decode(format!("invalid primitive valtype opcode 0x{byte:02x}"))
                        .at(offset)
                })
        }
    }

    fn read_opt_valtype(&mut self) -> ComponentResult<Option<RawValType>> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => Ok(None),
            0x01 => Ok(Some(self.read_valtype()?)),
            other => Err(ComponentError::decode(format!(
                "invalid option(valtype) tag 0x{other:02x}"
            ))
            .at(offset)),
        }
    }

    fn read_extern_desc(&mut self) -> ComponentResult<ExternDesc> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => {
                let kind = self.read_byte()?;
                if kind != 0x11 {
                    return Err(ComponentError::decode(format!(
                        "expected core module sort 0x11 in externdesc, got 0x{kind:02x}"
                    ))
                    .at(offset));
                }
                Ok(ExternDesc::CoreModule(self.read_u32()?))
            }
            0x01 => Ok(ExternDesc::Func(self.read_u32()?)),
            0x02 => {
                // Value descriptor: 0x00 = valtype bound (or direct valtype in older binary)
                let tag = self.read_byte()?;
                let vt = match tag {
                    0x00 => {
                        let idx = self.read_u32()?;
                        RawValType::TypeIdx(idx)
                    }
                    0x01 => self.read_valtype()?,
                    _ => {
                        return Err(ComponentError::decode(format!(
                            "invalid value bound discriminator 0x{tag:02x}"
                        ))
                        .at(offset));
                    }
                };
                Ok(ExternDesc::Value(vt))
            }
            0x03 => {
                let tb = match self.read_byte()? {
                    0x00 => TypeBound::Eq(self.read_u32()?),
                    0x01 => TypeBound::SubResource,
                    other => {
                        return Err(ComponentError::decode(format!(
                            "invalid type bound 0x{other:02x}"
                        ))
                        .at(offset));
                    }
                };
                Ok(ExternDesc::Type(tb))
            }
            0x04 => Ok(ExternDesc::Component(self.read_u32()?)),
            0x05 => Ok(ExternDesc::Instance(self.read_u32()?)),
            other => Err(ComponentError::decode(format!(
                "invalid extern descriptor 0x{other:02x}"
            ))
            .at(offset)),
        }
    }

    fn read_alias(&mut self) -> ComponentResult<Alias> {
        let offset = self.abs_offset();
        let sort = self.read_sort()?;
        let target = self.read_byte()?;
        match target {
            0x00 => {
                if matches!(sort, Sort::Core(_)) {
                    return Err(ComponentError::validation(
                        "instance export alias cannot have core sort",
                    )
                    .at(offset));
                }
                let instance = self.read_u32()?;
                let name = self.read_string()?;
                Ok(Alias::InstanceExport {
                    sort,
                    instance,
                    name,
                })
            }
            0x01 => {
                let Sort::Core(core_sort) = sort else {
                    return Err(ComponentError::validation(
                        "core instance export alias must have core sort",
                    )
                    .at(offset));
                };
                let instance = self.read_u32()?;
                let name = self.read_string()?;
                Ok(Alias::CoreInstanceExport {
                    sort: core_sort,
                    instance,
                    name,
                })
            }
            0x02 => {
                let count = self.read_u32()?;
                let index = self.read_u32()?;
                Ok(Alias::Outer { sort, count, index })
            }
            other => Err(
                ComponentError::decode(format!("invalid alias target 0x{other:02x}")).at(offset),
            ),
        }
    }

    fn read_result_list(&mut self) -> ComponentResult<RawResultList> {
        let result_tag = self.read_byte()?;
        match result_tag {
            0x00 => Ok((Some(self.read_valtype()?), Vec::new())),
            0x01 => {
                let res_count = self.read_count()?;
                let mut named = Vec::with_capacity(res_count);
                for _ in 0..res_count {
                    let name = self.read_string()?;
                    let ty = self.read_valtype()?;
                    named.push((name, ty));
                }
                Ok((None, named))
            }
            other => Err(
                ComponentError::decode(format!("invalid resultlist tag 0x{other:02x}"))
                    .at(self.abs_offset()),
            ),
        }
    }

    fn read_bool_flag(&mut self, context: &str) -> ComponentResult<bool> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => Ok(false),
            0x01 => Ok(true),
            other => Err(ComponentError::decode(format!(
                "invalid boolean flag 0x{other:02x} for {context} (expected 0x00 or 0x01)"
            ))
            .at(offset)),
        }
    }

    fn read_legacy_cancellation_byte(&mut self, context: &str) -> ComponentResult<()> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => Ok(()),
            0x01 => Err(ComponentError::decode(format!(
                "legacy cancellable flag 0x01 is not supported for {context} (expected 0x00)"
            ))
            .at(offset)),
            other => Err(ComponentError::decode(format!(
                "expected 0x00 byte for {context}, got 0x{other:02x}"
            ))
            .at(offset)),
        }
    }

    fn read_component_type(&mut self, depth: usize) -> ComponentResult<RawComponentType> {
        let offset = self.abs_offset();
        if depth > self.limits.max_type_depth {
            return Err(ComponentError::limit("component type nesting depth exceeded").at(offset));
        }
        let tag = self.read_byte()?;
        if tag == 0x64 {
            return Ok(RawComponentType::Defined(RawDefinedType::ErrorContext));
        }
        if let Some(prim) = PrimitiveType::from_opcode(tag) {
            return Ok(RawComponentType::Defined(RawDefinedType::Primitive(prim)));
        }
        match tag {
            0x72 => {
                let n = self.read_count()?;
                let mut fields = Vec::with_capacity(n);
                for _ in 0..n {
                    let label = self.read_string()?;
                    let ty = self.read_valtype()?;
                    fields.push((label, ty));
                }
                Ok(RawComponentType::Defined(RawDefinedType::Record(fields)))
            }
            0x71 => {
                let n = self.read_count()?;
                let mut cases = Vec::with_capacity(n);
                for _ in 0..n {
                    let name = self.read_string()?;
                    let ty = self.read_opt_valtype()?;
                    let refines = match self.read_byte()? {
                        0x00 => None,
                        0x01 => Some(self.read_u32()?),
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid variant refines tag 0x{other:02x}"
                            ))
                            .at(self.abs_offset()));
                        }
                    };
                    cases.push(RawVariantCase { name, ty, refines });
                }
                Ok(RawComponentType::Defined(RawDefinedType::Variant(cases)))
            }
            0x70 => {
                let elem = self.read_valtype()?;
                Ok(RawComponentType::Defined(RawDefinedType::List(elem)))
            }
            0x6f => {
                let n = self.read_count()?;
                let mut elems = Vec::with_capacity(n);
                for _ in 0..n {
                    elems.push(self.read_valtype()?);
                }
                Ok(RawComponentType::Defined(RawDefinedType::Tuple(elems)))
            }
            0x6e => {
                let n = self.read_count()?;
                let mut labels = Vec::with_capacity(n);
                for _ in 0..n {
                    labels.push(self.read_string()?);
                }
                Ok(RawComponentType::Defined(RawDefinedType::Flags(labels)))
            }
            0x6d => {
                let n = self.read_count()?;
                let mut cases = Vec::with_capacity(n);
                for _ in 0..n {
                    cases.push(self.read_string()?);
                }
                Ok(RawComponentType::Defined(RawDefinedType::Enum(cases)))
            }
            0x6b => {
                let inner = self.read_valtype()?;
                Ok(RawComponentType::Defined(RawDefinedType::Option(inner)))
            }
            0x6a => {
                let ok = self.read_opt_valtype()?;
                let err = self.read_opt_valtype()?;
                Ok(RawComponentType::Defined(RawDefinedType::Result {
                    ok,
                    err,
                }))
            }
            0x69 => {
                let idx = self.read_u32()?;
                Ok(RawComponentType::Defined(RawDefinedType::Own(idx)))
            }
            0x68 => {
                let idx = self.read_u32()?;
                Ok(RawComponentType::Defined(RawDefinedType::Borrow(idx)))
            }
            0x66 => {
                let payload = self.read_opt_valtype()?;
                Ok(RawComponentType::Defined(RawDefinedType::Stream(payload)))
            }
            0x65 => {
                let payload = self.read_opt_valtype()?;
                Ok(RawComponentType::Defined(RawDefinedType::Future(payload)))
            }
            0x40 | 0x43 => {
                let is_async = tag == 0x43;
                let param_count = self.read_count()?;
                let mut params = Vec::with_capacity(param_count);
                for _ in 0..param_count {
                    let name = self.read_string()?;
                    let ty = self.read_valtype()?;
                    params.push((name, ty));
                }
                let (result, named_results) = self.read_result_list()?;
                Ok(RawComponentType::Func(RawFuncType {
                    params,
                    result,
                    named_results,
                    is_async,
                }))
            }
            0x41 => {
                let n = self.read_count()?;
                let mut decls = Vec::with_capacity(n);
                for _ in 0..n {
                    let decl_off = self.abs_offset();
                    match self.read_byte()? {
                        0x00 => {
                            decls.push(ComponentTypeDecl::CoreType(self.read_core_type(depth + 1)?))
                        }
                        0x01 => decls.push(ComponentTypeDecl::Type(
                            self.read_component_type(depth + 1)?,
                        )),
                        0x02 => decls.push(ComponentTypeDecl::Alias(self.read_alias()?)),
                        0x03 => {
                            let name = self.read_extern_name()?;
                            let desc = self.read_extern_desc()?;
                            decls.push(ComponentTypeDecl::Import { name, desc });
                        }
                        0x04 => {
                            let name = self.read_extern_name()?;
                            let desc = self.read_extern_desc()?;
                            decls.push(ComponentTypeDecl::Export { name, desc });
                        }
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid component type decl 0x{other:02x}"
                            ))
                            .at(decl_off));
                        }
                    }
                }
                Ok(RawComponentType::Component(decls))
            }
            0x42 => {
                let n = self.read_count()?;
                let mut decls = Vec::with_capacity(n);
                for _ in 0..n {
                    let decl_off = self.abs_offset();
                    match self.read_byte()? {
                        0x00 => {
                            decls.push(InstanceTypeDecl::CoreType(self.read_core_type(depth + 1)?))
                        }
                        0x01 => {
                            decls.push(InstanceTypeDecl::Type(self.read_component_type(depth + 1)?))
                        }
                        0x02 => decls.push(InstanceTypeDecl::Alias(self.read_alias()?)),
                        0x04 => {
                            let name = self.read_extern_name()?;
                            let desc = self.read_extern_desc()?;
                            decls.push(InstanceTypeDecl::Export { name, desc });
                        }
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid instance type decl 0x{other:02x}"
                            ))
                            .at(decl_off));
                        }
                    }
                }
                Ok(RawComponentType::Instance(decls))
            }
            0x3f => {
                let rep = self.read_core_valtype()?;
                let dtor = match self.read_byte()? {
                    0x00 => None,
                    0x01 => Some(self.read_u32()?),
                    other => {
                        return Err(ComponentError::decode(format!(
                            "invalid resource dtor tag 0x{other:02x}"
                        ))
                        .at(self.abs_offset()));
                    }
                };
                Ok(RawComponentType::Resource { rep, dtor })
            }
            other => Err(ComponentError::decode(format!(
                "invalid component type opcode 0x{other:02x}"
            ))
            .at(offset)),
        }
    }

    fn read_canon_opts(&mut self) -> ComponentResult<Vec<CanonOpt>> {
        let n = self.read_count()?;
        let mut opts = Vec::with_capacity(n);
        for _ in 0..n {
            let offset = self.abs_offset();
            match self.read_byte()? {
                0x00 => opts.push(CanonOpt::Utf8),
                0x01 => opts.push(CanonOpt::Utf16),
                0x02 => opts.push(CanonOpt::Latin1Utf16),
                0x03 => opts.push(CanonOpt::Memory(self.read_u32()?)),
                0x04 => opts.push(CanonOpt::Realloc(self.read_u32()?)),
                0x05 => opts.push(CanonOpt::PostReturn(self.read_u32()?)),
                0x06 => opts.push(CanonOpt::Async),
                0x07 => opts.push(CanonOpt::Callback(self.read_u32()?)),
                other => {
                    return Err(ComponentError::decode(format!(
                        "invalid canonical option 0x{other:02x}"
                    ))
                    .at(offset));
                }
            }
        }
        Ok(opts)
    }

    fn read_canon(&mut self) -> ComponentResult<CanonFunc> {
        let offset = self.abs_offset();
        match self.read_byte()? {
            0x00 => {
                let sub = self.read_byte()?;
                if sub != 0x00 {
                    return Err(ComponentError::decode(format!(
                        "expected 0x00 after canon lift opcode, got 0x{sub:02x}"
                    ))
                    .at(offset));
                }
                let core_func = self.read_u32()?;
                let options = self.read_canon_opts()?;
                let func_type = self.read_u32()?;
                Ok(CanonFunc::Lift {
                    core_func,
                    options,
                    func_type,
                })
            }
            0x01 => {
                let sub = self.read_byte()?;
                if sub != 0x00 {
                    return Err(ComponentError::decode(format!(
                        "expected 0x00 after canon lower opcode, got 0x{sub:02x}"
                    ))
                    .at(offset));
                }
                let func = self.read_u32()?;
                let options = self.read_canon_opts()?;
                Ok(CanonFunc::Lower { func, options })
            }
            0x02 => Ok(CanonFunc::ResourceNew {
                resource_type: self.read_u32()?,
            }),
            0x03 => Ok(CanonFunc::ResourceDrop {
                resource_type: self.read_u32()?,
            }),
            0x04 => Ok(CanonFunc::ResourceRep {
                resource_type: self.read_u32()?,
            }),
            0x05 => Ok(CanonFunc::TaskCancel),
            0x06 => {
                let is_async = self.read_bool_flag("canon subtask.cancel")?;
                Ok(CanonFunc::SubtaskCancel { is_async })
            }
            0x09 => {
                let (result, named_results) = self.read_result_list()?;
                let options = self.read_canon_opts()?;
                Ok(CanonFunc::TaskReturn {
                    result,
                    named_results,
                    options,
                })
            }
            0x0a => {
                let ty = self.read_core_valtype()?;
                let slot = self.read_u32()?;
                Ok(CanonFunc::ContextGet { ty, slot })
            }
            0x0b => {
                let ty = self.read_core_valtype()?;
                let slot = self.read_u32()?;
                Ok(CanonFunc::ContextSet { ty, slot })
            }
            0x0c => {
                self.read_legacy_cancellation_byte("canon thread.yield")?;
                Ok(CanonFunc::ThreadYield)
            }
            0x0d => Ok(CanonFunc::SubtaskDrop),
            0x0e => Ok(CanonFunc::StreamNew {
                ty: self.read_u32()?,
            }),
            0x0f => {
                let ty = self.read_u32()?;
                let options = self.read_canon_opts()?;
                Ok(CanonFunc::StreamRead { ty, options })
            }
            0x10 => {
                let ty = self.read_u32()?;
                let options = self.read_canon_opts()?;
                Ok(CanonFunc::StreamWrite { ty, options })
            }
            0x11 => {
                let ty = self.read_u32()?;
                let is_async = self.read_bool_flag("canon stream.cancel-read")?;
                Ok(CanonFunc::StreamCancelRead { ty, is_async })
            }
            0x12 => {
                let ty = self.read_u32()?;
                let is_async = self.read_bool_flag("canon stream.cancel-write")?;
                Ok(CanonFunc::StreamCancelWrite { ty, is_async })
            }
            0x13 => Ok(CanonFunc::StreamDropReadable {
                ty: self.read_u32()?,
            }),
            0x14 => Ok(CanonFunc::StreamDropWritable {
                ty: self.read_u32()?,
            }),
            0x15 => Ok(CanonFunc::FutureNew {
                ty: self.read_u32()?,
            }),
            0x16 => {
                let ty = self.read_u32()?;
                let options = self.read_canon_opts()?;
                Ok(CanonFunc::FutureRead { ty, options })
            }
            0x17 => {
                let ty = self.read_u32()?;
                let options = self.read_canon_opts()?;
                Ok(CanonFunc::FutureWrite { ty, options })
            }
            0x18 => {
                let ty = self.read_u32()?;
                let is_async = self.read_bool_flag("canon future.cancel-read")?;
                Ok(CanonFunc::FutureCancelRead { ty, is_async })
            }
            0x19 => {
                let ty = self.read_u32()?;
                let is_async = self.read_bool_flag("canon future.cancel-write")?;
                Ok(CanonFunc::FutureCancelWrite { ty, is_async })
            }
            0x1a => Ok(CanonFunc::FutureDropReadable {
                ty: self.read_u32()?,
            }),
            0x1b => Ok(CanonFunc::FutureDropWritable {
                ty: self.read_u32()?,
            }),
            0x1c => Ok(CanonFunc::ErrorContextNew {
                options: self.read_canon_opts()?,
            }),
            0x1d => Ok(CanonFunc::ErrorContextDebugMessage {
                options: self.read_canon_opts()?,
            }),
            0x1e => Ok(CanonFunc::ErrorContextDrop),
            0x1f => Ok(CanonFunc::WaitableSetNew),
            0x20 => {
                self.read_legacy_cancellation_byte("canon waitable-set.wait")?;
                let memory = self.read_u32()?;
                Ok(CanonFunc::WaitableSetWait { memory })
            }
            0x21 => {
                self.read_legacy_cancellation_byte("canon waitable-set.poll")?;
                let memory = self.read_u32()?;
                Ok(CanonFunc::WaitableSetPoll { memory })
            }
            0x22 => Ok(CanonFunc::WaitableSetDrop),
            0x23 => Ok(CanonFunc::WaitableJoin),
            0x24 => Ok(CanonFunc::BackpressureInc),
            0x25 => Ok(CanonFunc::BackpressureDec),
            other => Err(ComponentError::decode(format!(
                "invalid canonical function opcode 0x{other:02x}"
            ))
            .at(offset)),
        }
    }
}

fn decode_component_depth(
    bytes: &[u8],
    limits: &ComponentLimits,
    depth: usize,
) -> ComponentResult<DecodedComponent> {
    if depth > limits.max_nesting_depth {
        return Err(ComponentError::limit(format!(
            "component nesting depth {depth} exceeds limit {}",
            limits.max_nesting_depth
        )));
    }
    if bytes.len() > limits.max_component_bytes {
        return Err(ComponentError::limit(format!(
            "component size {} exceeds limit {}",
            bytes.len(),
            limits.max_component_bytes
        )));
    }
    if bytes.len() < COMPONENT_HEADER.len() {
        return Err(ComponentError::decode("component binary shorter than 8-byte header").at(0));
    }
    if &bytes[0..4] != b"\0asm" {
        return Err(ComponentError::decode("invalid WebAssembly magic bytes").at(0));
    }
    if bytes[4..8] != COMPONENT_HEADER[4..8] {
        return Err(ComponentError::decode(format!(
            "expected component version/layer [0x0d, 0x00, 0x01, 0x00], got [{:#04x}, {:#04x}, {:#04x}, {:#04x}]",
            bytes[4], bytes[5], bytes[6], bytes[7]
        ))
        .at(4));
    }

    let mut reader = BinaryReader::new(&bytes[8..], 8, *limits);
    let mut sections = Vec::new();
    let mut seen_start = false;

    while !reader.is_eof() {
        if sections.len() >= limits.max_sections {
            return Err(ComponentError::limit(format!(
                "section count exceeds limit {}",
                limits.max_sections
            ))
            .at(reader.abs_offset()));
        }
        let sec_offset = reader.abs_offset();
        let sec_id = reader.read_byte()?;
        let sec_len = reader.read_u32()? as usize;
        let payload_offset = reader.abs_offset();
        let payload = reader.read_bytes(sec_len)?;
        let mut sr = BinaryReader::new(payload, payload_offset, *limits);

        let section = match sec_id {
            0 => {
                let name = sr.read_string()?;
                let data = sr.read_bytes(sr.remaining())?.to_vec();
                DecodedSection::Custom(CustomSection { name, data })
            }
            1 => {
                // Core module section payload IS the core module binary.
                DecodedSection::CoreModule(payload.to_vec())
            }
            2 => {
                let n = sr.read_count()?;
                let mut instances = Vec::with_capacity(n);
                for _ in 0..n {
                    let item_off = sr.abs_offset();
                    match sr.read_byte()? {
                        0x00 => {
                            let module = sr.read_u32()?;
                            let arg_count = sr.read_count()?;
                            let mut args = Vec::with_capacity(arg_count);
                            for _ in 0..arg_count {
                                let name = sr.read_string()?;
                                let sort_byte = sr.read_byte()?;
                                if sort_byte != 0x12 {
                                    return Err(ComponentError::decode(format!(
                                        "expected core instance arg sort 0x12, got 0x{sort_byte:02x}"
                                    ))
                                    .at(sr.abs_offset()));
                                }
                                let idx = sr.read_u32()?;
                                args.push((name, idx));
                            }
                            instances.push(CoreInstanceExpr::Instantiate { module, args });
                        }
                        0x01 => {
                            let exp_count = sr.read_count()?;
                            let mut exports = Vec::with_capacity(exp_count);
                            for _ in 0..exp_count {
                                let name = sr.read_string()?;
                                let sort = sr.read_core_sort()?;
                                let idx = sr.read_u32()?;
                                exports.push((name, sort, idx));
                            }
                            instances.push(CoreInstanceExpr::FromExports(exports));
                        }
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid core instance kind 0x{other:02x}"
                            ))
                            .at(item_off));
                        }
                    }
                }
                ensure_consumed(&sr)?;
                DecodedSection::CoreInstances(instances)
            }
            3 => {
                let n = sr.read_count()?;
                let mut types = Vec::with_capacity(n);
                for _ in 0..n {
                    types.push(sr.read_core_type(0)?);
                }
                ensure_consumed(&sr)?;
                DecodedSection::CoreTypes(types)
            }
            4 => {
                let nested = decode_component_depth(payload, limits, depth + 1)?;
                DecodedSection::Component(Box::new(nested))
            }
            5 => {
                let n = sr.read_count()?;
                let mut instances = Vec::with_capacity(n);
                for _ in 0..n {
                    let item_off = sr.abs_offset();
                    match sr.read_byte()? {
                        0x00 => {
                            let component = sr.read_u32()?;
                            let arg_count = sr.read_count()?;
                            let mut args = Vec::with_capacity(arg_count);
                            for _ in 0..arg_count {
                                let name = sr.read_string()?;
                                let sort = sr.read_sort()?;
                                let idx = sr.read_u32()?;
                                args.push((name, sort, idx));
                            }
                            instances.push(InstanceExpr::Instantiate { component, args });
                        }
                        0x01 => {
                            let exp_count = sr.read_count()?;
                            let mut exports = Vec::with_capacity(exp_count);
                            for _ in 0..exp_count {
                                let name = sr.read_extern_name()?;
                                let sort = sr.read_sort()?;
                                let idx = sr.read_u32()?;
                                exports.push((name, sort, idx));
                            }
                            instances.push(InstanceExpr::FromExports(exports));
                        }
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid component instance kind 0x{other:02x}"
                            ))
                            .at(item_off));
                        }
                    }
                }
                ensure_consumed(&sr)?;
                DecodedSection::Instances(instances)
            }
            6 => {
                let n = sr.read_count()?;
                let mut aliases = Vec::with_capacity(n);
                for _ in 0..n {
                    aliases.push(sr.read_alias()?);
                }
                ensure_consumed(&sr)?;
                DecodedSection::Aliases(aliases)
            }
            7 => {
                let n = sr.read_count()?;
                let mut types = Vec::with_capacity(n);
                for _ in 0..n {
                    types.push(sr.read_component_type(0)?);
                }
                ensure_consumed(&sr)?;
                DecodedSection::Types(types)
            }
            8 => {
                let n = sr.read_count()?;
                let mut canons = Vec::with_capacity(n);
                for _ in 0..n {
                    canons.push(sr.read_canon()?);
                }
                ensure_consumed(&sr)?;
                DecodedSection::Canonicals(canons)
            }
            9 => {
                if seen_start {
                    return Err(ComponentError::validation(
                        "component may contain at most one start section",
                    )
                    .at(sec_offset));
                }
                seen_start = true;
                let func = sr.read_u32()?;
                let arg_count = sr.read_count()?;
                let mut args = Vec::with_capacity(arg_count);
                for _ in 0..arg_count {
                    args.push(sr.read_u32()?);
                }
                let results = sr.read_u32()?;
                ensure_consumed(&sr)?;
                DecodedSection::Start(StartSection {
                    func,
                    args,
                    results,
                })
            }
            10 => {
                let n = sr.read_count()?;
                let mut imports = Vec::with_capacity(n);
                for _ in 0..n {
                    let name = sr.read_extern_name()?;
                    let desc = sr.read_extern_desc()?;
                    imports.push(Import { name, desc });
                }
                ensure_consumed(&sr)?;
                DecodedSection::Imports(imports)
            }
            11 => {
                let n = sr.read_count()?;
                let mut exports = Vec::with_capacity(n);
                for _ in 0..n {
                    let name = sr.read_extern_name()?;
                    let sort = sr.read_sort()?;
                    let index = sr.read_u32()?;
                    let desc = match sr.read_byte()? {
                        0x00 => None,
                        0x01 => Some(sr.read_extern_desc()?),
                        other => {
                            return Err(ComponentError::decode(format!(
                                "invalid export optional desc tag 0x{other:02x}"
                            ))
                            .at(sr.abs_offset()));
                        }
                    };
                    exports.push(Export {
                        name,
                        sort,
                        index,
                        desc,
                    });
                }
                ensure_consumed(&sr)?;
                DecodedSection::Exports(exports)
            }
            other => {
                return Err(ComponentError::decode(format!(
                    "unknown component section id {other}"
                ))
                .at(sec_offset));
            }
        };

        sections.push(section);
    }

    Ok(DecodedComponent { sections })
}

fn ensure_consumed(sr: &BinaryReader<'_>) -> ComponentResult<()> {
    if !sr.is_eof() {
        return Err(ComponentError::decode(format!(
            "trailing {} byte(s) at end of component section",
            sr.remaining()
        ))
        .at(sr.abs_offset()));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Static Validator
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StaticValInfo {
    contains_ptr: bool,
    contains_borrow: bool,
    flat_len: usize,
}

impl StaticValInfo {
    const SCALAR: Self = Self {
        contains_ptr: false,
        contains_borrow: false,
        flat_len: 1,
    };

    const PTR_LEN: Self = Self {
        contains_ptr: true,
        contains_borrow: false,
        flat_len: 2,
    };

    const BORROW: Self = Self {
        contains_ptr: false,
        contains_borrow: true,
        flat_len: 1,
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DefinedTypeKind {
    Value,
    Future(Option<StaticValInfo>),
    Stream(Option<StaticValInfo>),
    ErrorContext,
}

#[derive(Clone, Debug)]
struct StaticFuncInfo {
    is_async: bool,
    params_contain_ptr: bool,
    params_flat_len: usize,
    result: Option<StaticValInfo>,
}

#[derive(Clone, Debug)]
enum TypeEntryKind {
    Defined {
        kind: DefinedTypeKind,
        info: StaticValInfo,
    },
    Func(StaticFuncInfo),
    Resource {
        defined_locally: bool,
    },
    Instance(BTreeMap<String, InstanceExportKind>),
    Component,
}

#[derive(Clone, Debug)]
enum InstanceExportKind {
    Type(TypeEntryKind),
    Func(Option<StaticFuncInfo>),
    Value,
    Instance(BTreeMap<String, InstanceExportKind>),
    Component,
    CoreModule,
}

#[derive(Clone, Default)]
struct CoreExportsSummary {
    memories: BTreeMap<String, IndexType>,
    funcs: BTreeMap<String, CoreFuncType>,
}

#[derive(Clone, Default)]
struct ValidationScope {
    /// Exported memories and function signatures per core module.
    core_modules: Vec<CoreExportsSummary>,
    /// Exported memories and function signatures per core instance.
    core_instances: Vec<CoreExportsSummary>,
    /// Optional exported summary for `CoreType::Module` definitions.
    core_types: Vec<Option<CoreExportsSummary>>,
    /// Known core function signature (if statically resolved) for each core function.
    core_funcs: Vec<Option<CoreFuncType>>,
    core_tables: usize,
    /// Known `IndexType` (if statically resolved) for each core linear memory.
    core_memories: Vec<Option<IndexType>>,
    core_globals: usize,

    components: usize,
    instances: Vec<BTreeMap<String, InstanceExportKind>>,
    types: Vec<TypeEntryKind>,
    funcs: Vec<Option<StaticFuncInfo>>,
    values: usize,
    context_type: Option<CoreValType>,

    import_names: HashSet<String>,
    export_names: HashSet<String>,
    has_start: bool,
}

impl ValidationScope {
    fn check_core_index(&self, sort: CoreSort, idx: u32) -> ComponentResult<()> {
        let count = match sort {
            CoreSort::Func => self.core_funcs.len(),
            CoreSort::Table => self.core_tables,
            CoreSort::Memory => self.core_memories.len(),
            CoreSort::Global => self.core_globals,
            CoreSort::Type => self.core_types.len(),
            CoreSort::Module => self.core_modules.len(),
            CoreSort::Instance => self.core_instances.len(),
        };
        if (idx as usize) >= count {
            return Err(ComponentError::validation(format!(
                "core {sort:?} index {idx} out of bounds (have {count})"
            )));
        }
        Ok(())
    }

    fn check_sort_index(&self, sort: Sort, idx: u32) -> ComponentResult<()> {
        match sort {
            Sort::Core(cs) => self.check_core_index(cs, idx),
            Sort::Func => {
                if (idx as usize) >= self.funcs.len() {
                    return Err(ComponentError::validation(format!(
                        "func index {idx} out of bounds (have {})",
                        self.funcs.len()
                    )));
                }
                Ok(())
            }
            Sort::Value => {
                if (idx as usize) >= self.values {
                    return Err(ComponentError::validation(format!(
                        "value index {idx} out of bounds (have {})",
                        self.values
                    )));
                }
                Ok(())
            }
            Sort::Type => {
                if (idx as usize) >= self.types.len() {
                    return Err(ComponentError::validation(format!(
                        "type index {idx} out of bounds (have {})",
                        self.types.len()
                    )));
                }
                Ok(())
            }
            Sort::Component => {
                if (idx as usize) >= self.components {
                    return Err(ComponentError::validation(format!(
                        "component index {idx} out of bounds (have {})",
                        self.components
                    )));
                }
                Ok(())
            }
            Sort::Instance => {
                if (idx as usize) >= self.instances.len() {
                    return Err(ComponentError::validation(format!(
                        "instance index {idx} out of bounds (have {})",
                        self.instances.len()
                    )));
                }
                Ok(())
            }
        }
    }

    fn push_core_sort(&mut self, sort: CoreSort) {
        match sort {
            CoreSort::Func => self.core_funcs.push(None),
            CoreSort::Table => self.core_tables += 1,
            CoreSort::Memory => self.core_memories.push(None),
            CoreSort::Global => self.core_globals += 1,
            CoreSort::Type => self.core_types.push(None),
            CoreSort::Module => self.core_modules.push(CoreExportsSummary::default()),
            CoreSort::Instance => self.core_instances.push(CoreExportsSummary::default()),
        }
    }

    fn valtype_info(&self, vt: RawValType) -> ComponentResult<StaticValInfo> {
        match vt {
            RawValType::Primitive(PrimitiveType::String) => Ok(StaticValInfo::PTR_LEN),
            RawValType::Primitive(_) => Ok(StaticValInfo::SCALAR),
            RawValType::TypeIdx(idx) => {
                let kind = self.types.get(idx as usize).ok_or_else(|| {
                    ComponentError::validation(format!(
                        "valtype index {idx} out of bounds (have {})",
                        self.types.len()
                    ))
                })?;
                match kind {
                    TypeEntryKind::Defined { info, .. } => Ok(*info),
                    _ => Err(ComponentError::validation(format!(
                        "type index {idx} is not a defined value type"
                    ))),
                }
            }
        }
    }

    fn check_valtype(&self, vt: RawValType) -> ComponentResult<()> {
        let _ = self.valtype_info(vt)?;
        Ok(())
    }

    fn check_stream_type(&self, idx: u32, builtin: &str) -> ComponentResult<Option<StaticValInfo>> {
        match self.types.get(idx as usize) {
            Some(TypeEntryKind::Defined {
                kind: DefinedTypeKind::Stream(elem),
                ..
            }) => Ok(*elem),
            _ => Err(ComponentError::validation(format!(
                "{builtin} type index {idx} is not a stream type"
            ))),
        }
    }

    fn check_future_type(&self, idx: u32, builtin: &str) -> ComponentResult<Option<StaticValInfo>> {
        match self.types.get(idx as usize) {
            Some(TypeEntryKind::Defined {
                kind: DefinedTypeKind::Future(elem),
                ..
            }) => Ok(*elem),
            _ => Err(ComponentError::validation(format!(
                "{builtin} type index {idx} is not a future type"
            ))),
        }
    }

    fn validate_context_op(
        &mut self,
        ty: CoreValType,
        slot: u32,
        builtin: &str,
    ) -> ComponentResult<()> {
        if ty != CoreValType::I32 {
            return Err(ComponentError::validation(format!(
                "{builtin} only supports i32 task-local storage slots, got {ty:?}"
            )));
        }
        if slot > 1 {
            return Err(ComponentError::validation(format!(
                "{builtin} slot index {slot} out of bounds (must be 0 or 1)"
            )));
        }
        if let Some(prev) = self.context_type {
            if prev != ty {
                return Err(ComponentError::validation(format!(
                    "{builtin} type {ty:?} does not match previous context type {prev:?}"
                )));
            }
        } else {
            self.context_type = Some(ty);
        }
        Ok(())
    }
}

/// Statically validates a [`DecodedComponent`], checking embedded core modules, index bounds,
/// section constraints, resource bounds, and Canonical ABI option rules.
pub fn validate_component(
    component: &DecodedComponent,
    limits: &ComponentLimits,
) -> ComponentResult<()> {
    let mut outer: Vec<ValidationScope> = Vec::new();
    validate_component_in_scope(component, limits, &mut outer, 0)
}

fn validate_component_in_scope(
    component: &DecodedComponent,
    limits: &ComponentLimits,
    outer: &mut Vec<ValidationScope>,
    depth: usize,
) -> ComponentResult<()> {
    if depth > limits.max_nesting_depth {
        return Err(ComponentError::limit("component nesting depth exceeded"));
    }

    let mut scope = ValidationScope::default();
    let features = FeatureSet::default();
    let core_limits = ResourceLimits::default();

    for section in &component.sections {
        match section {
            DecodedSection::Custom(_) => {}
            DecodedSection::CoreModule(bytes) => {
                let validated = wtime_validate::validate(bytes, &features, &core_limits)?;
                scope
                    .core_modules
                    .push(extract_core_module_exports(validated.decoded()));
            }
            DecodedSection::CoreInstances(exprs) => {
                for expr in exprs {
                    let summary = match expr {
                        CoreInstanceExpr::Instantiate { module, args } => {
                            scope.check_core_index(CoreSort::Module, *module)?;
                            let mut seen = HashSet::new();
                            for (name, inst_idx) in args {
                                if !seen.insert(name.as_str()) {
                                    return Err(ComponentError::validation(format!(
                                        "duplicate core instantiate arg '{name}'"
                                    )));
                                }
                                scope.check_core_index(CoreSort::Instance, *inst_idx)?;
                            }
                            scope.core_modules[*module as usize].clone()
                        }
                        CoreInstanceExpr::FromExports(exports) => {
                            let mut seen = HashSet::new();
                            let mut summary = CoreExportsSummary::default();
                            for (name, sort, idx) in exports {
                                if !seen.insert(name.as_str()) {
                                    return Err(ComponentError::validation(format!(
                                        "duplicate inline core export '{name}'"
                                    )));
                                }
                                scope.check_core_index(*sort, *idx)?;
                                if *sort == CoreSort::Memory
                                    && let Some(index_type) = scope.core_memories[*idx as usize]
                                {
                                    summary.memories.insert(name.clone(), index_type);
                                }
                                if *sort == CoreSort::Func
                                    && let Some(sig) = &scope.core_funcs[*idx as usize]
                                {
                                    summary.funcs.insert(name.clone(), sig.clone());
                                }
                            }
                            summary
                        }
                    };
                    scope.core_instances.push(summary);
                }
            }
            DecodedSection::CoreTypes(types) => {
                for ct in types {
                    validate_core_type(ct)?;
                    scope.core_types.push(extract_core_type_exports(ct));
                }
            }
            DecodedSection::Component(nested) => {
                outer.push(scope.clone());
                let res = validate_component_in_scope(nested, limits, outer, depth + 1);
                outer.pop();
                res?;
                scope.components += 1;
            }
            DecodedSection::Instances(exprs) => {
                for expr in exprs {
                    let mut shape = BTreeMap::new();
                    match expr {
                        InstanceExpr::Instantiate { component, args } => {
                            scope.check_sort_index(Sort::Component, *component)?;
                            let mut seen = HashSet::new();
                            for (name, sort, idx) in args {
                                if !seen.insert(name.as_str()) {
                                    return Err(ComponentError::validation(format!(
                                        "duplicate component instantiate arg '{name}'"
                                    )));
                                }
                                scope.check_sort_index(*sort, *idx)?;
                            }
                        }
                        InstanceExpr::FromExports(exports) => {
                            let mut seen = HashSet::new();
                            for (name, sort, idx) in exports {
                                if !seen.insert(name.name.as_str()) {
                                    return Err(ComponentError::validation(format!(
                                        "duplicate inline instance export '{}'",
                                        name.name
                                    )));
                                }
                                scope.check_sort_index(*sort, *idx)?;
                                let kind = export_kind_from_sort(&scope, *sort, *idx);
                                shape.insert(name.name.clone(), kind);
                            }
                        }
                    }
                    scope.instances.push(shape);
                }
            }
            DecodedSection::Aliases(aliases) => {
                for alias in aliases {
                    validate_alias(alias, &mut scope, outer)?;
                }
            }
            DecodedSection::Types(types) => {
                for ty in types {
                    let kind = validate_raw_type(ty, &scope, outer, limits, 0)?;
                    scope.types.push(kind);
                }
            }
            DecodedSection::Canonicals(canons) => {
                for canon in canons {
                    match canon {
                        CanonFunc::Lift {
                            core_func,
                            options,
                            func_type,
                        } => {
                            scope.check_core_index(CoreSort::Func, *core_func)?;
                            let validated = validate_canon_options(
                                options,
                                true,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if let Some(cb_idx) = validated.callback
                                && let Some(sig) = &scope.core_funcs[cb_idx as usize]
                                && (sig.params.as_slice()
                                    != [CoreValType::I32, CoreValType::I32, CoreValType::I32]
                                    || sig.results.as_slice() != [CoreValType::I32])
                            {
                                return Err(ComponentError::validation(format!(
                                    "canonical callback func {cb_idx} must have signature (i32, i32, i32) -> (i32)"
                                )));
                            }
                            let ft = scope.types.get(*func_type as usize).ok_or_else(|| {
                                ComponentError::validation(format!(
                                    "canon lift func_type {func_type} out of bounds"
                                ))
                            })?;
                            let TypeEntryKind::Func(func_info) = ft else {
                                return Err(ComponentError::validation(format!(
                                    "canon lift type {func_type} is not a function type"
                                )));
                            };
                            if validated.is_async && !func_info.is_async {
                                return Err(ComponentError::validation(
                                    "canon lift with async option requires an async function type",
                                ));
                            }
                            let func_info = func_info.clone();
                            scope.funcs.push(Some(func_info));
                        }
                        CanonFunc::Lower { func, options } => {
                            scope.check_sort_index(Sort::Func, *func)?;
                            let validated = validate_canon_options(
                                options,
                                false,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if let Some(fi) = scope.funcs[*func as usize].as_ref() {
                                if validated.is_async && !fi.is_async {
                                    return Err(ComponentError::validation(
                                        "canon lower with async option requires an async function type",
                                    ));
                                }
                                if validated.is_async {
                                    let spills_params =
                                        fi.params_flat_len > crate::canon::MAX_FLAT_ASYNC_PARAMS;
                                    let has_result =
                                        fi.result.as_ref().is_some_and(|r| r.flat_len > 0);
                                    if (fi.params_contain_ptr || spills_params || has_result)
                                        && validated.memory.is_none()
                                    {
                                        return Err(ComponentError::validation(
                                            "async canon lower requires a memory canonical option",
                                        ));
                                    }
                                    if fi.result.as_ref().is_some_and(|r| r.contains_ptr)
                                        && validated.realloc.is_none()
                                    {
                                        return Err(ComponentError::validation(
                                            "async canon lower with pointer-containing result requires a realloc canonical option",
                                        ));
                                    }
                                }
                            }
                            scope.core_funcs.push(None);
                        }
                        CanonFunc::ResourceNew { resource_type } => {
                            match scope.types.get(*resource_type as usize) {
                                Some(TypeEntryKind::Resource {
                                    defined_locally: true,
                                }) => {}
                                Some(TypeEntryKind::Resource {
                                    defined_locally: false,
                                }) => {
                                    return Err(ComponentError::validation(
                                        "canon resource.new requires a locally-defined resource type",
                                    ));
                                }
                                _ => {
                                    return Err(ComponentError::validation(format!(
                                        "canon resource.new type {resource_type} is not a resource type"
                                    )));
                                }
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::ResourceDrop { resource_type } => {
                            if !matches!(
                                scope.types.get(*resource_type as usize),
                                Some(TypeEntryKind::Resource { .. })
                            ) {
                                return Err(ComponentError::validation(format!(
                                    "canon resource.drop type {resource_type} is not a resource type"
                                )));
                            }
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![CoreValType::I32], Vec::new())));
                        }
                        CanonFunc::ResourceRep { resource_type } => {
                            match scope.types.get(*resource_type as usize) {
                                Some(TypeEntryKind::Resource {
                                    defined_locally: true,
                                }) => {}
                                Some(TypeEntryKind::Resource {
                                    defined_locally: false,
                                }) => {
                                    return Err(ComponentError::validation(
                                        "canon resource.rep requires a locally-defined resource type",
                                    ));
                                }
                                _ => {
                                    return Err(ComponentError::validation(format!(
                                        "canon resource.rep type {resource_type} is not a resource type"
                                    )));
                                }
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::TaskCancel => {
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), Vec::new())));
                        }
                        CanonFunc::SubtaskCancel { .. } => {
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::TaskReturn {
                            result,
                            named_results,
                            options,
                        } => {
                            let mut any_ptr = false;
                            let mut total_flat_len = 0usize;
                            if let Some(vt) = result {
                                let info = scope.valtype_info(*vt)?;
                                if info.contains_borrow {
                                    return Err(ComponentError::validation(
                                        "canon task.return result cannot contain a borrow handle",
                                    ));
                                }
                                any_ptr |= info.contains_ptr;
                                total_flat_len = total_flat_len.saturating_add(info.flat_len);
                            }
                            let mut seen = HashSet::new();
                            for (name, vt) in named_results {
                                if !seen.insert(name.as_str()) {
                                    return Err(ComponentError::validation(format!(
                                        "duplicate task.return named result '{name}'"
                                    )));
                                }
                                let info = scope.valtype_info(*vt)?;
                                if info.contains_borrow {
                                    return Err(ComponentError::validation(
                                        "canon task.return result cannot contain a borrow handle",
                                    ));
                                }
                                any_ptr |= info.contains_ptr;
                                total_flat_len = total_flat_len.saturating_add(info.flat_len);
                            }
                            let validated = validate_async_builtin_options(
                                "canon task.return",
                                options,
                                false,
                                false,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if (any_ptr || total_flat_len > crate::canon::MAX_FLAT_PARAMS)
                                && validated.memory.is_none()
                            {
                                return Err(ComponentError::validation(
                                    "canon task.return requires a memory canonical option for pointer-containing or spilled results",
                                ));
                            }
                            scope.core_funcs.push(None);
                        }
                        CanonFunc::ContextGet { ty, slot } => {
                            scope.validate_context_op(*ty, *slot, "canon context.get")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), vec![*ty])));
                        }
                        CanonFunc::ContextSet { ty, slot } => {
                            scope.validate_context_op(*ty, *slot, "canon context.set")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![*ty], Vec::new())));
                        }
                        CanonFunc::ThreadYield => {
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), vec![CoreValType::I32])));
                        }
                        CanonFunc::SubtaskDrop
                        | CanonFunc::WaitableSetDrop
                        | CanonFunc::ErrorContextDrop => {
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![CoreValType::I32], Vec::new())));
                        }
                        CanonFunc::WaitableSetNew => {
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), vec![CoreValType::I32])));
                        }
                        CanonFunc::WaitableSetWait { memory }
                        | CanonFunc::WaitableSetPoll { memory } => {
                            scope.check_core_index(CoreSort::Memory, *memory)?;
                            validate_canon_memory_index_type(&scope, Some(*memory))?;
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::WaitableJoin => {
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32],
                                Vec::new(),
                            )));
                        }
                        CanonFunc::BackpressureInc | CanonFunc::BackpressureDec => {
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), Vec::new())));
                        }
                        CanonFunc::StreamNew { ty } => {
                            scope.check_stream_type(*ty, "canon stream.new")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), vec![CoreValType::I64])));
                        }
                        CanonFunc::StreamRead { ty, options } => {
                            let elem_info = scope.check_stream_type(*ty, "canon stream.read")?;
                            let validated = validate_async_builtin_options(
                                "canon stream.read",
                                options,
                                true,
                                true,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if elem_info.is_some() && validated.memory.is_none() {
                                return Err(ComponentError::validation(
                                    "canon stream.read with payload type requires a memory canonical option",
                                ));
                            }
                            if elem_info.is_some_and(|i| i.contains_ptr)
                                && validated.realloc.is_none()
                            {
                                return Err(ComponentError::validation(
                                    "canon stream.read with pointer-containing payload requires a realloc canonical option",
                                ));
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::StreamWrite { ty, options } => {
                            let elem_info = scope.check_stream_type(*ty, "canon stream.write")?;
                            let validated = validate_async_builtin_options(
                                "canon stream.write",
                                options,
                                false,
                                true,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if elem_info.is_some() && validated.memory.is_none() {
                                return Err(ComponentError::validation(
                                    "canon stream.write with payload type requires a memory canonical option",
                                ));
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::StreamCancelRead { ty, .. } => {
                            scope.check_stream_type(*ty, "canon stream.cancel-read")?;
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::StreamCancelWrite { ty, .. } => {
                            scope.check_stream_type(*ty, "canon stream.cancel-write")?;
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::StreamDropReadable { ty } => {
                            scope.check_stream_type(*ty, "canon stream.drop-readable")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![CoreValType::I32], Vec::new())));
                        }
                        CanonFunc::StreamDropWritable { ty } => {
                            scope.check_stream_type(*ty, "canon stream.drop-writable")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![CoreValType::I32], Vec::new())));
                        }
                        CanonFunc::FutureNew { ty } => {
                            scope.check_future_type(*ty, "canon future.new")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(Vec::new(), vec![CoreValType::I64])));
                        }
                        CanonFunc::FutureRead { ty, options } => {
                            let elem_info = scope.check_future_type(*ty, "canon future.read")?;
                            let validated = validate_async_builtin_options(
                                "canon future.read",
                                options,
                                true,
                                true,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if elem_info.is_some() && validated.memory.is_none() {
                                return Err(ComponentError::validation(
                                    "canon future.read with payload type requires a memory canonical option",
                                ));
                            }
                            if elem_info.is_some_and(|i| i.contains_ptr)
                                && validated.realloc.is_none()
                            {
                                return Err(ComponentError::validation(
                                    "canon future.read with pointer-containing payload requires a realloc canonical option",
                                ));
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::FutureWrite { ty, options } => {
                            let elem_info = scope.check_future_type(*ty, "canon future.write")?;
                            let validated = validate_async_builtin_options(
                                "canon future.write",
                                options,
                                false,
                                true,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if elem_info.is_some() && validated.memory.is_none() {
                                return Err(ComponentError::validation(
                                    "canon future.write with payload type requires a memory canonical option",
                                ));
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::FutureCancelRead { ty, .. } => {
                            scope.check_future_type(*ty, "canon future.cancel-read")?;
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::FutureCancelWrite { ty, .. } => {
                            scope.check_future_type(*ty, "canon future.cancel-write")?;
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::FutureDropReadable { ty } => {
                            scope.check_future_type(*ty, "canon future.drop-readable")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![CoreValType::I32], Vec::new())));
                        }
                        CanonFunc::FutureDropWritable { ty } => {
                            scope.check_future_type(*ty, "canon future.drop-writable")?;
                            scope
                                .core_funcs
                                .push(Some(CoreFuncType::new(vec![CoreValType::I32], Vec::new())));
                        }
                        CanonFunc::ErrorContextNew { options } => {
                            let validated = validate_async_builtin_options(
                                "canon error-context.new",
                                options,
                                false,
                                false,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if validated.memory.is_none() {
                                return Err(ComponentError::validation(
                                    "canon error-context.new requires a memory canonical option",
                                ));
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32],
                                vec![CoreValType::I32],
                            )));
                        }
                        CanonFunc::ErrorContextDebugMessage { options } => {
                            let validated = validate_async_builtin_options(
                                "canon error-context.debug-message",
                                options,
                                true,
                                false,
                                scope.core_memories.len(),
                                scope.core_funcs.len(),
                            )?;
                            validate_canon_memory_index_type(&scope, validated.memory)?;
                            if validated.memory.is_none() {
                                return Err(ComponentError::validation(
                                    "canon error-context.debug-message requires a memory canonical option",
                                ));
                            }
                            if validated.realloc.is_none() {
                                return Err(ComponentError::validation(
                                    "canon error-context.debug-message requires a realloc canonical option",
                                ));
                            }
                            scope.core_funcs.push(Some(CoreFuncType::new(
                                vec![CoreValType::I32, CoreValType::I32],
                                Vec::new(),
                            )));
                        }
                    }
                }
            }
            DecodedSection::Start(start) => {
                if scope.has_start {
                    return Err(ComponentError::validation("duplicate start section"));
                }
                scope.has_start = true;
                scope.check_sort_index(Sort::Func, start.func)?;
                for &arg in &start.args {
                    scope.check_sort_index(Sort::Value, arg)?;
                }
                scope.values += start.results as usize;
            }
            DecodedSection::Imports(imports) => {
                for imp in imports {
                    if !scope.import_names.insert(imp.name.name.clone()) {
                        return Err(ComponentError::validation(format!(
                            "duplicate component import '{}'",
                            imp.name.name
                        )));
                    }
                    apply_extern_desc(&mut scope, imp.desc)?;
                }
            }
            DecodedSection::Exports(exports) => {
                for exp in exports {
                    if !scope.export_names.insert(exp.name.name.clone()) {
                        return Err(ComponentError::validation(format!(
                            "duplicate component export '{}'",
                            exp.name.name
                        )));
                    }
                    scope.check_sort_index(exp.sort, exp.index)?;
                    if let Some(desc) = exp.desc {
                        validate_extern_desc_ref(&scope, desc)?;
                    }
                    // Per Component Model spec, every export appends a new entry to its index space.
                    match exp.sort {
                        Sort::Core(CoreSort::Func) => {
                            let cloned = scope.core_funcs[exp.index as usize].clone();
                            scope.core_funcs.push(cloned);
                        }
                        Sort::Core(CoreSort::Memory) => {
                            let cloned = scope.core_memories[exp.index as usize];
                            scope.core_memories.push(cloned);
                        }
                        Sort::Core(CoreSort::Module) => {
                            let cloned = scope.core_modules[exp.index as usize].clone();
                            scope.core_modules.push(cloned);
                        }
                        Sort::Core(CoreSort::Instance) => {
                            let cloned = scope.core_instances[exp.index as usize].clone();
                            scope.core_instances.push(cloned);
                        }
                        Sort::Core(CoreSort::Type) => {
                            let cloned = scope.core_types[exp.index as usize].clone();
                            scope.core_types.push(cloned);
                        }
                        Sort::Core(cs) => scope.push_core_sort(cs),
                        Sort::Func => {
                            let cloned = scope.funcs[exp.index as usize].clone();
                            scope.funcs.push(cloned);
                        }
                        Sort::Value => scope.values += 1,
                        Sort::Type => {
                            let cloned = scope.types[exp.index as usize].clone();
                            scope.types.push(cloned);
                        }
                        Sort::Component => scope.components += 1,
                        Sort::Instance => {
                            let cloned = scope.instances[exp.index as usize].clone();
                            scope.instances.push(cloned);
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn export_kind_from_sort(scope: &ValidationScope, sort: Sort, idx: u32) -> InstanceExportKind {
    match sort {
        Sort::Core(_) => InstanceExportKind::CoreModule,
        Sort::Func => InstanceExportKind::Func(scope.funcs[idx as usize].clone()),
        Sort::Value => InstanceExportKind::Value,
        Sort::Component => InstanceExportKind::Component,
        Sort::Type => InstanceExportKind::Type(scope.types[idx as usize].clone()),
        Sort::Instance => InstanceExportKind::Instance(scope.instances[idx as usize].clone()),
    }
}

fn validate_core_type(ct: &CoreType) -> ComponentResult<()> {
    match ct {
        CoreType::Func(_) => Ok(()),
        CoreType::Module(decls) => {
            let mut local_types = 0usize;
            for decl in decls {
                match decl {
                    CoreModuleDecl::Type(inner) => {
                        validate_core_type(inner)?;
                        local_types += 1;
                    }
                    CoreModuleDecl::OuterAlias {
                        sort: CoreSort::Type,
                        ..
                    } => {
                        local_types += 1;
                    }
                    CoreModuleDecl::Import { desc, .. } | CoreModuleDecl::Export { desc, .. } => {
                        if let CoreExternDesc::Func(idx) = desc
                            && (*idx as usize) >= local_types
                        {
                            return Err(ComponentError::validation(format!(
                                "core module type func index {idx} out of bounds (have {local_types})"
                            )));
                        }
                    }
                    CoreModuleDecl::OuterAlias { .. } => {}
                }
            }
            Ok(())
        }
    }
}

fn validate_extern_desc_ref(scope: &ValidationScope, desc: ExternDesc) -> ComponentResult<()> {
    match desc {
        ExternDesc::CoreModule(idx) => scope.check_core_index(CoreSort::Type, idx),
        ExternDesc::Func(idx) => {
            let kind = scope.types.get(idx as usize).ok_or_else(|| {
                ComponentError::validation(format!("func extern type {idx} out of bounds"))
            })?;
            if !matches!(kind, TypeEntryKind::Func(_)) {
                return Err(ComponentError::validation(format!(
                    "func extern type {idx} is not a func type"
                )));
            }
            Ok(())
        }
        ExternDesc::Value(vt) => scope.check_valtype(vt),
        ExternDesc::Type(TypeBound::Eq(idx)) => scope.check_sort_index(Sort::Type, idx),
        ExternDesc::Type(TypeBound::SubResource) => Ok(()),
        ExternDesc::Component(idx) => {
            let kind = scope.types.get(idx as usize).ok_or_else(|| {
                ComponentError::validation(format!("component extern type {idx} out of bounds"))
            })?;
            if !matches!(kind, TypeEntryKind::Component) {
                return Err(ComponentError::validation(format!(
                    "component extern type {idx} is not a component type"
                )));
            }
            Ok(())
        }
        ExternDesc::Instance(idx) => {
            let kind = scope.types.get(idx as usize).ok_or_else(|| {
                ComponentError::validation(format!("instance extern type {idx} out of bounds"))
            })?;
            if !matches!(kind, TypeEntryKind::Instance(_)) {
                return Err(ComponentError::validation(format!(
                    "instance extern type {idx} is not an instance type"
                )));
            }
            Ok(())
        }
    }
}

fn apply_extern_desc(scope: &mut ValidationScope, desc: ExternDesc) -> ComponentResult<()> {
    validate_extern_desc_ref(scope, desc)?;
    match desc {
        ExternDesc::CoreModule(idx) => {
            let mem_exports = scope
                .core_types
                .get(idx as usize)
                .and_then(|m| m.clone())
                .unwrap_or_default();
            scope.core_modules.push(mem_exports);
        }
        ExternDesc::Func(idx) => {
            let info = match &scope.types[idx as usize] {
                TypeEntryKind::Func(fi) => Some(fi.clone()),
                _ => None,
            };
            scope.funcs.push(info);
        }
        ExternDesc::Value(_) => scope.values += 1,
        ExternDesc::Type(TypeBound::SubResource) => {
            scope.types.push(TypeEntryKind::Resource {
                defined_locally: false,
            });
        }
        ExternDesc::Type(TypeBound::Eq(idx)) => {
            let kind = match &scope.types[idx as usize] {
                TypeEntryKind::Resource { .. } => TypeEntryKind::Resource {
                    defined_locally: false,
                },
                other => other.clone(),
            };
            scope.types.push(kind);
        }
        ExternDesc::Component(_) => scope.components += 1,
        ExternDesc::Instance(idx) => {
            let shape = match &scope.types[idx as usize] {
                TypeEntryKind::Instance(map) => map.clone(),
                _ => BTreeMap::new(),
            };
            scope.instances.push(shape);
        }
    }
    Ok(())
}

fn validate_alias(
    alias: &Alias,
    scope: &mut ValidationScope,
    outer: &[ValidationScope],
) -> ComponentResult<()> {
    match alias {
        Alias::InstanceExport {
            sort,
            instance,
            name,
        } => {
            if matches!(sort, Sort::Core(_)) {
                return Err(ComponentError::validation(
                    "instance export alias cannot have core sort",
                ));
            }
            let shape = scope.instances.get(*instance as usize).ok_or_else(|| {
                ComponentError::validation(format!(
                    "alias instance index {instance} out of bounds (have {})",
                    scope.instances.len()
                ))
            })?;
            let found = shape.get(name).cloned();
            match sort {
                Sort::Func => {
                    let info = match found {
                        Some(InstanceExportKind::Func(fi)) => fi,
                        _ => None,
                    };
                    scope.funcs.push(info);
                }
                Sort::Value => scope.values += 1,
                Sort::Component => scope.components += 1,
                Sort::Instance => {
                    let sub = match found {
                        Some(InstanceExportKind::Instance(m)) => m,
                        _ => BTreeMap::new(),
                    };
                    scope.instances.push(sub);
                }
                Sort::Type => {
                    let kind = match found {
                        Some(InstanceExportKind::Type(k)) => match k {
                            TypeEntryKind::Resource { .. } => TypeEntryKind::Resource {
                                defined_locally: false,
                            },
                            other => other,
                        },
                        _ => TypeEntryKind::Defined {
                            kind: DefinedTypeKind::Value,
                            info: StaticValInfo::SCALAR,
                        },
                    };
                    scope.types.push(kind);
                }
                Sort::Core(_) => unreachable!(),
            }
            Ok(())
        }
        Alias::CoreInstanceExport {
            sort,
            instance,
            name,
        } => {
            scope.check_core_index(CoreSort::Instance, *instance)?;
            if *sort == CoreSort::Memory {
                let index_type = scope.core_instances[*instance as usize]
                    .memories
                    .get(name)
                    .copied();
                scope.core_memories.push(index_type);
            } else if *sort == CoreSort::Func {
                let sig = scope.core_instances[*instance as usize]
                    .funcs
                    .get(name)
                    .cloned();
                scope.core_funcs.push(sig);
            } else {
                scope.push_core_sort(*sort);
            }
            Ok(())
        }
        Alias::Outer { sort, count, index } => {
            let target = if *count == 0 {
                scope as &ValidationScope
            } else {
                let back = *count as usize;
                if back > outer.len() {
                    return Err(ComponentError::validation(format!(
                        "outer alias count {count} exceeds enclosing scope depth {}",
                        outer.len()
                    )));
                }
                &outer[outer.len() - back]
            };
            target.check_sort_index(*sort, *index)?;
            let cloned_func = if matches!(sort, Sort::Func) {
                Some(target.funcs[*index as usize].clone())
            } else {
                None
            };
            let cloned_type = if matches!(sort, Sort::Type) {
                Some(target.types[*index as usize].clone())
            } else {
                None
            };
            let cloned_inst = if matches!(sort, Sort::Instance) {
                Some(target.instances[*index as usize].clone())
            } else {
                None
            };
            let cloned_core_func = if matches!(sort, Sort::Core(CoreSort::Func)) {
                Some(target.core_funcs[*index as usize].clone())
            } else {
                None
            };
            let cloned_core_mem = if matches!(sort, Sort::Core(CoreSort::Memory)) {
                Some(target.core_memories[*index as usize])
            } else {
                None
            };
            let cloned_core_mod = if matches!(sort, Sort::Core(CoreSort::Module)) {
                Some(target.core_modules[*index as usize].clone())
            } else {
                None
            };
            let cloned_core_inst = if matches!(sort, Sort::Core(CoreSort::Instance)) {
                Some(target.core_instances[*index as usize].clone())
            } else {
                None
            };
            let cloned_core_ty = if matches!(sort, Sort::Core(CoreSort::Type)) {
                Some(target.core_types[*index as usize].clone())
            } else {
                None
            };
            match sort {
                Sort::Core(CoreSort::Func) => {
                    scope.core_funcs.push(cloned_core_func.unwrap());
                }
                Sort::Core(CoreSort::Memory) => {
                    scope.core_memories.push(cloned_core_mem.unwrap());
                }
                Sort::Core(CoreSort::Module) => {
                    scope.core_modules.push(cloned_core_mod.unwrap());
                }
                Sort::Core(CoreSort::Instance) => {
                    scope.core_instances.push(cloned_core_inst.unwrap());
                }
                Sort::Core(CoreSort::Type) => {
                    scope.core_types.push(cloned_core_ty.unwrap());
                }
                Sort::Core(cs) => scope.push_core_sort(*cs),
                Sort::Func => scope.funcs.push(cloned_func.unwrap()),
                Sort::Value => scope.values += 1,
                Sort::Type => scope.types.push(cloned_type.unwrap()),
                Sort::Component => scope.components += 1,
                Sort::Instance => scope.instances.push(cloned_inst.unwrap()),
            }
            Ok(())
        }
    }
}

fn validate_raw_type(
    ty: &RawComponentType,
    scope: &ValidationScope,
    outer: &[ValidationScope],
    limits: &ComponentLimits,
    depth: usize,
) -> ComponentResult<TypeEntryKind> {
    if depth > limits.max_type_depth {
        return Err(ComponentError::limit(
            "component type nesting depth exceeded",
        ));
    }
    match ty {
        RawComponentType::Defined(def) => {
            let (kind, info) = match def {
                RawDefinedType::Primitive(PrimitiveType::String) => {
                    (DefinedTypeKind::Value, StaticValInfo::PTR_LEN)
                }
                RawDefinedType::Primitive(PrimitiveType::ErrorContext) => {
                    (DefinedTypeKind::ErrorContext, StaticValInfo::SCALAR)
                }
                RawDefinedType::Primitive(_) => (DefinedTypeKind::Value, StaticValInfo::SCALAR),
                RawDefinedType::Record(fields) => {
                    if fields.is_empty() {
                        return Err(ComponentError::validation(
                            "record type must have at least one field",
                        ));
                    }
                    let mut seen = HashSet::new();
                    let mut info = StaticValInfo::default();
                    for (name, vt) in fields {
                        if !seen.insert(name.as_str()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate record field '{name}'"
                            )));
                        }
                        let fi = scope.valtype_info(*vt)?;
                        info.contains_ptr |= fi.contains_ptr;
                        info.contains_borrow |= fi.contains_borrow;
                        info.flat_len = info.flat_len.saturating_add(fi.flat_len);
                    }
                    (DefinedTypeKind::Value, info)
                }
                RawDefinedType::Variant(cases) => {
                    if cases.is_empty() {
                        return Err(ComponentError::validation(
                            "variant type must have at least one case",
                        ));
                    }
                    let mut seen = HashSet::new();
                    let mut contains_ptr = false;
                    let mut contains_borrow = false;
                    let mut max_payload_flat = 0usize;
                    for (i, case) in cases.iter().enumerate() {
                        if !seen.insert(case.name.as_str()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate variant case '{}'",
                                case.name
                            )));
                        }
                        if let Some(vt) = case.ty {
                            let ci = scope.valtype_info(vt)?;
                            contains_ptr |= ci.contains_ptr;
                            contains_borrow |= ci.contains_borrow;
                            max_payload_flat = max_payload_flat.max(ci.flat_len);
                        }
                        if let Some(r) = case.refines
                            && (r as usize) >= i
                        {
                            return Err(ComponentError::validation(format!(
                                "variant refines index {r} out of bounds for case {i}"
                            )));
                        }
                    }
                    (
                        DefinedTypeKind::Value,
                        StaticValInfo {
                            contains_ptr,
                            contains_borrow,
                            flat_len: 1usize.saturating_add(max_payload_flat),
                        },
                    )
                }
                RawDefinedType::List(elem) => {
                    let ei = scope.valtype_info(*elem)?;
                    (
                        DefinedTypeKind::Value,
                        StaticValInfo {
                            contains_ptr: true,
                            contains_borrow: ei.contains_borrow,
                            flat_len: 2,
                        },
                    )
                }
                RawDefinedType::Tuple(elems) => {
                    if elems.is_empty() {
                        return Err(ComponentError::validation(
                            "tuple type must have at least one element",
                        ));
                    }
                    let mut info = StaticValInfo::default();
                    for &vt in elems {
                        let ei = scope.valtype_info(vt)?;
                        info.contains_ptr |= ei.contains_ptr;
                        info.contains_borrow |= ei.contains_borrow;
                        info.flat_len = info.flat_len.saturating_add(ei.flat_len);
                    }
                    (DefinedTypeKind::Value, info)
                }
                RawDefinedType::Flags(labels) => {
                    if labels.is_empty() {
                        return Err(ComponentError::validation(
                            "flags type must have at least one flag",
                        ));
                    }
                    let mut seen = HashSet::new();
                    for label in labels {
                        if !seen.insert(label.as_str()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate flag label '{label}'"
                            )));
                        }
                    }
                    (
                        DefinedTypeKind::Value,
                        StaticValInfo {
                            contains_ptr: false,
                            contains_borrow: false,
                            flat_len: labels.len().div_ceil(32),
                        },
                    )
                }
                RawDefinedType::Enum(cases) => {
                    if cases.is_empty() {
                        return Err(ComponentError::validation(
                            "enum type must have at least one case",
                        ));
                    }
                    let mut seen = HashSet::new();
                    for label in cases {
                        if !seen.insert(label.as_str()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate enum case '{label}'"
                            )));
                        }
                    }
                    (DefinedTypeKind::Value, StaticValInfo::SCALAR)
                }
                RawDefinedType::Option(inner) => {
                    let ii = scope.valtype_info(*inner)?;
                    (
                        DefinedTypeKind::Value,
                        StaticValInfo {
                            contains_ptr: ii.contains_ptr,
                            contains_borrow: ii.contains_borrow,
                            flat_len: 1usize.saturating_add(ii.flat_len),
                        },
                    )
                }
                RawDefinedType::Result { ok, err } => {
                    let ok_i = ok.map(|vt| scope.valtype_info(vt)).transpose()?;
                    let err_i = err.map(|vt| scope.valtype_info(vt)).transpose()?;
                    let contains_ptr = ok_i.is_some_and(|i| i.contains_ptr)
                        || err_i.is_some_and(|i| i.contains_ptr);
                    let contains_borrow = ok_i.is_some_and(|i| i.contains_borrow)
                        || err_i.is_some_and(|i| i.contains_borrow);
                    let max_flat = ok_i
                        .map_or(0, |i| i.flat_len)
                        .max(err_i.map_or(0, |i| i.flat_len));
                    (
                        DefinedTypeKind::Value,
                        StaticValInfo {
                            contains_ptr,
                            contains_borrow,
                            flat_len: 1usize.saturating_add(max_flat),
                        },
                    )
                }
                RawDefinedType::Own(idx) => {
                    if !matches!(
                        scope.types.get(*idx as usize),
                        Some(TypeEntryKind::Resource { .. })
                    ) {
                        return Err(ComponentError::validation(format!(
                            "own/borrow type index {idx} does not refer to a resource type"
                        )));
                    }
                    (DefinedTypeKind::Value, StaticValInfo::SCALAR)
                }
                RawDefinedType::Borrow(idx) => {
                    if !matches!(
                        scope.types.get(*idx as usize),
                        Some(TypeEntryKind::Resource { .. })
                    ) {
                        return Err(ComponentError::validation(format!(
                            "own/borrow type index {idx} does not refer to a resource type"
                        )));
                    }
                    (DefinedTypeKind::Value, StaticValInfo::BORROW)
                }
                RawDefinedType::Future(payload) => {
                    let pinfo = payload.map(|vt| scope.valtype_info(vt)).transpose()?;
                    if pinfo.is_some_and(|i| i.contains_borrow) {
                        return Err(ComponentError::validation(
                            "future payload type cannot transitively contain a borrow handle",
                        ));
                    }
                    (DefinedTypeKind::Future(pinfo), StaticValInfo::SCALAR)
                }
                RawDefinedType::Stream(payload) => {
                    let pinfo = payload.map(|vt| scope.valtype_info(vt)).transpose()?;
                    if pinfo.is_some_and(|i| i.contains_borrow) {
                        return Err(ComponentError::validation(
                            "stream payload type cannot transitively contain a borrow handle",
                        ));
                    }
                    (DefinedTypeKind::Stream(pinfo), StaticValInfo::SCALAR)
                }
                RawDefinedType::ErrorContext => {
                    (DefinedTypeKind::ErrorContext, StaticValInfo::SCALAR)
                }
            };
            Ok(TypeEntryKind::Defined { kind, info })
        }
        RawComponentType::Func(func) => {
            let mut seen = HashSet::new();
            let mut params_contain_ptr = false;
            let mut params_flat_len = 0usize;
            for (name, vt) in &func.params {
                if !seen.insert(name.as_str()) {
                    return Err(ComponentError::validation(format!(
                        "duplicate function parameter '{name}'"
                    )));
                }
                let pi = scope.valtype_info(*vt)?;
                params_contain_ptr |= pi.contains_ptr;
                params_flat_len = params_flat_len.saturating_add(pi.flat_len);
            }
            let mut result_info = if let Some(vt) = func.result {
                Some(scope.valtype_info(vt)?)
            } else {
                None
            };
            let mut seen_res = HashSet::new();
            if !func.named_results.is_empty() {
                let mut combined = StaticValInfo::default();
                for (name, vt) in &func.named_results {
                    if !seen_res.insert(name.as_str()) {
                        return Err(ComponentError::validation(format!(
                            "duplicate function named result '{name}'"
                        )));
                    }
                    let ri = scope.valtype_info(*vt)?;
                    combined.contains_ptr |= ri.contains_ptr;
                    combined.contains_borrow |= ri.contains_borrow;
                    combined.flat_len = combined.flat_len.saturating_add(ri.flat_len);
                }
                result_info = Some(combined);
            }
            Ok(TypeEntryKind::Func(StaticFuncInfo {
                is_async: func.is_async,
                params_contain_ptr,
                params_flat_len,
                result: result_info,
            }))
        }
        RawComponentType::Resource { rep, dtor } => {
            if *rep != CoreValType::I32 {
                return Err(ComponentError::validation(
                    "resource representation type must be core i32",
                ));
            }
            if let Some(f) = dtor {
                scope.check_core_index(CoreSort::Func, *f)?;
            }
            Ok(TypeEntryKind::Resource {
                defined_locally: true,
            })
        }
        RawComponentType::Instance(decls) => {
            let mut nested_outer = outer.to_vec();
            nested_outer.push(scope.clone());
            let mut inner = ValidationScope::default();
            let mut exports = BTreeMap::new();
            for decl in decls {
                match decl {
                    InstanceTypeDecl::CoreType(ct) => {
                        validate_core_type(ct)?;
                        inner.core_types.push(extract_core_type_exports(ct));
                    }
                    InstanceTypeDecl::Type(t) => {
                        let k = validate_raw_type(t, &inner, &nested_outer, limits, depth + 1)?;
                        inner.types.push(k);
                    }
                    InstanceTypeDecl::Alias(a) => {
                        validate_alias(a, &mut inner, &nested_outer)?;
                    }
                    InstanceTypeDecl::Export { name, desc } => {
                        if !inner.export_names.insert(name.name.clone()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate export '{}' in instance type",
                                name.name
                            )));
                        }
                        let kind = instance_export_kind_for_desc(&inner, *desc)?;
                        apply_extern_desc(&mut inner, *desc)?;
                        exports.insert(name.name.clone(), kind);
                    }
                }
            }
            Ok(TypeEntryKind::Instance(exports))
        }
        RawComponentType::Component(decls) => {
            let mut nested_outer = outer.to_vec();
            nested_outer.push(scope.clone());
            let mut inner = ValidationScope::default();
            for decl in decls {
                match decl {
                    ComponentTypeDecl::CoreType(ct) => {
                        validate_core_type(ct)?;
                        inner.core_types.push(extract_core_type_exports(ct));
                    }
                    ComponentTypeDecl::Type(t) => {
                        let k = validate_raw_type(t, &inner, &nested_outer, limits, depth + 1)?;
                        inner.types.push(k);
                    }
                    ComponentTypeDecl::Alias(a) => {
                        validate_alias(a, &mut inner, &nested_outer)?;
                    }
                    ComponentTypeDecl::Import { name, desc } => {
                        if !inner.import_names.insert(name.name.clone()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate import '{}' in component type",
                                name.name
                            )));
                        }
                        apply_extern_desc(&mut inner, *desc)?;
                    }
                    ComponentTypeDecl::Export { name, desc } => {
                        if !inner.export_names.insert(name.name.clone()) {
                            return Err(ComponentError::validation(format!(
                                "duplicate export '{}' in component type",
                                name.name
                            )));
                        }
                        apply_extern_desc(&mut inner, *desc)?;
                    }
                }
            }
            Ok(TypeEntryKind::Component)
        }
    }
}

fn extract_core_module_exports(decoded: &DecodedModule) -> CoreExportsSummary {
    let mut mem_index_types = Vec::new();
    let mut func_type_indices = Vec::new();
    for imp in &decoded.imports {
        match &imp.kind {
            ImportKind::Memory(m) => mem_index_types.push(m.index_type),
            ImportKind::Func(tidx) => func_type_indices.push(*tidx),
            _ => {}
        }
    }
    for m in &decoded.memories {
        mem_index_types.push(m.index_type);
    }
    for &tidx in &decoded.functions {
        func_type_indices.push(tidx);
    }
    let mut summary = CoreExportsSummary::default();
    for exp in &decoded.exports {
        match exp.kind {
            ExternalKind::Memory => {
                if let Some(&index_type) = mem_index_types.get(exp.index as usize) {
                    summary.memories.insert(exp.name.clone(), index_type);
                }
            }
            ExternalKind::Func => {
                if let Some(&tidx) = func_type_indices.get(exp.index as usize)
                    && let Some(ft) = decoded.types.get(tidx.0 as usize)
                {
                    summary.funcs.insert(exp.name.clone(), ft.clone());
                }
            }
            _ => {}
        }
    }
    summary
}

fn extract_core_type_exports(ct: &CoreType) -> Option<CoreExportsSummary> {
    match ct {
        CoreType::Func(_) => None,
        CoreType::Module(decls) => {
            let mut summary = CoreExportsSummary::default();
            let mut local_funcs: Vec<Option<CoreFuncType>> = Vec::new();
            for decl in decls {
                match decl {
                    CoreModuleDecl::Type(CoreType::Func(ft)) => {
                        local_funcs.push(Some(ft.clone()));
                    }
                    CoreModuleDecl::Type(_)
                    | CoreModuleDecl::OuterAlias {
                        sort: CoreSort::Type,
                        ..
                    } => {
                        local_funcs.push(None);
                    }
                    CoreModuleDecl::Export {
                        name,
                        desc: CoreExternDesc::Memory(mem_ty),
                    } => {
                        summary.memories.insert(name.clone(), mem_ty.index_type);
                    }
                    CoreModuleDecl::Export {
                        name,
                        desc: CoreExternDesc::Func(tidx),
                    } => {
                        if let Some(Some(ft)) = local_funcs.get(*tidx as usize) {
                            summary.funcs.insert(name.clone(), ft.clone());
                        }
                    }
                    _ => {}
                }
            }
            Some(summary)
        }
    }
}

fn validate_canon_memory_index_type(
    scope: &ValidationScope,
    memory: Option<u32>,
) -> ComponentResult<()> {
    if let Some(mem_idx) = memory
        && scope.core_memories.get(mem_idx as usize).copied().flatten() == Some(IndexType::I64)
    {
        return Err(ComponentError::validation(format!(
            "canonical memory index {mem_idx} uses memory64 (i64); Canonical ABI requires 32-bit linear memory"
        )));
    }
    Ok(())
}

fn instance_export_kind_for_desc(
    scope: &ValidationScope,
    desc: ExternDesc,
) -> ComponentResult<InstanceExportKind> {
    validate_extern_desc_ref(scope, desc)?;
    Ok(match desc {
        ExternDesc::CoreModule(_) => InstanceExportKind::CoreModule,
        ExternDesc::Func(idx) => {
            let info = match &scope.types[idx as usize] {
                TypeEntryKind::Func(fi) => Some(fi.clone()),
                _ => None,
            };
            InstanceExportKind::Func(info)
        }
        ExternDesc::Value(_) => InstanceExportKind::Value,
        ExternDesc::Component(_) => InstanceExportKind::Component,
        ExternDesc::Type(TypeBound::SubResource) => {
            InstanceExportKind::Type(TypeEntryKind::Resource {
                defined_locally: false,
            })
        }
        ExternDesc::Type(TypeBound::Eq(idx)) => {
            InstanceExportKind::Type(scope.types[idx as usize].clone())
        }
        ExternDesc::Instance(idx) => match &scope.types[idx as usize] {
            TypeEntryKind::Instance(map) => InstanceExportKind::Instance(map.clone()),
            _ => InstanceExportKind::Instance(BTreeMap::new()),
        },
    })
}
