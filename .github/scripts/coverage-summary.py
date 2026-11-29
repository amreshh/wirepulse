#!/usr/bin/env python3
"""Markdown summary of the tests' code coverage, from cargo-llvm-cov's LCOV
report, for the run summary and the pull request comment (the ci workflow's
test job).

    python3 .github/scripts/coverage-summary.py lcov.info --root . \\
        [--base base.lcov --base-root base/ --base-name main] [--diff changes.diff] > coverage-summary.md

How much of the code the tests run, in all and by crate (the workspace's
folders: server, office…). With --base (the same report for the base branch's
code, which was checked out at --base-root), how that changed: whether the
pull request raises or lowers the coverage. With --diff (git diff --unified=0
from the base branch), how much of the code the pull request adds or changes
the tests run, and where they don't.

Lines are those with code in them (not comments, blank lines or bare
declarations). The totals count them as llvm-cov does, like the HTML report: a
line once for each function with code on it, so a line that holds a closure
counts twice. A generic function counts once, however many types it's
compiled for. The changed lines are counted once each: one runs when any of
its code does. The whole report, down to each line, is the run's
coverage-report artifact.
"""
import argparse
import os
import re
from pathlib import Path

MAX_FILES = 10  # files listed with changed lines the tests don't run


def cell(text):
    """Text that is safe inside a markdown table cell."""
    text = " ".join(str(text).split())
    return text.replace("|", "\\|").replace("<", "&lt;").replace(">", "&gt;").replace("`", "'")


def percent(covered, total):
    return 100.0 * covered / total if total else None


def share(covered, total):
    """'57.3% (908 of 1,586)', or '–' when there's nothing to count."""
    return f"{100.0 * covered / total:.1f}% ({covered:,} of {total:,})" if total else "–"


def change(now, before):
    """'+0.4', '−0.3' or '0.0' percentage points, or '–' without both."""
    if now is None or before is None:
        return "–"
    points = round(now - before, 1)
    if points == 0:
        return "0.0"
    return f"+{points:.1f}" if points > 0 else f"−{-points:.1f}"


def add(a, b):
    return (a[0] + b[0], a[1] + b[1])


class Report:
    """An LCOV report, by source file (its path from the root): llvm-cov's counts of
    its lines and functions, and whether each line ran."""

    def __init__(self, path, root):
        root = os.path.normpath(os.path.realpath(root)) + os.sep
        self.files = {}  # path from the root → {line number: whether it ran}
        self.counts = {}  # path from the root → {"LH": lines run, "LF": lines, "FNH", "FNF"}
        path_in_root = None
        for line in Path(path).read_text(encoding="utf-8", errors="replace").splitlines():
            key, _, value = line.partition(":")
            if key == "SF":
                # Only the workspace's own files: cargo-llvm-cov leaves out the
                # dependencies' and the standard library's already. Paths are
                # absolute, or relative to the workspace.
                source = os.path.normpath(os.path.join(root, value))
                path_in_root = source[len(root):] if source.startswith(root) else None
                if path_in_root is not None:
                    self.files.setdefault(path_in_root, {})
                    self.counts.setdefault(path_in_root, {})
            elif path_in_root is None:
                continue
            elif key == "DA":
                number, count = value.split(",")[:2]
                lines = self.files[path_in_root]
                lines[int(number)] = lines.get(int(number), False) or int(count) > 0
            elif key in ("LH", "LF", "FNH", "FNF"):
                counts = self.counts[path_in_root]
                counts[key] = counts.get(key, 0) + int(value)
            elif key == "end_of_record":
                path_in_root = None

    def crates(self):
        """{crate folder: ((lines run, lines), (functions run, functions))}, from the paths."""
        crates = {}
        for path, lines in self.files.items():
            crate = path.split(os.sep, 1)[0] if os.sep in path else "(top level)"
            counts = self.counts.get(path, {})
            # Without llvm-cov's counts, each line with code once.
            file_lines = (counts["LH"], counts["LF"]) if "LF" in counts else (sum(lines.values()), len(lines))
            file_functions = (counts.get("FNH", 0), counts.get("FNF", 0))
            lines_now, functions_now = crates.get(crate, ((0, 0), (0, 0)))
            crates[crate] = (add(lines_now, file_lines), add(functions_now, file_functions))
        return crates

    def totals(self):
        lines, functions = (0, 0), (0, 0)
        for crate_lines, crate_functions in self.crates().values():
            lines, functions = add(lines, crate_lines), add(functions, crate_functions)
        return lines, functions


