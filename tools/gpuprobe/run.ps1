# Runs gpuprobe for each API and adapter in fresh processes, interleaved
# over several rounds, and prints medians. Nothing is typed and the windows
# don't take focus.
#   .\run.ps1 -Monitor DISPLAY1 -Rounds 7
param(
    [string]$Monitor = 'DISPLAY1',
    [int]$Rounds = 7,
    [string[]]$Configs = @('none default', 'gdi default', 'd3d11 nvidia', 'd3d11 amd', 'd3d11 warp', 'd2d nvidia', 'd2d amd',
        'd3d12 nvidia', 'd3d12 amd', 'gl default', 'vulkan nvidia', 'vulkan amd')
)
$exe = Join-Path $PSScriptRoot 'target\release\gpuprobe.exe'
if (-not (Test-Path $exe)) { throw "Build it first: cargo build --release (in $PSScriptRoot)" }
$rows = @{}
for ($r = 0; $r -lt $Rounds; $r++) {
    $order = if ($r % 2) { [array]::Reverse(($c = @($Configs))); $c } else { $Configs }
    foreach ($cfg in $order) {
        $a = $cfg.Split(' ')
        $line = & $exe $a[0] $a[1] $Monitor 2>$null | Select-Object -Last 1
        if (-not $line) { Write-Warning "$cfg failed"; continue }
        if (-not $rows[$cfg]) { $rows[$cfg] = @() }
        $rows[$cfg] += , ($line -split "`t")
    }
}
function Median([double[]]$v) { $s = $v | Sort-Object; $s[[int][math]::Floor(($s.Count - 1) / 2)] }
$out = foreach ($cfg in $Configs) {
    $s = $rows[$cfg]
    if (-not $s) { continue }
    $col = { param($i) Median ($s | ForEach-Object { [double]$_[$i] }) }
    [pscustomobject]@{
        Config       = $cfg
        Renderer     = $s[0][2]
        'Device ms'  = & $col 6
        'Swap ms'    = & $col 7
        'Frame ms'   = & $col 8
        'Shown ms'   = & $col 9
        'Total ms'   = & $col 10
        'Range'      = '{0:N0}-{1:N0}' -f ($s | ForEach-Object { [double]$_[10] } | Measure-Object -Minimum -Maximum).Minimum, ($s | ForEach-Object { [double]$_[10] } | Measure-Object -Maximum).Maximum
        'WS+ MB'     = & $col 11
        'Private+ MB' = & $col 12
        'Threads+'   = & $col 13
    }
}
"$($s[0][3]) window on $Monitor, $Rounds rounds, medians (Total = process start to shown)"
$out | Format-Table -AutoSize | Out-String -Width 220
