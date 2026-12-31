"""Collect upstream license texts for the default release on the selected host."""

import json
import subprocess
import sys
from collections import defaultdict
from pathlib import Path


# These published crates omit files from their upstream repository roots.
supplements = {
    "alloc-stdlib": ["alloc-stdlib-BSD.txt"],
    "eventsource-stream": ["Apache-2.0.txt"],
    "jsonschema-regex": ["jsonschema-MIT.txt"],
    "jsonschema-value": ["jsonschema-MIT.txt"],
    "oauth2": ["Apache-2.0.txt"],
    "strands": ["Apache-2.0.txt", "strands-NOTICE.txt"],
    "strands-macros": ["Apache-2.0.txt", "strands-NOTICE.txt"],
    "uuid-simd": ["simd-MIT.txt"],
    "vsimd": ["simd-MIT.txt"],
    "yaml-rust2": ["Apache-2.0.txt"],
}


def cargo(*args):
    return subprocess.check_output(["cargo", *args, "--locked"], text=True)


host = sys.argv[1]
tree = cargo("tree", "--target", host, "--edges", "normal", "--prefix", "none", "--format", "{p}")
required = {" ".join(line.split()[:2]) for line in tree.splitlines()[1:]}
packages = json.loads(cargo("metadata", "--format-version=1", "--filter-platform", host))["packages"]
notices = defaultdict(list)
for package in packages:
    name = package["name"]
    key = f"{name} v{package['version']}"
    if key not in required:
        continue
    root = Path(package["manifest_path"]).parent
    files = [p for p in root.iterdir() if p.is_file() and p.name.upper().startswith(
        ("LICENSE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE", "THIRD_PARTY", "THIRD-PARTY")
    )]
    if name == "aws-lc-sys":
        files.extend((root / "aws-lc").rglob("LICENSE"))
    files.extend(Path("licenses") / filename for filename in supplements.get(name, []))
    if not files:
        raise SystemExit(f"Missing license text for {key}")
    for text in sorted({p.read_text(encoding="utf-8").strip() for p in files}):
        notices[text].append(f"{key} ({package['license']})")
    required.remove(key)
if required:
    raise SystemExit(f"Missing Cargo metadata for {sorted(required)}")

print("Third-party licenses and notices")
for text, crates in notices.items():
    print("\n" + "=" * 72)
    print(*crates, sep="\n")
    print("\n" + text)
