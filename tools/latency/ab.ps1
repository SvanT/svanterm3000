# Compare builds on keypress latency and CPU, interleaved: each round starts
# each build fresh (in alternating order) in a scenario, probes it and
# measures its CPU over the probe. Types into the windows: leave the
# keyboard and mouse alone while it runs.
#   .\ab.ps1 -Exe ..\..\bin\release\svanterm3000.exe, ..\..\target\release\svanterm3000.exe -Scenario flood
# Scenarios: idle (an echo pane), flood (a base64 flood in the pane below),
# flood-beside (a flood right beside a narrow echo pane).
# -Present gdi, d3d11: one build, once per renderer (SVRENDERER).
# -Modes normal, control: each build attached to tmux normally and/or as a
# control-mode client (tmux -C, panes drawn by the app).
# -Post: post the characters to the window (no focus needed, so the
# keyboard stays free; the window must be unobscured), skipping the OS input
# path.
# -Windows 0, 131072, 524288 (with -Modes, a bench build): each mode once
# per SSH channel window (SVWINDOW, bytes; 0: the app's own, adaptive).
# -AddRtt 40 -RateMBps 12 (a bench build): connect through a local relay
# that adds that round trip and caps the rate both ways (shaper.ps1).
# -FlowLog <dir> (a bench build): each run logs its window's pings there
# (SVFLOWLOG), and the flood's rate and the window are printed.
# Set SVMONITOR first to put the windows on another monitor.
param(
    [Parameter(Mandatory)][string[]]$Exe,
    [ValidateSet('idle', 'flood', 'flood-beside')][string]$Scenario = 'idle',
    [int]$Rounds = 2,
    [int]$Samples = 40,
    [switch]$NoWarmUp,
    [string[]]$Present,
    [ValidateSet('normal', 'control')][string[]]$Modes,
    [int[]]$Windows,
    [double]$AddRtt,
    [double]$RateMBps,
    [string]$FlowLog,
    [switch]$Post
)
. "$PSScriptRoot\common.ps1"
Send-RemoteScripts
$relay = $null
if ($AddRtt -or $RateMBps) {
    . "$PSScriptRoot\shaper.ps1"
    $server = ((Get-SshHost) -split '@')[-1]
    $relay = "127.0.0.1:$([Shaper]::Start($server, 22, $AddRtt, $RateMBps))"
    "through a relay: +$AddRtt ms round trip, $(if ($RateMBps) { "$RateMBps MB/s" } else { 'no rate cap' })"
}
$script = $Scenarios[$Scenario]
function Measure-Build([string]$exe, [string]$label, [int]$count, [string]$present, [bool]$control, [int]$window) {
    Stop-RemoteTmux
    $title = "SVTEST-ab-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
    if ($present) {
        $env:SVRENDERER = $present
    }
    if ($window) {
        $env:SVWINDOW = "$window"
    }
    if ($relay) {
        $env:SVCONNECT = $relay
    }
    $runLog = $null
    if ($FlowLog) {
        New-Item -ItemType Directory -Force $FlowLog | Out-Null
        $runLog = Join-Path $FlowLog "$title.log"
        $env:SVFLOWLOG = $runLog
    }
    try { $p = Start-TestWindow $exe $script $title -Control:$control } finally { Remove-Item env:SVRENDERER, env:SVWINDOW, env:SVCONNECT, env:SVFLOWLOG -ErrorAction SilentlyContinue }
    try {
        Start-Sleep 8
        $cpu0 = $p.TotalProcessorTime.TotalSeconds; $t = [Diagnostics.Stopwatch]::StartNew()
        $lines = & "$PSScriptRoot\probe.ps1" -Title $title -Count $count -Label "  $label" -Post:$Post
        $p.Refresh(); $cpu = ($p.TotalProcessorTime.TotalSeconds - $cpu0) / $t.Elapsed.TotalSeconds
        $lines | Where-Object { $_ -match 'ms$|calibration|echo region|abort|lost|no echo|no change' }
        [string]::Format([cultureinfo]::InvariantCulture, '  {0}: {1:F0}% of one core over {2:F1} s', $label, $cpu * 100, $t.Elapsed.TotalSeconds)
        if ($runLog -and (Test-Path $runLog)) {
            # The pings after the first 3 s (the flood under way): bytes over
            # time, the window, and the ping's round trip.
            $rows = foreach ($l in Get-Content $runLog) {
                if ($l -match '^([\d.]+) rtt ([\d.]+) base ([\d.]+) got (\d+) .* -> (\d+)$' -and [double]$Matches[1] -gt 3 -and [long]$Matches[4] -gt 0) {
                    [pscustomobject]@{ Rtt = [double]$Matches[2]; Base = [double]$Matches[3]; Got = [long]$Matches[4]; Window = [long]$Matches[5] }
                }
            }
            if ($rows) {
                $rate = ($rows | Measure-Object Got -Sum).Sum / ($rows | Measure-Object Rtt -Sum).Sum / 1000
                $w = ($rows.Window | Sort-Object)[[int]($rows.Count / 2)]
                $r = ($rows.Rtt | Sort-Object)[[int]($rows.Count / 2)]
                [string]::Format([cultureinfo]::InvariantCulture, '  {0}: flood {1:F1} MB/s, window p50 {2:F0} KB, ping p50 {3:F1} ms (base {4:F1})', $label, $rate, $w / 1KB, $r, ($rows.Base | Measure-Object -Minimum).Minimum)
            }
        }
    } finally {
        Stop-TestWindow $p
        Stop-RemoteTmux
    }
}
$builds = @(if ($Present) { $Present | ForEach-Object { @{ Exe = $Exe[0]; Present = $_; Name = $_ } } }
          elseif ($Modes) { foreach ($e in $Exe) { foreach ($m in $Modes) { foreach ($w in $(if ($Windows) { $Windows } else { , 0 })) {
              $name = if ($Exe.Count -gt 1) { "$(Split-Path (Split-Path (Split-Path $e)) -Leaf) $m" } else { $m }
              if ($w) { $name += " $($w / 1KB) KB" } elseif ($Windows) { $name += ' adaptive' }
              @{ Exe = $e; Present = $null; Name = $name; Control = $m -eq 'control'; Window = $w } } } } }
          else { $Exe | ForEach-Object { @{ Exe = $_; Present = $null; Name = Split-Path (Split-Path $_) -Leaf } } })
"$Scenario, $Rounds round(s) of $Samples samples"
if (-not $NoWarmUp) { Measure-Build $builds[0].Exe 'warm-up (ignore)' 10 $builds[0].Present ([bool]$builds[0].Control) ([int]$builds[0].Window) | Out-Null }
for ($r = 1; $r -le $Rounds; $r++) {
    $order = if ($r % 2) { 0..($builds.Count - 1) } else { ($builds.Count - 1)..0 }
    foreach ($i in $order) { Measure-Build $builds[$i].Exe "round $r, build $($i + 1) ($($builds[$i].Name))" $Samples $builds[$i].Present ([bool]$builds[$i].Control) ([int]$builds[$i].Window) }
}
if ($relay) { [Shaper]::Stop() }
