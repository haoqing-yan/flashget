# Archived build script for the frozen egui/eframe prototype (experimental/flashget-native).
# The crate is excluded from the root workspace, so it builds independently and writes
# its artifacts under experimental/flashget-native/target.
param(
    [switch]$Offline
)

$ErrorActionPreference = "Stop"

$archiveDir = $PSScriptRoot
$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$manifestPath = Join-Path $archiveDir "flashget-native\Cargo.toml"
Push-Location $repoRoot
try {
    $cargoToml = Get-Content $manifestPath -Raw
    if ($cargoToml -match 'version\s*=\s*"([^"]+)"') {
        $version = $Matches[1]
    } else {
        $version = "0.0.0"
    }

    $cargoArgs = @("build", "--release", "--manifest-path", $manifestPath)
    if ($Offline) {
        $cargoArgs += "--offline"
    }

    Write-Host "Building flashget-native v$version (Windows portable single-file .exe, archived)..."
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }

    $builtExe = Join-Path $archiveDir "flashget-native\target\release\flashget-native.exe"
    if (-not (Test-Path $builtExe)) {
        throw "Built executable not found at $builtExe"
    }

    $releaseDir = Join-Path $repoRoot "releases"
    New-Item -ItemType Directory -Force -Path $releaseDir | Out-Null

    $outName = "flashget-v$version-windows-x64-portable.exe"
    $outExe = Join-Path $releaseDir $outName
    Copy-Item -Force $builtExe $outExe

    $sizeMb = [math]::Round((Get-Item $outExe).Length / 1MB, 2)
    $hash = (Get-FileHash -Algorithm SHA256 $outExe).Hash.ToLowerInvariant()
    "$hash  $outName" | Set-Content -Encoding Ascii (Join-Path $releaseDir "$outName.sha256")

    Write-Host "Portable .exe ready: $outExe ($sizeMb MB)"
    Write-Host "SHA256: $hash"
} finally {
    Pop-Location
}
