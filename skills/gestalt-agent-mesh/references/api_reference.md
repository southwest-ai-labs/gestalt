# Gestalt API Reference

This document provides exact `curl` examples and HTTP payload structures for communicating with the Gestalt Event Bus and Task API endpoints.

> **Workspace Context (`Cargo.toml`):** Version `1.0.0` · MSRV Rust `1.89` (Edition 2021) · CLI binary `gestalt_cli` · 12 active workspace crates (`gestalt_core`, `gestalt_cli`, `gestalt_mcp`, `synapse-agentic`, `gestalt-router`, `gestalt-merge`, `gestalt-state`, `gestalt-ws`, `gestalt-search`, `gestalt-proto`, `gestalt-wasm`, `gestalt_acp`).

## Base URL

By default, the Gestalt Event Bus and Task API HTTP server binds to `http://127.0.0.1:8081`.
Substitute the host and port if your local instance is configured differently.
The maximum request body size across all routes is **2 MiB**.

## Authentication

All `/api/*` and `/v1/*` routes are protected by `auth_middleware` (`gestalt_cli/src/bus.rs`).

- **Token environment variable**: `GESTALT_BUS_TOKEN` (default `token_env_var` in `.gestalt/bus-security.toml`), falling back to legacy `GESTALT_API_TOKEN`.
- **Accepted headers** (checked in order):
  - `Authorization: Bearer <token>`
  - `x-gestalt-token: <token>`
- **Unauthenticated routes**: `GET /healthz` and `GET /dashboard` do not require authentication.
- **Loopback default**: When bound to a loopback address (`127.0.0.1`, `::1`, or `localhost`) with `allow_localhost_unauthenticated = true` (default) and no token environment variable set, local requests are permitted without a token. Whenever a token is configured—or when bound to a non-loopback host—requests to `/api/*` and `/v1/*` must present a valid token.
- **Error response (`401 Unauthorized`)**:
  ```json
  {
    "error": "Unauthorized",
    "message": "Invalid or missing Bearer token"
  }
  ```
  If authentication is required (e.g., non-loopback bind or `allow_localhost_unauthenticated = false`) and no token is configured, the server returns `401 Unauthorized` with `"message": "Bus token required but not configured"`.

---

## 1. Health Check (`GET /healthz`)

Unauthenticated liveness probe verifying that the Gestalt Event Bus is reachable.

### Request
```bash
curl -X GET http://127.0.0.1:8081/healthz
```

### Response (`200 OK`)
```json
{
  "status": "ok",
  "service": "gestalt-bus"
}
```

---

## 2. Provider Health (`GET /api/health/providers`)

Verify readiness of configured agent provider CLIs (`claude`, `opencode`, `agy`, `codex`, `wrangler`). Results are cached for 30 seconds; pass `?force=true` to bypass the cache and re-probe every provider.

### Request
```bash
curl -X GET "http://127.0.0.1:8081/api/health/providers?force=true" \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK` when aggregate `status` is `"healthy"` or `"degraded"`, `503 Service Unavailable` when `"unhealthy"`)
```json
{
  "status": "healthy",
  "checked_at": "2026-01-01T12:00:00Z",
  "cached": false,
  "ttl_secs": 30,
  "providers": [
    {
      "provider": "claude",
      "status": "healthy",
      "binary": "claude",
      "path": "/usr/local/bin/claude",
      "version": "1.0.0",
      "api_reachable": true,
      "latency_ms": 42,
      "message": null
    },
    {
      "provider": "opencode",
      "status": "healthy",
      "binary": "opencode",
      "path": "/usr/local/bin/opencode",
      "version": "0.1.0",
      "api_reachable": null,
      "latency_ms": 18,
      "message": null
    }
  ]
}
```

---

## 3. Emit Event (`POST /api/event`)

Post a single `BusEvent` to the Gestalt Event Bus. Required fields are `agent`, `event_type`, and `summary`; optional fields are `run_id`, `project`, `state`, `metadata`, and `ts`.

### Request
```bash
curl -X POST http://127.0.0.1:8081/api/event \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "agent": "hermes",
    "event_type": "tool_invoked",
    "project": "core-backend",
    "run_id": "a1b2c3d4-e5f6-7890-abcd-1234567890ab",
    "state": "Running",
    "summary": "Invoked list_files in core-backend",
    "metadata": {
      "tool_name": "list_files",
      "status": "success",
      "duration_ms": 145
    },
    "ts": "2026-01-01T12:00:00Z"
  }'
```

### Response (`200 OK` — accepted)
```json
{
  "status": "ok",
  "seq": 14052,
  "deduped": false,
  "ts": "2026-01-01T12:00:00Z"
}
```

### Response (`200 OK` — deduplicated)
Duplicate events received within the 300-second deduplication window still return `200 OK` with `"seq": null` and `"deduped": true`:
```json
{
  "status": "ok",
  "seq": null,
  "deduped": true,
  "ts": "2026-01-01T12:00:00Z"
}
```

---

## 4. Emit Event Batch (`POST /api/events/batch`)

