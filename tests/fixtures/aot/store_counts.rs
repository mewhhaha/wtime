use wtime_aot::x64::store_rt::decode_store_metadata;
fn main() {
    let raw = std::fs::read(std::env::args_os().nth(1).unwrap()).unwrap();
    let meta = decode_store_metadata(&raw).unwrap();
    println!(
        "defs={} imp_fn={} imp_g={} imp_m={} exp_fn={} exp_g={} host_tramps={} exp_tramps={} canon={} gc={} threads={} exn={}",
        meta.n_defs,
        meta.imported_funcs.len(),
        meta.imported_globals.len(),
        meta.imported_mems.len(),
        meta.exported_funcs.len(),
        meta.exported_globals.len(),
        meta.host_tramp_sigs.len(),
        meta.export_tramp_sigs.len(),
        meta.n_local_canon,
        meta.uses_gc,
        meta.uses_threads,
        meta.uses_exceptions
    );
}
