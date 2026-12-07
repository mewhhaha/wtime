use std::cell::Cell;

use wtime_aot_host::{
    AnyRef, ArrayRef, ArrayRefPre, ArrayType, Collector, Config, Engine, EqRef, Extern, ExternRef,
    FieldType, Func, FuncType, Global, GlobalType, HeapType, I31, Instance, MemoryType, Module,
    Mutability, RefType, Rooted, SharedMemory, StorageType, Store, StoreLimitsBuilder,
    StoreSnapshot, StructRef, StructRefPre, StructType, Table, TableType, Val, ValType, WeakAnyRef,
};

fn engine() -> Engine {
    let mut config = Config::new();
    config.collector(Collector::Copying).wasm_gc(true);
    Engine::new(&config).unwrap()
}

fn module(engine: &Engine, wat: &str) -> Module {
    Module::new(engine, wat::parse_str(wat).unwrap()).unwrap()
}

fn mutable_field(ty: ValType) -> FieldType {
    FieldType::new(Mutability::Var, StorageType::ValType(ty))
}

#[test]
fn gc_budget_covers_old_and_nursery_and_recovers_after_oom() {
    const KIB: u32 = 1024;
    let engine = engine();
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new()
            .memory_size(96 * KIB as usize)
            .build(),
    );
    store.limiter(|limits| limits);
    let bytes = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&store, bytes);
    let older = ArrayRef::new(&mut store, &pre, &Val::I32(17), 40 * KIB).unwrap();
    store.gc(None).unwrap();

    let younger = {
        let mut scope = wtime_aot_host::RootScope::new(&mut store);
        let array = ArrayRef::new(&mut scope, &pre, &Val::I32(29), 30 * KIB).unwrap();
        assert!(ArrayRef::new(&mut scope, &pre, &Val::I32(1), 30 * KIB).is_err());
        array.to_owned_rooted(&mut scope).unwrap()
    };

    // Lowering a running Store's limit can leave more live data than the new budget.
    *store.data_mut() = StoreLimitsBuilder::new()
        .memory_size(64 * KIB as usize)
        .build();
    store.limiter(|limits| limits);
    assert!(store.gc(None).is_err());
    assert_eq!(older.get(&mut store, 40 * KIB - 1).unwrap().i32(), Some(17));
    {
        let mut scope = wtime_aot_host::RootScope::new(&mut store);
        let array = younger.to_rooted(&mut scope);
        assert_eq!(array.get(&mut scope, 30 * KIB - 1).unwrap().i32(), Some(29));
    }
    drop(younger);
    store.gc(None).unwrap();
    let next = ArrayRef::new(&mut store, &pre, &Val::I32(3), 4).unwrap();
    assert_eq!(next.len(&store).unwrap(), 4);
}

#[test]
fn scalar_and_reference_values_are_checked_at_host_boundaries() {
    let engine = engine();
    let mut store = Store::new(&engine, Cell::new(0));
    let bad = Val::I64(123);
    let null = Val::AnyRef(None);

    let table_ty = TableType::new(RefType::ANYREF, 1, Some(4));
    assert!(Table::new(&mut store, table_ty.clone(), bad).is_err());
    let table = Table::new(&mut store, table_ty, null).unwrap();
    assert!(table.set(&mut store, 0, bad).is_err());
    assert!(table.grow(&mut store, 1, bad).is_err());
    assert_eq!(table.size(&store), 1);
    assert!(matches!(table.get(&mut store, 0), Some(Val::AnyRef(None))));

    let global_ty = GlobalType::new(ValType::ANYREF, Mutability::Var);
    assert!(Global::new(&mut store, global_ty.clone(), bad).is_err());
    let global = Global::new(&mut store, global_ty, null).unwrap();
    assert!(global.set(&mut store, bad).is_err());
    assert!(matches!(global.get(&mut store), Val::AnyRef(None)));
    let number = Global::new(
        &mut store,
        GlobalType::new(ValType::I64, Mutability::Var),
        bad,
    )
    .unwrap();
    assert!(number.set(&mut store, null).is_err());

    let struct_ty = StructType::new(&engine, [mutable_field(ValType::ANYREF)]).unwrap();
    let pre = StructRefPre::new(&store, struct_ty);
    assert!(StructRef::new(&mut store, &pre, &[bad]).is_err());
    let object = StructRef::new(&mut store, &pre, &[null]).unwrap();
    assert!(object.set_field(&mut store, 0, bad).is_err());
    assert!(matches!(
        object.field(&mut store, 0).unwrap(),
        Val::AnyRef(None)
    ));

    let array_ty = ArrayType::new(&engine, mutable_field(ValType::ANYREF));
    let pre = ArrayRefPre::new(&store, array_ty);
    assert!(ArrayRef::new(&mut store, &pre, &bad, 0).is_err());
    assert!(ArrayRef::new_fixed(&mut store, &pre, &[bad]).is_err());
    let array = ArrayRef::new(&mut store, &pre, &null, 1).unwrap();
    assert!(array.set(&mut store, 0, bad).is_err());

    let ty = FuncType::new(&engine, [ValType::ANYREF], []);
    let func = Func::new(&mut store, ty, |caller, _, _| {
        caller.data().set(caller.data().get() + 1);
        Ok(())
    });
    assert!(func.call(&mut store, &[bad], &mut []).is_err());
    assert_eq!(store.data().get(), 0);
    func.call(&mut store, &[null], &mut []).unwrap();
    assert_eq!(store.data().get(), 1);
}

