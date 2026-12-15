# Plan Maestro de Cierre e Integración: Gestalt 1.0 + Xavier + Inspiraciones de Orca

**Fecha de inicio:** 2026-12-15  
**Estrategia de entrega:** Paquetes ZIP incrementales por fase (`gestalt-F01-*.zip` .. `gestalt-F06-*.zip`) descargados en `Descargas` e integrados automáticamente por agentes locales sobre ramas dedicadas con verificación estricta.

## Resumen de Fases

| Fase | Paquete ZIP | Objetivo Principal | Criterio de Salida (DoD) |
| :--- | :--- | :--- | :--- |
| **F01** | `gestalt-F01-security-baseline.zip` | Hardening de seguridad, retiro de `gestalt swarm` stub y línea base verificada | `fix/execute-shell-no-sh` mergeado, `oauth` sin fallback leak, `gestalt swarm` bloqueado con mensaje claro, `implementation-score.json` sincronizado con `features.json`, `cargo check/clippy/test` en verde |
| **F02** | `gestalt-F02-orca-bridge-worktree-hooks.zip` | Puente Orca (`FEAT-GT-042` `:42423`) + hooks declarativos `.gestalt/worktree.toml` con caché compartida | Eventos de Orca llegando a Event Bus `:8081` y `XavierEventSink`; worktrees con bootstrap/teardown automático sin duplicar `node_modules` |
| **F03** | `gestalt-F03-cross-model-review-quota.zip` | `CrossModelReviewGate` pre-merge + `QuotaTracker` consciente de suscripciones | Gate automático de revisión con familia de modelo distinta antes de `SerialMergeQueue`; fallback configurable a modelo local/barato por umbral |
| **F04** | `gestalt-F04-xavier-cognitive-loop.zip` | Cierre cognitivo con Xavier (`FEAT-GT-024/026/027/028`) | Inyección universal `XAVIER_CONTEXT` pre-run, memorias `kind=decision`, cron de `ThinkingLoop` y flujo de aprobación de insights |
| **F05** | `gestalt-F05-bus-auth-multiproject-telemetry.zip` | Auth en Bus/WS, multi-proyecto, telemetría y hardening (`FEAT-GT-008/019/020/035`, PR `#646`) | Token auth en `:8081` y `:3001`, scoping `app/{appId}/instance/{instanceId}`, `--telemetry-json` validado contra ADR-003 |
| **F06** | `gestalt-F06-dashboards-wasm-release.zip` | Dashboards Bus/Thinking + preview por worktree + `gestalt-wasm` real (`FEAT-GT-031/032/045/046`) | Reemplazo de `MockGestaltEngine` por WASM compilado, UI operativa en panel Tauri/admin, `README.md` sin `BETA / WIP`, release `v1.0.0` |

## Regla de Handoff entre Fases
Al completar cada fase, el agente local debe generar `docs/handoffs/FXX-HANDOFF.md` con:
1. `BASE_SHA` anterior y `NEW_SHA` del commit/merge.
2. Salida resumida de `verify-fXX`.
3. Lista exacta de archivos modificados y cualquier bloqueador encontrado.
