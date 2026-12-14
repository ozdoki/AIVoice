Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$runtimeDir = Join-Path $env:LOCALAPPDATA "KoeType"
$exePath = Join-Path $runtimeDir "aivoice.exe"

if (-not (Test-Path $exePath)) {
  throw "Release executable was not found: $exePath. Run npm run app:restart first."
}

Get-Process -Name "aivoice" -ErrorAction SilentlyContinue |
  Where-Object { $_.Path -eq $exePath } |
  ForEach-Object {
    Write-Host "Stopping KoeType process $($_.Id): $($_.Path)"
    Stop-Process -Id $_.Id -Force
    if (-not $_.WaitForExit(5000)) { throw "KoeType did not stop: $($_.Id)" }
  }

$env:AIVOICE_FORCE_REALTIME_FAIL = "1"
Write-Host "Starting fallback QA build with AIVOICE_FORCE_REALTIME_FAIL=1"
Start-Process -FilePath $exePath -WorkingDirectory $runtimeDir
