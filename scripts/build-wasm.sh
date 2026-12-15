#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F06] Build real de gestalt-wasm (FEAT-GT-045) ==="
if [[ ! -d "gestalt-wasm" && ! -d "crates/gestalt-wasm" ]]; then
  echo "INFO: No se encontró directorio gestalt-wasm en este repo; verifica ruta del crate WASM."
  exit 0
fi

WASM_DIR="gestalt-wasm"
[[ -d "crates/gestalt-wasm" ]] && WASM_DIR="crates/gestalt-wasm"

if command -v wasm-pack >/dev/null 2>&1; then
  wasm-pack build "$WASM_DIR" --target web --release
elif rustup target list --installed | grep -q "wasm32-unknown-unknown"; then
  cargo build --manifest-path "$WASM_DIR/Cargo.toml" --target wasm32-unknown-unknown --release
else
  echo "WARN: Ni wasm-pack ni target wasm32-unknown-unknown instalados; ejecuta 'rustup target add wasm32-unknown-unknown'"
  exit 1
fi
echo "[OK] Build de gestalt-wasm completado"
