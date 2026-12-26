# Builds the handheld client for the Miyoo Mini+ on Windows. Same as build-miyoo.sh.
$ErrorActionPreference = 'Stop'

$target = 'armv7-unknown-linux-musleabihf'

if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) {
    Write-Host 'rustup is required. Install Rust from https://rustup.rs'
    exit 1
}

Push-Location $PSScriptRoot
try {
    rustup target add $target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo build --release --bin client --target $target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
finally {
    Pop-Location
}

Write-Host ''
Write-Host "Built: $PSScriptRoot\target\$target\release\client"
Write-Host 'Copy it over the client program in App/Syncer on the SD card.'
