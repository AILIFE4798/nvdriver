/* SPDX-License-Identifier: MIT */
/* Text of /proc/driver/nvidia/params and of the README files in /proc/driver/nvidia/{warnings,patches}.
 *
 * Layout reference: stock nv-procfs.c (nv_procfs_read_params, nv_procfs_init) and the nv_parms table in
 * nv-reg.h of the driver profile in use: 580.196.07 for 580, 615.71.09 for 615, 620.85.02 for 620 and 621.73.03
 * (whose table is 620's). params is every nv_parms entry in table order as "<name>: <u32>", then the string
 * parameters as "<name>: \"<value>\"" (seven on 580; eight from 615 on, with RegistryBinaryFilePerDevice). Stock prints the module parameter values, so a key
 * prints nvdriver's own option where nvdriver has an equivalent (see nv_rs_proc_params_live) and stock's
 * default where nvdriver has no such option. ModifyDeviceFiles is the one fixed divergence: nvdriver never
 * creates or chmods device files (udev and tools/bind_dev_nodes.sh own the nodes), and libcuda/libnvidia-ml
 * read this key to decide whether to create them.
 *
 * Header-only so tests/procfs-params/fixture.c renders the same text on the host. */
#ifndef NV_RS_PROCFS_PARAMS_H
#define NV_RS_PROCFS_PARAMS_H

#ifdef NV_RS_PROCFS_PARAMS_FIXTURE
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
typedef uint32_t u32;
typedef FILE nv_rs_proc_params_out;
#define nv_rs_proc_params_printf fprintf
#define nv_rs_proc_params_puts(out, s) fputs((s), (out))
#else
#include <linux/seq_file.h>
#include <linux/types.h>
typedef struct seq_file nv_rs_proc_params_out;
#define nv_rs_proc_params_printf seq_printf
#define nv_rs_proc_params_puts seq_puts
#endif

/* nvdriver options with a stock equivalent. */
struct nv_rs_proc_params_live {
    u32 device_file_uid;                    /* NVreg_DeviceFileUID -> DeviceFileUID */
    u32 device_file_gid;                    /* NVreg_DeviceFileGID -> DeviceFileGID */
    u32 device_file_mode;                   /* NVreg_DeviceFileMode -> DeviceFileMode */
    u32 enable_msi;                         /* NVreg_EnableMSI -> EnableMSI */
    bool unpriv_profiling;                  /* unpriv_profiling -> RmProfilingAdminOnly (inverted) */
    bool nvlink;                            /* nvlink -> NvLinkDisable (inverted) */
    bool enable_resizable_bar;              /* enable_resizable_bar -> EnableResizableBar */
    u32 enable_pcie_relaxed_ordering;       /* NVreg_EnablePCIERelaxedOrderingMode */
    u32 grdma_pci_topo_check_override;      /* NVreg_GrdmaPciTopoCheckOverride, only listed on 580 */
    const char *registry_dwords;            /* NVreg_RegistryDwords */
    const char *registry_dwords_per_device; /* NVreg_RegistryDwordsPerDevice */
    u32 profile_major;                      /* driver profile: 580, 615, 620 (621 renders as 620) */
};

/* Initial devtmpfs mode for nvidia_rs character devices before udev rules run (#1955).
 * Linux misc_devnode() ignores miscdevice.mode == 0 and devtmpfs falls back to 0600
 * whenever the devnode mode is 0, so literal 0000 is not expressible at devtmpfs
 * creation time. 0600 (root-only rw, zero group/other bits) is the tightest mode
 * devtmpfs honors and prevents any non-root user from opening a node before udev
 * applies the configured owner/group/mode:
 *  - When a non-zero UID or GID is configured, return 0600 so non-root access stays
 *    blocked until udev applies ownership and the final mode.
 *  - When uid == 0 && gid == 0, apply (configured_mode & 0666u), falling back to 0600
 *    if masking leaves 0 (e.g., NVreg_DeviceFileMode=0 for udev-only provisioning). */
static inline u32 nv_rs_devnode_initial_mode(u32 configured_mode, u32 uid, u32 gid)
{
    u32 masked;

    if (uid != 0u || gid != 0u)
        return 0600u;
    masked = configured_mode & 0666u;
    return masked != 0u ? masked : 0600u;
}

