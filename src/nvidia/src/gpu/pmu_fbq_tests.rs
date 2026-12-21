extern crate std;
use super::*;
use crate::gpu::wpr_blob::tests::sha256;
use std::{collections::BTreeMap, format, string::String, string::ToString, vec, vec::Vec};

/// Framebuffer address of the surface on the traced V100.
const SURFACE: u64 = 0x7_fdb9_8000;
const SURFACE_MODEL_BYTES: usize = 0x1_0700;

/// (pass, message position, message number, flags, status, checksum error, class byte).
type Reply = (u32, u32, u16, u8, u8, u16, u8);

struct Model {
    registers: BTreeMap<u32, u32>,
    surface: Vec<u8>,
    trace: Vec<String>,
    checks: Vec<u32>,
    replies: Vec<Reply>,
    passes: u32,
    /// When set, the next injected reply uses this sequence instead of the
    /// last posted command's (a late reply for a cancelled request).
    reply_sequence: Option<u8>,
    /// Unread elements an injected reply leaves behind it in the message
    /// queue (zeroed, so unit 0).
    trailing: u32,
    /// Fails the copy of a reply out of its command element.
    fail_reply_copy: bool,
    /// With `fail_reply_copy`, also fails every queue-head read after it.
    fail_head_after_copy: bool,
    reply_copy_failed: bool,
    reply_queue: (Queue, u32),
    fail_head_after_reply: Option<u32>,
    fail_payload_reads: u32,
    payload_error: NvStatus,
    halt_on_pass: Option<u32>,
    halt_after_clear_on_pass: Option<u32>,
    fail_interrupt_pass: Option<u32>,
    fail_init_done: bool,
}

impl Model {
    fn new(tail: u32) -> Self {
        Self {
            registers: [(MSGQ_TAIL, tail), (MSGQ_HEAD, tail), (LPQ_HEAD, 0)].into(),
            surface: vec![0; SURFACE_MODEL_BYTES],
            trace: Vec::new(),
            checks: Vec::new(),
            replies: Vec::new(),
            passes: 0,
            reply_sequence: None,
            trailing: 0,
            fail_reply_copy: false,
            fail_head_after_copy: false,
            reply_copy_failed: false,
            reply_queue: (Queue::Low, LPQ_HEAD),
            fail_head_after_reply: None,
            fail_payload_reads: 0,
            payload_error: NvStatus(0x999),
            halt_on_pass: None,
            halt_after_clear_on_pass: None,
            fail_interrupt_pass: None,
            fail_init_done: false,
        }
    }

    fn element(&self, index: u32) -> &[u8] {
        let start = (LPQ_OFFSET + index * COMMAND_ELEMENT) as usize;
        &self.surface[start..start + COMMAND_ELEMENT as usize]
    }
}

fn init_message(fields: &BTreeMap<String, u32>) -> [u8; MESSAGE_ELEMENT as usize] {
    let get = |name: &str, default: u32| fields.get(name).copied().unwrap_or(default);
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = get("unit", 0xf) as u8;
    message[1] = 0x3c;
    message[6] = get("kind", 0) as u8;
    message[0x20..0x22].copy_from_slice(&(get("offset", 0x100) as u16).to_le_bytes());
    message[0x22..0x24].copy_from_slice(&(get("size", 0x200) as u16).to_le_bytes());
    message[0x24..0x26].copy_from_slice(&(get("falcon", 0x1234) as u16).to_le_bytes());
    message[0x26] = get("status", 0) as u8;
    message
}

/// Build a 64-byte MSGQ element with arbitrary size, declared length,
/// classification bytes, sequence, flags, message number and checksum error.
#[allow(clippy::too_many_arguments)]
fn message_element(
    unit: u8,
    size: u8,
    length: u16,
    b5: u8,
    b6: u8,
    sequence: u8,
    flags: u8,
    number: u16,
    bad: u16,
) -> [u8; MESSAGE_ELEMENT as usize] {
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = unit;
    message[1] = size;
    message[3] = sequence;
    message[5] = b5;
    message[6] = b6;
    message[0xa..0xc].copy_from_slice(&length.to_le_bytes());
    message[0xc..0xe].copy_from_slice(&number.to_le_bytes());
    message[0x14] = sequence;
    message[0x15] = flags;
    let covered = ((usize::from(length) + 7) & !3).min(message.len());
    let total = message[..covered]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |sum, word| {
            sum.wrapping_add(u16::from_le_bytes(*word))
        });
    message[0xe..0x10].copy_from_slice(&bad.wrapping_sub(total).to_le_bytes());
    message
}

/// The reply element the oracle harness writes (its `fbq_message`).
fn reply_message(sequence: u8, reply: Reply) -> [u8; MESSAGE_ELEMENT as usize] {
    let (_, _, number, flags, _, bad, class) = reply;
    message_element(0x0f, 0x18, 0x14, 0x0f, class, sequence, flags, number, bad)
}

impl Io for Model {
    type Timeout = ();

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_head_after_copy && self.reply_copy_failed && offset == LPQ_HEAD {
            return Err(NvStatus(0x999));
        }
        if self.fail_head_after_reply == Some(offset)
            && self.passes != 0
            && self.registers[&MSGQ_HEAD] == self.registers[&MSGQ_TAIL]
        {
            self.fail_head_after_reply = None;
            return Err(NvStatus(0x999));
        }
        let value = *self
            .registers
            .get(&offset)
            .unwrap_or_else(|| panic!("unexpected read {offset:#x}"));
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        self.registers.insert(offset, value);
        if offset == pmu_irq_service::IRQSCLR && self.halt_after_clear_on_pass == Some(self.passes)
        {
            self.registers
                .insert(pmu_irq_service::IRQSTAT, pmu_irq_service::BIT_HALT);
        }
        Ok(())
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if offset == LPQ_OFFSET + REQUEST_OFFSET && self.fail_payload_reads != 0 {
            self.fail_payload_reads -= 1;
            return Err(self.payload_error);
        }
        self.trace.push(format!(
            "l:{:x}+{:x}",
            SURFACE + u64::from(offset),
            out.len()
        ));
        if self.fail_reply_copy && offset < MSGQ_OFFSET {
            self.reply_copy_failed = true;
            return Err(NvStatus(0x40));
        }
        out.copy_from_slice(&self.surface[offset as usize..offset as usize + out.len()]);
        Ok(())
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "c:{:x}+{:x}:{}",
            SURFACE + u64::from(offset),
            bytes.len(),
            &sha256(bytes)[..16]
        ));
        self.surface[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.trace.push("kb:3".to_string());
        Ok(())
    }

    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.trace.push("ts:0:0".to_string());
        Ok(())
    }

    fn timeout_check(&mut self, _: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        let status = if self.checks.is_empty() {
            0
        } else {
            self.checks.remove(0)
        };
        self.trace.push(format!("tc:{line:x}:{status:x}"));
        Ok(NvStatus(status))
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.trace.push("irq".to_string());
        self.passes += 1;
        if self.fail_interrupt_pass == Some(self.passes) {
            return Err(NvStatus(0x999));
        }
        if self.halt_on_pass == Some(self.passes) {
            self.registers
                .insert(pmu_irq_service::IRQSTAT, pmu_irq_service::BIT_HALT);
            return Ok(true);
        }
        let Some(reply) = self
            .replies
            .iter()
            .copied()
            .find(|reply| reply.0 == self.passes)
        else {
            return Ok(false);
        };
        let (queue, head) = self.reply_queue;
        let index = (self.registers[&head] + ELEMENTS - 1) % ELEMENTS;
        let start = (queue.offset() + index * COMMAND_ELEMENT) as usize;
        let sequence = self
            .reply_sequence
            .take()
            .unwrap_or(self.surface[start + 0xb]);
        self.surface[start + 0x18] = 0;
        self.surface[start + 0x19] = reply.4;
        self.surface[start + 0x24] = 0x77;
        let message = (MSGQ_OFFSET + reply.1 * MESSAGE_ELEMENT) as usize;
        self.surface[message..message + MESSAGE_ELEMENT as usize]
            .copy_from_slice(&reply_message(sequence, reply));
        self.registers
            .insert(MSGQ_HEAD, (reply.1 + 1 + self.trailing) % ELEMENTS);
        Ok(true)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.trace.push("n:2d".to_string());
        if self.fail_init_done {
            // The GP107 build-magic read (`gp107_pmu.rs`) returns this status.
            return Err(NvStatus(0xffff));
        }
        Ok(())
    }

    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.trace.push(format!("gs:{}", u32::from(begin)));
        Ok(())
    }

    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        // The manager reads 0x10ac08 once per registered Falcon it passes:
        // FECS, GPCCS, NVDEC, PMU, SEC2.
        let reads = match falcon {
            FALCON_FECS => 1,
            FALCON_GPCCS => 2,
            FALCON_SEC2 => 5,
            _ => return Ok(None),
        };
        for _ in 0..reads {
            self.trace.push("r:10ac08:0".to_string());
        }
        Ok(Some(false))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[2 * index..2 * index + 2], 16).unwrap())
        .collect()
}

#[test]
fn traced_layout_and_request_bytes() {
    // BAR2 extents of the traced run: the surface is mapped at BAR2 0x8000,
    // commands are 2,048-byte copies starting at 0x10200 (LPQ element 0) and
    // messages 64-byte copies starting at 0x18240 (MSGQ element 1; the INIT
    // message is the 60-byte copy at 0x18200).
    const BAR2_BASE: u32 = 0x8000;
    assert_eq!(BAR2_BASE + LPQ_OFFSET, 0x1_0200);
    assert_eq!(BAR2_BASE + MSGQ_OFFSET, 0x1_8200);
    assert_eq!(BAR2_BASE + LPQ_OFFSET + REQUEST_OFFSET, 0x1_0214);
    assert_eq!(BAR2_BASE + BUILD_FIELDS[0], 0x1_8624);
    let request = bootstrap_request(FALCON_SEC2, true);
    let (element, heap) = command_element(1, 0x100, 2, &request).unwrap();
    assert_eq!(heap, 0x2c);
    let expected = [
        "01000000",
        "2c00",
        "0001",
        "0a0c0102",
        "00000000",
        "14010000",
        "000a0200",
        "00000000",
        "0000000000000000",
        "07000000",
        "01000000",
    ]
    .concat();
    assert_eq!(hex(&element[..0x2c]), expected);
    assert!(element[0x2c..].iter().all(|byte| *byte == 0));
    assert_eq!(&hex(&region_request(1, 0))[..8], "000a0000");
    assert!(command_element(0, 0, 1, &[0; 0x7ec]).is_none());
}

#[test]
fn gp107_requests_use_the_pascal_command_heads() {
    for (queue, register) in [(Queue::High, 0x10_a4a0), (Queue::Low, 0x10_a4a4)] {
        let mut transport = Transport::for_gp107();
        let mut model = Model::new(0);
        model.registers.remove(&LPQ_HEAD);
        model.registers.insert(register, 0);
        model.reply_queue = (queue, register);
        model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
            .copy_from_slice(&init_message(&BTreeMap::new()));
        assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
        model.replies.push((1, 1, 1, 0, 0, 0, 4));

        let mut request = region_request(1, 0);
        assert_eq!(
            transport.execute_on(&mut model, queue, &mut request),
            Ok(NvStatus::OK)
        );
        assert_eq!(request[0x10], 0x77);
        assert_eq!(model.registers[&register], 1);
        assert_eq!(model.registers[&MSGQ_TAIL], 2);
        assert!(!model.registers.contains_key(&HPQ_HEAD));
        assert!(!model.registers.contains_key(&LPQ_HEAD));
        assert_eq!(
            model
                .trace
                .iter()
                .filter(|event| event.starts_with(&format!("r:{register:x}:")))
                .count(),
            4,
        );
    }
}

