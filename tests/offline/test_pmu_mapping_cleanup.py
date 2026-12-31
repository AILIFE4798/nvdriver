"""Exercise the kernel PMU cleanup bodies with scripted mapping ownership."""

from pathlib import Path
import unittest

if __package__:
    from ._pmu_bringup_harness import BRINGUP_RS, compile_and_run
else:
    from _pmu_bringup_harness import BRINGUP_RS, compile_and_run


class PmuMappingCleanupTests(unittest.TestCase):
    def test_mapping_cleanup_waits_for_confirmed_stop(self):
        source = BRINGUP_RS.read_text(encoding="utf-8")
        blocks = []
        outcome = "#[derive(Clone, Copy, Debug, PartialEq, Eq)]\nenum CleanupOutcome {"
        for marker in (outcome, "fn cleanup(", "fn retain_mappings("):
            start = source.index(marker)
            end = source.index("\n}", start) + 2
            blocks.append(source[start:end])
        fixture = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        start = source.index("    fn unmap_or_defer(")
        fixture = fixture.replace("/* DEFER HOOK */", source[start:source.index("\n    }", start) + 6])
        start = source.index("    // Class unload returns before ACR")
        defer = source[start:source.index("    let transport =", start)]
        acr = BRINGUP_RS.with_name("acr_bringup.rs").read_text(encoding="utf-8")
        start = acr.index("    let mut level = while_loaded.filter(")
        unload = acr[start:acr.index("    let unload_failed =", start)]
        fixture = fixture.replace("/* CLASS UNLOAD */", defer).replace("/* ACR ORDER */", unload)
        compile_and_run(
            fixture.replace("/* PRODUCTION */", "\n\n".join(blocks)),
            "pmu_mapping_cleanup",
        )
