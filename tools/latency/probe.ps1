# Keypress-to-screen latency of a window already showing an echo pane
# (see ab.ps1 for starting one). Types into the window: leave the keyboard
# and mouse alone while it runs (-Post: posts the characters instead, no
# focus needed; the window must still be unobscured).
#   .\probe.ps1 -Title SVTEST-x [-Count 40] [-Post]
param([Parameter(Mandatory)][string]$Title, [int]$Count = 40, [string]$Label = $Title, [switch]$Post)
Add-Type -Path "$PSScriptRoot\Probe.cs" -ReferencedAssemblies System.Runtime.InteropServices, System.Collections, System.Threading, System.Threading.Thread, System.Diagnostics.Process, System.Console -ErrorAction Stop
$r = [LatencyProbe]::Run($Title, $Count, $Post.IsPresent)
[LatencyProbe]::Log.TrimEnd() -split "`n" | Where-Object { $_ -notmatch '^(QPC|SAMPLE) ' }
if ($r.Count -gt 0) {
    $s = $r | Sort-Object
    $p = { param($q) $s[[math]::Min($s.Count - 1, [math]::Floor($q * $s.Count))] }
    [string]::Format([cultureinfo]::InvariantCulture, '{0}: n={1} min={2:F1} p50={3:F1} p90={4:F1} max={5:F1} mean={6:F1} ms', $Label, $s.Count, $s[0], (& $p 0.5), (& $p 0.9), $s[-1], (($s | Measure-Object -Average).Average))
}
