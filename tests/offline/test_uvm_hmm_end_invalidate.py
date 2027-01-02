"""A CPU invalidation during a GPU's end waits while the GPU can still confirm a TLB invalidate.

From its ENDING mark until its DMA stop is confirmed, a GA10x GPU is no longer published, but ga10x.rs keeps it
reachable for HMM until nv_rs_uvm_vid_area_ending has retired every HMM mapping of it (nv_rs_uvm_hmm_gpu_unmap). The
uvm_node.c functions run on the host against a fixture whose retire pass confirms only once a scripted number of
attempts failed:

- a callback during the end goes on trying while the GPU is reachable, and the unconfirmed attempt is confirmed by a
  later one instead of leaving the GPU a writable translation;
- one that the GPU never confirms stops after NV_RS_UVM_HMM_END_MS, each try's own wait for the GPU counted (the end
  waits for nv_rs_uvm_lock, which a task reclaiming into the callback may hold), and one whose GPU is out of reach
  stops at once;
- the end's own unmap retires every block of its GPU, the orphans' too but not a lost tree's, and only those, under
  nv_rs_uvm_lock and nv_rs_hmm_lock, with one TLB invalidate a round for all of them, and tries again while the GPU is
  reachable, for at most NV_RS_UVM_HMM_END_MS.

The notifier itself (nv_rs_hmm_invalidate, hmm_adapter.c) reports an unmap of the block's pages to the deferred faults
(nv_rs_uvm_hmm_vma_unmapped) before it retires them, clamped to the block, and reports no other event.

A page that failed because its block could not be made (no notifier then) is not held against the mapping a denial finds
(nv_rs_uvm_hmm_deny): the denial makes the block first, and confirms the failure only when that fails again. One that
hmm_range_fault failed for (past the end of a mapped file) is looked up again by the denial, and resolved again when it
is there now.
"""

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"
ADAPTER = ROOT / "kernel-open/nvidia/hmm_adapter.c"


def definition(source, pattern, name):
    match = re.search(pattern, source)
    if match is None:
        raise AssertionError(f"{name} not found in {SOURCE}")
    return match.group()


def function(source, name):
    return definition(
        source,
        rf"(?m)^(?:static )?(?:bool|int|long|void) {name}\([^)]*\)\n\{{[\s\S]*?\n\}}",
        name,
    )


def define(source, name):
    return definition(source, rf"(?m)^#define {name} .*$", name)


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

typedef uint32_t u32;
typedef uint64_t u64;
#define PAGE_SHIFT 12
#define NV_RS_HMM_BLOCK_SIZE (2ULL << 20)
#define NV_RS_HMM_BLOCK_PAGES 512
#define max(a, b) ((a) > (b) ? (a) : (b))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
static void list_add_tail(struct list_head *node, struct list_head *head)
{
    node->prev = head->prev;
    node->next = head;
    head->prev->next = node;
    head->prev = node;
}
#define list_for_each_entry(pos, head, member)                                                                       \
    for (pos = container_of((head)->next, __typeof__(*pos), member); &pos->member != (head);                         \
         pos = container_of(pos->member.next, __typeof__(*pos), member))

struct nv_rs_hmm_block {
    u32 gpu_id;
    u64 start, end;
    int invalidating;
    u64 invalidations;
    bool lost;
    struct list_head link;
    /* fixture: the range retired by the last pass, the passes (or unmaps) and the releases after a confirmation */
    u64 first, last;
    unsigned passes, released;
};
struct nv_rs_uvm_handle {
    struct list_head link;
    struct list_head hmm_blocks;
};
static struct list_head nv_rs_uvm_handles = LIST_HEAD_INIT(nv_rs_uvm_handles);
static struct list_head nv_rs_hmm_orphans = LIST_HEAD_INIT(nv_rs_hmm_orphans);

/* time in ms (HZ 1000): initial lock waits, sleeps and unconfirmed TLB waits advance it */
static unsigned long jiffies, lock_wait;
#define msecs_to_jiffies(m) ((unsigned long)(m))
#define time_after(a, b) ((long)((b) - (a)) < 0)
/* the GPU's TLB poll timeout, spent by each try it does not confirm */
#define POLL 200

