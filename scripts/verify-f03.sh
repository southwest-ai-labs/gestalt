#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F03] Verificación Cross-Model Review Gate + QuotaTracker ==="

for f in   "gestalt-router/src/cross_model_review.rs"   "gestalt-router/src/quota_tracker.rs"   ".gestalt/review.toml.example"   ".gestalt/quota.toml.example"; do
  if [[ ! -f "$f" ]]; then
    echo "ERROR: Falta archivo obligatorio: $f"
    exit 1
  fi
done
echo "[OK] Módulos y plantillas F03 presentes"

if grep -rnE 'Command::new\("sh"\)|Command::new\("powershell"\)'   gestalt-router/src/cross_model_review.rs gestalt-router/src/quota_tracker.rs 2>/dev/null; then
  echo "ERROR: Invocación a shell detectada en módulos F03"
  exit 1
fi
echo "[OK] Módulos F03 libres de ejecución vía shell"

grep -q "pub mod cross_model_review;" gestalt-router/src/lib.rs
grep -q "pub mod quota_tracker;" gestalt-router/src/lib.rs
echo "[OK] Módulos expuestos en gestalt-router/src/lib.rs"

cargo check --workspace
cargo clippy --workspace --all-targets
cargo test -p gestalt-router cross_model_review
cargo test -p gestalt-router quota_tracker
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F03] TODAS LAS VERIFICACIONES PASARON ==="
