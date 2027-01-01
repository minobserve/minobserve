#!/usr/bin/env python3
"""The version of a release, and what CHANGELOG.md says about it.

Usage: version.py notes VERSION [FILE]   prints the notes, or fails if the version is not ready
       version.py prepare VERSION        sets the version, and the date in the changelog
       version.py due COMMIT             fails unless a release became ready since this commit
       version.py test

A section has a heading such as "## 0.1.0, 2027-01-31", or "## 0.1.0, not released yet". A trial such as
0.1.0-rc.1 uses the section of 0.1.0 while that is not released yet."""

import os
import re
import subprocess
import sys
import tempfile
from datetime import date, datetime, timezone

OPEN = "not released yet"
PARTS = ["agent", "core", "server", "web"]
LOCKS = {"Cargo.lock": ["agent", "core", "server"], "web/Cargo.lock": ["web"]}


def order(version):
    """A trial comes before its version."""
    match = re.fullmatch(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-rc\.([1-9]\d*))?", version, re.ASCII)
    if not match:
        raise ValueError(f'"{version}" is not a version such as 0.1.0 or 0.1.0-rc.1')
    *numbers, trial = match.groups()
    return [*map(int, numbers), float("inf") if trial is None else int(trial)]


def notes(text, version):
    order(version)
    section, _, trial = version.partition("-")
    parts = re.split(r"^## (.*)$", text, flags=re.M)[1:]
    found = [(heading, body.strip()) for heading, body in zip(parts[::2], parts[1::2])
             if heading.split(",")[0].strip() == section]
    if len(found) != 1:
        raise ValueError(f"the changelog has {len(found)} headings for {section}, not one")
    heading, body = found[0]
    when = heading.partition(", ")[2]
    if trial and when != OPEN:
        raise ValueError(f'{version} needs the heading "## {section}, {OPEN}", not "## {heading}"')
    if not trial:
        try:
            date.fromisoformat(when)
        except ValueError:
            raise ValueError(f'the heading has to be "## {version}, YYYY-MM-DD", not "## {heading}"') from None
    if not body:
        raise ValueError(f"the changelog says nothing about {section}")
    return body


def version_in(cargo):
    return re.search(r'^version = "(.*)"$', cargo, re.M)[1]


def replaced(text, old, new, name):
    if text.count(old) != 1:
        raise ValueError(f"{name} has {text.count(old)} times {old!r}, not once")
    return text.replace(old, new)


def read(path):
    with open(path) as file:
        return file.read()


def git(*arguments):
    return subprocess.run(["git", *arguments], check=True, capture_output=True, text=True).stdout


def check_next(before, text, version):
    """A release that is ready may still wait for its approval, without a tag."""
    try:
        notes(text, before)
    except ValueError:
        return
    if order(version) <= order(before):
        raise ValueError(f"{version} has to be higher than {before}, which was ready before")


def prepare(version, released, today):
    """Changes nothing if something is wrong."""
    late = [tag for tag in released if order(tag) >= order(version)]
    if late:
        raise ValueError(f"{version} has to be higher than {max(late, key=order)}, which has a tag")
    check_next(version_in(read("server/Cargo.toml")), read("CHANGELOG.md"), version)
    files = {}
    for part in PARTS:
        text = read(f"{part}/Cargo.toml")
        files[f"{part}/Cargo.toml"] = replaced(text, f'\nversion = "{version_in(text)}"\n', f'\nversion = "{version}"\n', part)
    for lock, parts in LOCKS.items():
        text = read(lock)
        for part in parts:
            old = f'name = "minobserve-{part}"\nversion = "{version_in(read(f"{part}/Cargo.toml"))}"\n'
            text = replaced(text, old, f'name = "minobserve-{part}"\nversion = "{version}"\n', lock)
        files[lock] = text
    text = read("CHANGELOG.md")
    if "-" not in version:
        text = replaced(text, f"\n## {version}, {OPEN}\n", f"\n## {version}, {today}\n", "CHANGELOG.md")
        files["CHANGELOG.md"] = text
    notes(text, version)
    for path, text in files.items():
        with open(path, "w") as file:
            file.write(text)


def due(before, after):
    """Each is the version and the changelog of a commit. Later commits do not release it again."""
    body = notes(after[1], after[0])
    check_next(*before, after[0])
    return body


def fails(name, function, *arguments):
    try:
        function(*arguments)
    except ValueError as error:
        print(f"{name}: {error}")
    else:
        raise SystemExit(f"{name}: no error")


