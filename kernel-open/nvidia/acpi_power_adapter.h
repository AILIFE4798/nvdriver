/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_ACPI_POWER_ADAPTER_H
#define NV_RS_ACPI_POWER_ADAPTER_H

#include <linux/types.h>

struct pci_dev;
struct nv_rs_pci;

int nv_rs_acpi_power_init(void);
void nv_rs_acpi_power_exit(void);
int nv_rs_acpi_power_register(struct pci_dev *pdev);
void nv_rs_acpi_power_unregister(struct pci_dev *pdev);

void nv_rs_acpi_sync_initial(struct nv_rs_pci *pci);
void nv_rs_acpi_invalidate_gpu(u32 gpu_id);
void nv_rs_acpi_request_dnotifier(struct nv_rs_pci *pci);
bool nv_rs_acpi_nvpcf_present(void);
int nv_rs_acpi_eval_nvpcf_dsm(u32 subfunc,
                              const u8 *in_buf,
                              u16 in_len,
                              u8 *out_buf,
                              u16 *inout_len);
bool nv_rs_acpi_is_ac_online(void);

#endif
