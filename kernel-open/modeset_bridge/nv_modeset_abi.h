/* SPDX-License-Identifier: MIT */
/* Self-contained RM<->Modeset C ABI declarations for nvidia_rs_modeset_bridge.ko.
 * Type names, struct tags, field types, and function prototypes match the Linux
 * kernel ABI expected by stock nvidia-modeset.ko of the release the bridge is
 * built for, enabling exact CONFIG_MODVERSIONS genksyms CRC conformance without
 * requiring external headers.
 *
 * NV_RS_MODESET_INTERFACE selects the form (kernel-open/modeset_bridge/Kbuild,
 * from NV_RS_MODESET_RELEASE; Rust: nv_rs_core::gpu::display::ModesetInterface):
 *   580  580.178.04 (and other 580.x releases);
 *   615  the driver profiles (615.71.09 and later). Against 580 only
 *        nv_gpu_info_t.is_soc_disp (open-gpu-kernel-modules 615
 *        kernel-open/common/inc/nv-gpu-info.h:36) and the reset_aware argument
 *        of open_gpu/close_gpu (nv-modeset-interface.h:117-118) are new; the
 *        620 and 621 headers are identical to 615's. */
#ifndef _NV_RS_MODESET_ABI_H_
#define _NV_RS_MODESET_ABI_H_

#ifndef NV_RS_MODESET_INTERFACE
#define NV_RS_MODESET_INTERFACE 580
#endif
#if NV_RS_MODESET_INTERFACE != 580 && NV_RS_MODESET_INTERFACE != 615
#error "NV_RS_MODESET_INTERFACE must be 580 or 615"
#endif

typedef unsigned char NvU8;
typedef unsigned int  NvU32;
typedef NvU8          NvBool;
typedef NvU32         NV_STATUS;

#define NV_FALSE ((NvBool)(0 != 0))

#define NV_MAX_GPUS 32

typedef struct {
    NvU32 gpu_id;

    struct {
        NvU32 domain;
        NvU8  bus, slot, function;
    } pci_info;

    NvBool needs_numa_setup;
#if NV_RS_MODESET_INTERFACE == 615
    NvBool is_soc_disp;
#endif
    void *os_device_ptr;
} nv_gpu_info_t;

#define NV_RM_PAGE_SHIFT 12
#define NV_RM_PAGE_SIZE  (1 << NV_RM_PAGE_SHIFT)
#define NV_STACK_SIZE    (NV_RM_PAGE_SIZE * 3)

typedef struct nvidia_stack_s {
    NvU32 size;
    void *top;
    NvU8  stack[NV_STACK_SIZE-16] __attribute__ ((aligned(16)));
} nvidia_stack_t;

typedef struct nvidia_stack_s *nvidia_modeset_stack_ptr;

typedef struct {
    void (*suspend)(NvU32 gpu_id);
    void (*resume)(NvU32 gpu_id);
    void (*remove)(NvU32 gpu_id);
    void (*probe)(const nv_gpu_info_t *gpu_info);
} nvidia_modeset_callbacks_t;

typedef struct {
    const char *version_string;

    struct {
        NvBool allow_write_combining;
    } system_info;

    int (*alloc_stack)(nvidia_modeset_stack_ptr *sp);
    void (*free_stack)(nvidia_modeset_stack_ptr sp);
    NvU32 (*enumerate_gpus)(nv_gpu_info_t *gpu_info);
#if NV_RS_MODESET_INTERFACE == 615
    int (*open_gpu)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware);
    void (*close_gpu)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware);
#else
    int (*open_gpu)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp);
    void (*close_gpu)(NvU32 gpu_id, nvidia_modeset_stack_ptr sp);
#endif
    void (*op)(nvidia_modeset_stack_ptr sp, void *ops_cmd);
    int (*set_callbacks)(const nvidia_modeset_callbacks_t *cb);
} nvidia_modeset_rm_ops_t;

NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *rm_ops);

/* Exact rm_kernel_rmapi_op (nv-kernel.o_binary 0x6ed9510) opcodes in 580.178.04
 * (used only for debug_trace output). */
#define NV_RM_KERNEL_OP_FREE              0x00U
#define NV_RM_KERNEL_OP_ALLOC_MEMORY      0x02U
#define NV_RM_KERNEL_OP_ALLOC             0x15U
#define NV_RM_KERNEL_OP_VID_HEAP_CONTROL  0x20U
#define NV_RM_KERNEL_OP_MAP_MEMORY        0x21U
#define NV_RM_KERNEL_OP_UNMAP_MEMORY      0x22U
#define NV_RM_KERNEL_OP_ALLOC_CTX_DMA2    0x27U
#define NV_RM_KERNEL_OP_MAP_MEMORY_DMA    0x2eU
#define NV_RM_KERNEL_OP_UNMAP_MEMORY_DMA  0x2fU
#define NV_RM_KERNEL_OP_BIND_CTX_DMA      0x31U
#define NV_RM_KERNEL_OP_CONTROL           0x36U
#define NV_RM_KERNEL_OP_DUP_OBJECT        0x37U
#define NV_RM_KERNEL_OP_NVOS61            0x3dU
#define NV_RM_KERNEL_OP_NVOS62            0x3eU

/* Display RM classes and advanced NV0073 control IDs (580.178.04). */
#define NV_RM_DISP_CLASS_COMMON           0x0073U
#define NV_RM_DISP_CLASS_VOLTA_CORE       0xc37dU
#define NV_RM_DISP_CLASS_VOLTA_WIN        0xc37eU
#define NV_RM_DISP_CLASS_VOLTA_WIN_IMM    0xc37bU
#define NV_RM_DISP_CLASS_VOLTA_CURSOR     0xc37aU
#define NV_RM_DISP_CLASS_VOLTA_SFUSER     0xc371U
#define NV0073_CTRL_DP_SET_STREAM_CONFIG  0x00731362U
#define NV0073_CTRL_DP_SHMS_MODE          0x0073136cU
#define NV0073_CTRL_SPECIFIC_SET_HDMI     0x00730273U
#define NV0073_CTRL_SPECIFIC_SET_OD_PKT   0x00730288U
#define NV0073_CTRL_SPECIFIC_SET_VRR      0x00731703U
#define NV0073_CTRL_ENABLE_VRR_HEAD       0x00731704U
#define NV0073_CTRL_DISABLE_VRR_HEAD      0x00731705U

#endif /* _NV_RS_MODESET_ABI_H_ */
