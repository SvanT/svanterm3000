# gpuprobe tearscan under PresentMon (QPC times), then tearscan.py joins the
# probe's samples and scanline trace with PresentMon's flips (see
# docs/tearing-experiment.md). Builds nothing: run `cargo build --release`
# here first. Needs PresentMon 2.x (no admin needed with --session_name).
#   .\tearscan.ps1 -Monitor DISPLAY2 -Variants d3d11-seq-tear-fs-mark, d3d11-seq-max
#   .\tearscan.ps1 -Monitor DISPLAY1 -Variants d3d11-seq-tear-fs-mark-gap7000 -Samples 6
param(
    [string]$Monitor = 'DISPLAY1',
    [string[]]$Variants = @('d3d11-seq-tear-max', 'd3d11-seq-max'),
    [int]$Samples = 200,
    [string]$Out = (Join-Path ([IO.Path]::GetTempPath()) 'tearscan'),
    [string]$PresentMon = 'C:\Program Files\Intel\PresentMon\PresentMonConsoleApplication\PresentMon-2.6.0-x64.exe'
)
$probe = Join-Path $PSScriptRoot 'target\release\gpuprobe.exe'
New-Item -ItemType Directory -Force $Out | Out-Null
foreach ($v in $Variants) {
    $base = Join-Path $Out "$Monitor-$v"
    Remove-Item "$base*" -ErrorAction SilentlyContinue
    $p = Start-Process $PresentMon -ArgumentList '--process_name', 'gpuprobe.exe', '--output_file', "$base.csv", '--no_console_stats', '--qpc_time', '--session_name', 'svtest', '--stop_existing_session' -PassThru -WindowStyle Hidden
    Start-Sleep 2
    $env:GPUPROBE_OUT = "$base.txt"
    try { & $probe tearscan $Monitor $v $Samples 2>&1 } finally { Remove-Item env:GPUPROBE_OUT }
    Start-Sleep 1
    & $PresentMon --session_name svtest --terminate_existing_session 2>&1 | Out-Null
    $p.WaitForExit(10000) | Out-Null
    "== $Monitor $v"
    python -I (Join-Path $PSScriptRoot 'tearscan.py') "$base.txt" "$base.csv"
}
