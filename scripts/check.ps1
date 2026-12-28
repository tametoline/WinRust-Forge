# Clippy (warnings are errors) and tests for the bundled crates (common, rust-explorer, photoview, plugin-launcher).
#   check.ps1              all WinRust-Forge crates
#   check.ps1 -p photoview only one workspace package
param([Alias('p')][string]$Package)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
if (-not $Package -and (-not (Test-Path "$root\payload\rust-explorer.exe") -or -not (Test-Path "$root\payload\photoview.exe") -or -not (Test-Path "$root\payload\player.exe"))) { & "$PSScriptRoot\build-plugins.ps1"; if ($LASTEXITCODE) { exit 1 } }

$pkgs = if ($Package) { @('-p', $Package) } else { @('-p', 'winrust-common', '-p', 'rust-explorer', '-p', 'photoview', '-p', 'player', '-p', 'plugin-launcher') }
Push-Location $root
try {
    cargo clippy --locked @pkgs --all-targets -- -D warnings; $c = $LASTEXITCODE
    if (-not $c) { cargo test --locked @pkgs; $c = $LASTEXITCODE }
} finally {
    Pop-Location
}
if ($c) { Write-Host "check: FAILED" -ForegroundColor Red; exit 1 }
Write-Host 'check: OK' -ForegroundColor Green
