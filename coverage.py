#!/usr/bin/env python3
"""How much of the code is tested and proven, as images for the README.

Usage: coverage.py LCOV OUT   writes tests.svg and proofs.svg to the folder OUT
       coverage.py test

LCOV is from cargo llvm-cov. It has the lines that end up in the programs, so nothing that only the
proofs use. Lines of tests do not count.
Tests: the lines of agent, core and server that `cargo test` runs.
Proofs: the lines of core/ in functions that Verus checks. This only counts them, so it is right only if
./verify.sh passes."""

import glob
import os
import re
import sys

# what could make Verus accept something without a proof, other than external_body, which is counted
UNKNOWN = (r"\b(?:assume|admit|axiom|assume_\w+|exec_allows_no_decreases\w*)\b"
           r"|\bverifier\s*(?:::|\()\s*external(?!_body)")
WORDS = r"(?:pub(?:\([^)]*\))?\s+|open\s+|closed\s+|broadcast\s+|uninterp\s+|exec\s+|const\s+|async\s+|unsafe\s+|spec(?:\([^)]*\))?\s+|proof\s+)*"


def blanked(code):
    """Without comments and texts, and everything else still at its place."""
    pattern = r'//[^\n]*|/\*.*?\*/|\bb?r(#*)".*?"\1|"(?:\\.|[^"\\])*"|\'(?:\\.[^\']*|[^\\\'])\''
    return re.sub(pattern, lambda m: re.sub(r"[^\n]", " ", m[0]), code, flags=re.S)


def end_of(code, start):
    """Where the bracket closes that opens first after this."""
    depth = 0
    for i in range(code.index("{", start), len(code)):
        depth += (code[i] == "{") - (code[i] == "}")
        if depth == 0:
            return i
    raise ValueError("a bracket does not close")


def functions(code):
    """The functions that run: their line, their name, and if Verus proves them."""
    code = blanked(code)
    if unknown := re.search(UNKNOWN, code):
        raise ValueError(f"{unknown[0]!r} is not known here, so the proven functions cannot be counted")
    spans = {name: [(m.start(), end_of(code, m.start())) for m in re.finditer(pattern, code)]
             for name, pattern in [("proven", r"\bverus!\s*\{"), ("test", r"#\[cfg\(test\)\]\s*mod\b")]}
    inside = lambda name, at: any(start < at < end for start, end in spans[name])
    found = []
    for match in re.finditer(rf"((?:#\[[^\]]*\]\s*)*)({WORDS})\bfn\s+(\w+)", code):
        attributes, words, name = match.groups()
        if re.search(r"\bproof\b", words) and "external_body" in attributes:
            raise ValueError(f"{name} is assumed, so the functions that use it are not proven")
        if re.search(r"\b(?:spec|proof)\b", words) or inside("test", match.start(3)):
            continue
        is_proven = inside("proven", match.start(3)) and "external_body" not in attributes
        found.append((code.count("\n", 0, match.start(3)) + 1, name, is_proven))
    return found


def proven_lines(code, lines):
    """A line belongs to the last function that starts before it."""
    starts = functions(code)
    return sum(next((is_proven for start, _, is_proven in reversed(starts) if start <= line), False) for line in lines)


def lines_of(lcov, read):
    """For each file, its lines without the tests, and if they ran."""
    files = {}
    for part in lcov.split("end_of_record"):
        path = re.search(r"^SF:(.*)$", part, re.M)
        if not path or path[1].endswith("_tests.rs"):
            continue
        # tests are at the end of a file, or in one of their own
        before, found, _ = read(path[1]).partition("#[cfg(test)]\nmod tests {")
        last = before.count("\n") if found else float("inf")
        counts = re.findall(r"^DA:(\d+),(\d+)", part, re.M)
        files[path[1]] = {int(line): count != "0" for line, count in counts if int(line) <= last}
    return files


def measure(lcov, read, sources):
    """Of the tests and of the proofs: the lines that they cover, and all."""
    # files with nothing but proofs are not in the coverage
    for path in sources:
        try:
            functions(read(path))
        except ValueError as error:
            raise ValueError(f"{path}: {error}") from error
    files = lines_of(lcov, read)
    core = {path: lines for path, lines in files.items() if re.search(r"(?:^|/)core/src/", path)}
    if not set(core) <= set(sources):
        raise ValueError("there are files of core/ that were not checked")
    size = lambda files: sum(map(len, files.values()))
    if not size(core) or size(core) == size(files):
        raise ValueError("the coverage has to be of agent, core and server")
    proven = {path: proven_lines(read(path), lines) for path, lines in core.items()}
    for path, count in proven.items():
        print(f"{path}: {count} of {len(core[path])} lines proven")
    print(f"{100 * sum(proven.values()) / size(files):.1f}% of all lines proven")
    tested = sum(sum(lines.values()) for lines in files.values())
    return (tested, size(files)), (sum(proven.values()), size(core))


