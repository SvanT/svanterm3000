# Committed memory of a process by region type (image, mapped, private), how
# much of each is resident (QueryWorkingSetEx), and the largest regions with
# the file behind them.
#   .\regions.ps1 -ProcessId (Get-Process svanterm3000 | Select-Object -First 1).Id
param([Parameter(Mandatory)][int]$ProcessId)
Add-Type @"
using System; using System.Collections.Generic; using System.Runtime.InteropServices; using System.Text;
public static class Regions {
  [StructLayout(LayoutKind.Sequential)] public struct MBI { public IntPtr Base, AllocBase; public uint AllocProtect; public ushort PartitionId; public IntPtr Size; public uint State, Protect, Type; }
  [StructLayout(LayoutKind.Sequential)] public struct WSEX { public IntPtr Va; public IntPtr Attr; }
  [DllImport("kernel32.dll")] static extern IntPtr OpenProcess(uint a, bool i, int pid);
  [DllImport("kernel32.dll")] static extern IntPtr VirtualQueryEx(IntPtr h, IntPtr a, out MBI m, IntPtr len);
  [DllImport("psapi.dll")] static extern bool QueryWorkingSetEx(IntPtr h, [In, Out] WSEX[] pv, int cb);
  [DllImport("psapi.dll", CharSet = CharSet.Unicode)] static extern uint GetMappedFileNameW(IntPtr h, IntPtr a, StringBuilder s, uint n);
  public static string Run(int pid) {
    IntPtr h = OpenProcess(0x0410 | 0x0008, false, pid); // QUERY_INFORMATION | VM_READ | VM_OPERATION
    var sums = new Dictionary<string, long[]>();
    var big = new List<Tuple<long, long, string>>();
    long addr = 0; MBI m;
    while (VirtualQueryEx(h, new IntPtr(addr), out m, new IntPtr(Marshal.SizeOf(typeof(MBI)))) != IntPtr.Zero) {
      long size = m.Size.ToInt64();
      if (m.State == 0x1000) { // MEM_COMMIT
        string type = m.Type == 0x1000000 ? "image" : m.Type == 0x40000 ? "mapped" : "private";
        int pages = (int)(size / 4096);
        var ws = new WSEX[pages];
        for (int i = 0; i < pages; i++) ws[i].Va = new IntPtr(m.Base.ToInt64() + (long)i * 4096);
        long resident = 0;
        if (QueryWorkingSetEx(h, ws, pages * Marshal.SizeOf(typeof(WSEX))))
          foreach (var w in ws) if ((w.Attr.ToInt64() & 1) != 0) resident += 4096;
        if (!sums.ContainsKey(type)) sums[type] = new long[2];
        sums[type][0] += size; sums[type][1] += resident;
        var name = new StringBuilder(512);
        GetMappedFileNameW(h, m.Base, name, 512);
        string n = name.ToString(); int slash = n.LastIndexOf('\\'); if (slash >= 0) n = n.Substring(slash + 1);
        big.Add(Tuple.Create(size, resident, type + " " + (n.Length > 0 ? n : "(anonymous)")));
      }
      addr = m.Base.ToInt64() + size;
    }
    var sb = new StringBuilder();
    foreach (var kv in sums) sb.AppendFormat("{0,-8} committed {1,6:F1} MB, resident {2,6:F1} MB\n", kv.Key, kv.Value[0] / 1048576.0, kv.Value[1] / 1048576.0);
    // Group by name for the largest contributors.
    var byName = new Dictionary<string, long[]>();
    foreach (var b in big) { if (!byName.ContainsKey(b.Item3)) byName[b.Item3] = new long[2]; byName[b.Item3][0] += b.Item1; byName[b.Item3][1] += b.Item2; }
    var list = new List<KeyValuePair<string, long[]>>(byName); list.Sort((a, b) => b.Value[1].CompareTo(a.Value[1]));
    sb.Append("largest resident:\n");
    for (int i = 0; i < Math.Min(18, list.Count); i++) sb.AppendFormat("  {0,6:F1} MB resident ({1,6:F1} committed)  {2}\n", list[i].Value[1] / 1048576.0, list[i].Value[0] / 1048576.0, list[i].Key);
    return sb.ToString();
  }
}
"@
[Regions]::Run($ProcessId)
