$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F04] Verificación Ciclo Cognitivo Xavier + Cierre F03 ==="

foreach ($f in @("gestalt-router/src/xavier_cognitive.rs", ".gestalt/cognitive.toml.example")) {
    if (-not (Test-Path $f)) {
        Write-Error "ERROR: Falta archivo obligatorio: $f"
        exit 1
    }
}

$shellHits = Select-String -Path "gestalt-router/src/xavier_cognitive.rs" -Pattern 'Command::new\("sh"\)|Command::new\("powershell"\)'
if ($shellHits) {
    Write-Error "ERROR: Invocación a shell detectada en xavier_cognitive.rs"
    exit 1
}

if (-not (Select-String -Path "gestalt-router/src/lib.rs" -Pattern "pub mod xavier_cognitive;")) {
    Write-Error "ERROR: Falta 'pub mod xavier_cognitive;' en gestalt-router/src/lib.rs"
    exit 1
}

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router xavier_cognitive
cargo test -p gestalt-router quota_tracker
cargo test -p gestalt-router cross_model_review
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F04] TODAS LAS VERIFICACIONES PASARON ==="
