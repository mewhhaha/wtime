// Exercise the original Preview 2 and Preview 3 components from v070 integration tests
// with an independent HTTP/2 client and multiple requests on one TCP connection.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import http2 from 'node:http2';

const [, , address, version] = process.argv;
const client = http2.connect(address);
const p3 = version === '3';

async function exchange(method, path, chunks = [], trailers) {
    const req = client.request(
        { ':method': method, ':path': path },
        { waitForTrailers: !!trailers, endStream: !chunks.length }
    );
    if (trailers) req.once('wantTrailers', () => req.sendTrailers(trailers));
    let headers, received;
    req.on('response', fields => { headers = fields; });
    req.on('trailers', fields => { received = fields; });
    if (chunks.length) {
        for (const chunk of chunks) req.write(chunk);
        req.end();
    }
    const body = [];
    for await (const chunk of req) body.push(chunk);
    assert.equal(headers[':status'], p3 && method === 'POST' ? 201 : 200);
    return { headers, data: Buffer.concat(body).toString(), received };
}

try {
    await once(client, 'connect');
    if (p3) {
        const [live, echo, hello] = await Promise.all([
            exchange('GET', '/stream'),
            exchange('POST', '/echo', ['p3-h2c-', 'payload'], { 'x-req-tr': 'present' }),
            exchange('GET', '/hello')
        ]);
        assert.equal(live.headers['x-mode'], 'live');
        assert.equal(live.data, 'chunk-1\nchunk-2\n');
        assert.equal(live.received['x-p3-trailer'], 'done');
        assert.equal(echo.headers['x-handler'], 'wasi-p3');
        assert.equal(echo.headers['x-req-trailer'], 'yes');
        assert.equal(echo.data, 'p3-h2c-payload');
        assert.equal(echo.received['x-resp-tr'], 'ok');
        assert.equal(hello.data, 'hello-p3');
        assert.equal(hello.headers['x-handler'], 'wasi-p3');
    } else {
        const [live, a, b, head] = await Promise.all([
            exchange('GET', '/sse'),
            exchange('POST', '/echo-a', ['hello-a-1', 'hello-a-2'], { 'x-client-tr': 'ok' }),
            exchange('POST', '/echo-b', ['hello-b'], { 'x-client-tr': 'yes' }),
            exchange('HEAD', '/head-check')
        ]);
        assert.equal(live.headers['content-type'], 'text/event-stream');
        assert.equal(live.data, 'data: tick-1\n\ndata: tick-2\n\n');
        assert.equal(live.received['x-stream-done'], 'yes');
        assert.equal(a.data, 'http|/echo-a|hello-a-1hello-a-2|tr=1');
        assert.equal(b.data, 'http|/echo-b|hello-b|tr=1');
        assert.equal(head.headers['content-length'], '22');
        assert.equal(head.data, '');
    }
} finally {
    client.close();
}
