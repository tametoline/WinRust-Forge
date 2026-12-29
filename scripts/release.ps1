# Publishes a GitHub release for WinRust-Forge with Setup, Portable ZIP, and signed auto-updater assets.
#   release.ps1 v1.2.4 [-Notes "text"]
# Rebuilds everything (build-all.ps1), signs manifest.txt + manifest.sig with the private key in
# %USERPROFILE%\.winrust\forge-update-signing.key (or $env:WINRUST_SIGNING_KEY), and uploads the release.
param([Parameter(Mandatory)][string]$Version, [string]$Notes)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
Set-Location $root
if ($Version -notmatch '^v\d+\.\d+\.\d+$') { throw 'version must look like v1.2.4' }
if (-not $env:WINRUST_SIGNING_KEY) {
    $env:WINRUST_SIGNING_KEY = Join-Path $env:USERPROFILE '.winrust\forge-update-signing.key'
}
$toml = Get-Content "$root\Cargo.toml" -Raw
$toml = [regex]::Replace($toml, '(?m)^version = "[^"]*"', "version = `"$($Version.TrimStart('v'))`"", 1)
[IO.File]::WriteAllText("$root\Cargo.toml", $toml)
cargo update --workspace --offline; if ($LASTEXITCODE) { throw 'Cargo.lock update failed' }
& "$PSScriptRoot\build-all.ps1"
cargo build --release -p winrust-sign; if ($LASTEXITCODE) { throw 'winrust-sign build failed' }
$dir = Join-Path $env:TEMP "winrust-forge-release-$Version"
if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
New-Item -ItemType Directory $dir | Out-Null
$exe = Join-Path $dir 'WinRust.exe'
$setup = Join-Path $dir "WinRust-Forge-Setup-$Version.exe"
Copy-Item "$root\target\release\plugin-launcher.exe" $exe -Force
Copy-Item "$root\target\release\plugin-launcher.exe" $setup -Force
$pdir = Join-Path $dir 'portable'
New-Item -ItemType Directory $pdir | Out-Null
foreach ($f in @('payload\rust-explorer.exe', 'payload\photoview.exe', 'payload\player.exe', 'LICENSE-MIT', 'LICENSE-APACHE')) {
    Copy-Item (Join-Path $root $f) $pdir -Force
}
$zip = Join-Path $dir "WinRust-Forge-Portable-$Version.zip"
Compress-Archive -Path "$pdir\*" -DestinationPath $zip -Force
Remove-Item $pdir -Recurse -Force
$sha = { param($p) (Get-FileHash $p -Algorithm SHA256).Hash.ToLower() }
$lines = @('winrust-manifest 1', "version $Version", "$(& $sha $exe) WinRust.exe")
$manifest = Join-Path $dir 'manifest.txt'
[IO.File]::WriteAllText($manifest, ($lines -join "`n") + "`n", (New-Object Text.UTF8Encoding $false))
& "$root\target\release\winrust-sign.exe" sign $manifest (Join-Path $dir 'manifest.sig')
if ($LASTEXITCODE) { throw "signing failed: is the key at $($env:WINRUST_SIGNING_KEY)?" }
$assets = @(Get-ChildItem $dir -File | ForEach-Object FullName)
& "$PSScriptRoot\publish.ps1" -Message "Release $Version"
$remote = "$(git ls-remote origin refs/heads/main)".Split("`t")[0]
if ($remote -ne (git rev-parse HEAD)) { throw "main on GitHub is not this commit: merge origin/main and run the release again" }
git tag $Version
git push origin $Version
if ($Notes) {
    $nf = Join-Path $env:TEMP "winrust-forge-notes-$Version.md"
    [IO.File]::WriteAllText($nf, $Notes, (New-Object Text.UTF8Encoding $false))
    gh release create $Version @assets --repo tametoline/WinRust-Forge --title "WinRust-Forge $Version" --notes-file $nf
    Remove-Item $nf
}
else { gh release create $Version @assets --repo tametoline/WinRust-Forge --title "WinRust-Forge $Version" --generate-notes }
if ($LASTEXITCODE) { throw "gh release create failed (the tag $Version is already pushed: rerun only this step)" }
