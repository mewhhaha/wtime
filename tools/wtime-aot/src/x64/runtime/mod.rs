//! Shared runtime helpers, `wt_import{k}` trampolines, `wt_initialize`, and the
//! Library Protocol v1 (wtime-aot Guest ABI 8) C ABI wrappers.

mod bindings;
mod exports;
mod helpers;
mod lifecycle;
mod memory_table;

pub(crate) use bindings::collect_pure_worker_targets;
pub use helpers::{
    emit_helper_host_call, emit_helper_initialize, emit_helper_read_global, emit_import_trampoline,
    emit_trunc_helper,
};
pub(crate) use lifecycle::{emit_x64_flush_pgo_profile, emit_x64_init_pgo_buffer};
pub use memory_table::{
    emit_helper_grow_core, emit_helper_mem_copy, emit_helper_mem_fill, emit_helper_mem_grow,
};

use wtime_types::ValType;

use bindings::{emit_export_call_pure_worker, emit_export_host_binding};
use exports::{
    emit_export_active_fixed, emit_export_active_get_global, emit_export_active_mem_data,
    emit_export_call_export, emit_export_call_fixed, emit_export_get_global, emit_export_mem_data,
    emit_export_mem_grow, emit_export_set_global,
};
use helpers::{emit_helper_atomic_notify, emit_helper_atomic_wait};
use lifecycle::{
    emit_export_abi_version, emit_export_drop, emit_export_import_count, emit_export_import_name,
    emit_export_new, emit_export_trap_message,
};
use memory_table::{
    emit_helper_extra_mem_copy, emit_helper_extra_mem_fill, emit_helper_extra_mem_grow,
    emit_helper_mem_init, emit_helper_table_copy, emit_helper_table_fill, emit_helper_table_grow,
    emit_helper_table_init,
};

use super::asm::{Asm, Gp, Mem};
use super::ir::TruncOp;
use super::lower::TargetIsa;
use super::module::X64Module;
use super::{
    CtxLayout, HELPER_ATOMIC_NOTIFY, HELPER_ATOMIC_WAIT, HELPER_EXTRA_MEM_COPY,
    HELPER_EXTRA_MEM_FILL, HELPER_EXTRA_MEM_GROW, HELPER_GC_ARRAY_COPY, HELPER_GC_ARRAY_FILL,
    HELPER_GC_ARRAY_FILL_RAW, HELPER_GC_ARRAY_INIT_DATA, HELPER_GC_ARRAY_INIT_ELEM,
    HELPER_GC_COLLECT, HELPER_GROW_CORE, HELPER_HOST_CALL, HELPER_INITIALIZE, HELPER_MEM_COPY,
    HELPER_MEM_FILL, HELPER_MEM_GROW, HELPER_MEM_INIT, HELPER_READ_GLOBAL, HELPER_TABLE_COPY,
    HELPER_TABLE_FILL, HELPER_TABLE_GROW, HELPER_TABLE_INIT, HELPER_TRUNC_BASE, RodataConsts,
    gc_rt,
};

pub(super) const SYS_WRITE: u32 = 1;
pub(super) const SYS_CLOSE: u32 = 3;
pub(super) const SYS_MMAP: u32 = 9;
pub(super) const SYS_MPROTECT: u32 = 10;
pub(super) const SYS_MUNMAP: u32 = 11;
pub(super) const SYS_RT_SIGACTION: u32 = 13;
pub(super) const SYS_RT_SIGRETURN: u32 = 15;
pub(super) const SYS_MADVISE: u32 = 28;
pub(super) const SYS_GETPID: u32 = 39;
pub(super) const SYS_GETTID: u32 = 186;
pub(super) const SYS_TGKILL: u32 = 234;
pub(super) const SYS_OPENAT: u32 = 257;
pub(super) const SIGSEGV: u32 = 11;
/// `SA_SIGINFO (0x4) | SA_RESTORER (0x0400_0000) | SA_ONSTACK (0x0800_0000) | SA_NODEFER (0x4000_0000)`.
pub(super) const SA_FLAGS_CDYLIB: u64 = 0x4c00_0004;
pub(super) const AT_FDCWD_I32: i32 = -100;
pub(super) const O_WRONLY_CREAT_TRUNC: u32 = 0x241;

