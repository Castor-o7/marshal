#!/usr/bin/env python3
"""MAR-135's trial: check a pull request merged locally, before it's pushed.

    python3 scripts/local_merge_check.py <main-before> <verified-head> [<merge>]

<merge> (default HEAD) must be a merge commit whose parents are <main-before> and <verified-head>, and
`git diff <main-before> <merge>` must add and remove exactly the lines the pull request does
(`git diff $(git merge-base <main-before> <verified-head>) <verified-head>`), file by file, and nothing
else. It reads only; it pushes nothing. Exit 0 when the merge is the PR and nothing more.
"""

import collections
import subprocess
import sys


def git(*args: str) -> str:
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def changes(old: str, new: str) -> dict[str, collections.Counter]:
    """Per file, the lines added (+) and removed (-) between two commits, as counts."""
    out: dict[str, collections.Counter] = collections.defaultdict(collections.Counter)
    path = None
    for line in git("diff", "--no-color", "--no-ext-diff", "-U0", "--no-renames", old, new).splitlines():
        if line.startswith("diff --git "):
            path = line.split(" b/", 1)[-1]
        elif line.startswith(("+++", "---")):
            continue
        elif path and line[:1] in "+-" and line:
            out[path][line] += 1
    return {p: c for p, c in out.items() if c}


def check(before: str, head: str, merge: str = "HEAD") -> list[str]:
    before, head, merge = (git("rev-parse", r).strip() for r in (before, head, merge))
    problems = []
    parents = git("rev-list", "--parents", "-n", "1", merge).split()[1:]
    if parents != [before, head]:
        problems.append(f"{merge[:12]}'s parents are {[p[:12] for p in parents]}, not main-before then the verified head")
    base = git("merge-base", before, head).strip()
    want, got = changes(base, head), changes(before, merge)
    for path in sorted(set(want) | set(got)):
        if want.get(path) != got.get(path):
            extra = (got.get(path) or collections.Counter()) - (want.get(path) or collections.Counter())
            missing = (want.get(path) or collections.Counter()) - (got.get(path) or collections.Counter())
            problems.append(
                f"{path}: the merge differs from the pull request"
                + (f"; it also has {sorted(extra)[:3]}" if extra else "")
                + (f"; it lacks {sorted(missing)[:3]}" if missing else "")
            )
    return problems


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 3):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    problems = check(*argv)
    for p in problems:
        print(f"local-merge-check: {p}", file=sys.stderr)
    if not problems:
        print("local-merge-check: the merge is the pull request's diff and nothing else")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
