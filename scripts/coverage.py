"""Run the locked Rust tests and measure production lines with rustup's llvm-tools."""

import json
import os
import re
import subprocess
import tempfile
from pathlib import Path


def rustc(*args):
    return subprocess.check_output(["rustc", *args], text=True).strip()


host = re.search(r"^host: (.+)$", rustc("-vV"), re.M)[1]
tools = Path(rustc("--print", "sysroot")) / "lib" / "rustlib" / host / "bin"
with tempfile.TemporaryDirectory() as tmp:
    env = dict(os.environ, RUSTFLAGS="-C instrument-coverage", LLVM_PROFILE_FILE=f"{tmp}/%p-%m.profraw")
    # Cargo reports the actual paths even when build outputs are outside debug/deps.
    tests = subprocess.run(
        ["cargo", "test", "--locked", "--tests", "--message-format=json-render-diagnostics"],
        env=env, text=True, stdout=subprocess.PIPE,
    )
    objects = []
    for line in tests.stdout.splitlines():
        if not line.startswith("{"):
            print(line)
            continue
        artifact = json.loads(line)
        if artifact.get("executable") and artifact["target"]["kind"] != ["custom-build"]:
            objects.extend(["-object", artifact["executable"]])
    tests.check_returncode()
    profile = Path(tmp) / "tests.profdata"
    subprocess.run([tools / "llvm-profdata", "merge", "-sparse", *Path(tmp).glob("*.profraw"), "-o", profile], check=True)
    report = subprocess.check_output([
        tools / "llvm-cov", "export", "-format=lcov", f"-instr-profile={profile}", *objects[1:], str(Path("src").resolve())
    ], text=True)

hit = total = 0
for section in report.split("end_of_record"):
    filename = re.search(r"^SF:(.+)$", section, re.M)
    if not filename:
        continue
    path = Path(filename[1])
    # Inline test modules follow production code in each source file.
    lines = path.read_text().splitlines()
    limit = next((n for n, line in enumerate(lines, 1) if re.match(r"^#\[cfg\((all\()?test\b", line)), len(lines) + 1)
    counts = [int(count) for line, count in re.findall(r"^DA:(\d+),(\d+)", section, re.M) if int(line) < limit]
    covered = sum(count > 0 for count in counts)
    print(f"{path.relative_to(Path.cwd())}: {covered}/{len(counts)}")
    hit += covered
    total += len(counts)
if not total:
    raise SystemExit("Missing coverage data")
print(f"Production lines: {hit}/{total} ({100 * hit / total:.2f}%)")
if hit * 100 < 80 * total:
    raise SystemExit("Production line coverage below 80%")