#[test]
fn message_element_checks() {
    let message = reply_message(3, (1, 1, 7, 2, 0, 0, 4));
    let parsed = MessageElement::parse(&message);
    assert!(parsed.is_reply && parsed.checksum_ok);
    assert_eq!(
        (parsed.sequence, parsed.flags, parsed.number, parsed.length),
        (3, 2, 7, 0x14)
    );
    let parsed = MessageElement::parse(&reply_message(3, (1, 1, 7, 0, 0, 1, 0)));
    assert!(!parsed.is_reply && !parsed.checksum_ok);
}

#[test]
fn refusals_do_not_guess() {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    assert_eq!(transport.receive_init(&mut model), Err(INVALID_STATE));
    // An event message (not a reply) is refused after its element was consumed.
    model.replies = vec![(1, 1, 1, 0, 0, 0, 0)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NOT_SUPPORTED)
    );
    // The callback and no-wait forms.
    let mut request = [0u8; 0x18];
    request[0] = 2;
    assert_eq!(
        Transport::default().execute(&mut model, &mut request),
        Ok(NOT_READY)
    );
}

fn fields(text: &str) -> BTreeMap<String, String> {
    text.split_whitespace()
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (key.to_string(), value.to_string())
        })
        .collect()
}

fn ready() -> (Model, Transport) {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.trace.clear();
    (model, transport)
}

#[test]
fn gp107_init_requires_encodable_command_memory() {
    for (offset, size, valid) in [
        (0xffc0, 0x40, true),
        (0xffc0, 0x5f, true), // Trailing partial block cannot be allocated.
        (0xffe0, 0x40, false),
        (0xfff0, 0x60, false),
    ] {
        let mut transport = Transport::for_gp107();
        let mut model = Model::new(0);
        let fields = [("offset".into(), offset), ("size".into(), size)].into();
        model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
            .copy_from_slice(&init_message(&fields));
        let result = transport.receive_init(&mut model);
        assert_eq!(
            result,
            if valid {
                Ok(NvStatus::OK)
            } else {
                Err(NO_MEMORY)
            }
        );
        assert_eq!(transport.is_ready(), valid);
    }
}

#[test]
fn init_done_error_leaves_transport_not_ready() {
    let mut transport = Transport::default();
    let mut model = Model::new(0);
    model.fail_init_done = true;
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Err(NvStatus(0xffff)));
    assert!(!transport.is_ready());
    assert!(transport.has_failed());
}

#[test]
fn region_short_reply_status_depends_on_queue_layout() {
    for (mut transport, head, gp107) in [
        (Transport::default(), LPQ_HEAD, false),
        (Transport::for_gp107(), GP107_LPQ_HEAD, true),
    ] {
        let mut model = Model::new(0);
        model.registers.insert(head, 0);
        model.reply_queue = (Queue::Low, head);
        model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
            .copy_from_slice(&init_message(&BTreeMap::new()));
        assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
        model.replies.push((1, 1, 1, 2, 1, 0, 4));
        let status = transport.register_region(&mut model, (1, 0)).unwrap();
        assert_eq!(status == NvStatus::OK, !gp107);
        assert_eq!(transport.region_sent(), !gp107);
    }
}

#[test]
fn acr_region_registration_reuses_an_acknowledged_region() {
    let (mut model, mut transport) = ready();
    transport.command_heads = [GP107_HPQ_HEAD, GP107_LPQ_HEAD];
    model.registers.insert(GP107_LPQ_HEAD, 0);
    model.reply_queue = (Queue::Low, GP107_LPQ_HEAD);
    model.replies.push((1, 1, 1, 0, 0, 0, 4));
    assert_eq!(
        transport.register_region(&mut model, (1, 0)),
        Ok(NvStatus::OK)
    );
    assert!(transport.region_sent());
    model.trace.clear();
    assert_eq!(
        transport.register_region(&mut model, (1, 1)),
        Err(INVALID_STATE)
    );
    assert_eq!(
        transport.register_region(&mut model, (1, 0)),
        Ok(NvStatus::OK)
    );
    assert!(model.trace.is_empty());

    transport.shut_down();
    assert!(!transport.region_sent());
    assert_eq!(
        transport.register_region(&mut model, (1, 0)),
        Err(NOT_READY)
    );
}

#[test]
#[ignore = "requires the original-instruction oracle (tools/check_gpu_pmu_fbq_binary.py)"]
fn transport_matches_the_original_instruction_oracle() {
    let path = std::env::var_os("NV_RS_PMU_FBQ_ORACLE").expect("run the oracle harness first");
    let oracle = std::fs::read_to_string(path).unwrap();
    let (mut scenario, mut state) = (String::new(), None::<(Model, Transport)>);
    let (mut counts, mut failed, mut timed_out) = (BTreeMap::new(), 0, 0);
    for (number, row) in oracle.lines().enumerate() {
        let columns: Vec<&str> = row.split('|').collect();
        assert_eq!(columns.len(), 5, "row {number}");
        let (kind, label, extra) = (columns[0], fields(columns[1]), fields(columns[3]));
        let expected = u32::from_str_radix(columns[2], 16).unwrap();
        let context = format!("row {number}: {}", columns[1]);
        *counts.entry(kind.to_string()).or_insert(0) += 1;
        failed += usize::from(expected != 0);
        if kind == "I" {
            let numeric: BTreeMap<String, u32> = label
                .iter()
                .map(|(key, value)| (key.clone(), u32::from_str_radix(value, 16).unwrap()))
                .collect();
            let mut model = Model::new(numeric["tail"]);
            let at = (MSGQ_OFFSET + numeric["tail"] * MESSAGE_ELEMENT) as usize;
            model.surface[at..at + MESSAGE_ELEMENT as usize]
                .copy_from_slice(&init_message(&numeric));
            let mut transport = Transport::default();
            let status = transport.receive_init(&mut model).unwrap();
            assert_eq!(status.0, expected, "{context}");
            assert_eq!(model.trace.join(" "), columns[4], "{context}");
            assert_eq!(
                format!("{:x}", u32::from(transport.is_ready())),
                extra["ready"]
            );
            assert_eq!(
                format!("{:x}", transport.falcon_value()),
                extra["value"],
                "{context}"
            );
            continue;
        }
        if label["s"] != scenario {
            scenario = label["s"].clone();
            state = Some(if scenario == "11" {
                (Model::new(0), Transport::default())
            } else {
                ready()
            });
        }
        let (model, transport) = state.as_mut().unwrap();
        model.trace.clear();
        model.passes = 0;
        model.replies = label["replies"]
            .split(',')
            .filter(|item| *item != "-")
            .map(|item| {
                let values: Vec<u32> = item
                    .split(':')
                    .map(|value| u32::from_str_radix(value, 16).unwrap())
                    .collect();
                // The pass and position are printed in decimal by the harness.
                let decimal: Vec<u32> = item
                    .split(':')
                    .take(2)
                    .map(|value| value.parse().unwrap())
                    .collect();
                (
                    decimal[0],
                    decimal[1],
                    values[2] as u16,
                    values[3] as u8,
                    values[4] as u8,
                    values[5] as u16,
                    values[6] as u8,
                )
            })
            .collect();
        model.checks = label["checks"]
            .split(',')
            .filter(|item| *item != "-")
            .map(|value| u32::from_str_radix(value, 16).unwrap())
            .collect();
        timed_out += usize::from(model.checks.contains(&0x65));
        let head = model.registers[&LPQ_HEAD];
        let status = if kind == "R" {
            let falcon = u32::from_str_radix(&label["falcon"], 16).unwrap();
            let flags = u32::from_str_radix(&label["flags"], 16).unwrap();
            let status = transport
                .falcon_request(model, falcon, flags, (1, 0))
                .unwrap();
            assert_eq!(
                format!("{:x}", u32::from(transport.region_sent())),
                extra["a37d"],
                "{context}"
            );
            status
        } else {
            let mut request = unhex(&label["rpc"]);
            let status = transport.execute(model, &mut request).unwrap();
            assert_eq!(hex(&request), extra["after"], "{context}");
            status
        };
        assert_eq!(status.0, expected, "{context}");
        assert_eq!(model.trace.join(" "), columns[4], "{context}");
        let posted = (model.registers[&LPQ_HEAD] + ELEMENTS - head) % ELEMENTS;
        let elements: Vec<&[u8]> = (0..posted)
            .map(|index| model.element((head + index) % ELEMENTS))
            .collect();
        let digests: Vec<String> = elements
            .iter()
            .map(|element| sha256(element)[..16].to_string())
            .collect();
        let digests = if digests.is_empty() {
            "-".to_string()
        } else {
            digests.join(",")
        };
        assert_eq!(digests, extra["sha"], "{context}");
        if let Some(prefixes) = extra.get("elements").filter(|value| *value != "-") {
            let ours: Vec<String> = elements
                .iter()
                .map(|element| hex(&element[..0x40]))
                .collect();
            assert_eq!(&ours.join(","), prefixes, "{context}");
        }
    }
    assert!(
        counts["I"] >= 13 && counts["R"] >= 18 && counts["P"] >= 25,
        "{counts:?}"
    );
    assert!(failed >= 15 && timed_out >= 2, "{failed} {timed_out}");
}

/// Head and tail register accesses of one traced exchange, in order.
fn queue_accesses(lines: &[&str], first: usize, last: usize) -> Vec<String> {
    lines[first - 1..last]
        .iter()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let offset = u32::from_str_radix(parts[1], 16).unwrap();
            [LPQ_HEAD, MSGQ_HEAD, MSGQ_TAIL].contains(&offset).then(|| {
                format!(
                    "{}:{offset:x}:{}",
                    parts[0].to_lowercase(),
                    parts[2].trim_start_matches("0x")
                )
            })
        })
        .collect()
}

