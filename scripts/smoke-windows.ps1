# Checks a packaged Windows build: the zip contents, the installer, and that the app starts.
param(
    [string]$DistDir = "dist",
    [Parameter(Mandatory = $true)][string]$Version
)

$ErrorActionPreference = "Stop"
$v = $Version.TrimStart("v")
$work = Join-Path ([System.IO.Path]::GetTempPath()) ("hc-smoke-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $work | Out-Null

# The app and the installer both register "start with Windows"; put it back as we found it.
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$previousRun = (Get-ItemProperty -Path $runKey -Name "Handcraft" -ErrorAction SilentlyContinue).Handcraft

function Assert-Layout([string]$root) {
    foreach ($f in @("handcraft.exe", "handcraft-worker-avx2.exe", "handcraft-worker-compat.exe", "handcraft-worker-vulkan.exe", "catalog\models.json", "LICENSE", "THIRD-PARTY-LICENSES.txt")) {
        if (-not (Test-Path (Join-Path $root $f))) { throw "Missing from the package: $f" }
    }
    foreach ($bad in @("hc-*.exe", "*.pdb")) {
        if (Get-ChildItem -Path $root -Recurse -Filter $bad -ErrorAction SilentlyContinue) { throw "Developer file shipped: $bad" }
    }
    $catalog = Get-Content (Join-Path $root "catalog\models.json") -Raw | ConvertFrom-Json
    if (-not $catalog.models -or $catalog.models.Count -lt 1) { throw "The catalog has no models." }
    $raw = Get-Content (Join-Path $root "catalog\models.json") -Raw
    foreach ($leak in @("plan.md", "rejected", "T0.")) {
        if ($raw.Contains($leak)) { throw "The catalog mentions '$leak'." }
    }
}

function Assert-Starts([string]$root) {
    $exe = Join-Path $root "handcraft.exe"
    # The release build is a Windows-subsystem program, so wait for it and read redirected output.
    $verFile = Join-Path $work ("version-" + [guid]::NewGuid().ToString("N") + ".txt")
    $vp = Start-Process -FilePath $exe -ArgumentList @("--version") -Wait -PassThru -RedirectStandardOutput $verFile
    if ($vp.ExitCode -ne 0) { throw "handcraft --version failed." }
    $out = (Get-Content $verFile -Raw)
    if ("$out".Trim() -ne "handcraft $v") { throw "Version mismatch: '$out' (expected 'handcraft $v')." }

    $data = Join-Path $work "data"
    $proc = Start-Process -FilePath $exe -ArgumentList @("--tray", "--data-dir", $data) -PassThru
    Start-Sleep -Seconds 6
    $alive = -not $proc.HasExited
    if ($alive) { Stop-Process -Id $proc.Id -Force }
    if (-not $alive) {
        # Show why, so a failure on a build server can be read from the job log.
        Write-Host "The app exited with code $($proc.ExitCode). Its log follows."
        Get-ChildItem (Join-Path $data "logs") -ErrorAction SilentlyContinue | ForEach-Object {
            Write-Host "--- $($_.Name)"
            Get-Content $_.FullName | Select-Object -Last 40 | ForEach-Object { Write-Host $_ }
        }
        throw "The app exited within 6 seconds of starting."
    }
}

try {
    $zip = Join-Path $DistDir "Handcraft-windows-x64-portable.zip"
    if (-not (Test-Path $zip)) { throw "Missing $zip" }
    $unzipped = Join-Path $work "zip"
    Expand-Archive -Path $zip -DestinationPath $unzipped
    Assert-Layout $unzipped
    Assert-Starts $unzipped
    Write-Host "OK: portable zip"

    $setup = Join-Path $DistDir "Handcraft-windows-x64-setup.exe"
    if (-not (Test-Path $setup)) { throw "Missing $setup" }
    $target = Join-Path $work "installed"
    $p = Start-Process -FilePath $setup -ArgumentList @("/S", "/D=$target") -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "The installer exited with code $($p.ExitCode)." }
    Assert-Layout $target
    Assert-Starts $target
    Write-Host "OK: installer"

    # Remove what the silent install registered so the runner is left clean.
    $uninstall = Join-Path $target "Uninstall.exe"
    if (Test-Path $uninstall) { Start-Process -FilePath $uninstall -ArgumentList @("/S", "_?=$target") -Wait | Out-Null }
}
finally {
    if ($previousRun) {
        Set-ItemProperty -Path $runKey -Name "Handcraft" -Value $previousRun
    } else {
        Remove-ItemProperty -Path $runKey -Name "Handcraft" -ErrorAction SilentlyContinue
    }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
Write-Host "Smoke test passed for $v."