#[test]
fn host_reference_values_respect_kind_nullability_and_ownership() {
    let engine = engine();
    let mut store = Store::new(&engine, ());
    let mut other_store = Store::new(&engine, ());
    let node_ty = StructType::new(&engine, [mutable_field(ValType::I32)]).unwrap();
    let node_pre = StructRefPre::new(&store, node_ty.clone());
    let node = StructRef::new(&mut store, &node_pre, &[Val::I32(42)]).unwrap();
    let other_node = StructRef::new(&mut other_store, &node_pre, &[Val::I32(43)]).unwrap();
    let diff_ty = StructType::new(&engine, [mutable_field(ValType::I64)]).unwrap();
    let diff_pre = StructRefPre::new(&store, diff_ty);
    let different = StructRef::new(&mut store, &diff_pre, &[Val::I64(42)]).unwrap();

    let concrete = RefType::new(false, HeapType::ConcreteStruct(node_ty));
    let table = Table::new(&mut store, TableType::new(concrete, 1, None), node.into()).unwrap();
    for invalid in [
        Val::AnyRef(None),
        different.into(),
        other_node.into(),
        Val::ExternRef(None),
    ] {
        assert!(table.set(&mut store, 0, invalid).is_err());
    }

    let foreign_extern = ExternRef::new(&mut other_store, "payload").unwrap();
    assert!(
        Global::new(
            &mut store,
            GlobalType::new(ValType::EXTERNREF, Mutability::Var),
            foreign_extern.into(),
        )
        .is_err()
    );
    let foreign_func = Func::wrap(&mut other_store, || 3_i32);
    assert!(
        Global::new(
            &mut store,
            GlobalType::new(ValType::FUNCREF, Mutability::Var),
            foreign_func.into(),
        )
        .is_err()
    );

    let foreign_engine = Engine::new(&Config::new()).unwrap();
    let foreign_ty = StructType::new(&foreign_engine, [mutable_field(ValType::I32)]).unwrap();
    let ty = GlobalType::new(
        ValType::Ref(RefType::new(true, HeapType::ConcreteStruct(foreign_ty))),
        Mutability::Var,
    );
    assert!(Global::new(&mut store, ty, node.into()).is_err());
}

#[test]
fn typed_function_reference_checks_follow_parameter_and_result_directions() {
    let engine = engine();
    let module = module(
        &engine,
        r#"(module
            (type $node (struct (field i32)))
            (func (export "accept_any") (param anyref))
            (func (export "accept_node") (param (ref $node)))
            (func (export "return_node") (result (ref $node)) (struct.new $node (i32.const 5)))
            (func (export "return_nullable") (result anyref) (ref.null any)))"#,
    );
    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).unwrap();
    let accept = instance.get_func(&mut store, "accept_any").unwrap();
    assert!(accept.typed::<Rooted<StructRef>, ()>(&store).is_ok());
    assert!(
        accept
            .typed::<Option<Rooted<ExternRef>>, ()>(&store)
            .is_err()
    );
    let strict = instance.get_func(&mut store, "accept_node").unwrap();
    assert!(
        strict
            .typed::<Option<Rooted<StructRef>>, ()>(&store)
            .is_err()
    );
    assert!(strict.typed::<Rooted<AnyRef>, ()>(&store).is_err());

    let result = instance.get_func(&mut store, "return_node").unwrap();
    assert!(result.typed::<(), Option<Rooted<EqRef>>>(&store).is_ok());
    assert!(result.typed::<(), Rooted<ExternRef>>(&store).is_err());
    assert!(result.typed::<(), Rooted<ArrayRef>>(&store).is_err());
    let nullable = instance.get_func(&mut store, "return_nullable").unwrap();
    assert!(nullable.typed::<(), Rooted<AnyRef>>(&store).is_err());
}

