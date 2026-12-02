# Keypress-to-screen latency: like ab.ps1's probe, but measured to when the
# echo is scanned out, not to when the compositor has it. A bench build logs
# its frames, presents, DXGI's scan-out times and the monitor's vblanks
# (SVPRESENTLOG, see src/presentlog.rs); this joins them with the probe's
# keypress times (all QPC). Types into the windows: leave the keyboard and
# mouse alone while it runs.
#   .\screen.ps1 -Exe ..\..\target\release\svanterm3000.exe -Present gdi, d3d11, d3d11+nokeep
# A "+nokeep" suffix turns off the GPU renderer's keep-alive presents
# (SVKEEPALIVE=0), which keep the window on a hardware overlay while typing;
# "+nopromote" only the refresh-rate presents that get it there after a
# quiet spell (SVPROMOTE=0); "d3d11+dxgi" D3D11 through a DXGI swap chain
# instead of the composition swapchain (SVPRESENTER=dxgi); "d3d11+bufs2"
# the composition swapchain with 2 buffers instead of 3 (SVCOMPBUFS). Modes are
# SVRENDERER values: gdi, d3d11, warp.
# Per sample:
#   frame  = keypress -> the app hands over the echo frame (network included)
#   screen = keypress -> scan-out starts with the echo:
#            swap chains: DXGI's frame statistics for that present
#            ("direct": shown without composing);
#            otherwise (GDI, or a composed swap chain, whose statistics
#            DXGI doesn't keep up): the vblank after the compositor had it,
#            since DWM shows a composition at the next vblank ("est.").
# Set SVMONITOR to the monitor to test on (default DISPLAY1).
param(
    [string]$Exe,
    [string[]]$Present,
    # Re-analyse kept logs instead of measuring: -Reanalyse <probe.txt> <present.txt>
    [string[]]$Reanalyse,
    [ValidateSet('idle', 'flood', 'flood-beside')][string]$Scenario = 'idle',
    [int]$Rounds = 2,
    [int]$Samples = 40
)
. "$PSScriptRoot\common.ps1"
$inv = [cultureinfo]::InvariantCulture

function Get-Stats([double[]]$v) {
    if (-not $v -or $v.Count -eq 0) { return 'n=0' }
    $s = $v | Sort-Object
    $p = { param($q) $s[[math]::Min($s.Count - 1, [math]::Floor($q * $s.Count))] }
    [string]::Format($inv, 'n={0} min={1:F2} p50={2:F2} p90={3:F2} max={4:F2} mean={5:F2}', $s.Count, $s[0], (& $p 0.5), (& $p 0.9), $s[-1], ($s | Measure-Object -Average).Average)
}

function Measure-Present([string]$present, [string]$label) {
    Stop-RemoteTmux
    $title = "SVTEST-scr-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
    $log = Join-Path ([IO.Path]::GetTempPath()) "$title.log"
    $mode, $opt = $present -split '\+'
    $env:SVRENDERER = $mode; $env:SVPRESENTLOG = $log
    if ($opt -eq 'nokeep') { $env:SVKEEPALIVE = '0' }
    if ($opt -eq 'nopromote') { $env:SVPROMOTE = '0' }
    if ($opt -eq 'comp') { $env:SVPRESENTER = 'comp' }
    if ($opt -eq 'dxgi') { $env:SVPRESENTER = 'dxgi' }
    if ($opt -eq 'bufs2') { $env:SVCOMPBUFS = '2' }
    try { $p = Start-TestWindow $Exe $Scenarios[$Scenario] $title } finally { Remove-Item env:SVRENDERER, env:SVPRESENTLOG, env:SVKEEPALIVE, env:SVPROMOTE, env:SVPRESENTER, env:SVCOMPBUFS -ErrorAction SilentlyContinue }
    try {
        Start-Sleep 8
        [void][LatencyProbe]::Run($title, $Samples)
        $probe = [LatencyProbe]::Log
    } finally {
        Stop-TestWindow $p
        Stop-RemoteTmux
    }
    $probe -split "`n" | Where-Object { $_ -match 'abort|lost|no echo|not found|could not' }
    $mode = ($present -replace '[^a-z0-9]', '-')
    Set-Content (Join-Path $LogDir "$mode-$(Get-Date -Format HHmmss).probe.txt") $probe
    Copy-Item $log (Join-Path $LogDir "$mode-$(Get-Date -Format HHmmss).present.txt")
    Get-Report $probe $log $label
    Remove-Item $log
}

