$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F06] Build real de gestalt-wasm (FEAT-GT-045) ==="
$wasmDir = if (Test-Path "gestalt-wasm") { "gestalt-wasm" } elseif (Test-Path "crates/gestalt-wasm") { "crates/gestalt-wasm" } else { "" }
if (-not $wasmDir) {
    Write-Host "INFO: No se encontró directorio gestalt-wasm en este repo."
    exit 0
}
if (Get-Command wasm-pack -ErrorAction SilentlyContinue) {
    wasm-pack build $wasmDir --target web --release
} else {
    cargo build --manifest-path "$wasmDir/Cargo.toml" --target wasm32-unknown-unknown --release
}
Write-Host "[OK] Build de gestalt-wasm completado"
