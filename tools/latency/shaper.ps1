# A local relay that makes the link to the server look slower: it adds
# round-trip time (half each way) and caps the rate both ways, like a
# bottleneck link with a deep buffer (nothing is dropped). A bench build
# connects through it with SVCONNECT=127.0.0.1:<port> (the real host key is
# still checked). Dot-source it, then:
#   $port = [Shaper]::Start('dev.svant.se', 22, 40, 12)   # +40 ms, 12 MB/s
#   ...
#   [Shaper]::Stop()
Add-Type @"
using System; using System.Net; using System.Net.Sockets; using System.Threading;
using System.Collections.Concurrent; using System.Diagnostics; using System.Runtime.InteropServices;
public static class Shaper {
  static TcpListener listener;
  static double oneWayMs, bytesPerMs;
  [DllImport("winmm.dll")] static extern uint timeBeginPeriod(uint ms);
  [DllImport("winmm.dll")] static extern uint timeEndPeriod(uint ms);
  // rttMs: added round trip (0: none); rateMBps: each way's cap (0: none).
  public static int Start(string host, int port, double rttMs, double rateMBps) {
    oneWayMs = rttMs / 2; bytesPerMs = rateMBps * 1e6 / 1000;
    timeBeginPeriod(1); // Sleep(1) is ~1 ms instead of ~15
    listener = new TcpListener(IPAddress.Loopback, 0); listener.Start();
    new Thread(() => { while (true) { TcpClient c; try { c = listener.AcceptTcpClient(); } catch { return; } new Thread(() => Handle(c, host, port)) { IsBackground = true }.Start(); } }) { IsBackground = true }.Start();
    return ((IPEndPoint)listener.LocalEndpoint).Port;
  }
  static double Ms() { return Stopwatch.GetTimestamp() * 1000.0 / Stopwatch.Frequency; }
  static void Handle(TcpClient c, string host, int port) {
    try {
      var s = new TcpClient(); s.NoDelay = true; s.ReceiveBufferSize = 4 << 20;
      try { s.Connect(host, port); } catch { c.Close(); return; }
      c.NoDelay = true;
      Pump(c, s); Pump(s, c);
    } catch { }
  }
  // Read as fast as it comes; each chunk leaves the bottleneck after the
  // ones before it (size / rate each) and arrives a one-way delay later.
  static void Pump(TcpClient from, TcpClient to) {
    var q = new BlockingCollection<Tuple<byte[], double>>();
    new Thread(() => {
      var buf = new byte[65536]; double lastDepart = 0;
      try {
        var a = from.GetStream();
        while (true) {
          int n = a.Read(buf, 0, buf.Length); if (n <= 0) break;
          var chunk = new byte[n]; Buffer.BlockCopy(buf, 0, chunk, 0, n);
          double now = Ms();
          double depart = bytesPerMs > 0 ? Math.Max(now, lastDepart) + n / bytesPerMs : now;
          lastDepart = depart;
          q.Add(Tuple.Create(chunk, depart + oneWayMs));
        }
      } catch { }
      q.CompleteAdding();
    }) { IsBackground = true }.Start();
    new Thread(() => {
      try {
        var b = to.GetStream();
        foreach (var item in q.GetConsumingEnumerable()) {
          double wait;
          while ((wait = item.Item2 - Ms()) > 0) { if (wait > 1.5) Thread.Sleep(1); else Thread.SpinWait(200); }
          b.Write(item.Item1, 0, item.Item1.Length);
        }
      } catch { }
      try { to.Close(); } catch { } try { from.Close(); } catch { }
    }) { IsBackground = true }.Start();
  }
  public static void Stop() { try { listener.Stop(); } catch { } timeEndPeriod(1); }
}
"@
