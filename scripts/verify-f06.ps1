$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F06] Verificación Dashboards + WASM + Release v1.0.0 ==="

$required = @(
    "gestalt-router/src/dashboard_api.rs",
    "dashboard/index.html",
    "scripts/build-wasm.ps1",
    "docs/RELEASE_NOTES_v1.0.0.md"
)
foreach ($f in $required) {
    if (-not (Test-Path $f)) {
        Write-Error "ERROR: Falta archivo obligatorio: $f"
        exit 1
    }
}

if (Select-String -Path "README.md" -Pattern "BETA / WIP") {
    Write-Error "ERROR: README.md todavía contiene etiqueta 'BETA / WIP'"
    exit 1
}

if (-not (Select-String -Path "gestalt-router/src/lib.rs" -Pattern "pub mod dashboard_api;")) {
    Write-Error "ERROR: Falta 'pub mod dashboard_api;' en gestalt-router/src/lib.rs"
    exit 1
}

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router dashboard_api
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F06] TODAS LAS VERIFICACIONES PASARON ==="
