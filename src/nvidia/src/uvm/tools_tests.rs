//! `uvm::tools` on its own; the VA space side is in `va_space_tests::tools_ioctls_follow_uvm_tools_c`.
use super::ioctl::{self, get32, get64, put32, put64};
use super::status;
use super::tools::*;
use nv_rs_abi::NvStatus;

extern crate std;
use std::{vec, vec::Vec};

/// Records every call; user memory always faults unless `user_ok`.
#[derive(Default)]
struct Recorder {
    calls: Vec<(&'static str, u64, usize)>,
    user_ok: bool,
}

impl ToolsIo for Recorder {
    fn copy_to_user(&mut self, user: u64, bytes: &[u8]) -> bool {
        self.calls.push(("to_user", user, bytes.len()));
        self.user_ok
    }
    fn copy_from_user(&mut self, bytes: &mut [u8], user: u64) -> bool {
        self.calls.push(("from_user", user, bytes.len()));
        self.user_ok
    }
    fn uuid_table(&mut self, command: u32, table: &mut [u8]) {
        self.calls
            .push(("uuid_table", u64::from(command), table.len()));
    }
    fn access_managed(&mut self, target: u64, bytes: &mut [u8], _is_write: bool) -> NvStatus {
        self.calls.push(("access", target, bytes.len()));
        status::OK
    }
}

fn block(command: u32, fill: &[(usize, u64)]) -> Vec<u8> {
    let route = ioctl::route_of(command).unwrap();
    let mut block = vec![0u8; route.size];
    for (at, value) in fill {
        put64(&mut block, *at, *value);
    }
    put32(&mut block, route.status, status::OK.0);
    block
}

#[test]
fn uuid_table_geometry_follows_uvm_types_h() {
    use ioctl::{
        UVM_TOOLS_GET_PROCESSOR_UUID_TABLE as V1, UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2 as V2,
    };
    // UVM_MAX_PROCESSORS_V1 = 33 and UVM_ID_MAX_PROCESSORS = 257 NvProcessorUuid entries.
    assert_eq!(uuid_table_bytes(V1), Some(528));
    assert_eq!(uuid_table_bytes(V2), Some(4112));
    assert_eq!(uuid_table_bytes(ioctl::UVM_TOOLS_READ_PROCESS_MEMORY), None);
    assert_eq!(STAGE_BYTES, 4112);
    // Slot 0 is the CPU; V1 indexes by parent id value, V2 by id value (8 sub-processors each).
    assert_eq!(uuid_table_slot(V1, 0), Some(1));
    assert_eq!(uuid_table_slot(V1, 1), Some(2));
    assert_eq!(uuid_table_slot(V1, 31), Some(32));
    assert_eq!(uuid_table_slot(V1, 32), None);
    assert_eq!(uuid_table_slot(V2, 0), Some(1));
    assert_eq!(uuid_table_slot(V2, 1), Some(9));
    assert_eq!(uuid_table_slot(V2, 31), Some(249));
    assert_eq!(uuid_table_slot(V2, 32), None);
    assert_eq!(uuid_table_slot(ioctl::UVM_FREE, 0), None);
    for command in [V1, V2] {
        assert!(copies_user_memory(command));
    }
    assert!(!copies_user_memory(ioctl::UVM_TOOLS_FLUSH_EVENTS));
}

#[test]
fn finish_runs_only_after_a_passed_init_check() {
    let mut io = Recorder::default();
    // Another command, a block of the wrong size, a status other than NV_OK: untouched.
    let mut free = block(ioctl::UVM_FREE, &[]);
    let copy = free.clone();
    let mut stage = vec![0u8; STAGE_BYTES];
    finish(&mut io, ioctl::UVM_FREE, &mut free, Some(&mut stage));
    assert_eq!(free, copy);
    let mut short = vec![0u8; 8];
    finish(
        &mut io,
        ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE,
        &mut short,
        Some(&mut stage),
    );
    let mut failed = block(ioctl::UVM_TOOLS_READ_PROCESS_MEMORY, &[(8, 16)]);
    put32(&mut failed, 0x20, status::ILLEGAL_ACTION.0);
    finish(
        &mut io,
        ioctl::UVM_TOOLS_READ_PROCESS_MEMORY,
        &mut failed,
        Some(&mut stage),
    );
    assert_eq!(get32(&failed, 0x20), status::ILLEGAL_ACTION.0);
    assert!(io.calls.is_empty());
    // A staging buffer smaller than STAGE_BYTES counts as a failed allocation.
    let mut table = block(ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2, &[(0, 0x1000)]);
    let mut small = vec![0u8; 0x1000];
    finish(
        &mut io,
        ioctl::UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2,
        &mut table,
        Some(&mut small),
    );
    assert_eq!(get32(&table, 8), status::NO_MEMORY.0);
    assert!(io.calls.is_empty());
}

#[test]
fn failed_staging_allocation_reports_zero_bytes_transferred() {
    let mut io = Recorder {
        user_ok: true,
        ..Recorder::default()
    };
    let mut small = vec![0u8; 0x100];
    for command in [
        ioctl::UVM_TOOLS_READ_PROCESS_MEMORY,
        ioctl::UVM_TOOLS_WRITE_PROCESS_MEMORY,
    ] {
        for stage in [None, Some(&mut small[..])] {
            let mut request = block(command, &[(8, 16)]);
            // Whatever the caller left in the output count must not survive.
            put64(&mut request, 24, 0xdead_beef);
            finish(&mut io, command, &mut request, stage);
            assert_eq!(get32(&request, 0x20), status::NO_MEMORY.0);
            assert_eq!(get64(&request, 24), 0);
        }
    }
    assert!(io.calls.is_empty());
}

#[test]
fn process_memory_moves_one_target_page_at_a_time() {
    // 0x2010 bytes from 0x...ff8: 8 bytes, two whole pages, then 8 bytes.
    let mut io = Recorder {
        user_ok: true,
        ..Recorder::default()
    };
    let mut stage = vec![0u8; STAGE_BYTES];
    let command = ioctl::UVM_TOOLS_WRITE_PROCESS_MEMORY;
    let mut req = block(command, &[(0, 0x9000), (8, 0x2010), (16, 0x7000_0ff8)]);
    finish(&mut io, command, &mut req, Some(&mut stage));
    assert_eq!(get32(&req, 0x20), status::OK.0);
    assert_eq!(get64(&req, 24), 0x2010);
    assert_eq!(
        io.calls,
        [
            ("from_user", 0x9000, 8),
            ("access", 0x7000_0ff8, 8),
            ("from_user", 0x9008, 0x1000),
            ("access", 0x7000_1000, 0x1000),
            ("from_user", 0xa008, 0x1000),
            ("access", 0x7000_2000, 0x1000),
            ("from_user", 0xb008, 8),
            ("access", 0x7000_3000, 8),
        ]
    );
    // A read copies out after each access; a fault stops it with the count so far.
    let mut io = Recorder::default();
    let command = ioctl::UVM_TOOLS_READ_PROCESS_MEMORY;
    let mut req = block(command, &[(0, 0x9000), (8, 0x10), (16, 0x7000_0000)]);
    finish(&mut io, command, &mut req, Some(&mut stage));
    assert_eq!(get32(&req, 0x20), status::INVALID_ARGUMENT.0);
    assert_eq!(get64(&req, 24), 0);
    assert_eq!(
        io.calls,
        [("access", 0x7000_0000, 0x10), ("to_user", 0x9000, 0x10)]
    );
}
