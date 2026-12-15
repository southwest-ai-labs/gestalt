$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt F01] Verificación de Hardening y Línea Base ==="

$toolsPath = "gestalt_core/src/application/agent/tools.rs"
if (Test-Path $toolsPath) {
    $hits = Select-String -Path $toolsPath -Pattern 'Command::new\("sh"\)|Command::new\("powershell"\)'
    if ($hits) {
        Write-Error "ERROR: Se detectó ejecución vía shell (sh/powershell) en tools.rs"
        exit 1
    }
}
Write-Host "[OK] Sin invocación directa a sh/powershell en tools.rs"

$oauthPath = "gestalt_core/src/adapters/auth/google_oauth.rs"
if (Test-Path $oauthPath) {
    $oauthHits = Select-String -Path $oauthPath -Pattern 'YOUR_CLIENT_ID_HERE'
    if ($oauthHits) {
        Write-Error "ERROR: Aún existe placeholder YOUR_CLIENT_ID_HERE en google_oauth.rs"
        exit 1
    }
}
Write-Host "[OK] Sin placeholder OAuth hardcoded en google_oauth.rs"

$feat = Get-Content ".gitcore/features.json" -Raw | ConvertFrom-Json
if (Test-Path ".gitcore/implementation-score.json") {
    $score = Get-Content ".gitcore/implementation-score.json" -Raw | ConvertFrom-Json
    $diff = [Math]::Abs([double]$feat.metadata.overall_progress_pct - [double]$score.overall_pct)
    if ($diff -gt 0.5) {
        Write-Error "ERROR: Desfase entre features.json ($($feat.metadata.overall_progress_pct)%) e implementation-score.json ($($score.overall_pct)%)"
        exit 1
    }
}
Write-Host "[OK] implementation-score.json sincronizado con features.json"

cargo check --workspace
cargo clippy --workspace --all-targets
cargo test -p gestalt_core execute_shell
cargo test -p gestalt-router -- --test-threads=1

Write-Host "=== [Gestalt F01] TODAS LAS VERIFICACIONES PASARON ==="
