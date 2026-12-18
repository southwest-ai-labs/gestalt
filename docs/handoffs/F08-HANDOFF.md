# F08 Handoff — Captura SQLite T3 Code/OpenCode + entrega verificada Xavier + monitor

- **Fecha:** 2026-12-18
- **Diseño base:** agente GPT‑6.3 Astra (solo lectura) + revisión e implementación en subagentes/worktrees aislados.
- **Rama base:** `main` (F07 en `16820f2`; F08 en PRs #751–#757 + fixes #758–#762).
- **Estado:** desplegado y verificado en local (Windows host + WSL2 Debian, Xavier 0.2.30 + Ollama `nomic-embed-text`).

## Entregado

| Área | Archivos clave |
|---|---|
| Estado durable (`ShadowStore`) | `gestalt-state/src/shadow_store.rs` — tablas aditivas `shadow_sources`, `shadow_cursors`, `shadow_seen`, `shadow_aggregates`, `shadow_outbox`, `shadow_receipts`, `xavier_deliveries`; cursores hasta 1 MiB. |
| Fuente OpenCode | `gestalt-router/src/shadow/{mod,opencode,privacy,aggregate,sqlite_reader}.rs` — lectura `SQLITE_OPEN_READ_ONLY` + `query_only`, WAL/busy timeout, bootstrap `active_only`, agregación 60 s, resúmenes plantilla ≤240 chars, metadata ≤2 KiB/evento ≤4 KiB, HMAC de IDs, `event_id` determinista. |
| Fuente T3 + correlación | `gestalt-router/src/shadow/{t3,correlator}.rs` — proyecciones `orchestration_v2_projection_*`, timestamps TEXT ISO‑8601 UTC (`unixepoch(...,'subsec')`), correlación `nativeThreadRef.nativeId`/`run_attempts`, exclusión por defecto `provider=opencode`. |
| Ingreso durable | `gestalt-router/src/event_bus.rs`, `gestalt_cli/src/bus.rs` — `receipts[]` por posición, dedup durable por `metadata.event_id`; legacy `dedup_key` ignorado (#761). |
| Xavier verificado | `gestalt_core/.../xavier/client.rs` (`get_memory`), `xavier_sink.rs` (`build_memory`, `deliver_verified`, `DeliveryOutcome`), `xavier_delivery.rs`, `gestalt_cli/src/xavier_delivery_worker.rs` (worker único + recuperación al arranque). |
| Perfil Windows | `gestalt_cli/src/commands/shadow_sqlite.rs`, `main.rs` (`observe collect --profile windows-sqlite`), `scripts/install-shadow-windows.ps1`, `.gestalt/collectors.toml.example`. |
| Monitor | `gestalt_cli/src/api_routes/observe_status.rs` (`/api/observe/status`, `/sessions`, `/delivery/{id}`), dashboard, `observe --status` extendido. |

## Comportamiento operativo

- **Hot bootstrap:** `active_only`; no backfill de las 92 sesiones OpenCode históricas; emite a lo sumo una señal `session_resumed`/`bootstrap=true` por sesión activa.
- **Privacidad:** nunca captura prompts, respuestas, reasoning, títulos, rutas, argumentos, resultados, errores crudos ni tokens; solo conteos, modelo sanitizado, alias HMAC (`oc_<16hex>`), estados y contadores; redacción adicional en bus y sink.
- **Autoridad por proveedor:** OpenCode (`opencode.db`) es autoridad de su actividad; T3 projection emite lifecycle/actividad consolidada para proveedores no OpenCode (se observaron sesiones `shadow-codex`, `shadow-antigravity`, `shadow-opencode`).
- **Entrega:** el bus encola `xavier_deliveries` en la misma transacción lógica que la timeline; un worker único reclama pendientes/retry (lease 60 s), reconstruye el `BusEvent` desde el timeline vía receipt, hace POST add + GET por id y compara contenido; solo marca `verified` si la lectura coincide. Si no, programa retry con backoff acotado (`min(300s, 2^attempts*2s)`).
- **Cuota Xavier:** `XAVIER_BUS_QUOTA_PER_WINDOW=300` / `WINDOW_SECS=3600` (env usuario Windows + default en `start-xavier-daemon.ps1`); si se alcanza, el worker deja retry (no pierde eventos).

## Verificación local (2026-12-18)

- Build Windows sin MSVC `link.exe` disponible: cross-compile WSL `cargo build --release --target x86_64-pc-windows-gnu -p gestalt_cli --bin gestalt_cli`; instalado en `%LOCALAPPDATA%\gestalt\bin\gestalt.exe`; tarea programada `GestaltShadowCollector` AtLogOn activa y en ejecución.
- Colector: `sources=2 events=22 enqueued=22 delivered=22 pending=0 warnings=0` en `--once`; bucle continuo después `events=23...` sin warnings; store local con cursores `opencode` y `t3` persistidos y outbox 113/113 `acked`.
- Bus/StateDb: `timeline=577`, `shadow_receipts=116`, `xavier_deliveries` **116 verified / 0 pending / 0 retry** (snapshot final de la sesión de validación).
- `/api/observe/sessions?active_within_secs=900`: 5 sesiones activas (`shadow-opencode`, `shadow-codex`, `shadow-antigravity`) con `xavier_states.verified>0`; `GET /v1/memories/{id}` devuelve contenido `[session_resumed] shadow-opencode …` y `status=ok`.
- Recuperación probada: tras reinicio con 13 pendientes, el worker las pasó a `verified`; luego se limpiaron filas legacy mal clasificadas por #761.
- WSL keepalive: si no hay `sleep infinity`, la distro se apaga entre comandos y el bus se reinicia; `start-gestalt-wsl.ps1`/VBS mantiene el keeper. El worker recupera pendientes al arrancar.

## Pendientes / seguimiento

- Rotación manual del `XAVIER_TOKEN` si se quiere invalidar copias previas del antiguo `.bat` (ya eliminado).
- Añadir SRS/requisitos formales F08 y actualizar `docs/STATE.md`/`docs/ROADMAP.md` (drift previo).
- Monitorización continua fuera del proceso (alertas externas); el worker/logs ya registran estados y `/api/observe/*` expone el estado.
- Revisar cuota real de Xavier y latencia de embeddings según volumen; el presupuesto actual es 300/h.
- Rotación de logs de la tarea (`%LOCALAPPDATA%\gestalt\logs\shadow-collector.log`) y validación de arranque tras reinicio real de Windows.
- Tests de integración reales con bases vivas no versionadas (los tests usan fixtures SQLite); opcional test de carga con 500+ mensajes/min.

## Referencias

- Plan de puesta en marcha: [ROLLOUT_GESTALT_XAVIER.md](../plans/ROLLOUT_GESTALT_XAVIER.md) (sección 14).
- Config ejemplo: `.gestalt/collectors.toml.example`.
- Script tarea Windows: `scripts/install-shadow-windows.ps1`.
- PRs: #751 (state store), #752 (OpenCode+privacy/aggregate), #755/#759 (T3+timestamps), #754 (receipts), #753/#756/#760 (Xavier verificado + worker), #757 (perfil/deploy), #758/#761/#762 (fixes).
