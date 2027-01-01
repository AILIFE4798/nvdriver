"""Compiled-C tests for the framebuffer references of EVO heads (review of #1637).

DRM drops the old framebuffer after every commit, also after one that failed. The real flip,
mode set, GOP takeover and detach paths of nvidia_rs_modeset.c run here against a mock display
that says which surface each channel has armed. A framebuffer that the mock still scans out, or
may scan out after a failed kickoff, must not be freed.
"""

import sys
import unittest
from pathlib import Path

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _modeset_source import REPO_ROOT, compile_and_run_c, extract_block, extract_function

MODESET_SOURCE = REPO_ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

PREFIX = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define NV_RS_KMS_MAX_HEADS 4
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define hweight32(v) ((u32)__builtin_popcount(v))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define READ_ONCE(v) (v)
#define pr_info(...) ((void)0)
#define pr_info_ratelimited(...) ((void)0)
#define pr_warn(...) ((void)0)
#define pr_warn_ratelimited(...) ((void)0)

struct list_head { struct list_head *next, *prev; };
static void list_del_init(struct list_head *l)
{
    l->prev->next = l->next;
    l->next->prev = l->prev;
    l->next = l->prev = l;
}
static void list_add_tail(struct list_head *l, struct list_head *head)
{
    l->prev = head->prev;
    l->next = head;
    head->prev->next = l;
    head->prev = l;
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, typeof(*pos), member); &pos->member != (head); \
         pos = container_of(pos->member.next, typeof(*pos), member))

static int nv_rs_kms_lock;
static void mutex_lock(int *m) { assert(!*m); *m = 1; }
static void mutex_unlock(int *m) { assert(*m); *m = 0; }

struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_kms_memory { u64 handle_id; u32 refcount, rm_ctxdma_handle; };
struct nv_rs_surface_resolved { u32 unused; };
struct nv_rs_modeset_dma_buf { void *cpu_va; };
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u32 evo_holds, evo_replaced;
    u16 evo_replaced_at[NV_RS_KMS_MAX_HEADS];
    bool disowned, dma_unconfirmed, freed;
};
struct nv_rs_kms_head_state {
    bool hw_active, hw_detach_pending, hw_disable_cleanup_pending, gop_surface_saved;
    u32 hw_dpy_id, hw_fb_format, hw_evo_wh, hw_evo_storage, hw_sor, hw_sor_proto, gop_surface[5];
    struct nv_rs_kms_mode_timings hw_mode;
};
struct nv_rs_kms_device {
    u32 gpu_id;
    struct list_head mem_list;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    bool has_physical_connectors, hw_channels_ready, win_ready[NV_RS_KMS_MAX_HEADS];
    char *disp_bar0, *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    struct { u32 core_channel_class, disp_class; u64 bar0_phys; } caps;
};
struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type;
    u8 enable;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_format, fb_offset;
};

static char bar0[0x10000], fe[0x20000];
static bool gop_restore_on_disable;

/* The mock display, per channel of head 0: the ctxdma it was told to show (arm) and the one it
 * fetches (scan), which follows at the next frame, however many flips come before it. */
static struct nv_rs_kms_device dev;
static u32 core_arm, base_arm, core_scan, base_scan, core_next, base_next;
static bool room, idle_fails, sv_fails, frames_run, gop_head;
static u32 sleeps, freed;

static void kms_bar1_restore_cursor_del_locked(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e)
{ (void)d; (void)e; }

static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e)
{
    (void)d;
    assert(!e->freed);
    /* The point of it all: no channel reads the memory. */
    assert(e->mem.rm_ctxdma_handle != core_arm && e->mem.rm_ctxdma_handle != base_arm);
    assert(e->mem.rm_ctxdma_handle != core_scan && e->mem.rm_ctxdma_handle != base_scan);
    e->freed = true;
    freed++;
}

