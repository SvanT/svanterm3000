// Keypress-to-screen latency probe (Typometer-style). Sends a real keystroke
// (',', which a base64 flood never contains) with SendInput and polls a
// screen region with GDI until the echoed character changes its pixels.
// Measures OS input -> app -> network echo -> render -> DWM composition;
// excludes the monitor's own scan-out and response. Each capture waits for a
// compositor frame (4.17 ms at 240 Hz), so results are frame-quantized.
// The window must stay in front: the probe stops when it loses focus.
// With post, it posts the characters (WM_CHAR) to the window instead: no
// focus needed (only an unobscured window), but it skips the OS input path.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public struct Rectangle { public int X, Y, Width, Height; public Rectangle(int x, int y, int w, int h) { X = x; Y = y; Width = w; Height = h; } }

public static class LatencyProbe
{
    [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr h);
    [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr h, IntPtr dc);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleDC(IntPtr dc);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleBitmap(IntPtr dc, int w, int h);
    [DllImport("gdi32.dll")] static extern IntPtr SelectObject(IntPtr dc, IntPtr o);
    [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr o);
    [DllImport("gdi32.dll")] static extern bool DeleteDC(IntPtr dc);
    [DllImport("gdi32.dll")] static extern bool BitBlt(IntPtr dst, int x, int y, int w, int h, IntPtr src, int sx, int sy, uint rop);
    [DllImport("gdi32.dll")] static extern int GetDIBits(IntPtr dc, IntPtr bmp, uint start, uint lines, byte[] bits, ref BITMAPINFOHEADER bi, uint usage);
    [StructLayout(LayoutKind.Sequential)] struct BITMAPINFOHEADER { public uint size; public int width, height; public ushort planes, bitCount; public uint compression, sizeImage; public int xppm, yppm; public uint clrUsed, clrImportant; }
    [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr v);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc cb, IntPtr l);
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int hh, uint flags);
    [DllImport("user32.dll")] static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr h, ref POINT p);
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] static extern uint SendInput(uint n, INPUT[] inputs, int size);
    [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }
    [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT { public ushort vk, scan; public uint flags, time; public IntPtr extra; }
    [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT { public int dx, dy; public uint data, flags, time; public IntPtr extra; }
    [StructLayout(LayoutKind.Explicit)] struct INPUT { [FieldOffset(0)] public uint type; [FieldOffset(8)] public KEYBDINPUT ki; [FieldOffset(8)] public MOUSEINPUT mi; }

    public static string Log = "";
    static bool posting, translating;
    static IntPtr target;
    static void Say(string s) { Log += s + "\n"; }

    static IntPtr Find(string title)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            if (!IsWindowVisible(h)) return true;
            var sb = new StringBuilder(512); GetWindowText(h, sb, 512);
            if (sb.ToString().Contains(title)) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    static bool Focus(IntPtr h)
    {
        if (GetForegroundWindow() == h) return true;
        // Only un-minimize: SW_RESTORE on a maximized window shrinks it, and
        // the re-layout that follows spoiled the calibration below.
        if (IsIconic(h)) ShowWindow(h, 9); // SW_RESTORE
        keybd_event(0x12, 0, 0, UIntPtr.Zero); keybd_event(0x12, 0, 2, UIntPtr.Zero); // tap Alt to lift the foreground lock
        BringWindowToTop(h); SetForegroundWindow(h);
        Thread.Sleep(300);
        return GetForegroundWindow() == h;
    }

    static void Key(ushort vk)
    {
        if (posting)
        {
            if (translating)
            {
                // Bench UI thread runs TranslateMessage with its own key state.
                PostMessage(target, 0x8008, new IntPtr(vk), IntPtr.Zero);
                return;
            }
            // As WM_CHAR: ',' and Backspace as DEL (what the app sends for
            // it). Not a posted WM_KEYDOWN: the app would read the real
            // keyboard's modifiers with it (Ctrl held elsewhere made it
            // C-BSpace, which left the ',' and spoiled every later sample).
            PostMessage(target, 0x102, new IntPtr(vk == 0xBC ? ',' : 0x7f), IntPtr.Zero);
            return;
        }
        var inputs = new INPUT[2];
        inputs[0].type = 1; inputs[0].ki.vk = vk;
        inputs[1].type = 1; inputs[1].ki.vk = vk; inputs[1].ki.flags = 2; // KEYUP
        SendInput(2, inputs, Marshal.SizeOf(typeof(INPUT)));
    }

    static byte[] Grab(Rectangle r)
    {
        IntPtr screen = GetDC(IntPtr.Zero), mem = CreateCompatibleDC(screen), bmp = CreateCompatibleBitmap(screen, r.Width, r.Height);
        IntPtr old = SelectObject(mem, bmp);
        BitBlt(mem, 0, 0, r.Width, r.Height, screen, r.X, r.Y, 0x00CC0020); // SRCCOPY
        SelectObject(mem, old);
        var bi = new BITMAPINFOHEADER { size = 40, width = r.Width, height = -r.Height, planes = 1, bitCount = 32 };
        var bytes = new byte[r.Width * r.Height * 4];
        GetDIBits(mem, bmp, 0, (uint)r.Height, bytes, ref bi, 0);
        DeleteObject(bmp); DeleteDC(mem); ReleaseDC(IntPtr.Zero, screen);
        return bytes;
    }

    static bool Same(byte[] a, byte[] b)
    {
        if (a.Length != b.Length) return false;
        for (int i = 0; i < a.Length; i++) if (a[i] != b[i]) return false;
        return true;
    }

    // Equal apart from pixels marked as noise.
    static bool Same(byte[] a, byte[] b, bool[] noise)
    {
        if (a.Length != b.Length) return false;
        for (int p = 0; p < noise.Length; p++)
            if (!noise[p] && (a[p * 4] != b[p * 4] || a[p * 4 + 1] != b[p * 4 + 1] || a[p * 4 + 2] != b[p * 4 + 2])) return false;
        return true;
    }


    // Returns latencies in ms. title: window title substring.
    public static double[] Run(string title, int count, bool post = false, bool translate = false)
    {
        SetProcessDpiAwarenessContext(new IntPtr(-4)); // per-monitor aware v2: real pixels
        Log = ""; // a previous run in the same session
        IntPtr h = Find(title);
        if (h == IntPtr.Zero) { Say("window not found: " + title); return new double[0]; }
        posting = post; translating = translate; target = h;
        if (!post && !Focus(h)) { Say("could not focus the window; aborting before typing anything"); return new double[0]; }

        RECT cr; GetClientRect(h, out cr);
        var origin = new POINT(); ClientToScreen(h, ref origin);
        // Calibrate: learn which pixels change on their own (a flooding
        // pane, a clock) by watching without typing, then type one char and
        // take the changed pixels that aren't noise as the echo region.
        // The editor probe types at the top left. Exclude Neovim's status
        // line and welcome text, which also change on the first edit.
        var band = new Rectangle(origin.X, origin.Y, Math.Min(cr.R, translate ? 120 : 900), Math.Min(cr.B, translate ? 64 : 300));
        Thread.Sleep(500); // let a just-focused window settle
        int stride = band.Width * 4, pixels = band.Width * band.Height;
        var noise = new bool[pixels];
        var before = Grab(band);
        for (int k = 0; k < 24; k++)
        {
            Thread.Sleep(50);
            var cur = Grab(band);
            for (int p = 0; p < pixels; p++)
                if (cur[p * 4] != before[p * 4] || cur[p * 4 + 1] != before[p * 4 + 1] || cur[p * 4 + 2] != before[p * 4 + 2]) noise[p] = true;
            before = cur;
        }
        // A flooding pane hasn't changed every pixel it will in that time:
        // grow the noise by a margin so the whole area counts.
        const int margin = 12;
        var grown = new bool[pixels];
        for (int y = 0; y < band.Height; y++)
            for (int x = 0; x < band.Width; x++)
                if (noise[y * band.Width + x])
                    for (int yy = Math.Max(0, y - margin); yy <= Math.Min(band.Height - 1, y + margin); yy++)
                        for (int xx = Math.Max(0, x - margin); xx <= Math.Min(band.Width - 1, x + margin); xx++)
                            grown[yy * band.Width + xx] = true;
        noise = grown;
        int noisy = 0; foreach (var b in noise) if (b) noisy++;
        if (!post && GetForegroundWindow() != h) { Say("focus lost; aborting"); return new double[0]; }
        Key(0xBC); // ','
        Thread.Sleep(700);
        var after = Grab(band);
        int minX = int.MaxValue, minY = int.MaxValue, maxX = -1, maxY = -1;
        for (int y = 0; y < band.Height; y++)
            for (int x = 0; x < band.Width; x++)
            {
                int i = y * stride + x * 4;
                if (noise[y * band.Width + x]) continue;
                if (before[i] != after[i] || before[i + 1] != after[i + 1] || before[i + 2] != after[i + 2])
                { minX = Math.Min(minX, x); maxX = Math.Max(maxX, x); minY = Math.Min(minY, y); maxY = Math.Max(maxY, y); }
            }
        if (post || GetForegroundWindow() == h) Key(0x08); // erase the calibration char
        Thread.Sleep(700);
        Say(string.Format("calibration: {0} noisy pixels ignored in the {1}x{2} band", noisy, band.Width, band.Height));
        if (maxX < 0) { Say("calibration: no echo seen in the top band"); return new double[0]; }
        var region = new Rectangle(band.X + minX, band.Y + minY, maxX - minX + 1, maxY - minY + 1);
        Say(string.Format("echo region {0}x{1} at ({2},{3})", region.Width, region.Height, region.X, region.Y));
        // One echoed character (and the cursor moving past it) is a few
        // cells; anything bigger means the screen changed for another reason.
        if (region.Width > 120 || region.Height > 80) { Say("calibration: changed area too big to be one echo; aborting"); return new double[0]; }
        // The region's own noisy pixels are ignored while sampling too.
        var regionNoise = new bool[region.Width * region.Height];
        for (int y = 0; y < region.Height; y++)
            for (int x = 0; x < region.Width; x++)
                regionNoise[y * region.Width + x] = noise[(minY + y) * band.Width + minX + x];

        var sw = new Stopwatch();
        var grabCost = Stopwatch.StartNew(); for (int i = 0; i < 20; i++) Grab(region); grabCost.Stop();
        Say(string.Format("one capture: {0:F2} ms", grabCost.Elapsed.TotalMilliseconds / 20));

        var results = new List<double>();
        var rnd = new Random(1);
        for (int n = 0; n < count; n++)
        {
            if (!post && GetForegroundWindow() != h) { Say("focus lost after " + n + " samples; stopping"); break; }
            var baseline = Grab(region);
            double sentAt = (DateTime.UtcNow - new DateTime(1970, 1, 1, 0, 0, 0, DateTimeKind.Utc)).TotalMilliseconds;
            sw.Restart();
            long keyQpc = Stopwatch.GetTimestamp();
            Key(0xBC);
            double t = -1;
            long seenQpc = 0;
            while (sw.Elapsed.TotalMilliseconds < 1000)
            {
                if (!Same(Grab(region), baseline, regionNoise)) { t = sw.Elapsed.TotalMilliseconds; seenQpc = Stopwatch.GetTimestamp(); break; }
            }
            if (t >= 0) Say(string.Format("QPC {0} {1} {2}", n, keyQpc, seenQpc));
            if (t < 0) { Say("sample " + n + ": no change within 1s"); }
            else { results.Add(t); Say(string.Format(System.Globalization.CultureInfo.InvariantCulture, "SAMPLE {0} {1:F3} {2:F3}", n, sentAt, t)); }
            if (!post && GetForegroundWindow() != h) { Say("focus lost; stopping"); break; }
            Key(0x08);
            var back = Stopwatch.StartNew();
            while (back.Elapsed.TotalMilliseconds < 1000 && !Same(Grab(region), baseline, regionNoise)) { }
            Thread.Sleep(120 + rnd.Next(80));
        }
        return results.ToArray();
    }
}
