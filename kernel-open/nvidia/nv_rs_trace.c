// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* The nvidia_rs tracepoints (nv_rs_trace.h) and their exported emitters (nv_rs_trace_emit.h). */
#include <linux/module.h>

#define CREATE_TRACE_POINTS
#include "nv_rs_trace.h"

void nv_rs_trace_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status)
{
	trace_semsurf(kind, obj, index, a, b, status);
}
EXPORT_SYMBOL(nv_rs_trace_semsurf);

void nv_rs_trace_kms_flip(u32 kind, u32 head, u64 a, u64 b, s32 status)
{
	trace_kms_flip(kind, head, a, b, status);
}
EXPORT_SYMBOL(nv_rs_trace_kms_flip);

void nv_rs_trace_rm_op(u32 client, u32 escape, u32 id, u32 status)
{
	trace_rm_op(client, escape, id, status);
}
EXPORT_SYMBOL(nv_rs_trace_rm_op);

void nv_rs_trace_fail(const char *module, const char *func, s64 value, u32 budget_ms)
{
	trace_fail(module, func, value, budget_ms);
}
EXPORT_SYMBOL(nv_rs_trace_fail);

void nv_rs_trace_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size)
{
	trace_rm_alloc(client, object, class_id, status, size);
}
EXPORT_SYMBOL(nv_rs_trace_rm_alloc);
