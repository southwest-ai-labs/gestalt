$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F02-R1] Verificación Shadow Bus + ACP Tap + Zero-MCP Skills ==="

$required = @(
    "gestalt-router/src/shadow_collector.rs",
    "gestalt-router/src/acp_tap.rs",
    "gestalt-router/src/worktree_hooks.rs",
    ".gestalt/collectors.toml.example",
    ".gestalt/worktree.toml.example",
    "skills/xavier/SKILL.md",
    "skills/gestalt/SKILL.md"
)
foreach ($f in $required) {
    if (-not (Test-Path $f)) {
        Write-Error "ERROR: Falta archivo obligatorio: $f"
        exit 1
    }
}
if (Test-Path "gestalt-router/src/orca_bridge.rs") {
    Write-Error "ERROR: orca_bridge.rs obsoleto aún presente; elimínalo según F02-R1"
    exit 1
}

$shellHits = Select-String -Path "gestalt-router/src/shadow_collector.rs","gestalt-router/src/acp_tap.rs","gestalt-router/src/worktree_hooks.rs" -Pattern 'Command::new\("sh"\)|Command::new\("powershell"\)'
if ($shellHits) {
    Write-Error "ERROR: Invocación a shell detectada en módulos F02-R1"
    exit 1
}

foreach ($mod in @("pub mod shadow_collector;", "pub mod acp_tap;", "pub mod worktree_hooks;")) {
    if (-not (Select-String -Path "gestalt-router/src/lib.rs" -Pattern $mod)) {
        Write-Error "ERROR: Falta '$mod' en gestalt-router/src/lib.rs"
        exit 1
    }
}

cargo check --workspace
cargo clippy --workspace --all-targets
cargo test -p gestalt-router shadow_collector
cargo test -p gestalt-router acp_tap
cargo test -p gestalt-router worktree_hooks
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F02-R1] TODAS LAS VERIFICACIONES PASARON ==="
