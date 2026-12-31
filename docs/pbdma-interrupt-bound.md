# PBDMA interrupt accesses and `0x100e60` on chips with fewer units (580.178.04)

Scope: which PBDMA interrupt registers stock 580.178.04 addresses, and what the pre-GSP legacy
runtime's pending-interrupt clear (`LiveEngine::clear_pfifo_pbdma_intrs`) and the GV100 CE recovery
(`gv100_ce_scrub::clear_pfifo_pbdma_mmu_intrs`) do on a chip with fewer PBDMAs and no `0x100e60`.

Evidence categories: `[D]` static REA of `nv-kernel.o_binary` 580.178.04 (SHA-256
`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`; addresses are those of the Ghidra
import of that object), `[E]` Unicorn emulation of the same instructions, `[O]` archived mmiotrace
captures of a GTX 750 Ti (GM107, PCI 10de:1380) and of a Tesla P40 (GP102, PCI 10de:1b38), `[A]`
analysis.

## `[D]` stock addresses no PBDMA at or above the PBDMA count

| Function | Address | Behaviour |
|---|---|---|
| `_nv028346rm(gpu, _, index, value)` | `0x066b79d0` | `kfifo = _nv030608rm()`; `count = kfifo->[+0x288](gpu, kfifo)`; `cmp r12d, eax; jnc` (`0x066b79f9`). Below the count: write `value` to `0x40108 + (index << 13)` (`lea ecx, [r12 + 0x40108]`, `0x066b7a0d`). Otherwise: `_nv047869rm(0xe48c8c4, 0xc7b1100, index, count)` and no register access. |
| `_nv027909rm(gpu, _, index, *en, *intr)` | `0x066b7730` | Same compare. Below the count: read `0x4010c + (index << 13)` into `*en` and `0x40108 + (index << 13)` into `*intr`. Otherwise: log `0xbfe1100`, both outputs 0, no register access. |
| KernelFifo binder `_nv005912rm` | `0x06d3fc70` | Stores KernelFifo+`0x288`: `_nv040334rm` (`0x0668b5f0`) on GM107 and GM108; on other chips `_nv040335rm` (`0x0668b860`) or `_nv040333rm` (`0x0668f4b0`), chosen by a chip bit test (`cmovz` at `0x06d40cd6`). |
| `_nv040334rm` | `0x0668b5f0` | Returns the constant 2 (bound for GM107, GM108). |
| `_nv040335rm` | `0x0668b860` | Returns KernelFifo+`0x2f0` when KernelFifo+`0x348` (the engine list) is set. Before that: reads `0x2004` and returns bits 7:0 when GPU+`0x915` is set and GPU+`0x918` clear, else 0. |
| `_nv040333rm` | `0x0668f4b0` | Returns KernelFifo+`0x2f0` (traps when the engine list is not set). |
| `_nv027760rm` (entry `0x066b4b80`) | store at `0x066b5294` | Stores the `+0x288` result into KernelFifo+`0x2f0` while building the engine list. |

So both accessors are bounded by the chip's PBDMA count; an index at or above it is logged, not
accessed.

## `[D]` the count is `0x2004` bits 7:0

- nvgpu `hw_fifo_gv100.h`, `hw_fifo_gv11b.h`, `hw_fifo_tu104.h`: `fifo_cfg0_r` is `0x2004`,
  `fifo_cfg0_num_pbdma_v = ((r) >> 0) & 0xff`.
- `KernelFifo+0x288` binding, executed for every chip tag
  (`vbios-lab stock_hal object=KernelFifo slot=0x288`): GM107, GM108 → `_nv040334rm` (constant 2);
  GM200, GM204, GM206, GP100..GP108, GV100 → `_nv040335rm` (`0x2004` bits 7:0, else the cached
  `+0x2f0`).

## `[E]` Unicorn vectors

`tools/generate_native_fifo_init_oracle.py` runs `_nv028346rm` and `_nv027909rm` with KernelFifo+`0x288`
answering a count of 0, 1, 2, 3 or 14 and indexes 0, 1, 2, 3, 13, 14, 15 (70 cases,
`PBDMA_ACCESS_CASES` in `src/nvidia/src/fifo/init_vectors.rs`). Every case with `index < count`
accesses the register; every other case accesses nothing and leaves the read outputs 0.

## `[O]` captures

- GTX 750 Ti, stock 580.178.04 (`stock-clock.HCQg1REx`): no access to `0x2004` and none to
  `0x100e60`; `0x40108`/`0x4010c`/`0x40148`/`0x4014c` and the same four at `+0x2000` are written
  once each by FIFO init, i.e. PBDMAs 0 and 1 only. This agrees with the constant 2.
- Tesla P40, stock 580.178.04: `0x2004` reads `0x4`, and the PBDMA interrupt registers of units
  0-3 are initialized. Count 4 = bits 7:0.
- GTX 750 Ti, nvidia_rs (6 December build, `nvdriver-clock.Kkrapyyc`): `clear_pfifo_pbdma_intrs`
  ran 87 times. PBDMAs 2-13 read `0xbad00100` at `0x40108`/`0x40148 + n * 0x2000` and the word was
  written back, and `0x100e60` read `0xbadf1100` and was written `0x80000000`.

## `[A]` consequences in nvdriver

1. The walk (`fifo::init::clear_pending_pbdma_interrupts`) has the bound of stock's `+0x288`: the
   constant 2 on GM107 and GM108, without a read of `0x2004`, and `0x2004` bits 7:0 on other chips. It is shared by the legacy clear and the GV100 CE scrub
   clear. A stock 580 load on a V100 reads a count of 14 [O], so the GV100 walk is the previous 14-unit loop. On GM107 the walk visits
   the two units the captures show.
2. A count word that is a PRI error is not a count: its low byte is part of the error code. The
   walk visits no PBDMA then (for `0xbadf1100` stock's `& 0xff` is 0 too); a count of 0 also names
   no PBDMA, as stock's bound then accesses none. A count above 16 is capped, the limit
   `mmu::engine_discovery` refuses above.
3. `0xbadf1100` has bit 31 set. `LiveEngine::deactivate` tested `fstat != u32::MAX && fstat & 0x8000_0000 != 0`,
   so on GM107 the PRI-error word counted as a latched HUB MMU fault and started the CE reset
   recovery (PMC CE bits off and on) whenever teardown ran. On Maxwell a PRI-fault word at
   `0x100e60` is now no status for all four readers in `rmapi_engine.rs`; Pascal and Volta keep
   the word as read.

## Not established

- The value `0x2004` returns on GM107: no capture reads it (stock binds the constant instead), and
  no GM107 trace accesses the register. The walk does not read it there.
- Whether the deactivate CE recovery ever ran on silicon because of the PRI-error word: the
  captures end before teardown. The trigger condition is static.
- Silicon effect of the removed writes. Physical qualification is outstanding.
