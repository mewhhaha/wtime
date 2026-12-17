namespace wwasi;

import os;
import runtime.store;
import wasi.context;
import wasi.http_workers;
import wasi.http_server;
import wasi.filesystem;
import wasi.native;

fn serve_command(address: const u8[:], path: const u8[:], raw: const u8[:],
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig) -> i32 {
    var server = options;
    server.shutdown_fd = native_shutdown_fd();
    if server.shutdown_fd < 0 {
        write_stderr("wtime-run: failed to install shutdown signal handler\n");
        return 1;
    }
    server.log_shutdown = true;
    let status = http_listen(address,path,raw,config,env,server);
    close_file(server.shutdown_fd);
    return status;
}
