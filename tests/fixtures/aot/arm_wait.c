// Exercise the Linux ARM64 resident callbacks without requiring a second
// guest instance. Access the queue only under its normal lock.
#include <assert.h>
#include <pthread.h>
#include <stdint.h>
#include <stdatomic.h>
#include <stdio.h>
#include <unistd.h>

struct queue {
    _Atomic uint32_t lock;
    uint32_t reserved;
    void *head, *tail;
};
struct frame {
    unsigned char reserved[432];
    struct queue *queue;
};
extern uint32_t store_wait(struct frame *, uint64_t *, uint64_t, int64_t, uint32_t);
extern uint32_t store_notify(struct frame *, uint64_t *, uint32_t);

static struct queue queue;
static struct frame owner = {.queue = &queue}, peer = {.queue = &queue};
static uint64_t value = UINT64_C(0x100000005), other;
static _Atomic unsigned returned;

static void *waiter(void *arg) {
    unsigned wide = (uintptr_t)arg;
    uint64_t expected = wide ? value : (uint32_t)value;
    assert(store_wait(&owner, &value, expected, -1, wide) == 0);
    atomic_fetch_or(&returned, 1u << wide);
    return NULL;
}

static void await_count(unsigned count) {
    for (;;) {
        if (!atomic_exchange_explicit(&queue.lock, 1, memory_order_acquire)) {
            unsigned n = !queue.head ? 0 : queue.head == queue.tail ? 1 : 2;
            atomic_store_explicit(&queue.lock, 0, memory_order_release);
            if (n == count) return;
        }
        usleep(1000);
    }
}

int main(void) {
    alarm(15);
    pthread_t a, b;
    for (unsigned first = 0; first < 2; ++first) {
        returned = 0;
        assert(store_wait(&owner, &value, 5, 0, 1) == 1);
        assert(store_wait(&owner, &value, 5, 0, 0) == 2);
        assert(!pthread_create(&a, NULL, waiter, (void *)(uintptr_t)first));
        await_count(1);
        assert(store_wait(&peer, &value, value, 1000000, 1) == 2);
        await_count(1);
        assert(!pthread_create(&b, NULL, waiter, (void *)(uintptr_t)!first));
        await_count(2);
        assert(store_notify(&peer, &other, 2) == 0);
        assert(store_notify(&peer, &value, 0) == 0);
        assert(store_notify(&peer, &value, 1) == 1);
        assert(!pthread_join(a, NULL));
        assert(returned == (1u << first));
        assert(store_notify(&peer, &value, UINT32_MAX) == 1);
        assert(!pthread_join(b, NULL));
        assert(returned == 3);
        await_count(0);
        assert(store_notify(&peer, &value, 1) == 0);
    }
    puts("ARM64 mixed-width FIFO wait, timeout, notification and reuse passed");
}
