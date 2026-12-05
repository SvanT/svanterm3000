# Echo latency under VRR: types into svanterm (posted WM_CHAR: no focus
# needed, but the window is brought to the front: G-SYNC follows the
# foreground window) while gpuprobe records the monitor's
# scanline, then joins keypresses, the app's present log (SVPRESENTLOG) and
# the scanline trace (vrrtype.py). DXGI's frame statistics and PresentMon
# sit on the nominal refresh grid under VRR, so the scanline is the clock:
# an echo is on screen when the first scan after its present starts.
# Two patterns per window: "typing" (a key every 120-250 ms, so keep-alive
# presents run between keys) and "isolated" (a key every 4-5 s, or
# -IsolatedGap min, max seconds, after keep-alive has stopped). Bench build; G-SYNC state is whatever is set.
# -Covers 3, 10, 30: then, per value, another window (gpuprobe occlude: full
# size, repainting) is brought to the front for that many seconds, this one
# is switched back to, and 4 keys follow ("switch-first", then "switch").
# -Minimize: minimize the window instead (then restore it).
# -Scenario flood: a tmux pane floods below the echo pane; the echo is then
# the first present after the app's echo mark.
#   .\vrrtype.ps1 -Exe ..\..\target\release\svanterm3000.exe -Present comp, dxgi
#   .\vrrtype.ps1 -Exe ... -Typing 0 -Isolated 0 -Covers 3, 10, 30
param(
    [string]$Exe,
    [string[]]$Present = @('comp', 'dxgi'),
    [int]$Rounds = 2,
    [int]$Typing = 60,
    [int]$Isolated = 12,
    # Seconds between isolated keys, min and max (e.g. 20, 40: past the 10 s keep-alive).
    [int[]]$IsolatedGap = @(4, 5),
    [int[]]$Covers = @(),
    [ValidateSet('idle', 'flood', 'silent')][string]$Scenario = 'idle',
    # With -Covers: minimize the window for that long instead of covering it.
    [switch]$Minimize,
    [string]$Monitor = 'DISPLAY1',
    # Also log present modes (PresentMon 2.x; no admin needed with a session name).
    [string]$PresentMon,
    # Diagnostics for refused promotions: PresentMon logs every process, and
    # after each switch back the visible windows above this one that overlap
    # it are written to <base>.above.
    [switch]$Diag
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
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern int GetWindowLong(IntPtr h, int i);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, System.Text.StringBuilder s, int n);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
    [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr h, int a, out int v, int n);
    [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT v, int n);
    // Visible, uncloaked windows above `target` in z-order (EnumWindows goes
    // top first) whose frame overlaps it: one line each.
    public static string Above(IntPtr target) {
        RECT t; DwmGetWindowAttribute(target, 9, out t, 16); // DWMWA_EXTENDED_FRAME_BOUNDS
        var sb = new System.Text.StringBuilder();
        EnumWindows((h, l) => {
            if (h == target) return false;
            if (!IsWindowVisible(h)) return true;
            int cloaked; DwmGetWindowAttribute(h, 14, out cloaked, 4);
            if (cloaked != 0) return true;
            RECT r; if (DwmGetWindowAttribute(h, 9, out r, 16) != 0) GetWindowRect(h, out r);
            if (r.R <= t.L || r.L >= t.R || r.B <= t.T || r.T >= t.B || r.R - r.L <= 0 || r.B - r.T <= 0) return true;
            uint pid; GetWindowThreadProcessId(h, out pid);
            string proc = "?"; try { proc = System.Diagnostics.Process.GetProcessById((int)pid).ProcessName; } catch {}
            var c = new System.Text.StringBuilder(256); GetClassName(h, c, 256);
            var w = new System.Text.StringBuilder(256); GetWindowText(h, w, 256);
            sb.AppendFormat("{0} pid {1} class '{2}' title '{3}' at {4},{5} {6}x{7} exstyle 0x{8:x}", proc, pid, c, w, r.L, r.T, r.R - r.L, r.B - r.T, GetWindowLong(h, -20));
            sb.AppendLine();
            return true;
        }, IntPtr.Zero);
        return sb.ToString();
    }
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
    # "dxgi+always": keep-alive presents never stop once started (bench
    # SVKEEPALIVE=always), also while another window is in front.
    if ($opt -eq 'always') { $env:SVKEEPALIVE = 'always' }
    # "dxgi+noreturn": no promotion when the window comes back to the front
    # (bench SVRETURN=0), as before 2026-12-05.
    if ($opt -eq 'noreturn') { $env:SVRETURN = '0' }
    # "dxgi+promgap<ms>": promotion presents at most every <ms> (SVPROMOTEGAP).
    if ($opt -match '^promgap([\d.]+)$') { $env:SVPROMOTEGAP = $Matches[1] }
    # "dxgi+keepbehind": keep-alive goes on while another window has the focus (SVKEEPBEHIND=1).
    if ($opt -eq 'keepbehind') { $env:SVKEEPBEHIND = '1' }
    # "dxgi+nosure": promotion on coming back stops as soon as direct() says so (SVPROMOTESURE=0).
    if ($opt -eq 'nosure') { $env:SVPROMOTESURE = '0' }
    # "dxgi+promn<n>": promotion gives up after <n> presents (SVPROMOTEN), not 150.
    if ($opt -match '^promn(\d+)$') { $env:SVPROMOTEN = $Matches[1] }
    # "dxgi+keep8": a keep-alive every 8 ms (SVKEEPEVERY), above the panel's VRR minimum.
    if ($opt -match '^keep(\d+)$') { $env:SVKEEPEVERY = $Matches[1] }
    # "dxgi+for10000": keep-alive presents for 10 s after activity (SVKEEPFOR),
    # longer than the isolated keys' gaps.
    if ($opt -match '^for(\d+)$') { $env:SVKEEPFOR = $Matches[1] }
    $env:SVRENDERER = 'd3d11'; $env:SVPRESENTER = $which; $env:SVPRESENTLOG = "$base.present"; $env:SVNOCLIPBOARD = '1'
    try { $p = Start-TestWindow $Exe $Scenarios[$Scenario] $title } finally { Remove-Item env:SVRENDERER, env:SVPRESENTER, env:SVPRESENTLOG, env:SVNOCLIPBOARD, env:SVKEEPALIVE, env:SVKEEPEVERY, env:SVKEEPFOR, env:SVRETURN, env:SVPROMOTEGAP, env:SVKEEPBEHIND, env:SVPROMOTESURE, env:SVPROMOTEN -ErrorAction SilentlyContinue }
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
        $pmWho = if ($Diag) { @() } else { @('--process_name', 'svanterm3000.exe') }
        if ($PresentMon) { $pm = Start-Process $PresentMon -ArgumentList ($pmWho + @('--output_file', "$base.csv", '--no_console_stats', '--qpc_time', '--session_name', 'svtest', '--stop_existing_session')) -PassThru -WindowStyle Hidden; Start-Sleep 2 }
        $seconds = $Typing * 0.2 + $Isolated * (($IsolatedGap[0] + $IsolatedGap[-1]) / 2 + 0.6) + 3 + ($Covers | ForEach-Object { $_ + 4 } | Measure-Object -Sum).Sum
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
        for ($i = 0; $i -lt $Isolated; $i++) { Start-Sleep -Milliseconds $rnd.Next($IsolatedGap[0] * 1000, $IsolatedGap[-1] * 1000 + 1); & $send 'isolated' $i }
        if ($Isolated % 2) { & $send 'isolated' 1 }
        foreach ($c in $Covers) {
            # A key, then another window in front for $c s (closing itself
            # 2 s after we've switched back, as when it stays open behind).
            & $send 'pre' 0; Start-Sleep -Milliseconds 200; & $send 'pre' 1; Start-Sleep 1
            if ($Minimize) {
                [void][VrrType]::ShowWindow($h, 6)  # SW_MINIMIZE
                Start-Sleep -Milliseconds ($c * 1000)
                $wasFront = [VrrType]::IsIconic($h)
                [VrrType]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [VrrType]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
                [void][VrrType]::ShowWindow($h, 9)  # SW_RESTORE
                [void][VrrType]::BringWindowToTop($h); [void][VrrType]::SetForegroundWindow($h)
                $o = $null
            } else {
                $occOut = "$base.occ$c"
                $o = Start-Process $probe -ArgumentList 'occlude', $Monitor, ($c * 1000 + 2500) -PassThru -NoNewWindow -RedirectStandardOutput $occOut
                $occ = [IntPtr]::Zero
                for ($w = 0; $w -lt 50 -and $occ -eq [IntPtr]::Zero; $w++) { Start-Sleep -Milliseconds 20; $l = Get-Content $occOut -ErrorAction SilentlyContinue | Select-Object -First 1; if ($l) { $occ = [IntPtr][long]$l } }
                if ($occ -eq [IntPtr]::Zero) { throw 'no occluder window' }
                [VrrType]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [VrrType]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
                [void][VrrType]::BringWindowToTop($occ); [void][VrrType]::SetForegroundWindow($occ)
                Start-Sleep -Milliseconds ($c * 1000)
                $wasFront = [VrrType]::GetForegroundWindow() -eq $occ
                # Switch back, as Alt-Tab would.
                [VrrType]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [VrrType]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
                [void][VrrType]::BringWindowToTop($h); [void][VrrType]::SetForegroundWindow($h)
            }
            Start-Sleep -Milliseconds 500
            if ($Diag) { Add-Content "$base.above" "== back after $c s at $([Diagnostics.Stopwatch]::GetTimestamp()) (foreground $([VrrType]::GetForegroundWindow() -eq $h))"; Add-Content "$base.above" ([VrrType]::Above($h)) }
            "    $(if ($Minimize) { 'minimized' } else { 'covered' }) $c s ($(if ($Minimize) { 'was minimized' } else { 'other window in front' }): $wasFront), back in front: $([VrrType]::GetForegroundWindow() -eq $h)"
            for ($i = 0; $i -lt 4; $i++) { & $send ($(if ($i) { 'switch' } else { 'switch-first' })) $i; Start-Sleep -Milliseconds 150 }
            if ($o) { $o.WaitForExit(10000) | Out-Null }
            if (-not $Minimize) { Remove-Item $occOut -ErrorAction SilentlyContinue }
            Start-Sleep 1
        }
        Set-Content "$base.keys" $keys
        $tr.WaitForExit(120000) | Out-Null
        if ($PresentMon) { & $PresentMon --session_name svtest --terminate_existing_session 2>&1 | Out-Null; $pm.WaitForExit(10000) | Out-Null; Import-Csv "$base.csv" | Where-Object Application -like 'svanterm*' | Group-Object PresentMode, AllowsTearing | ForEach-Object { "    PresentMon: $($_.Count) x $($_.Name)" } }
        "$presenter round $round : window in front for $script:fg of $($keys.Count) keys"
        $p.Refresh(); "    process CPU $([math]::Round($p.TotalProcessorTime.TotalSeconds, 2)) s since start"
    } finally {
        Stop-TestWindow $p
        Stop-RemoteTmux
    }
    python -I (Join-Path $PSScriptRoot 'vrrtype.py') $base $which $Scenario
}

for ($r = 1; $r -le $Rounds; $r++) {
    $order = if ($r % 2) { $Present } else { $Present[($Present.Count - 1)..0] }
    foreach ($pr in $order) { Measure-Run $pr $r }
}
