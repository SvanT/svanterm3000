# What the GPU renderer's keep-alive costs: a test window in front, one
# key to start the keep-alive, then -Seconds of nothing but keep-alive
# presents (bench SVKEEPALIVE=always: it never stops). Per variant: the
# app's CPU per thread, keep-alive presents (present log), CPU package power
# (Windows' Energy Meter, RAPL), GPU power (nvidia-smi) and, on battery, the
# system's power (Power Meter), the ACPI thermal zone and GPU temperature.
# Short: ~25 s a variant; rounds alternate the order, and a summary of the
# means per variant ends the run (also in <out>\results.csv).
#   .\kacost.ps1 -Exe ..\..\target\release\svanterm3000.exe -Variants off, always, always+nothreads
# Variants: "off" (SVKEEPALIVE=0: no presents while idle), "always", and
# "+nothreads" (SVD3D11NOTHREADS=1: the D3D11 device without the driver's
# internal threading), "+comp" (SVPRESENTER=comp: no keep-alive at all),
# "+every<ms>" (SVKEEPEVERY: the keep-alive's interval), "+profile" (the
# UI thread's profile, <base>.profile, see src/sampler.rs), "+covered"
# (another window, gpuprobe occlude, in front of it while measuring), and
# "none" (no test window at all: the machine's baseline).
#   .\kacost.ps1 -Exe ... -Variants none, off, always, off+covered, always+covered -Seconds 15 -Rounds 3
param(
    [string]$Exe,
    [string[]]$Variants = @('off', 'always', 'always+nothreads'),
    [int]$Seconds = 10,
    [int]$Rounds = 1,
    # Keep the present log on (SVPRESENTLOG) to count keep-alives. Off by
    # default: in bench builds it runs a WaitForVBlank thread and, for DXGI,
    # polls frame statistics every 0.5 ms, which costs more CPU than the
    # keep-alive does (measured 2026-12-05).
    [switch]$Log,
    # Also log present modes (PresentMon 2.x) during the measurement: is
    # the window still on the overlay plane ("Hardware Composed")?
    [string]$PresentMon,
    [string]$Monitor = 'DISPLAY1'
)
. "$PSScriptRoot\common.ps1"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class KaCost {
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("kernel32.dll")] static extern IntPtr OpenThread(uint access, bool inherit, uint id);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern int GetThreadDescription(IntPtr h, out IntPtr desc);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr p);
    [DllImport("ntdll.dll")] static extern int NtQueryInformationThread(IntPtr h, int cls, out IntPtr info, int len, IntPtr ret);
    // The thread's start address (ThreadQuerySetWin32StartAddress), to name
    // the module it runs in.
    public static long Start(int id) {
        IntPtr h = OpenThread(0x0040, false, (uint)id); // THREAD_QUERY_INFORMATION
        if (h == IntPtr.Zero) return 0;
        try { IntPtr a; return NtQueryInformationThread(h, 9, out a, IntPtr.Size, IntPtr.Zero) == 0 ? a.ToInt64() : 0; } finally { CloseHandle(h); }
    }
    public static string Name(int id) {
        IntPtr h = OpenThread(0x1000, false, (uint)id); // THREAD_QUERY_LIMITED_INFORMATION
        if (h == IntPtr.Zero) return "";
        try {
            IntPtr p;
            if (GetThreadDescription(h, out p) < 0 || p == IntPtr.Zero) return "";
            string s = Marshal.PtrToStringUni(p); LocalFree(p); return s;
        } finally { CloseHandle(h); }
    }
}
'@
$out = Join-Path ([IO.Path]::GetTempPath()) 'svkacost'
New-Item -ItemType Directory -Force $out | Out-Null
$env:SVMONITOR = $Monitor
Send-RemoteScripts

function Get-Threads($p) {
    $p.Refresh()
    $t = @{}
    foreach ($th in $p.Threads) { try { $t[$th.Id] = $th.TotalProcessorTime.TotalMilliseconds } catch {} }
    $t
}

$probe = Join-Path $Root 'tools\gpuprobe\target\release\gpuprobe.exe'
$results = [Collections.Generic.List[object]]::new()

# Counters while the caller's window state holds: package and system power,
# GPU power/busy/clock/temperature, thermal zone.
function Measure-Power([string]$base) {
    $smi = Start-Process nvidia-smi -ArgumentList '--query-gpu=power.draw,utilization.gpu,clocks.gr,temperature.gpu', '--format=csv,noheader,nounits', '-lms', '500' -PassThru -NoNewWindow -RedirectStandardOutput "$base.smi"
    $ctr = Get-Counter '\Energy Meter(rapl_package0_pkg)\Power', '\Power Meter(power meter (0))\Power', '\Thermal Zone Information(*)\Temperature' -SampleInterval 1 -MaxSamples $Seconds -ErrorAction SilentlyContinue
    Stop-Process $smi -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 200
    $avg = { param($like) ($ctr.CounterSamples | Where-Object Path -like $like | Measure-Object CookedValue -Average).Average }
    $g = @(Get-Content "$base.smi" | Where-Object { $_.Trim() -match '^[\d.]+(,\s*[\d.]+){3}$' } | ForEach-Object { , ($_.Trim() -split ',\s*' | ForEach-Object { [double]$_ }) })
    $col = { param($i) ($g | ForEach-Object { $_[$i] } | Measure-Object -Average).Average }
    [pscustomobject]@{ pkg = (& $avg '*rapl_package0_pkg*') / 1000; sys = (& $avg '*power meter (0)*') / 1000; tz = (& $avg '*_tz.thrm*') - 273.15; gw = & $col 0; gu = & $col 1; gc = & $col 2; gt = & $col 3 }
}

