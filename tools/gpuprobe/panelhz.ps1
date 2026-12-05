# What the laptop panel really runs at for ordinary (non-G-SYNC) windows.
# Windows and the NVIDIA App only show the mode (240 Hz); on battery the
# panel may hold each frame 9.72 ms (~103 Hz) instead. This opens a small
# probe window for a few seconds that presents normally (composition
# swapchain, which G-SYNC doesn't touch) and reads the panel's refresh from
# its scanline. Browser frame-rate pages can't tell: the browser may get
# G-SYNC and drive the panel itself. See docs/240hz-vrr-notes.md.
#   powershell -File tools\gpuprobe\panelhz.ps1 [-Monitor DISPLAY1]
param([string]$Monitor = 'DISPLAY1')
$exe = Join-Path $PSScriptRoot 'target\release\gpuprobe.exe'
if (-not (Test-Path $exe)) { throw "build it first: cargo build --release --manifest-path $PSScriptRoot\Cargo.toml" }
$out = & $exe tearscan $Monitor comp-max 60 2>&1 | Out-String
if ($out -notmatch 'refresh ([\d.]+) ms') { $out; throw 'no refresh in the probe output' }
$ms = [double]$Matches[1]
$power = if ((Get-CimInstance Win32_Battery).BatteryStatus -eq 2) { 'AC' } else { 'battery' }
'{0}: {1:N3} ms per refresh = {2:N0} Hz ({3})' -f $Monitor, $ms, (1000 / $ms), $power
if ($ms -gt 6) { 'Battery cap is on (~103 Hz for ordinary windows). While Settings > Display > HDR is open it lifts; see docs/240hz-vrr-notes.md.' }
