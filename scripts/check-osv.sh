#!/usr/bin/env bash
# Scan the lockfiles with osv-scanner and fail on a High or Critical finding (CVSS >= 7)
# that osv-scanner.toml does not except. Lower and unscored findings are printed, not blocking
# (cargo-deny, a separate CI job, blocks every Rust vulnerability).
# Usage: scripts/check-osv.sh [path-to-osv-scanner]
set -euo pipefail
cd "$(dirname "$0")/.."
osv="${1:-osv-scanner}"
out="$(mktemp)"
trap 'rm -f "$out"' EXIT
# osv-scanner exits 1 when it finds anything; the verdict is ours.
"$osv" scan source --config osv-scanner.toml --lockfile Cargo.lock --lockfile ui/pnpm-lock.yaml \
  --format json >"$out" || [ $? -eq 1 ]
python3 - "$out" <<'PY'
import json, sys
threshold = 7.0
blocking, other = [], []
for result in json.load(open(sys.argv[1])).get("results", []):
    for pkg in result.get("packages", []):
        p = pkg["package"]
        for g in pkg.get("groups", []):
            sev = g.get("max_severity") or ""
            line = f'{p["ecosystem"]} {p["name"]} {p["version"]}: {", ".join(g["ids"])} (severity {sev or "unscored"})'
            (blocking if sev and float(sev) >= threshold else other).append(line)
for l in other:
    print("note:", l)
for l in blocking:
    print("::error::", l)
sys.exit(1 if blocking else 0)
PY
