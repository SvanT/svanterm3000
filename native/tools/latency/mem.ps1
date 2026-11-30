# Memory of builds per scenario, each in a fresh maximized window: idle, after
# ~5 s of dense full-screen redraws, and during a pane flood. Doesn't type
# anything, so the machine can be in use.
#   .\mem.ps1 -Exe ..\..\bin\release\svanterm3000.exe
param([Parameter(Mandatory)][string[]]$Exe)
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Runtime.InteropServices;
public static class SvGui { [DllImport("user32.dll")] public static extern uint GetGuiResources(IntPtr p, uint flags); }
"@
Send-RemoteScripts
foreach ($s in @(@{ name = 'idle'; script = 'lat.sh'; wait = 7 }, @{ name = 'after dense redraws'; script = 'dense.sh'; wait = 16 }, @{ name = 'during pane flood'; script = 'flood.sh'; wait = 12 })) {
    "== $($s.name)"
    foreach ($e in $Exe) {
        Stop-RemoteTmux
        $p = Start-TestWindow $e $s.script "SVTEST-mem-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
        try {
            Start-Sleep $s.wait
            $p.Refresh()
            '  {0,-40} {1,6:F1} MB working set, {2,6:F1} MB private, {3,2} threads, {4,3} handles, {5,3} GDI objects' -f (Split-Path (Split-Path $e) -Leaf), ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB), $p.Threads.Count, $p.HandleCount, [SvGui]::GetGuiResources($p.Handle, 0)
        } finally {
            Stop-TestWindow $p
            Stop-RemoteTmux
        }
    }
}