static u32 readl(const char *reg) { u32 v; memcpy(&v, reg, 4); return v; }
static void set_dpca(u32 v) { memcpy(fe + 0x16340, &v, 4); }
/* Scans out `n` frames: the switch of the last flip takes effect. */
static void run_frames(u32 n)
{
    set_dpca(readl(fe + 0x16340) + (n << 16));
    if (n) {
        core_scan = core_arm;
        base_scan = base_arm;
    }
}
static void usleep_range(u32 a, u32 b)
{
    (void)a; (void)b;
    sleeps++;
    if (frames_run)
        run_frames(1);
}

static bool nvdisp_pb_make_room(char *ch, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 need)
{ (void)ch; (void)pb; (void)put; (void)need; return room; }
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 method, u32 data)
{
    *put += 8;
    if (pb == &dev.core_pb && method == 0x474)
        core_next = data;
    if (pb == &dev.win_pb[0] && method == 0x0c0)
        base_next = data;
}
/* Every framebuffer that may go on screen from here on has to be held already. */
static void must_be_held(u32 ctxdma)
{
    struct nv_rs_kms_mem_entry *e;

    list_for_each_entry(e, &dev.mem_list, link)
        if (e->mem.rm_ctxdma_handle == ctxdma)
            assert(e->evo_holds);
}
static void nvdisp_pb_kickoff(char *ch, u32 put)
{
    (void)put;
    must_be_held(ch == dev.disp_bar0 ? core_next : base_next);
    if (idle_fails || sv_fails)
        return; /* the old surface stays armed */
    if (ch == dev.disp_bar0)
        core_arm = core_next;
    else
        base_arm = base_next;
}
static bool nvdisp_pb_wait_idle(char *ch, u32 put) { (void)ch; (void)put; return !idle_fails; }
static int nv_rs_modeset_evo_service_sv(u32 gpu, u32 head, u32 sor, u32 dpy, u32 khz, u32 enable)
{
    (void)gpu; (void)head; (void)dpy; (void)khz;
    assert(sor == 1); /* the SOR of every route here */
    if (sv_fails || idle_fails)
        return -ETIMEDOUT;
    if (enable == 2) { /* detach: the head stops */
        core_arm = base_arm = core_scan = base_scan = 0;
    }
    return 0;
}
static u32 nv_rs_modeset_evo_gop_heads(u32 gpu) { (void)gpu; return gop_head ? 1 : 0; }
static bool kms_gop_fixed_mode(struct nv_rs_kms_device *d, u32 dpy, u32 *head, u32 *sor,
                               struct nv_rs_kms_mode_timings *tm)
{ (void)d; (void)dpy; *head = 0; *sor = 1; *tm = dev.heads[3].hw_mode; return gop_head; }
static bool kms_timings_equal(const struct nv_rs_kms_mode_timings *a, const struct nv_rs_kms_mode_timings *b)
{ return !memcmp(a, b, sizeof(*a)); }
static bool evo_fourcc_to_hw_fmt(u32 fourcc, u32 *out) { *out = fourcc; return true; }
static bool evo_resolve_surface(struct nv_rs_kms_device *d, const struct nv_rs_kms_head_commit *c,
                                struct nv_rs_surface_resolved *s)
{ (void)d; (void)c; (void)s; return true; }
static u32 evo_head_storage(const struct nv_rs_surface_resolved *s) { (void)s; return 0x01007800; }
static u32 evo9x7d_output_resource(const struct nv_rs_kms_mode_timings *m) { (void)m; return 0; }
static int kms_query_evo_tmds_proto(struct nv_rs_kms_device *d, u32 dpy, u32 khz, u32 *proto, u32 *or_index)
{ (void)d; (void)dpy; (void)khz; *proto = 1; *or_index = 1; return 0; }
static bool kms_evo_tmds_rate_ok(u32 conn, u32 proto, u32 khz) { (void)conn; (void)proto; (void)khz; return true; }
static u32 kms_assign_sor_gsp_status(struct nv_rs_kms_device *d, u32 dpy, u32 *sor)
{ (void)d; (void)dpy; *sor = 1; return 0; }
"""

MAIN = r"""
#define FBS 8
static struct nv_rs_kms_mem_entry fb[FBS];
static const struct nv_rs_kms_mode_timings mode = {
    148500, 1920, 2008, 2052, 2200, 1080, 1084, 1089, 1125, 0
};

