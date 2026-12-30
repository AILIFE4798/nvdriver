"""Exercise the GP107 removal and PCI error callbacks with host PM and drain stubs."""
from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .test_aer_runtime_restore_retry import extract_function
    from .test_pci_driver_host import cc_cmd
else:
    from test_aer_runtime_restore_retry import extract_function
    from test_pci_driver_host import cc_cmd


PREPARE = r"""
#include <assert.h>
#include <stdbool.h>
#include <errno.h>
struct nv_rs_gpu_owner { bool gp107, diagnostic_open, runtime_lock, runtime_draining; int pci; };
static struct nv_rs_gpu_owner gpu;
static int refs, gets, puts, resume_error, stop_error, fences;
static bool retired, fenced;
#define nv_rs_gpu_owner_is_gp107(o) ((o)->gp107)
#define smp_store_release(p, v) (*(p) = (v))
#define mutex_unlock(p) do { assert(*(p)); *(p) = false; } while (0)
#define nv_rs_gpu_owner_unlock_diagnostic_open(o) mutex_unlock(&(o)->diagnostic_open)
#define nv_rs_gpu_owner_gp107_runtime_retired(o) retired
static unsigned long jiffies, power_deadline, stop_deadline;
#define msecs_to_jiffies(ms) (ms)
#define nv_rs_pci_quiesce_dma_until(p, d) (assert(refs == 1 && (d) == stop_deadline), fences++, fenced ? 0 : -EIO)
static int stop_runtime_locked(struct nv_rs_gpu_owner *owner, unsigned long deadline,
                               bool abandon, bool interruptible)
{
    assert(refs == 1 && owner->runtime_draining && owner->runtime_lock);
    assert(!abandon && interruptible);
    assert(deadline == power_deadline && deadline - jiffies == 9997);
    stop_deadline = deadline;
    jiffies = deadline - 1;
    return stop_error;
}

static int nv_rs_pci_power_get_until(int pci, unsigned long deadline)
{
    (void)pci;
    gets++;
    power_deadline = deadline;
    jiffies += 3;
    if (resume_error)
        return resume_error;
    refs++;
    return 0;
}
#define nv_rs_pci_power_put(pci) do { puts++; assert(refs == 1); refs--; } while (0)
static bool mutex_trylock(bool *lock)
{
    assert(refs == 1);
    if (*lock)
        return false;
    *lock = true;
    return true;
}
"""

PREPARE_CASES = r"""
int main(void)
{
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -EOPNOTSUPP && !gets);
    gpu.gp107 = true;
    resume_error = -EAGAIN;
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -EAGAIN && !gpu.runtime_draining && !refs && !puts);
    resume_error = 0;
    gpu.diagnostic_open = true;
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -EBUSY && gpu.diagnostic_open && !refs);
    gpu.diagnostic_open = false;
    gpu.runtime_lock = true;
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -EBUSY && !gpu.diagnostic_open && gpu.runtime_lock && !refs);
    gpu.runtime_lock = false;
    assert(!gpu.runtime_draining);
    stop_error = -ETIMEDOUT;
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -ETIMEDOUT && gpu.runtime_draining && !refs);
    stop_error = 0;
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -EIO && !fences && !refs);
    retired = true;
    assert(nv_rs_gpu_owner_prepare_remove(&gpu) == -EIO && fences == 1 && !refs);
    fenced = true;
    assert(!nv_rs_gpu_owner_prepare_remove(&gpu) && fences == 2 && !refs);
    assert(gets == 7 && puts == 6 && !gpu.diagnostic_open && !gpu.runtime_lock);
}
"""

