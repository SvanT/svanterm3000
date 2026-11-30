# Echo latency through tmux attached normally (a pty, as the app does today)
# vs in control mode (tmux -C: each pane's output arrives separately), with
# or without a base64 flood in the pane below. No window, no typing: the
# probe talks to tmux over OpenSSH's pipes, types ',' into the echo pane and
# times the echo's arrival (base64 never contains ','), then erases the line
# (Ctrl-U) for the next sample.
#   .\ccprobe.ps1 -Mode normal, control -Flood -Samples 40
param(
    [ValidateSet('normal', 'control', 'control-pause')][string[]]$Mode = @('normal', 'control'),
    [switch]$Flood,
    [int]$Samples = 40,
    [int]$Rounds = 1
)
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Diagnostics; using System.IO; using System.Threading; using System.Text;
public static class CcProbe {
  static long sentAt = -1; static double got = -1; static readonly object gate = new object();
  static Stopwatch clock = Stopwatch.StartNew();
  public static long Bytes;
  // control: watch "%output %0 ..." / "%extended-output %0 ..." lines; normal: any ','.
  public static void Reader(Stream s, bool control) {
    var buf = new byte[1 << 16]; var line = new StringBuilder();
    try {
      while (true) {
        int n = s.Read(buf, 0, buf.Length); if (n <= 0) return; Bytes += n;
        for (int i = 0; i < n; i++) {
          byte b = buf[i];
          if (!control) { if (b == (byte)',') Hit(); continue; }
          if (b == (byte)'\n') { var l = line.ToString(); line.Clear();
            if ((l.StartsWith("%output %0 ") || l.StartsWith("%extended-output %0 ")) && l.Contains(",")) Hit();
            else if (l.StartsWith("%pause")) Console.Error.WriteLine(l);
          } else if (line.Length < 200) line.Append((char)b);
        }
      }
    } catch { }
  }
  public static void StartReader(Stream s, bool control) { new Thread(() => Reader(s, control)) { IsBackground = true }.Start(); }
  static void Hit() { lock (gate) { if (sentAt >= 0 && got < 0) { got = (clock.ElapsedTicks - sentAt) * 1000.0 / Stopwatch.Frequency; Monitor.PulseAll(gate); } } }
  public static double Probe(Stream input, byte[] key, byte[] erase, int timeoutMs) {
    lock (gate) { got = -1; sentAt = clock.ElapsedTicks; }
    input.Write(key, 0, key.Length); input.Flush();
    double r;
    lock (gate) { var until = DateTime.UtcNow.AddMilliseconds(timeoutMs); while (got < 0 && DateTime.UtcNow < until) Monitor.Wait(gate, 20); r = got; sentAt = -1; }
    input.Write(erase, 0, erase.Length); input.Flush();
    return r;
  }
}
"@
$h = Get-SshHost
Send-RemoteScripts
$ssh = 'C:\Windows\System32\OpenSSH\ssh.exe'
function Get-Pct($v, $q) { $s = @($v | Sort-Object); $s[[math]::Min($s.Count - 1, [int][math]::Floor($q * $s.Count))] }
for ($r = 1; $r -le $Rounds; $r++) {
    foreach ($m in $Mode) {
        $name = "svbench-cc-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
        $p = $null
        try {
            ssh -o BatchMode=yes $h "sh /tmp/svanterm-bench/cc-setup.sh $name $(if ($Flood) { 'flood' })"
            $control = $m -ne 'normal'
            $psi = [Diagnostics.ProcessStartInfo]::new($ssh)
            # Both over a plain pipe (-T): Windows' ssh -tt adds ~15 ms to
            # input. Normal mode gets its terminal from script(1) on the server.
            $remote = if ($control) { "exec tmux -L $name -C attach -t cc" } else { "exec script -qfec 'stty cols 295 rows 76; TERM=xterm-256color exec tmux -L $name attach -t cc' /dev/null" }
            foreach ($a in @('-o', 'BatchMode=yes', '-T', $h, $remote)) { $psi.ArgumentList.Add($a) }
            $psi.RedirectStandardInput = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true; $psi.UseShellExecute = $false
            $p = [Diagnostics.Process]::Start($psi)
            $in = $p.StandardInput.BaseStream
            [CcProbe]::StartReader($p.StandardOutput.BaseStream, $control)
            $enc = [Text.Encoding]::ASCII
            if ($control) {
                $setup = "refresh-client -C 295x76`n"
                if ($m -eq 'control-pause') { $setup += "refresh-client -f pause-after=1`n" }
                $b = $enc.GetBytes($setup); $in.Write($b, 0, $b.Length); $in.Flush()
                $key = $enc.GetBytes("send-keys -t %0 ,`n"); $erase = $enc.GetBytes("send-keys -t %0 C-u`n")
            } else { $key = [byte[]](0x2C); $erase = [byte[]](0x15) }
            Start-Sleep 3
            [CcProbe]::Bytes = 0; $sw = [Diagnostics.Stopwatch]::StartNew()
            $lat = @(); $lost = 0
            for ($i = 0; $i -lt $Samples; $i++) {
                $v = [CcProbe]::Probe($in, $key, $erase, 2000)
                if ($v -lt 0) { $lost++ } else { $lat += $v }
                Start-Sleep -Milliseconds (150 + (Get-Random -Maximum 100))
            }
            $mbs = [CcProbe]::Bytes / $sw.Elapsed.TotalSeconds / 1MB
            # Bytes tmux threw away because this client fell behind (normal
            # mode's stalls).
            $discarded = (ssh -o BatchMode=yes $h "tmux -L $name list-clients -F '#{client_discarded}'" | Select-Object -First 1)
            try { $p.Kill(); [void]$p.WaitForExit(3000) } catch { }
            $label = "$m$(if ($Flood) { ', flood below' } else { ', idle' })"
            if ($lat.Count) {
                '{0,-28} n={1} p50={2:F1} p90={3:F1} max={4:F1} mean={5:F1} ms, lost {6}, {7:F1} MB/s, {8} bytes discarded' -f $label, $lat.Count, (Get-Pct $lat 0.5), (Get-Pct $lat 0.9), ($lat | Measure-Object -Maximum).Maximum, ($lat | Measure-Object -Average).Average, $lost, $mbs, $discarded
            } else { "${label}: no echoes ($lost lost)" }
        } catch {
            "${m}: failed: $($_.Exception.Message)"
        } finally {
            if ($p -and -not $p.HasExited) { try { $p.Kill() } catch { } }
            ssh -o BatchMode=yes $h "tmux -L $name kill-server 2>/dev/null; rm -f /tmp/tmux-`$(id -u)/$name; true"
        }
    }
}
