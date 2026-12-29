param(
    [string]$OutDir = "dist",
    [string]$Version = ""
)

$ErrorActionPreference = "Stop"

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $repoRoot
try {
    if (-not $Version) {
        $Version = (Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
    }
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $stage = Join-Path $OutDir "stage-windows-x64"
    if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
    New-Item -ItemType Directory -Force -Path (Join-Path $stage "catalog") | Out-Null

    # Only the app, its workers (CPU + Vulkan GPU), the catalog and the licenses ship.
    # Developer tools never do.
    Copy-Item -Force "target\release\handcraft.exe" $stage
    Copy-Item -Force "target\release\handcraft-worker-avx2.exe" $stage
    Copy-Item -Force "target\release\handcraft-worker-compat.exe" $stage
    Copy-Item -Force "target\release\handcraft-worker-vulkan.exe" $stage
    Copy-Item -Force "catalog\models.json" (Join-Path $stage "catalog\models.json")
    Copy-Item -Force "LICENSE" $stage
    Copy-Item -Force "THIRD-PARTY-LICENSES.txt" $stage

    $zipPath = Join-Path $OutDir "Handcraft-windows-x64-portable.zip"
    if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
    Compress-Archive -Path "$stage\*" -DestinationPath $zipPath

    $makensis = Get-Command makensis -ErrorAction SilentlyContinue
    if (-not $makensis) {
        $candidate = "${env:ProgramFiles(x86)}\NSIS\makensis.exe"
        if (Test-Path $candidate) { $makensis = Get-Item $candidate }
    }
    if ($makensis) {
        # NSIS resolves relative paths against the script's folder, so pass absolute ones.
        $stage = (Resolve-Path $stage).Path
        $setupPath = Join-Path (Resolve-Path $OutDir).Path "Handcraft-windows-x64-setup.exe"
        $makensisExe = if ($makensis.PSObject.Properties["Source"]) { $makensis.Source } else { $makensis.FullName }
        & $makensisExe "/DSTAGE_DIR=$stage" "/DOUT_FILE=$setupPath" "/DVERSION=$Version" "scripts\windows-installer.nsi"
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } else {
        Write-Warning "makensis not found; skipped NSIS installer build."
    }

    Remove-Item -Recurse -Force $stage
}
finally {
    Pop-Location
}
