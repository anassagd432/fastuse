$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$root = Join-Path $PSScriptRoot '..\assets\windows'
$source = [Drawing.Image]::FromFile((Resolve-Path "$root\fastuse-wing.png"))
$sizes = 16,20,24,32,40,48,64,96,128,256
$out = [IO.BinaryWriter]::new([IO.File]::Create("$root\fastuse.ico"))
try {
    $out.Write([uint16]0)
    $out.Write([uint16]1)
    $out.Write([uint16]$sizes.Count)
    $offset = 6 + 16 * $sizes.Count
    $images = @()
    foreach ($n in $sizes) {
        $bmp = [Drawing.Bitmap]::new($n,$n,[Drawing.Imaging.PixelFormat]::Format32bppPArgb)
        $g = [Drawing.Graphics]::FromImage($bmp)
        $g.InterpolationMode = 'HighQualityBicubic'
        $g.PixelOffsetMode = 'HighQuality'
        $g.DrawImage($source,0,0,$n,$n)
        $g.Dispose()
        $buffer = [IO.MemoryStream]::new()
        $bmp.Save($buffer,[Drawing.Imaging.ImageFormat]::Png)
        $images += ,$buffer.ToArray()
        $out.Write([byte]($n%256))
        $out.Write([byte]($n%256))
        $out.Write([uint16]0)
        $out.Write([uint16]1)
        $out.Write([uint16]32)
        $out.Write([uint32]$buffer.Length)
        $out.Write([uint32]$offset)
        $offset += $buffer.Length
        if ($n -eq 256) {
            $data=$bmp.LockBits([Drawing.Rectangle]::new(0,0,$n,$n),'ReadOnly',$bmp.PixelFormat)
            $bytes=[byte[]]::new($n*$n*4)
            [Runtime.InteropServices.Marshal]::Copy($data.Scan0,$bytes,0,$bytes.Length)
            $bmp.UnlockBits($data)
            [IO.File]::WriteAllBytes("$root\wing.bgra",$bytes)
        }
        $bmp.Dispose()
        $buffer.Dispose()
    }
    foreach ($img in $images) { $out.Write([byte[]]$img) }
} finally { $source.Dispose(); $out.Dispose() }
