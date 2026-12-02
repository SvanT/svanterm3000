# Connection-loss tests. A bench build connects through a local relay
# (SVCONNECT; the real host key is still checked) and runs a throwaway tmux
# pane printing ',' every 250 ms. From the trace's wall-clock marks: when
# output stopped, what the app said, when output came back. Needs a bench
# build; doesn't type, so the machine can be in use.
#   .\drop.ps1 -Exe ..\..\target\release\svanterm3000.exe -Mode hang -Seconds 3, 10, 30
# Modes:
#   hang     the link goes silent (data stops both ways, sockets stay open,
#            like a dead Wi-Fi link); new connections hang
#   offline  the same, but new connections fail at once (no network at all)
#   sleep    the app is frozen and the link goes silent (a laptop asleep);
#            the app is thawed first and the link comes back 5 s later, as
#            Wi-Fi does after waking
#   dns      the host name doesn't resolve, from the start: how often it
#            retries, and whether threads pile up
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('hang', 'offline', 'sleep', 'dns')][string]$Mode = 'hang',
    [int[]]$Seconds = @(3, 10, 30),
    # As a tmux control-mode client.
    [switch]$Control
)
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Net; using System.Net.Sockets; using System.Threading; using System.Runtime.InteropServices;
public static class Relay {
  public static volatile bool Black, Refuse;
  static TcpListener listener;
  public static int Start(string host, int port) {
    listener = new TcpListener(IPAddress.Loopback, 0); listener.Start();
    new Thread(() => { while (true) { TcpClient c; try { c = listener.AcceptTcpClient(); } catch { return; } new Thread(() => Handle(c, host, port)) { IsBackground = true }.Start(); } }) { IsBackground = true }.Start();
    return ((IPEndPoint)listener.LocalEndpoint).Port;
  }
  static void Handle(TcpClient c, string host, int port) {
    try {
      if (Refuse) { c.Client.LingerState = new LingerOption(true, 0); c.Close(); return; } // reset at once
      while (Black) Thread.Sleep(10); // a new connection hangs while silent
      var s = new TcpClient(); s.NoDelay = true;
      try { s.Connect(host, port); } catch { c.Close(); return; }
      c.NoDelay = true;
      Pump(c, s); Pump(s, c);
    } catch { }
  }
  static void Pump(TcpClient from, TcpClient to) {
    new Thread(() => {
      var buf = new byte[65536];
      try { var a = from.GetStream(); var b = to.GetStream(); while (true) { int n = a.Read(buf, 0, buf.Length); if (n <= 0) break; while (Black) Thread.Sleep(10); b.Write(buf, 0, n); } } catch { }
      try { to.Close(); } catch { } try { from.Close(); } catch { }
    }) { IsBackground = true }.Start();
  }
  public static void Stop() { try { listener.Stop(); } catch { } }
  [DllImport("ntdll.dll")] public static extern int NtSuspendProcess(IntPtr process);
  [DllImport("ntdll.dll")] public static extern int NtResumeProcess(IntPtr process);
}
"@
function Now-Ms { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
$h = Get-SshHost
$server = ($h -split '@')[-1]
Send-RemoteScripts
$port = [Relay]::Start($server, 22)
$tr = Join-Path ([IO.Path]::GetTempPath()) 'svanterm-drop-traces'; New-Item -ItemType Directory -Force $tr | Out-Null
try {
    foreach ($d in $Seconds) {
        Stop-RemoteTmux
        $before = @(Get-ChildItem $tr).Name
        $env:SVTRACE = $tr
        $env:SVCONNECT = if ($Mode -eq 'dns') { 'svanterm-test.invalid:22' } else { "127.0.0.1:$port" }
        $p = Start-TestWindow $Exe 'ticks.sh' -Control:$Control "SVTEST-drop-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
        Remove-Item Env:SVTRACE, Env:SVCONNECT
        $tLose = 0; $tThaw = 0; $tClear = 0; $threads = @()
        try {
            Start-Sleep 6
            $p.Refresh(); $threads += $p.Threads.Count
            $tLose = Now-Ms
            switch ($Mode) {
                'hang' { [Relay]::Black = $true; Start-Sleep $d }
                'offline' { [Relay]::Black = $true; [Relay]::Refuse = $true; Start-Sleep $d }
                'sleep' {
                    [Relay]::Black = $true; [void][Relay]::NtSuspendProcess($p.Handle)
                    Start-Sleep $d
                    [void][Relay]::NtResumeProcess($p.Handle); $tThaw = Now-Ms
                    Start-Sleep 5
                }
                'dns' { Start-Sleep $d }
            }
            $p.Refresh(); $threads += $p.Threads.Count
            $tClear = Now-Ms; [Relay]::Black = $false; [Relay]::Refuse = $false
            if ($Mode -ne 'dns') { Start-Sleep 15 }
        } finally {
            [Relay]::Black = $false; [Relay]::Refuse = $false
            if ($Mode -eq 'sleep' -and -not $tThaw) { [void][Relay]::NtResumeProcess($p.Handle) }
            Stop-TestWindow $p; Stop-RemoteTmux
        }
        Start-Sleep 1
        $f = Get-ChildItem $tr | Where-Object { $before -notcontains $_.Name } | Select-Object -First 1
        if (-not $f) { "$Mode ${d}s: no trace"; continue }
        $marks = Get-Content $f.FullName | Where-Object { $_ -match '^# mark ' } | ForEach-Object { $x = $_ -split ' ', 4; [pscustomobject]@{ t = [int64]$x[2]; what = $x[3] } }
        $msgs = @($marks | Where-Object { $_.what -ne 'tick' -and $_.t -ge $tLose - 1000 })
        $when = if ($Mode -eq 'sleep') { ", thawed at +$($tThaw - $tLose) ms" } else { '' }
        "== $Mode ${d}s (link lost at 0$when, back at +$($tClear - $tLose) ms)"
        if ($Mode -eq 'dns') {
            $all = @($marks | Where-Object { $_.what -ne 'tick' })
            $gaps = for ($i = 1; $i -lt $all.Count; $i++) { $all[$i].t - $all[$i - 1].t }
            "  $($all.Count) messages; gaps between them: $(($gaps | Select-Object -First 12) -join ', ') ms"
            if ($all) { "  first: $($all[0].what)" }
            "  threads: $($threads -join ' -> ')"
            continue
        }
        $lastTick = ($marks | Where-Object { $_.what -eq 'tick' -and $_.t -le $tLose } | Select-Object -Last 1).t
        $firstBack = ($marks | Where-Object { $_.what -eq 'tick' -and $_.t -gt $tClear } | Select-Object -First 1).t
        "  last output before: $($lastTick - $tLose) ms"
        if ($msgs.Count -le 8) { $msgs | ForEach-Object { "  +$($_.t - $tLose) ms  $($_.what)" } }
        else { $msgs | Select-Object -First 3 | ForEach-Object { "  +$($_.t - $tLose) ms  $($_.what)" }; "  ... $($msgs.Count) messages in all, the last at +$($msgs[-1].t - $tLose) ms" }
        if ($firstBack) { "  output back at +$($firstBack - $tLose) ms ($($firstBack - $tClear) ms after the link came back)" } else { '  output never came back' }
        "  threads: $($threads -join ' -> ')"
    }
} finally { [Relay]::Stop() }
