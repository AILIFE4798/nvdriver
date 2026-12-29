#!/usr/bin/env python3
"""Prepare and unbind one PCI function under the driver's reprobe guard."""

import os
from pathlib import Path
import re
import sys


def guarded_unbind(driver, bdf, expected):
    if not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]", bdf):
        raise ValueError("invalid PCI address")
    binding = driver / bdf

    def check_binding():
        link = binding.lstat()
        if f"{link.st_dev}:{link.st_ino}" != expected:
            raise OSError(f"binding changed for {bdf}")
        if any(p.name != bdf and p.match("*:*:*.*") for p in driver.iterdir()):
            raise OSError("another GPU is bound to nvidia_rs")

    # Pin both sysfs endpoints before checking the link. Removal deactivates
    # old descriptors, even if the module is reloaded under the same name.
    # The task that arms the guard must stay alive through the unbind write.
    unbind = os.open(driver / "unbind", os.O_WRONLY)
    try:
        prepare = os.open(binding / "prepare_remove", os.O_WRONLY)
        try:
            check_binding()
            if os.write(prepare, b"guarded\n") != len(b"guarded\n"):
                raise OSError("incomplete guarded preparation")
        finally:
            os.close(prepare)
        check_binding()
        address = (bdf + "\n").encode("ascii")
        if os.write(unbind, address) != len(address):
            raise OSError("incomplete unbind")
    finally:
        os.close(unbind)


if __name__ == "__main__":
    try:
        address, identity = sys.argv[1:]
        guarded_unbind(Path("/sys/bus/pci/drivers/nvidia_rs"), address, identity)
    except (OSError, ValueError) as error:
        sys.exit(f"Guarded PCI removal failed: {error}")
