namespace wwasi;

import os;
import runtime.store;
import wasi.context;
import wasi.http_workers;
import wasi.http_server;
import wasi.filesystem;
import wasi.native;
import wasi.http_platform;
import wasi.http_backend;

fn serve_command(address: const u8[:], path: const u8[:], raw: const u8[:],
    config: const Preview2&, env: const wrt::Store&, options: HttpServerConfig) -> i32 {
    var server = options;
    if http_child() { return http_listen(address,path,raw,config,env,server); }
    var state = DesktopShutdown {};
    server.shutdown_fd = desktop_shutdown(state);
    if server.shutdown_fd < 0 {
        write_stderr("wtime-run: failed to install shutdown signal handler\n");
        return 1;
    }
    server.log_shutdown = true;
    let status = http_listen(address,path,raw,config,env,server);
    desktop_release_shutdown(state,server.shutdown_fd);
    return status;
}
