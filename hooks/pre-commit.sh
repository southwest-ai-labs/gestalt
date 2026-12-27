#!/usr/bin/env bash
# ──────────────────────────────────────────────────────────
# Gestalt Pre-Commit Hook — Rust Workspace Validation
# Versión: SUPER-ROBUSTO
# Reemplaza el hook pwsh que fallaba en NixOS
# ──────────────────────────────────────────────────────────
set -euo pipefail

REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
cd "$REPO_ROOT"

START_TIME=$(date +%s)
EXIT_CODE=0

# Colores
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
GRAY='\033[0;90m'
NC='\033[0m'

# ── Utils ─────────────────────────────────────────────────
pass()   { echo -e "  ${GREEN}✅${NC} $1"; }
fail()   { echo -e "  ${RED}❌${NC} $1"; EXIT_CODE=1; }
warn()   { echo -e "  ${YELLOW}⚠️${NC} $1"; }
header() { echo -e "\n${CYAN}━━━ $1 ━━━${NC}"; }

# Optional OpenSSL pkg-config setup for Nix hosts
if command -v nix >/dev/null 2>&1; then
    if NIX_OPENSSL_DEV=$(nix eval nixpkgs#openssl.dev --raw 2>/dev/null) && [ -n "$NIX_OPENSSL_DEV" ]; then
        unset OPENSSL_DIR OPENSSL_LIB_DIR OPENSSL_INCLUDE_DIR
        export PKG_CONFIG_PATH="${NIX_OPENSSL_DEV}/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    else
        warn "nix eval nixpkgs#openssl.dev --raw failed; keeping existing PKG_CONFIG_PATH"
    fi
fi

STAGED=$(git diff --cached --name-only || true)

# ── Stage 1: Format Check ────────────────────────────────
header "📐 [1/6] Rust Format Check"
if cargo fmt --all --check 2>&1; then
    pass "cargo fmt: PASS"
else
    fail "cargo fmt: FAIL — run 'cargo fmt --all' to fix"
fi

# ── Stage 2: Clippy Lint Check ───────────────────────────
header "🔎 [2/6] Clippy Lint Check"
if cargo clippy --workspace --all-targets -- -D warnings 2>&1; then
    pass "clippy: PASS"
else
    fail "clippy: FAIL — fix warnings before commit"
fi

# ── Stage 3: Build Check ─────────────────────────────────
header "📦 [3/6] Cargo Build Check"
if cargo check --workspace 2>&1; then
    pass "build: PASS"
else
    fail "build: FAIL — fix compilation errors"
fi

# ── Stage 4: Tests ───────────────────────────────────────
header "🧪 [4/6] Cargo Test (gestalt-state)"
if cargo test -p gestalt-state 2>&1; then
    pass "gestalt-state tests: PASS"
else
    fail "gestalt-state tests: FAIL"
fi

header "🧪 [4b/6] Cargo Test (gestalt-router WS)"
if cargo test -p gestalt-router --test ws_tests -- --test-threads=1 2>&1; then
    pass "WS tests: PASS"
else
    fail "WS tests: FAIL"
fi

header "🧪 [4c/6] Cargo Test (gestalt_cli)"
if cargo test -p gestalt_cli agent_wrapper 2>&1; then
    pass "agent_wrapper tests: PASS"
else
    fail "agent_wrapper tests: FAIL"
fi

header "🧪 [4d/6] Cargo Test (gestalt-ws)"
if cargo test -p gestalt-ws 2>&1; then
    pass "gestalt-ws tests: PASS"
else
    fail "gestalt-ws tests: FAIL"
fi

# ── Stage 5: Staged Subproject Checks ────────────────────
header "🧩 [5/6] Staged Subproject Checks"

SUBPROJECT_CHECKED=false

if printf '%s\n' "$STAGED" | grep -q '^gestalt_swarm/'; then
    SUBPROJECT_CHECKED=true
    if cargo fmt --manifest-path gestalt_swarm/Cargo.toml --check 2>&1; then
        pass "gestalt_swarm fmt: PASS"
    else
        fail "gestalt_swarm fmt: FAIL — run 'cargo fmt --manifest-path gestalt_swarm/Cargo.toml' to fix"
    fi

    if cargo clippy --manifest-path gestalt_swarm/Cargo.toml --all-targets -- -D warnings 2>&1; then
        pass "gestalt_swarm clippy: PASS"
    else
        fail "gestalt_swarm clippy: FAIL — fix warnings before commit"
    fi
fi

if printf '%s\n' "$STAGED" | grep -q '^swal-agent-runner/'; then
    SUBPROJECT_CHECKED=true
    if ! command -v npm >/dev/null 2>&1; then
        fail "swal-agent-runner: FAIL — 'npm' not found; install Node.js/npm and run 'cd swal-agent-runner && npm ci'"
    elif [ ! -d "swal-agent-runner/node_modules" ]; then
        fail "swal-agent-runner: FAIL — swal-agent-runner/node_modules missing; run 'cd swal-agent-runner && npm ci' first"
    else
        if (cd swal-agent-runner && npm run lint 2>&1); then
            pass "swal-agent-runner lint: PASS"
        else
            fail "swal-agent-runner lint: FAIL — fix TypeScript errors before commit"
        fi

        if (cd swal-agent-runner && npm test 2>&1); then
            pass "swal-agent-runner tests: PASS"
        else
            fail "swal-agent-runner tests: FAIL"
        fi
    fi
fi

if ! $SUBPROJECT_CHECKED; then
    pass "subprojects: SKIP (no staged changes in gestalt_swarm/ or swal-agent-runner/)"
fi

# ── Stage 6: Security & Sanity ────────────────────────────
header "🔒 [6/6] Security Checks"

ALL_GOOD=true

# 6a. No .env files
while IFS= read -r f; do
    [ -z "$f" ] && continue
    if echo "$f" | grep -q '\.env$' && [ "$f" != ".env.example" ]; then
        fail "SECURITY: .env files should not be committed ($f)"
        ALL_GOOD=false
    fi
done <<< "$STAGED"

# 6b. No secrets in filenames
while IFS= read -r f; do
    [ -z "$f" ] && continue
    if echo "$f" | grep -qiE '(api.?key|token|secret|password|credential)'; then
        warn "$f may contain credentials"
    fi
done <<< "$STAGED"

# 6c. No large files (>1MB)
while IFS= read -r f; do
    [ -z "$f" ] && continue
    if [ -f "$f" ]; then
        SIZE=$(stat -c%s "$f" 2>/dev/null || stat -f%z "$f" 2>/dev/null || echo 0)
        if [ "${SIZE:-0}" -gt 1048576 ]; then
            warn "Large file staged: $f ($((SIZE/1048576)) MB)"
        fi
    fi
done <<< "$STAGED"

if $ALL_GOOD; then
    pass "security: PASS"
fi

# ── Summary ──────────────────────────────────────────────
ELAPSED=$(( $(date +%s) - START_TIME ))
echo -e "\n${CYAN}═══════════════════════════════════════════${NC}"
if [ $EXIT_CODE -eq 0 ]; then
    echo -e "${GREEN}  ✅ ALL CHECKS PASSED (${ELAPSED}s)${NC}"
else
    echo -e "${RED}  ❌ SOME CHECKS FAILED (${ELAPSED}s)${NC}"
    echo -e "${YELLOW}     Fix issues above and stage changes again.${NC}"
fi
echo -e "${CYAN}═══════════════════════════════════════════${NC}"

exit $EXIT_CODE
