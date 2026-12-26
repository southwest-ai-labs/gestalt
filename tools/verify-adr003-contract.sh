#!/usr/bin/env bash
set -uo pipefail

# Default to the committed examples file
FILE="docs/ATLAS_ADR003_EXAMPLES.ndjson"

# Parse arguments
while [[ "$#" -gt 0 ]]; do
    case $1 in
        --file)
            if [[ "$#" -lt 2 ]]; then
                echo "FAIL: --file requires a path argument"
                exit 1
            fi
            FILE="$2"
            shift
            ;;
        *) echo "Unknown parameter passed: $1"; exit 1 ;;
    esac
    shift
done

if [[ ! -f "$FILE" ]]; then
    echo "FAIL: File not found: $FILE"
    exit 1
fi

# Validate the TelemetryRunRecord NDJSON/JSON file against the atlas-adr003-v1 contract
python3 - "$FILE" <<'PY'
import json
import re
import sys
from datetime import datetime, timedelta

file_path = sys.argv[1]
try:
    with open(file_path, "r", encoding="utf-8") as f:
        content = f.read()
except Exception as e:
    print(f"FAIL: Could not read file: {e}")
    sys.exit(1)

if not content:
    print("FAIL: File is empty.")
    sys.exit(1)

# Check for trailing newline
if not content.endswith("\n"):
    print("FAIL: File does not end with a trailing newline.")
    sys.exit(1)

# Check for blank lines
lines = content.split("\n")
# The last element must be empty because of the single trailing newline
if lines[-1] != "":
    print("FAIL: Trailing newline missing or extra content after newline.")
    sys.exit(1)

lines = lines[:-1]
if not lines:
    print("FAIL: File contains no telemetry records.")
    sys.exit(1)

if any(line == "" for line in lines):
    print("FAIL: File contains blank lines.")
    sys.exit(1)

EXPECTED_SCHEMA_VERSION = "atlas-adr003-v1"
REQUIRED_KEYS = {
    "schema_version",
    "run_id",
    "project_namespace",
    "started_at",
    "duration_ms",
    "agents_total",
    "agents_succeeded",
    "agents_failed",
    "review_blocked_branches",
    "conflicts_detected",
    "tokens_estimated",
}
NON_NEG_INT_FIELDS = (
    "duration_ms",
    "agents_total",
    "agents_succeeded",
    "agents_failed",
    "conflicts_detected",
    "tokens_estimated",
)

# RFC3339 UTC timestamp with optional fractional seconds and Z or +00:00/-00:00 offset
RFC3339_UTC_REGEX = re.compile(
    r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d+))?(Z|[+-]00:00)$"
)


def is_valid_rfc3339_utc(value: object) -> bool:
    if not isinstance(value, str):
        return False
    match = RFC3339_UTC_REGEX.match(value)
    if not match:
        return False
    base, frac, tz = match.groups()
    normalized = base
    if frac is not None:
        # Truncate sub-microsecond precision (e.g. nanoseconds from chrono::to_rfc3339)
        normalized += "." + frac[:6].ljust(6, "0")
    normalized += "+00:00" if tz == "Z" else tz
    try:
        dt = datetime.fromisoformat(normalized)
    except ValueError:
        return False
    return dt.utcoffset() == timedelta(0)


for i, line in enumerate(lines, start=1):
    try:
        obj = json.loads(line)
    except json.JSONDecodeError as e:
        print(f"FAIL: Line {i} is not valid JSON. Error: {e}")
        sys.exit(1)

    if not isinstance(obj, dict):
        print(f"FAIL: Line {i} is not a JSON object.")
        sys.exit(1)

    missing = REQUIRED_KEYS - obj.keys()
    if missing:
        print(f"FAIL: Line {i} missing required TelemetryRunRecord keys: {sorted(missing)}")
        sys.exit(1)

    if obj["schema_version"] != EXPECTED_SCHEMA_VERSION:
        print(
            f'FAIL: Line {i} schema_version is not "{EXPECTED_SCHEMA_VERSION}": {obj["schema_version"]!r}'
        )
        sys.exit(1)

    if not isinstance(obj["run_id"], str) or not obj["run_id"]:
        print(f"FAIL: Line {i} run_id must be a non-empty string.")
        sys.exit(1)

    if not isinstance(obj["project_namespace"], str) or not obj["project_namespace"]:
        print(f"FAIL: Line {i} project_namespace must be a non-empty string.")
        sys.exit(1)

    if not is_valid_rfc3339_utc(obj["started_at"]):
        print(
            f"FAIL: Line {i} started_at is not a valid RFC3339 UTC timestamp: {obj['started_at']!r}"
        )
        sys.exit(1)

    for field in NON_NEG_INT_FIELDS:
        val = obj[field]
        if isinstance(val, bool) or not isinstance(val, int) or val < 0:
            print(f"FAIL: Line {i} {field} must be a non-negative integer: {val!r}")
            sys.exit(1)

    branches = obj["review_blocked_branches"]
    if not isinstance(branches, list) or not all(isinstance(b, str) for b in branches):
        print(
            f"FAIL: Line {i} review_blocked_branches must be an array of strings: {branches!r}"
        )
        sys.exit(1)

print("PASS: File perfectly respects the ADR-003 atlas-adr003-v1 JSON telemetry contract.")
sys.exit(0)
PY

exit $?