static void reset(u32 core_class, bool gop)
{
    u32 i;

    memset(&dev, 0, sizeof(dev));
    memset(fb, 0, sizeof(fb));
    memset(bar0, 0, sizeof(bar0));
    dev.mem_list.next = dev.mem_list.prev = &dev.mem_list;
    for (i = 0; i < FBS; i++) {
        fb[i].mem.refcount = 1; /* DRM's */
        fb[i].mem.rm_ctxdma_handle = 0x3000 + i;
        list_add_tail(&fb[i].link, &dev.mem_list);
    }
    dev.caps.core_channel_class = core_class;
    dev.has_physical_connectors = dev.hw_channels_ready = dev.win_ready[0] = true;
    dev.disp_bar0 = bar0;
    dev.disp_fe = fe;
    dev.core_pb.cpu_va = dev.win_pb[0].cpu_va = bar0;
    dev.heads[3].hw_mode = mode; /* what kms_gop_fixed_mode() reports */
    core_arm = base_arm = core_scan = base_scan = core_next = base_next = 0;
    sleeps = freed = 0;
    set_dpca(0xfffe0000U); /* the counter wraps in every scenario */
    gop_head = gop;
    room = frames_run = true;
    idle_fails = sv_fails = gop_restore_on_disable = false;
    if (gop) { /* the GOP's armed surface matches the framebuffers */
        u32 wh = (1080U << 16) | 1920U, storage = 0x01007800, fmt = 0xcf00, ctxdma = 0xf0;

        memcpy(bar0 + 0x468, &wh, 4);
        memcpy(bar0 + 0x46c, &storage, 4);
        memcpy(bar0 + 0x470, &fmt, 4);
        memcpy(bar0 + 0x474, &ctxdma, 4);
        core_arm = core_scan = ctxdma;
    }
}
static int commit(int n)
{
    struct nv_rs_kms_head_commit c = { .enable = n >= 0, .dpy_id = 0x100 };

    if (n >= 0) {
        c.mode = mode;
        c.primary_mem = &fb[n].mem;
        c.fb_width = 1920;
        c.fb_height = 1080;
        c.fb_format = 0xcf00;
    }
    return kms_hw_commit_head_evo(&dev, &c);
}
/* DRM's reference goes at once, as after an asynchronous flip: no frame has to pass first. */
static void drm_drops(int n) { kms_free_memory(&dev, &fb[n].mem); }

