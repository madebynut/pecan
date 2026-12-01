"""Print the CHANGELOG.md section of one version, for the GitHub release notes.

Usage: python scripts/release-notes.py 1.0.0
Prints nothing when the changelog has no section for that version.
"""
from pathlib import Path
import re
import sys

version = sys.argv[1].removeprefix("v")
changelog = Path(__file__).resolve().parent.parent / "CHANGELOG.md"
heading = re.compile(r"^## \[(?P<version>[^\]]+)\]")
section, capturing = [], False
for line in changelog.read_text(encoding="utf-8").splitlines():
    match = heading.match(line)
    if match:
        if capturing:
            break
        capturing = match["version"] == version
        continue
    # Link reference definitions at the end belong to no section.
    if capturing and not re.match(r"^\[[^\]]+\]: ", line):
        section.append(line)
notes = "\n".join(section).strip()
if notes:
    print(notes)
