"""Check both system-memory CAS widths at the last aligned word of a page."""
import subprocess
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .test_rmapi_amdv1_nl7_guard import RMAPI_NODE_C, cc_cmd, extract_c_function
else:
    from test_rmapi_amdv1_nl7_guard import RMAPI_NODE_C, cc_cmd, extract_c_function


STUBS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define PAGE_SHIFT 12
#define PAGE_SIZE (1u << PAGE_SHIFT)
#define NV_RS_STATUS_INVALID_ARGUMENT 1
#define NV_RS_STATUS_NO_MEMORY 2
#define NV_RS_STATUS_NOT_SUPPORTED 3
#define mutex_lock(lock) do { assert(!locked); locked = true; } while (0)
#define mutex_unlock(lock) do { assert(locked); locked = false; } while (0)
#define cmpxchg __sync_val_compare_and_swap
#define cmpxchg64 __sync_val_compare_and_swap

struct nv_rs_rmapi_alloc { bool external_dma, writable; u64 count; void *kernel; };
struct nv_rs_dma_check_ctx { struct nv_rs_rmapi_alloc *alloc; u64 offset, length; bool needs_sync; };
static bool locked;
static struct nv_rs_rmapi_alloc memory = { .writable = true, .count = 1 };
static struct nv_rs_rmapi_alloc *nv_rs_rmapi_alloc_find(u64 token) { return token == 7 ? &memory : NULL; }
static int nv_rs_rmapi_kernel_mapped_locked(struct nv_rs_rmapi_alloc *alloc) { return !alloc->kernel; }
static int nv_rs_rmapi_has_pending_dma_unmap_locked(struct nv_rs_rmapi_alloc *alloc, u64 start, u64 count)
{
    assert(locked && alloc == &memory && start == 0 && count == 1);
    return 0;
}
#define nv_rs_dma_reg_for_each_alloc(alloc, callback, ctx) ((void)(ctx))
static int nv_rs_rmapi_has_bounced_alias_locked(struct nv_rs_rmapi_alloc *alloc, u64 offset, u64 length)
{
    /* The 64-bit access can fit even if only four bytes were validated. */
    assert(locked && alloc == &memory && offset == PAGE_SIZE - sizeof(word) && length == sizeof(word));
    return 0;
}
"""

CASES = r"""
int main(void)
{
    word page[PAGE_SIZE / sizeof(word)] = {0}, prev = 0;
    word *last = &page[PAGE_SIZE / sizeof(word) - 1];
    const u64 offset = PAGE_SIZE - sizeof(word);
    const word value = (word)-1;

    memory.kernel = page;
    assert(!cas(3, 7, offset, 0, value, &prev) && prev == 0 && *last == value);
    assert(!cas(3, 7, offset, 0, 1, &prev) && prev == value && *last == value);
    assert(cas(3, 7, offset - 1, value, 0, &prev) == NV_RS_STATUS_INVALID_ARGUMENT);
    assert(cas(3, 7, PAGE_SIZE, value, 0, &prev) == NV_RS_STATUS_INVALID_ARGUMENT);
    assert(!locked && *last == value);
}
"""


class KernelCompareExchange(unittest.TestCase):
    def test_last_word(self):
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        check = extract_c_function(source, "nv_rs_rmapi_atomic_range_status_locked")
        for width in ("u32", "u64"):
            with self.subTest(width=width), tempfile.TemporaryDirectory() as tmp:
                cas = f"nv_rs_rmapi_os_kernel_cmpxchg_{width}"
                code = "\n".join((STUBS, check, extract_c_function(source, cas), CASES))
                probe = Path(tmp) / "cmpxchg"
                subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-UNDEBUG",
                                f"-Dword={width}", f"-Dcas={cas}", "-x", "c", "-", "-o", str(probe)],
                               input=code, text=True, check=True, timeout=60)
                subprocess.run([str(probe)], check=True, timeout=10)


if __name__ == "__main__":
    unittest.main()
