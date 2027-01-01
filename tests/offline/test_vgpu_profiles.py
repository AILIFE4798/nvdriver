import errno, sys, tempfile, unittest, uuid
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import vgpu_profiles  # noqa: E402
from vgpu_profiles import DRIVER, configure, parse_profiles  # noqa: E402


def _make_pci(root: Path, pf_driver="nvidia_rs", has_mediator=True, numvfs=2, totalvfs=8, autoprobe=None, vf_specs=None, extra_dev=None) -> Path:
    pf = root / "devices/0000:01:00.0"
    pf.mkdir(parents=True)
    for name in ("nvidia_rs", "vfio-pci") + ((DRIVER,) if has_mediator else ()):
        (root / "drivers" / name).mkdir(parents=True, exist_ok=True)
    if pf_driver is not None: (pf / "driver").symlink_to(root / "drivers" / pf_driver)
    (pf / "sriov_numvfs").write_text(f"{numvfs}\n"); (pf / "sriov_totalvfs").write_text(f"{totalvfs}\n")
    if autoprobe is not None:
        (pf / "sriov_drivers_autoprobe").write_text(f"{autoprobe}\n")
        (root / "devices/pci_bus/0000:01").mkdir(parents=True, exist_ok=True)
    for i, (bdf, drv) in enumerate(vf_specs or [("0000:02:00.0", DRIVER), ("0000:02:00.1", DRIVER)]):
        vf = root / "devices" / bdf
        (vf / "iommu_group/devices" / bdf).mkdir(parents=True)
        if extra_dev and i == 0: (vf / "iommu_group/devices" / extra_dev).mkdir(parents=True)
        if drv: (vf / "driver").symlink_to(root / "drivers" / drv)
        (pf / f"virtfn{i}").symlink_to(vf)
    return root


