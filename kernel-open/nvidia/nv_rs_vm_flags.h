/* SPDX-License-Identifier: MIT */
/* Shared setters for vma->vm_flags, which is const since Linux 6.3 (backported by some
 * distributions). The helpers of the running kernel are probed in compat_probes.mk.
 */
#ifndef NV_RS_VM_FLAGS_H
#define NV_RS_VM_FLAGS_H

#include <linux/mm.h>
#include <linux/version.h>

static inline void nv_rs_vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags)
{
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_set_word(&vma->flags, flags);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_set(vma, flags);
#else
    vma->vm_flags |= flags;
#endif
}

static inline void nv_rs_vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags)
{
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_clear_word(&vma->flags, flags);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_clear(vma, flags);
#else
    vma->vm_flags &= ~flags;
#endif
}

#endif /* NV_RS_VM_FLAGS_H */
