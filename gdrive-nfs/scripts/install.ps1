# Installs gdrive-nfs for the current user: copies the app and CLI to %LOCALAPPDATA%\Programs\gdrive-nfs
# and adds "Google Drives (NFS)" shortcuts to the Desktop and Start menu.
# Usage: powershell -ExecutionPolicy Bypass -File scripts\install.ps1 [-From <folder with the .exe files>]
param([string]$From = (Join-Path $PSScriptRoot '..\target\release'))

$ErrorActionPreference = 'Stop'
$dest = Join-Path $env:LOCALAPPDATA 'Programs\gdrive-nfs'
New-Item -ItemType Directory -Force $dest | Out-Null

foreach ($exe in 'gdrive-nfs-app.exe', 'gdrive-nfs.exe') {
    $src = Join-Path $From $exe
    if (-not (Test-Path $src)) { throw "missing $src (build with: cargo build --release --workspace)" }
    try { Copy-Item $src $dest -Force }
    catch { throw "could not replace $exe in $dest. Close the gdrive-nfs app first, then run this again." }
}

$shell = New-Object -ComObject WScript.Shell
$startMenu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Google Drives (NFS).lnk'
$desktop = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Google Drives (NFS).lnk'
foreach ($path in $desktop, $startMenu) {
    $lnk = $shell.CreateShortcut($path)
    $lnk.TargetPath = Join-Path $dest 'gdrive-nfs-app.exe'
    $lnk.WorkingDirectory = $dest
    $lnk.IconLocation = (Join-Path $dest 'gdrive-nfs-app.exe') + ',0'
    $lnk.Description = 'Mount Google Drives as drive letters'
    $lnk.Save()
}
"Installed to $dest"
"Shortcuts: $desktop"
"           $startMenu"
