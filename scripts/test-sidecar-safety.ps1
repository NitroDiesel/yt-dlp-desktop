# Exercise preparation in a disposable checkout without downloading any tools.
$ErrorActionPreference = "Stop"
$root = Join-Path (Resolve-Path -LiteralPath ([System.IO.Path]::GetTempPath())).Path ("sidecar-test-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null
try {
  $scripts = New-Item -ItemType Directory -Path (Join-Path $root "scripts")
  $packaging = New-Item -ItemType Directory -Path (Join-Path $root "packaging")
  $binaries = New-Item -ItemType Directory -Path (Join-Path $root "src-tauri\binaries") -Force
  Copy-Item -LiteralPath (Join-Path $PSScriptRoot "prepare-sidecars.ps1") -Destination $scripts.FullName
  Copy-Item -LiteralPath (Join-Path $PSScriptRoot "..\packaging\components.json") -Destination $packaging.FullName
  $sentinel = Join-Path $binaries.FullName "unrelated.dll"
  Set-Content -LiteralPath $sentinel -Value "keep"
  function Invoke-WebRequest { throw "Unexpected download" }
  try {
    & (Join-Path $scripts.FullName "prepare-sidecars.ps1")
    throw "Preparation accepted an unrelated DLL"
  } catch {
    if ($_.Exception.Message -notlike "Unexpected DLL in sidecar folder:*unrelated.dll*") { throw }
  }
  if ((Get-Content -LiteralPath $sentinel) -ne "keep") { throw "Unrelated DLL was modified" }
  # An already prepared library should pass preflight and reach the download stub.
  $manifest = Get-Content -Raw -LiteralPath (Join-Path $packaging.FullName "components.json") | ConvertFrom-Json
  $library = $manifest.ffmpeg.targets.'x86_64-pc-windows-msvc'.artifacts[0].libraries[0]
  Rename-Item -LiteralPath $sentinel -NewName (Split-Path -Leaf $library)
  try {
    & (Join-Path $scripts.FullName "prepare-sidecars.ps1")
    throw "Download stub was skipped"
  } catch {
    if ($_.Exception.Message -ne "Unexpected download") { throw }
  }
} finally {
  if ((Resolve-Path -LiteralPath $root).Path -ne $root) { throw "Unexpected test directory" }
  Remove-Item -LiteralPath $root -Recurse -Force
}
