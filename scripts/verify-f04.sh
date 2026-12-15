#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F04] Verificación Ciclo Cognitivo Xavier + Cierre F03 ==="

for f in   "gestalt-router/src/xavier_cognitive.rs"   ".gestalt/cognitive.toml.example"; do
  if [[ ! -f "$f" ]]; then
    echo "ERROR: Falta archivo obligatorio: $f"
    exit 1
  fi
done
echo "[OK] Módulo y plantilla F04 presentes"

if grep -rnE 'Command::new\("sh"\)|Command::new\("powershell"\)'   gestalt-router/src/xavier_cognitive.rs 2>/dev/null; then
  echo "ERROR: Invocación a shell detectada en xavier_cognitive.rs"
  exit 1
fi
echo "[OK] xavier_cognitive.rs libre de ejecución vía shell"

grep -q "pub mod xavier_cognitive;" gestalt-router/src/lib.rs
echo "[OK] xavier_cognitive expuesto en gestalt-router/src/lib.rs"

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router xavier_cognitive
cargo test -p gestalt-router quota_tracker
cargo test -p gestalt-router cross_model_review
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F04] TODAS LAS VERIFICACIONES PASARON ==="
