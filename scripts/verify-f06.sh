#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F06] Verificación Dashboards + WASM + Release v1.0.0 ==="

for f in   "gestalt-router/src/dashboard_api.rs"   "dashboard/index.html"   "scripts/build-wasm.sh"   "docs/RELEASE_NOTES_v1.0.0.md"; do
  if [[ ! -f "$f" ]]; then
    echo "ERROR: Falta archivo obligatorio: $f"
    exit 1
  fi
done
echo "[OK] Artefactos F06 y release notes presentes"

if grep -rn "BETA / WIP" README.md 2>/dev/null; then
  echo "ERROR: README.md todavía contiene etiqueta 'BETA / WIP'"
  exit 1
fi
echo "[OK] README.md sin etiqueta BETA / WIP"

grep -q "pub mod dashboard_api;" gestalt-router/src/lib.rs
echo "[OK] dashboard_api expuesto en gestalt-router/src/lib.rs"

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router dashboard_api
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F06] TODAS LAS VERIFICACIONES PASARON ==="
