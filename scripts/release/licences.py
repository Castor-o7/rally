#!/usr/bin/env python3
"""Writes the licences of everything linked into some of a workspace's programs (RAL-274).

usage: licences.py <out-file> --source <url> --agpl <text> [--also <name>=<text>]... <package>...

Run in the workspace. For each crate the programs link to: its name, version, licence and where it came from, then the
licence files it was published with. For one published without, the text from its own repository, kept in licences/ here as
<crate>-<version>.txt. Without that either, it's listed by its declared licence, and the standard AGPL, Apache and MIT
texts are at the end. It fails on a crate that declares no licence, and on one with no text that can't be had under the
Apache License or the AGPL alone. The others, such as MIT and BSD, ask for their authors' copyright line, which a
standard text can't give.
Rust's standard library is in every program too: its notices go beside <out-file>, as LICENSES.rust-library.html.
"""
import argparse
import json
import pathlib
import re
import shutil
import subprocess
import sys

MIT = """\
Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""

ap = argparse.ArgumentParser()
ap.add_argument("out")
ap.add_argument("--source", required=True)
ap.add_argument("--agpl", required=True)
ap.add_argument("--also", action="append", default=[])
ap.add_argument("package", nargs="+")
args = ap.parse_args()


def cargo(*what):
    return subprocess.run(["cargo", *what], check=True, capture_output=True, text=True).stdout


host = next(l.split()[1] for l in subprocess.run(["rustc", "-vV"], check=True, capture_output=True, text=True).stdout.splitlines() if l.startswith("host:"))
# What's linked: not what only ran at build time.
picked = [x for name in args.package for x in ("-p", name)]
tree = cargo("tree", "--locked", *picked, "-e", "normal", "--target", host, "--prefix", "none", "-f", "{p}")
linked = set()
for line in tree.splitlines():
    if m := re.match(r"(\S+) v(\S+)", line):
        if "(proc-macro)" not in line:
            linked.add((m[1], m[2]))



def standard_text_is_enough(licence):
    """Whether a declared licence, such as "MIT OR Apache-2.0", can be met by the Apache or AGPL text alone."""
    words = re.findall(r"[()]|[^\s()/]+|/", licence)

    def either():
        met = both()
        while words and words[0] in ("OR", "/"):
            words.pop(0)
            met = both() or met
        return met

    def both():
        met = one()
        while words and words[0] == "AND":
            words.pop(0)
            met = one() and met
        return met

    def one():
        word = words.pop(0)
        if word == "(":
            met = either()
            words.pop(0)
            return met
        if words and words[0] == "WITH":
            # An exception has a text of its own, which isn't here.
            del words[:2]
            return False
        return word in ("Apache-2.0", "AGPL-3.0", "AGPL-3.0-only", "AGPL-3.0-or-later")

    met = either()
    if words:
        sys.exit(f"licences: {licence!r} can't be read")
    return met


CODE = {".rs", ".c", ".h", ".py", ".go", ".pl", ".js", ".sh"}
names = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense)", re.I)
packages = json.loads(cargo("metadata", "--locked", "--format-version", "1"))["packages"]
crates, texts, bare, apache = [], [], [], None
for p in sorted(packages, key=lambda p: (p["name"], p["version"])):
    if (p["name"], p["version"]) not in linked:
        continue
    where = pathlib.Path(p["manifest_path"]).parent
    # In its subfolders too: a crate that brings C code keeps that code's licence beside it.
    files = sorted(f for f in where.rglob("*") if names.match(f.name) and f.is_file() and f.suffix not in CODE)
    if p["license_file"]:
        files = sorted({*files, where / p["license_file"]})
    if not p["license"] and not files:
        sys.exit(f"licences: {p['name']} {p['version']} declares no licence")
    source = re.sub(r"^(registry|git)\+", "", p["source"] or args.source)
    if "crates.io-index" in source:
        source = f"https://crates.io/crates/{p['name']}/{p['version']}"
    title = f"{p['name']} {p['version']}: {p['license'] or 'see its text'}"
    crates.append(f"{title}\n    {source}")
    for f in files:
        text = f.read_text(errors="replace").strip()
        texts.append((f"{p['name']} {p['version']}, {f.relative_to(where)}", text))
        if apache is None and "Apache License" in text[:300] and "END OF TERMS AND CONDITIONS" in text:
            apache = text
    kept = pathlib.Path(__file__).parent / "licences" / f"{p['name']}-{p['version']}.txt"
    if not files and kept.is_file():
        texts.append((f"{p['name']} {p['version']}", kept.read_text().strip()))
    elif not files:
        if not standard_text_is_enough(p["license"]):
            sys.exit(f"licences: {title} has no licence file: put its repository's in {kept}")
        bare.append(title)
if len(crates) != len(linked):
    sys.exit(f"licences: {len(linked)} crates are linked, and cargo described {len(crates)}")

for also in args.also:
    name, _, path = also.partition("=")
    texts.append((name, pathlib.Path(path).read_text().strip()))
texts.append(("GNU Affero General Public License, version 3", pathlib.Path(args.agpl).read_text().strip()))
texts.append(("MIT License", MIT))
if apache:
    texts.append(("Apache License, version 2.0", apache))

# Many crates share a text word for word: give it once, under all their names.
shared = {}
for title, text in texts:
    shared.setdefault(text, []).append(title)
notices = "LICENSES.rust-library.html"
shutil.copyfile(
    pathlib.Path(subprocess.run(["rustc", "--print", "sysroot"], check=True, capture_output=True, text=True).stdout.strip())
    / "share/doc/rust/COPYRIGHT-library.html",
    pathlib.Path(args.out).with_name(notices),
)
rust = subprocess.run(["rustc", "--version"], check=True, capture_output=True, text=True).stdout.split()[1]
rule = "=" * 80
out = [
    f"{' and '.join(args.package)} are built from {args.source}",
    "They include crates under the GNU Affero General Public License, so the programs as a whole are distributed under",
    "it. Their complete source is at that address and those below, and Cargo.lock there names each exact version.",
    f"They also include the standard library of Rust {rust}, by the Rust Project Developers, under Apache-2.0 OR MIT. Its",
    f"notices, and those of what it's made with, are in {notices}, beside this file.",
    "", rule, f"The {len(crates)} crates in them", rule, "", *crates,
    "", rule, "Published without a licence file, so under the standard text of what they declare", rule, "", *bare,
]
for text, titles in shared.items():
    out += ["", rule, *titles, rule, "", text]
pathlib.Path(args.out).write_text("\n".join(out) + "\n")
print(f"licences: {len(crates)} crates, {len(shared)} texts, {len(bare)} with no licence file of their own")
