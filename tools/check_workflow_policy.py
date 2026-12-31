#!/usr/bin/env python3
"""Check workflow security policy; baseline only records existing violations."""

import json
import re
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
POLICY = ROOT / ".github"
PIN = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")


def strings(value, seen=None):
    seen = set() if seen is None else seen
    if isinstance(value, (dict, list)):
        if id(value) in seen:
            return
        seen.add(id(value))
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for key, item in value.items():
            yield from strings(key, seen)
            yield from strings(item, seen)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item, seen)


def references_secrets(value):
    if re.search(r"\bsecrets\s*[.\[]", value, re.I):
        return True
    offset = 0
    while (start := value.find("${{", offset)) != -1:
        offset = start + 3
        expression = []
        quoted = False
        while offset < len(value):
            char = value[offset]
            if char == "'":
                if quoted and value[offset:offset + 2] == "''":
                    offset += 2
                    continue
                quoted = not quoted
                expression.append(" ")
            elif not quoted and value[offset:offset + 2] == "}}":
                offset += 2
                break
            elif not quoted:
                expression.append(char)
            offset += 1
        if re.search(r"(?<![\w.-])secrets\b", "".join(expression), re.I):
            return True
    return False


def violations(path, text):
    workflow = yaml.safe_load(text)
    if not isinstance(workflow, dict):
        raise ValueError(f"{path}: workflow must be a mapping")
    events = workflow.get("on", workflow.get(True, []))
    if isinstance(events, str):
        events = [events]
    if not isinstance(events, (list, dict)):
        raise ValueError(f"{path}: invalid workflow triggers")
    findings = []
    if "pull_request_target" in events:
        findings.append(f"{path}: pull_request_target")
    jobs = workflow.get("jobs")
    if not isinstance(jobs, dict):
        raise ValueError(f"{path}: jobs must be a mapping")
    if "pull_request" in events and (
        any(references_secrets(value) for value in strings(workflow))
        or any(isinstance(job, dict) and "secrets" in job for job in jobs.values())
    ):
        findings.append(f"{path}: pull_request secrets")
    for name, job in jobs.items():
        if not isinstance(job, dict):
            raise ValueError(f"{path}: job {name} must be a mapping")
        where = f"{path}: job {name}"
        if "timeout-minutes" not in job:
            findings.append(f"{where}: missing timeout-minutes")
        steps = job.get("steps", [])
        if not isinstance(steps, list):
            raise ValueError(f"{where}: steps must be a list")
        for index, step in enumerate(steps):
            if not isinstance(step, dict):
                raise ValueError(f"{where}: step {index} must be a mapping")
            uses = step.get("uses")
            if uses is None:
                continue
            location = f"{where}: step {index} {uses}"
            if not isinstance(uses, str):
                raise ValueError(f"{location}: invalid uses")
            if not uses.startswith("./") and not PIN.fullmatch(uses):
                findings.append(f"{location}: unpinned action")
            if uses.lower().split("@")[0] == "actions/checkout":
                if step.get("with", {}).get("persist-credentials") is not False:
                    findings.append(f"{location}: persist-credentials must be false")
        if "uses" in job and not (
            isinstance(job["uses"], str)
            and (job["uses"].startswith("./") or PIN.fullmatch(job["uses"]))
        ):
            findings.append(f"{where}: unpinned reusable workflow {job['uses']}")
    return findings


def main():
    baseline = json.loads((POLICY / "workflow-policy-baseline.json").read_text())
    allowlist = json.loads((POLICY / "workflow-policy-allowlist.json").read_text())
    if not isinstance(baseline, list) or not all(isinstance(v, str) for v in baseline):
        raise ValueError("baseline must be a list of findings")
    if not isinstance(allowlist, dict) or not all(
        isinstance(k, str) and isinstance(v, str) and v.strip()
        for k, v in allowlist.items()
    ):
        raise ValueError("allowlist must map findings to nonempty reasons")
    findings = set()
    for path in sorted((POLICY / "workflows").glob("*.y*ml")):
        findings.update(violations(str(path.relative_to(ROOT)), path.read_text()))
    for finding in sorted(findings):
        state = "baseline" if finding in baseline else "allowed" if finding in allowlist else "FAIL"
        print(f"{state}: {finding}")
    stale = (set(baseline) | set(allowlist)) - findings
    for finding in sorted(stale):
        print(f"stale exception: {finding}")
    return int(bool(findings - set(baseline) - set(allowlist) or stale))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, yaml.YAMLError) as exc:
        print(f"workflow policy error: {exc}", file=sys.stderr)
        sys.exit(1)
