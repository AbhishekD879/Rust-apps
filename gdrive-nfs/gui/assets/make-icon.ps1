# Draws the gdrive-nfs app icon (cloud over a drive bar on a gradient tile) and writes
# app.ico (16-256 px, PNG entries) plus app.png next to this script. Run: powershell -File make-icon.ps1
Add-Type -AssemblyName System.Drawing
$dir = $PSScriptRoot

function New-RoundRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $r * 2
    $p.AddArc($x, $y, $d, $d, 180, 90); $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90); $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure(); $p
}

function Draw-Icon([int]$n) {
    $bmp = New-Object System.Drawing.Bitmap $n, $n, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'; $g.PixelOffsetMode = 'HighQuality'; $g.Clear([System.Drawing.Color]::Transparent)
    $s = $n / 256.0
    $g.ScaleTransform($s, $s)

    # Tile: diagonal blue -> teal gradient.
    $tile = New-RoundRect 8 8 240 240 52
    $grad = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.PointF 8, 8), (New-Object System.Drawing.PointF 248, 248), ([System.Drawing.Color]::FromArgb(255, 59, 91, 255)), ([System.Drawing.Color]::FromArgb(255, 0, 190, 170))
    $g.FillPath($grad, $tile)
    # Soft top highlight.
    $hl = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.PointF 0, 8), (New-Object System.Drawing.PointF 0, 250), ([System.Drawing.Color]::FromArgb(70, 255, 255, 255)), ([System.Drawing.Color]::FromArgb(0, 255, 255, 255))
    $g.FillPath($hl, $tile)

    $white = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::White)
    # Cloud: three circles on a rounded base.
    $g.FillEllipse($white, 58, 78, 72, 72)
    $g.FillEllipse($white, 98, 52, 92, 92)
    $g.FillEllipse($white, 150, 88, 54, 54)
    $base = New-RoundRect 58 108 146 42 21
    $g.FillPath($white, $base)

    # Drive bar under the cloud, with a status light.
    $drive = New-RoundRect 52 166 152 44 14
    $g.FillPath((New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(235, 255, 255, 255))), $drive)
    $g.FillEllipse((New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 0, 200, 120))), 170, 179, 18, 18)
    $slot = New-RoundRect 70 184 80 8 4
    $g.FillPath((New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 59, 91, 255))), $slot)
    # Link between cloud and drive.
    $g.FillRectangle($white, 122, 148, 12, 20)

    $g.Dispose(); $bmp
}

$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
$pngs = foreach ($n in $sizes) {
    $b = Draw-Icon $n; $ms = New-Object System.IO.MemoryStream
    $b.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    if ($n -eq 256) { $b.Save((Join-Path $dir 'app.png')) }
    $b.Dispose(); , $ms.ToArray()
}

# ICO container: header, one directory entry per size, then the PNG bytes.
$out = New-Object System.IO.MemoryStream; $w = New-Object System.IO.BinaryWriter $out
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $n = $sizes[$i]; $len = $pngs[$i].Length
    $w.Write([byte]($n % 256)); $w.Write([byte]($n % 256)); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]$len); $w.Write([uint32]$offset)
    $offset += $len
}
foreach ($p in $pngs) { $w.Write($p) }
$w.Flush(); [System.IO.File]::WriteAllBytes((Join-Path $dir 'app.ico'), $out.ToArray())
"wrote app.ico ($($out.Length) bytes) and app.png"