Persist an array of `BusEvent` objects in a single SQLite transaction. Events carrying a valid `metadata.event_id` receive durable idempotent receipts in `ShadowStore`.

### Request
```bash
curl -X POST http://127.0.0.1:8081/api/events/batch \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN" \
  -H "Content-Type: application/json" \
  -d '[
    {
      "agent": "claude_code",
      "event_type": "tool_invoked",
      "project": "core-backend",
      "summary": "Ran cargo test",
      "metadata": {
        "event_id": "evt-001",
        "source": "claude_code"
      },
      "ts": "2026-01-01T12:00:00Z"
    }
  ]'
```

### Response (`200 OK`)
```json
{
  "status": "ok",
  "accepted": 1,
  "deduped": 0,
  "seqs": [14053],
  "receipts": [
    {
      "accepted": true,
      "duplicate": false,
      "seq": 14053
    }
  ]
}
```
Replayed events with an existing durable receipt return `{"accepted": false, "duplicate": true, "seq": <existing_seq>}`; legacy hash-deduped events without a durable receipt return `"seq": null`.

---

## 5. Query Events (`GET /api/events`)

Query historical timeline events with optional filters and cursor pagination.

### Query Parameters
- `agent` (optional): Filter by agent ID.
- `event_type` (optional, alias `type`): Filter by event type.
- `project` (optional): Filter by project name.
- `since_seq` (optional): Return events after this sequence number.
- `limit` (optional): Maximum events to return (default `50`, clamped to `1..=500`).

### Request
```bash
curl -X GET "http://127.0.0.1:8081/api/events?project=core-backend&since_seq=14000&limit=50" \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "count": 1,
  "events": [
    {
      "seq": 14001,
      "run_id": "a1b2c3d4-e5f6-7890-abcd-1234567890ab",
      "agent_id": "claude",
      "event_type": "step_progress",
      "payload": "{\"agent\":\"claude\",\"event_type\":\"step_progress\",\"summary\":\"Analyzing directory structure.\"}",
      "created_at": "2026-01-01T12:00:00Z",
      "dedup_hash": "a1b2c3d4...",
      "project": "core-backend"
    }
  ],
  "next_seq": 14001,
  "cursor": 14001
}
```

---

## 6. Submit Task (`POST /api/task`)

Submit a declarative task request to the Gestalt Task API. Gestalt resolves matching agents from `agent-registry.toml` whose capabilities contain all requested `capabilities`, emits a `run_started` bus event, and launches orchestration asynchronously.

### Request Fields
- `task` (string, required): Task description to orchestrate.
- `capabilities` (array of strings, required): Required agent capabilities to match against `agent-registry.toml`.
- `max_parallel` (integer, optional): Maximum concurrent agents (defaults to `4`).

### Request
```bash
curl -X POST http://127.0.0.1:8081/api/task \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "task": "Refactor the authentication middleware in auth.rs",
    "capabilities": ["rust", "code-edit"],
    "max_parallel": 2
  }'
```

### Response (`200 OK`)
```json
{
  "run_id": "a1b2c3d4-e5f6-7890-abcd-1234567890ab",
  "agents": ["claude", "codex"]
}
```

If no registered agents satisfy all requested capabilities, the endpoint returns `404 Not Found` with `"status": "error"`, `"requested_capabilities"`, and `"available_agents"`.

---

## 7. Observability Dashboard (`GET /dashboard`)

Unauthenticated static HTML observability page (`text/html; charset=utf-8`). API calls made by the page to `/api/dashboard/*` use the token entered in the UI.

### Request
```bash
curl -X GET http://127.0.0.1:8081/dashboard
```

---

## 8. Dashboard Events (`GET /api/dashboard/events`)

Return normalized shadow/bus events for the observability dashboard.

### Query Parameters
- `project` (optional): Filter by project scope label.
- `source` (optional): Filter by source/agent ID.
- `event_type` (optional): Filter by event type.
- `limit` (optional): Maximum events returned (default `100`, clamped to `1..=500`).

### Request
```bash
curl -X GET "http://127.0.0.1:8081/api/dashboard/events?project=gestalt&limit=50" \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "total_matched": 1,
  "events": [
    {
      "source": "claude_code",
      "transport": "log_tail",
      "kind": "execution",
      "project_id": "gestalt",
      "session_id": "s1",
      "event_type": "run_finished",
      "model": "claude",
      "status": "Success",
      "summary": "tests passed",
      "origin_file": null,
      "dedup_key": "h1"
    }
  ]
}
```

---

## 9. Dashboard Thinking (`GET /api/dashboard/thinking`)

Return a summary of `.gestalt/pending-insights.json` (the ThinkingLoop insight approval queue).

### Request
```bash
curl -X GET http://127.0.0.1:8081/api/dashboard/thinking \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "pending_count": 1,
  "approved_count": 0,
  "rejected_count": 0,
  "insights": [
    {
      "id": "ins-...",
      "project_id": "gestalt",
      "category": "pattern",
      "content": "Use CLI over MCP",
      "status": "pending",
      "reviewer_note": null
    }
  ]
}
```

---