#[test]
#[ignore = "requires the physical transcript target/trace/b3-bar0.txt"]
fn exchanges_reproduce_the_traced_queue_register_sequences() {
    let path = std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("the BAR0 transcript");
    let transcript = std::fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = transcript.lines().collect();
    // INIT (147607-147608), then the first command (147609-147612).  Its
    // reply and the second command: 147657-147665 and 147704-147707.  The
    // PMU's interrupt entry adds a head and tail read after its IRQSCLR
    // write (147667-147668, 147624-147625), which is outside this module.
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4)];
    let mut request = [0u8; 0x14];
    request[1] = 3;
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Ok(NvStatus::OK)
    );
    model.passes = 0;
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Ok(NvStatus::OK)
    );
    let ours: Vec<String> = model
        .trace
        .iter()
        .filter(|token| token.starts_with("r:10a") || token.starts_with("w:10a"))
        .cloned()
        .collect();
    let mut expected = queue_accesses(&lines, 147_607, 147_612);
    // First interrupt entry after the command: queue empty (147621-147622).
    expected.extend(queue_accesses(&lines, 147_657, 147_665));
    expected.extend(queue_accesses(&lines, 147_704, 147_707));
    expected.extend(queue_accesses(&lines, 147_780, 147_788));
    assert_eq!(ours, expected);
    // Every later head write of the transcript advances by one modulo 16, as
    // `execute` does, and every tail write likewise.
    for register in [LPQ_HEAD, MSGQ_TAIL] {
        let writes: Vec<u32> = lines[147_456..164_712]
            .iter()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split_whitespace().collect();
                (parts[0] == "W" && u32::from_str_radix(parts[1], 16) == Ok(register))
                    .then(|| u32::from_str_radix(parts[2].trim_start_matches("0x"), 16).unwrap())
            })
            .collect();
        assert!(writes.len() > 100, "{register:#x}: {}", writes.len());
        assert_eq!(writes[0], 1);
        assert!(writes
            .windows(2)
            .all(|pair| pair[1] == (pair[0] + 1) % ELEMENTS));
    }
}

/// A PMU that always has one more acceptable event: head never equals tail.
struct Flood {
    tail: u32,
    events: u32,
    accesses: u32,
}

impl Io for Flood {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.accesses += 1;
        Ok(match offset {
            MSGQ_HEAD => (self.tail + 1) % ELEMENTS,
            MSGQ_TAIL => self.tail,
            other => panic!("unexpected read {other:#x}"),
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        assert_eq!(offset, MSGQ_TAIL);
        self.tail = value;
        Ok(())
    }
    fn surface_read(&mut self, _offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        // Unit 1, 8 bytes, length 4: an event no table entry handles.
        out.fill(0);
        out[0] = 1;
        out[1] = 8;
        out[0xa] = 4;
        Ok(())
    }
    fn surface_write(&mut self, _: u32, _: &[u8]) -> Result<(), NvStatus> {
        panic!("nothing is posted")
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        panic!("nothing is posted")
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Ok(true)
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn falcon_lookup(&mut self, _: u32) -> Result<Option<bool>, NvStatus> {
        Ok(None)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn event(
        &mut self,
        _: Option<&'static pmu_events::Handler>,
        _: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        self.events += 1;
        Ok(NvStatus::OK)
    }
}

#[test]
fn a_queue_that_never_empties_ends_the_call() {
    let mut flood = Flood {
        tail: 3,
        events: 0,
        accesses: 0,
    };
    let mut transport = Transport::default();
    let mut reply = [0u8; 0x18];
    assert_eq!(
        transport.receive(&mut flood, &mut reply),
        Err(INVALID_STATE)
    );
    // Twice the queue, each taken as the original takes it, then the refusal
    // after the two reads that showed one more.
    assert_eq!(flood.events, RECEIVE_LIMIT);
    assert_eq!(flood.tail, (3 + RECEIVE_LIMIT) % ELEMENTS);
    assert_eq!(flood.accesses, RECEIVE_LIMIT * 5 + 2);
    // The next call starts a new count.
    assert_eq!(
        transport.receive(&mut flood, &mut reply),
        Err(INVALID_STATE)
    );
    assert_eq!(flood.events, 2 * RECEIVE_LIMIT);
}

#[test]
fn a_reply_for_a_longer_request_is_refused_not_indexed() {
    // A request of 0x18 bytes is pending and its reply arrives while a
    // caller receives with a shorter buffer.
    let (mut model, mut transport) = ready();
    transport.pending = Some(Pending {
        slot: Slot {
            queue: Queue::Low,
            index: 0,
            heap_offset: 0x100,
        },
        sequence: 5,
        bytes: 0x18,
        done: false,
        fixed_surface: None,
    });
    let tail = model.registers[&MSGQ_TAIL];
    let message = (MSGQ_OFFSET + tail * MESSAGE_ELEMENT) as usize;
    model.surface[message..message + MESSAGE_ELEMENT as usize]
        .copy_from_slice(&reply_message(5, (1, tail, 2, 0, 0, 0, 4)));
    model.registers.insert(MSGQ_HEAD, (tail + 1) % ELEMENTS);
    let mut short = [0u8; 0x14];
    assert_eq!(
        transport.receive(&mut model, &mut short),
        Err(INVALID_STATE)
    );
}

/// Fails staging or the interrupt query of the published request.
struct Broken(Model, bool);
impl Io for Broken {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.0.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.0.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        if self.1 {
            Err(NvStatus(0x999))
        } else {
            self.0.bus_flush()
        }
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.0.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.0.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus(0x999))
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.0.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.0.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.0.falcon_lookup(falcon)
    }
}

#[test]
fn a_region_acknowledgment_survives_a_command_head_read_failure() {
    for reply_status in [0, 1] {
        let (mut model, mut transport) = ready();
        transport.command_heads = [GP107_HPQ_HEAD, GP107_LPQ_HEAD];
        model.registers.insert(GP107_LPQ_HEAD, 0);
        model.reply_queue = (Queue::Low, GP107_LPQ_HEAD);
        model.fail_head_after_reply = Some(GP107_LPQ_HEAD);
        model.replies.push((1, 1, 1, 0, reply_status, 0, 4));
        assert_eq!(
            transport.register_region(&mut model, (1, 0)),
            Err(NvStatus(0x999))
        );
        assert_eq!(transport.region_sent(), reply_status == 0);
        assert!(!transport.has_unretired_reply());
        if reply_status == 0 {
            assert_eq!(
                transport.register_region(&mut model, (2, 0)),
                Err(INVALID_STATE)
            );
            assert_eq!(model.registers[&GP107_LPQ_HEAD], 1);
        }
    }
}

#[test]
fn halt_in_final_irq_sample_blocks_queue_reuse() {
    use pmu_irq_service::*;
    for halt in [false, true] {
        let (mut model, mut transport) = ready();
        transport.command_heads = [GP107_HPQ_HEAD, GP107_LPQ_HEAD];
        model.registers.insert(GP107_LPQ_HEAD, 0);
        model.reply_queue = (Queue::Low, GP107_LPQ_HEAD);
        transport.interrupt_entry = Some(Gate::running(STATE_INIT_DONE));
        model.registers.insert(IRQSTAT, BIT_MESSAGE);
        model.registers.insert(IRQMASK, BIT_MESSAGE | BIT_HALT);
        model.registers.insert(IRQDEST, BIT_MESSAGE | BIT_HALT);
        model.registers.insert(MAILBOX0, 0);
        if halt {
            model.halt_after_clear_on_pass = Some(1);
        }
        model.replies.push((1, 1, 1, 0, 0, 0, 4));
        model.replies.push((2, 2, 2, 0, 0, 0, 4));
        let mut request = bootstrap_request(FALCON_FECS, true);
        let status = transport.execute(&mut model, &mut request);
        if halt {
            assert_eq!(status, Err(NOT_SUPPORTED));
            assert!(transport.has_failed());
            assert_eq!(
                transport.execute(&mut model, &mut request),
                Err(INVALID_STATE)
            );
            assert_eq!(model.registers[&GP107_LPQ_HEAD], 1);
        } else {
            assert_eq!(status, Ok(NvStatus::OK));
            assert_eq!(
                transport.execute(&mut model, &mut request),
                Ok(NvStatus::OK)
            );
            assert_eq!(model.registers[&GP107_LPQ_HEAD], 2);
        }
    }
}

#[test]
fn a_read_failure_after_reply_retirement_preserves_the_transport() {
    let (mut model, mut transport) = ready();
    let tail = model.registers[&MSGQ_TAIL];
    model.fail_head_after_reply = Some(MSGQ_HEAD);
    model.replies.push((1, tail, 1, 0, 0, 0, 4));
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NvStatus(0x999))
    );
    assert_eq!(transport.pending, None);
    assert!(!transport.has_failed());
}

#[test]
fn a_failed_wait_leaves_no_pending_request() {
    let (model, mut transport) = ready();
    let mut broken = Broken(model, false);
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut broken, &mut request),
        Err(NvStatus(0x999))
    );
    assert_eq!(transport.pending, None);
    assert!(transport.last_execute_published());

    // A subsequent pre-publication failure on the same Transport must reset the flag.
    let mut short = [0u8; 8];
    assert_eq!(
        transport.execute(&mut broken, &mut short),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert!(!transport.last_execute_published());
}

/// Fails one step of the post before any queue-head store occurs: the
/// queue-head read, the command element copy, the bus flush or the doorbell
/// write (matching `Io::write32`'s pre-store error contract).
struct FailDoorbell {
    inner: Model,
    fail_head_read: bool,
    fail_head_write: bool,
    fail_surface_write: bool,
    fail_bus_flush: bool,
}
impl Io for FailDoorbell {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_head_read && offset == Queue::Low.head() {
            return Err(NvStatus(0x40));
        }
        self.inner.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if self.fail_head_write && offset == Queue::Low.head() {
            return Err(NvStatus(0x40));
        }
        self.inner.write32(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.inner.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        if self.fail_surface_write {
            return Err(NvStatus(0x40));
        }
        self.inner.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        if self.fail_bus_flush {
            return Err(NvStatus(0x40));
        }
        self.inner.bus_flush()
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.inner.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.inner.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.inner.interrupt_pass()
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.inner.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.inner.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.inner.falcon_lookup(falcon)
    }
}

#[test]
fn last_execute_published_distinguishes_pre_and_post_doorbell_failures() {
    let (model, mut transport) = ready();
    let mut pre = FailDoorbell {
        inner: model,
        fail_head_read: true,
        fail_head_write: false,
        fail_surface_write: false,
        fail_bus_flush: false,
    };
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut pre, &mut request),
        Err(NvStatus(0x40))
    );
    assert!(!transport.last_execute_published());

    // Per `Io::write32`'s contract, an `Err` guarantees no doorbell store reached hardware.
    let (model2, mut transport2) = ready();
    let mut pre_store_write_err = FailDoorbell {
        inner: model2,
        fail_head_read: false,
        fail_head_write: true,
        fail_surface_write: false,
        fail_bus_flush: false,
    };
    let mut request2 = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport2.execute(&mut pre_store_write_err, &mut request2),
        Err(NvStatus(0x40))
    );
    assert!(!transport2.last_execute_published());
    assert!(!transport2.has_failed());
    assert_eq!(transport2.last_sequence, 0);
}

/// IRQ clear (`IRQSCLR`) fails after the reply has been retired.
struct ClearFails(Model);

impl Io for ClearFails {
    type Timeout = ();

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if offset == pmu_irq_service::IRQSCLR {
            return Err(NvStatus(0x999));
        }
        self.0.write32(offset, value)
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.0.surface_read(offset, out)
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.0.surface_write(offset, bytes)
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.0.bus_flush()
    }

    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.0.timeout_start()
    }

    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.0.timeout_check(timeout, line)
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.0.interrupt_pass()
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.0.init_done()
    }

    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.0.gpu_section(begin)
    }

    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.0.falcon_lookup(falcon)
    }
}

