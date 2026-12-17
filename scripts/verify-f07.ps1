$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F07] Verificación de Rendimiento y Despliegue Local ==="

foreach ($f in @("gestalt-router/src/perf_tuning.rs","scripts/deploy-local.ps1","deploy/systemd/gestalt-bus.service")) {
    if (-not (Test-Path $f)) {
        Write-Error "ERROR: Falta archivo obligatorio: $f"
        exit 1
    }
}

if (-not (Select-String -Path "gestalt-router/src/lib.rs" -Pattern "pub mod perf_tuning;")) {
    Write-Error "ERROR: Falta 'pub mod perf_tuning;' en gestalt-router/src/lib.rs"
    exit 1
}

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router perf_tuning
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F07] TODAS LAS VERIFICACIONES PASARON ==="
