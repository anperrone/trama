"""Report known unpatched issues, but fail CI on any new RustSec finding."""

import json
import subprocess


# Match the exact locked versions. Retire exceptions when a fix becomes available.
KNOWN = {
    ("vulnerability", "RUSTSEC-2026-0733", "eventsource-stream", "0.2.3"),
    ("unmaintained", "RUSTSEC-2026-0543", "chrono", "0.4.46"),
}


def check(report):
    issues = report["vulnerabilities"]["list"]
    findings = [("vulnerability", issue) for issue in issues]
    for kind, entries in report["warnings"].items():
        findings.extend((kind, entry) for entry in entries)

    passed = True
    for kind, entry in findings:
        package = entry["package"]
        advisory = entry.get("advisory") or {}
        key = kind, advisory.get("id"), package["name"], package["version"]
        known = key in KNOWN and not (entry.get("versions") or {}).get("patched")
        level = "warning" if known else "error"
        print(f"::{level}::{key[2]} {key[3]}: {key[1] or kind} {advisory.get('title', '')}")
        passed &= known
    return passed


if __name__ == "__main__":
    audit = subprocess.run(["cargo", "audit", "--json"], stdout=subprocess.PIPE, text=True)
    if audit.returncode not in (0, 1) or not audit.stdout.strip():
        raise SystemExit(f"cargo audit failed (exit {audit.returncode})")
    report = json.loads(audit.stdout)
    if audit.returncode and not report["vulnerabilities"]["list"]:
        raise SystemExit("cargo audit failed without a vulnerability report")
    if not check(report):
        raise SystemExit("Review new RustSec findings or available fixes")
