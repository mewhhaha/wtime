namespace wwasi;

import runtime.store;
import component.linker;
import component.error;
import wasi.context;
import wasi.socket_io;
import wasi.preview2;
import wasi.preview3;

fn host_call(ctx: Preview2&, s: wrt::Store&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.interrupt {
        // The listener half-closes this socket at the shutdown deadline.
        if ctx.interrupt_fd >= 0 && !ctx.transport.pull_pending && wait_socket(ctx.interrupt_fd,1,0) > 0 {
            return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,"execution interrupted");
        }
        return wcomp::ComponentError {};
    }
    if ctx.preview3 { return preview3_call(ctx, s, inst, event, args, result); }
    return preview2_call(ctx, s, inst, event, args, result);
}
