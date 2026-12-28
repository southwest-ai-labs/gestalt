$ErrorActionPreference = "Stop"
Write-Host "=== [Gestalt v1.0+ F07] Despliegue Local (Windows) ==="

cargo build --release -p gestalt_cli -p gestalt_mcp -p gestalt_acp
$installDir = if ($env:GESTALT_INSTALL_DIR) { $env:GESTALT_INSTALL_DIR } else { Join-Path $env:USERPROFILE ".local\bin" }
New-Item -ItemType Directory -Force -Path $installDir | Out-Null

function Install-StagedBinary([string]$Source, [string]$Destination) {
    $old = "$Destination.old"
    if (Test-Path $old) {
        try { Remove-Item -Path $old -Force -ErrorAction Stop } catch { Move-Item -Path $old -Destination "$Destination.old.$PID" -Force }
    }
    $tmp = "$Destination.tmp.$PID"
    Copy-Item -Path $Source -Destination $tmp -Force
    if (Test-Path $Destination) { Move-Item -Path $Destination -Destination $old -Force }
    Move-Item -Path $tmp -Destination $Destination -Force
    if (Test-Path $old) { Remove-Item -Path $old -Force -ErrorAction SilentlyContinue }
    Write-Host "[OK] Binario instalado en $Destination"
}

Install-StagedBinary -Source "target\release\gestalt_cli.exe" -Destination (Join-Path $installDir "gestalt.exe")
Install-StagedBinary -Source "target\release\gestalt_mcp.exe" -Destination (Join-Path $installDir "gestalt_mcp.exe")
if (Test-Path "target\release\gestalt_acp.exe") {
    Install-StagedBinary -Source "target\release\gestalt_acp.exe" -Destination (Join-Path $installDir "gestalt_acp.exe")
} else {
    Write-Host "[SKIP] target\release\gestalt_acp.exe no presente (gestalt_acp sin target binario todavía)"
}

New-Item -ItemType Directory -Force -Path ".gestalt" | Out-Null
foreach ($tpl in @("collectors.toml","worktree.toml","review.toml","quota.toml","cognitive.toml","bus-security.toml")) {
    $src = ".gestalt\$tpl.example"
    $dst = ".gestalt\$tpl"
    if ((Test-Path $src) -and (-not (Test-Path $dst))) {
        Copy-Item $src $dst
        Write-Host "[INIT] $dst creado desde plantilla"
    }
}

$skillRoots = @(
    (Join-Path $env:USERPROFILE ".claude\skills"),
    (Join-Path $env:USERPROFILE ".codex\skills"),
    (Join-Path $env:USERPROFILE ".config\opencode\skills"),
    (Join-Path $env:USERPROFILE ".gemini\skills")
)
foreach ($root in $skillRoots) {
    $parent = Split-Path $root -Parent
    if (Test-Path $parent) {
        New-Item -ItemType Directory -Force -Path (Join-Path $root "gestalt") | Out-Null
        New-Item -ItemType Directory -Force -Path (Join-Path $root "xavier") | Out-Null
        if (Test-Path "skills\gestalt\SKILL.md") { Copy-Item "skills\gestalt\SKILL.md" (Join-Path $root "gestalt\SKILL.md") -Force }
        if (Test-Path "skills\xavier\SKILL.md") { Copy-Item "skills\xavier\SKILL.md" (Join-Path $root "xavier\SKILL.md") -Force }
        Write-Host "[OK] Skills instaladas en $root"
    }
}

& (Join-Path $installDir "gestalt.exe") --help | Out-Null
Write-Host "=== [Gestalt] Despliegue local listo ==="