class ProfileTests(unittest.TestCase):
    def test_parse_profiles(self):
        valid = [{"vram_mb": 2048, "bar1_mb": 128, "plugin_heap_mb": 64},
                 {"vram_mb": 0, "bar1_mb": 0, "plugin_heap_mb": 0}, {}]
        self.assertEqual(parse_profiles(valid), valid)
        for data in ([], {}, [None], [{"vram_mb": True}], [{"vram_mb": -1}], [{"vram_mb": 1 << 32}], [{"bar1_mb": 30}],
                     [{"plugin_heap_mb": 32}], [{"device_id": 0x1234}], [{"channels": 8}]):
            with self.subTest(data=data), self.assertRaises(ValueError):
                parse_profiles(data)

    def test_configure_snapshots_and_rescan(self):
        profiles = parse_profiles([{"vram_mb": 2048, "bar1_mb": 128}, {"vram_mb": 4096}])
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp), vf_specs=[("0000:02:00.0", DRIVER), ("0000:02:00.1", None)])
            out = configure(pci, "0000:01:00.0", profiles)
            self.assertEqual([b for b, _ in out], ["0000:02:00.0", "0000:02:00.1"])
            for (bdf, snap), sizes in zip(out, ["2048 128 0", "4096 0 0"], strict=True):
                self.assertEqual(((pci / "devices" / bdf / "vgpu_profile").read_text(), snap.rsplit(" ", 1)[0],
                                  uuid.UUID(snap.rsplit(" ", 1)[1]).version), (snap + "\n", sizes, 4))
            self.assertEqual(((pci / "devices/0000:02:00.1/driver_override").read_text(), (pci / f"drivers/{DRIVER}/bind").read_text()),
                             (f"{DRIVER}\n", "0000:02:00.1\n"))
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp), numvfs=0, autoprobe=1, vf_specs=[("0000:01:00.4", DRIVER)])
            configure(pci, "0000:01:00.0", parse_profiles([{"vram_mb": 1024}]))
            pf = pci / "devices/0000:01:00.0"
            self.assertEqual([(pf / "sriov_numvfs").read_text(), (pci / "devices/pci_bus/0000:01/rescan").read_text(),
                              (pf / "sriov_drivers_autoprobe").read_text()], ["1\n", "1\n", "1\n"])

    def test_configure_errors_rescan_rollback_and_partial_commit(self):
        p1, real_write = parse_profiles([{"vram_mb": 2048}]), vgpu_profiles.write_setting
        for kw, profs, pat in [({}, [], "nonempty"), ({"pf_driver": "vfio-pci"}, p1, "nvidia_rs"), ({"has_mediator": False}, p1, "mediator"),
                               ({"totalvfs": 0, "numvfs": 0}, p1, "sriov_totalvfs"), ({"numvfs": 3}, p1, "already has 3"),
                               ({"numvfs": 1, "vf_specs": [("0000:02:00.0", "vfio-pci")]}, p1, "bound to vfio-pci"),
                               ({"numvfs": 1, "vf_specs": [("0000:02:00.0", DRIVER)], "extra_dev": "0000:02:00.7"}, p1, "IOMMU")]:
            with self.subTest(pat=pat), tempfile.TemporaryDirectory() as tmp, self.assertRaisesRegex(ValueError, pat):
                configure(_make_pci(Path(tmp), **kw), "0000:01:00.0", profs)
        with tempfile.TemporaryDirectory() as tmp:
            pci, fail_once = _make_pci(Path(tmp), numvfs=0, autoprobe=1, vf_specs=[("0000:01:00.4", DRIVER)]), [True]
            def flaky(path: Path, val: str | int) -> None:
                if path.name == "rescan" and fail_once[0]:
                    fail_once[0] = False; raise OSError(errno.EIO, "rescan failed", str(path))
                real_write(path, val)
            with mock.patch.object(vgpu_profiles, "write_setting", side_effect=flaky):
                with self.assertRaises(OSError): configure(pci, "0000:01:00.0", p1)
                self.assertEqual([(pci / "devices/0000:01:00.0/sriov_numvfs").read_text(), (pci / "devices/0000:01:00.0/sriov_drivers_autoprobe").read_text()], ["0\n", "1\n"])
                configure(pci, "0000:01:00.0", p1)
                self.assertEqual((pci / "devices/pci_bus/0000:01/rescan").read_text(), "1\n")
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp), numvfs=0, autoprobe=1, vf_specs=[("0000:01:00.4", DRIVER)])
            def fail_restore(path: Path, val: str | int) -> None:
                if path.name == "sriov_drivers_autoprobe" and val == 1: raise OSError(errno.EIO, "io", str(path))
                real_write(path, val)
            with mock.patch.object(vgpu_profiles, "write_setting", side_effect=fail_restore), self.assertRaises(OSError) as ctx:
                configure(pci, "0000:01:00.0", p1)
            self.assertIn(f"echo 1 > {pci / 'devices/0000:01:00.0/sriov_drivers_autoprobe'}", str(ctx.exception))
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp))
            def fail_2nd(path: Path, val: str | int) -> None:
                if (path.parent.name, path.name) == ("0000:02:00.1", "vgpu_profile"): raise OSError(errno.EBUSY, "busy", str(path))
                real_write(path, val)
            with mock.patch.object(vgpu_profiles, "write_setting", side_effect=fail_2nd), self.assertRaises(OSError) as ctx:
                configure(pci, "0000:01:00.0", parse_profiles([{"vram_mb": 2048}, {"vram_mb": 4096}]))
            self.assertEqual((ctx.exception.errno, "already committed VFs: 0000:02:00.0" in str(ctx.exception)), (errno.EBUSY, True))

    def test_configure_rolls_back_vfs_enabled_before_validation_failure(self):
        p1, real_write = parse_profiles([{"vram_mb": 2048}]), vgpu_profiles.write_setting
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp), numvfs=0, autoprobe=1, vf_specs=[("0000:02:00.0", "vfio-pci")])
            with self.assertRaisesRegex(ValueError, "bound to vfio-pci"): configure(pci, "0000:01:00.0", p1)
            pf = pci / "devices/0000:01:00.0"
            self.assertEqual([(pf / "sriov_numvfs").read_text(), (pf / "sriov_drivers_autoprobe").read_text()], ["0\n", "1\n"])
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp), numvfs=0, autoprobe=1, vf_specs=[("0000:01:00.4", DRIVER)])
            def fail_rollback(path: Path, val: str | int) -> None:
                if path.name == "rescan": raise OSError(errno.EIO, "rescan failed", str(path))
                if path.name == "sriov_numvfs" and val == 0: raise OSError(errno.EBUSY, "busy", str(path))
                real_write(path, val)
            with mock.patch.object(vgpu_profiles, "write_setting", side_effect=fail_rollback), self.assertRaises(OSError) as ctx:
                configure(pci, "0000:01:00.0", p1)
            self.assertIn("may stay enabled", str(ctx.exception))
        with tempfile.TemporaryDirectory() as tmp:
            pci = _make_pci(Path(tmp), numvfs=0, autoprobe=1, vf_specs=[("0000:01:00.4", DRIVER)])
            def fail_all(path: Path, val: str | int) -> None:
                if path.name == "rescan" or (path.name == "sriov_numvfs" and val == 0) or (path.name == "sriov_drivers_autoprobe" and val == 1):
                    raise OSError(errno.EIO, "io", str(path))
                real_write(path, val)
            with mock.patch.object(vgpu_profiles, "write_setting", side_effect=fail_all), self.assertRaises(OSError) as ctx:
                configure(pci, "0000:01:00.0", p1)
            self.assertIn(f"echo 1 > {pci / 'devices/0000:01:00.0/sriov_drivers_autoprobe'}", str(ctx.exception))
            self.assertIn(f"echo 0 > {pci / 'devices/0000:01:00.0/sriov_numvfs'}", str(ctx.exception))
