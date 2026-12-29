$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

Write-Host "==> 1. Verificando sintaxis JS del frontend..." -ForegroundColor Cyan
node --check (Join-Path $root "src\app.js")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
node --check (Join-Path $root "src\i18n.js")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> 2. Auditando dependencias transitivas y compatibilidad TLS en Rust..." -ForegroundColor Cyan
Push-Location (Join-Path $root "src-tauri")
try {
  $dupsRaw = cargo tree -d --depth 0
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

  # Agrupar por crate y detectar solo versiones REALMENTE distintas (ignora host+target de la misma version)
  $byCrate = @{}
  foreach ($line in $dupsRaw) {
    if ($line -match '^([a-zA-Z0-9_-]+)\s+(v[0-9][^\s]*)') {
      $name = $Matches[1]
      $ver = $Matches[2]
      if (-not $byCrate.ContainsKey($name)) { $byCrate[$name] = New-Object System.Collections.Generic.HashSet[string] }
      [void]$byCrate[$name].Add($ver)
    }
  }

  # Prohibido introducir OpenSSL / native-tls o duplicar crates base criticos en versiones distintas
  $allCrates = cargo tree --depth 2
  $badTls = $allCrates | Select-String -Pattern "\b(native-tls|openssl-sys)\b"
  if ($badTls) {
    Write-Host "ERROR: Se detecto stack TLS no permitido (debe ser rustls puro):" -ForegroundColor Red
    $badTls | ForEach-Object { Write-Host "  $_" -ForegroundColor Red }
    exit 1
  }

  $critical = @("zip", "tokio", "serde", "sha2", "rustls", "axum")
  $failed = $false
  foreach ($c in $critical) {
    if ($byCrate.ContainsKey($c) -and $byCrate[$c].Count -gt 1) {
      Write-Host "ERROR: Duplicado critico de versiones en '$c': $($byCrate[$c] -join ', ')" -ForegroundColor Red
      $failed = $true
    }
  }
  if ($failed) { exit 1 }

  foreach ($c in @("reqwest", "tauri")) {
    if ($byCrate.ContainsKey($c) -and $byCrate[$c].Count -gt 1) {
      Write-Host "Aviso informativo: '$c' tiene versiones distintas por crate padre ($($byCrate[$c] -join ', '))" -ForegroundColor Yellow
    }
  }

  Write-Host "==> 3. Ejecutando compilacion y tests unitarios Rust..." -ForegroundColor Cyan
  cargo test --lib
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
  Pop-Location
}

Write-Host "==> Auditoria de dependencias y compatibilidad OK." -ForegroundColor Green