enum nv_rs_proc_param_source {
    NV_RS_PROC_PARAM_FIXED,
    NV_RS_PROC_PARAM_DEVICE_FILE_UID,
    NV_RS_PROC_PARAM_DEVICE_FILE_GID,
    NV_RS_PROC_PARAM_DEVICE_FILE_MODE,
    NV_RS_PROC_PARAM_ENABLE_MSI,
    NV_RS_PROC_PARAM_PROFILING_ADMIN_ONLY,
    NV_RS_PROC_PARAM_NVLINK_DISABLE,
    NV_RS_PROC_PARAM_PCIE_RELAXED_ORDERING,
    NV_RS_PROC_PARAM_RESIZABLE_BAR,
    NV_RS_PROC_PARAM_GRDMA_TOPO_CHECK,
};

struct nv_rs_proc_param {
    const char *name;
    u32 value; /* printed for NV_RS_PROC_PARAM_FIXED */
    enum nv_rs_proc_param_source source;
};

/* Stock nv_parms order. Fixed values are stock's defaults (nv-reg.h NV_DEFINE_REG_ENTRY*), except
 * ModifyDeviceFiles (see above). 580.196.07: */
static const struct nv_rs_proc_param nv_rs_proc_params_580[] = {
    { "ResmanDebugLevel", 0xffffffffu, NV_RS_PROC_PARAM_FIXED },
    { "RmLogonRC", 1, NV_RS_PROC_PARAM_FIXED },
    { "ModifyDeviceFiles", 0, NV_RS_PROC_PARAM_FIXED },
    { "DeviceFileUID", 0, NV_RS_PROC_PARAM_DEVICE_FILE_UID },
    { "DeviceFileGID", 0, NV_RS_PROC_PARAM_DEVICE_FILE_GID },
    { "DeviceFileMode", 0666, NV_RS_PROC_PARAM_DEVICE_FILE_MODE },
    { "InitializeSystemMemoryAllocations", 1, NV_RS_PROC_PARAM_FIXED },
    { "UsePageAttributeTable", 0xffffffffu, NV_RS_PROC_PARAM_FIXED },
    { "EnableMSI", 1, NV_RS_PROC_PARAM_ENABLE_MSI },
    { "EnablePCIeGen3", 0, NV_RS_PROC_PARAM_FIXED },
    { "MemoryPoolSize", 0, NV_RS_PROC_PARAM_FIXED },
    { "KMallocHeapMaxSize", 0, NV_RS_PROC_PARAM_FIXED },
    { "VMallocHeapMaxSize", 0, NV_RS_PROC_PARAM_FIXED },
    { "IgnoreMMIOCheck", 0, NV_RS_PROC_PARAM_FIXED },
    { "EnableStreamMemOPs", 0, NV_RS_PROC_PARAM_FIXED },
    { "EnableUserNUMAManagement", 1, NV_RS_PROC_PARAM_FIXED },
    { "NvLinkDisable", 0, NV_RS_PROC_PARAM_NVLINK_DISABLE },
    { "RmProfilingAdminOnly", 1, NV_RS_PROC_PARAM_PROFILING_ADMIN_ONLY },
    { "PreserveVideoMemoryAllocations", 0, NV_RS_PROC_PARAM_FIXED },
    { "EnableS0ixPowerManagement", 0, NV_RS_PROC_PARAM_FIXED },
    { "S0ixPowerManagementVideoMemoryThreshold", 256, NV_RS_PROC_PARAM_FIXED },
    { "DynamicPowerManagement", 3, NV_RS_PROC_PARAM_FIXED },
    { "DynamicPowerManagementVideoMemoryThreshold", 200, NV_RS_PROC_PARAM_FIXED },
    { "RegisterPCIDriver", 1, NV_RS_PROC_PARAM_FIXED },
    { "EnablePCIERelaxedOrderingMode", 0, NV_RS_PROC_PARAM_PCIE_RELAXED_ORDERING },
    { "EnableResizableBar", 0, NV_RS_PROC_PARAM_RESIZABLE_BAR },
    /* 0x12: mode DEFAULT, policy ALLOW_FALLBACK (nv-firmware-registry.h). nvdriver has no option to turn GPU
     * firmware off: ga10x_gsp=0 only selects gsp_bringup's own GSP path. */
    { "EnableGpuFirmware", 0x12, NV_RS_PROC_PARAM_FIXED },
    { "EnableGpuFirmwareLogs", 2, NV_RS_PROC_PARAM_FIXED },
    { "RmNvlinkBandwidthLinkCount", 0, NV_RS_PROC_PARAM_FIXED },
    { "EnableDbgBreakpoint", 0, NV_RS_PROC_PARAM_FIXED },
    { "OpenRmEnableUnsupportedGpus", 1, NV_RS_PROC_PARAM_FIXED },
    { "DmaRemapPeerMmio", 1, NV_RS_PROC_PARAM_FIXED },
    /* nvdriver serves the profile default, 2048, to GET_FEATURES (rmapi/system.rs imex_channel_count). */
    { "ImexChannelCount", 2048, NV_RS_PROC_PARAM_FIXED },
    { "CreateImexChannel0", 0, NV_RS_PROC_PARAM_FIXED },
    { "GrdmaPciTopoCheckOverride", 0, NV_RS_PROC_PARAM_GRDMA_TOPO_CHECK },
    { NULL, 0, NV_RS_PROC_PARAM_FIXED },
};