/* Mode set to fb 0, flip to 1, failed flip to 2, recovery, disable. */
static void flips(u32 core_class, bool gop)
{
    bool two_surfaces = core_class == 0x987dU && !gop;

    reset(core_class, gop);
    assert(commit(0) == 0);
    /* Without a surface the head would keep fb 0 on screen: refused, and nothing is pushed. */
    {
        struct nv_rs_kms_head_commit c = { .enable = 1, .dpy_id = 0x100, .mode = mode };
        u32 core_put = dev.core_put, base_put = dev.win_put[0], holds = fb[0].evo_holds;

        assert(kms_hw_commit_head_evo(&dev, &c) == -EINVAL);
        c.mode.vtotal++; /* and as a mode set */
        assert(kms_hw_commit_head_evo(&dev, &c) == -EINVAL);
        assert(dev.core_put == core_put && dev.win_put[0] == base_put);
        assert(fb[0].evo_holds == holds && dev.heads[0].hw_active);
    }
    run_frames(5);
    assert(commit(1) == 0);
    drm_drops(0); /* the switch to fb 1 has not taken effect yet */
    /* More flips in the same frame change nothing: fb 0 is still on screen. */
    assert(commit(6) == 0 && commit(7) == 0 && commit(1) == 0);
    assert(!freed);

    /* This flip fails: the head stays on fb 1. DRM drops fb 1, and then the new one as well
     * when its recovery gives up. Nothing goes, however long it takes. */
    idle_fails = true;
    assert(commit(2) < 0);
    drm_drops(1);
    drm_drops(2);
    run_frames(9);
    assert(commit(2) < 0);
    assert(!freed);

    /* A commit refused before its kickoff changes nothing, and holds nothing new. */
    idle_fails = false;
    room = false;
    assert(commit(3) == -EBUSY);
    assert(!fb[3].evo_holds && fb[3].mem.refcount == 1 && !freed);
    room = true;

    /* The next flip replaces fb 1 and 2. fb 0 was replaced long ago and goes, except on NV987D,
     * where the Core channel still has it. */
    assert(commit(3) == 0);
    assert(fb[0].freed == !two_surfaces && !fb[1].freed && !fb[2].freed);
    /* One step of the counter may be the frame that was running: not enough. */
    run_frames(1);
    assert(commit(4) == 0);
    assert(!fb[1].freed && !fb[2].freed);
    run_frames(1);
    assert(commit(5) == 0);
    assert(fb[1].freed && fb[2].freed && !fb[3].freed);

    /* A failed read of the counter ends no hold and starts no count. */
    drm_drops(3);
    set_dpca(0xffffffffU);
    assert(commit(4) == 0 && commit(5) == 0);
    set_dpca(0xbadf1100U);
    assert(commit(4) == 0 && commit(5) == 0);
    assert(!fb[3].freed && !fb[4].evo_replaced);
    set_dpca(0x00010000U);

    /* Back on screen: the count of an earlier replacement is void. */
    assert(commit(4) == 0);
    run_frames(3);
    assert(commit(5) == 0);
    drm_drops(4);
    run_frames(1);
    assert(commit(5) == 0);
    assert(!fb[4].freed);
    run_frames(1);
    assert(commit(5) == 0);
    assert(fb[4].freed && fb[5].mem.refcount == 2); /* held once, however often */
    assert(sleeps == 0); /* no flip waits */

    if (gop)
        return;
    /* A disable whose detach is not confirmed keeps all; the confirmed one frees all. */
    drm_drops(5);
    sv_fails = true;
    assert(commit(-1) == -EBUSY && dev.heads[0].hw_detach_pending);
    assert(!fb[5].freed && kms_evo_needs_detach(&dev, 0));
    sv_fails = false;
    assert(commit(-1) == 0);
    assert(fb[5].freed && !kms_evo_needs_detach(&dev, 0));
    assert(fb[0].freed);
}