/* the GPU: published (not ending), reachable for a TLB invalidate, and how many attempts fail before one confirms */
static bool published, reachable;
static unsigned failing;
static unsigned attempts, sleeps, kept_logs;
static bool uvm_locked, hmm_locked;

struct mutex { int unused; };
static struct mutex nv_rs_uvm_lock;
static void mutex_lock(struct mutex *m)
{
    assert(m == &nv_rs_uvm_lock && !uvm_locked && !hmm_locked);
    jiffies += lock_wait;
    uvm_locked = true;
}
static void mutex_unlock(struct mutex *m) { assert(m == &nv_rs_uvm_lock && uvm_locked && !hmm_locked); uvm_locked = false; }
static void nv_rs_hmm_lock(void)
{
    assert(!hmm_locked);
    jiffies += lock_wait;
    lock_wait = 0;
    hmm_locked = true;
}
static void nv_rs_hmm_unlock(void) { assert(hmm_locked); hmm_locked = false; }
static void msleep(unsigned ms) { assert(ms == 1 && !hmm_locked); sleeps++; jiffies += ms; }
#define pr_err_ratelimited(...) (kept_logs++)
#define pr_err(...) (kept_logs++)

bool nv_rs_uvm_hmm_gpu_ending(u32 gpu_id) { assert(hmm_locked); (void)gpu_id; return !published; }
bool nv_rs_uvm_hmm_gpu_flushable(u32 gpu_id) { assert(hmm_locked); (void)gpu_id; return published || reachable; }

/* one TLB invalidate of the GPU: confirmed once `failing` attempts failed, each failure spending POLL */
static bool confirms(void)
{
    attempts++;
    if (!(published || reachable) || failing) {
        if (failing)
            failing--;
        jiffies += POLL;
        return false;
    }
    return true;
}

static bool nv_rs_uvm_hmm_tlb_invalidate(u32 gpu_id) { assert(hmm_locked); (void)gpu_id; return confirms(); }

static bool nv_rs_uvm_hmm_retire_pass(struct nv_rs_hmm_block *block, u64 first, u64 last)
{
    assert(hmm_locked);
    block->passes++;
    block->first = first;
    block->last = last;
    return confirms();
}

/* every block has a page to retire */
static bool nv_rs_uvm_hmm_retire_unmap(struct nv_rs_hmm_block *block, u64 first, u64 last, bool *mapped_left)
{
    assert(hmm_locked);
    (void)mapped_left;
    block->passes++;
    block->first = first;
    block->last = last;
    return true;
}

static void nv_rs_uvm_hmm_retire_release(struct nv_rs_hmm_block *block, u64 first, u64 last)
{
    assert(hmm_locked && first == 0 && last == NV_RS_HMM_BLOCK_PAGES - 1);
    block->released++;
}
"""

CHECKS = r"""
static void reset(bool is_published, bool is_reachable, unsigned fail)
{
    published = is_published;
    reachable = is_reachable;
    failing = fail;
    attempts = sleeps = kept_logs = 0;
}

/* the notifier calls it under nv_rs_hmm_lock */
static void invalidate(struct nv_rs_hmm_block *b, u64 start, u64 end)
{
    nv_rs_hmm_lock();
    nv_rs_uvm_hmm_invalidate((u64)(uintptr_t)b, start, end);
    nv_rs_hmm_unlock();
}

static struct nv_rs_hmm_block block_at(u32 gpu_id)
{
    struct nv_rs_hmm_block b = { .gpu_id = gpu_id, .start = 0x40000000, .end = 0x40200000 };
    return b;
}

