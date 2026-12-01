$ErrorActionPreference = "Stop"

# Installs standalone Google Chrome for Testing `chrome-headless-shell` (win64) into ./bin
$repoRoot = Split-Path -Parent $PSScriptRoot
$binDir = Join-Path $repoRoot "bin"
New-Item -ItemType Directory -Force -Path $binDir | Out-Null

Write-Host "Resolving latest Stable chrome-headless-shell (win64)..."
$cft = Invoke-RestMethod -Uri "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json"
$url = ($cft.channels.Stable.downloads.'chrome-headless-shell' | Where-Object { $_.platform -eq "win64" }).url
if (-not $url) { throw "Failed to resolve win64 chrome-headless-shell URL." }

$zipPath = Join-Path $binDir "chs-win64.zip"
Write-Host "Downloading $url..."
curl.exe -fsSL -o $zipPath $url
tar.exe -xf $zipPath -C $binDir
Remove-Item $zipPath -Force

$exe = Join-Path $binDir "chrome-headless-shell-win64\chrome-headless-shell.exe"
Write-Host "Installed: $exe"
& $exe --version
