# Exercises a mounted drive through normal Windows file APIs and compares with the served folder.
# Usage: test-mount.ps1 -Drive X: -Served C:\path\to\served\folder
param([string]$Drive = 'X:', [Parameter(Mandatory)] [string]$Served)
$ErrorActionPreference = 'Continue'
$fail = 0
function Check([string]$name, [scriptblock]$test) {
    try { $ok = & $test } catch { $ok = $false; $name += " ($($_.Exception.Message))" }
    if ($ok) { "PASS $name" } else { "FAIL $name"; $script:fail++ }
}

Check 'list root shows hello.txt, big.bin' { $n = (Get-ChildItem "$Drive\").Name; ($n -contains 'hello.txt') -and ($n -contains 'big.bin') }
Check 'read hello.txt' { (Get-Content -Raw "$Drive\hello.txt") -eq (Get-Content -Raw "$Served\hello.txt") }
Check 'big.bin size' { (Get-Item "$Drive\big.bin").Length -eq 300000 }
Check 'big.bin content matches' { (Get-FileHash "$Drive\big.bin").Hash -eq (Get-FileHash "$Served\big.bin").Hash }

Check 'write new file' { Set-Content -NoNewline -Path "$Drive\from-windows.txt" -Value 'written via X:'; $true }
Start-Sleep 4
Check 'new file reached backend' { (Get-Content -Raw "$Served\from-windows.txt") -eq 'written via X:' }

$b = New-Object byte[] (3MB); (New-Object Random 42).NextBytes($b)
$src = Join-Path $env:TEMP 'gdrive-nfs-3mb.bin'; [IO.File]::WriteAllBytes($src, $b)
Check 'copy 3 MB file onto drive' { Copy-Item $src "$Drive\copy3mb.bin"; $true }
Start-Sleep 4
Check '3 MB file intact on backend' { (Get-FileHash "$Served\copy3mb.bin").Hash -eq (Get-FileHash $src).Hash }
Check '3 MB file reads back intact' { (Get-FileHash "$Drive\copy3mb.bin").Hash -eq (Get-FileHash $src).Hash }

Check 'mkdir' { New-Item -ItemType Directory "$Drive\winfolder" | Out-Null; Test-Path "$Served\winfolder" -PathType Container }
# Windows' NFS client renames by copy + delete, so the new name shows up after the upload delay.
Check 'rename file' { Rename-Item "$Drive\from-windows.txt" 'renamed.txt'; Start-Sleep 4; ((Get-Content -Raw "$Served\renamed.txt") -eq 'written via X:') -and -not (Test-Path "$Served\from-windows.txt") }
Check 'move file into folder' { Move-Item "$Drive\renamed.txt" "$Drive\winfolder\renamed.txt"; Start-Sleep 4; ((Get-Content -Raw "$Served\winfolder\renamed.txt") -eq 'written via X:') -and -not (Test-Path "$Served\renamed.txt") }
Check 'delete file' { Remove-Item "$Drive\copy3mb.bin"; -not (Test-Path "$Served\copy3mb.bin") }
Check 'delete folder' { Remove-Item -Recurse "$Drive\winfolder"; -not (Test-Path "$Served\winfolder") }

Remove-Item $src -ErrorAction SilentlyContinue
if ($fail) { "$fail check(s) failed" } else { 'all checks passed' }
