#!/usr/bin/env python3
"""Move CHANGELOG.md's Unreleased entries that a release has under its version.

    changelog_cut.py VERSION DATE --released FILE [--changelog CHANGELOG.md]

FILE is CHANGELOG.md at the released commit. Its Unreleased section becomes `## [VERSION] - DATE`, word for
word. What main has under Unreleased beyond that was merged after the released commit and stays there
(`release-plan changelog cut` moves it too: it doesn't know the commit).

An entry that main changed after the release stays under Unreleased as main has it, next to its released
wording under the version. The script can't tell which part is new, so it warns.
"""
import argparse
import re
import sys
from pathlib import Path

UNRELEASED = "## [Unreleased]"


def split(text):
    """The text up to the Unreleased heading, that section's lines, and the text from the next version on."""
    lines = text.splitlines()
    if UNRELEASED not in lines:
        raise ValueError(f"no '{UNRELEASED}' heading")
    start = lines.index(UNRELEASED)
    end = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")), len(lines))
    return lines[:start], lines[start + 1 : end], lines[end:]


def entries(section):
    """The section's (heading, entry) pairs: an entry is a `- ` bullet with the lines below that belong to it."""
    found, heading, entry = [], "", None
    for line in section:
        if line.startswith("### "):
            heading, entry = line, None
        elif line.startswith("- ") or (entry is None and line.strip()):
            entry = [line]
            found.append((heading, entry))
        elif entry is not None:
            entry.append(line)
    return [(heading, "\n".join(entry).rstrip()) for heading, entry in found]


def render(pairs):
    """The pairs as lines, each heading once, in the order they come."""
    lines, last = [], ""
    for heading, entry in pairs:
        if heading != last:
            lines += ["", heading, ""]
            last = heading
        elif not lines:
            lines.append("")
        lines += entry.splitlines()
    return lines


def cut(main, released, version, date):
    """main's changelog after the cut, and the released entries that main no longer has as they were."""
    head, section, rest = split(main)
    if any(line.startswith(f"## [{version}]") for line in rest):
        return main, []
    in_release = entries(split(released)[1])
    if not in_release:
        return main, []
    now = entries(section)
    later = [pair for pair in now if pair not in in_release]
    changed = [entry for heading, entry in in_release if (heading, entry) not in now]
    lines = head + [UNRELEASED] + render(later) + ["", f"## [{version}] - {date}"] + render(in_release)
    if rest:
        lines += [""] + rest
    return "\n".join(lines) + "\n", changed


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("version")
    parser.add_argument("date")
    parser.add_argument("--released", type=Path, required=True)
    parser.add_argument("--changelog", type=Path, default=Path("CHANGELOG.md"))
    args = parser.parse_args()
    if not re.fullmatch(r"\d{4}-\d{2}-\d{2}", args.date):
        parser.error(f"DATE is YYYY-MM-DD, not {args.date}")
    try:
        text, changed = cut(
            args.changelog.read_text(encoding="utf-8"),
            args.released.read_text(encoding="utf-8"),
            args.version,
            args.date,
        )
    except ValueError as error:
        sys.exit(f"::error::changelog: {error}")
    args.changelog.write_text(text, encoding="utf-8")
    for entry in changed:
        print(
            f"::warning file=CHANGELOG.md::main changed or removed this entry after v{args.version}; if Unreleased "
            f"has it too, leave only what is new there: {entry.splitlines()[0][:120]}"
        )


if __name__ == "__main__":
    main()