pub(super) const PROT_NONE: u32 = 0;
pub(super) const PROT_RW: u32 = 3; // PROT_READ | PROT_WRITE
pub(super) const MAP_PRIVATE_ANON: u32 = 0x22;
pub(super) const MAP_PRIVATE_ANON_NORESERVE: u32 = 0x4022;
pub(super) const MADV_NOHUGEPAGE: u32 = 15;

/// Canonical trap messages for codes `1..=22` (matching `cgen.rs` verbatim + x64 code `22`).
pub const TRAP_MESSAGES: [&str; 22] = [
    "Trap: unreachable",
    "Trap: out of bounds",
    "Trap: table out of bounds",
    "Trap: indirect call type mismatch",
    "Trap: integer divide by zero",
    "Trap: integer overflow",
    "Trap: invalid integer conversion",
    "ResourceLimit: call depth exhausted",
    "ResourceLimit: memory too large",
    "ResourceLimit: memory allocation overflow",
    "ResourceLimit: memory limit",
    "ResourceLimit: memory allocation failed",
    "module does not export _start",
    "Host: function value count mismatch",
    "'_start' is not a function",
    "Host: argument type mismatch",
    "host import result does not fit its declared type",
    "callback produced results when it shouldn't",
    "Host: host failure",
    "program exit",
    "Host: generator raised StopIteration",
    "Unsupported CPU ISA",
];

/// Exact ordered list of exported Library Protocol v1 (wtime-aot Guest ABI 8) symbols,
/// including additive zero-copy RO/RW host view bindings
/// and thread-safe pure table-0 parallel worker dispatch (`call_pure_worker`).
pub const EXPORT_NAMES: [&str; 23] = [
    "wtime_aot_abi_version",
    "wtime_aot_trap_message",
    "wtime_aot_import_count",
    "wtime_aot_import_name",
    "wtime_aot_new",
    "wtime_aot_drop",
    "wtime_aot_call_export",
    "wtime_aot_call_allocate",
    "wtime_aot_call_reset",
    "wtime_aot_call_finish_invocation",
    "wtime_aot_mem_data",
    "wtime_aot_mem_grow",
    "wtime_aot_get_global",
    "wtime_aot_set_global",
    "wtime_aot_active_mem_data",
    "wtime_aot_active_allocate",
    "wtime_aot_active_reset",
    "wtime_aot_active_get_global",
    "wtime_aot_bind_ro_memory",
    "wtime_aot_unbind_ro_memory",
    "wtime_aot_call_pure_worker",
    "wtime_aot_bind_rw_memory",
    "wtime_aot_unbind_rw_memory",
];

/// Fault-injection hooks for CPUID verification in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub enum CpuidSource {
    Real,
    #[cfg(test)]
    Mock {
        max_leaf: u32,
        ecx1: u32,
        ext_max: u32,
        ext_ecx: u32,
        ebx7: u32,
        ecx7: u32,
        xcr0: u32,
    },
}

/// Fault-injection hooks for CET `RDSSPQ` verification in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub enum RdsspSource {
    Real,
    #[cfg(test)]
    Mock {
        ssp: u64,
    },
}

/// Fault-injection hooks for per-site `mprotect` failure verification in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub enum SyscallFault {
    None,
    #[cfg(test)]
    FailMprotectAt(MprotectSite),
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MprotectSite {
    GuestStack,
    InitialMemory,
    GrowMemory,
}

#[derive(Clone, Copy, Debug)]
pub struct RuntimeTestHooks {
    pub cpuid: CpuidSource,
    pub rdssp: RdsspSource,
    #[allow(dead_code)]
    pub syscall_fault: SyscallFault,
}

impl Default for RuntimeTestHooks {
    fn default() -> Self {
        Self {
            cpuid: CpuidSource::Real,
            rdssp: RdsspSource::Real,
            syscall_fault: SyscallFault::None,
        }
    }
}

