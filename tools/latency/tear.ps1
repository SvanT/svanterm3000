# Does a frame reach the screen in one piece? The window's whole background
# switches between #1a1a1a and #000000 four times a second (remote/tear.sh);
# a capture of the composited screen (each one waits for a compositor frame)
# samples a column of the window, and any capture showing both colors at
# once is a torn frame. Keep the test window in front; nothing is typed.
#   .\tear.ps1 -Exe ..\..\bin\release\svanterm3000.exe -Seconds 15
param([Parameter(Mandatory)][string[]]$Exe, [int]$Seconds = 15, [int]$Rounds = 1)
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Diagnostics; using System.Runtime.InteropServices; using System.Text;
public static class Tear {
  [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
  [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr h);
  [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr h, IntPtr dc);
  [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleDC(IntPtr dc);
  [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleBitmap(IntPtr dc, int w, int h);
  [DllImport("gdi32.dll")] static extern IntPtr SelectObject(IntPtr dc, IntPtr o);
  [DllImport("gdi32.dll")] static extern bool BitBlt(IntPtr d, int x, int y, int w, int h, IntPtr s, int sx, int sy, uint rop);
  [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr o);
  [DllImport("gdi32.dll")] static extern bool DeleteDC(IntPtr dc);
  [DllImport("gdi32.dll")] static extern int GetDIBits(IntPtr dc, IntPtr bmp, uint start, uint lines, int[] bits, byte[] bmi, uint usage);
  [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr v);

  // Returns: captures, captures with both colors (torn), captures with
  // neither (window covered), switches seen.
  public static string Run(string title, int seconds) {
    SetProcessDpiAwarenessContext(new IntPtr(-4));
    IntPtr hwnd = FindWindowW("svanterm", title);
    if (hwnd == IntPtr.Zero) return "window not found";
    RECT rc; GetClientRect(hwnd, out rc); var p = new POINT(); ClientToScreen(hwnd, ref p);
    int w = 8, h = rc.B - rc.T, x = p.X + (rc.R - rc.L) / 2, y = p.Y;
    IntPtr screen = GetDC(IntPtr.Zero), mem = CreateCompatibleDC(screen), bmp = CreateCompatibleBitmap(screen, w, h);
    SelectObject(mem, bmp);
    var bmi = new byte[40]; BitConverter.GetBytes(40).CopyTo(bmi, 0); BitConverter.GetBytes(w).CopyTo(bmi, 4); BitConverter.GetBytes(-h).CopyTo(bmi, 8);
    BitConverter.GetBytes((short)1).CopyTo(bmi, 12); BitConverter.GetBytes((short)32).CopyTo(bmi, 14);
    var px = new int[w * h];
    int captures = 0, torn = 0, covered = 0, switches = 0, last = -1;
    var sb = new StringBuilder();
    var sw = Stopwatch.StartNew();
    while (sw.Elapsed.TotalSeconds < seconds) {
      BitBlt(mem, 0, 0, w, h, screen, x, y, 0x00CC0020 | 0x40000000);
      GetDIBits(mem, bmp, 0, (uint)h, px, bmi, 0);
      captures++;
      int a = 0, b = 0, firstA = -1, firstB = -1;
      for (int row = 0; row < h; row += 2) {
        int c = px[row * w + 4] & 0xFFFFFF;
        if (c == 0x000000) { a++; if (firstA < 0) firstA = row; }
        else if (c == 0x1A1A1A) { b++; if (firstB < 0) firstB = row; }
      }
      int rows = h / 2;
      if (a + b < rows / 2) { covered++; continue; }
      int now = a > b ? 0 : 1;
      if (a > rows / 50 && b > rows / 50) {
        torn++;
        if (torn <= 8) {
          // Where the two colors are: runs down the column.
          var runs = new StringBuilder(); int cur = -1, start = 0;
          for (int row = 0; row < h; row += 2) {
            int c = px[row * w + 4] & 0xFFFFFF; int k = c == 0 ? 0 : c == 0x1A1A1A ? 1 : 2;
            if (k != cur) { if (cur >= 0) runs.Append(cur == 0 ? "black " : cur == 1 ? "grey " : "other ").Append(start).Append('-').Append(row - 1).Append("  "); cur = k; start = row; }
          }
          runs.Append(cur == 0 ? "black " : cur == 1 ? "grey " : "other ").Append(start).Append('-').Append(h - 1);
          sb.AppendLine("    torn at " + sw.ElapsedMilliseconds + " ms: " + runs);
        }
      }
      if (last >= 0 && now != last) switches++;
      last = now;
    }
    DeleteObject(bmp); DeleteDC(mem); ReleaseDC(IntPtr.Zero, screen);
    return string.Format("{0} captures ({1:F2} ms each), {2} switches seen, {3} torn captures, {4} covered\n{5}", captures, seconds * 1000.0 / captures, switches, torn, covered, sb);
  }
}
"@
Send-RemoteScripts
for ($r = 1; $r -le $Rounds; $r++) {
    foreach ($e in $Exe) {
        $title = "SVTEST-tear-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
        $p = Start-TestWindow $e 'tear.sh' $title
        try {
            Start-Sleep 5
            "== $(Split-Path (Split-Path $e) -Leaf) round $r"
            [Tear]::Run($title, $Seconds)
        } finally { Stop-TestWindow $p }
    }
}
