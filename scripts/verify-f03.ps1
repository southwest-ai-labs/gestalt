$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F03] Verificación Cross-Model Review Gate + QuotaTracker ==="

$required = @(
    "gestalt-router/src/cross_model_review.rs",
    "gestalt-router/src/quota_tracker.rs",
    ".gestalt/review.toml.example",
    ".gestalt/quota.toml.example"
)
foreach ($f in $required) {
    if (-not (Test-Path $f)) {
        Write-Error "ERROR: Falta archivo obligatorio: $f"
        exit 1
    }
}

$shellHits = Select-String -Path "gestalt-router/src/cross_model_review.rs","gestalt-router/src/quota_tracker.rs" -Pattern 'Command::new\("sh"\)|Command::new\("powershell"\)'
if ($shellHits) {
    Write-Error "ERROR: Invocación a shell detectada en módulos F03"
    exit 1
}

foreach ($mod in @("pub mod cross_model_review;", "pub mod quota_tracker;")) {
    if (-not (Select-String -Path "gestalt-router/src/lib.rs" -Pattern $mod)) {
        Write-Error "ERROR: Falta '$mod' en gestalt-router/src/lib.rs"
        exit 1
    }
}

cargo check --workspace
cargo clippy --workspace --all-targets
cargo test -p gestalt-router cross_model_review
cargo test -p gestalt-router quota_tracker
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F03] TODAS LAS VERIFICACIONES PASARON ==="
