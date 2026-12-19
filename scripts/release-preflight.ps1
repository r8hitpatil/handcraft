# Preflight checks before tagging a release:
#   1. Tag format (vX.Y.Z) matches Cargo.toml workspace version
#   2. Cargo.lock is in sync (cargo metadata --locked)
#   3. CHANGELOG.md has an entry for X.Y.Z with today's UTC date (unless -AllowDateMismatch)
#   4. cargo fmt --all --check passes
param(
    [Parameter(Mandatory = $true)][string]$Tag,
    [switch]$AllowDateMismatch
)

$ErrorActionPreference = "Stop"
$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $repoRoot
try {
    if ($Tag -notmatch '^v(\d+\.\d+\.\d+(?:[-+].+)?)$') {
        throw "Tag '$Tag' must start with 'v' followed by a semver version (e.g. v3.0.0)."
    }
    $want = $Matches[1]

    $cargoMatch = Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $cargoMatch) { throw "Could not find workspace version in Cargo.toml." }
    $cargo = $cargoMatch.Matches[0].Groups[1].Value
    if ($cargo -ne $want) {
        throw "Tag $Tag does not match Cargo.toml workspace version $cargo."
    }

    & cargo metadata --locked --format-version 1 | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "cargo metadata --locked failed: Cargo.lock is out of sync with Cargo.toml."
    }

    $log = Get-Content "CHANGELOG.md" -Raw
    $escaped = [regex]::Escape($want)
    if ($log -notmatch "(?m)^## \[$escaped\] - (\d{4}-\d{2}-\d{2})\b") {
        throw "CHANGELOG.md has no dated entry '## [$want] - YYYY-MM-DD'."
    }
    $entryDate = $Matches[1]
    $todayUtc = (Get-Date).ToUniversalTime().ToString("yyyy-MM-dd")
    if (-not $AllowDateMismatch -and $entryDate -ne $todayUtc) {
        throw "CHANGELOG.md date for [$want] is $entryDate, expected today's UTC date $todayUtc (pass -AllowDateMismatch to override)."
    }

    & cargo fmt --all --check
    if ($LASTEXITCODE -ne 0) {
        throw "cargo fmt --all --check failed."
    }

    Write-Host "Release preflight passed for $Tag (version $want, changelog date $entryDate)."
}
finally {
    Pop-Location
}
