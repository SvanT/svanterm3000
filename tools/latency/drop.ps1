# Network-drop test: a bench build connects through a local relay
# (SVCONNECT) that can silently stop passing data both ways (sockets stay
# open, like a dead Wi-Fi link); new connections through it hang too.
# The window runs a throwaway tmux pane printing ',' every 250 ms. From the
# trace's wall-clock marks: when output stopped, when the app said the
# connection was lost, when output came back. Needs a bench build; doesn't
# type, so the machine can be in use.
#   .\drop.ps1 -Exe ..\..\target\release\svanterm3000.exe -Drops 3, 10, 30
param([Parameter(Mandatory)][string]$Exe, [int[]]$Drops = @(3, 10, 30))
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Net; using System.Net.Sockets; using System.Threading;
public static class Relay {
  public static volatile bool Black;
  static TcpListener listener;
  public static int Start(string host, int port) {
    listener = new TcpListener(IPAddress.Loopback, 0); listener.Start();
    new Thread(() => { while (true) { TcpClient c; try { c = listener.AcceptTcpClient(); } catch { return; } new Thread(() => Handle(c, host, port)) { IsBackground = true }.Start(); } }) { IsBackground = true }.Start();
    return ((IPEndPoint)listener.LocalEndpoint).Port;
  }
  static void Handle(TcpClient c, string host, int port) {
    try {
      while (Black) Thread.Sleep(10); // a new connection hangs while dropped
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
}
"@
function Now-Ms { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
$h = Get-SshHost
$server = ($h -split '@')[-1]
Send-RemoteScripts
$port = [Relay]::Start($server, 22)
$tr = Join-Path ([IO.Path]::GetTempPath()) 'svanterm-drop-traces'; New-Item -ItemType Directory -Force $tr | Out-Null
try {
    foreach ($d in $Drops) {
        Stop-RemoteTmux
        $before = @(Get-ChildItem $tr).Name
        $env:SVTRACE = $tr; $env:SVCONNECT = "127.0.0.1:$port"
        $p = Start-TestWindow $Exe 'ticks.sh' "SVTEST-drop-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
        Remove-Item Env:SVTRACE, Env:SVCONNECT
        try {
            Start-Sleep 6
            $tBlack = Now-Ms; [Relay]::Black = $true
            Start-Sleep $d
            $tClear = Now-Ms; [Relay]::Black = $false
            Start-Sleep 15
        } finally { [Relay]::Black = $false; Stop-TestWindow $p; Stop-RemoteTmux }
        Start-Sleep 1
        $f = Get-ChildItem $tr | Where-Object { $before -notcontains $_.Name } | Select-Object -First 1
        if (-not $f) { "drop ${d}s: no trace"; continue }
        $marks = Get-Content $f.FullName | Where-Object { $_ -match '^# mark ' } | ForEach-Object { $x = $_ -split ' ', 4; [pscustomobject]@{ t = [int64]$x[2]; what = $x[3] } }
        $lastTick = ($marks | Where-Object { $_.what -eq 'tick' -and $_.t -le $tBlack } | Select-Object -Last 1).t
        $firstBack = ($marks | Where-Object { $_.what -eq 'tick' -and $_.t -gt $tClear } | Select-Object -First 1).t
        "== drop ${d}s (relay blocked at 0, cleared at +$($tClear - $tBlack) ms)"
        "  last output before: $($lastTick - $tBlack) ms"
        $marks | Where-Object { $_.what -ne 'tick' -and $_.t -ge $tBlack - 1000 } | ForEach-Object { "  +$($_.t - $tBlack) ms  $($_.what)" }
        if ($firstBack) { "  output back at +$($firstBack - $tBlack) ms ($($firstBack - $tClear) ms after the link came back)" } else { '  output never came back' }
        $ticksDuring = @($marks | Where-Object { $_.what -eq 'tick' -and $_.t -gt $tBlack -and $_.t -le $tClear }).Count
        "  ticks while blocked: $ticksDuring"
    }
} finally { [Relay]::Stop() }
