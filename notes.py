#!/usr/bin/env python3
"""Prints what CHANGELOG.md says about a version that is ready: one heading such as
"## 0.1.0, 2027-01-31" with text below it.

Usage: notes.py VERSION [FILE], or notes.py --test"""

import os
import re
import sys
from datetime import date


def notes(text, version):
    parts = re.split(r"^## (.*)$", text, flags=re.M)[1:]
    found = [(heading, body.strip()) for heading, body in zip(parts[::2], parts[1::2])
             if heading.split(",")[0].strip() == version]
    if len(found) != 1:
        raise ValueError(f"the changelog has {len(found)} headings for {version}, not one")
    heading, body = found[0]
    try:
        date.fromisoformat(heading.partition(", ")[2])
    except ValueError:
        raise ValueError(f'the heading has to be "## {version}, YYYY-MM-DD", not "## {heading}"') from None
    if not body:
        raise ValueError(f"the changelog says nothing about {version}")
    return body


def test():
    text = "# Changelog\n\nAll.\n\n## 0.1.10, 2027-03-01\n\nTen.\n\n## 0.1.1, 2027-02-01\n\nOne.\n\n### More\n\nEnd.\n\n"
    assert notes(text, "0.1.1") == "One.\n\n### More\n\nEnd." and notes(text, "0.1.10") == "Ten."
    wrong = {
        "no heading": (text, "0.1.2"), "only the start": (text, "0.1"), "a dot is no other sign": (text, "0.1x1"),
        "not released": ("## 0.2.0, not released yet\n\nText.\n", "0.2.0"), "no date": ("## 0.2.0\n\nText.\n", "0.2.0"),
        "no such day": ("## 0.2.0, 2027-02-30\n\nText.\n", "0.2.0"), "no text": ("## 0.2.0, 2027-02-01\n\n## 0.1.1, 2027-02-01\n\nOne.\n", "0.2.0"),
        "twice": (text + text, "0.1.1"),
    }
    for name, arguments in wrong.items():
        try:
            notes(*arguments)
        except ValueError as error:
            print(f"{name}: {error}")
        else:
            raise SystemExit(f"{name}: no error")


if sys.argv[1] == "--test":
    test()
else:
    path = sys.argv[2] if len(sys.argv) > 2 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "CHANGELOG.md")
    with open(path) as file:
        try:
            print(notes(file.read(), sys.argv[1]))
        except ValueError as error:
            raise SystemExit(f"Not ready for a release: {error}")
