#!/usr/bin/env python3
"""List pairs of open PRs whose changed-file lists overlap (duplicate candidates).

No model is involved. Output is a Markdown table; nothing is closed or
commented. With --label (needs --apply) both PRs of each listed pair get the
label `duplicate-candidate`; remove it by hand if the pair is not a duplicate.

Overlap is the Jaccard index of the two file sets after dropping filtered
paths (see tools/pr_labels.py). The GitHub list API returns at most 100 files
per PR, so very large PRs are compared on their first 100 files.

  python3 tools/pr_dupes.py                  # table to stdout
  python3 tools/pr_dupes.py --out dupes.md --top 50
"""
from __future__ import annotations

import argparse
import itertools
import json
import subprocess
import sys

from pr_labels import is_ignored

LABEL = "duplicate-candidate"


def file_set(files: list[str]) -> frozenset[str]:
    return frozenset(f for f in files if not is_ignored(f))


def overlap(a: frozenset[str], b: frozenset[str]) -> tuple[float, int]:
    """(Jaccard index, shared file count); (0.0, 0) when either set is empty."""
    if not a or not b:
        return 0.0, 0
    shared = len(a & b)
    return shared / len(a | b), shared


def find_pairs(prs: list[dict], threshold: float = 0.6) -> list[dict]:
    """prs: dicts with number, title, files (list of paths). Sorted best first."""
    sets = {p["number"]: file_set(p["files"]) for p in prs}
    titles = {p["number"]: p.get("title", "") for p in prs}
    out = []
    for x, y in itertools.combinations(sorted(sets), 2):
        ratio, shared = overlap(sets[x], sets[y])
        if ratio > threshold:
            out.append({"a": x, "b": y, "ratio": ratio, "shared": shared,
                        "title_a": titles[x], "title_b": titles[y]})
    out.sort(key=lambda p: (-p["ratio"], -p["shared"], p["a"], p["b"]))
    return out


def _cell(s: str) -> str:
    # titles are data: no table breaks, and no @-mention that would ping someone
    return s.replace("|", "\\|").replace("\n", " ").replace("\r", " ").replace("@", "@\u200b")[:80]


def render(pairs: list[dict], top: int) -> str:
    lines = [f"# Duplicate candidates ({len(pairs)} pairs, showing {min(top, len(pairs))})", "",
             "Same changed files, nothing more: check the diffs before calling a PR a duplicate.", "",
             "| overlap | shared files | PR A | PR B |", "|---|---|---|---|"]
    for p in pairs[:top]:
        lines.append(f"| {p['ratio']:.0%} | {p['shared']} | #{p['a']} {_cell(p['title_a'])} "
                     f"| #{p['b']} {_cell(p['title_b'])} |")
    return "\n".join(lines) + "\n"


def _gh(args: list[str]) -> str:
    return subprocess.run(["gh", *args], check=True, capture_output=True, text=True,
                          timeout=300).stdout


def fetch_open(repo: str) -> list[dict]:
    raw = json.loads(_gh(["pr", "list", "-R", repo, "--state", "open", "--limit", "1000",
                          "--json", "number,title,files"]))
    return [{"number": p["number"], "title": p["title"],
             "files": [f["path"] for f in p["files"]]} for p in raw]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", default="nvdriver/nvdriver")
    ap.add_argument("--threshold", type=float, default=0.6, help="overlap must be above this")
    ap.add_argument("--top", type=int, default=20)
    ap.add_argument("--out", help="write Markdown here instead of stdout")
    ap.add_argument("--label", action="store_true", help=f"add label {LABEL} (needs --apply)")
    ap.add_argument("--apply", action="store_true")
    a = ap.parse_args(argv)
    pairs = find_pairs(fetch_open(a.repo), a.threshold)
    md = render(pairs, a.top)
    if a.out:
        with open(a.out, "w", encoding="utf-8") as fh:
            fh.write(md)
    else:
        sys.stdout.write(md)
    if a.label and a.apply:
        for n in sorted({n for p in pairs[:a.top] for n in (p["a"], p["b"])}):
            _gh(["api", f"repos/{a.repo}/issues/{n}/labels", "-f", f"labels[]={LABEL}"])
    return 0


if __name__ == "__main__":
    sys.exit(main())
