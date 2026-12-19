<#
.SYNOPSIS
Runs the local maintenance checks for Tomato Novel Downloader.

.DESCRIPTION
Tests the public manifest with default and minimal features.
Run from the repository root with pwsh ./scripts/maintain.ps1
#>

param(
    [switch]$SkipFmt,
    [switch]$SkipNoOfficial,
    [switch]$SkipTree
)

$ErrorActionPreference = "Stop"

function Invoke-Step {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Name,
        [Parameter(Mandatory = $true)]
        [scriptblock]$Script
    )

    Write-Host "`n==> $Name" -ForegroundColor Cyan
    & $Script
    if ($LASTEXITCODE -ne 0) { throw "$Name failed ($LASTEXITCODE)" }
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

Invoke-Step "Rust toolchain" {
    rustc --version
}
Invoke-Step "Cargo version" { cargo --version }
Invoke-Step "Web UI syntax" { node --check src/ui/web/templates/app.js }
Invoke-Step "Web UI tests" { node --test scripts/web-base-path.test.cjs }

if (-not $SkipFmt) {
    Invoke-Step "Format check" {
        cargo fmt --all -- --check
    }
}

Invoke-Step "Default feature tests" {
    cargo test --locked
}

Invoke-Step "Default feature clippy" {
    cargo clippy --locked --all-targets -- -D warnings
}

if (-not $SkipNoOfficial) {
    Invoke-Step "no-official-api tests" {
        cargo test --locked --no-default-features --features no-official-api
    }

    Invoke-Step "no-official-api clippy" {
        cargo clippy --locked --no-default-features --features no-official-api --all-targets -- -D warnings
    }
}

if (-not $SkipTree) {
    Invoke-Step "Duplicate dependency overview" {
        cargo tree --locked -d
    }
}

Write-Host "`nAll requested maintenance checks completed." -ForegroundColor Green