## 10. Dashboard Quota (`GET /api/dashboard/quota`)

Return today's provider token/request usage compared against `.gestalt/quota.toml` budgets.

### Request
```bash
curl -X GET http://127.0.0.1:8081/api/dashboard/quota \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "window_date": "2026-01-01",
  "fallback_provider": "opencode",
  "providers": [
    {
      "provider": "claude",
      "tokens_used": 12000,
      "requests": 14,
      "daily_token_limit": 500000,
      "usage_pct": 2.4
    }
  ]
}
```

---

## 11. Observe Status (`GET /api/observe/status`)

Aggregate health snapshot of the Event Bus timeline, `ShadowStore` receipts/outbox/sources, and Xavier delivery worker state.

### Request
```bash
curl -X GET http://127.0.0.1:8081/api/observe/status \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "status": "ok",
  "generated_at": "2026-01-01T12:00:00.000Z",
  "shadow": {
    "available": true,
    "healthy": true,
    "health": "healthy",
    "receipts_count": 42,
    "outbox": {
      "pending": 0,
      "claimed": 0,
      "retry": 0,
      "acked": 42,
      "due": 0,
      "oldest_due_at": null
    },
    "xavier": {
      "pending": 0,
      "claimed": 0,
      "retry": 0,
      "sent": 0,
      "verified": 42,
      "due": 0,
      "oldest_due_at": null
    },
    "sources": [],
    "cursor_count": 0
  },
  "timeline_count": 128,
  "last_event": {
    "seq": 128,
    "created_at": "2026-01-01T11:59:58.000Z",
    "agent": "claude_code",
    "event_type": "tool_invoked"
  },
  "sink_configured": true
}
```

---

## 12. Observe Sessions (`GET /api/observe/sessions`)

List active sessions aggregated from recent timeline events using sanitized session aliases.

### Query Parameters
- `active_within_secs` (optional): Look-back window in seconds (default `900`, clamped to `60..=86400`).

### Request
```bash
curl -X GET "http://127.0.0.1:8081/api/observe/sessions?active_within_secs=900" \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "generated_at": "2026-01-01T12:00:00.000Z",
  "active_within_secs": 900,
  "sessions": [
    {
      "session_alias": "sess-abc123",
      "agent": "claude_code",
      "project": "gestalt",
      "model": "claude-sonnet-4",
      "last_event_type": "tool_invoked",
      "last_seq": 128,
      "last_seen_at": "2026-01-01T11:59:58.000Z",
      "events": 12,
      "xavier_states": {
        "verified": 12,
        "pending": 0,
        "claimed": 0,
        "retry": 0,
        "sent": 0
      }
    }
  ]
}
```

---

## 13. Observe Delivery (`GET /api/observe/delivery/{event_id}`)

Inspect the durable `ShadowStore` receipt and Xavier delivery state for a single shadow `event_id` (1–128 characters matching `[A-Za-z0-9._:-]`).

### Request
```bash
curl -X GET http://127.0.0.1:8081/api/observe/delivery/evt-001 \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "status": "ok",
  "event_id": "evt-001",
  "receipt": {
    "event_id": "evt-001",
    "source": "claude_code",
    "timeline_seq": 14053,
    "accepted_at": "2026-01-01T12:00:00Z"
  },
  "xavier_delivery": {
    "event_id": "evt-001",
    "source": "claude_code",
    "state": "verified",
    "remote_id": "xav-123",
    "remote_status": 200,
    "attempts": 1,
    "next_attempt_at": null,
    "last_error": null,
    "created_at": "2026-01-01T12:00:00Z",
    "updated_at": "2026-01-01T12:00:01Z",
    "verified_at": "2026-01-01T12:00:01Z"
  }
}
```

Returns `400 Bad Request` (`invalid_event_id`) if `{event_id}` fails validation, or `404 Not Found` (`not_found`) if neither a receipt nor a delivery record exists.

---

## 14. Admin Status (`GET /api/admin/status`)

Return process memory, active orchestration run count, and StateDb throughput telemetry.

### Request
```bash
curl -X GET http://127.0.0.1:8081/api/admin/status \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "service": "gestalt",
  "status": "healthy",
  "version": "1.0.0",
  "memory": {
    "process_rss_bytes": 48234496,
    "active_state_entries": 0
  },
  "active_worktrees": 1,
  "connected_ws_clients": 0,
  "throughput": {
    "write_count": 256,
    "write_latency_ms": 2,
    "conflict_count": 0,
    "retry_count": 0
  }
}
```

---

## 15. Plugin Manifest (`GET /api/plugin/manifest`)

Return the Xavier integration plugin manifest advertised by Gestalt.

### Request
```bash
curl -X GET http://127.0.0.1:8081/api/plugin/manifest \
  -H "Authorization: Bearer $GESTALT_BUS_TOKEN"
```

### Response (`200 OK`)
```json
{
  "name": "gestalt",
  "version": "1.0.0",
  "description": "Gestalt integration plugin for Xavier",
  "capabilities": [
    "task_routing",
    "event_bus",
    "state_sync"
  ]
}
```
