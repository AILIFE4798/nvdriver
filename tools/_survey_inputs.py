"""Input snapshot and register policy helpers for the GV100 callback survey."""
import hashlib
import os
from pathlib import Path

READ_PROVENANCE_RULES = {
    "emulator-derived": "a read in BAR2's BAR0 window returns the value previously stored in emulated BAR2 state",
    "constant": "when no transcript history exists, a declared READ_FIXTURES value is returned",
    "missing": "when no transcript history or fixture exists, the harness stops with a missing-register error",
    "last-before-pass": "the last transcript read before the current pass floor is reused",
    "first-in-transcript": "if no prior read exists, the first transcript read for the offset is returned",
}
WRITE_EFFECT_RULES = {
    "bar0-window": "a write to 0x1700 selects the BAR0 window",
    "bar2-state": "writes in 0x700000-0x800000 update emulated BAR2 state",
    "bar2-memory": "translated framebuffer offsets 0x7fff0e000-0x7fff0f000 update two BAR2 aliases",
    "other": "other writes are recorded without affecting later reads",
}
BAR2_REGISTER_RANGE = (0x700000, 0x800000)
BAR2_MEMORY_RANGE = (0x7fff0e000, 0x7fff0f000)
BAR2_MEMORY_ALIAS_BASES = (0xfa9000, 0)


def bar2_write_effect(offset, bar0_window):
    if not BAR2_REGISTER_RANGE[0] <= offset < BAR2_REGISTER_RANGE[1]:
        return None
    framebuffer = bar0_window + offset - BAR2_REGISTER_RANGE[0]
    if BAR2_MEMORY_RANGE[0] <= framebuffer < BAR2_MEMORY_RANGE[1]:
        delta = framebuffer - BAR2_MEMORY_RANGE[0]
        return framebuffer, tuple(base + delta for base in BAR2_MEMORY_ALIAS_BASES)
    return framebuffer, ()


def resolve_survey_transcript(root, environment=None):
    environment = os.environ if environment is None else environment
    if environment.get("NV_RS_TRACE_TRANSCRIPT"):
        return Path(environment["NV_RS_TRACE_TRANSCRIPT"]).expanduser()
    local = Path(root) / "target/trace/b3-bar0.txt"
    sealed = Path(root) / "reports/original-mmiotrace-b3-first/b3-bar0.txt"
    return local if local.is_file() else sealed


def resolve_repository_transcript(root):
    root = Path(root)
    local = root / "target/trace/b3-bar0.txt"
    sealed = root / "reports/original-mmiotrace-b3-first/b3-bar0.txt"
    return local if local.is_file() else sealed


def parse_transcript(data):
    lines = []
    for number, line in enumerate(data.decode().splitlines(), 1):
        parts = line.split()
        if parts and parts[0] in ("R", "W"):
            lines.append((number, parts[0], int(parts[1], 16), int(parts[2], 16)))
    return lines


def transcript_register_value(history, offset, floor, window=None, used=None):
    if not history:
        return None
    start = floor
    if window:
        first, last = window
        inside = [item for item in history if first <= item[0] <= last]
        position = (used or {}).get(offset, 0)
        if position < len(inside):
            if used is not None:
                used[offset] = position + 1
            number, value = inside[position]
            return value, f"transcript:{number}", "window-match"
        if inside:
            number, value = inside[-1]
            return value, f"transcript:{number}", "last-window-value"
        start = first
    before = [item for item in history if item[0] < start]
    if before:
        number, value = before[-1]
        rule = "last-before-pass-or-window" if window else "last-before-pass"
        return value, f"transcript-fallback:{number}", rule
    number, value = history[0]
    return value, f"transcript-fallback:{number}", "first-in-transcript"


def register_read_value(offset, history, floor, fixtures, bar0_window, bar2_vram,
                        window=None, used=None):
    if 0x700000 <= offset < 0x800000:
        framebuffer_offset = bar0_window + offset - 0x700000
        if framebuffer_offset in bar2_vram:
            return (bar2_vram[framebuffer_offset], "fixture:bar2_vram_state", "emulator-derived")
    if not history:
        fixture = fixtures.get(offset)
        if fixture:
            name, value = fixture
            return value, f"fixture:{name}", "constant"
        return None
    return transcript_register_value(history, offset, floor, window, used)


