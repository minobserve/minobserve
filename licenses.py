#!/usr/bin/env python3
"""Writes what a program contains: the licence texts of all Rust packages in it, and a list of them
in the format of CycloneDX.

Usage: licenses.py agent|server TARGET TEXTS LIST [FEATURES]"""

import glob
import json
import os
import re
import subprocess
import sys

part, target, texts_path, list_path = sys.argv[1:5]
features = sys.argv[5] if len(sys.argv) > 5 else ""
root = os.path.dirname(os.path.abspath(__file__))
IS_LICENSE = re.compile(r"(?i)(un)?licen[cs]e|copying|copyright|notice")
IS_CODE = re.compile(r"(?i)\.(rs|py|sh|pl|c|h|js|toml|json|ya?ml|in)$")

MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""


def packages(directory, name, target, features=""):
    """All that the package needs when it runs, so neither its tests nor its build scripts."""
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target]
    command += ["--features", features] if features else []
    data = json.loads(subprocess.check_output(command, cwd=directory))
    known = {package["id"]: package for package in data["packages"]}
    nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
    todo = [id for id, package in known.items() if package["name"] == name]
    seen = set(todo)
    while todo:
        for needed in nodes[todo.pop()]["deps"]:
            is_normal = any(kind["kind"] is None for kind in needed["dep_kinds"])
            if is_normal and needed["pkg"] not in seen:
                seen.add(needed["pkg"])
                todo.append(needed["pkg"])
    return [known[id] for id in seen if known[id]["source"]]


def read(path):
    with open(path, errors="replace") as file:
        return file.read().replace("\r\n", "\n").strip()


def texts_of(package):
    """The files that come with the package, also those of C code in it."""
    directory = os.path.dirname(package["manifest_path"])
    files = [path for path in glob.glob(f"{directory}/**", recursive=True)
             if IS_LICENSE.search(os.path.basename(path)) and not IS_CODE.search(path) and os.path.isfile(path)]
    # packages with C code under this licence also have another one to choose
    found = [text for text in map(read, sorted(files)) if text and "GNU GENERAL PUBLIC LICENSE" not in text[:200]]
    license = package["license"] or ""
    if found:
        return found
    if "Apache-2.0" in license:
        return [APACHE]
    if "MIT" in license:
        authors = ", ".join(re.sub(r" *<.*?>", "", author) for author in package["authors"])
        return [f"MIT License\n\nCopyright (c) {authors or 'the authors of ' + package['name']}\n\n{MIT}"]
    raise SystemExit(f"{package['name']} {package['version']} has no licence text, only: {license}")


all_packages = packages(root, f"minobserve-{part}", target, features)
if part == "server":
    all_packages += packages(f"{root}/web", "minobserve-web", "wasm32-unknown-unknown")
all_packages = {(package["name"], package["version"]): package for package in all_packages}
all_packages = [package for _, package in sorted(all_packages.items())]

sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True, cwd=root).strip()
APACHE = read(f"{sysroot}/share/doc/rust/licenses/Apache-2.0.txt")
users = {f"Copyright (c) 2005-2020 Rich Felker, et al.\n\n{MIT}": ["musl, the C library"]}
for text in (APACHE, read(f"{sysroot}/share/doc/rust/licenses/MIT.txt")):
    users[text] = ["the standard library of Rust (https://github.com/rust-lang/rust)"]
for package in all_packages:
    for text in texts_of(package):
        names = users.setdefault(text, [])
        name = f"{package['name']} {package['version']}"
        if name not in names:
            names.append(name)

line = "=" * 100
with open(texts_path, "w") as out:
    out.write(f"minobserve-{part} has the licence in the file LICENSE. It contains these packages of others.\n")
    for package in all_packages:
        source = package["repository"] or f"https://crates.io/crates/{package['name']}"
        out.write(f"\n{package['name']} {package['version']}: {package['license']}, {source}")
    out.write("\n")
    for text, names in users.items():
        out.write(f"\n{line}\n{', '.join(names)}\n{line}\n\n{text}\n")

components = [{
    "type": "library", "name": package["name"], "version": package["version"],
    "purl": f"pkg:cargo/{package['name']}@{package['version']}",
    "licenses": [{"expression": package["license"].replace("/", " OR ")}] if package["license"] else [],
} for package in all_packages]
with open(f"{root}/{part}/Cargo.toml") as file:
    version = re.search(r'^version = "(.*)"', file.read(), re.M)[1]
with open(list_path, "w") as out:
    program = {"type": "application", "name": f"minobserve-{part}", "version": version}
    json.dump({"bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1, "metadata": {"component": program},
               "components": components}, out, indent=1)
print(f"{len(all_packages)} packages, {len(users)} different texts")
