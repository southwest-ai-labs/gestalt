# Plan Maestro v2: Gestalt + Xavier (Zero-MCP, Shadow Bus, CLI + Code Execution)

**Actualizado:** 2026-12-15  
**Principios rectores:**
1. **Agnóstico de herramienta (sin Orca):** Funciona con cualquier CLI/asistente nativo (`Claude Code`, `Google Antigravity`, `OpenCode`, `Codex`, `Gemini CLI`, etc.).
2. **Zero-MCP obligatorio (CLI + Code Execution + Skills ligeras):** Los agentes solo cargan dos skills compactas (`skills/xavier/SKILL.md` y `skills/gestalt/SKILL.md`) y operan por CLI + scripts locales de filtrado, replicando el ahorro de 98–99% de tokens sin cargar esquemas MCP en contexto.
3. **Observabilidad en las sombras (Shadow Bus):** Los agentes nunca tienen que "acordarse" de guardar memoria ni cambiar su flujo. Gestalt recolecta pasivamente desde carpetas de logs/sesiones, hooks nativos no bloqueantes y tap pasivo **ACP (Agent Client Protocol)**, alimentando `StateDb` y `XavierEventSink` en segundo plano.

## Fases Actualizadas (F01 – F06)

| Fase | Paquete ZIP | Objetivo |
| :--- | :--- | :--- |
| **F01** | `gestalt-F01-security-baseline.zip` | Hardening (`fix/execute-shell-no-sh`, OAuth, Dependabot), deprecación de `gestalt swarm` stub y sincronización de `.gitcore` |
| **F02-R1** *(reemplaza F02)* | `gestalt-F02-R1-shadow-collectors-cli-skills.zip` | **Shadow Collector** (tail incremental read-only de carpetas de Claude Code, Codex, OpenCode, Gemini CLI, Antigravity), **ACP Passive Tap** (JSON-RPC sin mutación), hooks `.gestalt/worktree.toml` y **Skills ligeras Zero-MCP** (`skills/xavier/SKILL.md`, `skills/gestalt/SKILL.md`) |
| **F03** | `gestalt-F03-cross-model-review-quota.zip` | `CrossModelReviewGate` pre-merge vía CLI (revisor de familia distinta + tests) + `QuotaTracker` consciente de consumo con fallback a modelos locales |
| **F04** | `gestalt-F04-xavier-cognitive-loop.zip` | Inyección silenciosa `XAVIER_CONTEXT` / consulta CLI compacta (`--json --compact --fields`), memorias `kind=decision`, cron de `ThinkingLoop` y aprobación de insights |
| **F05** | `gestalt-F05-bus-auth-multiproject-telemetry.zip` | Auth por token en Bus/WS (`:8081`/`:3001`), scoping multi-proyecto (`app/{appId}/instance/{instanceId}`), `--telemetry-json` (PR `#646`) y hardening de conflictos (`FEAT-GT-008`) |
| **F06** | `gestalt-F06-dashboards-wasm-release.zip` | Dashboards de Bus/Thinking, `gestalt-wasm` real (sin `MockGestaltEngine`) y release `v1.0.0` |

## Regla de Handoff entre Fases
Al completar cada fase, el agente local debe generar `docs/handoffs/FXX-HANDOFF.md` con:
1. `BASE_SHA` anterior y `NEW_SHA` del commit/merge.
2. Salida resumida de `verify-fXX`.
3. Lista exacta de archivos modificados y cualquier bloqueador encontrado.
