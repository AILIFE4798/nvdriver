// SPDX-License-Identifier: MIT
/*
 * NVMe -> VRAM peer-to-peer smoke test and benchmark.
 *
 * P2P (default): an O_DIRECT read of a block device lands in a CUDA allocation through a dma-buf export of
 * nvidia_rs (tools/nv_rs_dmabuf.h) registered as an io_uring buffer (Linux 7.4 IO_REGBUF_TYPE_DMABUF; the NVMe
 * driver maps the dma-buf's BAR1 pages, no sysmem bounce). With -f the source is a file: its blocks are found
 * with FIEMAP and read from the block device it lives on (the 7.4 dma-buf I/O context exists only for block
 * devices). Bounce (-b, needs -f): O_DIRECT reads of the file into pinned host memory, uploaded with
 * cuMemcpyHtoDAsync, double-buffered (read batch n+1 while batch n is copied).
 *
 *   1. cuMemAlloc <mib> MiB, fill it with 0xA5 (so a read that never landed shows)
 *   2. move <mib> MiB from <offset> into it, -q reads of 4 MiB in flight; print GB/s and CPU seconds
 *   3. pread the same range (normal path) and cuMemcpyDtoH the VRAM: they must be equal
 *
 * Read-only. P2P needs read access to the block device (root or group disk). The file must not change during
 * the run (its extents are mapped once). A watchdog fails the run (exit 124) if a step takes more than 120 s.
 *
 * Build: gcc -O2 -Wall -Wextra -o target/p2p_nvme_vram_smoke tools/p2p_nvme_vram_smoke.c -ldl
 * Run:   p2p_nvme_vram_smoke <libcuda.so.1> <block device> [-f file] [-m mib=64] [-o offset_mib=0|1024]
 *                            [-q depth=1] [-b]
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/fiemap.h>
#include <linux/fs.h>
#include <linux/io_uring.h>
#include <linux/magic.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <time.h>
#include <unistd.h>

#include "nv_rs_dmabuf.h"

/* Linux 7.4 uapi values. IORING_RSRC_UPDATE_EXTENDED is an enum there, not a
 * macro, so a #ifndef guard cannot see the header's struct. Private names
 * keep the advertised build working with both older and 7.4 headers. */
#define NV_RSRC_UPDATE_EXTENDED (1U << 1)
#define NV_REGBUF_TYPE_DMABUF 2
struct nv_regbuf_desc {
    uint32_t type;
    uint32_t flags;
    uint64_t size;
    uint64_t uaddr;
    int32_t dmabuf_fd;
    int32_t target_fd;
    uint64_t resv[6];
};
/* struct io_uring_rsrc_update2 with 7.4's flags field (older headers call it resv) */
struct rsrc_update2 {
    uint32_t offset, flags;
    uint64_t data, tags;
    uint32_t nr, resv2;
};

typedef int CUresult;
typedef uint64_t CUdeviceptr;
static CUresult (*p_cuInit)(unsigned);
static CUresult (*p_cuDeviceGet)(int *, int);
static CUresult (*p_cuCtxCreate_v2)(void **, unsigned, int);
static CUresult (*p_cuMemAlloc_v2)(CUdeviceptr *, size_t);
static CUresult (*p_cuMemsetD8_v2)(CUdeviceptr, unsigned char, size_t);
static CUresult (*p_cuMemcpyDtoH_v2)(void *, CUdeviceptr, size_t);
static CUresult (*p_cuCtxSynchronize)(void);
static CUresult (*p_cuMemHostAlloc)(void **, size_t, unsigned);
static CUresult (*p_cuStreamCreate)(void **, unsigned);
static CUresult (*p_cuMemcpyHtoDAsync_v2)(CUdeviceptr, const void *, size_t, void *);
static CUresult (*p_cuEventCreate)(void **, unsigned);
static CUresult (*p_cuEventRecord)(void *, void *);
static CUresult (*p_cuEventSynchronize)(void *);

#define LOAD(lib, n) do { p_##n = dlsym(lib, #n); if (!p_##n) { fprintf(stderr, "dlsym %s\n", #n); return 1; } } while (0)
#define CK(e) do { watchdog(); CUresult r_ = (e); if (r_) { fprintf(stderr, "FAIL: %s -> CUresult=%d\n", #e, r_); return 1; } } while (0)
#define SYS(e) do { if ((e) < 0) { fprintf(stderr, "FAIL: %s: %s\n", #e, strerror(errno)); return 1; } } while (0)

#define MiB (1ull << 20)
#define CHUNK (4 * MiB)

