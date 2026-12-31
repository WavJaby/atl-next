// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: ldxp/stxp and casp of 16 bytes are atomic against every other guest access, plain 8- and 4-byte stores and 8-byte atomics into the same 16 bytes included.
// A host without a 16-byte atomic stops all other threads for it, or (-atl-cas16-lock) takes a lock hashed by the line: the program holds for both. The thread asleep in read() all along must not hold the stop up; a fault must end the stop or drop the lock.
// One owner per field: a = plain 8-byte stores, high half of b = plain 4-byte stores, low half of b = the stxp threads' counter. A stxp or casp that writes what it did not change writes a stale a or b back: the owner misses its own store.

#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define STEPPERS 3
#define SPINNERS 3
#define CASPERS 2
#define VIEW_STEPPERS 2

static struct {
    uint64_t a;
    uint32_t count, w4;
} cell __attribute__((aligned(16)));
static uint64_t pair[2] __attribute__((aligned(16))) = {0, ~0ull};
// casp counts the low half, both halves change; ldadd counts the high word of the second half
static uint64_t both[2] __attribute__((aligned(16)));
// one memfd page set mapped twice: view[0] and view[1]; a line at 0 and one 4096 bytes on
static uint64_t *view[2];
static _Atomic int stop, failures;
static _Atomic uint64_t steps, stores;
// successes on pair (its low half counts them, over all phases), ldadds, successes on both, same-value casps stored
static _Atomic uint64_t pairs, ldadds, boths, sames;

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

// ldaxp, then stlxp of the pair just loaded: a same-value step. Returns the status (0 = stored).
static inline uint32_t same_step(uint64_t *p, uint64_t *a, uint64_t *b) {
    uint64_t x, y;
    uint32_t f;
    __asm__ volatile("ldaxp %0, %1, [%3]\n stlxp %w2, %0, %1, [%3]"
                     : "=&r"(x), "=&r"(y), "=&r"(f) : "r"(p) : "memory");
    *a = x;
    *b = y;
    return f;
}

// ldaxp, a plain store of v into half, then stlxp of the loaded pair: must fail, the store stays.
static uint32_t moved(uint64_t *p, int half, uint64_t v) {
    uint64_t x, y;
    uint32_t f;
    __asm__ volatile("ldaxp %0, %1, [%3]\n str %4, [%5]\n stlxp %w2, %0, %1, [%3]"
                     : "=&r"(x), "=&r"(y), "=&r"(f) : "r"(p), "r"(v), "r"(p + half) : "memory");
    return f;
}

// caspal: expected {*a, *b}, new {na, nb}; true when it succeeded; *a, *b = the old pair.
static inline int casp(uint64_t *p, uint64_t *a, uint64_t *b, uint64_t na, uint64_t nb) {
    register uint64_t x0 __asm__("x0") = *a;
    register uint64_t x1 __asm__("x1") = *b;
    register uint64_t x2 __asm__("x2") = na;
    register uint64_t x3 __asm__("x3") = nb;
    __asm__ volatile(".arch_extension lse\n caspal x0, x1, x2, x3, [%4]"
                     : "+r"(x0), "+r"(x1) : "r"(x2), "r"(x3), "r"(p) : "memory");
    int ok = x0 == *a && x1 == *b;
    *a = x0;
    *b = x1;
    return ok;
}

static inline void load_pair(uint64_t *p, uint64_t *a, uint64_t *b) {
    __asm__ volatile("ldp %0, %1, [%2]" : "=&r"(*a), "=&r"(*b) : "r"(p) : "memory");
}

static inline void ldadd(uint64_t *p, uint64_t add) {
    uint64_t old;
    __asm__ volatile(".arch_extension lse\n ldaddal %1, %0, [%2]" : "=r"(old) : "r"(add), "r"(p) : "memory");
}

// One step of a line holding {x, ~x}, by stxp; true when stored. A stored pair that was not {x, ~x} is torn.
static inline int step_line(uint64_t *p, const char *torn) {
    uint64_t a, b, na, nb;
    uint32_t f;
    __asm__ volatile("ldaxp %0, %1, [%5]\n add %2, %0, #1\n mvn %3, %2\n stlxp %w4, %2, %3, [%5]"
                     : "=&r"(a), "=&r"(b), "=&r"(na), "=&r"(nb), "=&r"(f) : "r"(p) : "memory");
    if (!f && b != ~a)
        fail(torn, ~a, b);
    return !f;
}

// The same by casp, from a plain load of the pair (which may be torn: the casp then fails).
static inline void casp_pair(void) {
    uint64_t a, b;
    load_pair(pair, &a, &b);
    if (casp(pair, &a, &b, a + 1, ~(a + 1))) {
        pairs++;
        if (b != ~a)
            fail("a pair stored by casp was torn", ~a, b);
    }
}

