#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt F01] Verificación de Hardening y Línea Base ==="

# 1. Verificar que ExecuteShellTool ya no use sh -c ni powershell -Command
if grep -rnE 'Command::new\("sh"\)|Command::new\("powershell"\)' gestalt_core/src/application/agent/tools.rs 2>/dev/null; then
  echo "ERROR: Se detectó ejecución vía shell (sh/powershell) en tools.rs"
  exit 1
fi
echo "[OK] Sin invocación directa a sh/powershell en tools.rs"

# 2. Verificar que no quede placeholder hardcoded en google_oauth.rs
if grep -rn "YOUR_CLIENT_ID_HERE" gestalt_core/src/adapters/auth/google_oauth.rs 2>/dev/null; then
  echo "ERROR: Aún existe placeholder YOUR_CLIENT_ID_HERE en google_oauth.rs"
  exit 1
fi
echo "[OK] Sin placeholder OAuth hardcoded en google_oauth.rs"

# 3. Verificar coherencia entre implementation-score.json y features.json
python3 - << 'PY'
import json, pathlib, sys
feat = json.loads(pathlib.Path(".gitcore/features.json").read_text(encoding="utf-8"))
score_path = pathlib.Path(".gitcore/implementation-score.json")
if score_path.exists():
    score = json.loads(score_path.read_text(encoding="utf-8"))
    f_pct = float(feat["metadata"]["overall_progress_pct"])
    s_pct = float(score.get("overall_pct", -1))
    if abs(f_pct - s_pct) > 0.5:
        print(f"ERROR: Desfase entre features.json ({f_pct}%) e implementation-score.json ({s_pct}%)")
        sys.exit(1)
print("[OK] implementation-score.json sincronizado con features.json")
PY

# 4. Compilación, lint y tests
cargo check --workspace
cargo clippy --workspace --all-targets
cargo test -p gestalt_core execute_shell
cargo test -p gestalt-router -- --test-threads=1

echo "=== [Gestalt F01] TODAS LAS VERIFICACIONES PASARON ==="
