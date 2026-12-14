#include "wtime.h"
#include <arpa/inet.h>
#include <assert.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>

static void check(wtime_error_t *e) {
    if (e) {
        fprintf(stderr, "%s\n", wtime_error_message(e));
        abort();
    }
}

static uint8_t *read_file(const char *path, size_t *size) {
    FILE *f = fopen(path, "rb");
    assert(f && !fseek(f, 0, SEEK_END));
    long len = ftell(f);
    assert(len > 0);
    rewind(f);
    uint8_t *bytes = malloc(len);
    assert(bytes && fread(bytes, 1, len, f) == (size_t)len);
    fclose(f);
    *size = (size_t)len;
    return bytes;
}

static wtime_component_t *load(wtime_engine_t *eng, const char *path) {
    size_t len;
    uint8_t *bytes = read_file(path, &len);
    wtime_error_t *err = NULL;
    wtime_component_t *c = wtime_component_new(eng, bytes, len, &err);
    free(bytes);
    check(err);
    assert(c);
    return c;
}

static int connect_to(uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr = {.sin_family=AF_INET, .sin_port=htons(port),
                               .sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
    struct timeval limit = {.tv_sec=9};
    assert(fd >= 0 && !setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof limit));
    assert(!connect(fd, (struct sockaddr *)&addr, sizeof addr));
    return fd;
}

static void request(uint16_t port, const char *path, const char *status, const char *body) {
    int fd = connect_to(port);
    char buf[4096];
    int n = snprintf(buf, sizeof buf, "GET %s HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", path);
    assert(send(fd, buf, n, 0) == n);
    size_t off = 0;
    while (off < sizeof buf - 1) {
        ssize_t got = recv(fd, buf+off, sizeof buf-1-off, 0);
        if (got < 0) perror("recv");
        assert(got >= 0);
        if (!got) break;
        off += got;
    }
    close(fd);
    buf[off] = '\0';
    if (strncmp(buf, status, strlen(status)) || !strstr(buf, body)) {
        fprintf(stderr, "expected %s with %s, received %s\n", status, body, buf);
        abort();
    }
}

static void shared_pool(const char *path, const char *core, const char *command) {
    const char *full = "maximum concurrent core instances limit of 2 reached";
    wtime_config_t *cfg = wtime_config_new();
    wtime_config_pooling(cfg, true, 2);
    wtime_error_t *e = NULL;
    wtime_engine_t *eng = wtime_engine_new(cfg, &e);
    check(e);
    wtime_config_delete(cfg);
    wtime_component_t *c = load(eng, path);
    wtime_http_config_t *h = wtime_http_config_new();
    check(wtime_http_config_set_bind_addr(h, "127.0.0.1:0"));
    wtime_http_config_set_workers(h, 2);
    wtime_http_server_t *first = wtime_http_server_start(eng, c, h, &e);
    check(e);
    wtime_http_server_t *second = wtime_http_server_start(eng, c, h, &e);
    check(e);
    wtime_http_config_delete(h);
    wtime_component_delete(c);
    uint16_t port = wtime_http_server_port(second);

    size_t size;
    uint8_t *raw = read_file(core, &size);
    wtime_module_t *p1 = wtime_module_new(eng, raw, size, &e);
    check(e);
    free(raw);
    wtime_component_t *p2 = load(eng, command);
    wtime_wasi_config_t *w = wtime_wasi_config_new();
    wtime_wasi_config_capture_stdout(w, true);
    wtime_wasi_result_t out = {0};

    // Releasing the instance handle leaves its reservation on the Store.
    const uint8_t bytes[] = {0,97,115,109,1,0,0,0};
    wtime_module_t *m = wtime_module_new(eng, bytes, sizeof(bytes), &e);
    check(e);
    wtime_store_t *store = wtime_store_new(eng, &e);
    check(e);
    wtime_instance_t *i = wtime_instance_new(store, m, &e);
    check(e);
    assert(i);
    wtime_instance_delete(i);
    request(port, "/ok", "HTTP/1.1 500", full);
    wtime_store_delete(store);

    // The guest sends its first chunk before reading the POST body.
    // Wait for that chunk to establish that both instance slots are held.
    int fd = connect_to(wtime_http_server_port(first));
    const char post[] = "POST /s HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\nConnection: close\r\n\r\n";
    assert(send(fd, post, sizeof post-1, 0) == sizeof post-1);
    char buf[4096] = {0};
    size_t off = 0;
    while (!strstr(buf, "chunk1")) {
        ssize_t n = recv(fd, buf+off, sizeof buf-1-off, 0);
        assert(n > 0);
        off += n;
    }
    request(port, "/ok", "HTTP/1.1 500", full);
    e = wtime_run_wasi_p1(eng, p1, w, &out);
    assert(e && !strcmp(wtime_error_message(e), full));
    wtime_error_delete(e);
    e = wtime_run_wasi_p2_command(eng, p2, w, &out);
    assert(e && !strcmp(wtime_error_message(e), full));
    wtime_error_delete(e);
    store = wtime_store_new(eng, &e);
    check(e);
    assert(!wtime_instance_new(store, m, &e));
    assert(e && !strcmp(wtime_error_message(e), full));
    wtime_error_delete(e);
    wtime_store_delete(store);
    assert(send(fd, "0123456789abcdef", 16, 0) == 16);
    for (;;) {
        ssize_t n = recv(fd, buf+off, sizeof buf-1-off, 0);
        assert(n >= 0);
        if (!n) break;
        off += n;
    }
    assert(strstr(buf, "0123456789abcdef"));
    close(fd);
    check(wtime_http_server_shutdown(first));
    wtime_http_server_delete(first);
    check(wtime_run_wasi_p1(eng, p1, w, &out));
    assert(out.exit_code == 7);
    wtime_wasi_result_delete(&out);
    check(wtime_run_wasi_p2_command(eng, p2, w, &out));
    assert(out.exit_code == 0);
    wtime_wasi_result_delete(&out);
    wtime_wasi_config_delete(w);
    wtime_component_delete(p2);
    wtime_module_delete(p1);
    wtime_module_delete(m);
    wtime_engine_delete(eng);
    request(port, "/ok", "HTTP/1.1 200", "ok");
    check(wtime_http_server_shutdown(second));
    wtime_http_server_delete(second);
}