int main(void)
{
    struct nv_rs_hmm_block b = block_at(1);

    /* a live GPU: tried until confirmed */
    reset(true, true, 5);
    invalidate(&b, 0x40001000, 0x40003000);
    assert(attempts == 6 && sleeps == 5 && kept_logs == 0 && b.invalidating == 0);
    assert(b.first == 1 && b.last == 2);

    /* its end has begun, but it can still confirm: the unconfirmed attempt does not end the wait */
    reset(false, true, 3);
    invalidate(&b, 0x40000000, 0x40001000);
    assert(attempts == 4 && sleeps == 3 && kept_logs == 0 && b.invalidating == 0);

    /* a GPU that never confirms during its end: NV_RS_UVM_HMM_END_MS from the first try, its TLB waits counted, then
     * the pages stay held */
    reset(false, true, 1000000);
    unsigned long t0 = jiffies;
    invalidate(&b, 0x40000000, 0x40001000);
    assert(kept_logs == 1 && attempts > 1 && sleeps == attempts - 1);
    assert(jiffies - t0 <= NV_RS_UVM_HMM_END_MS + POLL + 1);
    assert(b.invalidating == 0);

    /* out of reach (the end retired its mappings, or its hardware is gone): one attempt */
    reset(false, false, 0);
    invalidate(&b, 0x40000000, 0x40001000);
    assert(attempts == 1 && sleeps == 0 && kept_logs == 1);

    /* outside the block: nothing to do */
    reset(false, false, 0);
    invalidate(&b, 0x50000000, 0x50001000);
    assert(attempts == 0);

    /* the end's unmap: every block of the GPU, whole, an orphan's too but not a lost tree's, and no other GPU's;
     * one TLB invalidate for all of them, then each block's released pages go */
    struct nv_rs_uvm_handle h1 = { 0 }, h2 = { 0 };
    struct nv_rs_hmm_block a1 = block_at(7), a2 = block_at(9), c1 = block_at(7), o1 = block_at(7), o2 = block_at(7);
    struct nv_rs_hmm_block *all[] = { &a1, &a2, &c1, &o1, &o2 };
    o2.lost = true;
    h1.hmm_blocks.next = h1.hmm_blocks.prev = &h1.hmm_blocks;
    h2.hmm_blocks.next = h2.hmm_blocks.prev = &h2.hmm_blocks;
    list_add_tail(&h1.link, &nv_rs_uvm_handles);
    list_add_tail(&h2.link, &nv_rs_uvm_handles);
    list_add_tail(&a1.link, &h1.hmm_blocks);
    list_add_tail(&a2.link, &h1.hmm_blocks);
    list_add_tail(&c1.link, &h2.hmm_blocks);
    list_add_tail(&o1.link, &nv_rs_hmm_orphans);
    list_add_tail(&o2.link, &nv_rs_hmm_orphans);
    reset(false, true, 0);
    nv_rs_uvm_hmm_gpu_unmap(7);
    assert(a1.passes == 1 && c1.passes == 1 && o1.passes == 1 && a2.passes == 0 && o2.passes == 0);
    assert(attempts == 1 && a1.released == 1 && c1.released == 1 && o1.released == 1 && o2.released == 0);
    assert(kept_logs == 0 && sleeps == 0);
    assert(a1.first == 0 && a1.last == NV_RS_HMM_BLOCK_PAGES - 1 && o1.last == NV_RS_HMM_BLOCK_PAGES - 1);
    assert(!uvm_locked && !hmm_locked);

    /* Each initial lock wait exceeds the budget. The first failed flush must still get a retry. */
    for (unsigned k = 0; k < 5; k++)
        all[k]->passes = all[k]->released = 0;
    reset(false, true, 1);
    lock_wait = NV_RS_UVM_HMM_END_MS + 1;
    nv_rs_uvm_hmm_gpu_unmap(7);
    assert(a1.passes == 2 && c1.passes == 2 && o1.passes == 2 && attempts == 2 && sleeps == 1 && kept_logs == 0);
    assert(a1.released == 1 && c1.released == 1 && o1.released == 1);

    /* never confirmed: tried for NV_RS_UVM_HMM_END_MS in all, one TLB wait a round whatever the number of blocks,
     * then logged and nothing released */
    for (unsigned k = 0; k < 5; k++)
        all[k]->passes = all[k]->released = 0;
    reset(false, true, 1000000);
    t0 = jiffies;
    nv_rs_uvm_hmm_gpu_unmap(7);
    assert(kept_logs == 1 && attempts == a1.passes && attempts > 1 && sleeps == attempts - 1);
    assert(jiffies - t0 <= NV_RS_UVM_HMM_END_MS + POLL + 1);
    assert(a1.released == 0 && c1.released == 0 && o1.released == 0);

    /* out of reach: one round, logged */
    reset(false, false, 0);
    a1.passes = 0;
    nv_rs_uvm_hmm_gpu_unmap(7);
    assert(a1.passes == 1 && sleeps == 0 && kept_logs == 1);
    assert(!uvm_locked && !hmm_locked);
    puts("ok");
    return 0;
}
"""


def program(source):
    return (
        FIXTURE,
        define(source, "NV_RS_UVM_HMM_END_MS"),
        function(source, "nv_rs_uvm_hmm_invalidate"),
        function(source, "nv_rs_uvm_hmm_gpu_block_step"),
        function(source, "nv_rs_uvm_hmm_gpu_blocks_step"),
        function(source, "nv_rs_uvm_hmm_gpu_unmap"),
        CHECKS,
    )


RETIRE_FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint64_t u64;
struct nv_rs_hmm_block {
    unsigned gpu_id, slot[2];
    void *dev;
    bool mapped[2], held[2];
    u64 dma[2], pfn[2], stale_dma[2], stale_pfn[2];
};
#define test_bit(i, bits) ((bits)[i])
#define clear_bit(i, bits) ((bits)[i] = false)
static bool test_and_set_bit(u64 i, bool *bits) { bool old = bits[i]; bits[i] = true; return old; }
static bool test_and_clear_bit(u64 i, bool *bits) { bool old = bits[i]; bits[i] = false; return old; }

static unsigned clears[2], flushes, gets[2], pfn_puts[2], unmaps[2];
static bool nv_rs_uvm_hmm_clear_pte(const unsigned *slot, unsigned gpu_id)
{
    clears[*slot]++;
    return *slot != 1 || clears[1] > 1;
}
/* the deferred-page notification of the real one (nv_rs_uvm_hmm_unmapped) has nothing to resolve here */
static bool nv_rs_uvm_hmm_cleared(struct nv_rs_hmm_block *block, u64 i)
{
    return nv_rs_uvm_hmm_clear_pte(&block->slot[i], block->gpu_id);
}
static bool nv_rs_uvm_hmm_tlb_invalidate(unsigned gpu_id)
{
    assert(clears[0] == 1 && clears[1] == (flushes ? 2 : 1));
    flushes++;
    return flushes != 2;
}
static void nv_rs_hmm_pfn_get(u64 pfn) { assert(pfn == 10 || pfn == 11); gets[pfn - 10]++; }
static void nv_rs_hmm_pfn_put(u64 pfn)
{
    if (!pfn) return; /* stale_drop also passes an empty PFN */
    assert((pfn == 10 && flushes == 1) || (pfn == 11 && flushes == 3));
    pfn_puts[pfn - 10]++;
}
static void nv_rs_hmm_dma_unmap(void *dev, u64 dma)
{
    assert((dma == 20 && flushes == 1) || (dma == 21 && flushes == 3));
    unmaps[dma - 20]++;
}
"""

