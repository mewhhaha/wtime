#include <assert.h>
#include <stdint.h>
#include <string.h>

// The wrappers expose the JIT helper conventions to C. In particular,
// Xmm15 carries the vector fill value and R11d carries checked-helper traps.
typedef union {
    uint64_t words[2];
    uint8_t bytes[16];
} Pattern;

extern void *raw_fill(void *, uint32_t, uint64_t, uint32_t, const Pattern *);
extern uint32_t fill(void *, uint32_t, uint64_t, uint32_t, uint32_t, const Pattern *);
extern uint32_t copy(void *, uint32_t, const void *, uint32_t, uint32_t, uint32_t);
extern uint32_t probe(void *, uint64_t, uint64_t *, uint64_t *);

enum { HEADER = 8, MAX_LEN = 132, ARENA = HEADER + MAX_LEN * 16 + 32 };

static void set_len(uint8_t *array, uint32_t len) {
    memcpy(array + 4, &len, sizeof(len));
}

static void test_fill(unsigned width) {
    const Pattern patterns[] = {
        {{0, 0}},
        {{UINT64_C(0xfedcba981234abcd), UINT64_C(0x1020304050607080)}},
    };
    for (unsigned len = 0; len <= 35; len++) {
        for (unsigned i = 0; i < 2; i++) {
            const Pattern *p = &patterns[i];
            uint8_t arena[ARENA], expected[ARENA];
            uint8_t *arr = arena + 8;
            memset(arena, 0xa5, sizeof(arena));
            set_len(arr, len);
            memcpy(expected, arena, sizeof(arena));
            for (unsigned j = 0; j < len; j++)
                memcpy(expected + 8 + HEADER + j * width, p->bytes, width);
            assert(raw_fill(arr, len, p->words[0], width, p) == arr);
            assert(memcmp(arena, expected, sizeof(arena)) == 0);

            for (unsigned off = 1; off <= 4; off++) {
                memset(arena, 0x5a, sizeof(arena));
                set_len(arr, off + len + 1);
                memcpy(expected, arena, sizeof(arena));
                for (unsigned j = 0; j < len; j++)
                    memcpy(expected + 8 + HEADER + (off + j) * width, p->bytes, width);
                assert(fill(arr, off, p->words[0], len, width, p) == 0);
                assert(memcmp(arena, expected, sizeof(arena)) == 0);
                // Zero length at the end is valid, and one past the end is not.
                assert(fill(arr, off + len + 1, p->words[0], 0, width, p) == 0);
                assert(fill(arr, off + len + 2, p->words[0], 0, width, p) != 0);
                assert(fill(arr, off, p->words[0], len + 2, width, p) != 0);
                assert(fill(arr, UINT32_MAX, p->words[0], 2, width, p) != 0);
                assert(fill(NULL, off, p->words[0], 0, width, p) != 0);
                assert(memcmp(arena, expected, sizeof(arena)) == 0);
            }
        }
    }
}

static void test_copy(unsigned width) {
    uint8_t arena[2 * ARENA], expected[2 * ARENA];
    // Two objects in one arena establish actual address order. Within a single
    // object we also exercise adjacent ranges and multiple overlap distances.
    const unsigned start[] = {8, ARENA + 8};
    for (unsigned len = 0; len <= 65; len++) {
        const unsigned cases[][4] = {
            {1, 1, 0, 2}, {0, 2, 1, 1},
            {0, 1, 0, 1},
            {0, 1, 0, 2}, {0, 2, 0, 1},
            {0, 1, 0, 4}, {0, 4, 0, 1},
            {0, 1, 0, 1 + len}, {0, 1 + len, 0, 1},
            {0, MAX_LEN - len, 1, MAX_LEN - len},
        };
        for (unsigned k = 0; k < sizeof(cases) / sizeof(*cases); k++) {
            const unsigned *c = cases[k];
            const unsigned dst = start[c[0]], src = start[c[2]];
            for (unsigned j = 0; j < sizeof(arena); j++)
                arena[j] = (uint8_t)(j ^ (j >> 8));
            set_len(arena + start[0], MAX_LEN);
            set_len(arena + start[1], MAX_LEN);
            memcpy(expected, arena, sizeof(arena));
            memmove(expected + dst + HEADER + c[1] * width,
                    expected + src + HEADER + c[3] * width, len * width);
            assert(copy(arena + dst, c[1], arena + src, c[3], len, width) == 0);
            assert(memcmp(arena, expected, sizeof(arena)) == 0);

            assert(copy(arena + dst, MAX_LEN, arena + src, 0, 1, width) != 0);
            assert(copy(arena + dst, 0, arena + src, MAX_LEN, 1, width) != 0);
            assert(copy(arena + dst, UINT32_MAX, arena + src, 0, 2, width) != 0);
            assert(copy(arena + dst, 0, arena + src, UINT32_MAX, 2, width) != 0);
            assert(copy(NULL, 0, arena + src, 0, 0, width) != 0);
            assert(copy(arena + dst, 0, NULL, 0, 0, width) != 0);
            assert(memcmp(arena, expected, sizeof(arena)) == 0);
        }
    }
}

int main(void) {
    for (unsigned width = 1; width <= 16; width *= 2) {
        test_fill(width);
        test_copy(width);
    }
    const struct {
        uint64_t cursor, limit, request, want_cursor;
        uint32_t want_flags;
    } cases[] = {
        {0x1000, 0x1028, 24, 0x1018, 0},
        {0x1000, 0x1018, 24, 0x1018, 0},
        {0x1000, 0x1010, 24, 0x1000, 1},
        {UINT64_MAX - 7, UINT64_MAX, 8, UINT64_MAX - 7, 3},
    };
    for (unsigned i = 0; i < sizeof(cases) / sizeof(*cases); i++) {
        uint64_t ctx[32] = {0}, store[] = {cases[i].cursor, cases[i].limit};
        uint64_t r10 = 0, xmm14 = 0;
        ctx[144 / 8] = (uintptr_t)store;
        uint32_t flags = probe(ctx, cases[i].request, &r10, &xmm14);
        assert((flags & 1) == (cases[i].want_flags & 1));
        if (flags & 1) assert(flags == cases[i].want_flags);
        assert(store[0] == cases[i].want_cursor);
        assert(r10 == (cases[i].want_flags ? cases[i].request : cases[i].cursor));
        if (!cases[i].want_flags) assert(xmm14 == cases[i].cursor);
    }
}
