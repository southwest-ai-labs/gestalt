$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F05] Verificación Auth Bus/WS + Multi-Proyecto + Telemetría ==="

$required = @(
    "gestalt-router/src/bus_security.rs",
    "gestalt-router/src/project_scope.rs",
    "gestalt-router/src/telemetry_contract.rs",
    ".gestalt/bus-security.toml.example"
)
foreach ($f in $required) {
    if (-not (Test-Path $f)) {
        Write-Error "ERROR: Falta archivo obligatorio: $f"
        exit 1
    }
}

foreach ($mod in @("pub mod bus_security;", "pub mod project_scope;", "pub mod telemetry_contract;")) {
    if (-not (Select-String -Path "gestalt-router/src/lib.rs" -Pattern $mod)) {
        Write-Error "ERROR: Falta '$mod' en gestalt-router/src/lib.rs"
        exit 1
    }
}

cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p gestalt-router bus_security
cargo test -p gestalt-router project_scope
cargo test -p gestalt-router telemetry_contract
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F05] TODAS LAS VERIFICACIONES PASARON ==="
