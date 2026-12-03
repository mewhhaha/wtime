use crate::x64::module::X64Module;
use wtime_types::{HeapType, ValType};

pub type Res<T> = Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Val(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
#[repr(u8)]
pub enum ValRefKind {
    #[default]
    None = 0,
    /// Value in the Wasm GC `any` hierarchy (`any`/`eq`/`i31`/`struct`/`array`/`none`/concrete struct or array).
    GcRef = 1,
    /// Value in the Wasm `extern` hierarchy (`extern`/`noextern`, may hold `ExternGc` pointing into GC heap).
    ExternRef = 2,
}

impl ValRefKind {
    #[inline]
    pub const fn is_traced(self) -> bool {
        !matches!(self, ValRefKind::None)
    }

    #[inline]
    pub const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (ValRefKind::None, x) | (x, ValRefKind::None) => x,
            (ValRefKind::GcRef, ValRefKind::GcRef) => ValRefKind::GcRef,
            (ValRefKind::ExternRef, ValRefKind::ExternRef) => ValRefKind::ExternRef,
            (ValRefKind::GcRef, ValRefKind::ExternRef)
            | (ValRefKind::ExternRef, ValRefKind::GcRef) => ValRefKind::GcRef,
        }
    }
}

/// Sign/width load mode for Wasm GC struct fields and array elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GcFieldLoadKind {
    Val(Ty),
    I8S,
    I8U,
    I16S,
    I16U,
}

impl GcFieldLoadKind {
    #[inline]
    pub const fn ty(self) -> Ty {
        match self {
            GcFieldLoadKind::Val(t) => t,
            GcFieldLoadKind::I8S
            | GcFieldLoadKind::I8U
            | GcFieldLoadKind::I16S
            | GcFieldLoadKind::I16U => Ty::I32,
        }
    }
}

/// Target heap type for `ref.test`, `ref.cast`, and `br_on_cast`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GcHeapTarget {
    Any,
    Eq,
    I31,
    Struct,
    Array,
    None,
    Func,
    NoFunc,
    Extern,
    NoExtern,
    Exn,
    NoExn,
    Cont,
    NoCont,
    Concrete {
        canon_id: u32,
        is_func: bool,
        exact: bool,
    },
    ConcreteCont {
        canon_id: u32,
        exact: bool,
    },
}

impl GcHeapTarget {
    pub fn from_heap(module: &X64Module, ht: HeapType) -> Self {
        match ht {
            HeapType::Any => GcHeapTarget::Any,
            HeapType::Eq => GcHeapTarget::Eq,
            HeapType::I31 => GcHeapTarget::I31,
            HeapType::Struct => GcHeapTarget::Struct,
            HeapType::Array => GcHeapTarget::Array,
            HeapType::None => GcHeapTarget::None,
            HeapType::Func => GcHeapTarget::Func,
            HeapType::NoFunc => GcHeapTarget::NoFunc,
            HeapType::Extern => GcHeapTarget::Extern,
            HeapType::NoExtern => GcHeapTarget::NoExtern,
            HeapType::Exn => GcHeapTarget::Exn,
            HeapType::NoExn => GcHeapTarget::NoExn,
            HeapType::Cont => GcHeapTarget::Cont,
            HeapType::NoCont => GcHeapTarget::NoCont,
            HeapType::Defined(ti) => {
                let canon_id = module.type_canon[ti.0 as usize];
                match module.type_kinds[ti.0 as usize] {
                    3 => GcHeapTarget::ConcreteCont {
                        canon_id,
                        exact: false,
                    },
                    k => GcHeapTarget::Concrete {
                        canon_id,
                        is_func: k == 0,
                        exact: false,
                    },
                }
            }
            HeapType::ExactDefined(ti) => {
                let canon_id = module.type_canon[ti.0 as usize];
                match module.type_kinds[ti.0 as usize] {
                    3 => GcHeapTarget::ConcreteCont {
                        canon_id,
                        exact: true,
                    },
                    k => GcHeapTarget::Concrete {
                        canon_id,
                        is_func: k == 0,
                        exact: true,
                    },
                }
            }
        }
    }

