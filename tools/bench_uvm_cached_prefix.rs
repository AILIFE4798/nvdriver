//! CPU-only mock of the live 2 MiB contiguity check, using real ledger logic.
//! std::Mutex is not the Linux kernel mutex; cold DMA mapping is not timed.
#[path = "../src/nvidia/src/rmapi/alloc_registry.rs"]
#[allow(dead_code)]
mod registry;
use registry::{check_cached_dma_contiguity, UvmCpuDmaLedger, UvmCpuDmaRecord, UvmCpuDmaSlot};
use std::{cell::Cell, hint::black_box, sync::Mutex, time::Instant};
const BASE: u64 = 0x200000;
fn cpu(i: usize) -> usize {
    (i + 1) * 4096
}
fn dma(i: usize) -> u64 {
    BASE + i as u64 * 4096
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let mode = &args[1];
    let candidate = args[2] == "candidate";
    let mut ledger = UvmCpuDmaLedger::new();
    let mut slots = Vec::new();
    for i in 0..512 {
        if (mode == "cold_first" && i == 1)
            || (mode == "cold_late" && i == 480)
            || (mode == "all_cold" && i != 0)
            || (mode == "cold_pair" && (i == 1 || i == 2))
            || (mode == "cold_sparse" && i % 17 == 1)
        {
            continue;
        }
        let address = if (mode == "bad_first" && i == 1) || (mode == "bad_late" && i == 480) {
            dma(i) + 4096
        } else {
            dma(i)
        };
        slots.push(UvmCpuDmaSlot::new_pending(UvmCpuDmaRecord {
            cpu_ptr: cpu(i),
            page: i + 1,
            gpu_id: 1,
            dev: 1,
            dma: address,
        }));
        let idx = slots.len() - 1;
        assert!(ledger.link_appended(&mut slots, idx));
    }
    let lock = Mutex::new((ledger, slots));
    let acquisitions = Cell::new(0usize);
    let operation = || {
        let translate = |i| {
            if mode == "null_first" && i == 1 {
                return None;
            }
            acquisitions.set(acquisitions.get() + 1);
            let guard = lock.lock().unwrap();
            // Mock cold path: a missing mapping returns an expected address.
            // Actual dma_map_page cost is deliberately not simulated.
            Some(guard.0.find(&guard.1, cpu(i), 1).unwrap_or_else(|| dma(i)))
        };
        if candidate {
            check_cached_dma_contiguity(
                BASE,
                512,
                true,
                |start, expected, count| {
                    if mode == "null_first" && start == 1 {
                        return None;
                    }
                    acquisitions.set(acquisitions.get() + 1);
                    let guard = lock.lock().unwrap();
                    guard
                        .0
                        .cached_contiguous_prefix(&guard.1, 1, expected, count, |i| {
                            if mode == "null_first" && start + i == 1 {
                                0
                            } else {
                                cpu(start + i)
                            }
                        })
                        .ok()
                },
                translate,
            )
        } else {
            (1..512).all(|i| translate(i) == Some(dma(i)))
        }
    };
    let result = operation();
    let locks = acquisitions.get();
    assert_eq!(
        result,
        !matches!(mode.as_str(), "bad_first" | "bad_late" | "null_first")
    );
    // Calibrate each process to at least 20 ms per measured batch, not a few ns.
    let mut n = 64usize;
    loop {
        let t = Instant::now();
        for _ in 0..n {
            black_box(operation());
        }
        if t.elapsed().as_millis() >= 20 {
            break;
        }
        n *= 2;
    }
    let mut times = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        for _ in 0..n {
            black_box(operation());
        }
        times.push(t.elapsed().as_secs_f64() * 1e9 / n as f64);
    }
    println!("{{\"result\":{result},\"locks\":{locks},\"iterations\":{n},\"ns\":{times:?}}}");
}
