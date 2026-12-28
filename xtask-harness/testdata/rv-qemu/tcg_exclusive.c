// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: ldxp/stxp of 16 bytes is atomic against every other guest access, plain 8- and 4-byte stores into the same 16 bytes included.
// A host without a 16-byte atomic stops all other threads for it. The thread asleep in read() all along must not hold that stop up; a store that faults must end it.
// One owner per field: a = plain 8-byte stores, high half of b = plain 4-byte stores, low half of b = the stxp threads' counter. A stxp that is not atomic writes a stale a or b back: the owner misses its own store.

#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define STEPPERS 3
#define SPINNERS 3

static struct {
    uint64_t a;
    uint32_t count, w4;
} cell __attribute__((aligned(16)));
static uint64_t pair[2] __attribute__((aligned(16))) = {0, ~0ull};
static _Atomic int stop, failures;
static _Atomic uint64_t steps, stores;

static void fail(const char *what, uint64_t want, uint64_t got) {
    if (failures++ < 5)
        printf("FAIL: %s: want %#llx, got %#llx\n", what, (unsigned long long)want, (unsigned long long)got);
}

// One attempt; true when stored.
static inline int add_hi(uint64_t *p, uint64_t add) {
    uint64_t a, b;
    uint32_t f;
    __asm__ volatile("ldaxp %0, %1, [%3]\n add %1, %1, %4\n stlxp %w2, %0, %1, [%3]"
                     : "=&r"(a), "=&r"(b), "=&r"(f) : "r"(p), "r"(add) : "memory");
    return !f;
}

static void *stepper(void *arg) {
    uint64_t n = 0;
    while (!stop) {
        n += add_hi(&cell.a, 1);
        // pair: {x, ~x}, moved on as a whole
        uint64_t a, b, na, nb;
        uint32_t f;
        __asm__ volatile("ldaxp %0, %1, [%5]\n add %2, %0, #1\n mvn %3, %2\n stlxp %w4, %2, %3, [%5]"
                         : "=&r"(a), "=&r"(b), "=&r"(na), "=&r"(nb), "=&r"(f) : "r"(pair) : "memory");
        if (!f && b != ~a)
            fail("a stored pair was torn", ~a, b);
    }
    steps += n;
    return arg;
}

static void *store8(void *arg) {
    uint64_t v = 0;
    while (!stop) {
        __atomic_store_n(&cell.a, ++v, __ATOMIC_RELAXED);
        for (int i = 0; i < 20; i++) {
            uint64_t got = __atomic_load_n(&cell.a, __ATOMIC_RELAXED);
            if (got != v) {
                fail("8-byte store lost", v, got);
                break;
            }
        }
    }
    stores += v;
    return arg;
}

static void *store4(void *arg) {
    uint32_t v = 0;
    while (!stop) {
        __atomic_store_n(&cell.w4, ++v, __ATOMIC_RELAXED);
        for (int i = 0; i < 20; i++) {
            uint32_t got = __atomic_load_n(&cell.w4, __ATOMIC_RELAXED);
            if (got != v) {
                fail("4-byte store lost", v, got);
                break;
            }
        }
    }
    stores += v;
    return arg;
}

static void *spinner(void *arg) {
    while (!stop)
        for (int i = 0; i < 100; i++)
            __asm__ volatile("nop");
    return arg;
}

static int gate[2];
static void *sleeper(void *arg) {
    char c;
    if (read(gate[0], &c, 1) != 1)
        fail("read", 1, 0);
    return arg;
}

static sigjmp_buf out;
static void on_segv(int sig) { siglongjmp(out, sig); }

// The store of a pair into a read-only page faults with the others stopped.
static void *faulter(void *arg) {
    uint64_t *ro = mmap(0, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    while (!stop) {
        if (sigsetjmp(out, 1) == 0) {
            if (add_hi(ro, 1))
                fail("a store into a read-only page", 0, 1);
        }
        usleep(500);
    }
    return arg;
}

static void phase(const char *name, int ms) {
    static void *(*const run[])(void *) = {store8, store4, sleeper, faulter};
    pthread_t t[4 + STEPPERS + SPINNERS];
    int n = 0;
    cell.a = cell.count = cell.w4 = 0;
    stop = 0;
    steps = stores = 0;
    if (pipe(gate))
        abort();
    for (int i = 0; i < 4; i++)
        pthread_create(&t[n++], 0, run[i], 0);
    for (int i = 0; i < STEPPERS; i++)
        pthread_create(&t[n++], 0, stepper, 0);
    for (int i = 0; i < SPINNERS; i++)
        pthread_create(&t[n++], 0, spinner, 0);
    usleep(ms * 1000);
    stop = 1;
    // the sleeper is still in read(): the others must end without it
    for (int i = 0; i < n; i++)
        if (i != 2)
            pthread_join(t[i], 0);
    if (write(gate[1], "x", 1) != 1)
        abort();
    pthread_join(t[2], 0);
    if (cell.count != (uint32_t)steps)
        fail("stxp count", steps, cell.count);
    if (steps < 100 || stores < 100)
        fail("too few accesses to meet", 100, steps < stores ? steps : stores);
    printf("%s: %llu pairs, %llu plain stores\n", name, (unsigned long long)steps, (unsigned long long)stores);
}

int main(int argc, char **argv) {
    int ms = argc > 1 ? atoi(argv[1]) : 3000;
    cpu_set_t two;
    struct sigaction sa = {.sa_handler = on_segv};
    sigaction(SIGSEGV, &sa, 0);
    setvbuf(stdout, 0, _IOLBF, 0);
    phase("all cores", ms);
    // more threads than cores: a thread waited for is often not on a core
    if (sched_getaffinity(0, sizeof two, &two) == 0) {
        for (int i = 0, kept = 0; i < CPU_SETSIZE; i++)
            if (CPU_ISSET(i, &two) && ++kept > 2)
                CPU_CLR(i, &two);
        sched_setaffinity(0, sizeof two, &two);
    }
    phase("two cores", ms);
    printf(failures ? "exclusive: FAIL\n" : "exclusive: ok\n");
    return failures != 0;
}
