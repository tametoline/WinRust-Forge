# Builds Rust Explorer and PhotoView and copies them into payload\. No admin needed.
#   powershell -ExecutionPolicy Bypass -File scripts\build-plugins.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
if ($env:CARGO_TARGET_DIR -or $env:CARGO_BUILD_TARGET_DIR -or $env:CARGO_BUILD_TARGET) {
    throw 'Unset Cargo target directory/target overrides before packaging'
}
function Build([string]$dir, [string[]]$a) {
    $flags = [System.Collections.Generic.List[string]]::new()
    $flags.Add('-C')
    $flags.Add('target-feature=+crt-static')
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE '.cargo' } else { $null }
    $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE '.rustup' } else { $null }
    foreach ($pair in @(
        @(([IO.Path]::GetFullPath($root)), '/workspace'),
        @($cargoHome, '/cargo'),
        @($rustupHome, '/rustup'),
        @($env:USERPROFILE, '/home')
    )) {
        if ($pair[0]) {
            $p = $pair[0].TrimEnd('\', '/')
            $flags.Add("--remap-path-prefix=$p=$($pair[1])")
        }
    }
    $prevFlags = $env:CARGO_ENCODED_RUSTFLAGS
    $env:CARGO_ENCODED_RUSTFLAGS = ($flags -join [char]0x1f)
    Push-Location $dir
    try {
        cargo build --release --locked --message-format=json-render-diagnostics @a | ForEach-Object {
            $message = $_ | ConvertFrom-Json
            if ($message.reason -eq 'compiler-artifact' -and $message.executable) {
                [IO.Path]::GetFullPath($message.executable)
            }
        }
        if ($LASTEXITCODE) { throw "cargo build failed in $dir" }
    } finally {
        Pop-Location
        if ($null -eq $prevFlags) { Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:CARGO_ENCODED_RUSTFLAGS = $prevFlags }
    }
}
$built = @(Build $root '-p', 'rust-explorer', '-p', 'photoview', '-p', 'player')
$payload = foreach ($l in Get-Content "$root\payload.txt") {
    if ($l -match '^\s*(#|$)') { continue }
    $name, $src = $l -split '=', 2
    $source = [IO.Path]::GetFullPath((Join-Path $root $src.Trim()))
    if ($built -notcontains $source -or -not (Test-Path -LiteralPath $source -PathType Leaf)) {
        throw "Expected build output not found: $source"
    }
    @{ name = $name.Trim(); source = $source }
}
New-Item -ItemType Directory -Force "$root\payload" | Out-Null
foreach ($file in $payload) {
    Copy-Item -LiteralPath $file.source -Destination (Join-Path "$root\payload" $file.name) -Force
}
Write-Host "payload\ refreshed"
