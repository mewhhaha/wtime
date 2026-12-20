/* Integration probe for the trusted Surf engine at 19a517dd. Link to the
   original sandbox and prelude. Never accept a module path from the page. */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <sys/random.h>
#include <time.h>
#include <unistd.h>
typedef uint64_t U;
typedef int64_t I;
typedef struct {
    uint8_t *data;
    I len;
} Bytes;
typedef struct {
    double *data;
    I len;
} Numbers;
typedef struct {
    I *data;
    I len;
} CodecArgs;
typedef struct {
    uint16_t *data;
    I len;
} Words;
extern I ks_audio(CodecArgs, Bytes, Bytes, Bytes), ks_codec(CodecArgs, Bytes, Bytes);
extern I ks_video(I, Bytes, Bytes, I, I), ks_clock_ticks(void);
extern I ks_graphics(I, Bytes, Numbers, Bytes, Bytes, I);
extern I ks_has_brotli(void), ks_brotli(Bytes, Bytes), ks_has_br_stream(void),
    ks_br_step(CodecArgs, Bytes, Bytes);
extern void ks_br_close(I, I);
extern I ks_prelude_size(void), ks_prelude_expand(I, I, Bytes), ks_prelude_words(Bytes, Words);
extern void ks_prelude_slice(I, Bytes), ks_prelude_digest(Bytes), ks_prelude_release(I, I);
typedef int (*Callback)(void *, void *, uint32_t, const U *, size_t, U *);
extern void *wtime_aot_new_typed_v1(void *, Callback, U, uint8_t *, const char *, size_t);
extern void wtime_aot_active_mem_data(void *, uint8_t **, U *);
extern int wtime_aot_active_reserve_v1(void *, U, U, U *, uint8_t *);
extern int wtime_aot_call_export(void *, const char *, size_t, U, U *, uint8_t *);
extern void wtime_aot_drop(void *);

static const char imports[] =
    "5:goose5:writeIi>;5:goose9:print_i64I>;5:goose9:print_u64I>;5:goose9:print_f64F>;"
    "5:goose9:print_f32f>;5:goose10:print_booli>;5:goose7:newline>;5:goose5:abortIii>;5:goose4:exiti>;"
    "3:env8:ks_audioIIIIIIII>I;3:env8:ks_codecIIIIII>I;3:env8:ks_videoIIIIIII>I;3:env14:ks_clock_ticks>I;"
    "3:env5:frexpFI>F;3:env5:ldexpFi>F;3:env15:gs_os_read_fileIII>i;3:env15:gs_os_read_lineI>i;"
    "3:env18:gs_os_write_stdoutII>;3:env18:gs_os_write_stderrII>;3:env18:gs_os_flush_stdout>;"
    "3:env15:gs_os_arg_count>I;3:env9:gs_os_argII>;3:env13:gs_os_time_ns>I;3:env16:gs_os_random_u64>I;"
    "3:env10:gs_mul_addFFF>F;3:env11:gs_mul_addffff>f;3:env5:roundF>F;3:env11:ks_graphicsIIIIIIIIII>I;"
    "3:env13:ks_has_brotli>I;3:env9:ks_brotliIIII>I;3:env15:ks_prelude_size>I;3:env16:ks_prelude_sliceIII>;"
    "3:env17:ks_prelude_digestII>;3:env18:ks_prelude_releaseII>;3:env17:ks_prelude_expandIIII>I;"
    "3:env16:ks_prelude_wordsIIII>I;3:env16:ks_has_br_stream>I;3:env11:ks_br_closeII>;"
    "3:env10:ks_br_stepIIIIII>I;5:goose10:format_f64IF>i;";

