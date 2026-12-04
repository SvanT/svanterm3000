# Is VRR active for a windowed composition swapchain? gpuprobe compswap
# presents every $Interval ms (not a multiple of the refresh period) under
# PresentMon. Fixed refresh: every frame reaches the screen on one vblank
# grid (displayed time mod period clusters) and present->displayed is spread
# over a whole period. VRR: displayed phases spread, present->displayed tight.
# CAUTION (measured 2026-12-04): for non-tearing overlay presents PresentMon's
# displayed time is when the flip was programmed, on the nominal refresh
# grid, so this reads "fixed refresh" even when VRR is active. Use it for
# present modes and tearing presents; judge VRR with tearscan.ps1 +
# scanafter.py (the panel's real scanline).
# -Command promote runs a DXGI swap chain instead (variants as gpuprobe lat:
# d3d11, d3d11-tear, d3d11-fs, ...).
param([string]$Monitor = 'DISPLAY1', [double]$Interval = 9.3, [int]$Count = 200, [string]$Variant = 'max', [double]$Hz = 240, [string]$Command = 'compswap')
$pm = 'C:\Program Files\Intel\PresentMon\PresentMonConsoleApplication\PresentMon-2.6.0-x64.exe'
$probe = "$PSScriptRoot\target\release\gpuprobe.exe"
$dir = "$env:TEMP\svvrr"
New-Item -ItemType Directory -Force $dir | Out-Null
$csv = "$dir\vrr-$Monitor-$Command-$Variant-$(Get-Date -Format HHmmss).csv"
$p = Start-Process $pm -ArgumentList '--process_name', 'gpuprobe.exe', '--output_file', $csv, '--no_console_stats', '--session_name', 'svtest', '--stop_existing_session' -PassThru -WindowStyle Hidden
Start-Sleep 2
$out = & $probe $Command $Monitor "${Interval}:$Count" $Variant 2>&1
Start-Sleep 1
& $pm --session_name svtest --terminate_existing_session 2>&1 | Out-Null
$p.WaitForExit(10000) | Out-Null
$out | ForEach-Object { "  probe: $_" }
$freq = [Diagnostics.Stopwatch]::Frequency
$period = 1000.0 / $Hz
$rows = @(Import-Csv $csv | Where-Object { $_.MsUntilDisplayed -ne 'NA' })
$modes = $rows | Group-Object PresentMode | ForEach-Object { "$($_.Name): $($_.Count)" }
"presents displayed: $($rows.Count) ($($modes -join ', '))"
$until = $rows | ForEach-Object { [double]$_.MsUntilDisplayed } | Sort-Object
# Displayed times from the gaps between displayed frames (this PresentMon
# leaves TimeInQPC empty), relative to the first one shown.
$shown = 0.0
$phase = @($rows | Where-Object { $_.MsBetweenDisplayChange -ne 'NA' } | ForEach-Object { $shown += [double]$_.MsBetweenDisplayChange; $shown % $period })
# Spread of the phase on the vblank circle: 1 = all on one grid point, 0 = uniform.
$sx = ($phase | ForEach-Object { [math]::Cos(2 * [math]::PI * $_ / $period) } | Measure-Object -Sum).Sum / $phase.Count
$sy = ($phase | ForEach-Object { [math]::Sin(2 * [math]::PI * $_ / $period) } | Measure-Object -Sum).Sum / $phase.Count
$r = [math]::Sqrt($sx * $sx + $sy * $sy)
function Pct($a, $q) { $a[[math]::Min($a.Count - 1, [int]($a.Count * $q))] }
"present->displayed ms: min {0:N2} p10 {1:N2} p50 {2:N2} p90 {3:N2} max {4:N2}, mean {5:N2}" -f $until[0], (Pct $until 0.1), (Pct $until 0.5), (Pct $until 0.9), $until[-1], ($until | Measure-Object -Average).Average
"displayed-time phase on the {0:N2} ms vblank grid: concentration {1:N2} (1 = fixed refresh grid, ~0 = VRR)" -f $period, $r
$bd = $rows | Where-Object { $_.MsBetweenDisplayChange -ne 'NA' } | ForEach-Object { [math]::Round([double]$_.MsBetweenDisplayChange, 1) } | Group-Object | Sort-Object Count -Descending | Select-Object -First 5 | ForEach-Object { "$($_.Name) ms x$($_.Count)" }
"most common gaps between displayed frames: $($bd -join ', ')"
"csv: $csv"