def test():
    text = "# Changelog\n\nAll.\n\n## 0.1.10, 2027-03-01\n\nTen.\n\n## 0.1.1, 2027-02-01\n\nOne.\n\n### More\n\nEnd.\n\n"
    assert notes(text, "0.1.1") == "One.\n\n### More\n\nEnd." and notes(text, "0.1.10") == "Ten."
    opened = text.replace("## 0.1.10", f"## 0.2.0, {OPEN}\n\nText.\n\n## 0.1.10")
    dated = opened.replace(OPEN, "2027-04-01")
    assert notes(opened, "0.2.0-rc.1") == notes(dated, "0.2.0") == "Text."
    for name, *arguments in [
        ("no heading", text, "0.1.2"), ("only the start", text, "0.1"), ("a dot is no other sign", text, "0.1x1"),
        ("not released", opened, "0.2.0"), ("no date", "## 0.2.0\n\nText.\n", "0.2.0"),
        ("no such day", "## 0.2.0, 2027-02-30\n\nText.\n", "0.2.0"),
        ("no text", "## 0.2.0, 2027-02-01\n\n## 0.1.1, 2027-02-01\n\nOne.\n", "0.2.0"),
        ("twice", text + text, "0.1.1"), ("a trial after the release", dated, "0.2.0-rc.2"),
    ]:
        fails(name, notes, *arguments)

    versions = ["0.1.9", "0.1.10-rc.2", "0.1.10-rc.10", "0.1.10", "0.2.0-rc.1", "0.2.0", "1.0.0"]
    assert sorted(reversed(versions), key=order) == versions
    for wrong in ["", "v0.1.0", "0.1.0-rc", "0.1.0-beta.1", "0.01.0", "0.1.0\n", "0.1.0;ls"]:
        fails(f"version {wrong!r}", order, wrong)

    assert due(("0.1.10", opened), ("0.2.0-rc.1", opened)) == "Text."
    assert due(("0.2.0-rc.1", opened), ("0.2.0", dated)) == "Text."
    # the first release, for which the version can already be there
    assert due(("0.2.0", opened), ("0.2.0", dated)) == "Text."
    fails("still not ready", due, ("0.2.0", opened), ("0.2.0", opened + "\n"))
    fails("a later commit", due, ("0.2.0", dated), ("0.2.0", dated + "More.\n"))
    fails("an earlier trial", due, ("0.2.0-rc.2", opened), ("0.2.0-rc.1", opened))
    fails("after a trial", due, ("0.2.0-rc.1", opened), ("0.2.0-rc.1", opened + "More.\n"))

    here = {path: read(path) for path in [*(f"{part}/Cargo.toml" for part in PARTS), *LOCKS, "CHANGELOG.md"]}
    here["CHANGELOG.md"] = f"# Changelog\n\n## 7.0.0, {OPEN}\n\nText.\n"
    with tempfile.TemporaryDirectory() as folder:
        os.chdir(folder)
        for path, text in here.items():
            os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
            with open(path, "w") as file:
                file.write(text)
        fails("has a tag", prepare, "7.0.0-rc.1", ["6.0.0", "7.0.0-rc.1"], "2027-04-01")
        fails("another version in the changelog", prepare, "8.0.0", [], "2027-04-01")
        assert all(read(path) == text for path, text in here.items()), "a failed run changed a file"
        for version in ["7.0.0-rc.2", "7.0.0"]:
            prepare(version, ["6.0.0"], "2027-04-01")
            assert all(version_in(read(f"{part}/Cargo.toml")) == version for part in PARTS)
            fails("lower, without a tag", prepare, "7.0.0-rc.1", [], "2027-04-01")
            for lock, parts in LOCKS.items():
                now = read(lock).splitlines()
                changed = [line for line, was in zip(now, here[lock].splitlines(), strict=True) if line != was]
                assert changed == [f'version = "{version}"'] * len(parts), changed
        assert read("CHANGELOG.md") == "# Changelog\n\n## 7.0.0, 2027-04-01\n\nText.\n"


def main(command, *arguments):
    if command == "test":
        test()
    elif command == "notes":
        version, *path = arguments
        print(notes(read(*path or ["CHANGELOG.md"]), version))
    elif command == "prepare":
        released = [tag[1:] for tag in git("tag", "--list", "v[0-9]*").split()]
        prepare(*arguments, released, datetime.now(timezone.utc).date())
    elif command == "due":
        then = [git("show", f"{arguments[0]}:{path}") for path in ("server/Cargo.toml", "CHANGELOG.md")]
        print(due((version_in(then[0]), then[1]), (version_in(read("server/Cargo.toml")), read("CHANGELOG.md"))))
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    os.chdir(os.path.dirname(os.path.abspath(__file__)))
    try:
        main(*sys.argv[1:] or ["help"])
    except ValueError as error:
        raise SystemExit(f"Not ready for a release: {error}")
