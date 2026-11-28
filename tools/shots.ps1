# Screenshot regression harness.
#
# Renders every page in the corpus with the browser's --screenshot mode and
# compares each capture with its baseline pixel by pixel. Baselines are
# machine-local (they depend on installed fonts), so they live under target/.
#
#   powershell -File tools\shots.ps1            compare against the baselines
#   powershell -File tools\shots.ps1 -Update    (re)record the baselines
#
# Exit code 1 when any page differs from its baseline by more than -Threshold
# percent of its pixels. Rendering is deterministic on one machine, so the
# default is tight: it fails on a change the size of a few characters.
param(
    [switch]$Update,
    [double]$Threshold = 0.02
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root 'target\release\ultrafast.exe'
if (-not (Test-Path $exe)) { $exe = Join-Path $root 'target\debug\ultrafast.exe' }
if (-not (Test-Path $exe)) { throw "build the browser first (cargo build --release)" }
$out = Join-Path $root 'target\shots'
$base = Join-Path $root 'target\shots-baseline'
New-Item -ItemType Directory -Force $out, $base | Out-Null

Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing @"
using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
public static class ShotDiff {
    // Fraction of pixels whose color differs by more than 8/255 in a channel.
    // Returns -1 when the two images have different sizes.
    public static double Fraction(string a, string b) {
        using (var x = new Bitmap(a))
        using (var y = new Bitmap(b)) {
            if (x.Width != y.Width || x.Height != y.Height) return -1.0;
            int w = x.Width, h = x.Height;
            var rect = new Rectangle(0, 0, w, h);
            var bx = x.LockBits(rect, ImageLockMode.ReadOnly, PixelFormat.Format32bppArgb);
            var by = y.LockBits(rect, ImageLockMode.ReadOnly, PixelFormat.Format32bppArgb);
            try {
                int n = Math.Abs(bx.Stride) * h;
                var dx = new byte[n];
                var dy = new byte[n];
                Marshal.Copy(bx.Scan0, dx, 0, n);
                Marshal.Copy(by.Scan0, dy, 0, n);
                long diff = 0;
                for (int i = 0; i < n; i += 4) {
                    if (Math.Abs(dx[i] - dy[i]) > 8 || Math.Abs(dx[i + 1] - dy[i + 1]) > 8
                        || Math.Abs(dx[i + 2] - dy[i + 2]) > 8) diff++;
                }
                return (double)diff / ((long)w * h);
            } finally {
                x.UnlockBits(bx);
                y.UnlockBits(by);
            }
        }
    }
}
"@

# Corpus: the demo pages at the repo root, plus the built-in welcome page.
$pages = @{}
Get-ChildItem $root -Filter *.html -File | ForEach-Object { $pages[$_.BaseName] = ("file:///" + ($_.FullName -replace '\\', '/')) }
$pages['welcome'] = 'about:welcome'

$failed = 0
foreach ($name in ($pages.Keys | Sort-Object)) {
    $png = Join-Path $out "$name.png"
    if (Test-Path $png) { Remove-Item $png }
    $err = Join-Path $out "$name.err.log"
    $p = Start-Process -FilePath $exe -ArgumentList '--screenshot', $pages[$name], $png -PassThru -RedirectStandardError $err
    if (-not $p.WaitForExit(60000)) { Stop-Process -Id $p.Id -Force; "{0,-14} TIMEOUT" -f $name; $failed++; continue }
    $ref = Join-Path $base "$name.png"
    if ($Update -or -not (Test-Path $ref)) {
        Copy-Item $png $ref -Force
        "{0,-14} baseline recorded" -f $name
        continue
    }
    $frac = [ShotDiff]::Fraction($ref, $png)
    if ($frac -lt 0) { "{0,-14} SIZE CHANGED" -f $name; $failed++ }
    elseif ($frac * 100 -gt $Threshold) { "{0,-14} {1,6:N2}% pixels differ  (threshold {2}%)" -f $name, ($frac * 100), $Threshold; $failed++ }
    else { "{0,-14} ok ({1:N3}%)" -f $name, ($frac * 100) }
}
if ($failed -gt 0) { "{0} page(s) differ from the baseline (captures in target\shots)" -f $failed; exit 1 }
"all {0} pages match the baseline" -f $pages.Count