/// Shared `.rodata` descriptor table offsets used by runtime helpers and C exports.
#[derive(Default)]
pub struct RuntimeTables {
    pub trap_table_off: u32,
    pub imp_table_off: u32,
    pub imp_count: u32,
    pub call_export_table_off: u32,
    pub call_export_count: u32,
    pub get_global_table_off: u32,
    pub get_global_count: u32,
    pub set_global_table_off: u32,
    pub set_global_count: u32,
    /// Active data segments `(mem_idx, mem_off, rodata_off, len)` in declaration order.
    pub data_segs: Vec<(u32, u64, u32, u32)>,
    /// V128 non-zero global initializers `(global_index, rodata_off)`.
    pub v128_global_inits: Vec<(usize, u32)>,
    /// `.rodata` descriptor table of `data_seg_count` × 8B `(i32 rel_off, u32 byte_len)` for `memory.init`.
    pub passive_data_table_off: u32,
    /// `.rodata` descriptor table of `elem_segs.len()` × 8B `(i32 rel_off, u32 elem_len)` for `table.init`.
    pub elem_seg_table_off: u32,
    /// Active element initializers targeting dynamic tables `(table_idx, dst_off, rodata_off, elem_len)`.
    pub active_dyn_elem_inits: Vec<(u32, u64, u32, u32)>,
    /// `.rodata` offset of `u32 func_canon_sig[n_total]` for dynamic `call_indirect`.
    pub func_sig_ro_off: u32,
    /// `.rodata` offset of `i32 func_addr_rel[n_total]` for dynamic `call_indirect`.
    pub func_addr_ro_off: u32,
}

/// Scalar/ref marshalling kind for `wtime_aot_call_export` `.rodata` descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ExportValKind {
    Void = 0,
    I32 = 1,
    I64OrRef = 2,
    F32 = 3,
    F64 = 4,
}

pub fn export_val_kind(tys: &[ValType]) -> Option<ExportValKind> {
    match tys {
        [] => Some(ExportValKind::Void),
        [ValType::I32] => Some(ExportValKind::I32),
        [ValType::I64] | [ValType::Ref(_)] => Some(ExportValKind::I64OrRef),
        [ValType::F32] => Some(ExportValKind::F32),
        [ValType::F64] => Some(ExportValKind::F64),
        _ => None,
    }
}

pub fn global_kind_code(vt: ValType) -> Option<u8> {
    match vt {
        ValType::I32 => Some(0),
        ValType::I64 => Some(1),
        ValType::F32 => Some(2),
        ValType::F64 => Some(3),
        ValType::Ref(_) => Some(4),
        ValType::V128 => None,
    }
}

pub(super) fn emit_pinned_load(asm: &mut Asm, module: &X64Module, layout: &CtxLayout) {
    if let Some(g) = layout.pinned_global {
        let is64 = module.globals[g as usize].0 == ValType::I64;
        let off = layout.global_offs[g as usize];
        asm.mov_rm(is64, Gp::R12, Mem::base_disp(Gp::R15, off));
    }
    if let Some(g2) = layout.pinned_global_2 {
        let is64 = module.globals[g2 as usize].0 == ValType::I64;
        let off = layout.global_offs[g2 as usize];
        asm.mov_rm(is64, Gp::R13, Mem::base_disp(Gp::R15, off));
    }
}

pub(super) fn emit_pinned_store(asm: &mut Asm, module: &X64Module, layout: &CtxLayout) {
    if let Some(g) = layout.pinned_global {
        let is64 = module.globals[g as usize].0 == ValType::I64;
        let off = layout.global_offs[g as usize];
        asm.mov_mr(is64, Mem::base_disp(Gp::R15, off), Gp::R12);
    }
    if let Some(g2) = layout.pinned_global_2 {
        let is64 = module.globals[g2 as usize].0 == ValType::I64;
        let off = layout.global_offs[g2 as usize];
        asm.mov_mr(is64, Mem::base_disp(Gp::R15, off), Gp::R13);
    }
}

pub(super) fn emit_rdsspq(asm: &mut Asm, dst: Gp, source: RdsspSource) {
    match source {
        RdsspSource::Real => {
            asm.xor_rr(false, dst, dst);
            asm.rdsspq(dst);
        }
        #[cfg(test)]
        RdsspSource::Mock { ssp } => {
            asm.mov_ri64(dst, ssp);
        }
    }
}

