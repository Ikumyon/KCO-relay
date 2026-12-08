$ErrorActionPreference = "Stop"

Push-Location $PSScriptRoot
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }

    Write-Host ""
    Write-Host "ビルド完了: $(Join-Path $PSScriptRoot 'target\release\kco-relay.exe')" -ForegroundColor Green
}
finally {
    Pop-Location
}
