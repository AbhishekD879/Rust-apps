# Build dropterm (release). Uses the Rust GNU toolchain + WinLibs MinGW (for dlltool).
$mingw = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages" -Directory -Filter "BrechtSanders.WinLibs*" -ErrorAction SilentlyContinue |
    Select-Object -First 1 | ForEach-Object { Join-Path $_.FullName "mingw64\bin" }
$env:Path = "$env:USERPROFILE\.cargo\bin;$mingw;" + $env:Path
Set-Location $PSScriptRoot
cargo build --release
if ($LASTEXITCODE -eq 0) { Write-Host "Built: $PSScriptRoot\target\release\dropterm.exe" -ForegroundColor Green }
