# Installs dropterm to %LOCALAPPDATA%\Programs\dropterm and starts it (hidden, waiting for the hotkey) when you sign in.
# Run again after a rebuild to update the installed copy. Remove with: .\install-autostart.ps1 -Remove
param([switch]$Remove)

$dir = Join-Path $env:LOCALAPPDATA 'Programs\dropterm'
$exe = Join-Path $dir 'dropterm.exe'
$lnk = Join-Path ([Environment]::GetFolderPath('Startup')) 'dropterm.lnk'

# stop only the installed copy, so it can be replaced
Get-Process dropterm -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe } | Stop-Process
Start-Sleep -Milliseconds 500

if ($Remove) {
    Remove-Item $lnk -ErrorAction SilentlyContinue
    Remove-Item $dir -Recurse -ErrorAction SilentlyContinue
    Write-Host 'dropterm no longer starts with Windows, and the installed copy is removed.'
    return
}

New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'target\release\dropterm.exe') $exe -Force

$sh = New-Object -ComObject WScript.Shell
$s = $sh.CreateShortcut($lnk)
$s.TargetPath = $exe
$s.Arguments = '--background'
$s.WorkingDirectory = $dir
$s.Description = 'dropterm drop-down terminal'
$s.Save()

Start-Process $exe -ArgumentList '--background'
Write-Host "Installed: $exe"
Write-Host "Starts at sign-in via: $lnk"
Write-Host 'Running now, hidden. Press your hotkey to drop it down.'