RETIRE_CHECKS = r"""
int main(void)
{
    struct nv_rs_hmm_block b = {
        .slot = {0, 1}, .mapped = {true, true}, .dma = {20, 21}, .pfn = {10, 11},
    };
    /* A confirmed flush releases only the page whose PTE was cleared. */
    assert(!nv_rs_uvm_hmm_retire_pass(&b, 0, 1));
    assert(flushes == 1 && !b.mapped[0] && !b.held[0] && !b.dma[0] && !b.pfn[0]);
    assert(unmaps[0] == 1 && pfn_puts[0] == 1);
    assert(b.mapped[1] && b.held[1] && b.dma[1] == 21 && b.pfn[1] == 11);
    assert(gets[1] == 1 && !unmaps[1] && !pfn_puts[1]);

    /* The second PTE now clears, but its flush fails. Retry the flush alone before releasing the page. */
    assert(!nv_rs_uvm_hmm_retire_pass(&b, 0, 1));
    assert(flushes == 2 && !b.mapped[1] && b.held[1] && b.dma[1] == 21 && b.pfn[1] == 11);
    assert(!unmaps[1] && !pfn_puts[1]);
    assert(nv_rs_uvm_hmm_retire_pass(&b, 0, 1));
    assert(flushes == 3 && clears[0] == 1 && clears[1] == 2);
    assert(!b.mapped[1] && !b.held[1] && !b.dma[1] && !b.pfn[1]);
    for (unsigned i = 0; i < 2; i++)
        assert(gets[i] == 1 && pfn_puts[i] == 1 && unmaps[i] == 1);
    return 0;
}
"""