#[test]
fn irq_clear_after_retired_fan_load_keeps_fan_loaded_and_reset_on_stop() {
    use crate::gpu::gp10x_fan::{self, FanLoadAccounting};
    use pmu_irq_service::*;

    let (mut model, mut transport) = ready();
    transport.interrupt_entry = Some(Gate::running(STATE_INIT_DONE));
    model.registers.insert(IRQSTAT, BIT_MESSAGE);
    model.registers.insert(IRQMASK, BIT_MESSAGE);
    model.registers.insert(IRQDEST, BIT_MESSAGE);
    model.registers.insert(MAILBOX0, 0);
    let tail = model.registers[&MSGQ_TAIL];
    model.replies.push((1, tail, 1, 0, 0, 0, 4));
    let mut io = ClearFails(model);

    let mut load = gp10x_fan::build_load_rpc(true);
    let executed = transport.execute_on(&mut io, Queue::Low, &mut load);
    assert!(executed.is_err());
    assert!(transport.last_execute_published());
    assert!(!transport.has_failed());
    assert!(!transport.has_unretired_reply());

    let mut accounting = FanLoadAccounting::default();
    let publish = accounting.after_load(
        executed,
        transport.last_execute_published(),
        transport.has_failed(),
    );
    assert!(accounting.fan_loaded);
    assert!(publish.is_err());

    let tail = io.0.registers[&MSGQ_TAIL];
    io.0.replies.push((2, tail, 2, 0, 0, 0, 4));
    let mut unload = gp10x_fan::build_load_rpc(false);
    let unload = match transport.execute_on(&mut io, Queue::Low, &mut unload) {
        Ok(status) if status == NvStatus::OK => Ok(()),
        Ok(status) | Err(status) => Err(status),
    };
    let release = accounting.after_release(unload);
    assert!(accounting.fan_loaded);
    assert!(accounting.reset_on_stop);
    assert!(release.is_err());
}

#[test]
fn a_failed_stage_preserves_the_sequence_and_command_heap() {
    let (model, mut transport) = ready();
    let mut broken = Broken(model, true);
    let sequence = transport.last_sequence;
    let head = transport.command_head(Queue::Low);
    let index = broken.0.registers[&head];
    for _ in 0..128 {
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(
            transport.execute(&mut broken, &mut request),
            Err(NvStatus(0x999))
        );
        assert_eq!(transport.pending, None);
        assert!(!transport.has_failed());
        assert_eq!(transport.last_sequence, sequence);
        assert_eq!(broken.0.registers[&head], index);
    }
}

fn command_free(transport: &Transport) -> u32 {
    transport
        .memory
        .as_ref()
        .map(CommandMemory::largest_free_bytes)
        .unwrap_or(0)
}

fn hshub_update() -> [u8; 0x20] {
    let mut rpc = [0u8; 0x20];
    rpc[1] = UNIT_INIT;
    rpc[2] = 0x09;
    rpc
}

fn inject_reply(model: &mut Model, sequence: u8, number: u16) {
    let tail = model.registers[&MSGQ_TAIL];
    let at = (MSGQ_OFFSET + tail * MESSAGE_ELEMENT) as usize;
    model.surface[at..at + MESSAGE_ELEMENT as usize]
        .copy_from_slice(&reply_message(sequence, (1, tail, number, 0, 0, 0, 4)));
    model.registers.insert(MSGQ_HEAD, (tail + 1) % ELEMENTS);
}

fn timed_out_transport() -> (Model, Transport, u32) {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.checks = vec![0x65];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(transport.execute(&mut model, &mut request), Ok(TIMEOUT));
    assert_eq!(transport.pending, None);
    (model, transport, before)
}

/// `_nv052441rm` at 0xa06e6a: a 0x65 reply wait cancels the sequence
/// (`_nv028625rm`) and returns 0x65 without marking the transport failed.
#[test]
fn a_reply_timeout_cancels_the_sequence_and_keeps_command_memory() {
    let (_model, transport, before) = timed_out_transport();
    assert!(!transport.has_failed());
    assert!(command_free(&transport) < before);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));
}

/// `_nv052433rm` at 0xa07689: a reply whose sequence is phase 3 runs
/// `_nv028653rm` then `_nv028656rm` and does not copy into the caller's
/// buffer (the waiter already returned).
#[test]
fn a_late_reply_after_timeout_releases_memory_without_copying() {
    let (mut model, mut transport, before) = timed_out_transport();
    inject_reply(&mut model, 1, 1);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert!(scratch.iter().all(|byte| *byte == 0xaa));
    assert_eq!(command_free(&transport), before);
    assert_eq!(transport.cancelled_offset(1), None);
}

/// `_nv052461rm` after a timeout: the next post is a new sequence, not
/// `INVALID_STATE`. The HSHUB update (`unit=0x0f, func=9`) is the caller
/// that #428 saw refused.
#[test]
fn hshub_rpc_after_a_timeout_is_not_refused() {
    let (mut model, mut transport, _) = timed_out_transport();
    model.passes = 0;
    model.replies = vec![(2, 1, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert!(!transport.has_failed());
}

/// A late reply that arrives while a later RPC is waiting must retire the
/// cancelled slot and leave the new request pending until its own reply.
#[test]
fn a_late_reply_during_a_later_wait_does_not_complete_the_new_request() {
    let (mut model, mut transport, before) = timed_out_transport();
    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4), (2, 2, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    rpc[4] = 0xaa;
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(transport.cancelled_offset(1), None);
    assert_eq!(command_free(&transport), before);
    assert_ne!(rpc[4], 0xaa);
}

/// `_nv028648rm` searches from last+1 and skips a non-free slot, so a wrap
/// back onto a cancelled sequence does not reuse it.
#[test]
fn sequence_allocation_skips_a_cancelled_slot() {
    let (mut model, mut transport, _) = timed_out_transport();
    transport.last_sequence = 0;
    model.passes = 0;
    model.replies = vec![(2, 1, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.element(1)[0xb], 2);
}

/// A reply byte of 64 or more is not a sequence id. It must be refused as an
/// unknown sequence, not overflow the cancelled-mask shift (overflow checks are
/// on in the kernel build).
#[test]
fn a_reply_with_an_out_of_range_sequence_is_refused_without_overflow() {
    for sequence in [SEQUENCES, 0x7f, 0xff] {
        let (mut model, mut transport, _) = timed_out_transport();
        inject_reply(&mut model, sequence, 1);
        let mut scratch = [0u8; 0x18];
        assert_eq!(
            transport.receive(&mut model, &mut scratch),
            Err(NOT_SUPPORTED),
            "sequence {sequence:#x}"
        );
        assert_eq!(transport.cancelled_offset(1), Some(0x100));
    }
}

/// Stock keeps one slot per sequence id, so every cancelled request's command
/// memory comes back with its late reply however many are outstanding. Nine
/// two-block requests fill a 0x240-byte region; after all nine time out and
/// are answered late the whole region is free again and a request that needs
/// nearly all of it is published.
#[test]
fn every_outstanding_cancellation_releases_its_command_memory() {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    let fields = BTreeMap::from([("size".to_string(), 0x240)]);
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&fields));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    let before = command_free(&transport);
    assert_eq!(before, 0x240);

    for _ in 1..=9u8 {
        model.checks = vec![0x65];
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(transport.execute(&mut model, &mut request), Ok(TIMEOUT));
    }
    assert_eq!(command_free(&transport), 0);
    assert_eq!(transport.cancelled_mask, 0x3fe);

    for sequence in 1..=9u8 {
        inject_reply(&mut model, sequence, u16::from(sequence));
        let mut scratch = [0xaau8; 0x18];
        assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
        assert!(scratch.iter().all(|byte| *byte == 0xaa));
    }
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    model.passes = 0;
    model.replies = vec![(1, 10, 10, 0, 0, 0, 4)];
    let mut large = [0u8; 0x200];
    large[1] = UNIT_INIT;
    large[2] = 0x09;
    assert_eq!(transport.execute(&mut model, &mut large), Ok(NvStatus::OK));
    assert_eq!(command_free(&transport), before);
}

/// A transport with command memory for more requests than a queue holds.
fn roomy_transport() -> (Model, Transport) {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    let fields = BTreeMap::from([("size".to_string(), 0x1000)]);
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&fields));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.registers.insert(HPQ_HEAD, 0);
    (model, transport)
}

/// Posts `count` requests on `queue` that all time out unanswered.
fn leave_unanswered(model: &mut Model, transport: &mut Transport, queue: Queue, count: u32) {
    for nth in 0..count {
        model.checks = vec![0x65];
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(
            transport.execute_on(model, queue, &mut request),
            Ok(TIMEOUT),
            "request {nth}"
        );
        assert!(transport.last_execute_published(), "request {nth}");
    }
}

/// `_nv013395rm`: head + 1 at the tail is a full queue. Fifteen commands the
/// PMU has not answered fill it; the sixteenth waits at line 0x4ea, gets the
/// 0x65 and publishes nothing: no element is written, the head stays, and
/// its sequence and command memory are given back.
#[test]
fn a_full_queue_never_overwrites_an_unanswered_command() {
    let (mut model, mut transport) = roomy_transport();
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    let surface = model.surface.clone();
    let (free, cancelled) = (command_free(&transport), transport.cancelled_mask);
    assert_eq!(model.registers[&LPQ_HEAD], ELEMENTS - 1);

    for _ in 0..3 {
        model.trace.clear();
        model.checks = vec![0, 0x65];
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(transport.execute(&mut model, &mut request), Ok(TIMEOUT));
        assert!(!transport.last_execute_published());
        assert_eq!(model.registers[&LPQ_HEAD], ELEMENTS - 1);
        assert!(
            model.surface == surface,
            "a command element was overwritten"
        );
        assert_eq!(
            model.trace.join(" "),
            "ts:0:0 r:10a804:f r:10a804:f r:10a804:f irq tc:4ea:0 irq tc:4ea:65 irq"
        );
        assert_eq!(command_free(&transport), free);
        assert_eq!(transport.cancelled_mask, cancelled);
        assert_eq!(transport.pending, None);
        assert!(!transport.has_failed());
    }
    // The other queue has its own elements.
    leave_unanswered(&mut model, &mut transport, Queue::High, 1);
}

/// A late reply during the wait for an element frees the oldest one, and the
/// waiting command is published behind the others in the same call.
#[test]
fn a_late_reply_lets_a_command_waiting_on_a_full_queue_through() {
    let (mut model, mut transport) = roomy_transport();
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    let oldest = model.element(0).to_vec();
    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4), (3, 2, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.registers[&LPQ_HEAD], 0);
    assert_eq!(model.element(ELEMENTS - 1)[0xb], 16);
    assert!(model.element(0) == oldest);
    assert_eq!(transport.cancelled_offset(1), None);
    // Element 15 is answered, but 1..=14 are not and hold the tail: full.
    model.checks = vec![0x65];
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(TIMEOUT));
    assert!(!transport.last_execute_published());
}

