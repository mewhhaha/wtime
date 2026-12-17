namespace wwasi;

extern fn tls_address(bytes: const u8[:]) -> i64 = "wt_tls_address";
extern fn tls_call(a: i64,b: i64,c: i64,d: i64,e: i64,slot: i64) -> i64 = "wt_tls_call";
extern fn tls_pair(pair: u8[:]) -> i64 = "wt_tls_pair";