    #[inline]
    pub const fn ref_kind(self) -> ValRefKind {
        match self {
            GcHeapTarget::Any
            | GcHeapTarget::Eq
            | GcHeapTarget::I31
            | GcHeapTarget::Struct
            | GcHeapTarget::Array
            | GcHeapTarget::None
            | GcHeapTarget::Concrete { is_func: false, .. } => ValRefKind::GcRef,
            GcHeapTarget::Extern | GcHeapTarget::NoExtern => ValRefKind::ExternRef,
            GcHeapTarget::Func
            | GcHeapTarget::NoFunc
            | GcHeapTarget::Exn
            | GcHeapTarget::NoExn
            | GcHeapTarget::Cont
            | GcHeapTarget::NoCont
            | GcHeapTarget::Concrete { is_func: true, .. }
            | GcHeapTarget::ConcreteCont { .. } => ValRefKind::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    I32,
    I64,
    F32,
    F64,
    V128,
}

impl Ty {
    pub fn from_val(v: ValType) -> Self {
        match v {
            ValType::I32 => Ty::I32,
            ValType::I64 | ValType::Ref(_) => Ty::I64,
            ValType::F32 => Ty::F32,
            ValType::F64 => Ty::F64,
            ValType::V128 => Ty::V128,
        }
    }

    #[inline]
    pub fn is_fp(self) -> bool {
        matches!(self, Ty::F32 | Ty::F64 | Ty::V128)
    }

    #[inline]
    pub fn is_gp(self) -> bool {
        matches!(self, Ty::I32 | Ty::I64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntBinOp {
    Add,
    Sub,
    Mul,
    DivS,
    DivU,
    /// Unsigned division whose divisor is statically proven non-zero (traps-free; omits `div0` check).
    DivUNz,
    RemS,
    RemU,
    /// Unsigned remainder whose divisor is statically proven non-zero (traps-free; omits `div0` check).
    RemUNz,
    And,
    Or,
    Xor,
    Shl,
    ShrS,
    ShrU,
    Rotl,
    Rotr,
    /// High 64 bits of signed 64×64 -> 128-bit multiply (`i64.mul_wide_s` upper limb, `I64` only).
    MulHiS,
    /// High 64 bits of unsigned 64×64 -> 128-bit multiply (`i64.mul_wide_u` upper limb, `I64` only).
    MulHiU,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq,
    Ne,
    LtS,
    LtU,
    GtS,
    GtU,
    LeS,
    LeU,
    GeS,
    GeU,
}

impl CmpOp {
    pub fn swap(self) -> Self {
        match self {
            CmpOp::Eq => CmpOp::Eq,
            CmpOp::Ne => CmpOp::Ne,
            CmpOp::LtS => CmpOp::GtS,
            CmpOp::LtU => CmpOp::GtU,
            CmpOp::GtS => CmpOp::LtS,
            CmpOp::GtU => CmpOp::LtU,
            CmpOp::LeS => CmpOp::GeS,
            CmpOp::LeU => CmpOp::GeU,
            CmpOp::GeS => CmpOp::LeS,
            CmpOp::GeU => CmpOp::LeU,
        }
    }

    pub fn invert_int(self) -> Self {
        match self {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::LtS => CmpOp::GeS,
            CmpOp::LtU => CmpOp::GeU,
            CmpOp::GtS => CmpOp::LeS,
            CmpOp::GtU => CmpOp::LeU,
            CmpOp::LeS => CmpOp::GtS,
            CmpOp::LeU => CmpOp::GtU,
            CmpOp::GeS => CmpOp::LtS,
            CmpOp::GeU => CmpOp::LtU,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatUnOp {
    Abs,
    Neg,
    Ceil,
    Floor,
    Trunc,
    Nearest,
    Sqrt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    Copysign,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TruncOp {
    I32F32S = 0,
    I32F32U = 1,
    I32F64S = 2,
    I32F64U = 3,
    I64F32S = 4,
    I64F32U = 5,
    I64F64S = 6,
    I64F64U = 7,
    I32F32SatS = 8,
    I32F32SatU = 9,
    I32F64SatS = 10,
    I32F64SatU = 11,
    I64F32SatS = 12,
    I64F32SatU = 13,
    I64F64SatS = 14,
    I64F64SatU = 15,
}

impl TruncOp {
    pub fn result_ty(self) -> Ty {
        match self {
            TruncOp::I32F32S
            | TruncOp::I32F32U
            | TruncOp::I32F64S
            | TruncOp::I32F64U
            | TruncOp::I32F32SatS
            | TruncOp::I32F32SatU
            | TruncOp::I32F64SatS
            | TruncOp::I32F64SatU => Ty::I32,
            _ => Ty::I64,
        }
    }

    pub fn can_trap(self) -> bool {
        (self as u8) < 8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoadKind {
    I32,
    I64,
    F32,
    F64,
    I32Load8S,
    I32Load8U,
    I32Load16S,
    I32Load16U,
    I64Load8S,
    I64Load8U,
    I64Load16S,
    I64Load16U,
    I64Load32S,
    I64Load32U,
    V128,
    V128Load8x8S,
    V128Load8x8U,
    V128Load16x4S,
    V128Load16x4U,
    V128Load32x2S,
    V128Load32x2U,
    V128Load8Splat,
    V128Load16Splat,
    V128Load32Splat,
    V128Load64Splat,
    V128Load32Zero,
    V128Load64Zero,
}

impl LoadKind {
    pub fn bytes(self) -> u64 {
        match self {
            LoadKind::I32Load8S
            | LoadKind::I32Load8U
            | LoadKind::I64Load8S
            | LoadKind::I64Load8U
            | LoadKind::V128Load8Splat => 1,
            LoadKind::I32Load16S
            | LoadKind::I32Load16U
            | LoadKind::I64Load16S
            | LoadKind::I64Load16U
            | LoadKind::V128Load16Splat => 2,
            LoadKind::I32
            | LoadKind::F32
            | LoadKind::I64Load32S
            | LoadKind::I64Load32U
            | LoadKind::V128Load32Splat
            | LoadKind::V128Load32Zero => 4,
            LoadKind::I64
            | LoadKind::F64
            | LoadKind::V128Load8x8S
            | LoadKind::V128Load8x8U
            | LoadKind::V128Load16x4S
            | LoadKind::V128Load16x4U
            | LoadKind::V128Load32x2S
            | LoadKind::V128Load32x2U
            | LoadKind::V128Load64Splat
            | LoadKind::V128Load64Zero => 8,
            LoadKind::V128 => 16,
        }
    }

    pub fn ty(self) -> Ty {
        match self {
            LoadKind::I32
            | LoadKind::I32Load8S
            | LoadKind::I32Load8U
            | LoadKind::I32Load16S
            | LoadKind::I32Load16U => Ty::I32,
            LoadKind::I64
            | LoadKind::I64Load8S
            | LoadKind::I64Load8U
            | LoadKind::I64Load16S
            | LoadKind::I64Load16U
            | LoadKind::I64Load32S
            | LoadKind::I64Load32U => Ty::I64,
            LoadKind::F32 => Ty::F32,
            LoadKind::F64 => Ty::F64,
            LoadKind::V128
            | LoadKind::V128Load8x8S
            | LoadKind::V128Load8x8U
            | LoadKind::V128Load16x4S
            | LoadKind::V128Load16x4U
            | LoadKind::V128Load32x2S
            | LoadKind::V128Load32x2U
            | LoadKind::V128Load8Splat
            | LoadKind::V128Load16Splat
            | LoadKind::V128Load32Splat
            | LoadKind::V128Load64Splat
            | LoadKind::V128Load32Zero
            | LoadKind::V128Load64Zero => Ty::V128,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SimdSplatKind {
    I8x16,
    I16x8,
    I32x4,
    I64x2,
    F32x4,
    F64x2,
}

impl SimdSplatKind {
    pub fn scalar_ty(self) -> Ty {
        match self {
            SimdSplatKind::I8x16 | SimdSplatKind::I16x8 | SimdSplatKind::I32x4 => Ty::I32,
            SimdSplatKind::I64x2 => Ty::I64,
            SimdSplatKind::F32x4 => Ty::F32,
            SimdSplatKind::F64x2 => Ty::F64,
        }
    }
}

/// Internal fused unary SIMD op: zero-extend low 4 `u8` lanes to `i32x4` (`pmovzxbd`/`vpmovzxbd`).
pub const V128_UN_I32X4_EXTEND_LOW_I8X16_U: u16 = 0xfe01;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SimdLaneKind {
    I8x16S,
    I8x16U,
    I16x8S,
    I16x8U,
    I32x4,
    I64x2,
    F32x4,
    F64x2,
}

impl SimdLaneKind {
    pub fn scalar_ty(self) -> Ty {
        match self {
            SimdLaneKind::I8x16S
            | SimdLaneKind::I8x16U
            | SimdLaneKind::I16x8S
            | SimdLaneKind::I16x8U
            | SimdLaneKind::I32x4 => Ty::I32,
            SimdLaneKind::I64x2 => Ty::I64,
            SimdLaneKind::F32x4 => Ty::F32,
            SimdLaneKind::F64x2 => Ty::F64,
        }
    }

    pub fn num_lanes(self) -> u8 {
        match self {
            SimdLaneKind::I8x16S | SimdLaneKind::I8x16U => 16,
            SimdLaneKind::I16x8S | SimdLaneKind::I16x8U => 8,
            SimdLaneKind::I32x4 | SimdLaneKind::F32x4 => 4,
            SimdLaneKind::I64x2 | SimdLaneKind::F64x2 => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VecElemKind {
    I32Add,
    I32Sub,
    I32Mul,
    I32And,
    I32Or,
    I32Xor,
    I64Add,
    I64Sub,
    I64And,
    I64Or,
    I64Xor,
    F32Add,
    F32Sub,
    F32Mul,
    F32Div,
    F64Add,
    F64Sub,
    F64Mul,
    F64Div,
}

impl VecElemKind {
    #[inline]
    pub const fn elem_bytes(self) -> u64 {
        match self {
            VecElemKind::I32Add
            | VecElemKind::I32Sub
            | VecElemKind::I32Mul
            | VecElemKind::I32And
            | VecElemKind::I32Or
            | VecElemKind::I32Xor
            | VecElemKind::F32Add
            | VecElemKind::F32Sub
            | VecElemKind::F32Mul
            | VecElemKind::F32Div => 4,
            VecElemKind::I64Add
            | VecElemKind::I64Sub
            | VecElemKind::I64And
            | VecElemKind::I64Or
            | VecElemKind::I64Xor
            | VecElemKind::F64Add
            | VecElemKind::F64Sub
            | VecElemKind::F64Mul
            | VecElemKind::F64Div => 8,
        }
    }

    #[inline]
    pub const fn elem_shift(self) -> u8 {
        if self.elem_bytes() == 4 { 2 } else { 3 }
    }

    #[inline]
    pub const fn elem_ty(self) -> Ty {
        match self {
            VecElemKind::I32Add
            | VecElemKind::I32Sub
            | VecElemKind::I32Mul
            | VecElemKind::I32And
            | VecElemKind::I32Or
            | VecElemKind::I32Xor => Ty::I32,
            VecElemKind::I64Add
            | VecElemKind::I64Sub
            | VecElemKind::I64And
            | VecElemKind::I64Or
            | VecElemKind::I64Xor => Ty::I64,
            VecElemKind::F32Add
            | VecElemKind::F32Sub
            | VecElemKind::F32Mul
            | VecElemKind::F32Div => Ty::F32,
            VecElemKind::F64Add
            | VecElemKind::F64Sub
            | VecElemKind::F64Mul
            | VecElemKind::F64Div => Ty::F64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VecReduceKind {
    I32Sum,
    I32Xor,
    I64Sum,
    I64Xor,
    I32Dot,
    U32ZextSum,
    U32XorZextSum,
}

impl VecReduceKind {
    #[inline]
    pub const fn elem_bytes(self) -> u64 {
        match self {
            VecReduceKind::I32Sum
            | VecReduceKind::I32Xor
            | VecReduceKind::I32Dot
            | VecReduceKind::U32ZextSum
            | VecReduceKind::U32XorZextSum => 4,
            VecReduceKind::I64Sum | VecReduceKind::I64Xor => 8,
        }
    }

    #[inline]
    pub const fn elem_shift(self) -> u8 {
        if self.elem_bytes() == 4 { 2 } else { 3 }
    }

    #[inline]
    pub const fn result_ty(self) -> Ty {
        match self {
            VecReduceKind::I32Sum | VecReduceKind::I32Xor | VecReduceKind::I32Dot => Ty::I32,
            VecReduceKind::I64Sum
            | VecReduceKind::I64Xor
            | VecReduceKind::U32ZextSum
            | VecReduceKind::U32XorZextSum => Ty::I64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreKind {
    I32,
    I64,
    F32,
    F64,
    I8,
    I16,
    V128,
}

impl StoreKind {
    pub fn bytes(self) -> u64 {
        match self {
            StoreKind::I8 => 1,
            StoreKind::I16 => 2,
            StoreKind::I32 | StoreKind::F32 => 4,
            StoreKind::I64 | StoreKind::F64 => 8,
            StoreKind::V128 => 16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValRange {
    pub start: u32,
    pub len: u32,
}

impl ValRange {
    pub const EMPTY: Self = Self { start: 0, len: 0 };
}