/// `_nv052001rm`: a request that finds the command memory taken by unanswered
/// commands polls for their late replies (line 0xc3) instead of being refused
/// unseen, so a PMU that answers again is usable again without a teardown.
#[test]
fn a_late_reply_frees_command_memory_for_a_waiting_request() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    leave_unanswered(&mut model, &mut transport, Queue::Low, before / 0x40);
    assert_eq!(command_free(&transport), 0);
    let head = model.registers[&LPQ_HEAD];

    let mut rpc = hshub_update();
    model.trace.clear();
    model.checks = vec![0, 0x65];
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(TIMEOUT));
    assert!(!transport.last_execute_published());
    assert_eq!(model.trace.join(" "), "ts:0:0 irq tc:c3:0 irq tc:c3:65 irq");
    assert_eq!(model.registers[&LPQ_HEAD], head);

    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4), (3, 2, 2, 0, 0, 0, 4)];
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.registers[&LPQ_HEAD], head + 1);
    assert_eq!(transport.cancelled_offset(1), None);
    assert_eq!(command_free(&transport), 0x40);
}

/// `_nv013390rm` moves the tail past free elements only: a reply out of
/// order frees its element but not the older ones in front of it.
#[test]
fn the_oldest_unanswered_command_holds_the_tail() {
    let (mut model, mut transport) = roomy_transport();
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    let mut scratch = [0u8; 0x18];
    for sequence in 2..=15u8 {
        inject_reply(&mut model, sequence, u16::from(sequence));
        assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    }
    model.checks = vec![0x65];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(TIMEOUT));
    assert!(!transport.last_execute_published());

    inject_reply(&mut model, 1, 1);
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
}

/// Both queues full, with the ids wrapping past 63: every cancelled sequence
/// keeps its own offset and element, and the late replies free all of them.
#[test]
fn both_full_queues_are_released_by_their_late_replies() {
    let (mut model, mut transport) = roomy_transport();
    let before = command_free(&transport);
    transport.last_sequence = 50;
    for queue in [Queue::High, Queue::Low] {
        leave_unanswered(&mut model, &mut transport, queue, ELEMENTS - 1);
    }
    let order = || (51..SEQUENCES).chain(0..17);
    assert_eq!(order().count() as u32, 2 * (ELEMENTS - 1));
    for (nth, sequence) in order().enumerate() {
        assert_eq!(
            transport.cancelled_offset(sequence),
            Some(0x100 + 0x40 * nth as u16),
            "sequence {sequence}"
        );
    }
    for (nth, sequence) in order().enumerate() {
        inject_reply(&mut model, sequence, nth as u16 + 1);
        let mut scratch = [0xaau8; 0x18];
        assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    }
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
    for queue in [Queue::High, Queue::Low] {
        leave_unanswered(&mut model, &mut transport, queue, ELEMENTS - 1);
    }
}

/// A head that is not 0 at set-up (nothing outstanding) is not a full queue.
#[test]
fn a_head_next_to_the_initial_tail_is_not_a_full_queue() {
    let (mut model, mut transport) = roomy_transport();
    model.registers.insert(LPQ_HEAD, ELEMENTS - 1);
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    assert_eq!(model.registers[&LPQ_HEAD], ELEMENTS - 2);
    transport.shut_down();
    assert_eq!(transport.elements, [Elements::default(); 2]);
}

/// The reader moves the message tail before it copies the reply, as the
/// original does, so a reply whose copy fails never comes again. The request
/// ends there: nothing stays cancelled for a reply that was already taken.
#[test]
fn a_reply_whose_copy_fails_still_frees_the_request() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.fail_reply_copy = true;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Err(NvStatus(0x40)));
    assert!(transport.last_execute_published());
    assert_eq!(model.registers[&MSGQ_TAIL], 2);
    assert_eq!(transport.pending, None);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    model.fail_reply_copy = false;
    assert_eq!(
        execute_taking(&mut model, &mut transport, before),
        NvStatus::OK
    );
    let free = transport.elements[Queue::Low as usize];
    assert_eq!((free.in_use, free.tail), (0, 2));
}

/// When giving the slot back fails too, the caller still gets the status of
/// the copy, which failed first.
#[test]
fn a_failed_reply_copy_is_reported_over_a_failed_retirement() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.fail_reply_copy = true;
    model.fail_head_after_copy = true;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Err(NvStatus(0x40)));
    assert!(model.reply_copy_failed);
    assert_eq!(command_free(&transport), before);
    assert_eq!(transport.elements[Queue::Low as usize].in_use, 0);
}

/// A provider failure inside the wait is an `Err` exit after the doorbell: the
/// PMU may still own the command, so the sequence is cancelled like a 0x65
/// wait (id reserved, command memory kept) and its late reply retires it.
#[test]
fn a_failed_wait_cancels_the_published_sequence() {
    let (model, mut transport) = ready();
    let before = command_free(&transport);
    let mut broken = Broken(model, false);
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut broken, &mut request),
        Err(NvStatus(0x999))
    );
    assert!(transport.last_execute_published());
    assert_eq!(transport.pending, None);
    assert!(!transport.has_failed());
    assert_eq!(transport.cancelled_offset(1), Some(0x100));
    assert!(command_free(&transport) < before);

    let mut model = broken.0;
    inject_reply(&mut model, 1, 1);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert!(scratch.iter().all(|byte| *byte == 0xaa));
    assert_eq!(transport.cancelled_offset(1), None);
    assert_eq!(command_free(&transport), before);
}

/// A message refusal inside the wait (here a reply for an unknown sequence)
/// is the same exit. The refused request stays cancelled, so its late reply
/// during the next RPC is retired instead of failing that RPC too.
#[test]
fn a_refused_message_during_the_wait_cancels_the_published_sequence() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.reply_sequence = Some(5);
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NOT_SUPPORTED)
    );
    assert_eq!(transport.pending, None);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));

    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4), (2, 3, 3, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    rpc[4] = 0xaa;
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.element(1)[0xb], 2);
    assert_ne!(rpc[4], 0xaa);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
}

/// The request's own reply was taken (memory released, slot retired) and a
/// later message of the same pass was refused: nothing is left to cancel.
#[test]
fn a_refusal_after_the_reply_cancels_nothing() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.trailing = 1;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NOT_SUPPORTED)
    );
    assert_eq!(transport.pending, None);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
}

/// Every exit of the post before the queue-head store, in order: the head
/// read, a head index outside the queue, the command element copy, the bus
/// flush, and a doorbell write the provider refused before the store.
const UNPUBLISHED_EXITS: [fn(&mut FailDoorbell); 5] = [
    |io| io.fail_head_read = true,
    |io| {
        io.inner.registers.insert(LPQ_HEAD, ELEMENTS);
    },
    |io| io.fail_surface_write = true,
    |io| io.fail_bus_flush = true,
    |io| io.fail_head_write = true,
];

/// Runs one HSHUB update through each unpublished exit and returns the model.
/// None of them may leave command memory reserved or a sequence cancelled.
fn fail_before_the_doorbell(model: Model, transport: &mut Transport) -> Model {
    let free = command_free(transport);
    let cancelled = transport.cancelled_mask;
    let mut io = FailDoorbell {
        inner: model,
        fail_head_read: false,
        fail_head_write: false,
        fail_surface_write: false,
        fail_bus_flush: false,
    };
    for (exit, arrange) in UNPUBLISHED_EXITS.iter().enumerate() {
        let head = io.inner.registers[&LPQ_HEAD];
        arrange(&mut io);
        let mut rpc = hshub_update();
        assert_eq!(
            transport.execute(&mut io, &mut rpc),
            Err(NvStatus(0x40)),
            "exit {exit}"
        );
        assert!(!transport.last_execute_published(), "exit {exit}");
        assert_eq!(transport.pending, None, "exit {exit}");
        assert_eq!(transport.cancelled_mask, cancelled, "exit {exit}");
        assert_eq!(command_free(transport), free, "exit {exit}");
        io.inner.registers.insert(LPQ_HEAD, head);
        io.fail_head_read = false;
        io.fail_head_write = false;
        io.fail_surface_write = false;
        io.fail_bus_flush = false;
    }
    io.inner
}

/// One request whose command memory is exactly `heap_bytes`, replied to on
/// the first pass.
fn execute_taking(model: &mut Model, transport: &mut Transport, heap_bytes: u32) -> NvStatus {
    let mut rpc = hshub_update();
    let scratch = heap_bytes as usize - rpc.len() - 0x17;
    let tail = model.registers[&MSGQ_TAIL];
    model.passes = 0;
    model.replies = vec![(1, tail, 1, 0, 0, 0, 4)];
    transport
        .execute_with_scratch(model, Queue::Low, &mut rpc, scratch)
        .unwrap()
}

/// A request that fails before the queue-head store was never visible to
/// the PMU and has no pending or cancelled record, so no reply can return
/// its command memory: the post gives it back. The next caller gets the
/// whole heap without a teardown.
#[test]
fn a_request_that_fails_before_the_doorbell_returns_its_command_memory() {
    let (model, mut transport) = ready();
    let before = command_free(&transport);
    assert_eq!(before, 0x200);
    let mut model = fail_before_the_doorbell(model, &mut transport);
    assert_eq!(command_free(&transport), before);
    assert_eq!(
        execute_taking(&mut model, &mut transport, before),
        NvStatus::OK
    );
    assert_eq!(command_free(&transport), before);
}

/// The same exits for a successor admitted after a timeout, which the
/// transport used to refuse before it allocated. The cancelled request keeps
/// its own reservation; the failed successors keep none, so the rest of the
/// heap stays usable and the late reply restores all of it.
#[test]
fn a_successor_that_fails_before_the_doorbell_returns_its_command_memory() {
    let (model, mut transport, before) = timed_out_transport();
    let held = command_free(&transport);
    assert_eq!((before, held), (0x200, 0x1c0));
    let mut model = fail_before_the_doorbell(model, &mut transport);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));
    assert_eq!(command_free(&transport), held);
    assert_eq!(
        execute_taking(&mut model, &mut transport, held),
        NvStatus::OK
    );
    assert_eq!(command_free(&transport), held);

    inject_reply(&mut model, 1, 2);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
}

/// After the queue-head store the PMU may own the command memory: a failure
/// from there on releases nothing, and a request for the whole heap waits for
/// the reply until its own timeout.
#[test]
fn a_failure_after_the_doorbell_keeps_the_command_memory() {
    let (model, mut transport) = ready();
    let before = command_free(&transport);
    let mut broken = Broken(model, false);
    let mut rpc = hshub_update();
    assert_eq!(
        transport.execute(&mut broken, &mut rpc),
        Err(NvStatus(0x999))
    );
    assert!(transport.last_execute_published());
    assert_eq!(command_free(&transport), before - 0x40);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));

    let mut model = broken.0;
    let mut whole = hshub_update();
    let scratch = before as usize - whole.len() - 0x17;
    model.checks = vec![0x65];
    assert_eq!(
        transport.execute_with_scratch(&mut model, Queue::Low, &mut whole, scratch),
        Ok(TIMEOUT)
    );
    assert!(!transport.last_execute_published());
    assert_eq!(command_free(&transport), before - 0x40);
}

#[test]
fn mark_failed_blocks_future_execute_without_consuming_command_memory() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    assert!(!transport.has_failed());
    transport.mark_failed();
    assert!(transport.has_failed());

    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Err(INVALID_STATE));
    assert!(!transport.last_execute_published());
    assert_eq!(command_free(&transport), before);
}