#[test]
fn v128_roundtrips_through_gc_payloads_and_host_globals() {
    let engine = engine();
    let mut store = Store::new(&engine, ());
    let array_ty = ArrayType::new(&engine, mutable_field(ValType::V128));
    let pre = ArrayRefPre::new(&store, array_ty);
    let before = 0x1234_5678_9abc_def0_fedc_ba98_7654_3210;
    let after = !before;
    let array = ArrayRef::new(&mut store, &pre, &Val::V128(before), 2).unwrap();

    // The GC raw handle stores the arena-relative address divided by four.
    assert_eq!(
        (u64::from(array.to_raw(&mut store).unwrap()) * 4 + 8) % 16,
        8
    );
    assert!(matches!(array.get(&mut store, 1).unwrap(), Val::V128(v) if v == before));
    array.set(&mut store, 0, Val::V128(after)).unwrap();
    store.gc(None).unwrap();
    assert!(matches!(array.get(&mut store, 0).unwrap(), Val::V128(v) if v == after));
    let global = Global::new(
        &mut store,
        GlobalType::new(ValType::V128, Mutability::Var),
        Val::V128(before),
    )
    .unwrap();
    global.set(&mut store, Val::V128(after)).unwrap();
    assert!(matches!(global.get(&mut store), Val::V128(v) if v == after));
}

#[test]
fn snapshot_wire_roundtrips_heap_edges_and_signed_i31_roots() {
    let engine = engine();
    let mut store = Store::new(&engine, ());
    let immediate = AnyRef::from_i31(&mut store, I31::new_i32(-(1 << 30)).unwrap())
        .as_eqref(&store)
        .unwrap()
        .unwrap();
    let node_ty = StructType::new(&engine, [mutable_field(ValType::EQREF)]).unwrap();
    let pre = StructRefPre::new(&store, node_ty);
    let leaf = StructRef::new(&mut store, &pre, &[immediate.into()]).unwrap();
    let parent = StructRef::new(&mut store, &pre, &[leaf.into()])
        .unwrap()
        .to_eqref();
    let bytes = store
        .capture_snapshot(&[parent, immediate])
        .unwrap()
        .to_bytes();
    assert!(StoreSnapshot::from_bytes(&bytes[..bytes.len() - 1]).is_err());

    let mut destination = Store::new(&engine, ());
    let snap = StoreSnapshot::from_bytes(&bytes).unwrap();
    let restored = destination.restore_snapshot(&snap).unwrap();
    let parent = restored[0]
        .to_rooted(&mut destination)
        .as_struct(&destination)
        .unwrap()
        .unwrap();
    let leaf = parent
        .field(&mut destination, 0)
        .unwrap()
        .unwrap_anyref()
        .unwrap()
        .as_struct(&destination)
        .unwrap()
        .unwrap();
    let child = leaf
        .field(&mut destination, 0)
        .unwrap()
        .unwrap_anyref()
        .unwrap();
    for i31 in [
        child.as_i31(&destination).unwrap(),
        restored[1]
            .to_rooted(&mut destination)
            .as_i31(&destination)
            .unwrap(),
    ] {
        assert_eq!(i31.unwrap().get_i32(), -(1 << 30));
    }
}

#[test]
fn warm_restore_expires_roots_and_replaces_tables_including_empty_tables() {
    let engine = engine();
    let mut store = Store::new(&engine, ());
    let node_ty = StructType::new(&engine, [mutable_field(ValType::I32)]).unwrap();
    let pre = StructRefPre::new(&store, node_ty);
    let node = StructRef::new(&mut store, &pre, &[Val::I32(41)])
        .unwrap()
        .to_eqref();
    let old = node.to_owned_rooted(&mut store).unwrap();
    let weak = WeakAnyRef::new(&mut store, &node, &node).unwrap();
    let table = Table::new(
        &mut store,
        TableType::new(RefType::EQREF, 1, Some(4)),
        node.into(),
    )
    .unwrap();
    let empty = Table::new(
        &mut store,
        TableType::new(RefType::FUNCREF, 0, None),
        Val::FuncRef(None),
    )
    .unwrap();
    let snap = store.capture_snapshot(&[node]).unwrap();
    table.grow(&mut store, 2, node.into()).unwrap();

    let restored = store.restore_snapshot(&snap).unwrap();
    assert!(old.to_raw(&mut store).is_err());
    assert!(old.to_rooted(&mut store).as_struct(&store).is_err());
    assert!(node.as_struct(&store).is_err());
    assert!(weak.upgrade(&mut store).unwrap().is_none());
    assert!(
        store
            .rebind_weak_ref(weak)
            .upgrade(&mut store)
            .unwrap()
            .is_some()
    );
    assert_eq!(table.size(&store), 1);
    assert!(table.get(&mut store, 1).is_none());
    assert_eq!(empty.size(&store), 0);
    assert!(empty.get(&mut store, 0).is_none());
    table.grow(&mut store, 2, Val::AnyRef(None)).unwrap();
    assert!(matches!(table.get(&mut store, 2), Some(Val::AnyRef(None))));
    store.gc(None).unwrap();
    let restored = restored[0]
        .to_rooted(&mut store)
        .as_struct(&store)
        .unwrap()
        .unwrap();
    assert_eq!(restored.field(&mut store, 0).unwrap().i32(), Some(41));
}

