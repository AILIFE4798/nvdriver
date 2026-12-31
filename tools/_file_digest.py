"""Small shared file digest helper for host-side analysis tools."""
from __future__ import annotations

import hashlib
import mmap
import os
import stat
from pathlib import Path
from contextlib import contextmanager
import tempfile

PINNED_RM_OBJECT_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"


def selected_object_override(environment=None):
    """Return the selected explicit path, expanding only the winning value."""
    environment = os.environ if environment is None else environment
    for variable in ("NV_KERNEL_O_BINARY", "NV_RS_RM_OBJECT"):
        value = environment.get(variable)
        if value:
            try:
                return variable, Path(value).expanduser()
            except (RuntimeError, OSError) as error:
                raise ValueError(
                    f"explicit {variable} object path cannot be expanded: {value}: {error}"
                ) from error
    return None


def stock_object_candidates(environment=None) -> list[Path]:
    environment = os.environ if environment is None else environment
    candidates = []
    for variable, suffix in (
        ("NV_RS_KERNEL_SRC", "nvidia/nv-kernel.o_binary"),
        ("NV_RS_ANALYSIS_ROOT", "extracted/kernel/nvidia/nv-kernel.o_binary"),
    ):
        value = environment.get(variable)
        if value:
            try:
                candidates.append(Path(value).expanduser() / suffix)
            except (RuntimeError, OSError):
                continue
    try:
        candidates.append(
            Path.home() / "nvidia-driver/analysis-580.178.04/extracted/kernel/nvidia/nv-kernel.o_binary"
        )
    except (RuntimeError, OSError):
        pass
    candidates.extend([
        Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"),
        Path("/usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary"),
    ])
    return candidates


@contextmanager
def _verified_candidate(path: Path, variable: str | None, expected: str):
    """Open once, validate type/size/digest, then yield the checked stream."""
    fd = -1
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NONBLOCK", 0))
        file_stat = os.fstat(fd)
        if not stat.S_ISREG(file_stat.st_mode):
            raise ValueError("not a regular file")
        with os.fdopen(fd, "rb") as stream:
            fd = -1
            size = file_stat.st_size
            digest_state = hashlib.sha256()
            offset = 0
            while offset < size:
                block = stream.read(min(1 << 20, size - offset))
                if not block:
                    raise ValueError("truncated during digest pass")
                offset += len(block)
                digest_state.update(block)
            if stream.read(1):
                raise ValueError("grew during digest pass")
            digest = digest_state.hexdigest()
            if digest != expected:
                if variable:
                    raise ValueError(
                        f"SHA-256 mismatch for explicit {variable}: expected {expected}, "
                        f"got {digest} at {path}"
                    )
                raise ValueError(f"SHA-256 mismatch (expected {expected}, got {digest})")
            yield stream, size, digest
    except ValueError as error:
        if variable:
            reason = str(error)
            if reason.startswith("SHA-256 mismatch for explicit "):
                raise ValueError(reason) from None
            if reason == "not a regular file":
                raise ValueError(
                    f"explicit {variable} object is unreadable: {path}: {reason}"
                ) from None
            if reason.startswith("explicit "):
                raise
            raise ValueError(f"explicit {variable} object {path}: {reason}") from None
        raise
    except OSError as error:
        if variable:
            state = "missing" if isinstance(error, FileNotFoundError) else "unreadable"
            raise ValueError(f"explicit {variable} object is {state}: {path}: {error}") from error
        raise
    finally:
        if fd >= 0:
            os.close(fd)


def pinned_object_path(candidates: list[Path], expected: str,
                       environment=None) -> Path:
    """Return the first digest-matching path without retaining its contents."""
    environment = os.environ if environment is None else environment
    override = selected_object_override(environment)
    selected = [override] if override else [(None, path) for path in candidates]
    rejected = []
    for variable, path in selected:
        try:
            with _verified_candidate(path, variable, expected):
                return path
        except (OSError, ValueError) as error:
            if variable:
                raise
            rejected.append(f"{path}: {error}")
    detail = "; ".join(rejected) if rejected else "no candidates configured"
    raise FileNotFoundError(f"pinned nv-kernel.o_binary missing; tried candidates: {detail}")


