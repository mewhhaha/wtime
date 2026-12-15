namespace wwasi;

import os;
import runtime.store;
import wasi.context;
import wasi.http_workers;

// The direct bootstrap has no signal or socket imports. Keep the same
// failure as native_shutdown_fd without linking the unreachable server.
fn serve_command(address: const u8[:], path: const u8[:], raw: const u8[:],
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig) -> i32 {
    write_stderr("wtime-run: failed to install shutdown signal handler\n");
    return 1;
}