/// Wraps `Model` with event delivery and optional `pmu_irq_service` register
/// handling so tests can seed `self.message` with real events and verify both
/// direct `receive` and gated `service` paths.
struct EventModel {
    inner: Model,
    events: Vec<(Option<u32>, u8, u8)>,
    irqstat: u32,
    mailbox0: u32,
    irqsclr_writes: Vec<u32>,
    fail_msgq_head: bool,
    fail_irqsclr: bool,
    halted_calls: u32,
    halted_result: Result<(), NvStatus>,
    auto_pass_when_queued: bool,
}

impl EventModel {
    fn new(inner: Model) -> Self {
        Self {
            inner,
            events: Vec::new(),
            irqstat: pmu_irq_service::BIT_MESSAGE,
            mailbox0: 0,
            irqsclr_writes: Vec::new(),
            fail_msgq_head: false,
            fail_irqsclr: false,
            halted_calls: 0,
            halted_result: Err(NOT_SUPPORTED),
            auto_pass_when_queued: false,
        }
    }

    fn gated() -> (Self, Transport) {
        let (model, mut transport) = ready();
        transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
            pmu_irq_service::STATE_INIT_DONE,
        ));
        let mut io = Self::new(model);
        io.auto_pass_when_queued = true;
        (io, transport)
    }
}

impl Io for EventModel {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_msgq_head && offset == MSGQ_HEAD {
            return Err(INVALID_STATE);
        }
        match offset {
            pmu_irq_service::IRQSTAT => Ok(self.irqstat),
            pmu_irq_service::IRQMASK => Ok(0x387d),
            pmu_irq_service::IRQDEST => Ok(0x1_0072),
            pmu_irq_service::MAILBOX0 => Ok(self.mailbox0),
            _ => self.inner.read32(offset),
        }
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match offset {
            pmu_irq_service::IRQSCLR => {
                if self.fail_irqsclr {
                    return Err(INVALID_STATE);
                }
                self.irqsclr_writes.push(value);
                self.irqstat &= !value;
                Ok(())
            }
            pmu_irq_service::IRQSSET => {
                self.irqstat |= value;
                Ok(())
            }
            pmu_irq_service::MAILBOX0 => {
                self.mailbox0 = value;
                Ok(())
            }
            _ => self.inner.write32(offset, value),
        }
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.inner.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.inner.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.inner.bus_flush()
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.inner.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.inner.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        if self.auto_pass_when_queued
            && (self.fail_msgq_head
                || self.mailbox0 == pmu_irq_service::MAILBOX_MARKER
                || self.inner.registers[&MSGQ_HEAD] != self.inner.registers[&MSGQ_TAIL])
        {
            return Ok(true);
        }
        self.inner.interrupt_pass()
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.inner.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.inner.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.inner.falcon_lookup(falcon)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0x1010)
    }
    fn event(
        &mut self,
        handler: Option<&'static pmu_events::Handler>,
        message: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        self.events
            .push((handler.map(|h| h.function), message[5], message[6]));
        Ok(NvStatus::OK)
    }
    fn halted(&mut self) -> Result<(), NvStatus> {
        self.halted_calls += 1;
        self.halted_result
    }
}

fn enqueue_raw(model: &mut Model, raw: &[u8; MESSAGE_ELEMENT as usize]) {
    let head = model.registers[&MSGQ_HEAD];
    let at = (MSGQ_OFFSET + head * MESSAGE_ELEMENT) as usize;
    model.surface[at..at + MESSAGE_ELEMENT as usize].copy_from_slice(raw);
    model.registers.insert(MSGQ_HEAD, (head + 1) % ELEMENTS);
}

fn arm_active_lpq_pending(io: &mut EventModel, transport: &mut Transport, fw_status: u8) {
    let Allocation::Allocated { offset } = transport.memory.as_mut().unwrap().allocate(0x40) else {
        panic!("expected command memory allocation");
    };
    transport.elements[Queue::Low as usize].in_use |= Elements::bit(0);
    io.inner.registers.insert(LPQ_HEAD, 1);
    io.inner.surface[(LPQ_OFFSET + REQUEST_OFFSET + 4) as usize] = 0x00;
    io.inner.surface[(LPQ_OFFSET + REQUEST_OFFSET + 5) as usize] = fw_status;
    transport.pending = Some(Pending {
        slot: Slot {
            queue: Queue::Low,
            index: 0,
            heap_offset: offset as u16,
        },
        sequence: 1,
        bytes: 0x18,
        done: false,
        fixed_surface: None,
    });
}

/// Ready transport with LPQ seq 1 and HPQ seq 2 both timed out and cancelled.
fn two_cancelled_queues() -> (Model, Transport, u32) {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.registers.insert(HPQ_HEAD, 0);
    model.checks = vec![0x65];
    let mut req1 = hshub_update();
    assert_eq!(
        transport.execute_on(&mut model, Queue::Low, &mut req1),
        Ok(TIMEOUT)
    );
    model.checks = vec![0x65];
    let mut req2 = hshub_update();
    assert_eq!(
        transport.execute_on(&mut model, Queue::High, &mut req2),
        Ok(TIMEOUT)
    );
    assert!(transport.cancelled_offset(1).is_some());
    assert!(transport.cancelled_offset(2).is_some());
    (model, transport, before)
}

#[test]
fn truncated_reply_does_not_complete_active_or_retire_cancelled_from_stale_sequence() {
    // 1. Active pending command: stale +0x14 from a preceding 24-byte non-reply
    //    event must never complete an active request when the reply's copied or
    //    declared extent stops short of bytes +0x14..=0x15.
    for &(size, length) in &[
        (7u8, 3u16),
        (16, 12),
        (20, 16),
        (21, 17),
        (24, 1),
        (24, 2),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        let (model, mut transport) = ready();
        let before = command_free(&transport);
        let mut io = EventModel::new(model);
        arm_active_lpq_pending(&mut io, &mut transport, 0x00);

        let seed = message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0);
        let truncated = message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0);
        let tail_before = io.inner.registers[&MSGQ_TAIL];
        enqueue_raw(&mut io.inner, &seed);
        enqueue_raw(&mut io.inner, &truncated);

        let mut reply_buf = [0xaau8; 0x18];
        assert_eq!(
            transport.receive(&mut io, &mut reply_buf),
            Err(NOT_SUPPORTED),
            "active size={size} length={length}"
        );
        // Only the seeding event was dispatched; reply-class (0xf, 4) never
        // falls through to Io::event even when declared length < 7.
        assert_eq!(io.events, vec![(None, 0x0f, 5)]);
        // MSGQ_TAIL advanced past both the event and the malformed reply.
        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
        assert!(matches!(
            transport.pending,
            Some(Pending {
                sequence: 1,
                done: false,
                ..
            })
        ));
        assert!(reply_buf.iter().all(|&b| b == 0xaa));
        assert!(command_free(&transport) < before);

        // Subsequent valid 24-byte reply at the next slot completes cleanly.
        let valid = message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 3, 0);
        enqueue_raw(&mut io.inner, &valid);
        assert_eq!(transport.receive(&mut io, &mut reply_buf), Ok(()));
        assert!(matches!(
            transport.pending,
            Some(Pending {
                sequence: 1,
                done: true,
                ..
            })
        ));
        assert_eq!(command_free(&transport), before);
    }

    // 2. Two cancelled requests (LPQ seq 1 + HPQ seq 2): a truncated foreign
    //    reply carrying seq 2 after an event carrying stale byte[20] = 1 must
    //    retire NEITHER seq 1 nor seq 2; unrelated events and subsequent valid
    //    replies then retire both cleanly and restore all command memory.
    for &(size, length) in &[
        (7u8, 3u16),
        (16, 12),
        (20, 16),
        (21, 17),
        (24, 1),
        (24, 2),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        let (model, mut transport, before) = two_cancelled_queues();
        let free_after_two = command_free(&transport);

        let mut io = EventModel::new(model);
        let tail_before = io.inner.registers[&MSGQ_TAIL];
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
        );
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0),
        );
        let mut scratch = [0u8; 0x20];
        assert_eq!(
            transport.receive(&mut io, &mut scratch),
            Err(NOT_SUPPORTED),
            "cancelled size={size} length={length}"
        );
        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
        assert_eq!(io.events, vec![(None, 0x0f, 5)]);
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_some());
        assert_eq!(command_free(&transport), free_after_two);

        // Unrelated valid event + valid replies for seq 2 then seq 1 retire cleanly.
        enqueue_raw(
            &mut io.inner,
            &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 3, 0),
        );
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 2, 0, 4, 0),
        );
        assert_eq!(transport.receive(&mut io, &mut scratch), Ok(()));
        assert_eq!(io.events, vec![(None, 0x0f, 5), (Some(43072), 0x03, 0)]);
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_none());

        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 5, 0),
        );
        assert_eq!(transport.receive(&mut io, &mut scratch), Ok(()));
        assert_eq!(transport.cancelled_mask, 0);
        assert_eq!(command_free(&transport), before);
    }

    // 3. Acceptance boundary: size=22/length=18, size=24/length=18, size=24/length=20
    //    all positively cover [20..22] and retire ONLY seq 2, keeping seq 1.
    for &(size, length) in &[(22u8, 18u16), (24, 18), (24, 20)] {
        let (model, mut transport, _) = two_cancelled_queues();
        let mut io = EventModel::new(model);
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
        );
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0),
        );
        let mut scratch = [0u8; 0x20];
        assert_eq!(
            transport.receive(&mut io, &mut scratch),
            Ok(()),
            "accepted boundary size={size} length={length}"
        );
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_none());
    }
}

#[test]
fn active_reply_flags_matrix_requires_current_coverage_and_preserves_short_copy() {
    for (prev_flags, cur_flags) in [(2u8, 0u8), (0u8, 2u8)] {
        for size in [20u8, 21, 22, 24] {
            for length in [12u16, 16, 17, 18, 20] {
                let (model, mut transport) = ready();
                let before = command_free(&transport);
                let mut io = EventModel::new(model);
                // Firmware wrote status byte 1 (0x56) into the LPQ command element.
                arm_active_lpq_pending(&mut io, &mut transport, 0x01);

                let tail_before = io.inner.registers[&MSGQ_TAIL];
                enqueue_raw(
                    &mut io.inner,
                    &message_element(0x0f, 24, 20, 0x0f, 5, 1, prev_flags, 1, 0),
                );
                enqueue_raw(
                    &mut io.inner,
                    &message_element(0x0f, size, length, 0x0f, 4, 1, cur_flags, 2, 0),
                );

                let mut reply_buf = [0xaau8; 0x18];
                reply_buf[5] = 0xbb;
                let original = reply_buf;
                let res = transport.receive(&mut io, &mut reply_buf);
                let declared = usize::from(length) + 4;
                let taken = usize::from(size).max(4);
                if declared > taken || declared < 22 {
                    assert_eq!(
                        res,
                        Err(NOT_SUPPORTED),
                        "{prev_flags}->{cur_flags} {size}/{length}"
                    );
                    assert_eq!(reply_buf, original);
                    assert!(matches!(
                        transport.pending,
                        Some(Pending { done: false, .. })
                    ));
                    if declared > taken {
                        // The tail stays on the malformed reply.
                        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 1) % ELEMENTS);
                    } else {
                        // The tail advances without reading stale prev_flags.
                        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
                        assert!(command_free(&transport) < before);
                    }
                } else {
                    // Positive coverage of [20..22]: uses CURRENT cur_flags only.
                    assert_eq!(res, Ok(()), "{prev_flags}->{cur_flags} {size}/{length}");
                    assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
                    assert!(matches!(
                        transport.pending,
                        Some(Pending { done: true, .. })
                    ));
                    assert_eq!(command_free(&transport), before);
                    if cur_flags & 2 != 0 {
                        // Genuine flags&2 private 16-byte copy keeps caller bytes.
                        assert_eq!(reply_buf, original);
                    } else {
                        // Full copy overwrites caller buffer with firmware status byte 1.
                        assert_eq!(reply_buf[5], 0x01);
                        assert_eq!(firmware_status(reply_buf[5]), NvStatus(0x56));
                    }
                }
            }
        }
    }
}

