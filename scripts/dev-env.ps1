# Dot-source this script in PowerShell before building or running PrismCast:
#   . .\scripts\dev-env.ps1

$repoRoot = Split-Path -Parent $PSScriptRoot
$ffmpegRoot = Join-Path $repoRoot "third_party\ffmpeg"
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"

if (Test-Path $cargoBin) {
    if ($env:PATH -notlike "*$cargoBin*") {
        $env:PATH = "$cargoBin;$env:PATH"
    }
}

$llvmBin = "C:\Program Files\LLVM\bin"
if (Test-Path (Join-Path $llvmBin "libclang.dll")) {
    $env:LIBCLANG_PATH = $llvmBin
    if ($env:PATH -notlike "*$llvmBin*") {
        $env:PATH = "$llvmBin;$env:PATH"
    }
}

if (Test-Path $ffmpegRoot) {
    $ffBin = Join-Path $ffmpegRoot "bin"
    $ffInc = Join-Path $ffmpegRoot "include"
    $ffLib = Join-Path $ffmpegRoot "lib"

    $env:FFMPEG_ROOT = $ffmpegRoot
    $env:FFMPEG_INCLUDE_DIR = $ffInc
    $env:FFMPEG_LIBS_DIR = $ffLib
    $env:FFMPEG_DLL_PATH = $ffBin

    if ($env:PATH -notlike "*$ffBin*") {
        $env:PATH = "$ffBin;$env:PATH"
    }
}

Write-Host "[PrismCast] Dev env loaded." -ForegroundColor Cyan
Write-Host "  FFMPEG_ROOT   = $env:FFMPEG_ROOT"
Write-Host "  LIBCLANG_PATH = $env:LIBCLANG_PATH"
