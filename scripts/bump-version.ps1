param(
  [Parameter(Position = 0)]
  [string]$Version,
  [switch]$DryRun
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

if ([string]::IsNullOrWhiteSpace($Version)) {
  Write-Host "Uso: npm run release:bump -- <X.Y.Z>" -ForegroundColor Yellow
  Write-Host "Ejemplo: npm run release:bump -- 1.0.1" -ForegroundColor DarkGray
  exit 1
}

$cleanVersion = $Version.Trim().TrimStart("v", "V")
if ($cleanVersion -notmatch '^\d+\.\d+\.\d+$') {
  Write-Host "ERROR: Version invalida '$Version'. Usa formato SemVer estricto X.Y.Z (ej. 1.0.1)." -ForegroundColor Red
  exit 1
}

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$today = (Get-Date).ToString("yyyy-MM-dd")

function Update-ExactRegex {
  param(
    [string]$RelativePath,
    [string]$Pattern,
    [string]$Replacement,
    [int]$MaxMatches = 1
  )
  $fullPath = Join-Path $root $RelativePath
  if (-not (Test-Path $fullPath)) {
    throw "Archivo no encontrado: $RelativePath"
  }
  $content = [System.IO.File]::ReadAllText($fullPath, $utf8NoBom)
  $rx = New-Object System.Text.RegularExpressions.Regex($Pattern, [System.Text.RegularExpressions.RegexOptions]::Multiline)
  if (-not $rx.IsMatch($content)) {
    throw "No se encontro el patron esperado en $RelativePath"
  }
  $updated = $rx.Replace($content, $Replacement, $MaxMatches)
  if (-not $DryRun) {
    [System.IO.File]::WriteAllText($fullPath, $updated, $utf8NoBom)
  }
  $changed = $content -ne $updated
  Write-Host ("  [{0}] {1}" -f ($(if ($changed) { "OK" } else { "=" }), $RelativePath)) -ForegroundColor $(if ($changed) { "Green" } else { "DarkGray" })
}

Write-Host "==> Actualizando version de AmpEar a $cleanVersion$(if ($DryRun) { ' (DRY-RUN)' } else { '' })..." -ForegroundColor Cyan

Update-ExactRegex -RelativePath "package.json" `
  -Pattern '(^\s*"version"\s*:\s*")[^"]+(")' `
  -Replacement "`${1}$cleanVersion`${2}"

Update-ExactRegex -RelativePath "src-tauri\tauri.conf.json" `
  -Pattern '(^\s*"version"\s*:\s*")[^"]+(")' `
  -Replacement "`${1}$cleanVersion`${2}"

Update-ExactRegex -RelativePath "src-tauri\Cargo.toml" `
  -Pattern '(^version\s*=\s*")[^"]+(")' `
  -Replacement "`${1}$cleanVersion`${2}"

if (Test-Path (Join-Path $root "CITATION.cff")) {
  Update-ExactRegex -RelativePath "CITATION.cff" `
    -Pattern '(^version:\s*")[^"]+(")' `
    -Replacement "`${1}$cleanVersion`${2}"
  Update-ExactRegex -RelativePath "CITATION.cff" `
    -Pattern '(^date-released:\s*")[^"]+(")' `
    -Replacement "`${1}$today`${2}"
}

if (-not $DryRun) {
  Write-Host "==> Sincronizando src-tauri/Cargo.lock (sin actualizar crates externos)..." -ForegroundColor Cyan
  Push-Location (Join-Path $root "src-tauri")
  try {
    cargo metadata --format-version 1 --offline 2>$null | Out-Null
    if ($LASTEXITCODE -ne 0) {
      cargo check --quiet
      if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
  } finally {
    Pop-Location
  }

  Write-Host ""
  Write-Host "==> Resumen de cambios (git diff --stat):" -ForegroundColor Cyan
  Push-Location $root
  try {
    git diff --stat
  } finally {
    Pop-Location
  }
}

Write-Host ""
Write-Host "==> Listo para AmpEar v$cleanVersion. Siguientes pasos:" -ForegroundColor Green
Write-Host "  1. git commit -am `"chore(release): bump version to $cleanVersion`""
Write-Host "  2. git push origin main"
Write-Host "  3. Lanza Actions -> Release AmpEar -> Run workflow (o: git tag v$cleanVersion; git push origin v$cleanVersion)"
