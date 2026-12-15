#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F02-R1] Verificación Shadow Bus + ACP Tap + Zero-MCP Skills ==="

for f in   "gestalt-router/src/shadow_collector.rs"   "gestalt-router/src/acp_tap.rs"   "gestalt-router/src/worktree_hooks.rs"   ".gestalt/collectors.toml.example"   ".gestalt/worktree.toml.example"   "skills/xavier/SKILL.md"   "skills/gestalt/SKILL.md"; do
  if [[ ! -f "$f" ]]; then
    echo "ERROR: Falta archivo obligatorio: $f"
    exit 1
  fi
done
echo "[OK] Módulos, plantillas y skills Zero-MCP presentes"

if [[ -f "gestalt-router/src/orca_bridge.rs" ]]; then
  echo "ERROR: orca_bridge.rs obsoleto aún presente; elimínalo según F02-R1"
  exit 1
fi

if grep -rnE 'Command::new\("sh"\)|Command::new\("powershell"\)'   gestalt-router/src/shadow_collector.rs gestalt-router/src/acp_tap.rs gestalt-router/src/worktree_hooks.rs 2>/dev/null; then
  echo "ERROR: Invocación a shell detectada en módulos F02-R1"
  exit 1
fi
echo "[OK] Módulos F02-R1 libres de ejecución vía shell"

grep -q "pub mod shadow_collector;" gestalt-router/src/lib.rs
grep -q "pub mod acp_tap;" gestalt-router/src/lib.rs
grep -q "pub mod worktree_hooks;" gestalt-router/src/lib.rs
echo "[OK] Módulos expuestos en gestalt-router/src/lib.rs"

cargo check --workspace
cargo clippy --workspace --all-targets
cargo test -p gestalt-router shadow_collector
cargo test -p gestalt-router acp_tap
cargo test -p gestalt-router worktree_hooks
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F02-R1] TODAS LAS VERIFICACIONES PASARON ==="
