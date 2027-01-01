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
    u32 evo_holds;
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
    char *disp_bar0;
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

static char bar0[0x10000];
static bool gop_restore_on_disable;

/* The mock display. core_arm / base_arm: the ctxdma each channel of head 0 scans out. */
static struct nv_rs_kms_device dev;
static u32 core_arm, base_arm, core_next, base_next;
static bool room, idle_fails, sv_fails, frames_run, latched, gop_head;
static u32 frames, sleeps;

static void kms_bar1_restore_cursor_del_locked(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e)
{ (void)d; (void)e; }

static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e)
{
    (void)d;
    assert(!e->freed);
    /* The point of it all: neither channel reads the memory, and no switch is waiting. */
    assert(e->mem.rm_ctxdma_handle != core_arm && e->mem.rm_ctxdma_handle != base_arm);
    assert(latched);
    e->freed = true;
}

static u32 nv_rs_modeset_evo_rg_dpca(u32 gpu, u32 head) { (void)gpu; (void)head; return frames << 16; }
static void usleep_range(u32 a, u32 b)
{
    (void)a; (void)b;
    sleeps++;
    if (frames_run && ++frames)
        latched = true;
}
static u32 readl(const char *reg) { u32 v; memcpy(&v, reg, 4); return v; }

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
    latched = false;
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
    (void)gpu; (void)head; (void)sor; (void)dpy; (void)khz;
    if (sv_fails || idle_fails)
        return -ETIMEDOUT;
    if (enable == 2) { /* detach: the head stops */
        core_arm = base_arm = 0;
        latched = true;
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
    dev.core_pb.cpu_va = dev.win_pb[0].cpu_va = bar0;
    dev.heads[3].hw_mode = mode; /* what kms_gop_fixed_mode() reports */
    core_arm = base_arm = core_next = base_next = 0;
    gop_head = gop;
    room = frames_run = latched = true;
    idle_fails = sv_fails = gop_restore_on_disable = false;
    if (gop) { /* the GOP's armed surface matches the framebuffers */
        u32 wh = (1080U << 16) | 1920U, storage = 0x01007800, fmt = 0xcf00, ctxdma = 0xf0;

        memcpy(bar0 + 0x468, &wh, 4);
        memcpy(bar0 + 0x46c, &storage, 4);
        memcpy(bar0 + 0x470, &fmt, 4);
        memcpy(bar0 + 0x474, &ctxdma, 4);
        core_arm = ctxdma;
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
/* DRM's last reference goes, after a successful commit once the flip's vblank has passed. */
static void drm_drops(int n)
{
    if (!idle_fails && !sv_fails)
        latched = true;
    kms_free_memory(&dev, &fb[n].mem);
}

/* Mode set to fb 0, flip to 1, failed flip to 2, recovery, disable. `two_surfaces`: NV987D. */
static void flips(u32 core_class, bool gop)
{
    bool two_surfaces = core_class == 0x987dU && !gop;

    reset(core_class, gop);
    assert(commit(0) == 0);
    assert(commit(1) == 0);
    /* The flip is done, and DRM drops fb 0: the Core of NV987D still has it. */
    drm_drops(0);
    assert(fb[0].freed == !two_surfaces);

    /* This flip fails: the head stays on fb 1. DRM drops fb 1, and then the new one as well
     * when its recovery gives up. Both stay. */
    idle_fails = true;
    assert(commit(2) < 0);
    drm_drops(1);
    drm_drops(2);
    assert(!fb[1].freed && !fb[2].freed);

    /* A commit refused before its kickoff changes nothing, and holds nothing new. */
    idle_fails = false;
    room = false;
    assert(commit(3) == -EBUSY);
    assert(!fb[3].evo_holds && fb[3].mem.refcount == 1);
    assert(!fb[1].freed && !fb[2].freed);
    room = true;

    /* No frame passes, so the next flip is not seen to latch: still nothing goes. */
    frames_run = false;
    assert(commit(3) == 0);
    assert(!fb[1].freed && !fb[2].freed);
    /* The flip after it is seen, and ends both. */
    frames_run = true;
    assert(commit(4) == 0);
    assert(fb[1].freed && fb[2].freed && !fb[3].freed && fb[3].mem.refcount == 1);

    /* DRM still has the old framebuffer in a normal flip: no waiting. */
    sleeps = 0;
    assert(commit(3) == 0 && sleeps == 0);
    assert(commit(3) == 0 && fb[3].mem.refcount == 2); /* held once, however often */

    if (gop)
        return;
    /* A disable whose detach is not confirmed keeps all; the confirmed one frees all. */
    drm_drops(3);
    sv_fails = true;
    assert(commit(-1) == -EBUSY && dev.heads[0].hw_detach_pending);
    assert(!fb[3].freed && kms_evo_head_holds(&dev, 0));
    sv_fails = false;
    assert(commit(-1) == 0);
    assert(fb[3].freed && !kms_evo_head_holds(&dev, 0));
    assert(!two_surfaces || fb[0].freed);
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
    assert(fb[0].freed && fb[1].freed && !fb[2].freed);

    /* A GOP head that DRM turns off stays lit on its framebuffer: the head is inactive, and
     * teardown has to detach it before the memory goes. */
    reset(0x987dU, true);
    assert(commit(0) == 0);
    assert(commit(-1) == 0 && !dev.heads[0].hw_active);
    drm_drops(0);
    assert(!fb[0].freed && kms_evo_head_holds(&dev, 0) && !kms_evo_head_holds(&dev, 1));
    sv_fails = true;
    assert(kms_hw_detach_head_evo(&dev, 0) != 0);
    assert(!fb[0].freed && kms_evo_head_holds(&dev, 0));
    sv_fails = false;
    assert(kms_hw_detach_head_evo(&dev, 0) == 0);
    assert(fb[0].freed && !kms_evo_head_holds(&dev, 0));

    /* The GOP surface restore: a failed one ends nothing. */
    reset(0x987dU, true);
    gop_restore_on_disable = true;
    assert(commit(0) == 0);
    drm_drops(0);
    idle_fails = true;
    assert(commit(-1) < 0 && dev.heads[0].hw_active && !fb[0].freed);
    idle_fails = false;
    assert(commit(-1) == 0 && !dev.heads[0].hw_active && fb[0].freed);
    return 0;
}
"""


class EvoScanoutHold(unittest.TestCase):
    def test_a_head_never_scans_out_freed_memory(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        functions = [
            "static void kms_free_memory(",
            "static void kms_evo_hold_scanout(",
            "static bool kms_evo_head_holds(",
            "static bool kms_evo_wait_latched(",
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

    def test_teardown_detaches_every_head_that_holds_memory(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        put = extract_function(source, "static void kms_put_device_locked(")
        check = put.index("kms_evo_head_holds(dev, (u32)i)")
        detach = put.index("kms_hw_detach_head_core(dev, (u32)i, false)")
        self.assertLess(check, detach)
        self.assertLess(detach, put.index("kms_free_device_mem_list(dev)", detach))


if __name__ == "__main__":
    unittest.main()
