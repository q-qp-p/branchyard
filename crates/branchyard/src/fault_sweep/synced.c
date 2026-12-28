/* What a power cut leaves of a file, for the fault sweep: preloaded into the
 * engine and everything it starts, it keeps a copy of each file as it was at
 * its last fsync, by inode, in the directory BY_SYNCED. Built and preloaded
 * by power.rs only; no shipped binary has it. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static void keep(int fd) {
    const char *dir = getenv("BY_SYNCED");
    int before = errno;
    struct stat st;
    char from[64], tmp[4096], to[4096], block[65536];
    if (!dir || fstat(fd, &st) || !S_ISREG(st.st_mode)) return;
    snprintf(from, sizeof from, "/proc/self/fd/%d", fd);
    snprintf(tmp, sizeof tmp, "%s/tmp.%d.%ld", dir, getpid(), (long)syscall(SYS_gettid));
    snprintf(to, sizeof to, "%s/%llu", dir, (unsigned long long)st.st_ino);
    int in = open(from, O_RDONLY | O_CLOEXEC);
    int out = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    ssize_t n = 0;
    while (in >= 0 && out >= 0 && (n = read(in, block, sizeof block)) > 0)
        if (write(out, block, n) != n) abort();
    if (in < 0 || out < 0 || n < 0 || rename(tmp, to)) abort();
    close(in);
    close(out);
    errno = before;
}

static int synced(const char *name, int fd) {
    int (*real)(int) = (int (*)(int))dlsym(RTLD_NEXT, name);
    int done = real(fd);
    if (!done) keep(fd);
    return done;
}

int fsync(int fd) { return synced("fsync", fd); }
int fdatasync(int fd) { return synced("fdatasync", fd); }