UNMAP_FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define max(a, b) ((a) > (b) ? (a) : (b))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
enum mmu_notifier_event {
    MMU_NOTIFY_UNMAP, MMU_NOTIFY_CLEAR, MMU_NOTIFY_PROTECTION_VMA, MMU_NOTIFY_PROTECTION_PAGE, MMU_NOTIFY_SOFT_DIRTY,
    MMU_NOTIFY_RELEASE, MMU_NOTIFY_MIGRATE, MMU_NOTIFY_EXCLUSIVE,
};
struct mmu_notifier_range { u64 start, end; enum mmu_notifier_event event; void *owner; bool blockable; };
struct mmu_interval_notifier { unsigned long seq; };
struct nv_rs_hmm_notifier { struct mmu_interval_notifier mni; u64 cookie; };
struct nv_rs_hmm_block { u32 gpu_id; u64 va_space, start, end; bool treeless; };
struct mutex { bool locked; };
static struct mutex nv_rs_hmm_mutex;
static void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = true; }
static void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = false; }
static void mmu_interval_set_seq(struct mmu_interval_notifier *mni, unsigned long seq) { mni->seq = seq; }
static bool mmu_notifier_range_blockable(const struct mmu_notifier_range *range) { return range->blockable; }
static int owner;
static void *nv_rs_hmm_devmem_owner_id(void) { return &owner; }

static unsigned gone, retired;
static u64 gone_start, gone_end;
static void nv_rs_uvm_hmm_mapping_gone(u32 gpu_id, u64 va_space, u64 start, u64 end)
{
    assert(nv_rs_hmm_mutex.locked && gpu_id == 3 && va_space == 0x7000 && !retired);
    gone++;
    gone_start = start;
    gone_end = end;
}
static void nv_rs_uvm_hmm_invalidate(u64 cookie, u64 start, u64 end)
{
    assert(nv_rs_hmm_mutex.locked && cookie && start < end);
    retired++;
}
"""

UNMAP_CHECKS = r"""
static struct nv_rs_hmm_block block = { .gpu_id = 3, .va_space = 0x7000, .start = 0x40000000, .end = 0x40200000 };

static bool notify(enum mmu_notifier_event event, void *by, bool blockable)
{
    struct nv_rs_hmm_notifier n = { .cookie = (u64)(uintptr_t)&block };
    struct mmu_notifier_range range = {
        .start = 0x3ff00000, .end = 0x40003000, .event = event, .owner = by, .blockable = blockable,
    };

    gone = retired = 0;
    return nv_rs_hmm_invalidate(&n.mni, &range, 5);
}