#[test]
fn snapshot_rejects_an_incompatible_destination_before_expiring_roots() {
    let engine = engine();
    let mut source = Store::new(&engine, ());
    Global::new(
        &mut source,
        GlobalType::new(ValType::EQREF, Mutability::Var),
        Val::AnyRef(None),
    )
    .unwrap();
    let snap = StoreSnapshot::from_bytes(
        &source
            .capture_snapshot::<Rooted<EqRef>>(&[])
            .unwrap()
            .to_bytes(),
    )
    .unwrap();

    let mut destination = Store::new(&engine, ());
    let live = AnyRef::from_i31(&mut destination, I31::new_i32(29).unwrap());
    Global::new(
        &mut destination,
        GlobalType::new(ValType::I64, Mutability::Var),
        Val::I64(12),
    )
    .unwrap();
    assert!(destination.restore_snapshot(&snap).is_err());
    assert_eq!(live.as_i31(&destination).unwrap().unwrap().get_i32(), 29);

    // Same check for trusted in-memory snapshots (`from_wire == false`): mismatched global,
    // mismatched table element type, or destination table limits must fail before expiring roots.
    let in_mem_snap = source.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();
    assert!(destination.restore_snapshot(&in_mem_snap).is_err());
    assert_eq!(live.as_i31(&destination).unwrap().unwrap().get_i32(), 29);

    let mut tbl_src = Store::new(&engine, ());
    Table::new(
        &mut tbl_src,
        TableType::new(RefType::EQREF, 2, Some(4)),
        Val::AnyRef(None),
    )
    .unwrap();
    let tbl_snap = tbl_src.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();
    let mut tbl_dst = Store::new(&engine, StoreLimitsBuilder::new().table_elements(1).build());
    tbl_dst.limiter(|l| l);
    let dst_live = AnyRef::from_i31(&mut tbl_dst, I31::new_i32(31).unwrap());
    Table::new(
        &mut tbl_dst,
        TableType::new(RefType::EQREF, 1, Some(4)),
        Val::AnyRef(None),
    )
    .unwrap();
    assert!(tbl_dst.restore_snapshot(&tbl_snap).is_err());
    assert_eq!(dst_live.as_i31(&tbl_dst).unwrap().unwrap().get_i32(), 31);
}

#[test]
fn snapshot_shared_memory_roundtrips_scrubs_and_enforces_limits() {
    use std::sync::atomic::{AtomicU32, Ordering};

    let mut config = Config::new();
    config.wasm_threads(true);
    let engine = Engine::new(&config).unwrap();
    let module = module(
        &engine,
        r#"(module
            (import "env" "shared" (memory 1 2 shared))
            (func (export "write") (param i32 i32)
                (i32.atomic.store (local.get 0) (local.get 1)))
            (func (export "read") (param i32) (result i32)
                (i32.atomic.load (local.get 0)))
            (func (export "grow") (param i32) (result i32)
                (memory.grow (local.get 0))))"#,
    );

    let shared_src = SharedMemory::new(&engine, MemoryType::shared(1, 2)).unwrap();
    let mut src = Store::new(&engine, ());
    let src_inst = Instance::new(
        &mut src,
        &module,
        &[Extern::SharedMemory(shared_src.clone())],
    )
    .unwrap();
    let src_write = src_inst
        .get_typed_func::<(i32, i32), ()>(&mut src, "write")
        .unwrap();
    let src_grow = src_inst
        .get_typed_func::<i32, i32>(&mut src, "grow")
        .unwrap();

    // Write page 0, grow to 2 pages, write page 1, capture & serialize through wire format.
    src_write.call(&mut src, (0, 0x1122_3344)).unwrap();
    assert_eq!(src_grow.call(&mut src, 1).unwrap(), 1);
    src_write
        .call(&mut src, (65_536 + 16, 0x5566_7788))
        .unwrap();
    let wire = src
        .capture_snapshot::<Rooted<EqRef>>(&[])
        .unwrap()
        .to_bytes();
    let snap = StoreSnapshot::from_bytes(&wire).unwrap();

    // Mismatched shared_memories count must fail without expiring live roots.
    let mut no_shared = Store::new(&engine, ());
    let live_no_shared = AnyRef::from_i31(&mut no_shared, I31::new_i32(19).unwrap());
    assert!(no_shared.restore_snapshot(&snap).is_err());
    assert_eq!(
        live_no_shared
            .as_i31(&no_shared)
            .unwrap()
            .unwrap()
            .get_i32(),
        19
    );

    // Destination StoreLimits smaller than snapshot's 2-page shared memory must fail before mutating roots.
    let shared_limited = SharedMemory::new(&engine, MemoryType::shared(1, 2)).unwrap();
    let mut limited = Store::new(
        &engine,
        StoreLimitsBuilder::new().memory_size(65_536).build(),
    );
    limited.limiter(|l| l);
    Instance::new(
        &mut limited,
        &module,
        &[Extern::SharedMemory(shared_limited)],
    )
    .unwrap();
    let live_limited = AnyRef::from_i31(&mut limited, I31::new_i32(23).unwrap());
    assert!(limited.restore_snapshot(&snap).is_err());
    assert_eq!(
        live_limited.as_i31(&limited).unwrap().unwrap().get_i32(),
        23
    );

    // Restore into a 1-page destination grows to 2 pages, copies both pages, and scrubs dirty warm pages.
    let shared_dst = SharedMemory::new(&engine, MemoryType::shared(1, 2)).unwrap();
    let mut dst = Store::new(&engine, ());
    let dst_inst = Instance::new(
        &mut dst,
        &module,
        &[Extern::SharedMemory(shared_dst.clone())],
    )
    .unwrap();
    let dst_write = dst_inst
        .get_typed_func::<(i32, i32), ()>(&mut dst, "write")
        .unwrap();
    let dst_read = dst_inst
        .get_typed_func::<i32, i32>(&mut dst, "read")
        .unwrap();

    // Dirty a page not present in the snapshot before warm restore.
    dst_write.call(&mut dst, (8192, 0x7fff_1234)).unwrap();
    dst.restore_snapshot(&snap).unwrap();
    assert_eq!(shared_dst.size(), 2);
    assert_eq!(dst_read.call(&mut dst, 0).unwrap(), 0x1122_3344);
    assert_eq!(dst_read.call(&mut dst, 8192).unwrap(), 0);
    assert_eq!(dst_read.call(&mut dst, 65_536 + 16).unwrap(), 0x5566_7788);

    // Also verify atomic reads from a cloned SharedMemory handle see the restored words.
    let word = unsafe {
        AtomicU32::from_ptr(shared_dst.data_ptr().add(65_536 + 16).cast::<u32>())
            .load(Ordering::Acquire)
    };
    assert_eq!(word, 0x5566_7788);
}