static void on_alarm(int sig)
{
    static const char msg[] = "RESULT: FAIL (watchdog timeout)\n";
    ssize_t unused = write(STDOUT_FILENO, msg, sizeof(msg) - 1);

    (void)sig;
    (void)unused;
    _exit(124);
}

/* (re)starts the watchdog; called before each step that can stall */
static void watchdog(void)
{
    alarm(120);
}

static double now(void)
{
    struct timespec t;

    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

struct ring {
    int fd;
    unsigned *sq_tail, *sq_mask, *sq_array, *cq_head, *cq_tail, *cq_mask;
    struct io_uring_sqe *sqes;
    struct io_uring_cqe *cqes;
};

static int ring_init(struct ring *r)
{
    struct io_uring_params p = { 0 };
    uint8_t *sq, *cq;

    r->fd = syscall(__NR_io_uring_setup, 64, &p);
    if (r->fd < 0)
        return -1;
    sq = mmap(NULL, p.sq_off.array + p.sq_entries * 4, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, r->fd,
              IORING_OFF_SQ_RING);
    cq = mmap(NULL, p.cq_off.cqes + p.cq_entries * sizeof(struct io_uring_cqe), PROT_READ | PROT_WRITE,
              MAP_SHARED | MAP_POPULATE, r->fd, IORING_OFF_CQ_RING);
    r->sqes = mmap(NULL, p.sq_entries * sizeof(struct io_uring_sqe), PROT_READ | PROT_WRITE,
                   MAP_SHARED | MAP_POPULATE, r->fd, IORING_OFF_SQES);
    if (sq == MAP_FAILED || cq == MAP_FAILED || r->sqes == MAP_FAILED)
        return -1;
    r->sq_tail = (unsigned *)(sq + p.sq_off.tail);
    r->sq_mask = (unsigned *)(sq + p.sq_off.ring_mask);
    r->sq_array = (unsigned *)(sq + p.sq_off.array);
    r->cq_head = (unsigned *)(cq + p.cq_off.head);
    r->cq_tail = (unsigned *)(cq + p.cq_off.tail);
    r->cq_mask = (unsigned *)(cq + p.cq_off.ring_mask);
    r->cqes = (struct io_uring_cqe *)(cq + p.cq_off.cqes);
    return 0;
}

/* one read; segments are <= CHUNK and never cross an extent */
struct seg {
    uint64_t dst;  /* offset in the VRAM buffer */
    uint64_t src;  /* offset in the block device (P2P) or the file (bounce) */
    unsigned len;
};

static void sqe_read(struct ring *r, int op, int fd, uint64_t off, uint64_t addr, unsigned len, uint64_t tag)
{
    unsigned tail = *r->sq_tail, idx = tail & *r->sq_mask;
    struct io_uring_sqe *s = &r->sqes[idx];

    memset(s, 0, sizeof(*s));
    s->opcode = op;
    s->fd = fd;
    s->off = off;
    s->addr = addr; /* READ_FIXED on a dma-buf buffer: the offset in it (the buffer starts at address 0) */
    s->len = len;
    s->buf_index = 0;
    s->user_data = tag;
    r->sq_array[idx] = idx;
    __atomic_store_n(r->sq_tail, tail + 1, __ATOMIC_RELEASE);
}

/* submits what is queued and waits for at least `wait` completions; returns completions reaped or -errno.
 * Fails on a short or failed read of segment segs[tag]. io_uring_enter may submit fewer SQEs than
 * asked and then skip GETEVENTS, so remaining SQEs are submitted before waiting. */
static int reap(struct ring *r, unsigned submit, unsigned wait, const struct seg *segs)
{
    unsigned head, n = 0, left = submit;

    watchdog();
    while (left) {
        long got = syscall(__NR_io_uring_enter, r->fd, left, 0, 0, NULL, 0);

        if (got < 0)
            return -errno;
        if (!got)
            return -EAGAIN;
        left -= (unsigned)got;
    }
    if (wait && syscall(__NR_io_uring_enter, r->fd, 0, wait, IORING_ENTER_GETEVENTS, NULL, 0) < 0)
        return -errno;
    for (head = *r->cq_head; head != __atomic_load_n(r->cq_tail, __ATOMIC_ACQUIRE); head++, n++) {
        struct io_uring_cqe *c = &r->cqes[head & *r->cq_mask];

        if (c->res != (int)segs[c->user_data].len) {
            fprintf(stderr, "FAIL: read of segment %llu (dst +%llu): res %d (%s)\n", (unsigned long long)c->user_data,
                    (unsigned long long)segs[c->user_data].dst, c->res, c->res < 0 ? strerror(-c->res) : "short");
            return -EIO;
        }
    }
    __atomic_store_n(r->cq_head, head, __ATOMIC_RELEASE);
    return n;
}

/* Whether FIEMAP's fe_physical is an offset in the open block device `blk`. Only ext4 on that very device: Btrfs
 * reports file-system-logical addresses (fs/btrfs/fiemap.c), and XFS realtime files and multi-device F2FS name
 * another device's offsets. */
static int fiemap_is_device_offset(int fd, int blk)
{
    struct statfs fs;
    struct stat file, dev;

    if (fstatfs(fd, &fs) < 0 || fstat(fd, &file) < 0 || fstat(blk, &dev) < 0) {
        fprintf(stderr, "FAIL: stat: %s\n", strerror(errno));
        return 0;
    }
    if (fs.f_type != EXT4_SUPER_MAGIC || !S_ISBLK(dev.st_mode) || file.st_dev != dev.st_rdev) {
        fprintf(stderr, "FAIL: the file must be on an ext4 file system directly on the given block device\n");
        return 0;
    }
    return 1;
}

/* the file range [off, off + size) as block-device segments via FIEMAP; refuses extents whose device bytes
 * are not the file's data (unwritten, inline, encoded, delalloc, unknown) */
static int map_file(int fd, int blk, uint64_t off, uint64_t size, struct seg *segs, unsigned max, unsigned *nseg)
{
    enum { NEXT = 512 };
    struct fiemap *fm = calloc(1, sizeof(*fm) + NEXT * sizeof(struct fiemap_extent));
    uint64_t pos = off, end = off + size;
    unsigned n = 0, i;

    if (!fm)
        return -1;
    if (!fiemap_is_device_offset(fd, blk)) {
        free(fm);
        return -1;
    }
    while (pos < end) {
        memset(fm, 0, sizeof(*fm));
        fm->fm_start = pos;
        fm->fm_length = end - pos;
        fm->fm_flags = FIEMAP_FLAG_SYNC;
        fm->fm_extent_count = NEXT;
        if (ioctl(fd, FS_IOC_FIEMAP, fm) < 0 || !fm->fm_mapped_extents) {
            fprintf(stderr, "FAIL: FIEMAP at %llu: %s\n", (unsigned long long)pos, strerror(errno));
            return -1;
        }
        for (i = 0; i < fm->fm_mapped_extents && pos < end; i++) {
            struct fiemap_extent *e = &fm->fm_extents[i];
            uint64_t eend = e->fe_logical + e->fe_length;

            if (e->fe_flags & (FIEMAP_EXTENT_UNKNOWN | FIEMAP_EXTENT_DELALLOC | FIEMAP_EXTENT_ENCODED |
                               FIEMAP_EXTENT_DATA_INLINE | FIEMAP_EXTENT_UNWRITTEN | FIEMAP_EXTENT_NOT_ALIGNED)) {
                fprintf(stderr, "FAIL: extent at %llu has flags %#x\n", (unsigned long long)e->fe_logical,
                        e->fe_flags);
                return -1;
            }
            if (e->fe_logical > pos) {
                fprintf(stderr, "FAIL: hole at %llu\n", (unsigned long long)pos);
                return -1;
            }
            while (pos < eend && pos < end) {
                uint64_t len = eend - pos;

                if (len > CHUNK)
                    len = CHUNK;
                if (len > end - pos)
                    len = end - pos;
                if (n == max) {
                    fprintf(stderr, "FAIL: more than %u segments\n", max);
                    return -1;
                }
                segs[n].dst = pos - off;
                segs[n].src = e->fe_physical + (pos - e->fe_logical);
                segs[n].len = len;
                n++;
                pos += len;
            }
        }
    }
    free(fm);
    *nseg = n;
    return 0;
}

static double cpu_seconds(void)
{
    struct rusage u;

    getrusage(RUSAGE_SELF, &u); /* all threads, io-wq workers included */
    return u.ru_utime.tv_sec + u.ru_stime.tv_sec + (u.ru_utime.tv_usec + u.ru_stime.tv_usec) / 1e6;
}

static int parse_u64(const char *s, uint64_t *v)
{
    char *end;
    unsigned long long n;

    errno = 0;
    n = strtoull(s, &end, 0);
    if (errno || end == s || *end)
        return -1;
    *v = n;
    return 0;
}

static int parse_mib(const char *s, uint64_t *bytes)
{
    uint64_t mib;

    if (parse_u64(s, &mib) || mib > UINT64_MAX / MiB)
        return -1;
    *bytes = mib * MiB;
    return 0;
}

int main(int argc, char **argv)
{
    uint64_t size = 64 * MiB, off = UINT64_MAX, done, nonfill = 0;
    struct io_uring_rsrc_register reg = { .nr = 1, .flags = IORING_RSRC_REGISTER_SPARSE };
    struct nv_regbuf_desc desc = { .type = NV_REGBUF_TYPE_DMABUF };
    struct rsrc_update2 up = { .offset = 0, .flags = NV_RSRC_UPDATE_EXTENDED, .nr = 1 };
    const char *file = NULL, *what;
    unsigned qd = 1, nseg = 0, max_segs, i, sent, inflight;
    int bounce = 0, dev, blk = -1, src, dmabuf, res, opt;
    struct seg *segs;
    struct ring r;
    CUdeviceptr d;
    uint8_t *host, *vram;
    uint32_t nv_status;
    void *lib, *ctx;
    double t0, c0, dt, cpu;

    while ((opt = getopt(argc, argv, "f:m:o:q:b")) != -1) {
        if (opt == 'f')
            file = optarg;
        else if (opt == 'm') {
            if (parse_mib(optarg, &size))
                goto usage;
        } else if (opt == 'o') {
            if (parse_mib(optarg, &off))
                goto usage;
        } else if (opt == 'q') {
            uint64_t qv;

            if (parse_u64(optarg, &qv) || qv < 1 || qv > 32)
                goto usage;
            qd = (unsigned)qv;
        }
        else if (opt == 'b')
            bounce = 1;
        else
            goto usage;
    }
    if (argc - optind != 2 || !qd || qd > 32 || !size || size / 1024 >= UINT32_MAX || (bounce && !file)) {
usage:
        fprintf(stderr, "usage: %s <libcuda.so.1> <block device> [-f file] [-m mib] [-o offset_mib] [-q 1..32] "
                        "[-b (bounce, needs -f)]\n", argv[0]);
        return 2;
    }
    if (off == UINT64_MAX)
        off = file ? 0 : 1024 * MiB;
    if (off > UINT64_MAX - size)
        goto usage;
    signal(SIGALRM, on_alarm);
    watchdog();

    lib = dlopen(argv[optind], RTLD_NOW);
    if (!lib) {
        fprintf(stderr, "dlopen: %s\n", dlerror());
        return 1;
    }
    LOAD(lib, cuInit); LOAD(lib, cuDeviceGet); LOAD(lib, cuCtxCreate_v2); LOAD(lib, cuMemAlloc_v2);
    LOAD(lib, cuMemsetD8_v2); LOAD(lib, cuMemcpyDtoH_v2); LOAD(lib, cuCtxSynchronize); LOAD(lib, cuMemHostAlloc);
    LOAD(lib, cuStreamCreate); LOAD(lib, cuMemcpyHtoDAsync_v2); LOAD(lib, cuEventCreate); LOAD(lib, cuEventRecord);
    LOAD(lib, cuEventSynchronize);
    CK(p_cuInit(0));
    CK(p_cuDeviceGet(&dev, 0));
    CK(p_cuCtxCreate_v2(&ctx, 0, dev));
    CK(p_cuMemAlloc_v2(&d, size));
    CK(p_cuMemsetD8_v2(d, 0xA5, size));
    CK(p_cuCtxSynchronize());

    if (!bounce)
        SYS(blk = open(argv[optind + 1], O_RDONLY | O_DIRECT));
    SYS(src = file ? open(file, O_RDONLY | O_DIRECT) : blk);
    max_segs = size / 1024 + 1; /* ext4 blocks are at least 1 KiB */
    segs = calloc(max_segs, sizeof(*segs));
    if (!segs)
        return 1;
    if (file && !bounce) {
        watchdog();
        if (map_file(src, blk, off, size, segs, max_segs, &nseg))
            return 1;
    } else {
        for (done = 0; done < size; done += CHUNK, nseg++) {
            segs[nseg].dst = done;
            segs[nseg].src = off + done;
            segs[nseg].len = size - done < CHUNK ? size - done : CHUNK;
        }
    }
    SYS(ring_init(&r));

    if (!bounce) {
        watchdog();
        dmabuf = nv_rs_export_dmabuf(d, size, 0, &nv_status);
        if (dmabuf < 0) {
            fprintf(stderr, "FAIL: export: %s (NV_STATUS %#x)\n", strerror(errno), nv_status);
            return 1;
        }
        SYS(syscall(__NR_io_uring_register, r.fd, IORING_REGISTER_BUFFERS2, &reg, sizeof(reg)));
        desc.dmabuf_fd = dmabuf;
        desc.target_fd = blk;
        up.data = (uint64_t)(uintptr_t)&desc;
        res = syscall(__NR_io_uring_register, r.fd, IORING_REGISTER_BUFFERS_UPDATE, &up, sizeof(up));
        if (res != 1) {
            fprintf(stderr, "FAIL: register dma-buf: res %d (%s)\n", res, res < 0 ? strerror(errno) : "");
            return 1;
        }
        t0 = now();
        c0 = cpu_seconds();
        for (sent = 0, inflight = 0; sent < nseg || inflight;) {
            unsigned q = 0;

            for (; sent < nseg && inflight + q < qd; sent++, q++)
                sqe_read(&r, IORING_OP_READ_FIXED, blk, segs[sent].src, segs[sent].dst, segs[sent].len, sent);
            res = reap(&r, q, 1, segs);
            if (res < 0)
                return 1;
            inflight = inflight + q - res;
        }
        what = "P2P";
    } else {
        /* two staging halves of qd chunks; reads of batch n+1 overlap the copy of batch n */
        uint8_t *stage;
        void *stream, *ev[2];
        unsigned b, first, cnt;

        CK(p_cuMemHostAlloc((void **)&stage, 2 * (size_t)qd * CHUNK, 0));
        CK(p_cuStreamCreate(&stream, 0));
        CK(p_cuEventCreate(&ev[0], 0));
        CK(p_cuEventCreate(&ev[1], 0));
        t0 = now();
        c0 = cpu_seconds();
        for (b = 0, first = 0; first < nseg; b++, first += cnt) {
            uint8_t *half = stage + (size_t)(b & 1) * qd * CHUNK;
            unsigned got = 0;

            cnt = nseg - first < qd ? nseg - first : qd;
            if (b >= 2)
                CK(p_cuEventSynchronize(ev[b & 1])); /* the copy out of this half has finished */
            for (i = 0; i < cnt; i++)
                sqe_read(&r, IORING_OP_READ, src, segs[first + i].src, (uint64_t)(uintptr_t)(half + i * CHUNK),
                         segs[first + i].len, first + i);
            for (res = reap(&r, cnt, 1, segs); res >= 0 && (got += res) < cnt; res = reap(&r, 0, 1, segs))
                ;
            if (res < 0)
                return 1;
            CK(p_cuMemcpyHtoDAsync_v2(d + segs[first].dst, half, (size_t)(segs[first + cnt - 1].dst - segs[first].dst) +
                                      segs[first + cnt - 1].len, stream));
            CK(p_cuEventRecord(ev[b & 1], stream));
        }
        CK(p_cuCtxSynchronize());
        what = "bounce";
    }
    dt = now() - t0;
    cpu = cpu_seconds() - c0;
    printf("%s %s: %llu MiB in %.3f s = %.2f GB/s, CPU %.3f s, QD%u, %u reads\n", what, file ? file : argv[optind + 1],
           (unsigned long long)(size / MiB), dt, size / dt / 1e9, cpu, qd, nseg);

    if (posix_memalign((void **)&host, 4096, size) || posix_memalign((void **)&vram, 4096, size)) {
        fprintf(stderr, "FAIL: host alloc\n");
        return 1;
    }
    for (done = 0; done < size; done += CHUNK) {
        size_t len = size - done < CHUNK ? size - done : CHUNK;

        watchdog();
        if (pread(src, host + done, len, off + done) != (ssize_t)len) {
            fprintf(stderr, "FAIL: pread at +%llu MiB: %s\n", (unsigned long long)(done / MiB), strerror(errno));
            return 1;
        }
    }
    CK(p_cuMemcpyDtoH_v2(vram, d, size));
    watchdog();
    for (done = 0; done < size; done++) {
        if (host[done] != vram[done]) {
            printf("RESULT: FAIL (first mismatch at source byte %llu)\n", (unsigned long long)(off + done));
            return 1;
        }
        nonfill += host[done] != 0xA5;
    }
    if (!nonfill) {
        printf("RESULT: INCONCLUSIVE (the source range is all 0xA5, the fill pattern)\n");
        return 3;
    }
    printf("RESULT: PASS (%llu MiB @ %llu MiB equal in VRAM and via pread)\n", (unsigned long long)(size / MiB),
           (unsigned long long)(off / MiB));
    return 0;
}
