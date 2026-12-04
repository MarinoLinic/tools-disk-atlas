# Render the project SVG into the header PNG and multi-size application icon.
# Use Windows PowerShell with -STA so WPF rendering can run offscreen.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName WindowsBase, PresentationCore
$assets = Join-Path (Split-Path $PSScriptRoot) Assets
$source = Join-Path $assets 'disk-atlas.svg'
[xml]$svg = Get-Content -LiteralPath $source -Raw
Copy-Item -LiteralPath $source -Destination (Join-Path (Split-Path $assets) 'favicon.svg')

$mark = [Windows.Media.DrawingGroup]::new()
$canvas = $mark.Open()
foreach ($shape in $svg.DocumentElement.ChildNodes) {
    $paint = [Windows.Media.SolidColorBrush]::new([Windows.Media.ColorConverter]::ConvertFromString($shape.fill))
    switch ($shape.LocalName) {
        'rect' {
            $rect = [Windows.Rect]::new(0, 0, [double]$shape.width, [double]$shape.height)
            $canvas.DrawRoundedRectangle($paint, $null, $rect, [double]$shape.rx, [double]$shape.rx)
        }
        'path' {
            $canvas.DrawGeometry($paint, $null, [Windows.Media.Geometry]::Parse($shape.d))
        }
        'circle' {
            $point = [Windows.Point]::new([double]$shape.cx, [double]$shape.cy)
            $canvas.DrawEllipse($paint, $null, $point, [double]$shape.r, [double]$shape.r)
        }
        default { throw "Unsupported SVG element '$($shape.LocalName)'" }
    }
}
$canvas.Close()

function Convert-MarkToPng([int]$size) {
    $visual = [Windows.Media.DrawingVisual]::new()
    $context = $visual.RenderOpen()
    $context.PushTransform([Windows.Media.ScaleTransform]::new($size / 256, $size / 256))
    $context.DrawDrawing($mark)
    $context.Close()
    $bitmap = [Windows.Media.Imaging.RenderTargetBitmap]::new(
        $size, $size, 96, 96, [Windows.Media.PixelFormats]::Pbgra32)
    $bitmap.Render($visual)
    $encoder = [Windows.Media.Imaging.PngBitmapEncoder]::new()
    $encoder.Frames.Add([Windows.Media.Imaging.BitmapFrame]::Create($bitmap))
    $stream = [IO.MemoryStream]::new()
    try {
        $encoder.Save($stream)
        return ,$stream.ToArray()
    } finally {
        $stream.Dispose()
    }
}

$sizes = @(16, 20, 24, 32, 40, 48, 64, 128, 256)
$frames = foreach ($size in $sizes) {
    @{ Size = $size; Data = Convert-MarkToPng $size }
}
[IO.File]::WriteAllBytes((Join-Path $assets 'disk-atlas.png'), $frames[-1].Data)

$writer = [IO.BinaryWriter]::new([IO.File]::Create((Join-Path $assets 'disk-atlas.ico')))
try {
    $writer.Write([uint16]0)
    $writer.Write([uint16]1)
    $writer.Write([uint16]$frames.Count)
    $offset = 6 + 16 * $frames.Count
    foreach ($frame in $frames) {
        $writer.Write([byte]($frame.Size % 256))
        $writer.Write([byte]($frame.Size % 256))
        $writer.Write([uint16]0)
        $writer.Write([uint16]1)
        $writer.Write([uint16]32)
        $writer.Write([uint32]$frame.Data.Length)
        $writer.Write([uint32]$offset)
        $offset += $frame.Data.Length
    }
    foreach ($frame in $frames) {
        $writer.Write([byte[]]$frame.Data)
    }
} finally {
    $writer.Dispose()
}
