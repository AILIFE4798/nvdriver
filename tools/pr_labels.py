#!/usr/bin/env python3
"""Set size/* and area/* labels on pull requests from their changed-file list.

Only file names and line counts from the GitHub API are used. PR code is never
checked out or executed, so the script is safe in a `pull_request_target`
workflow. Dry run by default; pass --apply to change labels.

  python3 tools/pr_labels.py --pr 1234              # show what would change
  python3 tools/pr_labels.py --all-open --apply     # backfill every open PR
"""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
from urllib.parse import quote

# Upper bounds (inclusive) of changed lines per size label; above the last is XL.
SIZE_STEPS = (("size/XS", 10), ("size/S", 50), ("size/M", 200), ("size/L", 500))
SIZE_XL = "size/XL"
SIZE_LABELS = tuple(name for name, _ in SIZE_STEPS) + (SIZE_XL,)

# Paths whose lines are recorded evidence or generated: not counted, no area.
IGNORED_PREFIXES = ("reports/", "captures/", "analysis/", "licenses/")
IGNORED_NAMES = ("HANDOFF.md", "Cargo.lock")
IGNORED_SUFFIXES = (".bin",)

# area label -> path prefixes / exact names. A file may match several areas.
AREA_PREFIXES = {
    "area/rust-core": ("src/",),
    "area/kernel-c": ("kernel-open/",),
    "area/tools": ("tools/",),
    "area/tests": ("tests/",),
    "area/docs": ("docs/",),
    "area/packaging": ("packaging/", "dkms.conf", "install.sh", "uninstall.sh"),
    "area/ci": (".github/",),
}
AREA_FIRMWARE = "area/firmware"
AREA_LABELS = tuple(AREA_PREFIXES) + (AREA_FIRMWARE,)
MANAGED = frozenset(SIZE_LABELS + AREA_LABELS)


def is_ignored(path: str) -> bool:
    return (
        path.startswith(IGNORED_PREFIXES)
        or path in IGNORED_NAMES
        or path.rsplit("/", 1)[-1] == "Cargo.lock"
        or path.endswith(IGNORED_SUFFIXES)
    )


def size_label(changed_lines: int) -> str:
    for name, limit in SIZE_STEPS:
        if changed_lines <= limit:
            return name
    return SIZE_XL


def area_labels(path: str) -> set[str]:
    out = {a for a, pre in AREA_PREFIXES.items() if path.startswith(pre)}
    if path.endswith(".md"):
        out.add("area/docs")
    low = path.lower()
    if "firmware" in low or "gsp" in low:
        out.add(AREA_FIRMWARE)
    return out


def classify(files: list[dict]) -> tuple[str, set[str], int]:
    """files: dicts with filename, additions, deletions -> (size, areas, lines)."""
    lines = 0
    areas: set[str] = set()
    for f in files:
        name = f["filename"]
        if is_ignored(name):
            continue
        lines += int(f.get("additions", 0)) + int(f.get("deletions", 0))
        areas |= area_labels(name)
    return size_label(lines), areas, lines


def plan(current: set[str], wanted: set[str]) -> tuple[set[str], set[str]]:
    """Return (add, remove), touching only managed labels."""
    have = current & MANAGED
    return wanted - have, have - wanted


class IncompleteFileList(Exception):
    pass


class MissingLabels(Exception):
    pass


def _gh(args: list[str]) -> str:
    return subprocess.run(
        ["gh", *args], check=True, capture_output=True, text=True, timeout=120
    ).stdout


def _gh_lines(args: list[str]) -> list[dict]:
    return [json.loads(x) for x in _gh(args).splitlines() if x.strip()]


def fetch_files(repo: str, pr: int) -> list[dict]:
    """File list of a PR. The files endpoint stops at 3000 entries without an
    error, so a list shorter than `changed_files` is refused, not trusted."""
    files = _gh_lines(
        ["api", "--paginate", f"repos/{repo}/pulls/{pr}/files",
         "--jq", ".[] | {filename, additions, deletions}"]
    )
    total = int(_gh(["api", f"repos/{repo}/pulls/{pr}", "--jq", ".changed_files"]))
    check_complete(files, total)
    return files


def check_complete(files: list[dict], changed_files: int) -> None:
    if len(files) < changed_files:
        raise IncompleteFileList(f"got {len(files)} of {changed_files} files")


def fetch_labels(repo: str, pr: int) -> set[str]:
    return {x["name"] for x in _gh_lines(
        ["api", "--paginate", f"repos/{repo}/issues/{pr}/labels", "--jq", ".[] | {name}"])}


def repo_labels(repo: str) -> set[str]:
    return {x["name"] for x in _gh_lines(
        ["api", "--paginate", f"repos/{repo}/labels", "--jq", ".[] | {name}"])}


def pr_for_sha(repo: str, sha: str) -> int | None:
    """Open PR whose head commit is `sha`, found through the API (the
    workflow_run payload lists no PR for a fork)."""
    for pr in _gh_lines(["api", "--paginate", f"repos/{repo}/pulls?state=open&per_page=100",
                         "--jq", ".[] | {number, sha: .head.sha}"]):
        if pr["sha"] == sha:
            return int(pr["number"])
    return None


def open_prs(repo: str) -> list[int]:
    # paginated API: `gh pr list --limit` would cap the total
    out = _gh(["api", "--paginate", f"repos/{repo}/pulls?state=open&per_page=100",
               "--jq", ".[].number"])
    return [int(x) for x in out.split()]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", default="nvdriver/nvdriver")
    ap.add_argument("--pr", type=int, action="append", default=[])
    ap.add_argument("--head-sha", help="label the open PR whose head commit is this SHA")
    ap.add_argument("--all-open", action="store_true")
    ap.add_argument("--apply", action="store_true", help="change labels (default: dry run)")
    a = ap.parse_args(argv)
    prs = list(a.pr) + (open_prs(a.repo) if a.all_open else [])
    if a.head_sha:
        found = pr_for_sha(a.repo, a.head_sha)
        if found is None:
            print(f"no open PR with head {a.head_sha[:12]}")
            if not prs:
                return 0
        else:
            prs.append(found)
    if not prs:
        ap.error("give --pr N, --head-sha SHA or --all-open")
    existing = repo_labels(a.repo)
    rc = 0
    for pr in prs:
        try:
            size, areas, lines = classify(fetch_files(a.repo, pr))
            add, rem = plan(fetch_labels(a.repo, pr), {size} | areas)
            absent = ({size} | areas) - existing
            if absent:  # never remove the old label when its replacement cannot be added
                raise MissingLabels("labels missing in repo: " + ", ".join(sorted(absent)))
            print(f"#{pr} lines={lines} {size} {sorted(areas)} +{sorted(add)} -{sorted(rem)}")
            if a.apply:
                # add first: an interrupted run then leaves a PR with an extra
                # label rather than a missing one
                if add:
                    cmd = ["api", f"repos/{a.repo}/issues/{pr}/labels"]
                    for name in sorted(add):
                        cmd += ["-f", f"labels[]={name}"]
                    _gh(cmd)
                for name in sorted(rem):  # names hold "/": encode as one segment
                    _gh(["api", "-X", "DELETE",
                         f"repos/{a.repo}/issues/{pr}/labels/{quote(name, safe='')}"])
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired,
                IncompleteFileList, MissingLabels) as e:
            print(f"#{pr} failed: {getattr(e, 'stderr', e)}", file=sys.stderr)
            rc = 1
    return rc


if __name__ == "__main__":
    sys.exit(main())
