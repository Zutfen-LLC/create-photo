#!/usr/bin/env python3
"""Conservative scope of both the PR change set and its tested integration tree."""
import re
import subprocess
import sys

# Audited individually: human policy/contributor prose, not build/QA inputs.
DOCS = {b"docs/ci-policy.md", b"docs/contributors.md"}
# These check verdict logic only, not runner setup, toolchain, caching or packaging.
CI_LOGIC = {
    b"scripts/ci-change-scope.py", b"scripts/test-ci-change-scope.py",
    b"scripts/ci-web-first-aggregate.py", b"scripts/test-ci-web-first-aggregate.py",
    b"scripts/test-ci-web-first-triggers.py",
}
SHA = re.compile(r"[0-9a-f]{40}")


def git(*args):
    return subprocess.check_output(["git", *args], timeout=45)


def records(raw):
    fields = raw.split(b"\0")
    if fields[-1] or len(fields) % 2 != 1:
        raise ValueError("malformed name-status stream")
    for status, path in zip(fields[:-1:2], fields[1:-1:2], strict=True):
        if status not in (b"A", b"D", b"M", b"T") or not path or any(
                segment in (b"", b".", b"..") for segment in path.split(b"/")):
            raise ValueError("unknown status or malformed Git path")
        yield status, path


def classify(*streams):
    changes = {change for raw in streams for change in records(raw)}
    paths = {path for _, path in changes}
    if not changes or any(status == b"T" for status, _ in changes):
        return "full"
    if paths <= DOCS:
        return "docs"
    if paths <= DOCS | CI_LOGIC:
        return "ci-logic"
    if any(p.startswith((b"packaging/web/", b"apps/photocraft-web/", b"apps/vectorcraft-web/"))
           for p in paths):
        return "web"
    # A positive native hint enables the existing dependency-aware selection, not a web skip.
    # Additions, removals and mixed scopes cannot use that hint.
    if all(status == b"M" and re.fullmatch(rb"crates/(?!web[^/]*/)[a-z0-9-]+/(?:src|tests)/[a-zA-Z0-9_./-]+\.rs", path)
           for status, path in changes) and len({p.split(b"/")[1] for p in paths}) == 1:
        return "native"
    return "full"


def pr_streams(base, head):
    if not all(SHA.fullmatch(value) for value in (base, head)):
        raise ValueError("missing or malformed PR revision")
    parents = git("rev-list", "--parents", "-n1", "HEAD").decode("ascii").split()
    if parents[1:] != [base, head]:
        raise ValueError("checkout does not integrate the event's exact base and head")
    bases = git("merge-base", "--all", base, head).decode("ascii").split()
    if len(bases) != 1:
        raise ValueError("ambiguous merge base")
    args = ("diff", "--no-ext-diff", "--no-renames", "--name-status", "-z")
    pr_diff = git(*args, bases[0], head, "--")
    integration_diff = git(*args, base, "HEAD", "--")
    if not (pr_diff and integration_diff):
        raise ValueError("empty PR or integration diff")
    return pr_diff, integration_diff


def select(base, head):
    return classify(*pr_streams(base, head))


def main():
    try:
        scope = select(*sys.argv[1:])
    except (ValueError, TypeError, subprocess.SubprocessError, OSError) as exc:
        print(f"Cannot establish PR scope: {exc}", file=sys.stderr)
        scope = "unknown"
    print(scope)


if __name__ == "__main__":
    main()
