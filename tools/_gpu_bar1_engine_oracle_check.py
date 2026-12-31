"""Shared non-elidable checks and read-only --check helpers for BAR1 and engine binary oracles."""
from __future__ import annotations

import json
import os
from pathlib import Path
import tempfile
import time
from typing import Any


def require(condition: bool, detail: Any = None) -> None:
    """Enforce an oracle invariant even under `python3 -O`."""
    if not condition:
        raise AssertionError("oracle check failed" if detail is None else str(detail))


def _canonical_json(value: Any) -> str:
    return json.dumps(json.loads(json.dumps(value)), sort_keys=True, separators=(",", ":"))


def write_or_check_text(path: Path, text: str, *, check: bool) -> None:
    """Write `text` to `path` (creating parents), or verify equality without touching disk."""
    if check:
        if not path.is_file():
            raise SystemExit(f"{path}: missing oracle file in --check mode")
        if path.read_text() != text:
            raise SystemExit(f"{path}: oracle content drift detected")
        return
    atomic_write_text(path, text)


def atomic_write_text(path: Path, text: str) -> None:
    """Replace a text artifact atomically and remove temporary files on failure."""
    path.parent.mkdir(parents=True, exist_ok=True)
    cutoff = time.time() - 3600
    temporary_prefix = f".{path.name}.nv-rs-oracle-"
    for stale in path.parent.glob(f"{temporary_prefix}*.tmp"):
        try:
            if stale.stat().st_mtime < cutoff:
                stale.unlink()
        except FileNotFoundError:
            pass
    descriptor, temporary = tempfile.mkstemp(prefix=temporary_prefix, suffix=".tmp",
                                             dir=path.parent)
    try:
        with os.fdopen(descriptor, "w") as stream:
            stream.write(text)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise


def write_or_check_json(
    path: Path,
    payload: dict[str, Any],
    *,
    check: bool,
    indent: int = 2,
) -> None:
    """Write JSON report to `path`, or verify canonical JSON equality without touching disk."""
    if check:
        if not path.is_file():
            raise SystemExit(f"{path}: missing report file in --check mode")
        try:
            existing = json.loads(path.read_text())
        except ValueError as exc:
            raise SystemExit(f"{path}: invalid JSON in existing report: {exc}") from exc
        if _canonical_json(payload) != _canonical_json(existing):
            raise SystemExit(f"{path}: report drift detected")
        return
    text = json.dumps(payload, indent=indent) + "\n"
    atomic_write_text(path, text)