int main(void)
{
    static const enum mmu_notifier_event others[] = {
        MMU_NOTIFY_CLEAR, MMU_NOTIFY_PROTECTION_VMA, MMU_NOTIFY_PROTECTION_PAGE, MMU_NOTIFY_MIGRATE,
    };

    assert(notify(MMU_NOTIFY_UNMAP, NULL, true));
    assert(gone == 1 && retired == 1 && gone_start == 0x40000000 && gone_end == 0x40003000);
    /* the mapping stays: the pages are retired, nothing is reported */
    for (unsigned i = 0; i < sizeof(others) / sizeof(others[0]); i++)
        assert(notify(others[i], NULL, true) && !gone && retired == 1);
    /* the driver's own migration, the mm's release, and a range that may not block */
    assert(notify(MMU_NOTIFY_MIGRATE, &owner, true) && !gone && !retired);
    assert(notify(MMU_NOTIFY_RELEASE, NULL, true) && !gone && !retired);
    assert(!notify(MMU_NOTIFY_CLEAR, NULL, false) && !gone && !retired);
    /* its tree went: another process's tree may have its name, so only the block's pages are retired */
    block.treeless = true;
    assert(notify(MMU_NOTIFY_UNMAP, NULL, true) && !gone && retired == 1);
    assert(!nv_rs_hmm_mutex.locked);
    return 0;
}
"""

DENY_FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define NV_RS_UVM_HMM_PASS_MAX 4
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
struct list_head { struct list_head *next, *prev; };
#define list_for_each_entry(pos, head, member)                                                                       \
    for (pos = container_of((head)->next, __typeof__(*pos), member); &pos->member != (head);                         \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
struct mm_struct { bool busy, locked; };
struct nv_rs_hmm_block { void *notifier; };
struct nv_rs_hmm_devmem;
struct nv_rs_hmm_migration;
struct nv_rs_uvm_handle { struct list_head link; void *state; struct mm_struct *mm; };

/* the VMA at the page, the memory for its block, and the block once made */
static bool vma_there, vma_writable, vma_io, no_memory;
static struct nv_rs_hmm_block the_block, *made;
static unsigned blocks_tried;
/* another mapping of the process, and memory again, after the denial's try for the block: the mapping waits for the
 * mmap_lock */
static bool remap;
static unsigned remapped;

static struct mm_struct mm;
static struct nv_rs_uvm_handle file = { .mm = &mm };
static struct list_head nv_rs_uvm_handles = { &file.link, &file.link };

struct mutex { bool locked; };
static struct mutex nv_rs_uvm_lock, nv_rs_uvm_hmm_block_mutex;
static bool node_locked, block_mutex_busy;
static bool mutex_trylock(struct mutex *m)
{
    assert(!m->locked);
    if (m == &nv_rs_uvm_hmm_block_mutex && block_mutex_busy)
        return false;
    m->locked = true;
    return true;
}
static void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = false; }
static bool nv_rs_rmapi_node_trylock(void)
{
    assert(!node_locked && !nv_rs_uvm_lock.locked);
    if (remap && !mm.locked) {
        remapped++;
        vma_there = true;
        no_memory = false;
    }
    node_locked = true;
    return true;
}
static void nv_rs_rmapi_node_unlock(void) { assert(node_locked); node_locked = false; }
static bool mmap_read_trylock(struct mm_struct *m) { assert(!m->locked); m->locked = !m->busy; return m->locked; }
static void mmap_read_unlock(struct mm_struct *m) { assert(m->locked); m->locked = false; }
static struct mm_struct *nv_rs_uvm_mm_retain(struct nv_rs_uvm_handle *h) { return h->mm; }
static void nv_rs_uvm_mm_release(struct nv_rs_uvm_handle *h) { assert(h == &file); }

static int nv_rs_hmm_vma_check(struct mm_struct *m, u64 addr, u64 *start, u64 *end, bool *writable, bool *io_pfnmap)
{
    assert(m->locked);
    if (!vma_there)
        return -EFAULT;
    *start = 0x40000000;
    *end = 0x40200000;
    *writable = vma_writable;
    *io_pfnmap = vma_io;
    return 0;
}
/* the block is made with the mmap_lock alone held: its allocation may reclaim */
static struct nv_rs_hmm_block *nv_rs_uvm_hmm_block(struct nv_rs_uvm_handle *va, struct mm_struct *m, u32 gpu_id,
                                                   u64 va_space, u64 addr, u64 vm_start, u64 vm_end)
{
    assert(va == &file && m->locked && !node_locked && !nv_rs_uvm_lock.locked && vm_start && vm_end);
    assert(nv_rs_uvm_hmm_block_mutex.locked);
    blocks_tried++;
    if (!made && !no_memory)
        made = &the_block;
    return made;
}

static bool nv_rs_uvm_hmm_migration;
/* the mm's notifier is there; the worker never sleeps on the mmap_lock for it */
static int nv_rs_uvm_mm_notifier_ensure(struct nv_rs_uvm_handle *va, struct mm_struct *m, bool try)
{
    assert(va == &file && m == &mm && try);
    return 0;
}
static bool nv_rs_hmm_must_use_sysmem(struct mm_struct *m, u64 addr) { return true; }
static void nv_rs_hmm_devmem_free_page(struct nv_rs_hmm_devmem *devmem, u64 vid) { assert(false); }
static void nv_rs_hmm_migration_free(struct nv_rs_hmm_migration *m) { }
/* hmm_range_fault for the page, with the mmap_lock alone held: it may do I/O */
static int page_err = -EFAULT;
static unsigned lookups;
static int nv_rs_hmm_range_fault(void *notifier, u64 addr, u64 n, bool write, u64 *pfn, unsigned long *seq)
{
    assert(mm.locked && !node_locked && !nv_rs_uvm_lock.locked && !nv_rs_uvm_hmm_block_mutex.locked);
    assert(addr == 0x40001000 && n == 1);
    lookups++;
    return page_err;
}

/* one failed page to confirm; what the recheck was told, and the cancels */
static bool denied, write_failed, in_va_range;
static unsigned rechecks, cancels;
static bool told_ok;
static bool nv_rs_uvm_hmm_next_denied(void **state, u32 *gpu_id, u64 *va_space, u64 *address, bool *write,
                                      bool *pageable)
{
    if (!denied)
        return false;
    denied = false;
    *state = file.state;
    *gpu_id = 3;
    *va_space = 0x7000;
    *address = 0x40001000;
    *write = write_failed;
    *pageable = !in_va_range;
    return true;
}
static bool nv_rs_uvm_hmm_recheck(u32 gpu_id, u64 va_space, u64 address, bool page_ok)
{
    assert(node_locked && mm.locked && nv_rs_uvm_lock.locked && gpu_id == 3 && address == 0x40001000);
    rechecks++;
    told_ok = page_ok;
    return !page_ok || in_va_range;
}
static void nv_rs_uvm_hmm_cancel_denied(u32 gpu_id) { assert(node_locked && mm.locked); cancels++; }
"""

