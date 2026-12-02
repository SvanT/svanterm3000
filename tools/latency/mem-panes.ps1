# Memory by mode: normal (one terminal) and control (a terminal per pane,
# history loaded on demand), on DISPLAY1-sized windows. Scenarios: idle (one
# echo pane), a pane flood, and a session of 6 windows x 3 panes with
# 12,000 lines of history each (remote/many.sh), where control mode is also
# measured after loading the history of the visible panes, and after
# scrolling back in every window in turn (only the shown window keeps it)
# (the wheel, posted; windows switched from the server). Doesn't type or
# take focus.
#   $env:SVMONITOR='DISPLAY1'; .\mem-panes.ps1 -Exe ..\..\target\release\svanterm3000.exe
param(
    [Parameter(Mandatory)][string]$Exe,
    # Passes of scrolling back in every window (does memory keep growing?).
    [int]$Passes = 1,
    # Only the many-panes scenario.
    [switch]$PanesOnly
)
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Runtime.InteropServices;
public static class MemPanes {
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v);
  public struct RECT { public int L, T, R, B; } public struct POINT { public int X, Y; }
  public static void Aware() { SetProcessDpiAwarenessContext(new IntPtr(-4)); }
  // A wheel notch up at a client point (WM_MOUSEWHEEL takes screen coordinates).
  public static void WheelUp(IntPtr h, double fx, double fy) {
    RECT r; GetClientRect(h, out r);
    POINT p = new POINT { X = (int)(r.R * fx), Y = (int)(r.B * fy) }; ClientToScreen(h, ref p);
    PostMessageW(h, 0x20A, new IntPtr(120 << 16), new IntPtr((p.Y << 16) | (p.X & 0xffff)));
  }
}
"@
[MemPanes]::Aware()
$sshHost = Get-SshHost
function Kill-Many { ssh -o BatchMode=yes $sshHost 'tmux -L svbench-many kill-server 2>/dev/null; true' }
function Show([string]$what, $p) {
    Start-Sleep 1
    $p.Refresh()
    '  {0,-44} {1,6:F1} MB private, {2,6:F1} MB working set' -f $what, ($p.PrivateMemorySize64 / 1MB), ($p.WorkingSet64 / 1MB)
}
Send-RemoteScripts
$scenarios = @(@{ name = 'idle (one echo pane)'; script = 'lat.sh'; wait = 7 }, @{ name = 'during a pane flood'; script = 'flood.sh'; wait = 12 }, @{ name = '6 windows x 3 panes, 12,000 lines each'; script = 'many.sh'; wait = 10 })
if ($PanesOnly) { $scenarios = @($scenarios[-1]) }
foreach ($s in $scenarios) {
    "== $($s.name)"
    foreach ($control in $false, $true) {
        Stop-RemoteTmux; Kill-Many
        $title = "SVTEST-mem-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
        $p = Start-TestWindow $Exe $s.script $title -Control:$control
        try {
            Start-Sleep $s.wait
            $mode = if ($control) { 'control' } else { 'normal' }
            Show $mode $p
            if ($control -and $s.script -eq 'many.sh') {
                $h = [MemPanes]::FindWindowW('svanterm', $title)
                # Even-horizontal: the panes' middles at 1/6, 3/6 and 5/6.
                $load = { foreach ($fx in (1 / 6), 0.5, (5 / 6)) { [MemPanes]::WheelUp($h, $fx, 0.5) }; Start-Sleep 2 }
                & $load
                Show 'control, history loaded in the 3 visible' $p
                foreach ($pass in 1..$Passes) {
                    foreach ($w in @(1..5) + @(0)) {
                        ssh -o BatchMode=yes $sshHost "tmux -L svbench-many select-window -t many:$w"
                        Start-Sleep 1
                        & $load
                    }
                    Show "control, scrolled back in all 6 windows in turn ($pass)" $p
                }
            }
        } finally {
            Stop-TestWindow $p
            Stop-RemoteTmux; Kill-Many
        }
    }
}
