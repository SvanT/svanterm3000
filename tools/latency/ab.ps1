# Compare builds on keypress latency and CPU, interleaved: each round starts
# each build fresh (in alternating order) in a scenario, probes it and
# measures its CPU over the probe. Types into the windows: leave the
# keyboard and mouse alone while it runs.
#   .\ab.ps1 -Exe ..\..\bin\release\svanterm3000.exe, ..\..\target\release\svanterm3000.exe -Scenario flood
# Scenarios: idle (an echo pane), flood (a base64 flood in the pane below),
# flood-beside (a flood right beside a narrow echo pane).
# -Present gdi, d3d11, d3d11+dxgi, warp: one build, once per renderer
# (SVRENDERER; "+dxgi": SVPRESENTER=dxgi).
# -Modes normal, control: each build attached to tmux normally and/or as a
# control-mode client (tmux -C, panes drawn by the app).
# -Post: post the characters to the window (no focus needed, so the
# keyboard stays free; the window must be unobscured), skipping the OS input
# path.
# Set SVMONITOR first to put the windows on another monitor.
param(
    [Parameter(Mandatory)][string[]]$Exe,
    [ValidateSet('idle', 'flood', 'flood-beside')][string]$Scenario = 'idle',
    [int]$Rounds = 2,
    [int]$Samples = 40,
    [switch]$NoWarmUp,
    [string[]]$Present,
    [ValidateSet('normal', 'control')][string[]]$Modes,
    [switch]$Post
)
. "$PSScriptRoot\common.ps1"
Send-RemoteScripts
$script = $Scenarios[$Scenario]
function Measure-Build([string]$exe, [string]$label, [int]$count, [string]$present, [bool]$control) {
    Stop-RemoteTmux
    $title = "SVTEST-ab-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
    if ($present) {
        $mode, $opt = $present -split '\+'
        $env:SVRENDERER = $mode
        if ($opt -eq 'dxgi') { $env:SVPRESENTER = 'dxgi' }
    }
    try { $p = Start-TestWindow $exe $script $title -Control:$control } finally { Remove-Item env:SVRENDERER, env:SVPRESENTER -ErrorAction SilentlyContinue }
    try {
        Start-Sleep 8
        $cpu0 = $p.TotalProcessorTime.TotalSeconds; $t = [Diagnostics.Stopwatch]::StartNew()
        $lines = & "$PSScriptRoot\probe.ps1" -Title $title -Count $count -Label "  $label" -Post:$Post
        $p.Refresh(); $cpu = ($p.TotalProcessorTime.TotalSeconds - $cpu0) / $t.Elapsed.TotalSeconds
        $lines | Where-Object { $_ -match 'ms$|calibration|echo region|abort|lost|no echo|no change' }
        [string]::Format([cultureinfo]::InvariantCulture, '  {0}: {1:F0}% of one core over {2:F1} s', $label, $cpu * 100, $t.Elapsed.TotalSeconds)
    } finally {
        Stop-TestWindow $p
        Stop-RemoteTmux
    }
}
$builds = @(if ($Present) { $Present | ForEach-Object { @{ Exe = $Exe[0]; Present = $_; Name = $_ } } }
          elseif ($Modes) { foreach ($e in $Exe) { foreach ($m in $Modes) {
              $name = if ($Exe.Count -gt 1) { "$(Split-Path (Split-Path (Split-Path $e)) -Leaf) $m" } else { $m }
              @{ Exe = $e; Present = $null; Name = $name; Control = $m -eq 'control' } } } }
          else { $Exe | ForEach-Object { @{ Exe = $_; Present = $null; Name = Split-Path (Split-Path $_) -Leaf } } })
"$Scenario, $Rounds round(s) of $Samples samples"
if (-not $NoWarmUp) { Measure-Build $builds[0].Exe 'warm-up (ignore)' 10 $builds[0].Present ([bool]$builds[0].Control) | Out-Null }
for ($r = 1; $r -le $Rounds; $r++) {
    $order = if ($r % 2) { 0..($builds.Count - 1) } else { ($builds.Count - 1)..0 }
    foreach ($i in $order) { Measure-Build $builds[$i].Exe "round $r, build $($i + 1) ($($builds[$i].Name))" $Samples $builds[$i].Present ([bool]$builds[$i].Control) }
}