def badge(label, ran, total):
    share = 100 * ran // total
    color = "#1a7f37" if share >= 80 else "#8a6100" if share >= 60 else "#b42318"
    text = f"{share}%"
    left, right = 12 + round(6.2 * len(label)), 17 + 7 * len(text)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="{left + right}" height="20" role="img" aria-label="{label}: {text}">
<title>{label}: {text} ({ran} of {total} lines)</title>
<clipPath id="r"><rect width="{left + right}" height="20" rx="3"/></clipPath>
<g clip-path="url(#r)"><rect width="{left}" height="20" fill="#444c56"/><rect x="{left}" width="{right}" height="20" fill="{color}"/></g>
<g fill="#fff" text-anchor="middle" font-family="Verdana,DejaVu Sans,sans-serif" font-size="11">
<text x="{left / 2}" y="14" textLength="{left - 12}">{label}</text><text x="{left + right / 2}" y="14" textLength="{right - 12}">{text}</text>
</g></svg>
"""


def read(path):
    with open(path) as file:
        return file.read()


def test():
    code = '''fn outside() { "fn no() {" } // fn no()
verus! {
pub open spec fn model(a: int) -> int { a }
proof fn lemma() { }
pub closed spec(checked) fn other() -> char { '{' }
pub(crate) fn proven(a: &[u8]) -> (b: u32) ensures b > 0 { 1 }
/// }
#[inline]
#[verifier::external_body]
fn trusted() { r#"}"# }
impl A { #[verifier::rlimit(60)] pub fn method<'a>(&'a self) { loop { } } }
} // verus!
fn after() {}
#[cfg(test)]
mod tests { #[test] fn a_test() {} }
'''
    found = [(1, "outside", False), (6, "proven", True), (10, "trusted", False), (11, "method", True), (13, "after", False)]
    assert functions(code) == found, functions(code)
    assert proven_lines(code, [1, 6, 7, 10, 11, 13]) == 3
    for wrong in ["assume(false);", "admit();", "assume_specification[f]", "pub assume_specification<'a>[ String::as_str ]",
                  "assume_specification<T>[ f::<T> ]", "#[verifier::external]", "#[verifier(external)] fn g() { }",
                  "axiom fn g() ensures false;", "#[verifier::external_body] proof fn g() { }", "#[verifier::assume_termination]"]:
        try:
            functions("verus! { fn f() { } " + wrong + " }")
        except ValueError:
            continue
        raise SystemExit(f"{wrong} was not seen")
    files = {"/x/agent/src/a.rs": "fn a() {\n}\n\n#[cfg(test)]\nmod tests {\n  fn b() {}\n}\n", "/x/a_tests.rs": "",
             "/x/core/src/c.rs": code}
    lcov = ("SF:/x/agent/src/a.rs\nDA:1,5\nDA:2,0\nDA:6,1\nend_of_record\nSF:/x/a_tests.rs\nDA:1,1\nend_of_record\n"
            "SF:/x/core/src/c.rs\nDA:1,10\nDA:6,0\nDA:11,3\nDA:15,1\nend_of_record\n")
    core = ["/x/core/src/c.rs"]
    assert measure(lcov, files.get, core) == ((3, 5), (2, 3))
    files["/x/core/src/proofs.rs"] = "verus! { pub proof fn lemma() ensures false { assume(false); } }"
    for sources in [core + ["/x/core/src/proofs.rs"], []]:
        try:
            measure(lcov, files.get, sources)
        except ValueError:
            continue
        raise SystemExit(f"{sources} was accepted")
    assert "99%" in badge("x", 999, 1000) and "100%" in badge("x", 7, 7)


def main(lcov, out):
    tests, proofs = measure(read(lcov), read, glob.glob(f"{os.path.dirname(os.path.abspath(__file__))}/core/**/*.rs", recursive=True))
    os.makedirs(out, exist_ok=True)
    for name, label, (covered, total) in [("tests", "test coverage", tests), ("proofs", "proof coverage of core", proofs)]:
        print(f"{label}: {covered} of {total} lines, {100 * covered / total:.1f}%")
        with open(f"{out}/{name}.svg", "w") as file:
            file.write(badge(label, covered, total))


if __name__ == "__main__":
    if sys.argv[1:] == ["test"]:
        test()
    elif len(sys.argv) == 3:
        main(*sys.argv[1:])
    else:
        raise SystemExit(__doc__)