DENY_STUBS = r"""
static void nv_rs_uvm_hmm_prealloc(struct nv_rs_uvm_deferred *d) { assert(false); }
static void nv_rs_uvm_hmm_migrate(struct nv_rs_uvm_deferred *d, bool writable) { assert(false); }
static struct nv_rs_uvm_denial nv_rs_uvm_hmm_denials[NV_RS_UVM_HMM_PASS_MAX];
"""

DENY_CHECKS = r"""
static struct nv_rs_uvm_deferred fault(bool write)
{
    struct nv_rs_uvm_deferred d = { .va = &file, .mm = &mm, .gpu_id = 3, .va_space = 0x7000, .addr = 0x40001000,
                                    .write = write };

    nv_rs_uvm_hmm_fault(&d);
    assert(!mm.locked);
    return d;
}

static void deny(bool write)
{
    rechecks = cancels = blocks_tried = lookups = 0;
    denied = true;
    write_failed = write;
    nv_rs_uvm_hmm_deny();
    assert(!node_locked && !mm.locked && !nv_rs_uvm_lock.locked && !nv_rs_uvm_hmm_block_mutex.locked);
}

int main(void)
{
    struct nv_rs_uvm_deferred d;

    file.link.next = file.link.prev = &nv_rs_uvm_handles;
    file.state = &file;

    /* no memory for the block: the failure is not one of an allowing mapping */
    vma_there = no_memory = true;
    d = fault(false);
    assert(d.err == -ENOMEM && !d.page_ok && !d.block);
    /* still none at the denial: confirmed for that, tried once */
    deny(false);
    assert(blocks_tried == 1 && rechecks == 1 && !told_ok && cancels == 1);
    /* memory again: the denial makes the block, and the page is resolved again */
    no_memory = false;
    page_err = 0;
    deny(false);
    assert(blocks_tried == 1 && made && rechecks == 1 && told_ok && !cancels);
    /* a page found is the process's to access: a failure from here on is the DMA mapping's or the PTE's */
    d = fault(false);
    assert(!d.err && d.page_ok && d.block == made);
    /* past the end of its file: the mapping allows the access, the page is not there. The denial finds the same */
    page_err = -EFAULT;
    d = fault(false);
    assert(d.err == -EFAULT && !d.page_ok && d.block == made);
    deny(false);
    assert(lookups == 1 && rechecks == 1 && !told_ok && cancels == 1);
    /* the file grew since, without an unmap: the page is there at the denial, and is resolved again */
    page_err = 0;
    deny(false);
    assert(lookups == 1 && rechecks == 1 && told_ok && !cancels);
    /* the page changes while it is looked up: neither confirmed nor resolved again */
    page_err = -EBUSY;
    deny(false);
    assert(lookups == 1 && !rechecks && !cancels);
    page_err = 0;

    /* a mapping that does not allow the access: no block is made for it, and the failure is confirmed */
    made = NULL;
    blocks_tried = 0;
    d = fault(true);
    assert(d.err == -EFAULT && !d.page_ok && !blocks_tried);
    deny(true);
    assert(!blocks_tried && rechecks == 1 && !told_ok && cancels == 1);
    vma_there = false;
    deny(false);
    assert(!blocks_tried && rechecks == 1 && !told_ok && cancels == 1);
    /* one that allows it, without memory for its block: no mapping replaces it between that try and the answer, which
     * is the tried mapping's alone */
    vma_there = no_memory = remap = true;
    deny(false);
    assert(blocks_tried == 1 && !remapped && rechecks == 1 && !told_ok && cancels == 1);
    /* one that comes later has a try of its own */
    remap = no_memory = false;
    deny(false);
    assert(blocks_tried == 1 && rechecks == 1 && told_ok && !cancels);
    /* a UVM_MIGRATE adding a block: neither confirmed nor resolved again */
    block_mutex_busy = true;
    deny(false);
    assert(!blocks_tried && !rechecks && !cancels);
    block_mutex_busy = false;
    /* the mmap_lock busy: the same */
    mm.busy = true;
    deny(false);
    assert(!rechecks && !cancels);
    mm.busy = false;
    /* a VA range covers the address: neither a block nor a look at the page, the recheck decides alone */
    made = NULL;
    in_va_range = true;
    deny(false);
    assert(!blocks_tried && !lookups && !made && rechecks == 1 && told_ok && cancels == 1);
    return 0;
}
"""