function Measure-Variant([string]$variant, [int]$round) {
    $base = Join-Path $out "$variant-$round"
    if ($variant -eq 'none') {
        Start-Sleep 3
        $m = Measure-Power $base
        "{0,-22} r{1}: CPU package {2:N2} W, system {3:N1} W, {4:N1} C; GPU {5:N2} W, {6:N0}% busy, {7:N0} MHz, {8:N0} C" -f $variant, $round, $m.pkg, $m.sys, $m.tz, $m.gw, $m.gu, $m.gc, $m.gt
        $results.Add([pscustomobject]@{ variant = $variant; round = $round; cpu_ms = 0; pkg = $m.pkg; sys = $m.sys; tz = $m.tz; gpu = $m.gw; gpu_mhz = $m.gc; gpu_c = $m.gt })
        return
    }
    Stop-RemoteTmux
    $title = "SVTEST-ka-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
    Remove-Item "$base.*" -ErrorAction SilentlyContinue
    $mode, $opts = $variant -split '\+'
    $env:SVRENDERER = 'd3d11'; $env:SVNOCLIPBOARD = '1'
    if ($Log) { $env:SVPRESENTLOG = "$base.present" }
    $env:SVKEEPALIVE = if ($mode -eq 'off') { '0' } else { 'always' }
    if ($opts -contains 'nothreads') { $env:SVD3D11NOTHREADS = '1' }
    if ($opts -contains 'comp') { $env:SVPRESENTER = 'comp' }
    # "+every<ms>": keep-alive timer interval (SVKEEPEVERY; default 40 ms).
    foreach ($o in $opts) { if ($o -match '^every(\d+)$') { $env:SVKEEPEVERY = $Matches[1] } }
    # "+profile": sample the UI thread (SVPROFILE, written at exit to <base>.profile).
    if ($opts -contains 'profile') { $env:SVPROFILE = "$base.profile"; $env:SVPROFILETHREAD = 'ui' }
    try { $p = Start-TestWindow $Exe $Scenarios['idle'] $title } finally { Remove-Item env:SVRENDERER, env:SVPRESENTLOG, env:SVNOCLIPBOARD, env:SVKEEPALIVE, env:SVD3D11NOTHREADS, env:SVPRESENTER, env:SVPROFILE, env:SVPROFILETHREAD, env:SVKEEPEVERY -ErrorAction SilentlyContinue }
    try {
        Start-Sleep 8
        $p.Refresh(); $h = $p.MainWindowHandle
        if ($h -eq [IntPtr]::Zero) { throw "no window for $title" }
        [KaCost]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [KaCost]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
        [void][KaCost]::BringWindowToTop($h); [void][KaCost]::SetForegroundWindow($h)
        # One key and its undo: starts the keep-alive (with "always" it never stops).
        [void][KaCost]::PostMessage($h, 0x102, [IntPtr][int][char]',', [IntPtr]::Zero); Start-Sleep -Milliseconds 300
        [void][KaCost]::PostMessage($h, 0x102, [IntPtr]0x7f, [IntPtr]::Zero)
        Start-Sleep 3
        $front = [KaCost]::GetForegroundWindow() -eq $h
        $o = $null
        if ($opts -contains 'covered') {
            # Another window in front, for the measurement and a bit more.
            $o = Start-Process $probe -ArgumentList 'occlude', $Monitor, (($Seconds + 6) * 1000) -PassThru -NoNewWindow -RedirectStandardOutput "$base.occ"
            $occ = [IntPtr]::Zero
            for ($w = 0; $w -lt 50 -and $occ -eq [IntPtr]::Zero; $w++) { Start-Sleep -Milliseconds 20; $l = Get-Content "$base.occ" -ErrorAction SilentlyContinue | Select-Object -First 1; if ($l) { $occ = [IntPtr][long]$l } }
            if ($occ -eq [IntPtr]::Zero) { throw 'no occluder window' }
            [KaCost]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [KaCost]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
            [void][KaCost]::BringWindowToTop($occ); [void][KaCost]::SetForegroundWindow($occ)
            Start-Sleep 1
            $front = -not ([KaCost]::GetForegroundWindow() -eq $occ)
        }
        if ($PresentMon) { $pm = Start-Process $PresentMon -ArgumentList '--process_id', $p.Id, '--output_file', "$base.csv", '--no_console_stats', '--qpc_time', '--session_name', 'svkacost', '--stop_existing_session' -PassThru -WindowStyle Hidden; Start-Sleep 2 }
        $t0 = Get-Threads $p; $q0 = [Diagnostics.Stopwatch]::GetTimestamp()
        $m = Measure-Power $base
        $t1 = Get-Threads $p; $q1 = [Diagnostics.Stopwatch]::GetTimestamp()
        $modes = ''
        if ($PresentMon) {
            & $PresentMon --session_name svkacost --terminate_existing_session 2>&1 | Out-Null; $pm.WaitForExit(10000) | Out-Null
            $rows = @(Import-Csv "$base.csv")
            $ms = @($rows | ForEach-Object { [double]$_.MsBetweenPresents } | Sort-Object)
            $modes = '; PresentMon: ' + (($rows | Group-Object PresentMode | ForEach-Object { "$($_.Count) x $($_.Name)" }) -join ', ') + $(if ($ms.Count) { ", between presents p50 {0:N1} max {1:N1} ms" -f $ms[[int]($ms.Count / 2)], $ms[-1] })
        }
        $secs = ($q1 - $q0) / [Diagnostics.Stopwatch]::Frequency
        $mods = @($p.Modules | ForEach-Object { [pscustomobject]@{ lo = $_.BaseAddress.ToInt64(); hi = $_.BaseAddress.ToInt64() + $_.ModuleMemorySize; name = $_.ModuleName } })
        $where = { param($id) $a = [KaCost]::Start($id); $m = $mods | Where-Object { $a -ge $_.lo -and $a -lt $_.hi } | Select-Object -First 1; if ($m) { '{0}+0x{1:x}' -f $m.name, ($a - $m.lo) } else { '?' } }
        $nk = if (-not $Log) { -1 } else { @(Get-Content "$base.present" | Where-Object { $_ -match '^K (\d+)' -and [long]$Matches[1] -ge $q0 -and [long]$Matches[1] -le $q1 }).Count }
        $np = if (-not $Log) { -1 } else { @(Get-Content "$base.present" | Where-Object { $_ -match '^P (\d+)' -and [long]$Matches[1] -ge $q0 -and [long]$Matches[1] -le $q1 }).Count }
        $cpu = 0; $rows = foreach ($id in $t1.Keys) { $d = $t1[$id] - $(if ($t0.ContainsKey($id)) { $t0[$id] } else { 0 }); $cpu += $d; if ($d -ge 5) { [pscustomobject]@{ id = $id; name = [KaCost]::Name($id); start = & $where $id; ms = [math]::Round($d) } } }
        $kas = if ($nk -ge 0) { " keep-alives $nk ($('{0:N1}' -f ($nk / $secs))/s), other presents $np;" } else { '' }
        "{0,-22} r{1} front {2}:{3} app CPU {4:N0} ms ({5:N1}% of a core); CPU package {6:N2} W, system {7:N1} W, {8:N1} C; GPU {9:N2} W, {10:N0}% busy, {11:N0} MHz, {12:N0} C{13}" -f $variant, $round, $front, $kas, $cpu, ($cpu / 10 / $secs), $m.pkg, $m.sys, $m.tz, $m.gw, $m.gu, $m.gc, $m.gt, $modes
        $results.Add([pscustomobject]@{ variant = $variant; round = $round; cpu_ms = $cpu * 10 / $secs; pkg = $m.pkg; sys = $m.sys; tz = $m.tz; gpu = $m.gw; gpu_mhz = $m.gc; gpu_c = $m.gt })
        $rows | Sort-Object ms -Descending | Select-Object -First 6 | ForEach-Object { "      thread {0,6} {1,-16} {2,-36} {3,5} ms" -f $_.id, $_.name, $_.start, $_.ms }
    } finally {
        if ($o -and -not $o.HasExited) { Stop-Process $o -ErrorAction SilentlyContinue }
        Stop-TestWindow $p
        Stop-RemoteTmux
    }
}

for ($r = 1; $r -le $Rounds; $r++) {
    $order = if ($r % 2) { $Variants } else { $Variants[($Variants.Count - 1)..0] }
    foreach ($v in $order) { Measure-Variant $v $r }
}
$results | Export-Csv (Join-Path $out 'results.csv')
"summary, means over rounds (app CPU per 10 s; system power only on battery):"
$results | Group-Object variant | ForEach-Object {
    $a = { param($n) ($_.Group | Measure-Object $n -Average).Average }
    "  {0,-22} app CPU {1,5:N0} ms  package {2:N2} W  system {3:N1} W  GPU {4:N2} W {5,4:N0} MHz  temps {6:N1} / {7:N0} C" -f $_.Name, (& $a cpu_ms), (& $a pkg), (& $a sys), (& $a gpu), (& $a gpu_mhz), (& $a tz), (& $a gpu_c)
}