pub(super) fn emit_mprotect_syscall(
    asm: &mut Asm,
    hooks: RuntimeTestHooks,
    #[allow(unused)] site: MprotectSiteMarker,
) {
    #[cfg(test)]
    if let SyscallFault::FailMprotectAt(target) = hooks.syscall_fault
        && target == site.0
    {
        asm.mov_ri64(Gp::Rax, (-12i64) as u64); // -ENOMEM
        return;
    }
    let _ = hooks;
    asm.mov_ri32(Gp::Rax, SYS_MPROTECT);
    asm.syscall();
}

#[derive(Clone, Copy)]
pub(super) struct MprotectSiteMarker(#[cfg(test)] MprotectSite, #[cfg(not(test))] ());

impl MprotectSiteMarker {
    pub(super) fn guest_stack() -> Self {
        #[cfg(test)]
        {
            Self(MprotectSite::GuestStack)
        }
        #[cfg(not(test))]
        {
            Self(())
        }
    }
    pub(super) fn initial_memory() -> Self {
        #[cfg(test)]
        {
            Self(MprotectSite::InitialMemory)
        }
        #[cfg(not(test))]
        {
            Self(())
        }
    }
    pub(super) fn grow_memory() -> Self {
        #[cfg(test)]
        {
            Self(MprotectSite::GrowMemory)
        }
        #[cfg(not(test))]
        {
            Self(())
        }
    }
}

/// Emits all exported Library Protocol v1 functions in `EXPORT_NAMES` order.
pub fn emit_all_exports(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    tables: &RuntimeTables,
    isa: TargetIsa,
    hooks: RuntimeTestHooks,
) -> Result<Vec<Asm>, String> {
    Ok(vec![
        emit_export_abi_version()?,
        emit_export_trap_message(tables)?,
        emit_export_import_count(tables)?,
        emit_export_import_name(tables)?,
        emit_export_new(module, layout, ro, isa, hooks)?,
        emit_export_drop(layout)?,
        emit_export_call_export(module, layout, ro, tables, isa, hooks)?,
        emit_export_call_fixed(module, layout, ro, "wtime:allocate", true, isa, hooks)?,
        emit_export_call_fixed(module, layout, ro, "wtime:reset", true, isa, hooks)?,
        emit_export_call_fixed(
            module,
            layout,
            ro,
            "wtime:finish_invocation",
            false,
            isa,
            hooks,
        )?,
        emit_export_mem_data()?,
        emit_export_mem_grow()?,
        emit_export_get_global()?,
        emit_export_set_global(tables)?,
        emit_export_active_mem_data()?,
        emit_export_active_fixed(module, layout, ro, "wtime:allocate", isa)?,
        emit_export_active_fixed(module, layout, ro, "wtime:reset", isa)?,
        emit_export_active_get_global()?,
        emit_export_host_binding(module, layout, false, true)?,
        emit_export_host_binding(module, layout, false, false)?,
        emit_export_call_pure_worker(module, layout, ro, isa)?,
        emit_export_host_binding(module, layout, true, true)?,
        emit_export_host_binding(module, layout, true, false)?,
    ])
}

/// Emits all `NUM_HELPERS` shared runtime helpers in helper-ID order (`0..NUM_HELPERS`).
pub fn emit_all_helpers(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    tables: &RuntimeTables,
    hooks: RuntimeTestHooks,
) -> Result<Vec<Asm>, String> {
    let trunc_ops = [
        TruncOp::I32F32S,
        TruncOp::I32F32U,
        TruncOp::I32F64S,
        TruncOp::I32F64U,
        TruncOp::I64F32S,
        TruncOp::I64F32U,
        TruncOp::I64F64S,
        TruncOp::I64F64U,
        TruncOp::I32F32SatS,
        TruncOp::I32F32SatU,
        TruncOp::I32F64SatS,
        TruncOp::I32F64SatU,
        TruncOp::I64F32SatS,
        TruncOp::I64F32SatU,
        TruncOp::I64F64SatS,
        TruncOp::I64F64SatU,
    ];
    let mut helpers = Vec::with_capacity(super::NUM_HELPERS);
    for (i, &op) in trunc_ops.iter().enumerate() {
        debug_assert_eq!(HELPER_TRUNC_BASE + i as u32, op as u32);
        helpers.push(emit_trunc_helper(op, ro)?);
    }
    let fixed_mem = module.fixed32.is_some();
    let memory64 = module.memory64;
    let spectre = layout.spectre_mitigations;
    debug_assert_eq!(helpers.len(), HELPER_MEM_GROW as usize);
    helpers.push(emit_helper_mem_grow(memory64)?);
    debug_assert_eq!(helpers.len(), HELPER_MEM_COPY as usize);
    helpers.push(emit_helper_mem_copy(fixed_mem, memory64, spectre)?);
    debug_assert_eq!(helpers.len(), HELPER_MEM_FILL as usize);
    helpers.push(emit_helper_mem_fill(fixed_mem, memory64, spectre)?);
    debug_assert_eq!(helpers.len(), HELPER_HOST_CALL as usize);
    helpers.push(emit_helper_host_call(module, layout, ro)?);
    debug_assert_eq!(helpers.len(), HELPER_GROW_CORE as usize);
    helpers.push(emit_helper_grow_core(
        fixed_mem,
        module.memory_page_size_log2,
        hooks,
    )?);
    debug_assert_eq!(helpers.len(), HELPER_INITIALIZE as usize);
    helpers.push(emit_helper_initialize(module, layout, tables)?);
    debug_assert_eq!(helpers.len(), HELPER_READ_GLOBAL as usize);
    helpers.push(emit_helper_read_global(tables)?);
    debug_assert_eq!(helpers.len(), super::HELPER_GOOSE_FMT_FLOAT as usize);
    let need_goose_float = module.target == super::module::X64Target::StandaloneExec
        && module.imports.iter().any(|(m, f)| {
            (m == "goose"
                && matches!(
                    f.as_str(),
                    "print_f64" | "print_f32" | "format_f64" | "format_f32"
                ))
                || (m == "env" && f == "gs_f64_digits")
        });
    if need_goose_float {
        helpers.push(super::standalone_rt::emit_helper_goose_fmt_float()?);
    } else {
        let mut stub = Asm::with_capacity(4);
        stub.ret();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), HELPER_EXTRA_MEM_GROW as usize);
    if !module.extra_memories.is_empty() {
        helpers.push(emit_helper_extra_mem_grow()?);
        debug_assert_eq!(helpers.len(), HELPER_EXTRA_MEM_COPY as usize);
        helpers.push(emit_helper_extra_mem_copy(spectre)?);
        debug_assert_eq!(helpers.len(), HELPER_EXTRA_MEM_FILL as usize);
        helpers.push(emit_helper_extra_mem_fill(spectre)?);
    } else {
        for _ in 0..3 {
            let mut stub = Asm::with_capacity(4);
            stub.ret();
            helpers.push(stub);
        }
    }
    debug_assert_eq!(helpers.len(), super::HELPER_STANDALONE_FS as usize);
    let need_standalone_fs = module.target == super::module::X64Target::StandaloneExec
        && module.imports.iter().any(|(m, f)| {
            m == "env"
                && matches!(
                    f.as_str(),
                    "gs_os_file_exists"
                        | "gs_os_is_dir"
                        | "gs_os_read_file"
                        | "gs_os_write_file"
                        | "gs_os_append_file"
                        | "gs_os_write_file_atomic"
                        | "gs_os_make_dir"
                        | "gs_os_list_dir"
                        | "gs_os_remove_file"
                        | "gs_os_remove_dir"
                        | "gs_os_rename_file"
                        | "gs_os_realpath"
                )
        });
    if need_standalone_fs {
        helpers.push(super::standalone_rt::emit_helper_standalone_fs()?);
    } else {
        let mut stub = Asm::with_capacity(4);
        stub.ret();
        helpers.push(stub);
    }
    debug_assert_eq!(
        helpers.len(),
        super::HELPER_STANDALONE_RESERVE_COPY as usize
    );
    let need_standalone_reserve = module.target == super::module::X64Target::StandaloneExec
        && module.imports.iter().any(|(m, f)| {
            m == "env"
                && matches!(
                    f.as_str(),
                    "gs_os_arg"
                        | "gs_os_getenv"
                        | "gs_os_read_file"
                        | "gs_os_list_dir"
                        | "gs_os_read_line"
                        | "gs_os_read_stdin"
                        | "gs_os_read_stdin_max"
                )
        });
    if need_standalone_reserve {
        helpers.push(super::standalone_rt::emit_helper_standalone_reserve_copy(
            module,
        )?);
    } else {
        let mut stub = Asm::with_capacity(4);
        stub.ret();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), HELPER_MEM_INIT as usize);
    if let Some(drop_off) = layout.data_dropped_off {
        helpers.push(emit_helper_mem_init(
            tables.passive_data_table_off,
            drop_off,
            spectre,
        )?);
    } else {
        let mut stub = Asm::with_capacity(4);
        stub.ret();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), HELPER_TABLE_INIT as usize);
    if let Some(drop_off) = layout.elem_dropped_off {
        helpers.push(emit_helper_table_init(
            tables.elem_seg_table_off,
            drop_off,
            layout.gc.as_ref(),
            spectre,
        )?);
    } else {
        let mut stub = Asm::with_capacity(4);
        stub.ret();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), HELPER_TABLE_COPY as usize);
    if !layout.dyn_tables.is_empty() {
        helpers.push(emit_helper_table_copy(spectre)?);
        debug_assert_eq!(helpers.len(), HELPER_TABLE_GROW as usize);
        helpers.push(emit_helper_table_grow(spectre)?);
        debug_assert_eq!(helpers.len(), HELPER_TABLE_FILL as usize);
        helpers.push(emit_helper_table_fill(spectre)?);
    } else {
        for _ in 0..3 {
            let mut stub = Asm::with_capacity(4);
            stub.ret();
            helpers.push(stub);
        }
    }
    debug_assert_eq!(helpers.len(), HELPER_GC_COLLECT as usize);
    if let Some(ref gc) = layout.gc {
        helpers.push(gc_rt::emit_helper_gc_collect(module, layout)?);
        debug_assert_eq!(helpers.len(), HELPER_GC_ARRAY_FILL_RAW as usize);
        helpers.push(gc_rt::emit_helper_gc_array_fill_raw()?);
        debug_assert_eq!(helpers.len(), HELPER_GC_ARRAY_FILL as usize);
        helpers.push(gc_rt::emit_helper_gc_array_fill()?);
        debug_assert_eq!(helpers.len(), HELPER_GC_ARRAY_COPY as usize);
        helpers.push(gc_rt::emit_helper_gc_array_copy()?);
        debug_assert_eq!(helpers.len(), HELPER_GC_ARRAY_INIT_DATA as usize);
        if let Some(drop_off) = layout.data_dropped_off {
            helpers.push(gc_rt::emit_helper_gc_array_init_data(
                tables.passive_data_table_off,
                drop_off,
            )?);
        } else {
            let mut stub = Asm::with_capacity(4);
            stub.ret();
            helpers.push(stub);
        }
        debug_assert_eq!(helpers.len(), HELPER_GC_ARRAY_INIT_ELEM as usize);
        if let Some(drop_off) = layout.elem_dropped_off {
            helpers.push(gc_rt::emit_helper_gc_array_init_elem(gc, drop_off)?);
        } else {
            let mut stub = Asm::with_capacity(4);
            stub.ret();
            helpers.push(stub);
        }
    } else {
        for _ in 0..6 {
            let mut stub = Asm::with_capacity(4);
            stub.ret();
            helpers.push(stub);
        }
    }
    debug_assert_eq!(helpers.len(), HELPER_ATOMIC_WAIT as usize);
    if module.uses_threads {
        helpers.push(emit_helper_atomic_wait()?);
        debug_assert_eq!(helpers.len(), HELPER_ATOMIC_NOTIFY as usize);
        helpers.push(emit_helper_atomic_notify()?);
    } else {
        for _ in 0..2 {
            let mut stub = Asm::with_capacity(4);
            stub.ret();
            helpers.push(stub);
        }
    }
    debug_assert_eq!(helpers.len(), super::HELPER_STORE_EXN_ALLOC as usize);
    {
        let mut stub = Asm::with_capacity(4);
        stub.ud2();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), super::HELPER_STORE_FUEL_YIELD as usize);
    {
        let mut stub = Asm::with_capacity(4);
        stub.ud2();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), super::HELPER_STORE_CONT_OP as usize);
    {
        let mut stub = Asm::with_capacity(4);
        stub.ud2();
        helpers.push(stub);
    }
    debug_assert_eq!(helpers.len(), super::NUM_HELPERS);
    Ok(helpers)
}