#[test]
fn store_limits_cover_instance_count_and_initial_host_and_guest_tables() {
    let engine = engine();
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new()
            .instances(2)
            .tables(2)
            .table_elements(2)
            .build(),
    );
    store.limiter(|limits| limits);
    let oversize = module(&engine, "(module (table 3 funcref))");
    assert!(Instance::new(&mut store, &oversize, &[]).is_err());
    assert_eq!(store.instance_count(), 0);
    assert!(
        Table::new(
            &mut store,
            TableType::new(RefType::FUNCREF, 3, None),
            Val::FuncRef(None)
        )
        .is_err()
    );

    let table = Table::new(
        &mut store,
        TableType::new(RefType::FUNCREF, 2, None),
        Val::FuncRef(None),
    )
    .unwrap();
    let two_tables = module(&engine, "(module (table 1 funcref) (table 1 funcref))");
    assert!(Instance::new(&mut store, &two_tables, &[]).is_err());
    let one_table = module(&engine, "(module (table 1 funcref))");
    Instance::new(&mut store, &one_table, &[]).unwrap();
    assert!(
        Table::new(
            &mut store,
            TableType::new(RefType::FUNCREF, 0, None),
            Val::FuncRef(None)
        )
        .is_err()
    );

    // Importing an existing table spends an instance slot and reuses the table slot.
    let importer = module(
        &engine,
        r#"(module (import "env" "table" (table 1 funcref)))"#,
    );
    Instance::new(&mut store, &importer, &[Extern::Table(table)]).unwrap();
    let empty = module(&engine, "(module)");
    assert!(Instance::new(&mut store, &empty, &[]).is_err());
    assert_eq!(store.instance_count(), 2);
}

