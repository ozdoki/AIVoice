Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$buildDir = Join-Path $repoRoot "src-tauri\target\release"
$runtimeDir = Join-Path $env:LOCALAPPDATA "KoeType"
$exePath = Join-Path $runtimeDir "aivoice.exe"
$tauriCmd = Join-Path $repoRoot "node_modules\.bin\tauri.cmd"

if (-not (Test-Path $tauriCmd)) {
  throw "Tauri CLI was not found at $tauriCmd. Run dependency install first."
}

$oldExePath = Join-Path $buildDir "aivoice.exe"
# 旧配置から起動している場合は、ビルド先の exe のロックを先に解放する。
Get-Process -Name "aivoice" -ErrorAction SilentlyContinue |
  Where-Object { $_.Path -eq $oldExePath } |
  ForEach-Object {
    Stop-Process -Id $_.Id -Force
    if (-not $_.WaitForExit(5000)) { throw "KoeType did not stop: $($_.Id)" }
  }

Push-Location $repoRoot
try {
  & $tauriCmd build --no-bundle
  if ($LASTEXITCODE -ne 0) {
    throw "tauri build --no-bundle failed with exit code $LASTEXITCODE"
  }
} finally {
  Pop-Location
}

New-Item -ItemType Directory -Path $runtimeDir -Force | Out-Null
foreach ($name in @("aivoice.exe", "aivoice.pdb")) {
  $built = Join-Path $buildDir $name
  $staged = Join-Path $runtimeDir ($name + ".pending")
  if (-not (Test-Path -LiteralPath $built)) {
    throw "Expected release file was not created: $built"
  }
  Copy-Item -LiteralPath $built -Destination $staged -Force
  if ((Get-FileHash -LiteralPath $built).Hash -ne (Get-FileHash -LiteralPath $staged).Hash) {
    throw "Release copy verification failed: $name"
  }
}

Get-Process -Name "aivoice" -ErrorAction SilentlyContinue |
  Where-Object { $_.Path -eq $exePath } |
  ForEach-Object {
    Write-Host "Stopping KoeType process $($_.Id): $($_.Path)"
    Stop-Process -Id $_.Id -Force
    if (-not $_.WaitForExit(5000)) { throw "KoeType did not stop: $($_.Id)" }
  }

foreach ($name in @("aivoice.exe", "aivoice.pdb")) {
  Move-Item -LiteralPath (Join-Path $runtimeDir ($name + ".pending")) -Destination (Join-Path $runtimeDir $name) -Force
}
Write-Host "Starting $exePath"
Start-Process -FilePath $exePath -WorkingDirectory $runtimeDir
