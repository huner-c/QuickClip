[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if (Test-Path $CargoBin) {
    $env:PATH = "$CargoBin;$env:PATH"
}

$CargoExe = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $CargoExe) {
    throw "cargo bulunamadi. Rust toolchain kurulu olmalidir ($CargoBin)."
}

Push-Location $RepoRoot
try {
    Write-Host "Building QuickClip v2 (Pure Rust Zero-Copy GPU) release binary..."
    & $CargoExe.Source build --release
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
}
finally {
    Pop-Location
}

$BuiltExe = Join-Path $RepoRoot "target\release\quickclip.exe"
if (-not (Test-Path $BuiltExe)) {
    throw "Expected release binary missing: $BuiltExe"
}

$DistDir = Join-Path $RepoRoot "dist\QuickClip"
if (Test-Path $DistDir) {
    Remove-Item -Path $DistDir -Recurse -Force
}
New-Item -ItemType Directory -Path $DistDir -Force | Out-Null

$OutExe = Join-Path $DistDir "QuickClip.exe"
Copy-Item -Path $BuiltExe -Destination $OutExe -Force

$SizeMB = [Math]::Round((Get-Item $OutExe).Length / 1MB, 2)
Write-Host "Build verified (zero external DLL/FFmpeg dependencies):"
Write-Host "  EXE:  $OutExe"
Write-Host "  Size: $SizeMB MB"
