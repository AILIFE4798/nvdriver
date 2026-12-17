//! The UVM tools ioctls that move data through user memory, as nvidia-uvm 580 implements them in
//! `uvm_tools.c`: `UVM_TOOLS_GET_PROCESSOR_UUID_TABLE(_V2)` (`uvm_tools_get_processor_uuid_table_common`)
//! and `UVM_TOOLS_READ/WRITE_PROCESS_MEMORY` (`tools_access_process_memory`).
//!
//! Stock copies to and from user memory with the VA space lock dropped, and so does this: the
//! adapter first runs the ioctl under its locks (route, init check and global status, see
//! `va_space`), releases them, then calls [`finish`], which takes the lock only around each look
//! at the VA space ([`ToolsIo::uuid_table`], [`ToolsIo::access_managed`]). A fault on a user page
//! while the UVM lock is held would invert the order against `mmap` of the UVM file (`mmap_lock`,
//! then the UVM lock).
//!
//! Managed memory is backed by CPU pages only (no VRAM residency yet), so every access is a CPU copy
//! of the backing page, the `UVM_ID_IS_CPU(proc)` branch of `uvm_va_block_read_to_cpu` /
//! `uvm_va_block_write_from_cpu`.
use super::gpu_slots::PARENT_SLOTS;
use super::ioctl::{self, get32, get64, put32, put64};
use super::status;
use nv_rs_abi::NvStatus;

/// `PAGE_SIZE`: one access never crosses a page of the target.
pub const PAGE: u64 = 0x1000;
/// `UVM_PARENT_ID_MAX_SUB_PROCESSORS` (`uvm_types.h`).
pub const SUB_PROCESSORS: usize = 8;
/// `UVM_MAX_PROCESSORS_V1` = `NV_MAX_DEVICES` + 1 (`uvm_types.h`): entries of the version 1 table.
pub const UUID_TABLE_V1_ENTRIES: usize = PARENT_SLOTS + 1;
/// `UVM_ID_MAX_PROCESSORS` = `NV_MAX_DEVICES` * `UVM_PARENT_ID_MAX_SUB_PROCESSORS` + 1
/// (`uvm_processors.h`): entries of the version 2 table.
pub const UUID_TABLE_V2_ENTRIES: usize = PARENT_SLOTS * SUB_PROCESSORS + 1;
/// Bytes of the staging buffer [`finish`] needs: the larger of the version 2 table and one page.
pub const STAGE_BYTES: usize = UUID_TABLE_V2_ENTRIES * 16;

const _: () = assert!(STAGE_BYTES >= PAGE as usize);

/// Whether [`finish`] completes `command`.
pub fn copies_user_memory(command: u32) -> bool {
    matches!(
        command,
        ioctl::UVM_TOOLS_READ_PROCESS_MEMORY
            | ioctl::UVM_TOOLS_WRITE_PROCESS_MEMORY
            | ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE
            | ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2
    )
}

/// `sizeof(NvProcessorUuid) * max_processors_count`: what the UUID table command writes at `tablePtr`.
pub fn uuid_table_bytes(command: u32) -> Option<usize> {
    match command {
        ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE => Some(UUID_TABLE_V1_ENTRIES * 16),
        ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2 => Some(UUID_TABLE_V2_ENTRIES * 16),
        _ => None,
    }
}

/// Table index of sub-processor 0 of `parent_slot`: version 1 uses
/// `uvm_parent_id_value` (index + 1), version 2 `uvm_id_value` (index * 8 + sub-processor + 1).
pub fn uuid_table_slot(command: u32, parent_slot: usize) -> Option<usize> {
    if parent_slot >= PARENT_SLOTS {
        return None;
    }
    match command {
        ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE => Some(parent_slot + 1),
        ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2 => Some(parent_slot * SUB_PROCESSORS + 1),
        _ => None,
    }
}

/// What [`finish`] needs from the OS and from the file's VA space.
pub trait ToolsIo {
    /// `copy_to_user`: false when any byte could not be written.
    fn copy_to_user(&mut self, user: u64, bytes: &[u8]) -> bool;
    /// `copy_from_user`: false when any byte could not be read.
    fn copy_from_user(&mut self, bytes: &mut [u8], user: u64) -> bool;
    /// With the VA space locked: `va_space::VaSpace::fill_processor_uuid_table` into `table`.
    fn uuid_table(&mut self, command: u32, table: &mut [u8]);
    /// With the VA space locked: copy `bytes` from (`is_write`) or to the managed memory at
    /// `target`, which `bytes` does not carry past the end of its page. `NV_ERR_INVALID_ADDRESS`
    /// when the page is not in a managed range.
    fn access_managed(&mut self, target: u64, bytes: &mut [u8], is_write: bool) -> NvStatus;
}

/// Completes a tools command the adapter has run under its locks: `block` is its parameter block
/// as that left it. Does nothing unless the command [`copies_user_memory`] and its `rmStatus` is
/// `NV_OK`. `stage` is a staging buffer of at least [`STAGE_BYTES`], or `None` when allocating it
/// failed (`NV_ERR_NO_MEMORY`, as stock's own allocation).
pub fn finish(io: &mut impl ToolsIo, command: u32, block: &mut [u8], stage: Option<&mut [u8]>) {
    if !copies_user_memory(command) {
        return;
    }
    let Some(route) = ioctl::route_of(command) else {
        return;
    };
    if block.len() != route.size || get32(block, route.status) != status::OK.0 {
        return;
    }
    if uuid_table_bytes(command).is_none() {
        // bytesRead/bytesWritten: zero when the staging allocation below fails.
        put64(block, 24, 0);
    }
    let result = match stage.filter(|stage| stage.len() >= STAGE_BYTES) {
        None => status::NO_MEMORY,
        Some(stage) => match uuid_table_bytes(command) {
            Some(bytes) => uuid_table(io, command, get64(block, 0), &mut stage[..bytes]),
            None => process_memory(
                io,
                block,
                &mut stage[..PAGE as usize],
                command == ioctl::UVM_TOOLS_WRITE_PROCESS_MEMORY,
            ),
        },
    };
    put32(block, route.status, result.0);
}

/// `uvm_tools_get_processor_uuid_table_common`.
fn uuid_table(io: &mut impl ToolsIo, command: u32, table_ptr: u64, table: &mut [u8]) -> NvStatus {
    io.uuid_table(command, table);
    if io.copy_to_user(table_ptr, table) {
        status::OK
    } else {
        status::INVALID_ADDRESS
    }
}

/// `tools_access_process_memory`: `{ buffer, size, targetVa, bytesRead/bytesWritten, rmStatus }`.
/// One target page at a time; the byte count is what completed before an error.
fn process_memory(
    io: &mut impl ToolsIo,
    block: &mut [u8],
    stage: &mut [u8],
    is_write: bool,
) -> NvStatus {
    let buffer = get64(block, 0);
    let size = get64(block, 8);
    let target_va = get64(block, 16);
    let mut done = 0u64;
    put64(block, 24, done);
    while done < size {
        let user = buffer.wrapping_add(done);
        let target = target_va.wrapping_add(done);
        let now = (size - done).min(PAGE - (target & (PAGE - 1)));
        let bytes = &mut stage[..now as usize];
        if is_write && !io.copy_from_user(bytes, user) {
            return status::INVALID_ARGUMENT;
        }
        let result = io.access_managed(target, bytes, is_write);
        if result != status::OK {
            return result;
        }
        if !is_write && !io.copy_to_user(user, bytes) {
            return status::INVALID_ARGUMENT;
        }
        done += now;
        put64(block, 24, done);
    }
    status::OK
}
