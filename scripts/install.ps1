$ErrorActionPreference = "Stop"

# Installs the standalone Anthobrowse binary from GitHub Releases on Windows and runs `anthobrowse setup`.
# Usage:
#   irm https://raw.githubusercontent.com/Colpan/anthobrowse/main/scripts/install.ps1 | iex
# Optional env vars:
#   $env:ANTHOBROWSE_VERSION = "v0.3.0"
#   $env:ANTHOBROWSE_INSTALL_DIR = "$env:LOCALAPPDATA\anthobrowse\bin"
#   $env:ANTHOBROWSE_SKIP_BROWSER = "1"

$Repo = if ($env:ANTHOBROWSE_REPO) { $env:ANTHOBROWSE_REPO } else { "Colpan/anthobrowse" }
$Version = if ($env:ANTHOBROWSE_VERSION) { $env:ANTHOBROWSE_VERSION } else { "latest" }
$InstallDir = if ($env:ANTHOBROWSE_INSTALL_DIR) { $env:ANTHOBROWSE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "anthobrowse\bin" }

$Target = "x86_64-pc-windows-msvc"
$Archive = "anthobrowse-$Target.zip"
$BaseUrl = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download"
} else {
    "https://github.com/$Repo/releases/download/$Version"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("anthobrowse-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Archive
    Write-Host "Downloading $Archive from $BaseUrl..."
    $ProgressPreference = "SilentlyContinue"
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Archive" -OutFile $ZipPath

    $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath
        $Match = Select-String -Path $SumsPath -Pattern " $Archive$" | Select-Object -First 1
        if ($Match) {
            $Expected = ($Match.Line -split '\s+')[0].ToLowerInvariant()
            $Actual = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($Actual -ne $Expected) {
                throw "Checksum mismatch for ${Archive}: expected $Expected, got $Actual"
            }
        }
    } catch {
        if ($_.Exception.Message -like "Checksum mismatch*") { throw }
    }

    $ExtractDir = Join-Path $TmpDir "extracted"
    Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

    $BinSrc = Get-ChildItem -Path $ExtractDir -Filter "anthobrowse.exe" -Recurse | Select-Object -First 1
    if (-not $BinSrc) { throw "anthobrowse.exe not found inside $Archive" }
    $BinDst = Join-Path $InstallDir "anthobrowse.exe"
    Copy-Item -Path $BinSrc.FullName -Destination $BinDst -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $UserPath -or ($UserPath -split ';' | Where-Object { $_ -ieq $InstallDir }).Count -eq 0) {
        $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$env:Path;$InstallDir"
        Write-Host "Added $InstallDir to your User PATH."
    }

    Write-Host "Installed: $BinDst"
    & $BinDst --version

    if ($env:ANTHOBROWSE_SKIP_BROWSER -ne "1") {
        & $BinDst setup
    }
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