AER = r"""
#include <assert.h>
#include <stdbool.h>
typedef unsigned u32;
typedef enum { pci_channel_io_normal, pci_channel_io_frozen, pci_channel_io_perm_failure } pci_channel_state_t;
typedef enum { PCI_ERS_RESULT_DISCONNECT, PCI_ERS_RESULT_NEED_RESET } pci_ers_result_t;
struct pci_dev { int unused; };
struct nv_rs_pci { struct pci_dev *pdev; bool aer_recovering, access, aer_publish_lock; };
struct nv_rs_gpu_owner { bool gp107, drained, runtime_abandon; struct nv_rs_pci *pci; };
static struct nv_rs_gpu_owner gpu;
static struct nv_rs_pci pci;
static int clears, stage, hwmon_stops;
static bool access_stalled;
static bool access_closed, peer_blocked, bar1_blocked, permanent, invalidated;
enum { OK, WORKER, RETIRED, PENDING, BAR1, NATIVE, BAR1_COMMIT, NATIVE_COMMIT };
static int failure;
#define jiffies 0
#define HZ 100
#define dev_err(...) ((void)0)
#define dev_warn(...) ((void)0)
#define pci_get_drvdata(pdev) ((void)(pdev), &gpu)
#define nv_rs_pdev_gpu_id(pdev) 1
#define nv_rs_gpu_owner_is_gp107(o) ((o)->gp107)
#define pci_clear_master(dev) do { assert((dev) == pci.pdev); clears++; } while (0)
#define smp_store_release(p, v) (*(p) = (v))
#define WRITE_ONCE(p, v) ((p) = (v))
#define spin_lock_irqsave(p, f) do { assert(!*(p)); *(p) = true; (f) = 0; } while (0)
#define spin_unlock_irqrestore(p, f) do { assert(*(p) && (f) == 0); *(p) = false; } while (0)
#define mutex_lock(p) do { assert(!access_stalled && !*(p)); *(p) = true; } while (0)
#define mutex_unlock(p) do { assert(*(p)); *(p) = false; } while (0)
#define nv_rs_gpu_owner_runtime_lost(o) false
#define nv_rs_pci_set_bar0_frozen(p, v) ((void)(p), (void)(v))
#define nv_rs_pci_device(p) ((p)->pdev)
#define nv_rs_hwmon_worker_stop(dev) do { assert((dev) == pci.pdev); hwmon_stops++; } while (0)
#define nv_rs_gpu_owner_set_aer_drain_ok(o,v) do { assert(!(v) || stage == 4); (o)->drained = (v); } while (0)
#define nv_rs_dmabuf_block_pdev_reason(dev,reason,v) (peer_blocked = (v))
#define nv_rs_rmapi_block_pm_bar1_admission(id) (bar1_blocked = true)
#define nv_rs_gpu_owner_trylock_diagnostic_open(o) true
#define nv_rs_gpu_owner_unlock_diagnostic_open(o) ((void)0)
#define nv_rs_gpu_owner_pci_get(o) ((struct nv_rs_pci *)0)
#define nv_rs_pci_revoke_bus_master_for_suspend(lease) ((void)(lease))
#define nv_rs_pci_put(lease) ((void)(lease))
#define nv_rs_gpu_pm_mark_suspend_teardown_skipped(id) ((void)0)
#define nv_rs_gpu_owner_runtime_stop_bounded(o,ms) (assert(clears == 3), failure != WORKER)
#define nv_rs_aer_close_access(o) (assert((o) == &gpu && pci.aer_recovering), access_closed = true)
#define nv_rs_gpu_owner_stop_frozen_runtime(o,perm) \
    (assert((o)->pci->aer_recovering && hwmon_stops == 1), permanent = (perm), !access_stalled && failure != WORKER)
#define nv_rs_gpu_owner_gp107_runtime_retired(o) (failure != RETIRED)
#define nv_rs_rmapi_runtime_retirement_pending(id) (failure == PENDING)
#define nv_rs_rmapi_schedule_revoke_lost(id) ((void)0)
#define nv_rs_dmabuf_invalidate_pdev_nowait(pdev) (invalidated = true)
#define nv_rs_rmapi_revoke_runtime_userd_bounded(id,lost,d) drain(BAR1,d)
#define nv_rs_dmabuf_quiesce_pdev_bounded(dev,d,lost) drain(NATIVE,d)
#define nv_rs_rmapi_commit_pm_bar1_suspend_bounded(id,d) drain(BAR1_COMMIT,d)
#define nv_rs_dmabuf_commit_pdev_suspend_bounded(dev,d) drain(NATIVE_COMMIT,d)
static int drain(int operation, unsigned long deadline)
{
    assert(deadline && pci.aer_recovering && !gpu.drained && peer_blocked && bar1_blocked);
    assert(operation == BAR1 + stage);
    stage++;
    return failure == operation;
}
"""