def changed_lines(diff_text):
    """The lines a unified diff (--unified=0) adds or changes, by file: {path: {line numbers}}."""
    changed = {}
    path = None
    for line in diff_text.splitlines():
        if line.startswith("+++ "):
            target = line[4:].strip()
            path = target[2:] if target.startswith("b/") else None  # /dev/null: a deleted file
            continue
        match = re.match(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@", line)
        if match and path:
            start, count = int(match.group(1)), int(match.group(2) or 1)
            changed.setdefault(path, set()).update(range(start, start + count))
    return changed


def changed_coverage(report, diff_text):
    """(lines that ran, lines with code) of what the diff changes, and by file, the most not run first."""
    by_file = []
    for path, numbers in changed_lines(diff_text).items():
        lines = report.files.get(path.replace("/", os.sep), {})
        code = [n for n in numbers if n in lines]
        if code:
            by_file.append((path, sum(lines[n] for n in code), len(code)))
    by_file.sort(key=lambda f: (f[1] - f[2], f[0]))
    return sum(f[1] for f in by_file), sum(f[2] for f in by_file), by_file


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("report", help="cargo llvm-cov --lcov's report")
    parser.add_argument("--root", default=".", help="the workspace the report is of (default: here)")
    parser.add_argument("--base", help="the base branch's report, to compare with")
    parser.add_argument("--base-root", help="where the base branch's code was (default: --root)")
    parser.add_argument("--base-name", help="the base branch, as shown")
    parser.add_argument("--diff", help="the pull request's changes: git diff --unified=0")
    args = parser.parse_args()

    now = Report(args.report, args.root)
    base = None
    if args.base and Path(args.base).is_file():
        base = Report(args.base, args.base_root or args.root)
    where = f"`{cell(args.base_name or 'the base branch')}`"

    print("## Code coverage")
    print()
    lines, functions = now.totals()
    if not lines[1]:
        print("No coverage was recorded.")
        return
    total = percent(*lines)
    headline = (
        f"The tests run **{total:.1f}%** of the code's lines ({lines[0]:,} of {lines[1]:,}) "
        f"and {percent(*functions) or 0:.1f}% of its functions"
    )
    compare = base is not None and bool(base.totals()[0][1])
    if compare:
        before = percent(*base.totals()[0])
        points = round(total - before, 1)
        if points > 0:
            headline += f": 📈 up {points:.1f} points from {where} ({before:.1f}%)."
        elif points < 0:
            headline += f": 📉 down {-points:.1f} points from {where} ({before:.1f}%)."
        else:
            headline += f", the same as {where}."
    elif args.base_name:
        headline += f". ({where} has no coverage to compare with.)"
    else:
        headline += "."
    print(headline)

    by_file = []
    if args.diff:
        ran, code, by_file = changed_coverage(now, Path(args.diff).read_text(encoding="utf-8", errors="replace"))
        print()
        if code:
            print(f"Of the lines this pull request adds or changes, the tests run **{100.0 * ran / code:.1f}%** ({ran:,} of {code:,}).")
        else:
            print("This pull request adds or changes no lines with code in them.")

    before_by_crate = base.crates() if compare else {}
    print()
    print("| Crate | Lines run | Functions run |" + (f" vs {where} |" if compare else ""))
    print("| --- | --- | --- |" + (" --- |" if compare else ""))
    for name, (crate_lines, crate_functions) in sorted(now.crates().items(), key=lambda c: (-c[1][0][1], c[0])):  # biggest first
        row = f"| {cell(name)} | {share(*crate_lines)} | {share(*crate_functions)} |"
        if compare:
            old = before_by_crate.get(name)
            row += f" {change(percent(*crate_lines), percent(*old[0])) if old else 'new'} |"
        print(row)
    last = f"| **All** | **{share(*lines)}** | **{share(*functions)}** |"
    if compare:
        last += f" **{change(total, percent(*base.totals()[0]))}** |"
    print(last)

    missed = [f for f in by_file if f[1] < f[2]]
    if missed:
        print()
        print("Changed lines the tests don't run, by file:")
        print()
        print("| File | Changed lines run |")
        print("| --- | --- |")
        for path, ran_in_file, code_in_file in missed[:MAX_FILES]:
            print(f"| {cell(path)} | {ran_in_file:,} of {code_in_file:,} |")
        if len(missed) > MAX_FILES:
            print()
            print(f"…and {len(missed) - MAX_FILES} more files.")


if __name__ == "__main__":
    main()