#[test]
fn retained_reply_short_frames_refuse_without_irqsclr_and_controls_preserve_policy() {
    let gate = pmu_irq_service::Gate::running(pmu_irq_service::STATE_INIT_DONE);

    let service_after_reply = |second: &[u8; MESSAGE_ELEMENT as usize]| {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        arm_active_lpq_pending(&mut io, &mut transport, 0x00);

        let tail_before = io.inner.registers[&MSGQ_TAIL];
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 1, 0),
        );
        enqueue_raw(&mut io.inner, second);
        let mut reply_buf = [0u8; 0x18];
        let result = pmu_irq_service::service(&mut io, &mut transport, &gate, &mut reply_buf);
        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
        (io, result)
    };

    // 1. Gated service: valid seq 1 reply followed in the same pass by size
    //    4/0, 5/1, or 6/2 (b5=0x0f) keeps retained reply class (0x0f, 4) and
    //    must refuse with NOT_SUPPORTED after advancing MSGQ_TAIL, with ZERO
    //    synthetic events and ZERO IRQSCLR writes.
    for &(size, length, b5) in &[(4u8, 0u16, 0x03u8), (5, 1, 0x03), (6, 2, 0x0f)] {
        let (io, result) =
            service_after_reply(&message_element(0x03, size, length, b5, 0, 0, 0, 2, 0));
        assert_eq!(
            result,
            Err(NOT_SUPPORTED),
            "gated post-reply size={size}/{length}"
        );
        assert!(io.events.is_empty());
        assert!(io.irqsclr_writes.is_empty());
    }

    // 2. Gated service controls: valid seq 1 reply followed by a real non-reply
    //    event (7/3 b5=0x0f b6=0, 24/20 b5=0x0f b6=0, or 6/2 b5=3) overwrites
    //    the retained class, dispatches as event, and writes IRQSCLR = BIT_MESSAGE.
    for &(size, length, b5, b6) in &[(7u8, 3u16, 0x0fu8, 0u8), (24, 20, 0x0f, 0), (6, 2, 0x03, 0)] {
        let (io, result) =
            service_after_reply(&message_element(0x03, size, length, b5, b6, 0, 0, 2, 0));
        assert!(result.is_ok(), "gated control size={size}/{length}");
        assert_eq!(io.events.len(), 1);
        assert_eq!(io.irqsclr_writes, vec![pmu_irq_service::BIT_MESSAGE]);
    }

    // 3. Re-cancelled seq 1 after a prior real reply: size 4/0, 5/1, 6/2 (b5=0x0f)
    //    never retires seq 1 and emits no synthetic event.
    for &(size, length, b5) in &[(4u8, 0u16, 0x03u8), (5, 1, 0x03), (6, 2, 0x0f)] {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        let mut rpc = hshub_update();
        io.inner.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        assert_eq!(transport.execute(&mut io, &mut rpc), Ok(NvStatus::OK));

        transport.last_sequence = 0;
        io.inner.replies.clear();
        io.inner.checks = vec![0x65];
        let mut rpc2 = hshub_update();
        assert_eq!(transport.execute(&mut io, &mut rpc2), Ok(TIMEOUT));
        assert!(transport.cancelled_offset(1).is_some());

        enqueue_raw(
            &mut io.inner,
            &message_element(0x03, size, length, b5, 0, 0, 0, 2, 0),
        );
        let mut scratch = [0u8; 0x20];
        assert_eq!(
            transport.receive(&mut io, &mut scratch),
            Err(NOT_SUPPORTED),
            "post-reply short size={size}/{length}"
        );
        assert!(io.events.is_empty());
        assert!(transport.cancelled_offset(1).is_some());
    }

    // 4. Header-only (size=4, length=0) after a non-reply event stays accepted
    //    as an event and writes IRQSCLR.
    let (model, mut transport) = ready();
    let mut io = EventModel::new(model);
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 1, 0),
    );
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 4, 0, 0x0f, 4, 0, 0, 2, 0),
    );
    let mut scratch = [0u8; 0x18];
    assert!(pmu_irq_service::service(&mut io, &mut transport, &gate, &mut scratch).is_ok());
    assert_eq!(io.events.len(), 2);
    assert_eq!(io.irqsclr_writes, vec![pmu_irq_service::BIT_MESSAGE]);

    // 5. Valid 24-byte reply with irregular checksum and message number still
    //    increments `irregular_messages` and retires cleanly (policy unchanged).
    let (mut model, mut transport, before) = timed_out_transport();
    let irregular = message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 99, 1);
    enqueue_raw(&mut model, &irregular);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert_eq!(transport.irregular_messages, 1);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    // 6. Valid short-length event (size=24, length=1, b5=3, b6=0) still
    //    dispatches to its event handler cleanly.
    let (model, mut transport) = ready();
    let mut io = EventModel::new(model);
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 24, 1, 0x03, 0, 0, 0, 1, 0),
    );
    let mut scratch = [0u8; 0x18];
    assert_eq!(transport.receive(&mut io, &mut scratch), Ok(()));
    assert_eq!(io.events, vec![(Some(43072), 0x03, 0)]);
}

fn volt_rail_status_rpc() -> [u8; crate::gpu::pmu_volt::RPC_SIZE_BOARDOBJGRP_CMD] {
    crate::gpu::pmu_volt::build_volt_boardobjgrp_get_status_rpc(
        crate::gpu::pmu_volt::CLASS_VOLT_RAIL,
    )
}

/// Fixed-surface ownership attaches strictly at `cancel_published`: answered
/// firmware errors (including 4/0x13 mapped to 0x65), pre-publication failures
/// (queue/heap full, doorbell/flush/copy errors), and post-reply errors
/// (reply copy, ack, mixed HALT callback, trailing refusal) never hold it.
#[test]
fn fixed_surface_attaches_only_on_actual_cancellation() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;

    // 1) Normal OK and answered firmware statuses (1 -> 0x56, 4/0x13 -> 0x65).
    for (fw_status, expected) in [
        (0u8, NvStatus::OK),
        (1, NOT_SUPPORTED),
        (4, TIMEOUT),
        (0x13, TIMEOUT),
    ] {
        let (mut model, mut transport) = ready();
        model.replies = vec![(1, 1, 1, 0, fw_status, 0, 4)];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(expected),
            "fw_status={fw_status:#x}"
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
    }

    // 2) Pre-publication failures (all 5 unpublished exits + full LPQ + full heap).
    for (exit, arrange) in UNPUBLISHED_EXITS.iter().enumerate() {
        let (model, mut transport) = ready();
        let mut io = FailDoorbell {
            inner: model,
            fail_head_read: false,
            fail_head_write: false,
            fail_surface_write: false,
            fail_bus_flush: false,
        };
        arrange(&mut io);
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut io,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(INVALID_STATE),
            "unpublished exit {exit}"
        );
        assert!(!transport.last_execute_published(), "exit {exit}");
        assert!(!transport.is_fixed_surface_held(surface), "exit {exit}");
    }

    // Full LPQ (QUEUE_CHECK_LINE -> Ok(TIMEOUT), !published) and full heap (MEMORY_CHECK_LINE).
    {
        let (mut model, mut transport) = roomy_transport();
        leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
        model.checks = vec![0x65];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(!transport.last_execute_published());
        assert!(!transport.is_fixed_surface_held(surface));
    }
    {
        let (mut model, mut transport) = ready();
        let before = command_free(&transport);
        leave_unanswered(&mut model, &mut transport, Queue::Low, before / 0x40);
        model.checks = vec![0x65];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(!transport.last_execute_published());
        assert!(!transport.is_fixed_surface_held(surface));
    }

    // 3) Post-reply errors: reply copy fail, trailing refusal, IRQSCLR fail, mixed HALT.
    {
        let (mut model, mut transport) = ready();
        model.fail_reply_copy = true;
        model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(INVALID_STATE)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
    }
    {
        let (mut model, mut transport) = ready();
        model.trailing = 1;
        model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(NOT_SUPPORTED)
        );
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
    }
    for mixed_halt in [false, true] {
        let (mut gated, mut transport) = EventModel::gated();
        gated.inner.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        if mixed_halt {
            gated.irqstat = pmu_irq_service::BIT_MESSAGE | pmu_irq_service::BIT_HALT;
        } else {
            gated.fail_irqsclr = true;
        }
        let mut rpc = volt_rail_status_rpc();
        let expected = if mixed_halt {
            Err(NOT_SUPPORTED)
        } else {
            Err(INVALID_STATE)
        };
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut gated,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            expected
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
        assert!(!transport.has_failed());
    }

    // 4) Actual cancellations: reply timeout, pre-reply provider Err, unknown-seq refusal.
    {
        let (mut model, mut transport) = ready();
        model.checks = vec![0x65];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 2);
        assert_eq!(transport.volt_rail_status_owner, Some(1));
        assert!(transport.is_fixed_surface_held(surface));
    }
    {
        let (model, mut transport) = ready();
        let mut broken = Broken(model, false);
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut broken,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(NvStatus(0x999))
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.volt_rail_status_owner, Some(1));
        assert!(transport.is_fixed_surface_held(surface));
    }
    {
        let (mut gated, mut transport) = EventModel::gated();
        gated.fail_msgq_head = true;
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut gated,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(INVALID_STATE)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.volt_rail_status_owner, Some(1));
        assert!(transport.is_fixed_surface_held(surface));
    }
}

