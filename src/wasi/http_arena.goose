namespace wwasi;

import std;
import wasi.context;

fn http_bytes(ctx: const Preview2&, buf: HttpBuf) -> const u8[:] {
    return ctx.http_pool[buf.start..buf.start+buf.len];
}

fn free_http_block(ctx: Preview2&, buf: HttpBuf) {
    if buf.cap <= 0 { return; }
    for i in ctx.http_free.len {
        if ctx.http_free[i].cap == 0 {
            ctx.http_free[i] = FreeHttpBlock { start: buf.start, cap: buf.cap };
            return;
        }
    }
    ctx.http_free.push(FreeHttpBlock { start: buf.start, cap: buf.cap });
}

// The adapter's byte arena is transient. Keep message bytes in reusable
// power-of-two blocks, owned by the Preview2 context across guest calls.
fn http_put(ctx: Preview2&, buf: HttpBuf&, data: const u8[:], append: bool = false) {
    if !append { buf.len = 0; }
    let need = buf.len+data.len;
    if need > buf.cap {
        var cap: i64 = 32;
        while cap < need { cap *= 2; }
        var start = ctx.http_pool.len;
        for i in ctx.http_free.len {
            if ctx.http_free[i].cap == cap {
                start = ctx.http_free[i].start;
                ctx.http_free[i].cap = 0;
                break;
            }
        }
        if start == ctx.http_pool.len {
            let zeros: u8[1024] = [0; 1024];
            var left = cap;
            while left >= 1024 { ctx.http_pool.append(zeros); left -= 1024; }
            ctx.http_pool.append(zeros[..left]);
        }
        if buf.cap > 0 {
            ctx.http_pool[start..start+buf.len].move_from(http_bytes(ctx,buf));
            free_http_block(ctx, buf);
        }
        buf.cap = cap;
        buf.start = start;
    }
    ctx.http_pool[buf.start+buf.len..buf.start+need].move_from(data);
    buf.len = need;
}