enum test_case { MULTI_WORKER, INVALID_FUEL, INVALID_EPOCH, INTERRUPT, SMALL_POOL };

static void serve(const char *path, enum test_case mode) {
    wtime_error_t *err = NULL;
    wtime_config_t *cfg = wtime_config_new();
    if (mode == SMALL_POOL) wtime_config_pooling(cfg, true, 1);
    if (mode == INTERRUPT) wtime_config_epoch_interruption(cfg, true);
    wtime_engine_t *eng = wtime_engine_new(cfg, &err);
    check(err);
    wtime_config_delete(cfg);
    wtime_component_t *c = load(eng, path);
    wtime_http_config_t *h = wtime_http_config_new();
    wtime_wasi_config_t *w = wtime_wasi_config_new();
    const char *argv[] = {"test"};
    check(wtime_wasi_config_set_args(w, argv, 1));
    check(wtime_http_config_set_wasi(h, w));
    wtime_wasi_config_delete(w);
    check(wtime_http_config_set_bind_addr(h, "127.0.0.1:0"));
    wtime_http_config_set_workers(h, mode == MULTI_WORKER ? 2 : 1);
    wtime_http_config_set_shutdown_timeout_ms(h, 300);
    if (mode == INVALID_FUEL) wtime_http_config_set_max_fuel(h, 10);
    if (mode == INVALID_EPOCH || mode == INTERRUPT) wtime_http_config_set_epoch_timeout_ms(h, 650);
    wtime_http_server_t *s = wtime_http_server_start(eng, c, h, &err);
    check(err);
    assert(s);
    uint16_t port = wtime_http_server_port(s);
    assert(port);
    if (mode == MULTI_WORKER) {
        char addr[32];
        snprintf(addr, sizeof addr, "127.0.0.1:%u", port);
        check(wtime_http_config_set_bind_addr(h, addr));
        assert(!wtime_http_server_start(eng, c, h, &err));
        assert(err && strstr(wtime_error_message(err), "Address already in use"));
        wtime_error_delete(err);
    }
    wtime_http_config_delete(h);
    wtime_component_delete(c);
    wtime_engine_delete(eng);
    if (mode == MULTI_WORKER) {
        request(port, "/hello", "HTTP/1.1 200", "hello-p3");
        request(port, "/hello", "HTTP/1.1 200", "hello-p3");
    }
    if (mode == SMALL_POOL)
        request(port, "/hello", "HTTP/1.1 500", "component error: maximum concurrent core instances limit of 1 reached");
    if (mode == INTERRUPT) {
        request(port, "/hang", "HTTP/1.1 500", "execution interrupted");
        request(port, "/fast", "HTTP/1.1 200", "fast-ok");
    }
    err = wtime_http_server_shutdown(s);
    if (mode == INVALID_FUEL || mode == INVALID_EPOCH) {
        assert(err && !strcmp(wtime_error_message(err), mode == INVALID_FUEL
            ? "CanonicalAbi: HttpServerConfig::max_fuel requires Config::consume_fuel(true) on the Engine"
            : "CanonicalAbi: HttpServerConfig::epoch_timeout requires Config::epoch_interruption(true) on the Engine"));
        wtime_error_delete(err);
    } else check(err);
    check(wtime_http_server_shutdown(s));
    wtime_http_server_delete(s);
}

static volatile sig_atomic_t children;

static void child_exit(int signo) {
    (void)signo;
    children = 1;
}

static void blocking(const char *path, const char *address) {
    wtime_error_t *err = NULL;
    wtime_engine_t *eng = wtime_engine_new(NULL, &err);
    check(err);
    wtime_component_t *c = load(eng, path);
    wtime_http_config_t *h = wtime_http_config_new();
    check(wtime_http_config_set_bind_addr(h, address));
    check(wtime_serve_wasi_http(eng, c, h));
    wtime_http_config_delete(h);
    wtime_component_delete(c);
    wtime_engine_delete(eng);
}

int main(int argc, char **argv) {
    if (argc == 4 && !strcmp(argv[1], "blocking")) {
        blocking(argv[2], argv[3]);
        return 0;
    }
    assert(signal(SIGCHLD, child_exit) != SIG_ERR);
    if (argc == 5 && !strcmp(argv[1], "shared")) {
        shared_pool(argv[2], argv[3], argv[4]);
        assert(!children);
        return 0;
    }
    assert(argc == 3);
    serve(argv[1], MULTI_WORKER);
    serve(argv[1], SMALL_POOL);
    serve(argv[1], INVALID_FUEL);
    serve(argv[1], INVALID_EPOCH);
    serve(argv[2], INTERRUPT);
    assert(!children);
}
