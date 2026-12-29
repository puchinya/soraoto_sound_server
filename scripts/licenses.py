#!/usr/bin/env python3
"""Writes THIRD_PARTY_LICENSES.txt: what the programs that we give out contain, and its licenses.

    python3 scripts/licenses.py            writes the file
    python3 scripts/licenses.py --check    fails when the file is not up to date
"""
import json, re, subprocess, sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILE = ROOT / "THIRD_PARTY_LICENSES.txt"
PROGRAMS = {"tray", "server", "voicevox", "au", "soraoto-vst3"}
TARGETS = ["aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc"]
NAMES = re.compile(r"^(licen[sc]e|copying|copyright|notice|unlicense)([-_. ].*)?$", re.I)
CODE = re.compile(r"\.(rs|py|c|cc|cpp|h|toml|json|js|ts|sh|html)$", re.I)
SKIP = {"target", "tests", "test", "testdata", "examples", "benches", "fuzz", ".git", "node_modules"}
# Whose package comes without its license file.
HOLDERS = {"jlabel": "2024 by JPreprocess Team"}
# The same author as this program.
OWN = "https://github.com/puchinya/"
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""

BSD = """Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE."""


def packages():
    """The packages that end up in our programs, on every system that we build for."""
    found = {}
    for target in TARGETS:
        out = subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target], cwd=ROOT, check=True, capture_output=True).stdout
        meta = json.loads(out)
        package = {p["id"]: p for p in meta["packages"]}
        node = {n["id"]: n for n in meta["resolve"]["nodes"]}
        todo = [i for i in meta["workspace_members"] if package[i]["name"] in PROGRAMS]
        seen = set(todo)
        while todo:
            for d in node[todo.pop()]["deps"]:
                if d["pkg"] not in seen and any(k["kind"] is None for k in d["dep_kinds"]):
                    seen.add(d["pkg"])
                    todo.append(d["pkg"])
        found.update({i: package[i] for i in seen if package[i]["source"] and OWN not in package[i]["source"]})
    return sorted(found.values(), key=lambda p: (p["name"].lower(), p["version"], p["id"]))


def files(package):
    """The license files of a package, and of what its folder contains from others."""
    folder = Path(package["manifest_path"]).parent
    own = [f for f in sorted(folder.rglob("*")) if f.is_file() and NAMES.match(f.name) and not CODE.search(f.name) and not SKIP & set(f.relative_to(folder).parts[:-1])]
    if package["source"].startswith("git+"):
        # The license of a repository is in its first folder.
        up = folder
        while not (up / ".git").exists() and up != up.parent:
            up = up.parent
            own += [f for f in sorted(up.iterdir()) if f.is_file() and NAMES.match(f.name)]
    texts = [f.read_text("utf-8", "replace").replace("\r\n", "\n").strip("\ufeff\n ") for f in own]
    # One of several licenses is enough, and the shorter one is easier to read.
    if re.search(r"\bMIT\b", package["license"] or "") and re.search(r" OR |/", package["license"] or "") and any("Permission is hereby granted" in t for t in texts):
        texts = [t for t in texts if not re.match(r"\s*Apache License", t)]
    return list(dict.fromkeys(t for t in texts if t))


def write():
    everything = packages()
    by_text, missing = defaultdict(list), []
    for p in everything:
        texts = files(p)
        known = next((t for k, t in [("MIT", MIT), ("BSD-3-Clause", BSD)] if k in (p["license"] or "")), None)
        if not texts and known:
            by = HOLDERS.get(p["name"]) or ", ".join(re.sub(r"\s*<[^>]*>", "", a) for a in p["authors"]) or f"the authors of {p['name']}"
            texts = [f"Copyright (c) {by}\n\n{known}"]
        if not texts:
            missing.append(f"{p['name']} {p['version']} ({p['license']})")
        for t in texts:
            by_text["\n".join(line.rstrip() for line in t.split("\n"))].append(f"{p['name']} {p['version']}")
    if missing:
        sys.exit("no license text: " + ", ".join(missing))
    line = "=" * 80
    out = [
        "SoraotoSoundServer contains the following software of others.",
        "Files that you download with it, such as voices and the ONNX Runtime of VOICEVOX,",
        "have their own terms, which are shown before the download.",
        "",
        line,
        "",
        "Rust standard library: MIT OR Apache-2.0, Copyright (c) The Rust Project Contributors",
        "    https://github.com/rust-lang/rust",
        "Microsoft Windows App SDK (only Windows): (c) Microsoft Corporation. All rights reserved.",
        "    Its license is WindowsAppSDK.txt beside the program.",
        "Microsoft Win2D (only Windows): (c) Microsoft Corporation. All rights reserved.",
        "    http://www.microsoft.com/web/webpi/eula/eula_win2d_10012014.htm",
    ]
    for p in everything:
        out.append(f"{p['name']} {p['version']}: {p['license'] or 'see below'}")
        if p["repository"]:
            out.append(f"    {p['repository']}")
    for text, names in sorted(by_text.items(), key=lambda x: x[1][0].lower()):
        out += ["", line, *names, line, "", text]
    out += ["", line, "Rust standard library", line, "", "Copyright (c) The Rust Project Contributors", "", MIT]
    return "\n".join(out) + "\n", len(everything)


text, count = write()
if "--check" in sys.argv:
    if not FILE.exists() or FILE.read_text("utf-8") != text:
        sys.exit("THIRD_PARTY_LICENSES.txt is not up to date: python3 scripts/licenses.py")
else:
    FILE.write_text(text, "utf-8", newline="\n")
print(f"{count} packages, {len(text) // 1024} KiB")
