// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest program of the QEMU gate (xtask-harness/src/qemu_gate.rs), aarch64 only: static bionic, built by the NDK clang.
// Translated code must follow the guest's page permissions and contents: a page that lost exec, was unmapped or remapped, or was rewritten must not run from a cached translation (patch 0009 relies on page_set_flags invalidating the TBs of such a page).
// Prints "tbinval: ok" or "tbinval: FAIL <step>" and exits 0 / 1.
#define _GNU_SOURCE
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#if !defined(__aarch64__)
#error "tbinval.c: aarch64 instruction words"
#endif

typedef int (*fn_t)(void);

static sigjmp_buf env;
static volatile uintptr_t fault_addr;
static long pg;

static void on_segv(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)uc;
    fault_addr = (uintptr_t)si->si_addr;
    siglongjmp(env, 1);
}

// mov w0, #n (n < 65536)
static uint32_t mov_w0(uint32_t n) { return 0x52800000u | (n << 5); }
#define RET 0xd65f03c0u
#define NOP 0xd503201fu

static void emit(void *at, const uint32_t *w, int n) {
    memcpy(at, w, 4 * n);
    __builtin___clear_cache((char *)at, (char *)at + 4 * n);
}

static void emit_ret_n(void *at, uint32_t n) {
    uint32_t w[2] = {mov_w0(n), RET};
    emit(at, w, 2);
}

// 1: ran and *out holds the result; 0: faulted, fault_addr holds si_addr
static int try_call(void *p, int *out) {
    fault_addr = 0;
    if (sigsetjmp(env, 1)) {
        return 0;
    }
    *out = ((fn_t)p)();
    return 1;
}

static int failed;
#define CHECK(cond, step)                                  \
    do {                                                   \
        if (!(cond)) {                                     \
            printf("tbinval: FAIL %s (line %d)\n", step, __LINE__); \
            failed = 1;                                    \
            return;                                        \
        }                                                  \
    } while (0)

static void *map(void *at, size_t len, int prot) {
    void *p = mmap(at, len, prot, MAP_PRIVATE | MAP_ANONYMOUS | (at ? MAP_FIXED : 0), -1, 0);
    return p == MAP_FAILED ? NULL : p;
}

static void hot(void *p, int want, const char *step) {
    int r = 0;
    for (int i = 0; i < 3000; i++) {
        if (!try_call(p, &r) || r != want) {
            printf("tbinval: FAIL %s: hot call %d (line %d)\n", step, i, __LINE__);
            failed = 1;
            return;
        }
    }
}

// exec removed (PROT_NONE, PROT_READ, PROT_READ|PROT_WRITE), restored, then unmapped
static void exec_removal(void) {
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    emit_ret_n(p, 42);
    CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC), "rx");
    hot(p, 42, "rx");
    if (failed) return;
    static const int prots[] = {PROT_NONE, PROT_READ, PROT_READ | PROT_WRITE};
    for (int i = 0; i < 3; i++) {
        int r = 0;
        CHECK(!mprotect(p, pg, prots[i]), "drop exec");
        CHECK(!try_call(p, &r), "call after exec removed faulted");
        CHECK(fault_addr == (uintptr_t)p, "fault address of the page");
        CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC), "rx again");
        hot(p, 42, "exec restored");
        if (failed) return;
    }
    int r = 0;
    CHECK(!munmap(p, pg), "munmap");
    CHECK(!try_call(p, &r), "call after munmap faulted");
    CHECK(fault_addr == (uintptr_t)p, "fault address after munmap");
}

// a pc that was never executable
static void never_exec(void) {
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    emit_ret_n(p, 5);
    int r = 0;
    CHECK(!try_call(p, &r), "call into a non-exec page faulted");
    CHECK(fault_addr == (uintptr_t)p, "fault address of the non-exec page");
}

// new code at the same address: remap and rewrite
static void same_address(void) {
    char *a = map(NULL, pg, PROT_READ | PROT_WRITE | PROT_EXEC);
    CHECK(a, "map rwx");
    emit_ret_n(a, 1);
    hot(a, 1, "rwx v1");
    if (failed) return;
    // rewrite in place (self-modifying code)
    emit_ret_n(a, 2);
    hot(a, 2, "rwx rewritten");
    if (failed) return;
    // remap over it: new anonymous page, same address
    CHECK(map(a, pg, PROT_READ | PROT_WRITE), "remap fixed");
    emit_ret_n(a, 3);
    CHECK(!mprotect(a, pg, PROT_READ | PROT_EXEC), "rx");
    hot(a, 3, "remapped");
    if (failed) return;
    // rewrite through mprotect(RW) -> RX
    CHECK(!mprotect(a, pg, PROT_READ | PROT_WRITE), "rw");
    emit_ret_n(a, 4);
    CHECK(!mprotect(a, pg, PROT_READ | PROT_EXEC), "rx");
    hot(a, 4, "rewritten under rw");
    if (failed) return;
    // unmap, then map the address as plain data: no stale code
    CHECK(!munmap(a, pg), "munmap");
    CHECK(map(a, pg, PROT_READ | PROT_WRITE), "map data");
    int r = 0;
    CHECK(!try_call(a, &r), "call into data at a former code address faulted");
    CHECK(fault_addr == (uintptr_t)a, "fault address at the former code address");
}

// a block that runs across a page end: the second page losing exec must fault at its first byte
static void two_page_block(void) {
    char *p = map(NULL, 2 * pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    uint32_t w[3] = {mov_w0(7), NOP, RET};
    emit(p + pg - 8, w, 3);
    CHECK(!mprotect(p, 2 * pg, PROT_READ | PROT_EXEC), "rx");
    hot(p + pg - 8, 7, "two-page block");
    if (failed) return;
    int r = 0;
    CHECK(!mprotect(p + pg, pg, PROT_NONE), "second page none");
    CHECK(!try_call(p + pg - 8, &r), "block over a non-exec second page faulted");
    CHECK(fault_addr == (uintptr_t)(p + pg), "fault address of the second page");
    CHECK(!mprotect(p + pg, pg, PROT_READ | PROT_EXEC), "second page rx");
    hot(p + pg - 8, 7, "two-page block restored");
}

int main(void) {
    pg = sysconf(_SC_PAGESIZE);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_segv;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSEGV, &sa, NULL)) {
        printf("tbinval: FAIL sigaction\n");
        return 1;
    }
    exec_removal();
    if (!failed) never_exec();
    if (!failed) same_address();
    if (!failed) two_page_block();
    if (failed) {
        return 1;
    }
    printf("tbinval: ok\n");
    return 0;
}
