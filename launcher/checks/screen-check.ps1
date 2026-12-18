# What only the screen shows: the left panel's Mica backdrop, and maximising by a double click on the toolbar and
# back by the maximise button. Starts the launcher's --shot --onscreen run on a scratch copy of the folder (the
# window shows at the screen's top-left for about 5 seconds, above the others, without taking the focus), takes
# the screen's pixels of the window while it shows the backdrop, and prints the window's state after each step.
#   powershell -NoProfile -ExecutionPolicy Bypass -File checks\screen-check.ps1 -Exe <exe> -Root <scratch copy> -Out <folder>
param([Parameter(Mandatory)] [string]$Exe, [Parameter(Mandatory)] [string]$Root, [Parameter(Mandatory)] [string]$Out)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Out | Out-Null
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Win {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    public static IntPtr Of(uint pid) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) { found = h; return false; } return true; }, IntPtr.Zero);
        return found;
    }
}
'@
[void][Win]::SetProcessDPIAware()
$stdout = Join-Path $Out 'screen-run.txt'
$p = Start-Process -FilePath $Exe -ArgumentList @('--shot', (Join-Path $Out 'window.png'), '--onscreen', '--root', $Root) -PassThru -RedirectStandardOutput $stdout
# The first step holds the window still for about 2.5 s after its arrival.
Start-Sleep -Milliseconds 1800
$h = [Win]::Of([uint32]$p.Id)
if ($h -eq [IntPtr]::Zero) { Write-Host 'the window was not found' } else {
    $r = New-Object Win+RECT
    [void][Win]::GetWindowRect($h, [ref]$r)
    $w = $r.R - $r.L; $ht = $r.B - $r.T
    $bmp = New-Object System.Drawing.Bitmap $w, $ht
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($r.L, $r.T, 0, 0, $bmp.Size)
    $bmp.Save((Join-Path $Out 'screen-backdrop.png'), [System.Drawing.Imaging.ImageFormat]::Png)
    Write-Host "window at $($r.L),$($r.T) ${w}x$ht; screen pixels: $(Join-Path $Out 'screen-backdrop.png')"
}
$p.WaitForExit()
Get-Content $stdout
exit $p.ExitCode