# Joins the probe's keypress times with the app's present log.
function Get-Report([string]$probe, [string]$log, [string]$label) {
    $freq = 0; $F = [Collections.Generic.List[long]]::new(); $V = [Collections.Generic.List[long]]::new()
    $P = [Collections.Generic.List[object]]::new(); $S = @{}; $E = [Collections.Generic.List[long]]::new()
    foreach ($l in Get-Content $log) {
        $t = $l -split ' '
        switch ($t[0]) {
            'Q' { $freq = [double]$t[1] }
            'F' { $F.Add([long]$t[1]) }
            'V' { $V.Add([long]$t[1]) }
            'P' { $P.Add(@([long]$t[1], [long]$t[2])) }
            'S' { $S[[long]$t[1]] = [long]$t[2] }
            'M' { if ($t[1] -eq 'echo') { $E.Add([long]$t[2]) } }
        }
    }
    $ms = { param($a, $b) ($b - $a) * 1000.0 / $freq }
    $frame = @(); $screen = @(); $drawnToScreen = @(); $compositor = @(); $missing = 0; $direct = 0; $est = 0
    foreach ($l in $probe -split "`n" | Where-Object { $_ -match '^QPC ' }) {
        $t = $l -split ' '; $key = [long]$t[2]; $seen = [long]$t[3]
        $compositor += & $ms $key $seen
        # (PowerShell names ignore case: $handed, not $f, beside $F.)
        # Under a flood frames never stop: start from the app's echo mark
        # (the frame it drew because the cursor moved after the key).
        $from = $key
        if ($Scenario -ne 'idle') {
            $mark = $E | Where-Object { $_ -gt $key -and $_ -le $seen } | Select-Object -First 1
            if (-not $mark) { $missing++; continue }
            $from = $mark
        }
        $handed = $F | Where-Object { $_ -gt $from -and $_ -le $seen } | Select-Object -First 1
        if (-not $handed) { $missing++; continue }
        $frame += & $ms $key $handed
        $pr = $P | Where-Object { $_[0] -gt $from -and $_[0] -le $seen } | Select-Object -First 1
        if ($pr -and $S.ContainsKey($pr[1])) {
            $on = $S[$pr[1]]; $direct++
        } else {
            $on = $V | Where-Object { $_ -gt $seen } | Select-Object -First 1
            if (-not $on) { $missing++; continue }
            $est++
        }
        $screen += & $ms $key $on
        $drawnToScreen += & $ms $handed $on
    }
    "  $label"
    "    keypress -> compositor (probe) $(Get-Stats $compositor)"
    "    keypress -> frame handed over  $(Get-Stats $frame)"
    "    keypress -> on screen          $(Get-Stats $screen)   ($direct direct, $est est.)"
    "    frame -> on screen             $(Get-Stats $drawnToScreen)   ($missing samples unmatched)"
}

if ($Reanalyse) {
    Get-Report (Get-Content $Reanalyse[0] -Raw) $Reanalyse[1] 'reanalysed'
    return
}
Add-Type -Path "$PSScriptRoot\Probe.cs" -ReferencedAssemblies System.Runtime.InteropServices, System.Collections, System.Threading, System.Threading.Thread, System.Diagnostics.Process, System.Console -ErrorAction Stop
Send-RemoteScripts
if (-not $env:SVMONITOR) { $env:SVMONITOR = 'DISPLAY1' }
$LogDir = Join-Path ([IO.Path]::GetTempPath()) 'svscreen'
New-Item -ItemType Directory -Force $LogDir | Out-Null
"$Scenario, $Rounds round(s) of $Samples samples on $env:SVMONITOR (logs kept in $LogDir)"
Measure-Present $Present[0] 'warm-up (ignore)' | Out-Null
for ($r = 1; $r -le $Rounds; $r++) {
    $order = if ($r % 2) { 0..($Present.Count - 1) } else { ($Present.Count - 1)..0 }
    foreach ($i in $order) { Measure-Present $Present[$i] "round $r, $($Present[$i])" }
}
