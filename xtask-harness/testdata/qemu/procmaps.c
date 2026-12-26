// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest program of the QEMU gate (xtask-harness/src/qemu_gate.rs), aarch64 only: static bionic, run at -B 0.
// /proc/self/maps is the kernel's list of the process's mappings, with the permissions the guest asked for. The host maps guest code without x, and drops w from a page whose code it translated: neither may show.
// Expected values: mmap(2) / mprotect(2) arguments of this file and proc(5), never the emulator's state.
#include <fcntl.h>
#include <linux/magic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/vfs.h>
#include <unistd.h>

#ifndef PR_SET_VMA
#define PR_SET_VMA 0x53564d41
#define PR_SET_VMA_ANON_NAME 0
#endif

static int failed;

static void check(int ok, const char *what, const char *got) {
    if (!ok) {
        printf("procmaps: FAIL %s: %s\n", what, got);
        failed = 1;
    }
}

// The line of `path` covering `addr`, read `step` bytes at a time (a reader's buffer splits lines anywhere); "" when none.
static const char *line_of(const char *path, uintptr_t addr, size_t step) {
    static char line[1024];
    char buf[4096];
    size_t len = 0;
    ssize_t n;
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    while (fd >= 0 && (n = read(fd, buf, step)) > 0) {
        for (ssize_t i = 0; i < n; i++) {
            unsigned long start, end;
            if (buf[i] != '\n') {
                if (len < sizeof line - 1) {
                    line[len++] = buf[i];
                }
                continue;
            }
            line[len] = 0;
            len = 0;
            if (sscanf(line, "%lx-%lx", &start, &end) == 2 && addr >= start && addr < end) {
                close(fd);
                return line;
            }
        }
    }
    close(fd);
    return "";
}

static void perms(const char *what, const char *path, const void *addr, size_t step, const char *want) {
    const char *line = line_of(path, (uintptr_t)addr, step);
    const char *p = strchr(line, ' ');
    check(p && !strncmp(p + 1, want, 4), what, line);
}

int main(void) {
    static const char maps[] = "/proc/self/maps";
    const size_t page = (size_t)sysconf(_SC_PAGESIZE);
    // the process as /proc counts it: a pid namespace without its own /proc makes getpid() another number
    char me[32] = "", thread[64] = "", path[128];
    check(readlink("/proc/self", me, sizeof me - 1) > 0 && readlink("/proc/thread-self", thread, sizeof thread - 1) > 0, "proc links", me);

    // the program's own code, by every name of the file and with a buffer shorter than a line
    perms("own code", maps, (void *)main, 4096, "r-xp");
    perms("own code, 7-byte reads", maps, (void *)main, 7, "r-xp");
    snprintf(path, sizeof path, "/proc/%s/maps", me);
    perms("own code by pid", path, (void *)main, 4096, "r-xp");
    snprintf(path, sizeof path, "/proc/%s/maps", thread);
    perms("own code by task", path, (void *)main, 4096, "r-xp");

    // one mapping, three permissions: the host sees r on all three pages, so its kernel lists one mapping
    char *m = mmap(0, 3 * page, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    mprotect(m + page, page, PROT_READ | PROT_EXEC);
    perms("page before code", maps, m, 4096, "r--p");
    perms("code page", maps, m + page, 4096, "r-xp");
    perms("page after code", maps, m + 2 * page, 4096, "r--p");
    mprotect(m + page, page, PROT_EXEC);
    perms("execute-only page", maps, m + page, 4096, "--xp");

    // code that ran stays writable for the guest
    uint32_t *code = mmap(0, page, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    code[0] = 0x52800540; // mov w0, #42
    code[1] = 0xd65f03c0; // ret
    __builtin___clear_cache((char *)code, (char *)(code + 2));
    check(((int (*)(void))code)() == 42, "generated code", "wrong answer");
    perms("code that ran", maps, code, 4096, "rwxp");

    // a file offset follows its page (proc(5): the offset of the line's first page)
    int self = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
    char *f = mmap(0, 3 * page, PROT_READ, MAP_PRIVATE, self, 0);
    mprotect(f + page, page, PROT_READ | PROT_EXEC);
    unsigned long start = 0, off = 0;
    const char *line = line_of(maps, (uintptr_t)(f + page), 4096);
    sscanf(line, "%lx-%*x %*s %lx", &start, &off);
    check(start == (uintptr_t)(f + page) && off == page, "file offset of a code page", line);

    // the file is procfs's
    struct statfs sfs;
    int fd = open(maps, O_RDONLY | O_CLOEXEC);
    check(!fstatfs(fd, &sfs) && sfs.f_type == PROC_SUPER_MAGIC, "fstatfs", "not procfs");

    // the kernel's own answer: a name shows in maps, or the option is unknown to it
    if (!prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, m, page, "atl-name")) {
        line = line_of(maps, (uintptr_t)m, 4096);
        check(strstr(line, "[anon:atl-name]") != 0, "anonymous name", line);
    }
    if (!failed) {
        printf("procmaps: ok\n");
    }
    return failed;
}
