# How rounding affects GV100 fabric clocks

At GPC divider (NDIV) 179, scaling by 95% gives XBAR **170** if you
multiply the divider directly. Scaling in whole MHz gives **169**.
The 1342.5 MHz master truncates to 1342 MHz. Its 95% target rounds down to
1274 MHz, just short of the 1275 MHz needed for 170.

## Conversion order

[D] In 580.178.04, `_nv012735rm` floors the percentage in whole MHz
before follower quantization. On the 1× floor path (`_nv012721rm`,
`_nv014137rm`), the 405 MHz reference, mdiv 27 and stepDiv 1 give
levels `floor(7.5 × NDIV)` MHz. Select the highest level at or below
the target, with a minimum active index of one. This comparison assumes
no further offsets or binding caps.

## Earlier results

[E] Fabric triples below use XBAR, NVD, SYS order and the
[95%, 90%, 93% ROM ratios](https://github.com/nvdriver/nvdriver/pull/1316#issuecomment-7695124363).

| Evidence | What the calculation explains |
| --- | --- |
| [#1316 mock rail at 998 mV](https://github.com/tbbuck/nvdriver/blob/c205f63d1076b31e93b2657bf5a82262cb421a58/src/nvidia/src/gpu/gv100_p0_boost.rs#L5311-L5333) | The rail limits GPC 180 to 179. Only XBAR changes, from 170 to 169. |
| [#1307 Quadro report](https://github.com/tbbuck/nvdriver/blob/847c2679267d0529501bcc92c9eceefb725d2459/reports/quadro-gv100-silicon-parity-and-benchmarks.md#L44) | Both methods give `171/162/167` at 1350 MHz and 1 V. |
| [#534 December 4 capture](https://github.com/Xeon-V/nvdriver/blob/07579bbd1eb07f341f72a8cb91d17e64192c7bdd/src/nvidia/kernel/pmu_bringup.rs#L5566-L5589) | MHz scaling reproduces `150/142/147` at GPC 158. Direct scaling cannot match it at GPC 1–204. The recorded GPC was 165, so neither reproduces all four clocks. |

[O] [#689](https://github.com/nvdriver/nvdriver/pull/689) reported GPC 167
with `159/151/155` on 580.196.07. [E] All integer inputs from 1252 to
1259 MHz map to 167. Only 1258 gives that triple under these assumptions.
The capture lacks the input before scaling. We cannot infer that stock
used 1258 MHz or attribute a hardware fault to rounding.

## Reproduce with Python 3

[E] Across 20,400 divider/percentage pairs (1–204 × 1–100%), direct scaling gives 473
zeros, 343 other results too low and 206 too high relative to the
MHz calculation in [#2106](https://github.com/nvdriver/nvdriver/pull/2106).

```python
from bisect import bisect_right

levels = [15 * n // 2 for n in range(205)]

def follower(mhz, pct):
    return max(1, bisect_right(levels, mhz * pct // 100) - 1)

pairs = [(g * p // 100, follower(levels[g], p))
         for g in range(1, 205) for p in range(1, 101)]
assert (sum(a == 0 for a, b in pairs), sum(0 < a < b for a, b in pairs),
        sum(a > b for a, b in pairs)) == (473, 343, 206)

for mhz in range(levels[167], levels[168]):
    print(mhz, [follower(mhz, p) for p in (95, 90, 93)])
```
