#!/usr/bin/env bash
# End-to-end run of the real binary: profile -> prompt -> recommend -> eval-rag -> eval-slo, plus negative cases.
# usage: scripts/e2e.sh [path/to/qwendba]
set -euo pipefail
BIN="${1:-target/release/qwendba}"
here="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

"$BIN" fingerprint "SELECT * FROM users WHERE id = 7" > "$work/fp.json"
grep -q '"type": "SELECT"' "$work/fp.json"

"$BIN" profile --log "$here/tests/golden/workload.jsonl" --source-type application_logs --log-format json \
  --min-query-count 5 --now 2026-03-04T05:06:07 > "$work/snaps.json"
grep -q execution_count "$work/snaps.json"

"$BIN" prompt --snapshots "$work/snaps.json" --date 2026-01-01T00:00:00 > "$work/prompt.txt"
grep -q "Database Performance Analysis Request" "$work/prompt.txt"
grep -q "Return ONLY the JSON object" "$work/prompt.txt"

"$BIN" recommend --snapshots "$work/snaps.json" --id e2e > "$work/rec.json"
grep -q '"recommendation_id": "e2e"' "$work/rec.json"
grep -q EXPLAIN "$work/rec.json"

"$BIN" eval-rag --dataset "$here/examples/sample_rag_dataset.json" > "$work/rag.json"
grep -q '"test_count": 3' "$work/rag.json"

"$BIN" eval-slo --avg-p95 100 --avg-p99 200 > /dev/null
set +e
"$BIN" eval-slo --avg-p95 900 --avg-p99 200 > /dev/null
[ $? -eq 1 ] || { echo "SLO violation must exit 1"; exit 1; }
"$BIN" profile --log "$work/missing.log" > /dev/null 2>&1
[ $? -eq 2 ] || { echo "missing log must exit 2"; exit 1; }
set -e
echo "e2e OK"
