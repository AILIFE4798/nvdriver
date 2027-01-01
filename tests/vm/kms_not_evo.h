/* For probes that compile functions cut out of the KMS drivers against a mock NvDisplay (Volta or later) device: no
 * device is EVO, and the pre-Volta paths are never reached. Pass it with -include (cc_helper.NOT_EVO). */
#ifndef KMS_NOT_EVO_H
#define KMS_NOT_EVO_H

#define kms_is_evo(dev) ((void)(dev), 0)
#define kms_binds_head_ctxdma(dev) ((void)(dev), 1)
#define kms_gop_fixed_mode(dev, dpy, head, sor, tm) ((void)(tm), 0)
#define kms_timings_equal(a, b) ((void)(b), 0)
#define kms_query_evo_tmds_proto(dev, dpy, khz, proto, or_index) ((void)(or_index), __builtin_trap(), -1)
#define kms_evo_tmds_rate_ok(conn, proto, khz) ((void)(conn), (void)(proto), (void)(khz), __builtin_trap(), 0)
#define kms_hw_commit_head_evo(dev, commit) (__builtin_trap(), -1)
#define nv_rs_modeset_evo_service_sv(gpu, head, sor, dpy, khz, enable) (__builtin_trap(), -1)
#define kms_hw_detach_head_evo(dev, head) (__builtin_trap(), -1)
#define kms_evo_needs_detach(dev, head) ((void)(head), 0)
#define nv_rs_modeset_evo_gop_heads(gpu) 0U
#define nv_rs_modeset_evo_gop_dpys(gpu) 0U
#define nv_rs_is_evo(nv_dev) ((void)(nv_dev), 0)
#define nv_rs_evo_primary_atomic_check(plane, state) 0

#endif
