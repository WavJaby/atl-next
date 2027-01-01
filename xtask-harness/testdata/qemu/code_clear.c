// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest program of the `-atl-code-clear` check (qemu_gate.rs code_clear): many blocks, quiet, many again, quiet again.
// Every function is its own block and answers its own number, so calls after a clear prove the retranslated code.
// Markers on stderr place the engine's clear line. Usage: code-clear LOAD_FUNCTIONS
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>

#define THREADS 4
// each longer than the gate's span: a span that held the end of the load is not quiet, the next one is
#define PAUSES 4
#define PAUSE_US 700000

typedef uint32_t (*fn)(void);

static uint32_t *code;
static unsigned first, count;

static void *call_all(void *failed)
{
    for (unsigned i = first; i < first + count; i++) {
        if (((fn)(code + 2 * i))() != i) {
            *(int *)failed = 1;
        }
    }
    return NULL;
}

// THREADS threads translate (or run) the same functions at once
static int run(unsigned from, unsigned n)
{
    pthread_t t[THREADS];
    int failed = 0;

    first = from;
    count = n;
    for (int i = 0; i < THREADS; i++) {
        if (pthread_create(&t[i], NULL, call_all, &failed)) {
            return 1;
        }
    }
    for (int i = 0; i < THREADS; i++) {
        pthread_join(t[i], NULL);
    }
    return failed;
}

// a few new blocks after each pause: the translations that end a span
static int quiet(unsigned from)
{
    for (unsigned i = 0; i < PAUSES; i++) {
        usleep(PAUSE_US);
        if (run(from + i, 1)) {
            return 1;
        }
    }
    return 0;
}

static void mark(const char *text, size_t len)
{
    if (write(2, text, len) != (ssize_t)len) {
        _exit(3);
    }
}
#define MARK(s) mark(s "\n", sizeof(s))

int main(int argc, char **argv)
{
    unsigned load = argc > 1 ? strtoul(argv[1], NULL, 10) : 0;
    unsigned total = 2 * load + 2 * PAUSES;
    size_t bytes = (size_t)total * 8;

    if (!load || load > 0x8000) {
        return 2;
    }
    code = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (code == MAP_FAILED) {
        return 2;
    }
    for (unsigned i = 0; i < total; i++) {
        code[2 * i] = 0x52800000u | (i & 0xffff) << 5; // movz w0, #i
        code[2 * i + 1] = 0xd65f03c0u;                 // ret
    }
    __builtin___clear_cache((char *)code, (char *)code + bytes);
    if (mprotect(code, bytes, PROT_READ | PROT_EXEC)) {
        return 2;
    }

    MARK("load");
    if (run(0, load)) {
        return 1;
    }
    MARK("quiet");
    if (quiet(load)) {
        return 1;
    }
    MARK("play");
    // the old functions again, then as many new ones
    if (run(0, load + PAUSES) || run(load + PAUSES, load) || quiet(2 * load + PAUSES)) {
        return 1;
    }
    MARK("end");
    puts("code-clear: ok");
    return 0;
}
