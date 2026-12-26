param(
    [string]$Url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/ffmpeg-n8.1-latest-win64-lgpl-shared-8.1.zip",
    [string]$DestDir = ""
)

$ErrorActionPreference = "Stop"

if (-not $DestDir) {
    $repoRoot = Split-Path -Parent $PSScriptRoot
    $DestDir = Join-Path $repoRoot "third_party\ffmpeg"
}

$zipPath = Join-Path ([System.IO.Path]::GetTempPath()) "prismcast-ffmpeg-lgpl-shared.zip"
$extractTmp = Join-Path ([System.IO.Path]::GetTempPath()) "prismcast-ffmpeg-extract"

Write-Host "[PrismCast] Downloading FFmpeg LGPL shared build..." -ForegroundColor Cyan
Write-Host "  URL : $Url"
Write-Host "  Dest: $DestDir"

# Check if already present
$probeHeader = Join-Path $DestDir "include\libavcodec\avcodec.h"
$probeLib = Join-Path $DestDir "lib\avcodec.lib"
$probeDll = Get-ChildItem (Join-Path $DestDir "bin") -Filter "avcodec-*.dll" -ErrorAction SilentlyContinue
if ((Test-Path $probeHeader) -and (Test-Path $probeLib) -and $probeDll) {
    Write-Host "[PrismCast] FFmpeg already prepared at $DestDir" -ForegroundColor Green
    exit 0
}

if (Test-Path $extractTmp) { Remove-Item $extractTmp -Recurse -Force }
if (Test-Path $zipPath) { Remove-Item $zipPath -Force }

curl.exe -fL --retry 3 --retry-delay 2 -o $zipPath $Url
if ($LASTEXITCODE -ne 0) {
    throw "Failed to download FFmpeg archive (exit $LASTEXITCODE)"
}

Write-Host "[PrismCast] Extracting archive..." -ForegroundColor Cyan
Expand-Archive -Path $zipPath -DestinationPath $extractTmp -Force

$innerRoot = Get-ChildItem $extractTmp -Directory | Select-Object -First 1
if (-not $innerRoot) {
    throw "Unexpected FFmpeg archive layout (no root directory found)"
}

if (Test-Path $DestDir) { Remove-Item $DestDir -Recurse -Force }
New-Item -ItemType Directory -Path $DestDir -Force | Out-Null

foreach ($sub in @("bin", "include", "lib")) {
    $src = Join-Path $innerRoot.FullName $sub
    if (-not (Test-Path $src)) {
        throw "Missing '$sub' folder in FFmpeg archive"
    }
    Move-Item -Path $src -Destination (Join-Path $DestDir $sub) -Force
}

# rusty_ffmpeg expects matching .lib import libraries alongside .dll files when FFMPEG_DLL_PATH is set.
Copy-Item -Path (Join-Path $DestDir "lib\*.lib") -Destination (Join-Path $DestDir "bin") -Force

Remove-Item $extractTmp -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item $zipPath -Force -ErrorAction SilentlyContinue

# Verify outputs
if (-not (Test-Path (Join-Path $DestDir "include\libavcodec\avcodec.h"))) {
    throw "Verification failed: missing avcodec.h"
}
if (-not (Test-Path (Join-Path $DestDir "lib\avcodec.lib"))) {
    throw "Verification failed: missing avcodec.lib"
}
$dlls = Get-ChildItem (Join-Path $DestDir "bin") -Filter "avcodec-*.dll"
if (-not $dlls) {
    throw "Verification failed: missing avcodec-*.dll"
}

Write-Host "[PrismCast] FFmpeg LGPL shared ready: $($dlls[0].Name)" -ForegroundColor Green