static void *stepper(void *arg) {
    uint64_t n = 0;
    while (!stop) {
        n += add_hi(&cell.a, 1);
        // pair: {x, ~x}, moved on as a whole
        if (step_line(pair, "a stored pair was torn"))
            pairs++;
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

static void *pair_casper(void *arg) {
    while (!stop)
        casp_pair();
    return arg;
}

// On cell, beside the plain stores: a casp that never matches and a casp of the current value. Neither may write.
static void *idle_casper(void *arg) {
    uint64_t n = 0;
    while (!stop) {
        uint64_t a = ~0ull, b = ~0ull;
        if (casp(&cell.a, &a, &b, 1, 1))
            fail("a casp with a pair never stored succeeded", 0, 1);
        load_pair(&cell.a, &a, &b);
        n += casp(&cell.a, &a, &b, a, b);
    }
    sames += n;
    return arg;
}

// Both halves of both change: low half the casp counter, low word of the high half moves with it; its high word belongs to ldadd.
static void *both_casper(void *arg) {
    uint64_t n = 0;
    while (!stop) {
        uint64_t a, b;
        load_pair(both, &a, &b);
        n += casp(both, &a, &b, a + 1, (b & ~0xffffffffull) | (uint32_t)(b + 1));
    }
    boths += n;
    return arg;
}

static void *adder(void *arg) {
    uint64_t n = 0;
    for (; !stop; n++)
        ldadd(&both[1], 1ull << 32);
    ldadds += n;
    return arg;
}

// Successes on the two lines of the views: low half of view[0] at 0, at 4096 bytes.
static _Atomic uint64_t near_steps, far_steps;

static void *view_stepper(void *arg) {
    uint64_t *p = view[(uintptr_t)arg];
    uint64_t n = 0;
    while (!stop)
        n += step_line(p, "a pair stored through a second mapping was torn");
    near_steps += n;
    return arg;
}

static void *far_stepper(void *arg) {
    uint64_t n = 0;
    while (!stop)
        n += step_line(view[0] + 512, "a pair 4096 bytes on was torn");
    far_steps += n;
    return arg;
}

// A casp on the line of pair from a signal handler; the storm signals the stxp steppers.
static void on_usr1(int sig) {
    (void)sig;
    casp_pair();
}

static pthread_t stepper_threads[STEPPERS];
static void *storm(void *arg) {
    for (unsigned i = 0; !stop; i++) {
        pthread_kill(stepper_threads[i % STEPPERS], SIGUSR1);
        usleep(100);
    }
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
    ro += ((uintptr_t)pair & 4095) / sizeof *ro;
    while (!stop) {
        if (sigsetjmp(out, 1) == 0) {
            if (add_hi(ro, 1))
                fail("a store into a read-only page", 0, 1);
        }
        usleep(500);
    }
    return arg;
}

// The line rows() hands the lock on to: page offset 0, as the read-only line.
static uint64_t next_line[2] __attribute__((aligned(4096)));

static void *take_next(void *arg) {
    uint64_t a = 0, b = 0;
    if (!casp(next_line, &a, &b, 0, 0))
        fail("casp after a fault", 0, a);
    return arg;
}

// One faulting op into the read-only line; another thread then gets the same lock.
static void must_fault(const char *what, int op, uint64_t *ro) {
    uint64_t a = op == 1, b = op == 1;
    if (sigsetjmp(out, 1) == 0) {
        if (op == 0)
            same_step(ro, &a, &b);
        else
            casp(ro, &a, &b, a, b);
        fail(what, 0, 1);
    }
    pthread_t t;
    pthread_create(&t, 0, take_next, 0);
    pthread_join(t, 0);
}

// No racing store: what stores and what does not, and the faults of those that write nothing. Runs after a thread was made: from then on the helper is in use.
static void rows(void) {
    static uint64_t solo[2] __attribute__((aligned(16)));
    uint64_t a, b;
    uint32_t s;

    solo[0] = 5;
    solo[1] = 7;
    s = same_step(solo, &a, &b);
    if (s || a != 5 || b != 7 || solo[0] != 5 || solo[1] != 7)
        fail("same-value step did not store", 0, s);
    for (int half = 0; half < 2; half++) {
        solo[0] = 5;
        solo[1] = 7;
        s = moved(solo, half, 9);
        if (s != 1 || solo[half] != 9 || solo[!half] != (half ? 5 : 7))
            fail("stxp over a moved half stored", 1, s);
    }
    solo[0] = 5;
    solo[1] = 7;
    a = 5;
    b = 8;
    if (casp(solo, &a, &b, 1, 2) || a != 5 || b != 7 || solo[0] != 5 || solo[1] != 7)
        fail("casp with a mismatch in the high half stored", 5, solo[0]);
    a = 4;
    b = 7;
    if (casp(solo, &a, &b, 1, 2) || a != 5 || b != 7 || solo[0] != 5 || solo[1] != 7)
        fail("casp with a mismatch in the low half stored", 5, solo[0]);
    if (!casp(solo, &a, &b, 5, 2) || solo[0] != 5 || solo[1] != 2)
        fail("casp of the high half", 2, solo[1]);
    a = 5;
    b = 2;
    if (!casp(solo, &a, &b, 1, 2) || solo[0] != 1 || solo[1] != 2)
        fail("casp of the low half", 1, solo[0]);

    uint64_t *ro = mmap(0, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    must_fault("a same-value stxp into a read-only page did not fault", 0, ro);
    must_fault("a failing casp into a read-only page did not fault", 1, ro);
    must_fault("a same-value casp into a read-only page did not fault", 2, ro);
}

static void phase(const char *name, int ms) {
    static void *(*const run[])(void *) = {store8, store4, sleeper, faulter};
    pthread_t t[4 + STEPPERS + SPINNERS + CASPERS + 1 + CASPERS + 1 + 2 * VIEW_STEPPERS + 1], st;
    int n = 0;
    cell.a = cell.count = cell.w4 = 0;
    both[0] = both[1] = 0;
    view[0][0] = view[0][512] = 0;
    view[0][1] = view[0][513] = ~0ull;
    stop = 0;
    steps = stores = ldadds = boths = sames = near_steps = far_steps = 0;
    if (pipe(gate))
        abort();
    for (int i = 0; i < 4; i++)
        pthread_create(&t[n++], 0, run[i], 0);
    for (int i = 0; i < STEPPERS; i++) {
        pthread_create(&t[n], 0, stepper, 0);
        stepper_threads[i] = t[n++];
    }
    for (int i = 0; i < SPINNERS; i++)
        pthread_create(&t[n++], 0, spinner, 0);
    for (int i = 0; i < CASPERS; i++)
        pthread_create(&t[n++], 0, pair_casper, 0);
    pthread_create(&t[n++], 0, idle_casper, 0);
    for (int i = 0; i < CASPERS; i++)
        pthread_create(&t[n++], 0, both_casper, 0);
    pthread_create(&t[n++], 0, adder, 0);
    for (uintptr_t i = 0; i < 2 * VIEW_STEPPERS; i++)
        pthread_create(&t[n++], 0, view_stepper, (void *)(i & 1));
    pthread_create(&t[n++], 0, far_stepper, 0);
    pthread_create(&st, 0, storm, 0);
    usleep(ms * 1000);
    stop = 1;
    // the storm first: it signals the steppers, which must not be joined yet
    pthread_join(st, 0);
    // the sleeper is still in read(): the others must end without it
    for (int i = 0; i < n; i++)
        if (i != 2)
            pthread_join(t[i], 0);
    if (write(gate[1], "x", 1) != 1)
        abort();
    pthread_join(t[2], 0);
    if (cell.count != (uint32_t)steps)
        fail("stxp count", steps, cell.count);
    if (pair[0] != pairs || pair[1] != ~pair[0])
        fail("pair count", pairs, pair[0]);
    if (both[0] != boths)
        fail("casp count", boths, both[0]);
    if (both[1] >> 32 != (uint32_t)ldadds)
        fail("ldadd count", ldadds, both[1] >> 32);
    if (view[1][0] != near_steps || view[1][1] != ~view[1][0])
        fail("count through two mappings", near_steps, view[1][0]);
    if (view[1][512] != far_steps)
        fail("count 4096 bytes on", far_steps, view[1][512]);
    uint64_t least = steps;
    const uint64_t others[] = {stores, pairs, ldadds, boths, sames, near_steps, far_steps};
    for (int i = 0; i < 7; i++)
        least = others[i] < least ? others[i] : least;
    if (least < 100)
        fail("too few accesses to meet", 100, least);
    printf("%s: %llu pairs, %llu plain stores\n", name, (unsigned long long)steps, (unsigned long long)stores);
}

int main(int argc, char **argv) {
    int ms = argc > 1 ? atoi(argv[1]) : 3000;
    cpu_set_t two;
    struct sigaction sa = {.sa_handler = on_segv};
    sigaction(SIGSEGV, &sa, 0);
    struct sigaction usr = {.sa_handler = on_usr1, .sa_flags = SA_RESTART};
    sigaction(SIGUSR1, &usr, 0);
    int fd = syscall(SYS_memfd_create, "views", 0);
    if (fd < 0 || ftruncate(fd, 8192))
        abort();
    for (int i = 0; i < 2; i++)
        view[i] = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    setvbuf(stdout, 0, _IOLBF, 0);
    pthread_t first;
    pthread_create(&first, 0, take_next, 0);
    pthread_join(first, 0);
    rows();
    printf(failures ? "rows: FAIL\n" : "rows: ok\n");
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
