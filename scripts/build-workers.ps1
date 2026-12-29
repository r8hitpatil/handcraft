$ErrorActionPreference = "Stop"

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $repoRoot
try {
    New-Item -ItemType Directory -Force -Path "target\release" | Out-Null

    Write-Host "Building handcraft-worker-avx2.exe (x86-64-v3)..."
    $env:RUSTFLAGS = "-C target-cpu=x86-64-v3"
    cargo build --release -p handcraft-worker --target-dir target\worker-avx2
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Copy-Item -Force "target\worker-avx2\release\handcraft-worker.exe" "target\release\handcraft-worker-avx2.exe"

    Write-Host "Building handcraft-worker-compat.exe (x86-64 baseline)..."
    Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    cargo build --release -p handcraft-worker --target-dir target\worker-compat
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Copy-Item -Force "target\worker-compat\release\handcraft-worker.exe" "target\release\handcraft-worker-compat.exe"

    # The Vulkan GPU worker needs the Vulkan SDK (VULKAN_SDK); it is skipped when absent so
    # CPU-only iterations still work, but package-windows.ps1 requires the artifact.
    if ($env:VULKAN_SDK) {
        Write-Host "Building handcraft-worker-vulkan.exe (Vulkan GPU backend)..."
        # Prefer Ninja when both ninja and a compiler are on PATH: the VS generator's MSBuild
        # parallel custom builds run vulkan-shaders-gen's ExternalProject steps out of order
        # ("VCEnd" / "Not a file: ...-prefix" errors) on current MSBuild versions, while Ninja
        # keeps the ordering. Otherwise pin VS 2022 when installed; else CMake's default.
        $ninja = Get-Command ninja -ErrorAction SilentlyContinue
        $cl = Get-Command cl -ErrorAction SilentlyContinue
        if ($ninja -and $cl) {
            Write-Host "Ninja + MSVC detected; using the Ninja generator."
            $env:CMAKE_GENERATOR = "Ninja"
        } else {
            $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
            $vs2022 = @()
            if (Test-Path $vswhere) {
                $vs2022 = @(& $vswhere -products * -version "[17.0,18.0)" -property installationPath 2>$null)
            }
            if ($vs2022.Count -gt 0) {
                Write-Host "VS 2022 detected; pinning CMAKE_GENERATOR to it."
                $env:CMAKE_GENERATOR = "Visual Studio 17 2022"
            }
        }
        # On CI the repo lives at D:\a\<org>\<repo>; under Ninja the shaders-gen
        # ExternalProject object paths then exceed the 250-char limit ("cannot be
        # safely placed under this directory" -> cl broken). Build into a short
        # dir instead - the same trick the CI jobs use with D:\hc-target*.
        $vkTargetDir = "target\worker-vulkan"
        if ($env:GITHUB_ACTIONS) {
            $vkTargetDir = "D:\hc-target-vk"
        }
        cargo build --release -p handcraft-worker --features vulkan --target-dir $vkTargetDir
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        Copy-Item -Force "$vkTargetDir\release\handcraft-worker.exe" "target\release\handcraft-worker-vulkan.exe"
    } else {
        Write-Warning "VULKAN_SDK is not set; skipping handcraft-worker-vulkan.exe (package-windows.ps1 will fail without it)."
    }

    Write-Host "Done: target\release\handcraft-worker-avx2.exe, handcraft-worker-compat.exe, and handcraft-worker-vulkan.exe (when VULKAN_SDK is set)"
}
finally {
    Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    Pop-Location
}
