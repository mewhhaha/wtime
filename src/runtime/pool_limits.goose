namespace wrt;

import types.types;
import decode.module;

// Admission policy for a pooled native Engine. These caps apply to the
// module declarations, independently of the Store's live allocation budget.
// Only -1 means that a declared maximum is optional. Zero is a real cap.
struct PoolModuleLimits {
    enabled: bool = false,
    max_core_instance_size: u64 = 67108864,
    max_memories_per_module: u32 = 4,
    max_tables_per_module: u32 = 4,
    max_memory_size: i64 = -1,
    table_elements: i64 = -1,
}

fn pool_memory_error(cap: i64, mt: wtype::MemoryType) -> const u8[:] {
    if cap == -1 { return ""; }
    // Compare in pages so a memory64 maximum cannot overflow in bytes.
    if cap < 0 || !mt.limits.has_max || mt.page_size_log2 >= 64 ||
        mt.limits.max > ((cap as u64) >> mt.page_size_log2) {
        return "pool requires a declared memory maximum within max_memory_size";
    }
    return "";
}

fn check_pool_module(pool: const PoolModuleLimits&, m: const wdec::Module&, context_bytes: u64) -> const u8[:] {
    if !pool.enabled { return ""; }
    if context_bytes > pool.max_core_instance_size { return "pool max_core_instance_size exceeded"; }
    if wdec::mod_total_memories(m) > pool.max_memories_per_module { return "pool max_memories_per_module exceeded"; }
    if pool.max_memory_size != -1 {
        for imp in m.imports {
            if imp.kind == wdec::ImportKindTag.Memory {
                let err = pool_memory_error(pool.max_memory_size,imp.mem_type);
                if err.len != 0 { return err; }
            }
        }
        for mt in m.memories {
            let err = pool_memory_error(pool.max_memory_size,mt);
            if err.len != 0 { return err; }
        }
    }
    if wdec::mod_total_tables(m) > pool.max_tables_per_module { return "pool max_tables_per_module exceeded"; }
    if pool.table_elements != -1 {
        // An imported handle may have a larger extent than its declaration.
        if m.imported_tables != 0 { return "pool table_elements cannot bound an imported table"; }
        for table in m.tables {
            if pool.table_elements < 0 || !table.ty.limits.has_max || table.ty.limits.max > (pool.table_elements as u64) {
                return "pool requires a declared table maximum within table_elements";
            }
        }
    }
    return "";
}