def _private_snapshot_mapping(size: int):
    """Map an anonymous private snapshot for this trusted in-process tool."""
    if size == 0:
        return b""
    return mmap.mmap(-1, size,
                     flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS,
                     prot=mmap.PROT_READ | mmap.PROT_WRITE)


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def pinned_object_snapshot(candidates: list[Path], expected: str,
                           environment=None) -> tuple[Path, memoryview, str]:
    """Resolve the stock object and return its verified snapshot.

    A non-empty NV_KERNEL_O_BINARY takes precedence over NV_RS_RM_OBJECT; either
    explicit selection is exclusive and failure stops resolution. With neither
    set, candidates are tried in order until one matches. Every path is opened
    nonblocking and checked with fstat on that descriptor; automatic non-regular
    candidates are skipped, while an explicit non-regular candidate gets a
    named error. Hashing is chunked (1 MiB), and bytes are retained only after a
    matching digest; the same descriptor is rewound and rechecked while building
    an anonymous MAP_PRIVATE snapshot. This is a trusted in-process tool: its
    memoryview exposes a writable mapping through `.obj`, so bytes are rehashed
    before return. Consumers must use this snapshot, not reopen the path.
    Errors include each attempted candidate and its rejection.
    """
    environment = os.environ if environment is None else environment
    override = selected_object_override(environment)
    selected = [override] if override else [(None, path) for path in candidates]
    rejected = []
    snapshot = None
    view = None
    for variable, path in selected:
        keep_snapshot = False
        try:
            with _verified_candidate(path, variable, expected) as (stream, expected_size, digest):
                stream.seek(0)
                snapshot = _private_snapshot_mapping(expected_size)
                view = memoryview(snapshot)
                snapshot_hash = hashlib.sha256()
                first_size = 0
                while first_size < expected_size:
                    amount = min(1 << 20, expected_size - first_size)
                    block = stream.read(amount)
                    if len(block) != amount:
                        raise ValueError("truncated during snapshot pass")
                    first_size += len(block)
                    view[first_size - len(block):first_size] = block
                    snapshot_hash.update(block)
                if stream.read(1):
                    raise ValueError("grew during snapshot pass")
                snapshot_digest = snapshot_hash.hexdigest()
                retained_digest = hashlib.sha256(view).hexdigest()
                if snapshot_digest != expected or retained_digest != digest:
                    raise ValueError(
                        f"changed while reading verified snapshot (got {snapshot_digest})"
                    )
                result = (path, view, snapshot_digest)
            keep_snapshot = True
            return result
        except ValueError as error:
            if variable:
                raise
            rejected.append(f"{path}: {error}")
        except OSError as error:
            if variable:
                raise
            rejected.append(f"{path}: {error}")
        finally:
            if not keep_snapshot:
                if view is not None:
                    view.release()
                    view = None
                close_snapshot = getattr(snapshot, "close", None)
                if close_snapshot is not None:
                    close_snapshot()
                close_snapshot = None
                snapshot = None
                view = None
    detail = "; ".join(rejected) if rejected else "no candidates configured"
    raise FileNotFoundError(f"pinned nv-kernel.o_binary missing; tried candidates: {detail}")


def private_object_copy(data: bytes):
    """Materialize verified bytes for path-only tools such as nm."""
    stream = tempfile.NamedTemporaryFile(prefix="nv-rs-object-", suffix=".o_binary",
                                         delete=False)
    path = Path(stream.name)
    try:
        stream.write(data)
        stream.flush()
        os.fchmod(stream.fileno(), 0o400)
        stream.close()
    except BaseException:
        try:
            stream.close()
        finally:
            path.unlink(missing_ok=True)
        raise
    return path