int main(void)
{
    flips(0x957dU, false);
    flips(0x987dU, false);
    flips(0x987dU, true);

    /* A mode set that fails may have armed the new surface, or left the old one. */
    reset(0x987dU, false);
    assert(commit(0) == 0);
    dev.heads[0].hw_dpy_id = 0x200; /* another mode set */
    sv_fails = true;
    assert(commit(1) < 0);
    drm_drops(0);
    drm_drops(1);
    assert(!fb[0].freed && !fb[1].freed);
    sv_fails = false;
    assert(commit(2) == 0);
    assert(!freed);
    run_frames(2);
    assert(commit(2) == 0); /* a flip: the Core surfaces wait for a mode set or the detach */
    dev.heads[0].hw_dpy_id = 0x300;
    assert(commit(2) == 0);
    assert(fb[0].freed && fb[1].freed && !fb[2].freed);

    /* Two heads on one framebuffer: each ends its own hold. */
    reset(0x957dU, false);
    assert(commit(0) == 0);
    kms_evo_hold_scanout(&fb[0].mem, KMS_EVO_HOLD_PRIMARY(1));
    drm_drops(0);
    assert(commit(1) == 0);
    run_frames(2);
    assert(commit(1) == 0);
    assert(!fb[0].freed && !kms_evo_head_holds(&dev, 2) && kms_evo_needs_detach(&dev, 1));
    kms_evo_release_scanout(&dev, 1, KMS_EVO_HOLD_HEAD(1), NULL, true);
    assert(fb[0].freed);

    /* A GOP head that DRM turns off stays lit on its framebuffer: the head is inactive, and
     * teardown has to detach it before the memory goes. */
    reset(0x987dU, true);
    assert(commit(0) == 0);
    assert(commit(-1) == 0 && !dev.heads[0].hw_active);
    drm_drops(0);
    assert(!fb[0].freed && kms_evo_needs_detach(&dev, 0) && !kms_evo_needs_detach(&dev, 1));
    sv_fails = true;
    assert(kms_hw_detach_head_evo(&dev, 0) != 0);
    assert(!fb[0].freed && kms_evo_needs_detach(&dev, 0));
    sv_fails = false;
    assert(kms_hw_detach_head_evo(&dev, 0) == 0);
    assert(fb[0].freed && !kms_evo_needs_detach(&dev, 0));
    /* A head that is on without a framebuffer of ours is detached too. */
    dev.heads[1].hw_active = true;
    assert(kms_evo_needs_detach(&dev, 1));

    /* The very first GOP flip fails after its kickoff: the detach goes to the GOP's SOR. */
    reset(0x987dU, true);
    idle_fails = true;
    assert(commit(0) < 0);
    idle_fails = false;
    assert(kms_evo_needs_detach(&dev, 0) && dev.heads[0].hw_sor == 1);
    assert(kms_hw_detach_head_evo(&dev, 0) == 0);

    /* The GOP surface restore: a failed one ends nothing. A confirmed one waits until the GOP's
     * surface is on screen, so that teardown leaves the head alone. */
    reset(0x987dU, true);
    gop_restore_on_disable = true;
    assert(commit(0) == 0);
    drm_drops(0);
    idle_fails = true;
    assert(commit(-1) < 0 && dev.heads[0].hw_active && !fb[0].freed);
    idle_fails = false;
    assert(commit(-1) == 0 && !dev.heads[0].hw_active && fb[0].freed);
    assert(!kms_evo_needs_detach(&dev, 0));

    /* No frame passes after the restore: the framebuffer stays, and teardown detaches. */
    reset(0x987dU, true);
    gop_restore_on_disable = true;
    assert(commit(0) == 0);
    drm_drops(0);
    frames_run = false;
    assert(commit(-1) == 0 && sleeps == 100);
    assert(!fb[0].freed && kms_evo_needs_detach(&dev, 0));
    return 0;
}
"""


QUARANTINE_PREFIX = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define __force
#define HZ 250
#define NV_KMS_H_DEVICE 0x80001U
#define READ_ONCE(v) (v)
#define WARN_ON_ONCE(v) (v)
#define pr_err(...) ((void)0)
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
#define msecs_to_jiffies(ms) (ms)
#define queue_delayed_work(wq, w, d) ((void)(wq), (void)(w), (void)(d))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static void INIT_LIST_HEAD(struct list_head *l) { l->next = l->prev = l; }
static bool list_empty(const struct list_head *l) { return l->next == l; }
static void list_del_init(struct list_head *l)
{
    l->prev->next = l->next;
    l->next->prev = l->prev;
    INIT_LIST_HEAD(l);
}
static void list_add_tail(struct list_head *l, struct list_head *head)
{
    l->prev = head->prev;
    l->next = head;
    head->prev->next = l;
    head->prev = l;
}
static void list_splice_init(struct list_head *from, struct list_head *to)
{
    while (!list_empty(from)) {
        struct list_head *l = from->next;

        list_del_init(l);
        list_add_tail(l, to);
    }
}
#define list_splice_tail list_splice_init
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, typeof(*pos), member), \
         n = container_of(pos->member.next, typeof(*pos), member); &pos->member != (head); \
         pos = n, n = container_of(n->member.next, typeof(*n), member))

struct work_struct { int unused; };
struct page;
struct sg_table;
struct device;
struct nv_rs_modeset_sysmem_park {
    struct list_head link;
    u32 gpu_id, h_client, page_count;
    u64 session_id, pin_token, vram_token;
    struct page **pages;
    struct sg_table *sgt;
    struct device *dma_dev;
    void *owner;
};
struct nv_rs_kms_memory {
    u64 handle_id, vram_token, bar1_phys, bar1_cookie, sysmem_pin_token;
    bool is_vidmem, bar1_zap_done, bar1_drain_failed;
    int bar1_lock;
    u32 rm_mem_handle, rm_ctxdma_handle, page_count;
    struct page **pages;
    void *kmap_addr;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u32 unconfirmed_ctxdma_handle;
    struct sg_table *sysmem_dma_sgt;
    struct device *sysmem_dma_dev;
    bool dma_unconfirmed, consumer_held, rm_pending;
    struct nv_rs_modeset_sysmem_park park;
    u32 quarantine_gpu_id, quarantine_h_client;
    bool quarantine_scanout;
    u64 quarantine_dma_session_id;
};
struct nv_rs_kms_device { u32 gpu_id, h_client; u64 dma_session_id; bool evo_scanout_unconfirmed; };

static int nv_rs_kms_disowned_lock, nv_rs_kms_quarantined_lock, kms_quarantine_work;
static LIST_HEAD(nv_rs_kms_quarantined_vidmem);
static bool kms_quarantine_exiting, drains;
static void *nv_rs_kms_wq;
static long jiffies;
static u32 rm_frees, vram_frees, kfrees;
static struct nv_rs_modeset_sysmem_park *parked;

static void iounmap(void *p) { (void)p; }
static void vunmap(void *p) { (void)p; }
static void kfree(void *p) { kfrees++; free(p); }
static int kms_zap_mem_bar1_revokers_until(struct nv_rs_kms_memory *m, long deadline, bool permanent)
{ (void)m; (void)deadline; (void)permanent; return drains ? 0 : -1; }
static void nv_rs_modeset_bar1_unmap(u32 gpu, u64 cookie) { (void)gpu; (void)cookie; assert(drains); }
static bool kms_rm_free_confirmed(u32 client, u32 parent, u32 h)
{ (void)client; (void)parent; (void)h; rm_frees++; return true; }
static void nv_rs_modeset_vram_free(u32 gpu, u64 token) { (void)gpu; (void)token; vram_frees++; }
static bool kms_release_entry_rm_handles(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e, bool vram)
{ (void)d; (void)e; (void)vram; return true; }
static void kms_retain_mem_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) { (void)d; (void)e; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
static void kms_release_sysmem_dma(struct nv_rs_kms_mem_entry *e) { (void)e; }
static void kms_release_sysmem_pages(struct nv_rs_kms_mem_entry *e) { (void)e; }
static void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu, u32 client)
{ assert(!parked && gpu == 0x100 && client == 0xc1d0); parked = p; }
"""

