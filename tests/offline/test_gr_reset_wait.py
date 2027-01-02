"""Run gpu_owner.c's GR reset request, completion and wait against a scripted worker."""

import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OWNER = ROOT / "kernel-open/nvidia/gpu_owner.c"

PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
typedef unsigned int u32;
typedef struct { int value; } atomic_t;
struct nv_rs_pci { int unused; };
struct completion { bool done; };
struct nv_rs_gpu_owner {
    bool runtime_parked, runtime_stop_req;
    int runtime_gr_reset_lock, runtime_gr_reset_spin, runtime_wq;
    struct completion runtime_gr_reset_done;
    atomic_t runtime_gr_reset_state;
    int runtime_gr_reset_rc, runtime_gr_reset_done_rc;
    u32 runtime_gr_reset_seq, runtime_gr_reset_done_seq;
};
#define READ_ONCE(x) (x)
#define atomic_read_acquire(a) ((a)->value)
#define atomic_set_release(a, v) ((a)->value = (v))
static int atomic_cmpxchg(atomic_t *a, int old, int new_value)
{
    int was = a->value;
    if (was == old)
        a->value = new_value;
    return was;
}
/* The locks only check that they pair up. */
#define spin_lock(l) assert((*(l))++ == 0)
#define spin_unlock(l) assert(--*(l) == 0)
#define mutex_trylock(l) (*(l) ? 0 : (*(l) = 1))
#define mutex_unlock(l) (*(l) = 0)
#define wake_up(q) ((void)(q))
#define pr_warn(...) (warnings++)
#define time_after(a, b) ((long)((b) - (a)) < 0)
#define msecs_to_jiffies(ms) ((unsigned long)(ms))
static unsigned long jiffies;
static int warnings;
static struct nv_rs_pci pci;
static struct nv_rs_gpu_owner gpu, *live = &gpu;
static struct nv_rs_gpu_owner *find_runtime_owner(struct nv_rs_pci *p)
{
    assert(p == &pci);
    return live;
}
#define reinit_completion(c) ((c)->done = false)
#define complete(c) ((c)->done = true)
/* What the worker does during the next wait. */
static void (*worker)(void);
static unsigned long wait_for_completion_timeout(struct completion *c, unsigned long timeout)
{
    void (*step)(void) = worker;
    assert(!gpu.runtime_gr_reset_spin);
    worker = NULL;
    if (step)
        step();
    if (c->done) {
        c->done = false;
        return 1;
    }
    jiffies += timeout;
    assert(jiffies < 1000000); /* an endless wait */
    return 0;
}
"""

CASES = r"""
static void claim(void) { assert(atomic_cmpxchg(&gpu.runtime_gr_reset_state, 1, 2) == 1); }
static void finish(void) { claim(); nv_rs_runtime_gr_reset_complete(&pci, 0); }
static void overdue_finish(void) { nv_rs_runtime_gr_reset_complete(&pci, -ENOTRECOVERABLE); }
static void leave(void) { live = NULL; }
static bool outcome(u32 seq, int *rc, bool *superseded)
{
    return nv_rs_runtime_gr_reset_outcome(&pci, seq, rc, superseded);
}

int main(void)
{
    int rc = 1;
    bool superseded;

    gpu.runtime_parked = true;
    /* Nothing was requested: no wait, and not a result either. */
    assert(nv_rs_runtime_wait_gr_reset(&pci, 0) == -EINVAL);
    assert(!outcome(0, &rc, &superseded) && !superseded);

    worker = finish;
    assert(nv_rs_runtime_request_gr_reset(&pci) == 0);
    assert(nv_rs_runtime_gr_reset_seq(&pci) == 1);
    assert(outcome(1, &rc, &superseded) && rc == 0 && !superseded);

    /* The worker never took this one: cancelled, so request 1 is still the latest. */
    assert(nv_rs_runtime_request_gr_reset(&pci) == -ETIMEDOUT);
    assert(nv_rs_runtime_gr_reset_seq(&pci) == 1);
    assert(outcome(1, &rc, &superseded) && rc == 0 && !superseded);

    /* Request 2 is claimed and overdue: it supersedes the completed request 1. */
    worker = claim;
    assert(nv_rs_runtime_request_gr_reset(&pci) == -EINPROGRESS);
    assert(nv_rs_runtime_gr_reset_in_flight(&pci));
    assert(!outcome(1, &rc, &superseded) && superseded);
    assert(!outcome(2, &rc, &superseded) && !superseded);
    assert(nv_rs_runtime_wait_gr_reset(&pci, 1) == -EBUSY);
    worker = overdue_finish;
    assert(nv_rs_runtime_wait_gr_reset(&pci, 2) == -ENOTRECOVERABLE);
    assert(!nv_rs_runtime_gr_reset_in_flight(&pci) && !warnings);

    /* The worker exits without an answer: the wait ends. */
    worker = claim;
    assert(nv_rs_runtime_request_gr_reset(&pci) == -EINPROGRESS);
    worker = leave;
    assert(nv_rs_runtime_wait_gr_reset(&pci, 3) == -ENODEV);
    assert(nv_rs_runtime_wait_gr_reset(&pci, 3) == -ENODEV);
    return 0;
}
"""


class GrResetWait(unittest.TestCase):
    def test_request_completion_and_wait(self):
        source = OWNER.read_text()
        start = source.index("bool nv_rs_runtime_gr_reset_in_flight(")
        end = source.index("/* Must be called with owner->runtime_lock held.", start)
        with tempfile.TemporaryDirectory() as tmp:
            program = Path(tmp, "gr_reset.c")
            program.write_text(PRELUDE + source[start:end] + CASES)
            binary = Path(tmp, "gr_reset")
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-o", binary, program], check=True
            )
            subprocess.run([binary], check=True)


if __name__ == "__main__":
    unittest.main()