class HmmEndInvalidateTest(unittest.TestCase):
    def test_a_failure_without_a_block_is_not_held_against_a_later_mapping(self):
        source = SOURCE.read_text(encoding="utf-8")
        structs = (definition(source, rf"(?m)^struct {s} \{{[\s\S]*?\n\}};", s)
                   for s in ("nv_rs_uvm_deferred", "nv_rs_uvm_denial"))
        helpers = ("vma", "fault", "denial_check", "deny")
        self.run_fixture((
            DENY_FIXTURE,
            *structs,
            DENY_STUBS,
            *(function(source, "nv_rs_uvm_hmm_" + h) for h in helpers),
            DENY_CHECKS,
        ))

    def test_the_notifier_reports_an_unmap_and_no_other_event(self):
        self.run_fixture((
            UNMAP_FIXTURE,
            function(SOURCE.read_text(encoding="utf-8"), "nv_rs_uvm_hmm_vma_unmapped"),
            function(ADAPTER.read_text(encoding="utf-8"), "nv_rs_hmm_invalidate"),
            UNMAP_CHECKS,
        ))

    def test_confirmed_flush_retries_failed_pte_clear_before_release(self):
        source = SOURCE.read_text(encoding="utf-8")
        helpers = ("stale_drop", "page_drop", "page_hold", "retire_unmap", "retire_release", "retire_pass")
        self.run_fixture((RETIRE_FIXTURE, *(function(source, "nv_rs_uvm_hmm_" + h) for h in helpers), RETIRE_CHECKS))

    def test_an_invalidation_during_the_end_waits_while_the_gpu_can_confirm(self):
        self.run_fixture(program(SOURCE.read_text(encoding="utf-8")))

    def run_fixture(self, parts):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "uvm-hmm-end-invalidate.c"
            binary = Path(tmp) / "uvm-hmm-end-invalidate"
            src.write_text("\n".join(parts))
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", "-Wextra", "-Werror",
                 "-Wno-unused-parameter", "-Wno-unused-function", src, "-o", binary],
                check=True,
            )
            subprocess.run([binary], check=True, timeout=10)


if __name__ == "__main__":
    unittest.main()