AER_CASES = r"""
int main(void)
{
    struct pci_dev dev = {0};
    for (failure = OK; failure <= NATIVE_COMMIT; failure++) {
        pci = (struct nv_rs_pci){ .pdev = &dev };
        gpu = (struct nv_rs_gpu_owner){ .gp107 = true, .drained = failure != OK, .pci = &pci };
        stage = hwmon_stops = 0;
        peer_blocked = bar1_blocked = invalidated = false;
        assert(nv_rs_aer_error_detected(&dev, pci_channel_io_frozen) ==
               (failure ? PCI_ERS_RESULT_DISCONNECT : PCI_ERS_RESULT_NEED_RESET));
        assert(!clears && !permanent && peer_blocked && bar1_blocked && pci.aer_recovering);
        assert(gpu.drained == !failure && invalidated == !!failure);
        assert(failure || stage == 4);
    }
    failure = OK;
    stage = hwmon_stops = 0;
    invalidated = false;
    assert(nv_rs_aer_error_detected(&dev, pci_channel_io_perm_failure) == PCI_ERS_RESULT_DISCONNECT);
    assert(permanent && invalidated && !gpu.drained && !clears);
    stage = hwmon_stops = 0;
    pci.aer_recovering = false;
    access_stalled = true;
    pci.aer_publish_lock = true;
    assert(nv_rs_aer_error_detected(&dev, pci_channel_io_frozen) == PCI_ERS_RESULT_DISCONNECT);
    assert(pci.aer_recovering && !clears && !stage && !gpu.drained);

    pci.aer_publish_lock = false;
    access_stalled = false;
    stage = hwmon_stops = 0;
    assert(nv_rs_aer_error_detected(&dev, pci_channel_io_normal) == PCI_ERS_RESULT_NEED_RESET);
    assert(clears == 4 && hwmon_stops == 1 && gpu.drained && !access_closed);
    clears = stage = hwmon_stops = 0;
    failure = WORKER;
    assert(nv_rs_aer_error_detected(&dev, pci_channel_io_normal) == PCI_ERS_RESULT_DISCONNECT);
    assert(access_closed && clears == 4 && hwmon_stops == 1 && !gpu.drained && !stage);
}
"""


class Gp107PciRecovery(unittest.TestCase):
    def run_callback(self, stubs, function, cases):
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "callback"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-UNDEBUG",
                            "-x", "c", "-", "-o", str(probe)], input="\n".join((stubs, function, cases)),
                           text=True, check=True, timeout=60)
            subprocess.run([str(probe)], check=True, timeout=10)

    def test_prepare_remove(self):
        function = extract_function("kernel-open/nvidia/gpu_owner.c", "int", "nv_rs_gpu_owner_prepare_remove")
        self.run_callback(PREPARE, function, PREPARE_CASES)

    def test_frozen_error(self):
        adapter = "kernel-open/nvidia/pci_adapter.c"
        owner = "kernel-open/nvidia/gpu_owner.c"
        functions = [
            extract_function(adapter, "static void", "nv_rs_pci_publish_aer_recovering"),
            extract_function(adapter, "void", "nv_rs_pci_begin_frozen_aer"),
            extract_function(adapter, "void", "nv_rs_pci_set_aer_recovering"),
            extract_function(owner, "void", "nv_rs_gpu_owner_set_aer_recovering"),
            extract_function(owner, "void", "nv_rs_gpu_owner_begin_frozen_aer"),
            extract_function("kernel-open/nvidia/pci_driver.c", "static pci_ers_result_t",
                             "nv_rs_aer_error_detected"),
        ]
        self.run_callback(AER, "\n".join(functions), AER_CASES)


if __name__ == "__main__":
    unittest.main()
