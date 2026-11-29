<#
.SYNOPSIS
    Captures a demo screen of xemnas without focus, clicks or keys.

.DESCRIPTION
    Starts the binary with `--demo --background`, which opens the window off
    every monitor and without taking focus, reaches the screen through
    `--open <route>` and copies the window with PrintWindow
    (PW_RENDERFULLCONTENT). Nothing on screen is covered and no input is
    sent, so it is safe while the machine is in use.

    Routes: overview, overview:flow0, review, review:queue, decisions,
    context, map, map:timeline, map:suggestions, map:file, map:entity:<name>,
    settings:<section> (ai, opencode, diagnostics, appearance, language).
    -Language picks the interface language (default en). -Size "WxH" sets
    the window (at least 1180x760, the app's minimum); -Compact is
    -Size 1180x760.
    XEMNAS_DEMO_CAPTURE=listening|unavailable sets the capture state and
    XEMNAS_DEMO_EMPTY_REVIEW=1 empties the sample project's queue.

.EXAMPLE
    powershell -File tools\capture-background.ps1 -Route map:timeline -Name timeline
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Route,
    [Parameter(Mandatory = $true)][string]$Name,
    [string]$ExePath = "target\debug\xemnas.exe",
    [ValidateSet('quiet', 'charcoal', 'organization', 'moss', 'midnight')][string]$Theme = 'quiet',
    [string]$Wallpaper = '',
    [ValidateSet('en', 'pt-BR', 'es', 'fr', 'de', 'it', 'ja', 'zh-CN', 'ko', 'ru')][string]$Language = 'en',
    [switch]$Compact,
    [ValidatePattern('^\d+x\d+$')][string]$Size = '',
    [int]$SettleMs = 3500
)

$ErrorActionPreference = 'Stop'
$ExePath = (Resolve-Path -LiteralPath $ExePath).Path
$shotDir = Join-Path $env:TEMP 'xemnas\shots'
New-Item -ItemType Directory -Force -Path $shotDir | Out-Null
$outPath = Join-Path $shotDir "$Name.png"

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public struct XemnasBgRect { public int Left; public int Top; public int Right; public int Bottom; }
public static class XemnasBg {
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, ref XemnasBgRect r);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] public static extern bool RedrawWindow(IntPtr h, IntPtr r, IntPtr rgn, uint flags);
}
'@

$arguments = @('--demo', '--background', '--open', $Route)
if ($Theme -ne 'quiet') { $arguments += @('--theme', $Theme) }
if ($Wallpaper -ne '') { $arguments += @('--wallpaper', $Wallpaper) }
if ($Language -ne 'en') { $arguments += @('--language', $Language) }
if ($Compact) {
    $arguments += '--compact'
    if ($Size -eq '') { $Size = '1180x760' }
} elseif ($Size -ne '') {
    $arguments += @('--size', $Size)
}
$proc = Start-Process -FilePath $ExePath -ArgumentList $arguments -PassThru
try {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt 60000) {
        $proc.Refresh()
        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) { break }
        Start-Sleep -Milliseconds 50
    }
    if ($proc.MainWindowHandle -eq [IntPtr]::Zero) { throw "no window appeared" }
    # The window can accept the resize before the app repaints at the new
    # size: PrintWindow then copies the old, larger layout clipped to the
    # window, and the title-bar buttons and the status bar fall outside the
    # bitmap. Force the repaint and refuse a frame that is missing them.
    function Test-Capture([System.Drawing.Bitmap]$bmp, [int]$w, [int]$h) {
        $close = 0
        for ($py = 8; $py -lt [Math]::Min(34, $h); $py += 2) {
            for ($px = [Math]::Max(0, $w - 70); $px -lt $w - 10; $px += 2) {
                $c = $bmp.GetPixel($px, $py)
                $v = [Math]::Max($c.R, [Math]::Max($c.G, $c.B))
                if ($v -gt $close) { $close = $v }
            }
        }
        $bar = 0
        for ($py = [Math]::Max(0, $h - 24); $py -lt $h - 4; $py += 2) {
            for ($px = 0; $px -lt $w; $px += 8) {
                $c = $bmp.GetPixel($px, $py)
                $v = [Math]::Max($c.R, [Math]::Max($c.G, $c.B))
                if ($v -gt $bar) { $bar = $v }
            }
        }
        return ($close -ge 120 -and $bar -ge 120)
    }

    $bmp = $null
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        if ($Size -ne '') {
            # The capture is exactly WxH pixels, whatever the display scale.
            # SWP_NOZORDER | SWP_NOACTIVATE: resize offscreen without focus or input.
            $width, $height = $Size.Split('x') | ForEach-Object { [int]$_ }
            if (-not [XemnasBg]::SetWindowPos($proc.MainWindowHandle, [IntPtr]::Zero, -12000, 0, $width, $height, 0x14)) {
                throw "background resize to $Size failed"
            }
        }
        # RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN: repaint now.
        [void][XemnasBg]::RedrawWindow($proc.MainWindowHandle, [IntPtr]::Zero, [IntPtr]::Zero, 0x181)
        Start-Sleep -Milliseconds $SettleMs

        $rect = New-Object XemnasBgRect
        [void][XemnasBg]::GetWindowRect($proc.MainWindowHandle, [ref]$rect)
        $width = $rect.Right - $rect.Left
        $height = $rect.Bottom - $rect.Top
        $shot = New-Object System.Drawing.Bitmap($width, $height)
        $g = [System.Drawing.Graphics]::FromImage($shot)
        $hdc = $g.GetHdc()
        $ok = [XemnasBg]::PrintWindow($proc.MainWindowHandle, $hdc, 2)
        $g.ReleaseHdc($hdc)
        $g.Dispose()
        if (-not $ok) { throw "PrintWindow failed" }
        if ($null -ne $bmp) { $bmp.Dispose() }
        $bmp = $shot
        if (Test-Capture $bmp $width $height) { break }
        Start-Sleep -Milliseconds 400
    }
    if (-not (Test-Capture $bmp $width $height)) {
        $bmp.Dispose()
        throw "capture at $Size did not repaint: window buttons or status bar missing"
    }
    $bmp.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Host "SHOT $outPath (${width}x${height})"
} finally {
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
}