/// `try_acquire_fixed_surface` performs zero I/O when free, blocks with
/// `STATE_IN_USE` while held with no reply or marker, preserves ownership on
/// pre-retire service failure, retires via one bounded pass when a late reply
/// is queued, and defense-in-depth refuses direct re-execution while held.
#[test]
fn fixed_surface_acquire_and_bounded_service_behavior() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;

    // Unready transport -> Ok(NOT_READY), zero IO.
    let mut unready_model = Model::new(0);
    let mut unready = Transport::default();
    assert_eq!(
        unready.try_acquire_fixed_surface(&mut unready_model, surface),
        Ok(NOT_READY)
    );
    assert!(unready_model.trace.is_empty());

    // Ready & free -> Ok(OK), zero IO.
    let (mut gated, mut transport) = EventModel::gated();
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(NvStatus::OK)
    );
    assert!(gated.inner.trace.is_empty());

    // Time out a fixed-surface command on seq 1.
    let before = command_free(&transport);
    gated.inner.checks = vec![0x65];
    let mut rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.volt_rail_status_owner, Some(1));

    // Direct re-execution while held refuses without allocating or publishing.
    let head = gated.inner.registers[&LPQ_HEAD];
    let held_free = command_free(&transport);
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(STATE_IN_USE)
    );
    assert!(!transport.last_execute_published());
    assert_eq!(gated.inner.registers[&LPQ_HEAD], head);
    assert_eq!(command_free(&transport), held_free);
    assert_eq!(transport.volt_rail_status_owner, Some(1));

    // Bounded acquire with no pending IRQ: exactly one interrupt_pass, still held.
    let passes = gated.inner.passes;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(STATE_IN_USE)
    );
    assert_eq!(gated.inner.passes, passes + 1);
    assert!(transport.is_fixed_surface_held(surface));

    // Bounded acquire seeing MAILBOX_MARKER: clears marker, owner stays held.
    gated.mailbox0 = pmu_irq_service::MAILBOX_MARKER;
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(STATE_IN_USE)
    );
    assert_eq!(gated.mailbox0, 0);
    assert!(transport.is_fixed_surface_held(surface));

    // Bounded acquire seeing pre-retire service failure: returns Err, owner stays held.
    inject_reply(&mut gated.inner, 1, 1);
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    gated.fail_msgq_head = true;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Err(INVALID_STATE)
    );
    assert!(transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), held_free);

    // Clear the injected BAR0 fault: one bounded pass retires seq 1 and frees the surface.
    gated.fail_msgq_head = false;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    // Mixed BIT_MESSAGE | BIT_HALT on late reply: retires owner (consumed from MSGQ),
    // returns Err(NOT_SUPPORTED) so this call does not stage, and keeps !has_failed.
    gated.inner.checks = vec![0x65];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.volt_rail_status_owner, Some(2));
    inject_reply(&mut gated.inner, 2, 2);
    gated.irqstat = pmu_irq_service::BIT_MESSAGE | pmu_irq_service::BIT_HALT;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Err(NOT_SUPPORTED)
    );
    assert_eq!(gated.halted_calls, 1);
    assert!(!transport.has_failed());
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), before);

    // Failed transport refuses acquire immediately with Err(INVALID_STATE).
    transport.mark_failed();
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Err(INVALID_STATE)
    );
}

/// Disjoint RPCs keep running while the fixed surface is held; a disjoint wait
/// retiring the owner releases it; wrapping all 64 sequence IDs and cancelling
/// an unrelated RPC on the old sequence ID never aliases ownership; and
/// retiring a foreign cancelled sequence never clears a newer fixed-surface owner.
#[test]
fn fixed_surface_survives_disjoint_rpcs_and_64_sequence_wrap() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);

    // 1) Fixed-surface command times out on seq 1.
    model.checks = vec![0x65];
    let mut status_rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut model,
            Queue::Low,
            &mut status_rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.volt_rail_status_owner, Some(1));

    // 2) Disjoint inline RPC runs and succeeds on seq 2 while seq 1 holds fixed surface.
    model.passes = 0;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut inline_rpc = hshub_update();
    assert_eq!(
        transport.execute(&mut model, &mut inline_rpc),
        Ok(NvStatus::OK)
    );
    assert_eq!(transport.volt_rail_status_owner, Some(1));

    // 3) Next disjoint RPC's wait receives late reply for seq 1, clearing ownership.
    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4), (2, 3, 3, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute(&mut model, &mut inline_rpc),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    // 4) Run 61 more healthy inline RPCs (seqs 4..=63, 0 -> wraps next seq to 1).
    let mut msg_num = 4u16;
    for expected_seq in (4..SEQUENCES).chain([0]) {
        let tail = model.registers[&MSGQ_TAIL];
        model.passes = 0;
        model.replies = vec![(1, tail, msg_num, 0, 0, 0, 4)];
        msg_num += 1;
        assert_eq!(
            transport.execute(&mut model, &mut inline_rpc),
            Ok(NvStatus::OK)
        );
        let posted_idx = (model.registers[&LPQ_HEAD] + ELEMENTS - 1) % ELEMENTS;
        assert_eq!(model.element(posted_idx)[0xb], expected_seq);
    }

    // 5) Unrelated inline RPC times out on wrapped seq 1 (same seq/slot/heap as old owner!).
    model.passes = 0;
    model.replies.clear();
    model.checks = vec![0x65];
    assert_eq!(transport.execute(&mut model, &mut inline_rpc), Ok(TIMEOUT));
    assert_eq!(transport.cancelled_mask, 2);
    assert!(!transport.is_fixed_surface_held(surface));

    // 6) Fixed-surface acquire succeeds with zero IO and publishes on seq 2, then times out.
    model.trace.clear();
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut model, surface),
        Ok(NvStatus::OK)
    );
    assert!(model.trace.is_empty());
    model.checks = vec![0x65];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut model,
            Queue::Low,
            &mut status_rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.cancelled_mask, 0b110);
    assert_eq!(transport.volt_rail_status_owner, Some(2));

    // 7) Retiring foreign cancelled seq 1 must NOT clear fixed-surface owner seq 2.
    inject_reply(&mut model, 1, msg_num);
    msg_num += 1;
    let tail_before = model.registers[&MSGQ_TAIL];
    model.passes = 0;
    model.replies = vec![];
    // Deliver through receive (same take_cancelled path) and verify owner stays seq 2.
    let mut scratch_buf = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch_buf), Ok(()));
    assert_eq!(model.registers[&MSGQ_TAIL], (tail_before + 1) % ELEMENTS);
    assert_eq!(transport.cancelled_mask, 0b100);
    assert_eq!(transport.volt_rail_status_owner, Some(2));
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut model, surface),
        Ok(STATE_IN_USE)
    );

    // 8) Retiring seq 2 frees fixed-surface ownership.
    inject_reply(&mut model, 2, msg_num);
    assert_eq!(transport.receive(&mut model, &mut scratch_buf), Ok(()));
    assert_eq!(transport.cancelled_mask, 0);
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), before);
}

/// `shut_down` clears fixed-surface ownership so a fresh session reusing the
/// `Transport` via `receive_init` is never wedged by a pre-reset cancellation.
#[test]
fn fixed_surface_owner_clears_on_shut_down_and_reinit() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;
    let (mut model, mut transport) = ready();
    model.checks = vec![0x65];
    let mut rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut model,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert!(transport.is_fixed_surface_held(surface));

    transport.shut_down();
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut model, surface),
        Ok(NOT_READY)
    );

    let mut fresh = Model::new(0);
    fresh.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut fresh), Ok(NvStatus::OK));
    fresh.registers.insert(MSGQ_HEAD, 1);
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut fresh, surface),
        Ok(NvStatus::OK)
    );
    fresh.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut fresh,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
}

/// Truncated replies (copied size or declared length below 22 bytes) after an
/// event carrying the owner's sequence at +0x14 must never release
/// `FixedSurface::VoltRailStatus` ownership, neither for an active wait nor
/// when two requests (LPQ VOLT_RAIL status + HPQ inline) are cancelled.
#[test]
fn truncated_reply_preserves_fixed_surface_ownership_until_valid_retirement() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;

    // 1) Cancelled two-request discrimination through gated IRQ service:
    //    LPQ VOLT_RAIL_GET_STATUS seq 1 + HPQ inline seq 2.
    for &(size, length) in &[
        (16u8, 12u16),
        (20, 16),
        (21, 17),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        let (mut gated, mut transport) = EventModel::gated();
        gated.inner.registers.insert(HPQ_HEAD, 0);
        let before = command_free(&transport);

        gated.inner.checks = vec![0x65];
        let mut status_rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut gated,
                Queue::Low,
                &mut status_rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(transport.is_fixed_surface_held(surface));

        gated.inner.checks = vec![0x65];
        let mut hpq_rpc = hshub_update();
        assert_eq!(
            transport.execute_on(&mut gated, Queue::High, &mut hpq_rpc),
            Ok(TIMEOUT)
        );
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_some());

        // Seed self.message[20] = 1 with a 24-byte non-reply event, then
        // deliver a truncated reply for seq 2.
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
        );
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            transport.try_acquire_fixed_surface(&mut gated, surface),
            Err(NOT_SUPPORTED),
            "size={size} length={length}"
        );
        assert!(transport.is_fixed_surface_held(surface));
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_some());

        // Valid 24-byte reply for foreign seq 2 retires only seq 2; owner 1
        // stays held.
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 2, 0, 3, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            transport.try_acquire_fixed_surface(&mut gated, surface),
            Ok(STATE_IN_USE)
        );
        assert!(transport.is_fixed_surface_held(surface));
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_none());

        // Genuine 24-byte late reply for seq 1 retires owner 1 and releases the
        // fixed surface.
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 4, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            transport.try_acquire_fixed_surface(&mut gated, surface),
            Ok(NvStatus::OK)
        );
        assert!(!transport.is_fixed_surface_held(surface));
        assert_eq!(transport.cancelled_mask, 0);
        assert_eq!(command_free(&transport), before);
    }

    // 2) Active VOLT_RAIL_GET_STATUS wait receiving an event with [20]=1
    //    followed by a truncated reply: wait fails with NOT_SUPPORTED,
    //    `cancel_published` retains VoltRailStatus ownership on seq 1, and only
    //    the subsequent valid 24-byte reply releases it.
    let (mut gated, mut transport) = EventModel::gated();
    let before = command_free(&transport);
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
    );
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 20, 16, 0x0f, 4, 2, 0, 2, 0),
    );
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    let mut rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Err(NOT_SUPPORTED)
    );
    assert!(transport.last_execute_published());
    assert!(transport.is_fixed_surface_held(surface));
    assert!(transport.cancelled_offset(1).is_some());

    // Without a valid reply, reacquire stays STATE_IN_USE.
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(STATE_IN_USE)
    );
    // Genuine 24-byte reply for seq 1 clears ownership and restores heap.
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 3, 0),
    );
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), before);
}

#[test]
fn bootstrap_only_accepts_exact_staged_requests() {
    fn staged(mut request: impl AsMut<[u8]>) -> bool {
        let bytes = request.as_mut();
        bytes[4] = STATUS_PRESET;
        is_bootstrap_command(bytes)
    }

    assert!(staged(region_request(1, 0)));
    assert!(staged(crate::gpu::pmu_unload::detach_request()));
    assert!(!staged(region_request(2, 0)));
    assert!(!staged(region_request(1, 1)));
    assert!(!is_bootstrap_command(&[]));
    assert!(!staged(region_request(1, 0)[..0x14].to_vec()));
    for id in [FALCON_SEC2, FALCON_FECS, FALCON_GPCCS, FALCON_NVDEC] {
        assert!(staged(bootstrap_request(id, true)));
        assert!(!staged(bootstrap_request(id, false)));
    }
    assert!(!staged(bootstrap_request(FALCON_PMU, true)));
    for (unit, function) in [(0x0e, 2), (0x0e, 5), (0x0d, 0x0b)] {
        let mut request = region_request(1, 0);
        request[1] = unit;
        request[2] = function;
        assert!(!staged(request));
    }
}
