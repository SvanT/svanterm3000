# Echo latency under VRR: types into svanterm (posted WM_CHAR: no focus
# needed, but the window is brought to the front: G-SYNC follows the
# foreground window) while gpuprobe records the monitor's
# scanline, then joins keypresses, the app's present log (SVPRESENTLOG) and
# the scanline trace (vrrtype.py). DXGI's frame statistics and PresentMon
# sit on the nominal refresh grid under VRR, so the scanline is the clock:
# an echo is on screen when the first scan after its present starts.
# Two patterns per window: "typing" (a key every 120-250 ms, so keep-alive
# presents run between keys) and "isolated" (a key every 4-5 s, after
# keep-alive has stopped). Bench build; G-SYNC state is whatever is set.
#   .\vrrtype.ps1 -Exe ..\..\target\release\svanterm3000.exe -Present comp, dxgi
param(
    [string]$Exe,
    [string[]]$Present = @('comp', 'dxgi'),
    [int]$Rounds = 2,
    [int]$Typing = 60,
    [int]$Isolated = 12,
    [string]$Monitor = 'DISPLAY1',
    # Also log present modes (PresentMon 2.x; no admin needed with a session name).
    [string]$PresentMon
)
. "$PSScriptRoot\common.ps1"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class VrrType {
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern void SwitchToThisWindow(IntPtr h, bool alt);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
}
'@
$probe = Join-Path $Root 'tools\gpuprobe\target\release\gpuprobe.exe'
$out = Join-Path ([IO.Path]::GetTempPath()) 'svvrrtype'
New-Item -ItemType Directory -Force $out | Out-Null
$env:SVMONITOR = $Monitor
Send-RemoteScripts
$rnd = [Random]::new(1)

function Measure-Run([string]$presenter, [int]$round) {
    Stop-RemoteTmux
    $title = "SVTEST-vrr-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
    $base = Join-Path $out "$presenter-$round"
    Remove-Item "$base.*" -ErrorAction SilentlyContinue
    # "dxgi+nokeep": without keep-alive presents (SVKEEPALIVE=0, bench builds).
    $which, $opt = $presenter -split '\+'
    if ($opt -eq 'nokeep') { $env:SVKEEPALIVE = '0' }
    # "dxgi+promote": keep-alive presents only until the window is direct.
    if ($opt -eq 'promote') { $env:SVKEEPALIVE = 'promote' }
    # "dxgi+keep8": a keep-alive every 8 ms (SVKEEPEVERY), above the panel's VRR minimum.
    if ($opt -match '^keep(\d+)$') { $env:SVKEEPEVERY = $Matches[1] }
    $env:SVRENDERER = 'd3d11'; $env:SVPRESENTER = $which; $env:SVPRESENTLOG = "$base.present"; $env:SVNOCLIPBOARD = '1'
    try { $p = Start-TestWindow $Exe 'lat.sh' $title } finally { Remove-Item env:SVRENDERER, env:SVPRESENTER, env:SVPRESENTLOG, env:SVNOCLIPBOARD, env:SVKEEPALIVE, env:SVKEEPEVERY -ErrorAction SilentlyContinue }
    try {
        Start-Sleep 8
        $p.Refresh(); $h = $p.MainWindowHandle
        if ($h -eq [IntPtr]::Zero) { throw "no window for $title" }
        # G-SYNC follows the foreground window (measured): bring it to the front.
        # Windows' foreground lock: tap Alt first, as Probe.cs does.
        [VrrType]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [VrrType]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
        [void][VrrType]::BringWindowToTop($h); [void][VrrType]::SetForegroundWindow($h); Start-Sleep 1
        if ([VrrType]::GetForegroundWindow() -ne $h) { throw "could not bring $title to the front" }
        $wr = [VrrType+RECT]::new(); [void][VrrType]::GetWindowRect($h, [ref]$wr)
        "$presenter round $round : window maximized $([VrrType]::IsZoomed($h)), rect $($wr.L),$($wr.T) - $($wr.R),$($wr.B)"
        if ($PresentMon) { $pm = Start-Process $PresentMon -ArgumentList '--process_name', 'svanterm3000.exe', '--output_file', "$base.csv", '--no_console_stats', '--qpc_time', '--session_name', 'svtest', '--stop_existing_session' -PassThru -WindowStyle Hidden; Start-Sleep 2 }
        $seconds = $Typing * 0.2 + $Isolated * 4.6 + 3
        $tr = Start-Process $probe -ArgumentList 'scantrace', $Monitor, $seconds, "$base.scan" -PassThru -WindowStyle Hidden
        Start-Sleep -Milliseconds 500
        $keys = [Collections.Generic.List[string]]::new()
        $script:fg = 0
        $send = {
            param($pattern, $n)
            # ',' then DEL (the app's Backspace) in turn: every key echoes.
            $ch = if ($n % 2) { 0x7f } else { [int][char]',' }
            $t = [Diagnostics.Stopwatch]::GetTimestamp()
            [void][VrrType]::PostMessage($h, 0x102, [IntPtr]$ch, [IntPtr]::Zero)
            $front = [int]([VrrType]::GetForegroundWindow() -eq $h)
            $keys.Add("$pattern $t $front")
            $script:fg += $front
        }
        for ($i = 0; $i -lt $Typing; $i++) { & $send 'typing' $i; Start-Sleep -Milliseconds $rnd.Next(120, 251) }
        if ($Typing % 2) { & $send 'typing' 1; Start-Sleep -Milliseconds 200 }  # leave no ',' behind
        for ($i = 0; $i -lt $Isolated; $i++) { Start-Sleep -Milliseconds $rnd.Next(4000, 5001); & $send 'isolated' $i }
        if ($Isolated % 2) { & $send 'isolated' 1 }
        Set-Content "$base.keys" $keys
        $tr.WaitForExit(120000) | Out-Null
        if ($PresentMon) { & $PresentMon --session_name svtest --terminate_existing_session 2>&1 | Out-Null; $pm.WaitForExit(10000) | Out-Null; Import-Csv "$base.csv" | Group-Object PresentMode, AllowsTearing | ForEach-Object { "    PresentMon: $($_.Count) x $($_.Name)" } }
        "$presenter round $round : window in front for $script:fg of $($keys.Count) keys"
    } finally {
        Stop-TestWindow $p
        Stop-RemoteTmux
    }
    python -I (Join-Path $PSScriptRoot 'vrrtype.py') $base $which
}

for ($r = 1; $r -le $Rounds; $r++) {
    $order = if ($r % 2) { $Present } else { $Present[($Present.Count - 1)..0] }
    foreach ($pr in $order) { Measure-Run $pr $r }
}
