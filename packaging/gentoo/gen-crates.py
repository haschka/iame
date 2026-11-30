#!/usr/bin/env python3
"""Generate the CRATES and LICENSE lines of the Gentoo ebuild from
Cargo.lock / `cargo metadata` (a small stand-in for app-portage/pycargoebuild).

usage: packaging/gentoo/gen-crates.py > /tmp/crates.txt
"""
import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[2]
lock = tomllib.loads((root / "Cargo.lock").read_text())
crates = sorted(
    f"{p['name']}@{p['version']}"
    for p in lock["package"]
    if p.get("source", "").startswith("registry+")
)

meta = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features"],
        cwd=root,
    )
)

SPDX = {
    "Apache-2.0": "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception": "Apache-2.0-with-LLVM-exceptions",
    "MIT": "MIT",
    "MIT-0": "MIT-0",
    "BSD-2-Clause": "BSD-2",
    "BSD-3-Clause": "BSD",
    "0BSD": "0BSD",
    "ISC": "ISC",
    "Zlib": "ZLIB",
    "MPL-2.0": "MPL-2.0",
    "CC0-1.0": "CC0-1.0",
    "BSL-1.0": "Boost-1.0",
    "Unicode-3.0": "Unicode-3.0",
    "Unicode-DFS-2016": "Unicode-DFS-2016",
    "Unlicense": "Unlicense",
    "OpenSSL": "openssl",
    "CDLA-Permissive-2.0": "CDLA-Permissive-2.0",
    "LGPL-2.1-or-later": "LGPL-2.1+",
    "LGPL-2.1": "LGPL-2.1",
    "GPL-2.0": "GPL-2",
    "GPL-2.0-only": "GPL-2",
    "BlueOak-1.0.0": "BlueOak-1.0.0",
    "BSD-1-Clause": "BSD-1",
    "NCSA": "UoI-NCSA",
    "WTFPL": "WTFPL-2",
}


def tokenize(expr):
    expr = expr.replace("/", " OR ")
    return re.findall(r"\(|\)|[A-Za-z0-9.\-+]+(?: WITH [A-Za-z0-9.\-]+)?", expr)


def parse(tokens):
    """Parse an SPDX expression into Gentoo LICENSE syntax."""

    def parse_or():
        parts = [parse_and()]
        while tokens and tokens[0] == "OR":
            tokens.pop(0)
            parts.append(parse_and())
        uniq = []
        for p in parts:
            if p not in uniq:
                uniq.append(p)
        return uniq[0] if len(uniq) == 1 else "|| ( " + " ".join(uniq) + " )"

    def parse_and():
        parts = [parse_atom()]
        while tokens and tokens[0] == "AND":
            tokens.pop(0)
            parts.append(parse_atom())
        return parts[0] if len(parts) == 1 else " ".join(parts)

    def parse_atom():
        t = tokens.pop(0)
        if t == "(":
            v = parse_or()
            tokens.pop(0)  # ")"
            return v if v.startswith("||") or " " not in v else "( " + v + " )"
        if t.endswith("+") and t[:-1] in SPDX:
            return SPDX[t[:-1]]
        if t not in SPDX:
            print(f"warning: unknown license {t!r}", file=sys.stderr)
            return t
        return SPDX[t]

    return parse_or()


ours = {"iame"}
licenses = set()
for pkg in meta["packages"]:
    if pkg["name"] in ours:
        continue
    lic = pkg.get("license")
    if not lic:
        print(f"warning: {pkg['name']} has no license field", file=sys.stderr)
        continue
    licenses.add(parse(tokenize(lic)))

print('CRATES="')
for c in crates:
    print(f"\t{c}")
print('"')
print()
print("# Dependent crate licenses")
print('LICENSE+="')
for line in sorted(licenses):
    print(f"\t{line}")
print('"')
