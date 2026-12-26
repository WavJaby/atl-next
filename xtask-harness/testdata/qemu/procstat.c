// SPDX-License-Identifier: AGPL-3.0-or-later
// Program of the QEMU gate (xtask-harness/src/qemu_gate.rs), row procstat, built twice: for the build machine and for the guest (static bionic, run at -B 0).
// It prints what the stat family answers for descriptors of /proc files. The kernel's answers to the native program are the expected output of the guest's.
// Left out, because they belong to one process's inode and not to the file's kind: times, and the inode number itself. The inode number is compared with the one stat(path) gives in the same process.
#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/stat.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <unistd.h>

static void print_stat(const char *call, long ret, const struct stat *s, const struct stat *want) {
    printf("  %s: ret=%ld dev=%llx ino=%s mode=%o nlink=%lu uid=%u gid=%u rdev=%llx size=%lld blksize=%ld blocks=%lld\n", call, ret, (unsigned long long)s->st_dev,
           s->st_ino == want->st_ino ? "path's" : "other", s->st_mode, (unsigned long)s->st_nlink, s->st_uid, s->st_gid, (unsigned long long)s->st_rdev, (long long)s->st_size,
           (long)s->st_blksize, (long long)s->st_blocks);
}

static void print_statx(const char *call, long ret, const struct statx *x, const struct stat *want) {
    // the mount id: every field up to it is filled by the kernel for any file
    uint64_t mnt_id;
    memcpy(&mnt_id, (const char *)x + 0x90, sizeof mnt_id);
    printf("  %s: ret=%ld mask=%x dev=%x:%x ino=%s mode=%o nlink=%u uid=%u gid=%u rdev=%x:%x size=%llu blksize=%u blocks=%llu attributes=%llx/%llx mnt=%llu\n", call, ret, x->stx_mask,
           x->stx_dev_major, x->stx_dev_minor, x->stx_ino == want->st_ino ? "path's" : "other", x->stx_mode, x->stx_nlink, x->stx_uid, x->stx_gid, x->stx_rdev_major, x->stx_rdev_minor,
           (unsigned long long)x->stx_size, x->stx_blksize, (unsigned long long)x->stx_blocks, (unsigned long long)x->stx_attributes, (unsigned long long)x->stx_attributes_mask,
           (unsigned long long)mnt_id);
}

// `link` with each number between slashes as N: a pid or a thread id.
static void print_link(const char *call, long ret, const char *link) {
    printf("  %s: ", call);
    for (long i = 0; i < ret; i++) {
        size_t digits = strspn(link + i, "0123456789");
        if (i && link[i - 1] == '/' && digits && link[i + digits] == '/') {
            putchar('N');
            i += (long)digits - 1;
        } else {
            putchar(link[i]);
        }
    }
    printf("%s\n", ret < 0 ? "failed" : "");
}

// Every call on `fd`; `want` is stat(2) of the file by its path. Raw system calls: libc may answer one call with another.
static void show(const char *what, int fd, const struct stat *want) {
    struct stat s;
    struct statx x;
    struct statfs fs;
    char path[64], link[256];
    long ret;
    const unsigned mask = STATX_BASIC_STATS | STATX_BTIME;

    printf("%s\n", what);
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    memset(&s, 0, sizeof s);
    ret = syscall(SYS_fstat, fd, &s);
    print_stat("fstat", ret, &s, want);
    memset(&s, 0, sizeof s);
    ret = syscall(SYS_newfstatat, fd, "", &s, AT_EMPTY_PATH);
    print_stat("newfstatat", ret, &s, want);
    memset(&s, 0, sizeof s);
    ret = syscall(SYS_newfstatat, AT_FDCWD, path, &s, 0);
    print_stat("newfstatat fd link", ret, &s, want);
    memset(&x, 0, sizeof x);
    ret = syscall(SYS_statx, fd, "", AT_EMPTY_PATH, mask, &x);
    print_statx("statx", ret, &x, want);
    memset(&x, 0, sizeof x);
    ret = syscall(SYS_statx, AT_FDCWD, path, 0, mask, &x);
    print_statx("statx fd link", ret, &x, want);
    memset(&fs, 0, sizeof fs);
    ret = syscall(SYS_fstatfs, fd, &fs);
    printf("  fstatfs: ret=%ld type=%lx\n", ret, (unsigned long)fs.f_type);
    memset(link, 0, sizeof link);
    ret = syscall(SYS_readlinkat, AT_FDCWD, path, link, sizeof link - 1);
    print_link("readlinkat", ret, link);
    memset(link, 0, sizeof link);
    ret = syscall(SYS_readlinkat, AT_FDCWD, path, link, 4);
    printf("  readlinkat, 4 bytes: ret=%ld %s\n", ret, link);
}

static int open_or_exit(const char *path) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        printf("open %s failed\n", path);
        exit(1);
    }
    return fd;
}

int main(void) {
    static const char maps[] = "/proc/self/maps";
    // the files QEMU synthesises at open, and two it leaves to the kernel (smaps at -B 0, status)
    static const char *const files[] = {maps, "/proc/thread-self/maps", "/proc/self/stat", "/proc/self/auxv", "/proc/self/cmdline", "/proc/cpuinfo", "/proc/self/smaps", "/proc/self/status"};
    struct stat want, plain;
    char what[128];

    for (size_t i = 0; i < sizeof files / sizeof *files; i++) {
        int fd = open_or_exit(files[i]);
        stat(files[i], &want);
        show(files[i], fd, &want);
        close(fd);
    }

    stat(maps, &want);
    int fd = open_or_exit(maps);
    show("dup", dup(fd), &want);
    show("dup2", dup2(fd, 100), &want);
    show("dup3", dup3(fd, 101, O_CLOEXEC), &want);
    show("F_DUPFD", fcntl(fd, F_DUPFD, 110), &want);
    show("F_DUPFD_CLOEXEC", fcntl(fd, F_DUPFD_CLOEXEC, 120), &want);

    // a child: the inherited descriptor is still the parent's file, its own maps is another
    fflush(stdout);
    pid_t child = fork();
    if (!child) {
        show("child, inherited", fd, &want);
        stat(maps, &plain);
        show("child, its own", open_or_exit(maps), &plain);
        fflush(stdout);
        _exit(0);
    }
    int status = -1;
    waitpid(child, &status, 0);
    printf("child status %d\n", status);

    // the number, reused for an ordinary file, then for one with no links (as the synthesised ones have)
    int number = fd;
    close(fd);
    fd = open_or_exit("/etc/passwd");
    stat("/etc/passwd", &plain);
    snprintf(what, sizeof what, "reused for a file: same number %d", fd == number);
    show(what, fd, &plain);
    close(fd);
    fd = (int)syscall(SYS_memfd_create, "plain", 0);
    ftruncate(fd, 123);
    snprintf(what, sizeof what, "reused for a memfd: same number %d", fd == number);
    show(what, fd, &want);
    return 0;
}