#[test]
fn snapshot_rejects_resigned_forged_immediate_and_unaligned_relocation() {
    use sha2::{Digest, Sha256};

    let engine = engine();
    let mut store = Store::new(&engine, ());
    let immediate = AnyRef::from_i31(&mut store, I31::new_i32(7).unwrap())
        .as_eqref(&store)
        .unwrap()
        .unwrap();
    let node_ty = StructType::new(&engine, [mutable_field(ValType::EQREF)]).unwrap();
    let pre = StructRefPre::new(&store, node_ty);
    let leaf = StructRef::new(&mut store, &pre, &[immediate.into()]).unwrap();
    let parent = StructRef::new(&mut store, &pre, &[leaf.into()])
        .unwrap()
        .to_eqref();
    let valid_bytes = store
        .capture_snapshot(&[parent, immediate])
        .unwrap()
        .to_bytes();
    assert!(StoreSnapshot::from_bytes(&valid_bytes).is_ok());

    let resign = |buf: &mut [u8]| {
        let payload_len = buf.len() - 32;
        let digest = Sha256::digest(&buf[..payload_len]);
        buf[payload_len..].copy_from_slice(&digest);
    };

    // 1. Forged non-i31 Immediate(0x1000) in the final extra_roots slot (preceding the empty
    //    cont_slots + cont_free u32 counts and 32-byte SHA-256 trailer), re-signed with SHA-256.
    let mut forged_imm = valid_bytes.clone();
    let root_word_pos = forged_imm.len() - 32 - 8 - 8;
    forged_imm[root_word_pos..root_word_pos + 8].copy_from_slice(&0x1000u64.to_le_bytes());
    resign(&mut forged_imm);
    assert!(
        StoreSnapshot::from_bytes(&forged_imm).is_err(),
        "re-signed snapshot with forged Immediate(0x1000) root must be rejected"
    );

    // 2. Wire v3 compressed heaps must carry zero GC heap relocations; forging a non-empty
    //    gc_ref_offsets entry must be rejected by from_bytes, and forging an unaligned compressed
    //    pointer in heap_bytes must be rejected on restore.
    let heap_len_pos = 8 + 4 + 4 + 1 + 8; // magic + ver + abi + arch + source_old_base
    let heap_len = u32::from_le_bytes(
        valid_bytes[heap_len_pos..heap_len_pos + 4]
            .try_into()
            .unwrap(),
    ) as usize;
    let heap_start = heap_len_pos + 4;
    let card_len_pos = heap_start + heap_len;
    let card_len = u32::from_le_bytes(
        valid_bytes[card_len_pos..card_len_pos + 4]
            .try_into()
            .unwrap(),
    ) as usize;
    let reloc_pos = card_len_pos + 4 + card_len * 2;
    let reloc_count = u32::from_le_bytes(valid_bytes[reloc_pos..reloc_pos + 4].try_into().unwrap());
    assert_eq!(
        reloc_count, 0,
        "compressed 8 GiB cage snapshots must emit zero GC heap relocations"
    );

    let mut forged_reloc = Vec::with_capacity(valid_bytes.len() + 4);
    forged_reloc.extend_from_slice(&valid_bytes[..reloc_pos]);
    forged_reloc.extend_from_slice(&1u32.to_le_bytes());
    forged_reloc.extend_from_slice(&9u32.to_le_bytes());
    forged_reloc.extend_from_slice(&valid_bytes[reloc_pos + 4..]);
    resign(&mut forged_reloc);
    assert!(
        StoreSnapshot::from_bytes(&forged_reloc).is_err(),
        "re-signed snapshot with forged gc_ref_offsets entry must be rejected"
    );

    let mut bad_mid_obj = valid_bytes.clone();
    let mut bad_host_ext = valid_bytes;
    let mut patched = false;
    for off in (0..heap_len).step_by(16) {
        let field_pos = heap_start + off + 8;
        let raw = u32::from_le_bytes(bad_mid_obj[field_pos..field_pos + 4].try_into().unwrap());
        if raw != 0 && (raw & 3) == 0 {
            // +4 shifts the decoded heap offset by +8 bytes into the middle of a 16-byte struct.
            bad_mid_obj[field_pos..field_pos + 4].copy_from_slice(&(raw + 4).to_le_bytes());
            // |2 forges a host ExternRef low-bit tag inside a non-extern eqref slot.
            bad_host_ext[field_pos..field_pos + 4].copy_from_slice(&(raw | 2).to_le_bytes());
            patched = true;
            break;
        }
    }
    assert!(patched, "expected at least one compressed heap pointer");
    resign(&mut bad_mid_obj);
    let bad_mid_snap = StoreSnapshot::from_bytes(&bad_mid_obj).unwrap();
    let mut dst_store = Store::new(&engine, ());
    assert!(
        dst_store.restore_snapshot(&bad_mid_snap).is_err(),
        "re-signed snapshot with mid-object compressed heap pointer must be rejected on restore"
    );
    resign(&mut bad_host_ext);
    let bad_ext_snap = StoreSnapshot::from_bytes(&bad_host_ext).unwrap();
    let mut dst_store2 = Store::new(&engine, ());
    assert!(
        dst_store2.restore_snapshot(&bad_ext_snap).is_err(),
        "re-signed snapshot with forged host externref tag in eqref slot must be rejected on restore"
    );
}

