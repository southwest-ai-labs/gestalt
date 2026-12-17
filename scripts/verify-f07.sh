#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F07] Verificación de Rendimiento y Despliegue Local ==="

for f in   "gestalt-router/src/perf_tuning.rs"   "scripts/deploy-local.sh"   "deploy/systemd/gestalt-bus.service"   "deploy/systemd/gestalt-observe.service"; do
  if [[ ! -f "$f" ]]; then
    echo "ERROR: Falta archivo obligatorio: $f"
    exit 1
  fi
done
echo "[OK] Artefactos F07 presentes"

if grep -rnE 'Command::new\("sh"\)|Command::new\("powershell"\)'   gestalt-router/src/perf_tuning.rs 2>/dev/null; then
  echo "ERROR: Invocación a shell detectada en perf_tuning.rs"
  exit 1
fi

grep -q "pub mod perf_tuning;" gestalt-router/src/lib.rs
echo "[OK] perf_tuning expuesto en gestalt-router/src/lib.rs"

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router perf_tuning
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F07] TODAS LAS VERIFICACIONES PASARON ==="
