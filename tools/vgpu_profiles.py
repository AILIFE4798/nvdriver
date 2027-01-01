#!/usr/bin/env python3
"""Configure one SR-IOV VF per vGPU profile through sysfs."""
from __future__ import annotations

import uuid
from pathlib import Path

DRIVER = "nvidia_rs_vfio_pci"
SETTINGS = ("vram_mb", "bar1_mb", "plugin_heap_mb")


def parse_profiles(data: object) -> list[dict[str, int]]:
    if not isinstance(data, list) or not data:
        raise ValueError("profiles must be a nonempty JSON array")
    for profile in data:
        if not isinstance(profile, dict) or profile.keys() - set(SETTINGS):
            raise ValueError(f"profile fields must be one of {', '.join(SETTINGS)}")
        for key, value in profile.items():
            if type(value) is not int or not 0 <= value <= 0xFFFFFFFF:
                raise ValueError(f"{key} must be an integer between 0 and {0xFFFFFFFF}")
        bar1 = profile.get("bar1_mb", 0)
        if bar1 & (bar1 - 1):
            raise ValueError("bar1_mb must be a power of two or zero")
        if 0 < profile.get("plugin_heap_mb", 0) < 64:
            raise ValueError("plugin_heap_mb must be at least 64 or zero")
    return data


def driver(device: Path) -> str | None:
    link = device / "driver"
    return link.resolve().name if link.is_symlink() else None


def write_setting(path: Path, value: str | int) -> None:
    path.write_text(f"{value}\n", encoding="ascii")


def disable_vfs(numvfs: Path, cause: str) -> None:
    """Roll back VFs enabled by configure(); a failed rollback is reported because the VFs may stay enabled."""
    try:
        write_setting(numvfs, 0)
    except OSError as exc:
        msg = f"{cause}; also failed disabling VFs, which may stay enabled (run: echo 0 > {numvfs}): {exc.strerror or exc}"
        raise OSError(exc.errno, msg, exc.filename) from exc


def pf_bus(pf: Path) -> Path:
    """The PF's own bus, whose rescan assigns the new VFs' BARs; a rescan through the root port leaves them unset."""
    return pf.resolve().parent / "pci_bus" / pf.name.rsplit(":", 1)[0]


def configure(pci: Path, pf_bdf: str, profiles: list[dict[str, int]]) -> list[tuple[str, str]]:
    if not profiles:
        raise ValueError("profiles must be nonempty")
    pf = pci / "devices" / pf_bdf
    variant = pci / "drivers" / DRIVER
    if driver(pf) != "nvidia_rs" or not variant.is_dir():
        raise ValueError("bind the PF to nvidia_rs and load the VFIO mediator first")
    numvfs = pf / "sriov_numvfs"
    current = int(numvfs.read_text())
    count = len(profiles)
    if count > int((pf / "sriov_totalvfs").read_text()):
        raise ValueError("the requested number of VFs exceeds sriov_totalvfs")
    if current not in (0, count):
        raise ValueError(f"the PF already has {current} enabled VFs")
    if current == 0:
        autoprobe = pf / "sriov_drivers_autoprobe"
        original = int(autoprobe.read_text())
        write_setting(autoprobe, 0)
        rollback_error: OSError | None = None
        try:
            write_setting(numvfs, count)
            try:
                write_setting(pf_bus(pf) / "rescan", 1)
            except BaseException as exc:
                try:
                    disable_vfs(numvfs, f"rescan failed: {exc}")
                except OSError as rb_exc:
                    rollback_error = rb_exc
                    raise
                raise
        finally:
            try:
                write_setting(autoprobe, original)
            except OSError as exc:
                msg = f"failed restoring {autoprobe} to {original}: {exc.strerror or exc} (run: echo {original} > {autoprobe})"
                if rollback_error is not None:
                    msg = f"{msg}; {rollback_error}"
                raise OSError(exc.errno, msg, exc.filename) from exc

    try:
        vfs = [(pf / f"virtfn{i}").resolve(strict=True) for i in range(count)]
        for vf in vfs:
            if driver(vf) not in (None, DRIVER):
                raise ValueError(f"VF {vf.name} is bound to {driver(vf)}")
            group_devices = vf / "iommu_group" / "devices"
            if {dev.name for dev in group_devices.iterdir()} != {vf.name}:
                raise ValueError(f"VF {vf.name} needs its own IOMMU group")
    except BaseException as exc:
        if current == 0:
            disable_vfs(numvfs, str(exc))
        raise

    applied: list[tuple[str, str]] = []
    for vf, profile in zip(vfs, profiles, strict=True):
        try:
            if driver(vf) is None:
                write_setting(vf / "driver_override", DRIVER)
                write_setting(variant / "bind", vf.name)
            generation = str(uuid.uuid4())
            sizes = " ".join(str(profile.get(name, 0)) for name in SETTINGS)
            snapshot = f"{sizes} {generation}"
            write_setting(vf / "vgpu_profile", snapshot)
        except OSError as exc:
            if applied:
                committed = ", ".join(name for name, _ in applied)
                msg = f"failed configuring VF {vf.name}: {exc.strerror or exc} (already committed VFs: {committed})"
                raise OSError(exc.errno, msg, exc.filename) from exc
            raise
        applied.append((vf.name, snapshot))
    return applied