QUARANTINE_MAIN = r"""
/* Frees an entry while its BAR1 mappings do not drain: it goes to the quarantine list. */
static struct nv_rs_kms_mem_entry *quarantine(bool scanout_unconfirmed)
{
    struct nv_rs_kms_device dev = { 0x100, 0xc1d0, 77, scanout_unconfirmed };
    struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));

    assert(e);
    INIT_LIST_HEAD(&e->link);
    e->mem.is_vidmem = true;
    e->mem.bar1_phys = e->mem.bar1_cookie = 0x1000;
    e->mem.rm_mem_handle = 0x2001;
    e->mem.rm_ctxdma_handle = 0x3001;
    e->mem.vram_token = 42;
    drains = false;
    rm_frees = vram_frees = kfrees = 0;
    parked = NULL;
    kms_free_memory_entry(&dev, e);
    kms_quarantine_work_fn(NULL);
    assert(!rm_frees && !vram_frees && !kfrees && !parked && !list_empty(&nv_rs_kms_quarantined_vidmem));
    drains = true;
    return e;
}
static void check_parked(struct nv_rs_kms_mem_entry *e)
{
    /* No handle was freed under the head, and the core module has the memory. */
    assert(!rm_frees && !vram_frees && !kfrees && list_empty(&nv_rs_kms_quarantined_vidmem));
    assert(parked == &e->park && parked->owner == e && parked->vram_token == 42 && parked->session_id == 77);
    free(e);
}

int main(void)
{
    struct nv_rs_kms_mem_entry *e;

    /* No head can have it: freed as soon as the mappings have drained. */
    quarantine(false);
    kms_quarantine_work_fn(NULL);
    assert(rm_frees == 2 && vram_frees == 1 && kfrees == 1 && !parked);
    assert(list_empty(&nv_rs_kms_quarantined_vidmem));

    e = quarantine(true);
    kms_quarantine_work_fn(NULL);
    check_parked(e);

    /* The same when the drain is seen only at module exit. */
    e = quarantine(true);
    kms_quarantined_vidmem_free_all();
    check_parked(e);
    return 0;
}
"""