/* 615.71.09 (nv-reg.h:1115-1155; the values as stock 615.71.09 prints them with default options [O]): 580's
 * UsePageAttributeTable and GrdmaPciTopoCheckOverride are gone, EnableUserNUMAManagement defaults to 0,
 * PreserveVideoMemoryAllocations to 2 (AUTO), and UseKernelSuspendNotifiers, TegraGpuPgMask,
 * EnableSystemMemoryPools, OsEnableCxlSupport, EnableDebuggerInterface and GpuInitOnProbe are new.
 * 620.85.02 and 621.73.03 rename EnableUserNUMAManagement to EnableNUMA and add EnablePCIeErrorRecovery (1) after
 * EnablePCIERelaxedOrderingMode; NV_RS_PROC_PARAM_SINCE_620 / _UNTIL_620 mark those rows. */
#define NV_RS_PROC_PARAM_ALL 0u
#define NV_RS_PROC_PARAM_UNTIL_620 1u
#define NV_RS_PROC_PARAM_SINCE_620 2u
struct nv_rs_proc_param_615 {
    struct nv_rs_proc_param p;
    unsigned int span;
};
static const struct nv_rs_proc_param_615 nv_rs_proc_params_615[] = {
    { { "ResmanDebugLevel", 0xffffffffu, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "RmLogonRC", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "ModifyDeviceFiles", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "DeviceFileUID", 0, NV_RS_PROC_PARAM_DEVICE_FILE_UID }, NV_RS_PROC_PARAM_ALL },
    { { "DeviceFileGID", 0, NV_RS_PROC_PARAM_DEVICE_FILE_GID }, NV_RS_PROC_PARAM_ALL },
    { { "DeviceFileMode", 0666, NV_RS_PROC_PARAM_DEVICE_FILE_MODE }, NV_RS_PROC_PARAM_ALL },
    { { "InitializeSystemMemoryAllocations", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableMSI", 1, NV_RS_PROC_PARAM_ENABLE_MSI }, NV_RS_PROC_PARAM_ALL },
    { { "EnablePCIeGen3", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "MemoryPoolSize", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "KMallocHeapMaxSize", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "VMallocHeapMaxSize", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "IgnoreMMIOCheck", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableStreamMemOPs", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableUserNUMAManagement", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_UNTIL_620 },
    { { "EnableNUMA", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_SINCE_620 },
    { { "NvLinkDisable", 0, NV_RS_PROC_PARAM_NVLINK_DISABLE }, NV_RS_PROC_PARAM_ALL },
    { { "RmProfilingAdminOnly", 1, NV_RS_PROC_PARAM_PROFILING_ADMIN_ONLY }, NV_RS_PROC_PARAM_ALL },
    { { "PreserveVideoMemoryAllocations", 2, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "UseKernelSuspendNotifiers", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableS0ixPowerManagement", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "S0ixPowerManagementVideoMemoryThreshold", 256, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "DynamicPowerManagement", 3, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "DynamicPowerManagementVideoMemoryThreshold", 200, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "TegraGpuPgMask", 0xffffffffu, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "RegisterPCIDriver", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnablePCIERelaxedOrderingMode", 0, NV_RS_PROC_PARAM_PCIE_RELAXED_ORDERING }, NV_RS_PROC_PARAM_ALL },
    { { "EnablePCIeErrorRecovery", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_SINCE_620 },
    { { "EnableResizableBar", 0, NV_RS_PROC_PARAM_RESIZABLE_BAR }, NV_RS_PROC_PARAM_ALL },
    { { "EnableGpuFirmware", 0x12, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableGpuFirmwareLogs", 2, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "RmNvlinkBandwidthLinkCount", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableDbgBreakpoint", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "OpenRmEnableUnsupportedGpus", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "DmaRemapPeerMmio", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "ImexChannelCount", 2048, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "CreateImexChannel0", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    /* NV_ENABLE_SYSTEM_MEMORY_POOLS_DEFAULT, NV_GPU_INIT_ON_PROBE_DEFAULT as printed [O]. */
    { { "EnableSystemMemoryPools", 529, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "OsEnableCxlSupport", 1, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "EnableDebuggerInterface", 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { "GpuInitOnProbe", 2, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
    { { NULL, 0, NV_RS_PROC_PARAM_FIXED }, NV_RS_PROC_PARAM_ALL },
};

static inline u32 nv_rs_proc_param_value(const struct nv_rs_proc_param *p,
                                         const struct nv_rs_proc_params_live *live)
{
    switch (p->source) {
    case NV_RS_PROC_PARAM_DEVICE_FILE_UID:
        return live->device_file_uid;
    case NV_RS_PROC_PARAM_DEVICE_FILE_GID:
        return live->device_file_gid;
    case NV_RS_PROC_PARAM_DEVICE_FILE_MODE:
        return live->device_file_mode & 0666u;
    case NV_RS_PROC_PARAM_ENABLE_MSI:
        return live->enable_msi;
    case NV_RS_PROC_PARAM_PROFILING_ADMIN_ONLY:
        return live->unpriv_profiling ? 0u : 1u;
    case NV_RS_PROC_PARAM_NVLINK_DISABLE:
        return live->nvlink ? 0u : 1u;
    case NV_RS_PROC_PARAM_PCIE_RELAXED_ORDERING:
        return live->enable_pcie_relaxed_ordering;
    case NV_RS_PROC_PARAM_RESIZABLE_BAR:
        return live->enable_resizable_bar ? 1u : 0u;
    case NV_RS_PROC_PARAM_GRDMA_TOPO_CHECK:
        return live->grdma_pci_topo_check_override;
    case NV_RS_PROC_PARAM_FIXED:
    default:
        return p->value;
    }
}

static inline void nv_rs_proc_param_line(nv_rs_proc_params_out *out, const struct nv_rs_proc_param *p,
                                         const struct nv_rs_proc_params_live *live)
{
    nv_rs_proc_params_printf(out, "%s: %u\n", p->name, nv_rs_proc_param_value(p, live));
}

static inline void nv_rs_proc_params_render(nv_rs_proc_params_out *out,
                                            const struct nv_rs_proc_params_live *live)
{
    unsigned int i;
    bool since_615 = live->profile_major >= 615u;

    if (since_615) {
        unsigned int skip = live->profile_major >= 620u ? NV_RS_PROC_PARAM_UNTIL_620 : NV_RS_PROC_PARAM_SINCE_620;

        for (i = 0; nv_rs_proc_params_615[i].p.name; i++)
            if (nv_rs_proc_params_615[i].span != skip)
                nv_rs_proc_param_line(out, &nv_rs_proc_params_615[i].p, live);
    } else {
        for (i = 0; nv_rs_proc_params_580[i].name; i++)
            nv_rs_proc_param_line(out, &nv_rs_proc_params_580[i], live);
    }
    /* nvdriver has no CoherentGPUMemoryMode, RegistryBinaryFilePerDevice, RmMsg, GpuBlacklist, TemporaryFilePath or
     * ExcludedGpus option; stock's default for each is NULL, printed as "". From 615 on stock prints
     * CoherentGPUMemoryMode from the NUMA option instead ("numa" when it is 1, else "driver"; it is 0 here). */
    nv_rs_proc_params_puts(out, since_615 ? "CoherentGPUMemoryMode: \"driver\"\n" : "CoherentGPUMemoryMode: \"\"\n");
    nv_rs_proc_params_printf(out, "RegistryDwords: \"%s\"\n",
                             live->registry_dwords ? live->registry_dwords : "");
    nv_rs_proc_params_printf(out, "RegistryDwordsPerDevice: \"%s\"\n",
                             live->registry_dwords_per_device ? live->registry_dwords_per_device : "");
    if (since_615)
        nv_rs_proc_params_puts(out, "RegistryBinaryFilePerDevice: \"\"\n");
    nv_rs_proc_params_puts(out, "RmMsg: \"\"\n"
                                "GpuBlacklist: \"\"\n"
                                "TemporaryFilePath: \"\"\n"
                                "ExcludedGpus: \"\"\n");
}

/* Stock nv-procfs.c __README_warning and __README_patches. nvdriver logs no warning files and carries no
 * official NVIDIA patches, so each directory holds only its README, as on an unpatched stock install. */
static const char nv_rs_proc_warnings_readme[] =
    "The NVIDIA graphics driver tries to detect potential problems\n"
    "with the host system and warns about them using the system's\n"
    "logging mechanisms. Important warning message are also logged\n"
    "to dedicated text files in this directory.\n";

static const char nv_rs_proc_patches_readme[] =
    "The NVIDIA graphics driver's kernel interface files can be\n"
    "patched to improve compatibility with new Linux kernels or to\n"
    "fix bugs in these files. When applied, each official patch\n"
    "provides a short text file with a short description of itself\n"
    "in this directory.\n";

#endif
