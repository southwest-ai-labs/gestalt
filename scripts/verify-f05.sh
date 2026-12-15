#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F05] Verificación Auth Bus/WS + Multi-Proyecto + Telemetría ==="

for f in   "gestalt-router/src/bus_security.rs"   "gestalt-router/src/project_scope.rs"   "gestalt-router/src/telemetry_contract.rs"   ".gestalt/bus-security.toml.example"; do
  if [[ ! -f "$f" ]]; then
    echo "ERROR: Falta archivo obligatorio: $f"
    exit 1
  fi
done
echo "[OK] Módulos y plantilla F05 presentes"

if grep -rnE 'Command::new\("sh"\)|Command::new\("powershell"\)'   gestalt-router/src/bus_security.rs gestalt-router/src/project_scope.rs gestalt-router/src/telemetry_contract.rs 2>/dev/null; then
  echo "ERROR: Invocación a shell detectada en módulos F05"
  exit 1
fi

grep -q "pub mod bus_security;" gestalt-router/src/lib.rs
grep -q "pub mod project_scope;" gestalt-router/src/lib.rs
grep -q "pub mod telemetry_contract;" gestalt-router/src/lib.rs
echo "[OK] Módulos expuestos en gestalt-router/src/lib.rs"

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router bus_security
cargo test -p gestalt-router project_scope
cargo test -p gestalt-router telemetry_contract
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F05] TODAS LAS VERIFICACIONES PASARON ==="