static void *span(void *active, U off, U count, U width) {
    uint8_t *base = NULL;
    U size = 0;
    wtime_aot_active_mem_data(active, &base, &size);
    if (!base || off > size || count > (size - off) / width || off % width)
        _exit(70);
    return base + off;
}
static void append(void *active, U control, const void *data, U size) {
    if (!size)
        return;
    U dest;
    uint8_t trap = 0;
    if (wtime_aot_active_reserve_v1(active, control, size, &dest, &trap))
        _exit(71);
    memcpy(span(active, dest, size, 1), data, size);
}
static double dbl(U bits) {
    double f;
    memcpy(&f, &bits, 8);
    return f;
}
static float single(U bits) {
    float f;
    memcpy(&f, &bits, 4);
    return f;
}
static U bits(double f) {
    U u;
    memcpy(&u, &f, 8);
    return u;
}
// Use the shortest precision which round-trips. Goose keeps a decimal
// point for integral floats and uses fixed notation for small exponents.
static int render(char buf[32], double d, int precision) {
    if (isnan(d)) {
        strcpy(buf, "nan");
        return 3;
    }
    if (isinf(d))
        return snprintf(buf, 32, "%g", d);
    int places = 0;
    for (; places < precision; places++) {
        snprintf(buf, 32, "%.*e", places, d);
        if (precision == 9) {
            if (strtof(buf, NULL) == (float)d)
                break;
        } else if (strtod(buf, NULL) == d)
            break;
    }
    int exponent = atoi(strchr(buf, 'e') + 1);
    if (exponent < -4 || (exponent >= 15 && exponent > places))
        return strlen(buf);
    places -= exponent;
    if (places < 1)
        places = 1;
    return snprintf(buf, 32, "%.*f", places, d);
}
static int argc_;
static char **argv_;
#define SLICE(type, i, width) ((type){span(active, a[i], a[i + 1], width), a[i + 1]})
#define B(i) SLICE(Bytes, i, 1)
#define C(i) SLICE(CodecArgs, i, 8)
static int host(void *user, void *active, uint32_t index, const U *a, size_t count, U *r) {
    (void)user;
    (void)count; // The constructor has already matched every signature.
    switch (index) {
    case 0:
    case 17:
    case 18: {
        FILE *out = stdout;
        if (index == 18)
            out = stderr;
        return fwrite(B(0).data, 1, a[1], out) != a[1];
    }
    case 1: printf("%ld", (I)a[0]); break;
    case 2: printf("%lu", a[0]); break;
    case 3:
    case 4: {
        char buf[32];
        if (index == 3)
            render(buf, dbl(a[0]), 17);
        else
            render(buf, single(a[0]), 9);
        fputs(buf, stdout);
        break;
    }
    case 5:
        if (a[0])
            fputs("true", stdout);
        else
            fputs("false", stdout);
        break;
    case 6: putchar('\n'); break;
    case 7:
        fwrite(B(0).data, 1, a[1], stderr);
        fprintf(stderr, " (line %lu)\n", a[2]);
        return 1;
    case 8: exit((int)a[0]);
    case 9: *r = ks_audio(C(0), B(2), B(4), B(6)); break;
    case 10: *r = ks_codec(C(0), B(2), B(4)); break;
    case 11: *r = ks_video(a[0], B(1), B(3), a[5], a[6]); break;
    case 12: *r = ks_clock_ticks(); break;
    case 13: {
        int e;
        *r = bits(frexp(dbl(a[0]), &e));
        memcpy(span(active, a[1], 4, 1), &e, 4);
        break;
    }
    case 14: *r = bits(ldexp(dbl(a[0]), (int)a[1])); break;
    case 15: {
        char path[4096];
        if (a[1] >= sizeof path || memchr(B(0).data, 0, a[1]))
            break;
        memcpy(path, B(0).data, a[1]);
        path[a[1]] = 0;
        FILE *f = fopen(path, "rb");
        if (!f)
            break;
        char buf[65536];
        size_t n;
        while ((n = fread(buf, 1, sizeof buf, f)))
            append(active, a[2], buf, n);
        *r = !ferror(f);
        fclose(f);
        break;
    }
    case 16: {
        char *line = NULL;
        size_t cap = 0;
        ssize_t n = getline(&line, &cap, stdin);
        if (n >= 0) {
            if (n && line[n - 1] == '\n')
                n--;
            if (n && line[n - 1] == '\r')
                n--;
            append(active, a[0], line, n);
            *r = 1;
        }
        free(line);
        break;
    }
    case 19: return fflush(stdout);
    case 20: *r = argc_; break;
    case 21:
        if (a[0] < (U)argc_)
            append(active, a[1], argv_[a[0]], strlen(argv_[a[0]]));
        break;
    case 22: {
        struct timespec now;
        if (clock_gettime(CLOCK_REALTIME, &now))
            return 1;
        *r = now.tv_sec * 1000000000ULL + now.tv_nsec;
        break;
    }
    case 23: return getrandom(r, 8, 0) != 8;
    case 24: *r = bits(fma(dbl(a[0]), dbl(a[1]), dbl(a[2]))); break;
    case 25: {
        float f = fmaf(single(a[0]), single(a[1]), single(a[2]));
        memcpy(r, &f, 4);
        break;
    }
    case 26: *r = bits(round(dbl(a[0]))); break;
    case 27: *r = ks_graphics(a[0], B(1), SLICE(Numbers, 3, 8), B(5), B(7), a[9]); break;
    case 28: *r = ks_has_brotli(); break;
    case 29: *r = ks_brotli(B(0), B(2)); break;
    case 30: *r = ks_prelude_size(); break;
    case 31: ks_prelude_slice(a[0], B(1)); break;
    case 32: ks_prelude_digest(B(0)); break;
    case 33: ks_prelude_release(a[0], a[1]); break;
    case 34: *r = ks_prelude_expand(a[0], a[1], B(2)); break;
    case 35: *r = ks_prelude_words(B(0), SLICE(Words, 2, 2)); break;
    case 36: *r = ks_has_br_stream(); break;
    case 37: ks_br_close(a[0], a[1]); break;
    case 38: *r = ks_br_step(C(0), B(2), B(4)); break;
    case 39: {
        char buf[32];
        int n = render(buf, dbl(a[1]), 17);
        if (n < 0 || n >= 32)
            return 1;
        memcpy(span(active, a[0], n, 1), buf, n);
        *r = n;
        break;
    }
    default: return 1;
    }
    return 0;
}
int main(int argc, char **argv) {
    argc_ = argc;
    argv_ = argv;
    uint8_t trap = 0;
    U result = 0;
    void *h = wtime_aot_new_typed_v1(NULL, host, 262144, &trap, imports, sizeof imports - 1);
    if (!h || wtime_aot_call_export(h, "_start", 6, 0, &result, &trap)) {
        fprintf(stderr, "engine trap %d\n", trap);
        return 70;
    }
    wtime_aot_drop(h);
    return 0;
}
