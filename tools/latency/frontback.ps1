# Does a svanterm presenting behind cost the window in front its overlay?
# Window A (in front, the "other app": a svanterm with its keep-alive always
# on, ~21 presents/s, a flip-model app like Chromium's) covers window B (the
# terminal behind). PresentMon logs both. Per variant of B:
#   idle    as shipped: no presents while another window has the keyboard
#   behind  keeps presenting behind (bench SVKEEPBEHIND=1, SVKEEPALIVE=always)
#   alone   no B at all
#   whole   idle, as a borderless window over the whole monitor (bench SVWHOLE=1)
#   wholemark  the same, marked not fullscreen: the taskbar stays on top (SVWHOLE=mark)
# Phase 1: A in front for -Steady s (share of A's presents on an overlay).
# Phase 2 (not alone): -Switches times B to the front for -BFront s, then A
# again for 3 s; time from each one's coming to the front to its first
# overlay present. -Tail: A then stays in
# front that long.
#   .\frontback.ps1 -Exe ..\..\target\release\svanterm3000.exe -PresentMon <PresentMon.exe>
param(
    [string]$Exe,
    [string]$PresentMon,
    [string[]]$Variants = @('idle', 'behind', 'alone'),
    [int]$Rounds = 2,
    [int]$Steady = 15,
    [int]$Switches = 4,
    # How long B stays in front each time.
    [int]$BFront = 3,
    # Then A stays in front this long: how long until it's on an overlay again.
    [int]$Tail = 0,
    [string]$Monitor = 'DISPLAY1'
)
. "$PSScriptRoot\common.ps1"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class FrontBack {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    public static bool Front(IntPtr h) {
        // Windows' foreground lock: tap Alt first.
        keybd_event(0x12, 0, 0, UIntPtr.Zero); keybd_event(0x12, 0, 2, UIntPtr.Zero);
        BringWindowToTop(h); SetForegroundWindow(h);
        for (int i = 0; i < 100 && GetForegroundWindow() != h; i++) System.Threading.Thread.Sleep(10);
        return GetForegroundWindow() == h;
    }
}
'@
$out = Join-Path ([IO.Path]::GetTempPath()) 'svfrontback'
New-Item -ItemType Directory -Force $out | Out-Null
$env:SVMONITOR = $Monitor
Send-RemoteScripts
$envs = 'SVRENDERER', 'SVPRESENTER', 'SVNOCLIPBOARD', 'SVKEEPALIVE', 'SVKEEPBEHIND', 'SVWHOLE'
function Start-One([string]$Name, [hashtable]$Vars) {
    $title = "SVTEST-fb-$Name-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
    $env:SVRENDERER = 'd3d11'; $env:SVPRESENTER = 'dxgi'; $env:SVNOCLIPBOARD = '1'
    foreach ($k in $Vars.Keys) { Set-Item "env:$k" $Vars[$k] }
    try { $p = Start-TestWindow $Exe $Scenarios['idle'] $title } finally { foreach ($k in $envs) { Remove-Item "env:$k" -ErrorAction SilentlyContinue } }
    Start-Sleep 8
    $p.Refresh()
    if ($p.MainWindowHandle -eq [IntPtr]::Zero) { throw "no window for $title" }
    $p
}
$qpc = { [Diagnostics.Stopwatch]::GetTimestamp() }
try {
    foreach ($round in 1..$Rounds) {
        foreach ($v in $Variants) {
            $base = Join-Path $out "$v-$round"
            Remove-Item "$base.*" -ErrorAction SilentlyContinue
            $a = $null; $b = $null
            try {
                if ($v -ne 'alone') {
                    $vars = switch ($v) {
                        'behind' { @{ SVKEEPBEHIND = '1'; SVKEEPALIVE = 'always' } }
                        'whole' { @{ SVWHOLE = '1' } }
                        'wholemark' { @{ SVWHOLE = 'mark' } }
                        default { @{} }
                    }
                    $b = Start-One 'B' $vars
                    if (-not [FrontBack]::Front($b.MainWindowHandle)) { throw 'could not bring B to the front' }
                    Start-Sleep 1
                }
                $a = Start-One 'A' @{ SVKEEPALIVE = 'always' }
                if (-not [FrontBack]::Front($a.MainWindowHandle)) { throw 'could not bring A to the front' }
                Start-Sleep 2
                $pm = Start-Process $PresentMon -ArgumentList '--process_name', 'svanterm3000.exe', '--output_file', "$base.csv", '--no_console_stats', '--qpc_time', '--session_name', 'svtest', '--stop_existing_session' -PassThru -WindowStyle Hidden
                Start-Sleep 2
                $marks = [Collections.Generic.List[string]]::new()
                $marks.Add("pids $($a.Id) $(if ($b) { $b.Id } else { 0 })")
                $marks.Add("steady $(& $qpc)")
                Start-Sleep $Steady
                $marks.Add("steady-end $(& $qpc)")
                if ($b) {
                    foreach ($i in 1..$Switches) {
                        $marks.Add("b-front $(& $qpc)")
                        if (-not [FrontBack]::Front($b.MainWindowHandle)) { throw 'could not bring B to the front' }
                        Start-Sleep $BFront
                        $marks.Add("a-back $(& $qpc)")
                        if (-not [FrontBack]::Front($a.MainWindowHandle)) { throw 'could not bring A to the front' }
                        Start-Sleep 3
                    }
                }
                Start-Sleep $Tail
                $marks.Add("end $(& $qpc)")
                & $PresentMon --session_name svtest --terminate_existing_session 2>&1 | Out-Null
                $pm.WaitForExit(10000) | Out-Null
                $marks | Set-Content "$base.marks"
            } finally {
                Stop-TestWindow $a; Stop-TestWindow $b
                Stop-RemoteTmux
            }
            python -I (Join-Path $PSScriptRoot 'frontback.py') $base
        }
    }
} finally {
    Remove-Item env:SVMONITOR -ErrorAction SilentlyContinue
}
