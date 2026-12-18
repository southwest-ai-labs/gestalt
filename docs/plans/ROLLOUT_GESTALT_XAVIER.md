# Plan de Puesta en Marcha — Gestalt v1.0.0 (F07) + Xavier 0.2.30

- **Estado:** verificado en local (2026-12-18)
- **Entorno:** Windows host + Debian WSL2 (usuario `belal`), repo en `/mnt/e/proyectosSWAL/apps/gestalt`
- **Gestalt:** tag `v1.0.0`, `main` en `63d1aec` (F07 en PR #743 + dependencias PR #744 mergeado)
- **Xavier:** `0.2.30` (HTTP en `:8006`, embeddings vía Ollama `:11434` con `nomic-embed-text`)
- **PRs relacionadas:** #744–#750 (F07 deploy/plan/tests), #751–#757 (F08 captura SQLite T3/OpenCode, recibos durables, verificación Xavier, wiring bus/monitor y perfil Windows), #758–#762 (fixes de integración en vivo). Todo cambio va en rama + PR, sin force-push.

## 1. Objetivo y criterios de aceptación

Dejar operativo el flujo **Shadow Collector → Event Bus → StateDb + Xavier memory** en local, con arranque persistente y un procedimiento reproducible.

| Componente | Criterio de aceptación |
|---|---|
| Ollama | `GET http://127.0.0.1:11434/api/tags` responde `200`; modelo de embeddings disponible |
| Xavier HTTP | `GET /health` responde `200`; embedding y llm `healthy` (el estado global puede fluctuar por `host:cpu`) |
| Bus Gestalt | `GET http://127.0.0.1:8081/healthz` → `{"service":"gestalt-bus","status":"ok"}`; `/dashboard` → `200` |
| Bus → Xavier | Log del bus: `Bus → Xavier sink connected (Xavier :8006)`; evento de prueba recuperable en Xavier |
| Colector | Unidad `gestalt-observe.service` activa; eventos nuevos en `~/.gestalt/state.db` (`timeline`) sin replay histórico masivo |
| Salud | `gestalt doctor` → `Verdict: Healthy!` |
| Persistencia | Startups de Windows + unidades systemd de usuario habilitadas; WSL con `Linger=yes` |

## 2. Topología local

```
Windows host
├─ Ollama :11434 (127.0.0.1)
├─ Xavier 0.2.30 :8006 (--host 0.0.0.0, token obligatorio en API)
└─ Startup\launch-xavier-core.vbs + launch-gestalt-wsl.vbs
        │
        ▼
Debian WSL2 (systemd --user, Linger=yes)
├─ gestalt-bus.service     → :8081 (127.0.0.1) + dashboard
├─ gestalt-observe.service → tail read-only de logs Windows vía /mnt/c
├─ ~/.gestalt/state.db     → timeline/runs/agents (SQLite WAL)
├─ ~/.local/bin/gestalt    → wrapper: carga xavier.env + resuelve XAVIER_URL
└─ ~/.local/bin/xavier     → shim CLI para Xavier 0.2.30
```

Notas de red:

- **Windows → WSL:** `http://127.0.0.1:8081` funciona por localhost forwarding de WSL2.
- **WSL → Windows:** `127.0.0.1:8006` no cruza; se usa la IP de la puerta de enlace por defecto de WSL (observada: `172.30.96.1`). El wrapper de `gestalt` la resuelve dinámicamente con `ip route` porque puede cambiar tras reiniciar Windows.
- **Token:** `~/.config/gestalt/xavier.env` (permisos `600`, solo `XAVIER_TOKEN=<64 hex>`); nunca se imprime ni se versiona. El wrapper lo carga y exporta `XAVIER_URL` antes de lanzar `gestalt.real`.

## 3. Prerrequisitos

```bash
# En WSL (desde el repo)
cd /mnt/e/proyectosSWAL/apps/gestalt
gestalt --version      # gestalt 1.0.0
xavier --version       # xavier 0.2.30 (wrapper)
python3 --version
systemctl --user is-system-running
loginctl show-user "$USER" -p Linger   # Linger=yes
```

- `XAVIER_TOKEN` presente en el entorno de usuario de Windows (no debe faltar).
- Binario de Gestalt compilado (`gestalt_cli`) o instalado en `~/.local/bin/gestalt.real`.
- Plantillas `.gestalt/*.toml.example` copiadas a `.gestalt/*.toml` (ignoradas por git; hacer backup local).
- **No usar** `C:\Users\belal\AppData\Local\Xavier\start-xavier.bat`: contiene el token en claro y apunta a un store viejo. Recomendación: borrarlo y rotar el token cuando sea posible.

## 4. Fase 1 — Ollama y Xavier en Windows

```powershell
# Ollama
$ollama = 'C:\Users\belal\AppData\Local\Programs\Ollama\ollama.exe'
if (-not (Get-NetTCPConnection -LocalPort 11434 -State Listen -ErrorAction SilentlyContinue)) {
    Start-Process -FilePath $ollama -ArgumentList 'serve' -WindowStyle Hidden
}
Invoke-WebRequest 'http://127.0.0.1:11434/api/tags' -UseBasicParsing -TimeoutSec 5 | Select-Object StatusCode

# Xavier (requiere XAVIER_TOKEN en entorno de usuario; no imprimirlo)
$xavier = 'C:\Users\belal\AppData\Local\agy\bin\xavier.exe'
if (-not (Get-NetTCPConnection -LocalPort 8006 -State Listen -ErrorAction SilentlyContinue)) {
    if (-not $env:XAVIER_TOKEN) { throw 'XAVIER_TOKEN no está definido en el entorno de usuario' }
    Start-Process -FilePath $xavier -ArgumentList @('http','8006','--mcp-port','0','--host','0.0.0.0') -WindowStyle Hidden
}
# Esperar /health y verificar subcomponentes
$h = Invoke-RestMethod 'http://127.0.0.1:8006/health' -TimeoutSec 5
"$($h.status) embedding=$($h.embedding.status) llm=$($h.llm.status) degraded=$($h.degraded_reasons -join ',')"

# Verificar alcance desde WSL (IP de puerta de enlace)
wsl -e bash -c 'GW=$(ip route | awk "/default/ {print \$3; exit}"); curl -s -m 5 "http://$GW:8006/health" | head -c 120; echo'
```

- **Seguridad:** `--host 0.0.0.0` es necesario para que WSL alcance Xavier. La API exige `X-Xavier-Token`; restringir el puerto 8006 en Windows Firewall a la interfaz de WSL si no se necesita acceso desde la LAN.
- `/health` puede devolver `status=unhealthy` de forma transitoria por `degraded_reasons: ["host:cpu"]`; validar que `embedding.status` y `llm.status` sigan `healthy`.
- El store activo es `E:\proyectosSWAL\apps\xavier\data`; no lanzar dos servidores HTTP sobre el mismo store. (Puede existir un proceso `xavier mcp` stdio independiente.)

## 5. Fase 2 — Gestalt en WSL (binario, wrappers y entorno)

```bash
# Compilar e instalar el binario real (no pisa el wrapper)
cd /mnt/e/proyectosSWAL/apps/gestalt
cargo build --release -p gestalt_cli --bin gestalt_cli
install -m 755 target/release/gestalt_cli "$HOME/.local/bin/gestalt.real"
```

Crear `~/.local/bin/gestalt` (wrapper que carga `xavier.env`, resuelve `XAVIER_URL` y ejecuta el binario real):

```bash
#!/usr/bin/env bash
set -euo pipefail
ENV_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/gestalt/xavier.env"
if [ -f "$ENV_FILE" ]; then
  set -a
  # shellcheck disable=SC1090
  . "$ENV_FILE"
  set +a
fi
if [ -z "${XAVIER_URL:-}" ] || [ "${XAVIER_URL:-}" = "auto" ]; then
  GW="$(ip route 2>/dev/null | awk '/default/ {print $3; exit}' || true)"
  if [ -n "${GW:-}" ]; then
    export XAVIER_URL="http://${GW}:8006"
  fi
fi
export PATH="$HOME/.local/bin:$PATH"
exec "$HOME/.local/bin/gestalt.real" "$@"
```

Crear `~/.local/bin/xavier` (shim de compatibilidad para Xavier 0.2.30; ver Apéndice A) y `~/.local/bin/gestalt-autostart.sh` (ver Fase 6). Permisos `755`.

Crear el archivo de entorno sin imprimir el token y con permisos estrictos:

```powershell
$token = $env:XAVIER_TOKEN
if (-not $token -or $token.Length -lt 32) { throw 'XAVIER_TOKEN inválido' }
"XAVIER_TOKEN=$token`n" | & wsl.exe -e bash -c 'umask 077; mkdir -p "$HOME/.config/gestalt"; tr -d "\r" > "$HOME/.config/gestalt/xavier.env"'
wsl -e bash -c 'chmod 600 "$HOME/.config/gestalt/xavier.env"; python3 - <<"PY"
from pathlib import Path
lines = (Path.home()/".config/gestalt/xavier.env").read_text().splitlines()
assert len(lines) == 1 and lines[0].startswith("XAVIER_TOKEN=")
v = lines[0].split("=",1)[1]
print("perm_ok token_len=%d all_hex=%s" % (len(v), all(c in "0123456789abcdefABCDEF" for c in v)))
PY'
```

Wrapper Windows `C:\Users\belal\.local\bin\gestalt.cmd`:

```bat
@echo off
wsl.exe --exec /home/belal/.local/bin/gestalt %*
```

Verificación: `wsl -e bash -lc 'command -v gestalt; gestalt --version; command -v xavier; xavier --version'` y `Get-Command gestalt` en PowerShell.

> **Compatibilidad Xavier CLI 0.2.30:** `gestalt-router` invoca `xavier recall ... --json` y `xavier remember ...`, pero Xavier 0.2.30 expone `add` y `recall` sin `--json`. El wrapper local traduce `remember`→`add` y convierte la salida de `recall` a JSON. Es un parche de entorno; el arreglo nativo queda como seguimiento en Gestalt.

## 6. Fase 3 — Configuración del colector y bookmarks

`.gestalt/collectors.toml` (local, ignorado por git). Verificado para este host:

```toml
bus_url = "http://127.0.0.1:8081"
project_id = "default"
poll_interval_ms = 2500

[[sources]]
name = "claude_code"
root_dir = "/mnt/c/Users/belal/.claude/projects"
extensions = ["jsonl"]
enabled = true

[[sources]]
name = "codex"
root_dir = "/mnt/c/Users/belal/.codex/sessions"
extensions = ["jsonl"]
enabled = true

# OpenCode/T3 Code usan SQLite (opencode.db), no parseable por el colector.
# El log genérico opencode.log genera cientos de eventos log_line ruidosos: desactivado.
[[sources]]
name = "opencode"
root_dir = "/mnt/c/Users/belal/.local/share/opencode/log"
extensions = ["log"]
enabled = false

# Gemini CLI no existe en el perfil Windows actual (solo logs viejos en WSL).
[[sources]]
name = "gemini_cli"
root_dir = "/mnt/c/Users/belal/.gemini/tmp"
extensions = ["jsonl", "json"]
enabled = false

[[sources]]
name = "antigravity"
root_dir = "/mnt/c/Users/belal/.gemini/antigravity-cli/log"
extensions = ["log"]
enabled = true
```

**Sembrar bookmarks al EOF antes del primer arranque** para evitar releer ~45 MB de Claude + ~18 MB de Codex (y no inundar el bus/Xavier). El colector guarda `offsets` + `fingerprints {len, modified_secs}` en `.gestalt/bookmarks.json`:

```bash
python3 - <<'PY'
import json, os, tomllib
from pathlib import Path
repo = Path("/mnt/e/proyectosSWAL/apps/gestalt")
cfg = tomllib.loads((repo / ".gestalt/collectors.toml").read_text(encoding="utf-8"))
bookmarks = {"offsets": {}, "fingerprints": {}}
for src in cfg.get("sources", []):
    if not src.get("enabled", True):
        continue
    root = Path(os.path.expanduser(src["root_dir"]))
    if not root.is_dir():
        continue
    exts = {e.lower() for e in src.get("extensions", ["jsonl", "log"])}
    files, stack = [], [(root, 0)]
    while stack:
        d, depth = stack.pop()
        try:
            entries = list(d.iterdir())
        except OSError:
            continue
        for entry in entries:
            try:
                if entry.is_dir() and not entry.is_symlink():
                    if depth < 6:
                        stack.append((entry, depth + 1))
                elif entry.is_file() and not entry.is_symlink():
                    if entry.suffix.lstrip(".").lower() in exts:
                        files.append(entry)
            except OSError:
                continue
    for f in files:
        st = f.stat()
        key = str(f)
        bookmarks["offsets"][key] = st.st_size
        bookmarks["fingerprints"][key] = {"len": st.st_size, "modified_secs": int(st.st_mtime)}
out = repo / ".gestalt/bookmarks.json"
tmp = out.with_suffix(".json.tmp")
tmp.write_text(json.dumps(bookmarks, indent=2), encoding="utf-8")
os.replace(tmp, out)
print("seeded_files", len(bookmarks["offsets"]))
PY
```

Comprobar fuentes: `cd /mnt/e/proyectosSWAL/apps/gestalt && gestalt observe --status`.

**Autenticación del bus:** el build base no enviaba cabecera de token; PR #748 añade `Authorization: Bearer` al colector leyendo `GESTALT_BUS_TOKEN` (o el legacy `GESTALT_API_TOKEN`). En local se mantiene el bus en `127.0.0.1` sin token (`bus-security.toml` permite loopback). Para endurecer: definir el mismo `GESTALT_BUS_TOKEN` (>=32 chars) en el entorno del bus y del colector (p. ej. en `xavier.env`, que ambos wrappers cargan), reiniciar ambos servicios y verificar dashboard/CLI. No hacerlo con builds previos a #748: el colector recibiría `401`, avanzaría bookmarks y perdería eventos. Si se configura un `token_env_var` personalizado en `bus-security.toml`, el colector solo lee los nombres estándar.

## 7. Fase 4 — Servicios systemd de usuario

Unidades locales en `~/.config/systemd/user/` (los `WorkingDirectory` apuntan al repo para cargar `.gestalt/*.toml` y bookmarks):

```ini
# ~/.config/systemd/user/gestalt-bus.service
[Unit]
Description=Gestalt Shadow Event Bus (HTTP 127.0.0.1:8081 + Dashboard)
After=network.target

[Service]
Type=simple
WorkingDirectory=/mnt/e/proyectosSWAL/apps/gestalt
ExecStart=%h/.local/bin/gestalt bus serve --host 127.0.0.1 --port 8081
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
```

```ini
# ~/.config/systemd/user/gestalt-observe.service
[Unit]
Description=Gestalt Shadow Log Collector (read-only incremental tail)
After=gestalt-bus.service
Wants=gestalt-bus.service

[Service]
Type=simple
WorkingDirectory=/mnt/e/proyectosSWAL/apps/gestalt
ExecStart=%h/.local/bin/gestalt observe collect
Restart=on-failure
RestartSec=5
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
```

`ExecStart` usa el wrapper `~/.local/bin/gestalt`, que carga `xavier.env` y resuelve `XAVIER_URL`; por eso el bus ve `XAVIER_TOKEN` y arranca el `XavierEventSink`. **`observe` sin subcomando no colecta**; debe ser `observe collect` (el template del repo estaba mal y se corrigió en PR #745).

```bash
systemctl --user daemon-reload
systemctl --user enable --now gestalt-bus.service gestalt-observe.service
systemctl --user is-active gestalt-bus.service gestalt-observe.service
journalctl --user -u gestalt-bus.service -u gestalt-observe.service -n 30 --no-pager
ss -ltn | grep ':8081\b'
curl -s http://127.0.0.1:8081/healthz; echo
curl -s -o /dev/null -w 'dashboard=%{http_code}\n' http://127.0.0.1:8081/dashboard
```

## 8. Fase 5 — Verificación end-to-end

```bash
cd /mnt/e/proyectosSWAL/apps/gestalt
export PATH="$HOME/.local/bin:$PATH"
gestalt doctor

# Estado del bus/StateDb (ruta de state.db: ~/.gestalt/state.db)
python3 - <<'PY'
import os, sqlite3
p = os.path.expanduser("~/.gestalt/state.db")
con = sqlite3.connect(f"file:{p}?mode=ro", uri=True)
print("timeline", con.execute("select count(*) from timeline").fetchone()[0])
for row in con.execute("select seq, agent_id, event_type, project from timeline order by seq desc limit 5"):
    print(row)
PY

# APIs del dashboard
for p in /api/dashboard/events?limit=5 /api/dashboard/thinking /api/dashboard/quota /api/events?limit=5; do
  curl -s -o /dev/null -w "$p -> %{http_code}\n" "http://127.0.0.1:8081$p"
done
```

**Smoke test aislado** (proyecto temporal, sin tocar logs reales):

```bash
TMP=$(mktemp -d); mkdir -p "$TMP/.gestalt" "$TMP/logs"
cat > "$TMP/.gestalt/collectors.toml" <<EOF
bus_url = "http://127.0.0.1:8081"
project_id = "smoke"
poll_interval_ms = 500

[[sources]]
name = "collector_smoke"
root_dir = "$TMP/logs"
extensions = ["jsonl"]
enabled = true
EOF
printf '%s\n' '{"sessionId":"smoke-1","type":"tool_use","model":"smoke-model","summary":"smoke event","timestamp":"2026-12-17T23:45:00Z"}' > "$TMP/logs/session.jsonl"
(cd "$TMP" && gestalt observe collect --once --bus-url http://127.0.0.1:8081)
# Debe mostrar: [shadow] collected=1 delivered=1 warnings=0
rm -rf "$TMP"
```

Verificar en Xavier que el evento quedó como memoria `kind=execution` (contar memorias antes/después y buscar por texto; no imprimir el token):

```bash
set -a; . "$HOME/.config/gestalt/xavier.env"; set +a
GW=$(ip route | awk '/default/ {print $3; exit}')
curl -s -H "X-Xavier-Token: $XAVIER_TOKEN" "http://$GW:8006/v1/memories?limit=1" \
  | python3 -c 'import sys,json; print("total_memories", json.load(sys.stdin).get("total_memories"))'
curl -s -H "X-Xavier-Token: $XAVIER_TOKEN" -H 'Content-Type: application/json' \
  -d '{"query":"smoke event","limit":3,"mode":"hybrid"}' \
  "http://$GW:8006/v1/memories/search" | python3 -c 'import sys,json; d=json.load(sys.stdin); print("count", d.get("count"))'
```

**Instantánea verificada (2026-12-18):** ambos servicios `active`; `gestalt doctor` → `Healthy`; `/healthz` ok; dashboard `200`; `timeline=170` tras el lote de prueba de 50 eventos (`delivered=50` en <1 s, +50 filas); los 50 POST llegaron a Xavier según su log (`Add memory request` = 50), pero Xavier aplicó su cuota de auto-captura (`per_window=60`/hora) y persistió 19 (38075 → 38094), descartando 31 con `WARN gestalt bus auto-capture quota reached`. Pruebas previas: 2 eventos smoke recuperados por búsqueda en Xavier y `Bus → Xavier sink connected (Xavier :8006)` en el journal. El lote de 50 valida PR #748 (sink asíncrono) y también muestra que la cuota de Xavier es el siguiente límite a tunear si se necesita más caudal.

## 9. Fase 6 — Arranque persistente (Windows + WSL)

Archivos creados:

- `C:\Users\belal\bin\start-xavier-daemon.ps1` (invocado por `Startup\launch-xavier-core.vbs`, ya existente): arranca Ollama si `:11434` no escucha, arranca Xavier HTTP en `:8006` (`--mcp-port 0 --host 0.0.0.0`) si no escucha, requiere `XAVIER_TOKEN` en el entorno Windows y registra resultado en `%LOCALAPPDATA%\Xavier\logs\gestalt-autostart.log`.
- `C:\Users\belal\bin\start-gestalt-wsl.ps1` + `Startup\launch-gestalt-wsl.vbs`: lanza `wsl.exe -d Debian -u belal --exec /home/belal/.local/bin/gestalt-autostart.sh`.
- `~/.local/bin/gestalt-autostart.sh`: arranca (idempotente) las unidades `gestalt-bus` y `gestalt-observe`, y mantiene viva la distro con `sleep infinity` si no hay otro keeper.
- `Startup\Ollama.lnk` y `Hermes WSL Background.lnk` ya existían. **Pendiente/roto:** `Startup\Xavier.lnk` apunta a `C:\Users\belal\bin\xavier-panel.exe` (inexistente); repararlo o eliminarlo manualmente (no afecta al servicio HTTP).

```bash
# En WSL: keepalive de usuario para que systemd --user sobreviva sin sesión
loginctl enable-linger belal
# Prueba idempotente desde Windows
powershell.exe -NoProfile -ExecutionPolicy Bypass -File 'C:\Users\belal\bin\start-xavier-daemon.ps1'
powershell.exe -NoProfile -ExecutionPolicy Bypass -File 'C:\Users\belal\bin\start-gestalt-wsl.ps1'
wsl -e bash -c 'systemctl --user is-active gestalt-bus.service gestalt-observe.service; pgrep -af "sleep infinity"'
```

Checklist tras reiniciar Windows: `ollama` escuchando en 11434, `xavier` en 8006 (`/health` ok), WSL `Running`, bus en 8081 (`/healthz` ok), collector activo y `gestalt doctor` Healthy.

## 10. Operación diaria y mantenimiento

```bash
# Estado / logs
systemctl --user status gestalt-bus gestalt-observe --no-pager
journalctl --user -u gestalt-observe -f
journalctl --user -u gestalt-bus -f

# Reiniciar tras cambiar binario/config
systemctl --user restart gestalt-bus gestalt-observe

# Actualizar binario sin romper el wrapper
cd /mnt/e/proyectosSWAL/apps/gestalt && git pull --ff-only
cargo build --release -p gestalt_cli --bin gestalt_cli
install -m 755 target/release/gestalt_cli "$HOME/.local/bin/gestalt.real"
systemctl --user restart gestalt-bus gestalt-observe

# Backup local de estado/config (no contiene el token; el token vive en xavier.env)
mkdir -p ~/gestalt-backup && cp -a .gestalt ~/gestalt-backup/ && cp ~/.gestalt/state.db* ~/gestalt-backup/
```

- El archivo `~/.config/gestalt/xavier.env` no se versiona ni se imprime. Si se rota el token: actualizar el entorno de usuario de Windows, reescribir `xavier.env` con el mismo procedimiento seguro, reiniciar Xavier y las unidades de Gestalt.
- El token sigue en `C:\Users\belal\AppData\Local\Xavier\start-xavier.bat`; borrar el archivo y rotar el token cuando no se necesite compatibilidad.

## 11. Rollback

```bash
# WSL: detener y deshabilitar servicios de usuario
systemctl --user disable --now gestalt-observe.service gestalt-bus.service
# (opcional) restaurar binario anterior: cp gestalt.real.bak ~/.local/bin/gestalt.real
```

- Deshabilitar el autostart: renombrar/quitar `Startup\launch-gestalt-wsl.vbs` y `Startup\launch-xavier-core.vbs` (mantener `Ollama.lnk`/Xavier si se desea).
- Detener procesos Windows si se requiere: `Stop-Process` sobre el PID que escucha en `8006`/`11434`.
- El rollback de Gestalt **no borra** memorias ya enviadas a Xavier ni `state.db`/bookmarks; restaurar desde backup (`xavier backup` para Xavier) si se necesita volver a un estado anterior.
- No hay migraciones de esquema ni cambios de datos en el repo; el código de `main` permanece en `v1.0.0`/`16820f2` salvo los PRs aprobados.

## 12. Riesgos y limitaciones conocidas

| Riesgo / limitación | Impacto | Mitigación / estado |
|---|---|---|
| IP de puerta de enlace WSL cambia tras reinicio | WSL no alcanza Xavier | El wrapper resuelve `XAVIER_URL` dinámicamente con `ip route`; verificar firewall si falla |
| Xavier en `0.0.0.0:8006` | Exposición potencial a LAN | Requiere token; restringir firewall a la interfaz WSL; preferir loopback si no se usa WSL |
| `/health` de Xavier con `host:cpu` | Estado global `unhealthy` transitorio | Validar `embedding.status` y `llm.status`; no afecta datos |
| CLI Xavier 0.2.30 sin `remember`/`recall --json` | Comandos F04 (`gestalt decide`/Thinking Loop) fallan sin shim | Wrapper local traduce; seguimiento: compatibilidad nativa en `gestalt-router` |
| Colector sin cabecera de auth (build base) | Si se define `GESTALT_BUS_TOKEN`, recibe 401 y avanza bookmarks perdiendo eventos | Resuelto en PR #748: el colector lee `GESTALT_BUS_TOKEN`/`GESTALT_API_TOKEN` y envía `Authorization: Bearer`; no definir token con builds previos |
| Batch HTTP (timeout cliente 2 s) acoplado al sink Xavier síncrono | En lotes grandes el cliente marca `delivered=0`; el bus persiste todo pero solo alcanza a reenviar parte a Xavier (observado con 118 `log_line` de OpenCode) | Resuelto en PR #748: el sink se despacha en tarea separada; verificado con lote de 50 (`delivered=50` en <1 s, 50 peticiones a Xavier). El reenvío sigue siendo secuencial (~1-3 s/evento según carga) |
| Cuota de auto-captura de Xavier (`per_window=60`, `window_secs=3600`) | Xavier descarta eventos del bus por encima de 60/hora (`WARN gestalt bus auto-capture quota reached`) aunque el bus los envió | Mantener fuentes ruidosas desactivadas; si se necesita más caudal, definir `XAVIER_BUS_QUOTA_PER_WINDOW` / `XAVIER_BUS_QUOTA_WINDOW_SECS` en el entorno de Xavier (0 desactiva) o usar ingesta consolidada; el bus conserva los eventos en StateDb para replay |
| OpenCode/T3 Code usan SQLite (`opencode.db`) | No hay parser de sesiones para ellos; `opencode.log` es ruido | Fuente `opencode` desactivada por defecto; futuro parser SQLite |
| Config local `.gestalt/*.toml` y `bookmarks.json` ignorados por git | Se pierden al limpiar el checkout | Backup local; documentado en este plan |
| `Xavier.lnk` de Startup roto y `.bat` con secreto | Autostart confuso / fuga de token | `launch-xavier-core.vbs` ya funciona con el script creado; reparar/quitar `Xavier.lnk`; borrar `.bat` y rotar token |
| `docs/STATE.md`/`ROADMAP.md` con drift | Confusión de estado | Fuera de alcance de este rollout; actualizar en PR aparte |

## 13. Feedback post-rollout (2026-12-18)

Revisión crítica del rollout tras la primera validación; ajustes aplicados y afinaciones recomendadas.

**Fase 2 aplicada (2026-12-18)**

- PRs #744, #745, #746 y #748 mergeados en `main` (`9d7a2a8`); PR #749 añade tests de regresión del sink asíncrono y del header `Authorization: Bearer` del colector.
- PR #748: `POST /api/events/batch` persiste en SQLite y despacha el sink a Xavier en segundo plano; el colector envía `Authorization: Bearer` cuando hay token configurado. Binario local actualizado y servicios reiniciados; `gestalt doctor` Healthy y lote de 50 eventos (`delivered=50`, timeline +50, 50 peticiones a Xavier).
- **Seguridad local:** eliminado `C:\Users\belal\AppData\Local\Xavier\start-xavier.bat` (token en claro) y movido el `Startup\Xavier.lnk` roto a `C:\Users\belal\bin\startup-backup\Xavier.lnk.bak`. `launch-xavier-core.vbs` y `launch-gestalt-wsl.vbs` quedan como entradas válidas de Startup.
- **Cuota Xavier:** ajustada a `XAVIER_BUS_QUOTA_PER_WINDOW=300` / `XAVIER_BUS_QUOTA_WINDOW_SECS=3600` (variable persistente de usuario + default en `start-xavier-daemon.ps1`); Xavier HTTP reiniciado y probe post-reinicio persistido y recuperable por búsqueda (`38096 → 38097`, `seq 171`).
- Fuente `opencode.log` desactivada para evitar cientos de `log_line` ruidosos; bookmarks sembrados al EOF. Backup del binario previo en `~/.local/bin/gestalt.real.bak-f07`.

**Feedback / afinaciones pendientes (por prioridad)**

1. **Rotación de token (alta, manual):** el `.bat` con el token en claro ya fue eliminado, pero si se quiere invalidar cualquier copia previa hay que generar un token nuevo, actualizar el entorno de usuario de Windows y `~/.config/gestalt/xavier.env`, y reiniciar Xavier/bus (revisando otros consumidores).
2. **Cuota de Xavier (seguimiento):** valor actual 300 eventos/hora (`0` desactiva); vigilar `WARN gestalt bus auto-capture quota reached` y la memoria de Xavier; no reactivar `opencode.log` sin parser/consolidación.
3. **Compatibilidad CLI Xavier (media):** Xavier 0.2.30 no tiene `remember` ni `recall --json`; el shim local funciona, pero convendría que `gestalt-router` detecte la versión/flags y tenga un camino nativo sin wrapper.
4. **Parser SQLite (media):** OpenCode/T3 Code guardan sesiones en `opencode.db`; añadir un parser dedicado permitiría capturar su actividad real sin el ruido de `opencode.log`.
5. **Latencia del sink (media):** el reenvío secuencial a Xavier tarda ~1-3 s por evento con el store actual; si crece el volumen, añadir concurrencia acotada o batching/embedding en lote del lado de Xavier.
6. **Tests adicionales (baja):** además de PR #749, cubrir end-to-end el bus con `GESTALT_BUS_TOKEN` real y el replay de eventos retenidos.
7. **Persistencia (baja):** validar un reinicio real de Windows con los VBS de Startup; opcionalmente migrar a Tarea Programada.
8. **Documentación (baja):** `docs/STATE.md`/`docs/ROADMAP.md` siguen con drift (versión/F01-only/Orca); actualizar en PR aparte.

## 14. Fase F08 — Captura T3 Code/OpenCode y monitor (2026-12-18)

**Estado:** implementada, desplegada en local y verificada en vivo (colector Windows + bus WSL + Xavier).

### Arquitectura y PRs

| Capacidad | PR(s) | Implementación |
|---|---|---|
| Estado durable del colector | #751 | `gestalt-state/src/shadow_store.rs`: `ShadowStore` (sources, cursors, seen, aggregates, outbox, receipts, `xavier_deliveries`) sobre `StateDb`; límite cursor 1 MiB (#762). |
| Fuente OpenCode + privacidad/agregación | #752 | `gestalt-router/src/shadow/{mod,opencode,privacy,aggregate,sqlite_reader}.rs`: SQLite `READ_ONLY` + WAL, bootstrap `active_only`, cursores keyset, resúmenes por plantilla sin prompts/argumentos/resultados, seudónimos HMAC, `event_id` determinista, `session_activity` consolidado. |
| Proyecciones T3 + correlación | #755, #759 | `shadow/t3.rs` y `correlator.rs`: runs/threads/proveedor, `nativeThreadRef.nativeId`→OpenCode, timestamps TEXT ISO‑8601 UTC (`unixepoch`), exclusión de `provider=opencode` para no duplicar. |
| Recibos durables de ingreso | #754 | `POST /api/events/batch` devuelve `receipts[]` y deduplica por `metadata.event_id` de forma durable (`shadow_receipts`); eventos legacy con `dedup_key` no se tratan como F08 (#761). |
| Entrega verificada Xavier | #753, #756, #760 | `XavierClient::get_memory`, `deliver_event_verified` (POST + GET por id + comparación exacta; cuota sospechosa→retry), y un único `xavier_delivery_worker` que reclama pendientes al arrancar y periódicamente los rezagados/retry. |
| Perfil Windows + deploy | #757 | `gestalt observe collect --profile windows-sqlite [--once] [--state-db PATH]`, `[sqlite]` en `collectors.toml`, ejemplo config, `scripts/install-shadow-windows.ps1` (tarea `GestaltShadowCollector` AtLogOn). |
| Observabilidad | #756 | API protegida `GET /api/observe/status`, `/api/observe/sessions?active_within_secs=900`, `/api/observe/delivery/{event_id}`; tarjeta en dashboard; `gestalt observe --status` incluye sección `sqlite`. |
| Fixes de integración en vivo | #758, #761, #762 | `task_api::serve_with_shutdown` inicializa `ShadowStore`; solo `metadata.event_id` identifica F08; cursores grandes (T3 ~17 KB) aceptados hasta 1 MiB. |

### Despliegue local verificado

1. **Binario Windows nativo** (el host no tiene `link.exe` MSVC; se usa el target GNU ya instalado en WSL):
   ```bash
   wsl -e bash -lc 'cd /mnt/e/proyectosSWAL/apps/gestalt && cargo build --release --target x86_64-pc-windows-gnu -p gestalt_cli --bin gestalt_cli'
   ```
   Instalado en `%LOCALAPPDATA%\gestalt\bin\gestalt.exe` (también válido copiar `target\release\gestalt_cli.exe` si se compila con Visual Studio Build Tools C++).
2. **Config local** `.gestalt/collectors.toml` (ignorada por git): sección `[sqlite]` con `profile = "windows-sqlite"`, `bootstrap = "active_only"`, y sources:
   - `opencode` / `opencode_v2` → `~/.local/share/opencode/opencode.db`
   - `t3` / `t3_projection_v2` → `~/.t3/userdata/statev2.sqlite`
   El ejemplo completo está en `.gestalt/collectors.toml.example`; las fuentes legacy (`[[sources]]`) siguen intactas.
3. **Tarea programada de usuario:**
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File E:\proyectosSWAL\apps\gestalt\scripts\install-shadow-windows.ps1 `
     -BinaryPath "$env:LOCALAPPDATA\gestalt\bin\gestalt.exe" -RepoRoot E:\proyectosSWAL\apps\gestalt
   Start-ScheduledTask -TaskName GestaltShadowCollector
   ```
   Log: `%LOCALAPPDATA%\gestalt\logs\shadow-collector.log`; no guarda secretos en argumentos.
4. **Bus WSL:** el wrapper `~/.local/bin/gestalt` carga `~/.config/gestalt/xavier.env` y resuelve `XAVIER_URL`; `gestalt-bus.service` y `gestalt-observe.service` activos. El worker de Xavier arranca en `task_api::serve_with_shutdown` cuando hay `sink` y `ShadowStore`.
5. **Keepalive WSL:** ejecutar `C:\Users\belal\bin\start-gestalt-wsl.ps1` (o el VBS de Startup) antes de operar; sin `sleep infinity` la distro puede apagarse entre comandos y el bus se reinicia. El worker ahora recupera `xavier_deliveries` pendientes al arrancar.

### Comandos de monitorización y verificación

```powershell
# Una pasada del colector (sin dejarlo en background)
& "$env:LOCALAPPDATA\gestalt\bin\gestalt.exe" observe collect --profile windows-sqlite --once

# Estado del bus + shadow/Xavier (protegido por bus-security; loopback permitido sin token)
Invoke-RestMethod http://127.0.0.1:8081/api/observe/status | ConvertTo-Json -Depth 6
Invoke-RestMethod 'http://127.0.0.1:8081/api/observe/sessions?active_within_secs=900' | ConvertTo-Json -Depth 6
Invoke-RestMethod http://127.0.0.1:8081/api/observe/delivery/<event_id> | ConvertTo-Json -Depth 6
```

```bash
# Estado local (cursor/outbox) y estado WSL
cd /mnt/e/proyectosSWAL/apps/gestalt
gestalt observe --status
systemctl --user status gestalt-bus gestalt-observe --no-pager
journalctl --user -u gestalt-bus -u gestalt-observe -f
```

### Instantánea verificada (2026-12-18)

- `gestalt_cli.exe observe collect --profile windows-sqlite --once` → `sources=2 events=22 enqueued=22 delivered=22 pending=0 warnings=0`; posteriores ciclos automáticos sin warnings.
- Store local Windows (`~/.gestalt/shadow-collector.db`): `shadow_sources=2` activas (`opencode:v1`, `t3:v1`), **cursores persistidos** (`opencode` ~1–3 KB, `t3` ~16.8 KB; fijado #762), `shadow_outbox` todo `acked` (opencode 91 + t3 22 = 113), `shadow_seen=113`.
- Store central WSL (`~/.gestalt/state.db`): snapshot `timeline=577`, `shadow_receipts=116`, `xavier_deliveries`: **116 `verified`**, `pending=0`, `retry=0`.
- `/api/observe/sessions?active_within_secs=900`: **5 sesiones activas** (`shadow-opencode`, `shadow-codex`, `shadow-antigravity`), todas con `xavier_states.verified>0`; la sesión Gestalt activa se recupera por alias `oc_a8dcba5dc9f5c739`.
- `GET /v1/memories/{remote_id}` de Xavier confirmó contenido `[session_resumed] shadow-opencode …` y `status=ok`; la búsqueda híbrida puede tardar en indexar pero la verificación exacta es la fuente de verdad.
- Fix en vivo #761: el colector legacy Codex/Claude emite `metadata.dedup_key`; antes se confundía con `event_id` F08 y enrutaba 134 eventos legacy al worker verificado. Ahora solo `metadata.event_id` identifica F08; los legacy mantienen sink y dedup históricos.
- Fix en vivo #758: el servidor de producción (`task_api.rs`) construía `BusState` con `shadow_store: None`; ahora crea `ShadowStore` fail-open. #760 añadió el worker de recuperación (verificado: 13 pendientes pasaron a `verified` tras reiniciar el bus).

### Operación y rollback F08

- Para actualizar binario Windows: recompilar (ver arriba), detener la tarea (`Stop-ScheduledTask -TaskName GestaltShadowCollector`), matar `gestalt.exe` si quedó vivo, copiar el exe y `Start-ScheduledTask`.
- La tarea `GestaltShadowCollector` solo se registra/arranca; `scripts/install-shadow-windows.ps1 -Uninstall` la elimina.
- Rollback F08: deshabilitar `[sqlite]` en `.gestalt/collectors.toml` (o `Stop-ScheduledTask`+`Uninstall`), retirar `[sqlite]` si se desea; el bus y Xavier legacy siguen funcionando. Para borrar estado local Windows: detener colector y borrar `%USERPROFILE%\.gestalt\shadow-collector.db*`; el estado central mantiene timeline/history.

## Apéndice A — `~/.local/bin/xavier` (shim CLI para Xavier 0.2.30)

```bash
#!/usr/bin/env bash
set -u
XEXE="/mnt/c/Users/belal/AppData/Local/agy/bin/xavier.exe"
if [ "${1:-}" = "remember" ]; then
  shift
  exec "$XEXE" add "$@"
fi
if [ "${1:-}" = "recall" ]; then
  shift
  want_json=0
  limit=""
  query_parts=()
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --limit) limit="${2:-}"; shift 2;;
      -l) limit="${2:-}"; shift 2;;
      --offline-ok) shift;;
      --json) want_json=1; shift;;
      *) query_parts+=("$1"); shift;;
    esac
  done
  if [ "$want_json" -eq 1 ]; then
    if [ -n "$limit" ]; then
      out="$("$XEXE" recall --limit "$limit" "${query_parts[@]}" 2>/dev/null)" || true
    else
      out="$("$XEXE" recall "${query_parts[@]}" 2>/dev/null)" || true
    fi
    printf '%s' "$out" | python3 -c '
import sys, json, re
text = sys.stdin.read()
items = []
for line in text.splitlines():
    m = re.match(r"^\s*\d+\.\s+\[\s*([^\]]+?)\s*\]\s+\S+\s+(.*)$", line)
    if m:
        kind = m.group(1).strip() or "memory"
        summary = m.group(2).strip()
        if summary:
            items.append({"id": f"cli-{len(items)+1}", "kind": kind, "summary": summary})
print(json.dumps({"results": items}))
'
    exit 0
  fi
  if [ -n "$limit" ]; then
    exec "$XEXE" recall --limit "$limit" "${query_parts[@]}"
  fi
  exec "$XEXE" recall "${query_parts[@]}"
fi
exec "$XEXE" "$@"
```

## Apéndice B — `~/.local/bin/gestalt-autostart.sh`

```bash
#!/usr/bin/env bash
set -u
export PATH="$HOME/.local/bin:$PATH"
systemctl --user start gestalt-bus.service gestalt-observe.service >>/tmp/gestalt-autostart.log 2>&1 || true
if pgrep -u "$USER" -f 'sleep infinity' >/dev/null 2>&1; then
  exit 0
fi
exec sleep infinity
```
