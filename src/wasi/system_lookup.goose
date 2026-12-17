namespace wwasi;

import wasi.context;

// The portable and Linux hosts use the resolver in name_service.goose.
let SYSTEM_LOOKUP = false;
fn system_lookup_step(q: DnsLookup&) -> bool { return true; }
fn system_lookup_close(q: DnsLookup&) {}