#[test]
fn numeric_caller_callbacks_pop_temporary_root_scopes() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use wtime_aot_host::{Caller, Linker, ValRaw};

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct State {
        limits: wtime_aot_host::StoreLimits,
        stashed: Option<Rooted<ExternRef>>,
    }

    let engine = engine();
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut store = Store::new(
        &engine,
        State {
            limits: StoreLimitsBuilder::new().memory_size(96 * 1024).build(),
            stashed: None,
        },
    );
    store.limiter(|s| &mut s.limits);

    let arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let arr_pre = ArrayRefPre::new(&store, arr_ty);

    let module = module(
        &engine,
        r#"(module
            (import "env" "typed_cb" (func $typed_cb (result i32)))
            (import "env" "dyn_cb" (func $dyn_cb (result i32)))
            (import "env" "unchecked_cb" (func $unchecked_cb (result i32)))
            (func (export "run_all") (param i32) (result i32)
                (local $i i32)
                (local $acc i32)
                (loop $l
                    (if (i32.lt_u (local.get $i) (local.get 0))
                        (then
                            (local.set $acc (i32.add (local.get $acc) (call $typed_cb)))
                            (local.set $acc (i32.add (local.get $acc) (call $dyn_cb)))
                            (local.set $acc (i32.add (local.get $acc) (call $unchecked_cb)))
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br $l))))
                (local.get $acc)))"#,
    );

    let mut linker = Linker::new(&engine);
    let d1 = Arc::clone(&dropped);
    let pre1 = arr_pre.clone();
    linker
        .func_wrap(
            "env",
            "typed_cb",
            move |mut caller: Caller<'_, State>| -> i32 {
                let mut last = None;
                for _ in 0..8 {
                    let ext = ExternRef::new(&mut caller, DropCounter(Arc::clone(&d1))).unwrap();
                    last = Some(ext);
                }
                // Allocate a 24 KiB GC array per call under a 96 KiB cap; leaking roots would OOM!
                let _tmp_arr = ArrayRef::new(&mut caller, &pre1, &Val::I32(1), 24 * 1024).unwrap();
                caller.data_mut().stashed = last;
                1
            },
        )
        .unwrap();

    let d2 = Arc::clone(&dropped);
    linker
        .func_new(
            "env",
            "dyn_cb",
            FuncType::new(&engine, [], [ValType::I32]),
            move |mut caller: Caller<'_, State>, _params, results| {
                for _ in 0..8 {
                    let _ext = ExternRef::new(&mut caller, DropCounter(Arc::clone(&d2))).unwrap();
                }
                results[0] = Val::I32(2);
                Ok(())
            },
        )
        .unwrap();

    let d3 = Arc::clone(&dropped);
    unsafe {
        linker
            .func_new_unchecked(
                "env",
                "unchecked_cb",
                FuncType::new(&engine, [], [ValType::I32]),
                move |mut caller: Caller<'_, State>, raw| {
                    for _ in 0..8 {
                        let _ext =
                            ExternRef::new(&mut caller, DropCounter(Arc::clone(&d3))).unwrap();
                    }
                    raw[0].write(ValRaw::i32(3));
                    Ok(())
                },
            )
            .unwrap();
    }

    let inst = linker.instantiate(&mut store, &module).unwrap();
    let run_all = inst
        .get_typed_func::<i32, i32>(&mut store, "run_all")
        .unwrap();
    let iters = 16;
    assert_eq!(
        run_all.call(&mut store, iters).unwrap(),
        iters * (1 + 2 + 3)
    );

    // Also test direct host-to-host invocation of a numeric-only `Func::wrap(Caller)` callback.
    let d4 = Arc::clone(&dropped);
    let direct_cb = Func::wrap(&mut store, move |mut caller: Caller<'_, State>| -> i32 {
        for _ in 0..8 {
            let _ext = ExternRef::new(&mut caller, DropCounter(Arc::clone(&d4))).unwrap();
        }
        9
    });
    let mut out = [Val::I32(0)];
    direct_cb.call(&mut store, &[], &mut out).unwrap();
    assert_eq!(out[0].i32(), Some(9));

    // The temporary `Rooted<ExternRef>` created inside `typed_cb` must have expired on return.
    let stashed = store.data().stashed.expect("stashed handle");
    assert!(
        stashed.data(&store).is_err(),
        "temporary callback root must expire once the callback returns"
    );

    // Major GC must reclaim every temporary `ExternRef` payload with zero leak.
    store.gc(None).unwrap();
    let expected_drops = (iters as usize) * (8 + 8 + 8) + 8;
    assert_eq!(
        dropped.load(Ordering::Relaxed),
        expected_drops,
        "all temporary ExternRefs created in numeric Caller callbacks must be reclaimed"
    );
}