def transcript_snapshot(path):
    """Return a sealed Linux memfd snapshot, reopened read-only, and its SHA-256."""
    import fcntl

    if not callable(getattr(os, "memfd_create", None)):
        raise RuntimeError("survey transcript snapshot unavailable: Linux memfd_create is required")
    source = Path(path).read_bytes()
    writable_fd = os.memfd_create("nv-rs-survey-transcript",
                                  os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
    try:
        offset = 0
        while offset < len(source):
            offset += os.write(writable_fd, source[offset:])
        seals = (_seal_constant(fcntl, "F_SEAL_WRITE", 0x0008)
                 | _seal_constant(fcntl, "F_SEAL_SHRINK", 0x0002)
                 | _seal_constant(fcntl, "F_SEAL_GROW", 0x0004)
                 | _seal_constant(fcntl, "F_SEAL_SEAL", 0x0001))
        fcntl.fcntl(writable_fd, _seal_constant(fcntl, "F_ADD_SEALS", 1033), seals)
        fd = os.open(f"/proc/self/fd/{writable_fd}", os.O_RDONLY)
    except BaseException:
        os.close(writable_fd)
        raise
    os.close(writable_fd)
    snapshot = os.fdopen(fd, "rb")
    return snapshot, fd, hashlib.sha256(source).hexdigest()


def digest_fd(fd):
    digest = hashlib.sha256()
    offset = 0
    while True:
        chunk = os.pread(fd, 1 << 20, offset)
        if not chunk:
            return digest.hexdigest()
        digest.update(chunk)
        offset += len(chunk)


def verify_sealed_fd(fd):
    """Require write/grow/shrink seals before a worker consumes an inherited snapshot."""
    import fcntl

    required = (_seal_constant(fcntl, "F_SEAL_WRITE", 0x0008)
                | _seal_constant(fcntl, "F_SEAL_GROW", 0x0004)
                | _seal_constant(fcntl, "F_SEAL_SHRINK", 0x0002))
    try:
        seals = fcntl.fcntl(fd, _seal_constant(fcntl, "F_GET_SEALS", 1034))
    except (AttributeError, OSError) as error:
        raise ValueError(f"inherited transcript descriptor cannot be verified sealed: {error}") from error
    if seals & required != required:
        raise ValueError("inherited transcript descriptor lacks write/grow/shrink seals")


def _seal_constant(module, name, linux_value):
    return getattr(module, name, linux_value)


def target_not_dispatched_fields(result, last_callback, target_slot):
    result["stopped"] = "target callback was not dispatched in the three stock passes"
    if last_callback is not None and last_callback["slot"] != target_slot:
        result["last_callback"] = last_callback
    return result


def survey_stop_fields(result, target_records, pass_stop, last_callback, target_slot,
                       expected_instances):
    dispatched = len(target_records)
    completed = (expected_instances > 0 and dispatched == expected_instances
                 and all(record.get("status") is not None for record in target_records))
    result["completed"] = completed
    result["instances_dispatched"] = dispatched
    result["instances_expected"] = expected_instances
    result["target_attempted"] = dispatched > 0
    result["target_dispatched"] = dispatched > 0
    result["target_statuses"] = [record.get("status") for record in target_records]
    if completed:
        result.pop("stopped", None)
    elif pass_stop:
        result["stopped"] = pass_stop
        if last_callback is not None and last_callback["slot"] != target_slot:
            result["last_callback"] = last_callback
    elif not target_records:
        if "stopped" not in result:
            target_not_dispatched_fields(result, last_callback, target_slot)
        elif last_callback is not None and last_callback["slot"] != target_slot:
            result["last_callback"] = last_callback
    elif "stopped" not in result:
        result["stopped"] = (f"target callback dispatched {dispatched} of "
                             f"{expected_instances} expected instances")
    result["target_error"] = None if completed else result.get("stopped") or pass_stop
    return result


def incomplete_worker_result(class_id, slot, state, stopped):
    return {"class_id": f"{class_id:x}", "slot": slot, "completed": False,
            "incomplete": True, "mode": "context", "worker_result_state": state,
            "context_state": "not_returned", "earlier_callbacks_context": None,
            "transcript_identity_verified": False, "stopped": stopped,
            "target_attempted": None, "target_dispatched": None,
            "target_statuses": [], "target_error": stopped}
