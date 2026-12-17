#Requires -Version 5.1
<#
.SYNOPSIS
    Offline validation: cargo check, then cargo test (serial, --locked --offline).
.DESCRIPTION
    Runs from any cwd and uses Cargo's offline mode; no credentials, Discord
    connection, commits, or network test setup. By default skips the
    interactive desktop-window lifecycle test; pass -IncludeDesktopWindow to
    run it. Exits with the first failing cargo exit code.
.EXAMPLE
    .\scripts\simulate-offline.ps1
    .\scripts\simulate-offline.ps1 -IncludeDesktopWindow
#>
[CmdletBinding()]
param(
    [Alias('IncludeWebView2', 'IncludeInteractiveWebView2', 'IncludeWebView')]
    [switch]$IncludeDesktopWindow
)

$ErrorActionPreference = 'Stop'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'cargo not found on PATH.'
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$exitCode = 0

Push-Location $RepoRoot
try {
    cargo check --locked --all-targets --offline
    $exitCode = $LASTEXITCODE

    if ($exitCode -eq 0) {
        if ($IncludeDesktopWindow) {
            cargo test --locked --all-targets --offline -- --test-threads=1
        } else {
            cargo test --locked --all-targets --offline -- --test-threads=1 --skip desktop_gui_window_lifecycle
        }
        $exitCode = $LASTEXITCODE
    }
} finally {
    Pop-Location
}

exit $exitCode
