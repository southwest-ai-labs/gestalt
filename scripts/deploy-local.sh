#!/usr/bin/env bash
set -euo pipefail

echo "=== [Gestalt v1.0+ F07] Despliegue Local (Binario + Skills Zero-MCP + Configs) ==="

# 1. Compilar binario release e instalar en ~/.local/bin
cargo build --release -p gestalt_cli --bin gestalt_cli
INSTALL_DIR="${GESTALT_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$INSTALL_DIR"
cp target/release/gestalt_cli "$INSTALL_DIR/gestalt"
chmod +x "$INSTALL_DIR/gestalt"
echo "[OK] Binario instalado en $INSTALL_DIR/gestalt"

# 2. Inicializar configs locales sin sobrescribir existentes
mkdir -p .gestalt
for tpl in collectors.toml worktree.toml review.toml quota.toml cognitive.toml bus-security.toml; do
  if [[ -f ".gestalt/${tpl}.example" && ! -f ".gestalt/${tpl}" ]]; then
    cp ".gestalt/${tpl}.example" ".gestalt/${tpl}"
    echo "[INIT] .gestalt/${tpl} creado desde plantilla"
  fi
done

# 3. Instalar Skills Zero-MCP en carpetas estándar de agentes CLI (no destructivo)
SKILL_ROOTS=(
  "$HOME/.claude/skills"
  "$HOME/.codex/skills"
  "$HOME/.config/opencode/skills"
  "$HOME/.gemini/skills"
)
for root in "${SKILL_ROOTS[@]}"; do
  parent_dir="$(dirname "$root")"
  if [[ -d "$parent_dir" ]]; then
    mkdir -p "$root/gestalt" "$root/xavier"
    [[ -f "skills/gestalt/SKILL.md" ]] && cp "skills/gestalt/SKILL.md" "$root/gestalt/SKILL.md"
    [[ -f "skills/xavier/SKILL.md" ]] && cp "skills/xavier/SKILL.md" "$root/xavier/SKILL.md"
    echo "[OK] Skills instaladas en $root/{gestalt,xavier}"
  fi
done

# 4. Verificación rápida del binario instalado
"$INSTALL_DIR/gestalt" --help >/dev/null
echo "=== [Gestalt] Despliegue local listo. Siguiente paso: ejecutar 'gestalt bus serve' y 'gestalt observe collect' ==="