class EvoScanoutHold(unittest.TestCase):
    def test_quarantined_scanout_memory_waits_for_the_client(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        functions = [
            "static void kms_park_retained_mem_list(",
            "static bool kms_quarantine_reclaim_one_drained(",
            "static void kms_quarantine_work_fn(",
            "static void kms_quarantined_vidmem_free_all(",
            "static void kms_free_memory_entry(",
        ]
        compile_and_run_c(
            self,
            "test_evo_quarantine",
            "\n".join([QUARANTINE_PREFIX] + [extract_function(source, name) for name in functions] + [QUARANTINE_MAIN]),
        )

    def test_evo_open_needs_the_frame_counter_mapping(self) -> None:
        source = " ".join(MODESET_SOURCE.read_text(encoding="utf-8").split())
        gate = "(!dev->disp_bar0 || (kms_is_evo(dev) && !dev->disp_fe))) { pr_warn("
        self.assertEqual(source.count(gate), 1)
        self.assertIn("kms_map_disp_bar0(dev);", source[source.index(gate) - 500 : source.index(gate)])

    def test_a_head_never_scans_out_freed_memory(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        functions = [
            "static void kms_free_memory(",
            "static void kms_evo_hold_scanout(",
            "static bool kms_evo_head_holds(",
            "static bool kms_evo_needs_detach(",
            "static bool kms_evo_frame(",
            "static void kms_evo_release_scanout(",
            "static int kms_hw_detach_head_evo(",
            "static int evo987_base_flip(",
            "static int evo987_gop_core_flip(",
            "static int kms_hw_commit_gop_head(",
            "static int kms_hw_commit_head_evo(",
        ]
        holds = extract_block(source, "#define KMS_EVO_HOLD_PRIMARY(head)", "KMS_EVO_HOLD_CORE(head))")
        # The commit path asks the Core channel for a detach; on an EVO device that is this.
        detach = "#define kms_hw_detach_head_core(d, h, audio) kms_hw_detach_head_evo(d, h)\n"
        compile_and_run_c(
            self,
            "test_evo_scanout_hold",
            "\n".join(
                [PREFIX, holds, "#define EVO987_BASE_FLIP_PACKETS 33U\n" + detach]
                + [extract_function(source, name) for name in functions]
                + [MAIN]
            ),
        )

    def test_teardown_detaches_the_heads_that_need_it(self) -> None:
        # kms_evo_needs_detach() itself runs above; teardown has to act on it alone.
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        put = " ".join(extract_function(source, "static void kms_put_device_locked(").split())
        gate = (
            "if (kms_head_needs_quiesce(&dev->heads[i]) || "
            "(kms_is_evo(dev) && kms_evo_needs_detach(dev, (u32)i))) { "
            "need_quiesce = true; "
            "if (kms_hw_detach_head_core(dev, (u32)i, false) == 0) {"
        )
        self.assertTrue(gate in put, "teardown does not detach by kms_evo_needs_detach()")
        self.assertTrue("kms_free_device_mem_list(dev)" in put[put.index(gate) :])


if __name__ == "__main__":
    unittest.main()