#[test]
fn shared_memory_restore_rejects_larger_destination_without_mutating_roots_or_bytes() {
    use std::sync::atomic::{AtomicU32, Ordering};

    let mut config = Config::new();
    config.wasm_threads(true).wasm_gc(true);
    let engine = Engine::new(&config).unwrap();
    let module = module(
        &engine,
        r#"(module
            (import "env" "shared" (memory 1 4 shared))
            (func (export "write") (param i32 i32)
                (i32.atomic.store (local.get 0) (local.get 1)))
            (func (export "read") (param i32) (result i32)
                (i32.atomic.load (local.get 0)))
            (func (export "grow") (param i32) (result i32)
                (memory.grow (local.get 0))))"#,
    );

    // 1. Capture a 1-page snapshot from `src`.
    let sm_src = SharedMemory::new(&engine, MemoryType::shared(1, 4)).unwrap();
    let mut src = Store::new(&engine, ());
    let src_inst =
        Instance::new(&mut src, &module, &[Extern::SharedMemory(sm_src.clone())]).unwrap();
    src_inst
        .get_typed_func::<(i32, i32), ()>(&mut src, "write")
        .unwrap()
        .call(&mut src, (0, 0x1111_2222))
        .unwrap();
    let snap_1p = src.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();

    // 2. Destination has a 2-page SharedMemory with distinct sentinels and a live Rooted value.
    let sm_dst = SharedMemory::new(&engine, MemoryType::shared(1, 4)).unwrap();
    let mut dst = Store::new(&engine, ());
    let dst_inst =
        Instance::new(&mut dst, &module, &[Extern::SharedMemory(sm_dst.clone())]).unwrap();
    let dst_write = dst_inst
        .get_typed_func::<(i32, i32), ()>(&mut dst, "write")
        .unwrap();
    let dst_read = dst_inst
        .get_typed_func::<i32, i32>(&mut dst, "read")
        .unwrap();
    let dst_grow = dst_inst
        .get_typed_func::<i32, i32>(&mut dst, "grow")
        .unwrap();

    assert_eq!(dst_grow.call(&mut dst, 1).unwrap(), 1);
    assert_eq!(sm_dst.size(), 2);
    dst_write.call(&mut dst, (0, 0x3333_4444)).unwrap();
    dst_write.call(&mut dst, (65_536, 0x5555_6666)).unwrap();

    let live_root = AnyRef::from_i31(&mut dst, I31::new_i32(42).unwrap());

    // 3. Restoring a 1-page snapshot into a 2-page SharedMemory MUST fail cleanly without
    //    expiring live roots or modifying destination memory!
    let err = dst
        .restore_snapshot(&snap_1p)
        .expect_err("restore_snapshot must reject larger destination SharedMemory");
    assert!(
        err.to_string().contains("larger") || err.to_string().contains("cannot shrink"),
        "unexpected error for larger destination SharedMemory: {err}"
    );
    assert_eq!(sm_dst.size(), 2);
    assert_eq!(live_root.as_i31(&dst).unwrap().unwrap().get_i32(), 42);
    assert_eq!(dst_read.call(&mut dst, 0).unwrap(), 0x3333_4444);
    assert_eq!(dst_read.call(&mut dst, 65_536).unwrap(), 0x5555_6666);

    // 4. Verify atomic word in page 1 was untouched.
    let page1_word = unsafe {
        AtomicU32::from_ptr(sm_dst.data_ptr().add(65_536).cast::<u32>()).load(Ordering::Acquire)
    };
    assert_eq!(page1_word, 0x5555_6666);
}

#[test]
fn shared_memory_concurrent_guest_atomics_and_snapshot_capture_restore_are_synchronized() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let mut config = Config::new();
    config.wasm_threads(true);
    let engine = Engine::new(&config).unwrap();
    let module = module(
        &engine,
        r#"(module
            (import "env" "shared" (memory 1 2 shared))
            (func (export "bump") (param $iters i32) (result i32)
                (local $i i32)
                (local $last i32)
                (loop $lp
                    (if (i32.lt_s (local.get $i) (local.get $iters))
                        (then
                            (local.set $last (i32.atomic.rmw.add (i32.const 0) (i32.const 1)))
                            (i32.atomic.store (i32.const 64) (local.get $last))
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br $lp))))
                (i32.atomic.load (i32.const 0)))
        )"#,
    );

    let shared = SharedMemory::new(&engine, MemoryType::shared(1, 2)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));

    let engine_w = engine.clone();
    let module_w = module.clone();
    let shared_w = shared.clone();
    let stop_w = Arc::clone(&stop);

    let worker = std::thread::spawn(move || {
        let mut store = Store::new(&engine_w, ());
        let inst = Instance::new(&mut store, &module_w, &[Extern::SharedMemory(shared_w)]).unwrap();
        let bump = inst.get_typed_func::<i32, i32>(&mut store, "bump").unwrap();
        let mut calls = 0u32;
        while !stop_w.load(Ordering::Acquire) || calls < 16 {
            let v = bump.call(&mut store, 64).unwrap();
            assert!(v >= 0);
            calls = calls.saturating_add(1);
        }
    });

    let mut snap_store = Store::new(&engine, ());
    let _snap_inst = Instance::new(
        &mut snap_store,
        &module,
        &[Extern::SharedMemory(shared.clone())],
    )
    .unwrap();

    for _ in 0..24 {
        let snap = snap_store.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();
        snap_store.restore_snapshot(&snap).unwrap();
    }

    stop.store(true, Ordering::Release);
    worker.join().unwrap();
}
