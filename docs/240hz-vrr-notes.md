# 240 Hz, G-SYNC and VRR: what this machine does, and what svanterm should do

Written 2026-12-04, ahead of a 4K 240 Hz G-SYNC Compatible monitor replacing
the Dell U2720Q (4K 60 Hz). The laptop is a ROG Zephyrus G16 GA605KP
(RTX 5070 Laptop, Radeon 860M, 2560x1600 240 Hz OLED with G-SYNC), normally in
Ultimate (MUX) mode so the RTX drives the panel. Facts marked *measured* were
measured on this machine; the rest is from documentation (sources at the end).

## What is set and measured today

- Windows 11 build 26300; NVIDIA driver 621.47 (32.0.16.2147).
- Hardware GPU scheduling on (both GPUs). MPO on: no `OverlayTestMode`; the
  RTX reports 3 planes with RGB, stretch, IMMEDIATE and HDR caps (dxdiag). HDR
  (Advanced Color) is on for the panel.
- *Measured:* svanterm's presenter (D3D11 + composition swapchain, maximized
  window on the panel) gets "Hardware Composed: Independent Flip" for every
  present after the first 3 (187/187 in PresentMon, with HDR on). So the
  window already reaches the screen on its own overlay plane, without a DWM
  composition, while the taskbar stays on top.
- NVIDIA driver settings, global (read through NVAPI, nothing changed):
  "Enable G-SYNC globally" 0, "VRR requested state" 0, "Toggle the VRR global
  feature" 0, "G-SYNC" app state 4 (as far as the setting header goes: fixed
  refresh), Vertical Sync = use the application's setting. **G-SYNC/VRR looks
  off.** Only the NVIDIA app is installed (no Control Panel).
- *Measured, on battery (84%, 2026-12-04):* the panel's mode says 240 Hz, but
  its real refresh is **102.9 Hz** (vblank 9.72 ms, `gpuprobe vblank DISPLAY1`),
  idle or with an app presenting every 2 ms. PresentMon shows every
  process's frames on the same 9.72 ms grid. On 2026-12-01 the panel measured
  4.16 ms (240 Hz); I don't know whether that was on mains power. G-Helper
  isn't it (frequency 240, `screen_auto` 0). Suspects: Windows energy saving or
  the NVIDIA driver's battery behaviour. To check on mains power: run
  `gpuprobe vblank DISPLAY1`, which should report ~4.17 ms. At 103 Hz an echo waits
  on average ~4.9 ms for the next refresh, instead of ~2.1 ms at 240 Hz.
- *What forces 103 Hz on battery (checked 2026-12-04 evening, G-SYNC on):*
  not found, but everything switchable is ruled out. On battery, Windows still
  reports a fixed 240 Hz mode (QueryDisplayConfig: 2560x1600, total
  2640x1776, no boost/virtual-refresh flag) while the panel scans every 9.72
  ms with the blanking stretched to line 4141. The panel's VRR range
  (Settings → Advanced display) is 100-240 Hz, so it runs at its VRR minimum.
  Ruled out, each with a fresh unplug and `tearscan comp-max` (comp
  swapchain present → scan start, mean 4.7-5.5 ms on battery vs 2.27 ms on
  mains in the same session):
  - Windows dynamic refresh rate: "isn't supported" on this panel, off.
  - Power plan (`powercfg /qh`, every AC/DC difference): only dimming and
    video playback settings differ; Energy Saver turns on at 30% only.
  - G-Helper (`screen_auto` 0; 60 → 240 Hz mode reset on battery; quit
    entirely) and ASUS's own refresh switches (`AutoRefreshRate`,
    `MultipleRefreshRate`, `MaxRefreshRateInternal` all 0).
  - ASUS services and ASUSSmartDisplayControl stopped before unplugging.
  - NVIDIA profile settings (`gpuprobe nvprofile global`, read only): only
    G-SYNC/VSync and "Preferred refresh rate" = highest are set; Battery
    Boost and the frame limiter only cap game frame rates.
  - NVIDIA app: Battery Boost off and Power management mode "Prefer
    maximum performance" (DRS 0x1057EB71 = 1), with a fresh unplug: comp
    still 4.79-4.94 ms, flips down to line 4100+.
  - Windows High performance plan, then unplugged: comp 4.60 ms, flips
    down to line 4024.
  It's system-wide: scrolling in Chrome for 30 s on battery, the panel
  scanned 99-104 times a second throughout (cycle p50 9.72 ms, blanking to
  line 4141) and Chrome presented ~104 frames/s, mostly on the overlay
  plane (4554 of 4770 "Hardware Composed: Independent Flip").
  Online, the closest match is a Lenovo forum thread (Legion Slim 7i, RTX
  4070, dGPU mode, 2023): on battery the refresh drops in normal use and
  comes back to 165 Hz when a game opens; Windows DRR and Battery Boost
  were off; no fix
  (https://forums.lenovo.com/t5/Gaming-Laptops/Refresh-Rate-changes-when-using-battery-on-dGPU-mode/m-p/5248687).
  A game under G-SYNC would get VRR, which fits our DXGI result. NVIDIA
  documents one battery rule nearby: under Advanced Optimus the display
  doesn't switch to the dGPU on battery, so no G-SYNC there (Blur Busters
  thread 13677 quoting NVIDIA's Advanced Optimus FAQ); not our case in
  Ultimate mode.
  Under VRR the cap doesn't apply: a borderless DXGI window under G-SYNC
  on battery got scans of 4.0-4.5 ms when it presented that fast (present →
  scan start mean 1.88 ms). Exclusive fullscreen (gpuprobe `excl`) does
  not lift it (fixed 9.72 ms, 5.11 ms, no VRR). CS2 on battery ran ~60 fps,
  CPU-bound (CPU busy 16.5 ms, GPU 3.7 ms; the Balanced plan caps the CPU
  at 2.9-3.6 GHz on battery), panel in VRR repeating frames.
  Typing test on battery (G-SYNC on, 2 rounds each, echo presented →
  its scan starts, mean):

  | path | typing | isolated keys |
  |---|---|---|
  | comp swapchain | 5.15-5.29 | 3.85-3.88 |
  | DXGI + keep-alive | **2.66-2.75** | 9.44-11.74 (all direct; p90 20 ms) |
  | DXGI, no keep-alive (all composed) | 5.03-5.17 | 4.26-5.36 |
  So on battery DXGI wins while typing but loses on keys after a pause,
  although those echoes are direct; why is open (the panel's battery idle
  state?). **The bigger cost on battery is the network**: svanterm's own
  marks split key → echo presented into key → SSH write (0.3 ms), SSH
  write → read (network + server) and read → present (~1 ms, ~0.55 on
  mains). Network + server on battery: p50 5.5-8.4 ms but **p90 31-63
  ms** (one isolated round p50 31 ms); on mains p50 4.3, p90 4.6 ms. The
  plan's Wi-Fi "Power Saving Mode" is Maximum Performance on mains but
  Medium Power Saving on battery (MediaTek MT7925); ICMP ping every 200 ms
  on battery: p50 5, p90 10, max 35 ms. **Fixed by the user setting the
  battery value to Maximum Performance** (`powercfg /setdcvalueindex
  SCHEME_CURRENT 19cbb8fa-5279-450e-9fac-8a3d5fedd0c1
  12bbebe6-58d6-4636-95bb-3217ef867c1a 0`): rerun on battery, network +
  server p50 5.2-5.5, p90 5.9-7.5 ms; ping p90 6 ms. Display stages in that
  rerun (echo presented → scan, mean, typing / isolated): comp 4.9 /
  3.9-4.7, DXGI + keep-alive 2.9 / 10.3-12.1, so DXGI's isolated-key loss
  on battery is real. Why (scratchpad isoscan.py over those traces): the
  isolated keys come 1-2 s after the last keep-alive, and by then the panel
  is back on the stretched 9.7 ms battery timing (every cycle before the
  key 9.7 ms). A composed echo just waits for the next slot on that grid
  (0.2-7.4 ms). A direct DXGI echo there makes the panel leave that timing
  for VRR, and the switch costs time: present → scan start 15-37 ms in
  half the cases, with irregular cycles (5-32 ms) right after. **Fixed by
  keeping the keep-alive going longer than the pauses** (`vrrtype.ps1
  -Present dxgi+for10000`, bench SVKEEPFOR=10000, battery, Wi-Fi at max
  performance, 2 rounds against plain dxgi in the same run): the panel stays
  in VRR (frames end at line 1775, cycles 4-7 ms). Echo presented → scan
  start, mean, typing / isolated: 10 s keep-alive 2.72-2.79 / **2.71-3.70**,
  3 s keep-alive 2.82-2.89 / 8.76-9.11; key → scan start isolated 10.6-11.5
  vs 15.3-17.1 ms. Cost: 1552-1553 keep-alive presents per 65 s run instead
  of 1122-1138 (+38%), still nothing while idle past 10 s. With that, DXGI
  beats the composition swapchain on battery for both typing (2.7 vs 4.9)
  and isolated keys (2.7-3.7 vs 3.9-4.7).
  So it's the NVIDIA driver's built-in battery policy or the firmware, with
  no switch we've found. Idle with the foreground app not presenting, the
  panel sometimes waits at line 1775 instead (cycles 4-10 ms), on mains
  too. That idle pattern doesn't slow presents (mains comp 2.27 ms).
- *Measured, on mains power (2026-12-04 10:33, G-SYNC still off):* the
  panel refreshes at 240.0 Hz (vblank 4.167 ms), idle and under load. So the
  103 Hz is a battery-only effect. **Baseline without VRR**
  (`vrrprobe.ps1`, composition swapchain, maximized, all presents on the
  overlay plane): every displayed frame sits on the 4.17 ms grid
  (concentration 1.00; gaps 8.3/12.5 ms at 9.3 ms presents, 12.5/16.7 ms at
  15 ms). present->displayed min/p50/mean/max: 0.28/2.53/2.49/4.55 ms (9.3 ms
  presents) and 0.27/2.40/2.35/4.53 ms (15 ms). That ~2.4 ms mean wait,
  spread over one refresh, is what VRR should remove.
- *Measured, G-SYNC on (windowed and full screen; DRS reads VRR feature 1,
  mode 2, requested 2, app state 0), mains power, 2026-12-04:*
  - VRR is active at the panel: in the scanline trace
    (`gpuprobe tearscan`, D3DKMTGetScanLine), scan cycles vary 4.0-9.9 ms
    (p50 5.2) and the panel sits in blanking ~26% of the time. The longest
    hold, ~9.8 ms (~102 Hz), is also the battery rate above.
  - `WaitForVBlank` (and so `gpuprobe vblank`) still reports a steady
    4.167 ms under VRR: it's synthetic, so it can't show VRR.
  - PresentMon's "displayed" times for normal (non-tearing) overlay presents
    are when the flip was programmed, on a 4.17 ms grid, not when the panel
    drew it. So `vrrprobe.ps1` can't judge VRR for them, and the baseline
    above shows the programmed grid, not scan-out. The trustworthy measure is
    the trace: Present returned -> the panel's next scan start
    (`tools/gpuprobe/scanafter.py <tearscan samples .txt>...`).
  - Per path, 2 rounds x 200 presents at random moments, Present returned ->
    next scan start p50 / mean, and how often the panel was in blanking
    (waiting) at the present:

    | path | p50 | mean | panel waiting |
    |---|---|---|---|
    | composition swapchain (svanterm default), maximized | 1.97-2.26 ms | 2.10-2.17 ms | 17-20 / 200 |
    | DXGI flip swap chain, normal present, maximized | 0.69-0.73 ms | 0.85-0.91 ms | 187-193 / 200 |
    | DXGI, ALLOW_TEARING present, maximized | 0.57-0.72 ms | 0.76-1.01 ms | 182-196 / 200 |

    **G-SYNC reaches a windowed DXGI swap chain (without tearing), but not the
    composition swapchain**: with it the panel keeps scanning at 240 Hz and a
    frame waits for the next refresh (uniform over 0-4.17 ms), exactly as at a
    fixed refresh. DXGI under VRR saves ~1.3 ms per frame on average.
  - Control, G-SYNC off again (DRS back to 0/0/0/4), mains power, same
    runs: scan cycles a fixed 4.17 ms, never held in blanking.

    | path | G-SYNC on, mean | G-SYNC off, mean | panel waiting, on -> off |
    |---|---|---|---|
    | composition swapchain | 2.10 / 2.17 ms | 2.09 / 2.06 ms | 17-20 -> 11-14 / 200 |
    | DXGI, normal present | 0.85 / 0.91 ms | 2.20 / 2.12 ms | 187-193 -> 13-21 / 200 |

    So the DXGI gain is VRR, and G-SYNC changes nothing for the composition
    swapchain. (Tearing presents left out of this comparison: with G-SYNC off
    they switch mid-scan, which "next scan start" doesn't capture; tearscan.py's
    band-drawn numbers cover that. With G-SYNC off PresentMon reports the
    tearing swap chain as "Hardware: Independent Flip", with it on as "Hardware
    Composed".)
- *Measured, battery + G-SYNC on (88%, 2026-12-04):* the panel keeps the
  240 Hz line rate (a scan still takes ~4.1 ms) but pads each frame with a
  long blanking (4141 scanlines a cycle vs 1775 on mains), giving 9.72 ms
  cycles. With G-SYNC a DXGI frame ends that blanking early (cycles
  3.7-10.2 ms); the composition swapchain still gets the fixed 9.72 ms.
- *Sustained, battery + G-SYNC on (100%, laptop panel only, 2026-12-05):*
  `gpuprobe vrrrun DISPLAY1 d3d11-seq-max 8 <how>` (maximized DXGI window,
  a bar sweeping down every frame, scanline trace; first 2 s not counted):

  | presenting | presents/s | panel scans/s | cycle p10/p50/p90 | cycles <4.5 ms / 4.5-6 / 6-9.5 / >=9.5 |
  |---|---|---|---|---|
  | Present(1) loop | 216 | 226.6 | 4.10/4.17/4.28 ms | 1700 / 21 / 68 / 23 |
  | every 4.17 ms | 217 | 227.4 | 4.10/4.17/4.27 ms | 1709 / 19 / 74 / 16 |
  | every 5 ms | 200 | 198.8 | 4.19/4.97/5.77 ms | 402 / 1113 / 73 / 1 |
  | every 7 ms | 143 | 153.2 | 4.17/6.79/8.79 ms | 253 / 202 / 705 / 65 |
  | every 12 ms | 83 | 164.1 | 4.16/6.08/8.50 ms | 336 / 304 / 588 / 84 |

  So a full 240 Hz on battery is real: 94% of cycles at 4.17 ms, and the
  panel follows the frame rate in between (200 -> 5 ms, 143 -> 6.8 ms).
  Below the ~103 Hz floor (12 ms frames) it scans again on its own after a
  ~9.7 ms hold, so it runs faster than the frames. The few long cycles at
  full rate are hitches in the probe (presents 216/s vs scans 227/s), not
  the panel. `gpuprobe vblank` on battery gave a varying 6.76 ms mean here
  (3.4-10.5), so WaitForVBlank isn't a fixed synthetic 4.17 ms on battery.
- *2026-12-05 evening: a real 240 Hz on battery.* After the unplug at 20:47
  the panel kept the 240 Hz timing on battery (blanking ends at line 1775,
  comp swapchain cycles 4.167 ms, present -> scan mean 2.07-2.20 ms in
  `tearscan comp-max`), unlike the unplug at 19:27 (103 Hz, lines to ~4140).
  It survived a charger replug (21:05), Win+Ctrl+Shift+B, and sleep + wake on
  battery (21:11). QueryDisplayConfig, G-Helper's config, the power plan and
  the global DRS settings look the same as before. What differs between the
  two unplugs (NVIDIA App's log, `%LOCALAPPDATA%\NVIDIA Corporation\NVIDIA
  App\UXD\Log.NVIDIA App.exe.log1`, `SetGsyncGlobalState`): at 19:22 a
  per-display VRR setting (`NVCPLAPI_SETTING_VRR_MODE_VALUE`, G-SYNC for the
  new ASUS), and at 20:38-20:40, on mains with the ASUS attached, the global
  G-SYNC switch went off/on/off/on. The same global toggling at 16:20-16:31
  (on mains, before the ASUS arrived) didn't stop the 103 Hz at 19:27.
  Test 21:27, laptop panel only, on mains: global G-SYNC off (21:27:36) and
  on (21:27:44), unplugged (21:27:49): still 240 Hz (comp present -> scan
  mean 2.32 ms, line 1775). So toggling G-SYNC doesn't bring the 103 Hz back.
  A reboot on battery (21:29) does: refresh 9.718 ms, blanking to line 4141,
  comp present -> scan mean 5.07 ms. So the 103 Hz mode is set at boot, and
  something in the 20:08-20:47 session with the ASUS (connecting it, or the
  G-SYNC toggles while it was attached) cleared it until the next reboot.
  Test 21:32: on mains, the ASUS connected until its picture was up, then
  disconnected, unplugged (21:33): still 103 Hz (line 4141, present -> scan
  mean 4.93 ms), so connecting the ASUS alone doesn't clear it. Nor does a
  global G-SYNC off/on with the ASUS attached (21:41-21:42, unplugged 21:42:
  9.720 ms, line 4141). The System log shows one more difference before the
  240 Hz unplug: Modern Standby 19:31-20:08 entered and left on battery while
  in the 103 Hz mode, charger in 10 s after the wake; it came right after
  the battery `vrrrun` runs (19:29-19:31). Repeating those runs alone
  (21:45, sync1/pace5000/pace7000 x 8 s on battery) didn't clear it either:
  9.717 ms, line 4141. Nor did a short Modern Standby on battery right
  after them (21:45:51-21:47:02, 71 s): 9.716 ms, line 4141. Untested: a
  long one (the original lasted 37 min). Not ASUS Smart Display Control:
  its FRQ_Config.txt lists this panel (`834C,41AE,240,60`, AC/DC rates),
  but its log (`C:\Users\Public\Roaming\ASUS\ASUS Smart Display
  Control\OD_Log.txt`) says "Not OD Panel ... not support OD function" at
  every start since 2025 and never sets a rate, and it didn't run at all
  from 12-04 22:23 (ASUS services disabled) to the 21:29 reboot, which
  covers both the 103 Hz and the 240 Hz unplug. The driver
  (nvlddmkm.sys) has setting names `lowPowerHdr`, `lowPowerHdrAllowDwm`,
  `RmDispLowPowerFeatures` (none set in the registry); the panel runs HDR.
  HDR off on battery (22:01): 240 Hz at once (95% of cycles 4.17 ms, 233
  scans/s, line 1775, comp present -> scan mean 2.26 ms). HDR back on
  (22:01:52): still 240 Hz (4.167 ms, line 1775, mean 2.22 ms), also through
  a charger replug (22:03) and a G-Helper 60 -> 240 Hz switch (22:07).
  **Correction (22:30): it isn't HDR and the toggle doesn't clear it.** The
  user found that the panel runs 240 Hz on battery while Windows Settings'
  HDR page is open, and the cap returns when it's closed; the HDR toggles
  above were made there. Measured with the page open: 4.166 ms. The
  SystemSettings process then has Media Foundation's video stack loaded
  (`MFMediaEngine.dll`, `mfmkvsrcsnk.dll`, `DXVA2.DLL`, `mfsvr.dll`): the
  page's HDR video preview. The evening's 240 Hz may have had some other
  app holding the same state.
  **Root cause bisected (22:40-23:00, battery, Settings closed; each suspect
  held while `panelhz` measured, scratch scripts lift.ps1/hold.ps1):**

  | held | panel |
  |---|---|
  | display-required power request, MMCSS "Playback" thread | 9.72 ms |
  | present-duration hint 4167 / 9722 us (comp swapchain) | 9.72 ms |
  | `gpuprobe holddec vp9` (decoder created, nothing decoded) | 9.72 ms |
  | WinRT MediaPlayer: created, no source / audio-only file paused | 9.72 ms |
  | WinRT MediaPlayer: video opened (never played), paused, playing, frame-server mode, SDR sample too | 4.17 ms |
  | `gpuprobe holdmf`: MFStartup, DXGI device manager, source reader open (sw or hw), one frame decoded in software | 9.72 ms |
  | `gpuprobe holdmf read-hw`: one frame decoded on the GPU | 4.17 ms |
  | `gpuprobe holddec <vp9/h264/hevc>-frame`: bare D3D11 decoder, one empty DecoderBeginFrame/EndFrame, no bitstream | 4.17 ms |

  So the NVIDIA driver lifts the battery cap while a hardware video decoder
  that has run a decode pass is alive, and puts it back the moment it's
  released. Held 3 min: 4.165-4.171 ms throughout. Power: 22.5-23 W on
  battery either way (2 rounds x 60 s, noise ~0.5 W). GPU memory 17.8 MB
  (1920x1080 decoder). On AC, a playing video changed the panel to
  6.835 ms (~146 Hz): the same machinery picks video-friendly rates.
  A 256x256 or 64x64 H.264 decoder lifts it too; on AC a held idle decoder
  leaves the panel at 240 Hz (4.168 ms).
  **In svanterm (src/videohold.rs):** 2 s after start a thread makes its own
  D3D11 device on the NVIDIA GPU, a 256x256 H.264 decoder, one empty decode
  pass, and holds them for the app's life (remade if the device is lost;
  `SVVIDEOHOLD=0`: off). Cost: +14.7 MB GPU memory, +10 threads (driver's).
  Measured with a test window on battery: open 4.168 ms, closed 9.717 ms,
  reopened 4.167 ms, and after a charger replug (in 23:04:00, out 23:04:33)
  still 4.167 ms. In the driver
  `lowPowerHdr`/`lowPowerHdrAllowDwm` are two names in a list of display
  registry policies, next to `preferredVirtualRefreshMechanism`,
  `rgMethodVirtualRefreshUseFrontPorch`, `enableKeepPanelPowerDrrModeset`
  and `vblCooldownTimeMs`; "virtual refresh through the front porch" is
  what the cap looks like (same mode, blanking stretched to line 4141).
  None is documented online. Windows' own "turn off HDR on battery" is off
  here (`DisableHDROnBattery` = 0). Reading the
  mode needs a probe that draws its own fixed-refresh frames: in the 103 Hz
  mode, with the Claude app in front (it gets G-SYNC), a scanline-only trace
  showed the panel following Claude's frames (4-15 ms cycles, top line 1775)
  and a requestAnimationFrame page in its browser pane counted 180-240 fps,
  while tearscan's window got 9.716 ms and line 4141. Quick check: a
  `gpuprobe tearscan DISPLAY1 comp-max 150` with GPUPROBE_OUT set, then
  `scanafter.py`: ~2.2 ms mean = 240 Hz, ~4.6-5.1 ms = the 103 Hz mode.
- **The 2x2 grid**, Present returned -> next scan start, mean, 2 rounds x
  200 each (scanline trace; battery runs at 85-88%):

  | | G-SYNC off | G-SYNC on |
  |---|---|---|
  | mains, composition swapchain | 2.06-2.09 ms | 2.10-2.17 ms |
  | mains, DXGI | 2.12-2.20 ms | **0.85-0.91 ms** |
  | battery, composition swapchain | 4.62-5.01 ms | 5.10 ms |
  | battery, DXGI | 5.08-5.27 ms | **1.63-1.73 ms** |

  Battery + G-SYNC off: fixed 9.72 ms cycles (p10-p90 9.68-9.75), so both
  paths wait half a cycle on average.

- **When the changed rows are drawn, against guarded tearing**
  (docs/tearing-experiment.md). The measure: from the Present call to the
  scan reaching a changed 40-row band, by where the band is (mains, 240 Hz,
  200 samples a run; `tools/gpuprobe/bandtime.py`):

  | | mean | top / middle / bottom third |
  |---|---|---|
  | composition swapchain (svanterm today), G-SYNC on or off | 5.2 ms | 4.0 / 5.2 / 6.5 |
  | DXGI, G-SYNC off (2026-12-02) | 5.0 ms | 3.8 / 4.9 / 6.2 |
  | DXGI tearing, 2 ms guard, G-SYNC off (0 cuts, half fall back) | 4.0 ms | 3.9 / 4.0 / 4.1 |
  | DXGI tearing, 1 ms guard, G-SYNC off (1 cut in 198) | 3.1 ms | 3.1 / 3.1 / 3.2 |
  | DXGI tearing, no guard, G-SYNC off (4 cuts in 198) | 2.8 ms | 2.7 / 2.8 / 3.0 |
  | **DXGI, G-SYNC on** (2 runs) | **3.3-3.5 ms** | 2.0-2.4 / 3.3-3.7 / 4.6 |
  | DXGI tearing allowed, G-SYNC on (2 runs) | 3.2-3.4 ms | 2.0-2.3 / 3.3-3.4 / 4.4 |

  G-SYNC beats guarded tearing at the top and the middle. Tearing at a fixed
  240 Hz still wins for the bottom rows (Claude Code's prompt): there the
  scan is somewhere mid-screen when the frame comes, while with G-SYNC the
  idle panel always starts a fresh scan from the top. That's also why the
  two don't add up: with G-SYNC on, the panel was idle at 182-196 of 200
  presents, so a tearing present almost always starts a fresh scan from the
  top, the same as a normal one. Every option is within ~1-2 ms of the others;
  all of them except the composition swapchain need a DXGI swap chain:
  tearing in a whole-monitor window (to stay direct after pauses), G-SYNC in
  the foreground window, maximized or whole-monitor (below).
  How it's measured: under G-SYNC our flip starts the scan (first scan start
  0.2-1.5 ms after Present returned, then ~6.5 ms idle), so normal presents
  count from that start (`bandtime.py ... 0`). PresentMon's flip times are
  late under G-SYNC even for tearing presents (p50 1.2 ms vs scan start 0.6-0.7 ms),
  so the G-SYNC tearing row uses the scan start too (it misses the few
  mid-scan tears). At a fixed refresh a normal present counts from the
  first scan start 0.5 ms after Present returned, which reproduces
  PresentMon's flips (5.01 vs 5.00 ms).

- **A second screen without VRR doesn't stop VRR on the panel.** Measured with
  the Dell U2720Q (4K 60 Hz, no G-SYNC) plugged in as the main display, both
  on the RTX, G-SYNC on, mains, 2 runs x 200, DXGI window on the panel:
  - DXGI: Present returned -> scan start mean 0.79-0.96 ms, panel idle at
    184-195 of 200 presents. Changed band drawn after 3.0-3.1 ms (top / middle /
    bottom 1.8 / 3.0 / 4.1-4.4).
  - Composition swapchain: unchanged at 2.1-2.2 ms to scan start, 5.1-5.3 ms
    to the band.

  That's the same as with the panel alone, so VRR is per screen here: the
  other screens don't all need VRR.
- NVIDIA driver profiles (read with `gpuprobe nvprofile app <exe>`): the
  "G-SYNC" app state is **1 (forced off) in NVIDIA's own profiles for
  chrome.exe, msedge.exe, claude.exe, Slack, Discord and Spotify**; Brave
  and VS Code (Code.exe) inherit the global value (allowed); svanterm has no
  profile (global). So with G-SYNC on, Chrome and most Electron apps keep a
  fixed refresh. Chromium apps present through a DXGI swap chain on an
  overlay plane (claude.exe in PresentMon: DXGI, sync interval 0,
  "Hardware Composed: Independent Flip"), so it's the profile, not the path,
  that keeps them off.
- The Dell (listed by Windows as "TypeC4K2K60HDR") was on the RTX on
  2026-12-01, so the USB-C port it uses is wired to the RTX. ASUS doesn't
  publish which ports go to which GPU (HDMI 2.1, USB4 USB-C, USB 3.2 USB-C).

## What the Windows and NVIDIA settings mean for a terminal

- **Present path** is what matters most, and it's already right. "Composed:
  Flip" (DWM copies the frame into its own) costs about one extra refresh.
  "Independent flip" (whole-screen plane) and "Hardware Composed: Independent
  Flip" (overlay plane) both skip that. svanterm's composition swapchain gets
  the overlay plane in a plain maximized window. Earlier tests: windows smaller than
  about half the monitor don't get a plane; a DXGI swap chain in a maximized
  window falls back to composition after pauses or being covered.
- **G-SYNC follows the foreground window; the window type doesn't matter.**
  Measured 2026-12-04 (G-SYNC on, mains, DXGI flip-sequential swap chain on
  the panel, checked before and after each run). "Panel waiting" = in
  blanking when Present returned; with VRR it's 90%+, at a fixed 240 Hz about
  10%:

  | window | panel waiting | returned -> scan start |
  |---|---|---|
  | maximized window, in front, presents back to back | 57/60, 95/100 | 0.8-0.9 ms |
  | maximized window, not in front (`noact`) | 2/60 | 2.3 ms |
  | borderless whole-monitor window + `MarkFullscreenWindow(false)`, in front (`act`) | 55/60 | 0.9 ms |
  | the same, not in front | 6/60 | 2.1 ms |
  | maximized window in front, 50 / 150 ms between presents | 37/40, 31/40 | 1.1 / 0.9 ms |
  | maximized window, 400 ms / 1 s / 7 s between presents (mostly "Composed: Flip") | 16/40, 6/25, 1/12 | 1.7-2.1 ms |

  PresentMon's AllowsTearing column tells: 1 for the foreground window
  (without the tearing flag), 0 otherwise. A first round of this said the
  whole-monitor window gets no VRR: wrong, gpuprobe showed those windows
  without activating them. So no taskbar trick is needed for VRR, and the
  terminal you type in is the foreground window anyway.
- **svanterm's DXGI presenter under G-SYNC, typing** (`tools/latency/vrrtype.ps1`:
  posted keys, the window brought to the front, svanterm's present log
  joined with a `gpuprobe scantrace` of the panel; echo row near the top;
  key -> the scan that shows the echo starts, mean (p50), 2 rounds each,
  computer idle; dev.svant.se echo ~5-6 ms of it):

  | | typing, a key every 120-250 ms | keys 4-5 s apart |
  |---|---|---|
  | composition swapchain (today) | 8.45-8.47 (8.2-8.7) | 9.03-9.05 (9.5) |
  | DXGI with keep-alive (SVPRESENTER=dxgi) | 8.10-8.88 (8.1-8.3) | 6.50-8.44 (6.0-7.0) |
  | DXGI without keep-alive (SVKEEPALIVE=0) | 7.56-7.83 (7.5-8.1) | 9.11-10.53 (8.8-8.9) |
  | DXGI, keep-alive only until direct (SVKEEPALIVE=promote) | 6.59-7.26 (6.1-6.5) | 7.04-7.62 (7.2-7.9) |
  | DXGI, keep-alive every ~10-15 ms (SVKEEPEVERY=8; ~75/s reached) | 8.05-8.75 (8.3-8.4) | 6.74-7.11 (6.4-7.0) |
  | DXGI, keep-alive every 150 ms (SVKEEPEVERY=150) | 7.87-8.10 (7.5) | 7.87-9.65 (8.0) |

  - DXGI hands the echo over ~0.5 ms sooner (key -> present 5.2-5.5 vs
    5.7-5.9 ms).
  - With keep-alive, the window gets on the direct path after ~100 composed
    presents and stays there: echoes "Hardware Composed: Independent Flip",
    AllowsTearing=1. Keys seconds apart, after keep-alive has stopped, get
    VRR: echo -> scan start p50 0.6-1.6 ms.
  - While typing there is no gain. The keep-alive presents (~25-30 a second)
    are under the panel's VRR minimum (~101 Hz), so the panel scans ~150
    times a second on its own: only 12-13% of scans follow one of our
    presents, and echoes wait for those scans (echo -> scan start ~3 ms,
    even with the panel in blanking at the present).
  - Without keep-alive the window never leaves "Composed: Flip" (keep-alive
    also drives the promotion bursts), so there's no VRR at all. Its typing numbers
    count from a 0 ms ready time on a fixed grid, so they are ~0.5 ms optimistic
    against the composition swapchain's.
  - **Echoes alone don't keep the window direct.** With keep-alive only until
    direct, ~28 echoes in a row (5 a second) were direct, then Windows put
    the window back to "Composed: Flip" after ~6 s, in both rounds; the
    promotion burst (150 presents) then mostly failed while typing went on.
    Echoes that were direct reached the scan in p50 6.0-6.1 ms (mean
    6.3-7.1), ~2 ms sooner than today; composed ones 7.4-7.7 ms.
  - **Presents between echoes slow the echoes, at any rate tried below the
    panel's VRR minimum.** Keep-alive at ~75/s (the timer can't go faster
    without a raised timer resolution) or at ~7/s: direct echoes p50 7.5-8.4,
    no better than today. With 150 ms the window was still demoted. Below
    ~101 Hz the panel keeps scanning on its own (cycles p50 6.8-7.4 ms) and
    how the driver times those scans seems to depend on the recent presents:
    not understood.
  - svanterm's test window covers the whole monitor without being maximized
    (IsZoomed false), and it stayed direct over 4-5 s pauses after
    keep-alive stopped, unlike gpuprobe's maximized window (composed after
    0.4-1 s).
- **Refresh rate setting:** pick the fixed 240 Hz, not "Dynamic". Dynamic
  refresh rate (DRR) idles at a low rate and only raises it for inking,
  scrolling and games, which may not include a terminal's frames.
- **G-SYNC / VRR:** with a fixed refresh, a frame waits for the next vblank:
  0-4.17 ms, ~2.1 ms on average at 240 Hz. With VRR the display waits for the
  frame instead, so a frame arriving at an idle screen starts scanning out at
  once (scan-out itself still takes 4.17 ms top to bottom). In the NVIDIA app
  it's "G-SYNC: on, windowed and full screen". Measured above: it reaches a
  DXGI swap chain (~1.3 ms saved on average on mains, ~3.5 ms on battery) but
  not the composition swapchain svanterm uses today, and NVIDIA's profiles
  force it off for Chrome, Edge and several Electron apps. On this OLED
  panel, a refresh rate that swings (~100-240 Hz) may show as flicker in dark
  grays: not measured, worth watching in apps that do get VRR.
  *Seen on the ASUS PG27UCWM (4K 240 Hz OLED, DISPLAY2), mains, 2026-12-05:*
  the Claude app's gray UI flickers to lighter shades while scrolling and
  even with only its thinking animation running. 10 s of PresentMon on
  claude.exe + `gpuprobe scantrace DISPLAY2`: claude.exe presents 31.6/s
  (Independent Flip, sync 0, intervals p10/p50/p90 18.7/32.5/41.9 ms) and
  the panel's cycles swing 4.0-20.7 ms (p50 11.1, 90.8 scans/s; the 20.7 ms
  holds are the panel's ~48 Hz floor). Present -> next scan p90 6.8 ms, which
  a fixed 240 Hz can't produce. So the panel is in VRR under the Claude app
  even though NVIDIA's "Claude Desktop" profile still sets G-SYNC app state
  0x10A879CF = 1. Frame times jumping between ~4 and ~20 ms are the classic
  trigger for OLED VRR flicker. With the monitor's OSD "OLED Anti-Flicker" on
  (an on/off setting on this model), same capture: 225.4 scans/s, cycles
  p10/p50/p90 4.10/4.18/5.01 ms (2216 of 2253 in 4-6 ms, 26 over 8 ms, max
  17.0 ms); present -> next scan p50/p90/max 2.30/4.02/4.20 ms, uniform over
  one 240 Hz cycle. So the setting works on the GPU side: the panel no longer
  follows a ~32 fps app and runs at a fixed 240 Hz (a monitor re-timing
  frames itself would have left the GPU's timing swinging).
  Which frame rates it lets through, mains, Anti-Flicker on
  (`gpuprobe vrrrun DISPLAY2 d3d11-seq-max 6 <how>`, maximized DXGI window):

  | frames/s | panel scans/s | cycle p10/p50/p90 | cycles <4.5 / 4.5-6 / 6-9.5 ms |
  |---|---|---|---|
  | 240 (Present(1)) | 237.0 | 4.09/4.17/4.25 | 1403 / 0 / 18 |
  | 240 | 239.0 | 4.15/4.17/4.18 | 1427 / 0 / 6 |
  | 200 | 225.2 | 4.14/4.19/5.01 | 916 / 426 / 8 |
  | 167 | 221.7 | 4.15/4.22/5.02 | 727 / 598 / 4 |
  | 143 | 217.5 | 4.16/4.73/5.02 | 571 / 731 / 2 |
  | 120 | 226.3 | 4.12/4.18/4.98 | 959 / 392 / 6 |
  | 100 | 225.2 | 4.12/4.20/5.00 | 903 / 437 / 10 |
  | 83 | 209.3 | 4.17/4.97/5.02 | 303 / 951 / 1 |
  | 60 | 223.5 | 4.13/4.18/5.02 | 872 / 461 / 7 |
  | 50 | 222.0 | 4.12/4.23/5.01 | 819 / 501 / 11 |
  | 40 | 221.2 | 4.12/4.26/5.00 | 745 / 576 / 5 |

  So it isn't dead zones by frame rate here: the panel never holds a frame
  longer than ~5.0 ms at any frame rate, i.e. VRR clamped to ~200-240 Hz. A
  frame that arrives within ~0.8 ms after the 4.17 ms point is shown at once;
  otherwise the panel refreshes on its own at 5.0 ms and the frame waits for
  a later scan. Holds that differ by at most 0.8 ms don't flicker. For
  svanterm on this screen, most of VRR's latency gain is gone (not measured
  exactly), like G-SYNC off.
- **"Variable refresh rate" (Windows graphics settings)** and **"Optimizations
  for windowed games"** are for games without VRR support or without flip
  model. They don't matter for svanterm.
- **4K 240 Hz bandwidth:** 4K 240 Hz needs DSC over HDMI 2.1 FRL, and over DP alt
  mode unless the port does DP 2.1 UHBR. Check that the monitor shows up
  under the RTX: `gpuprobe outputs` lists outputs per adapter. A monitor on the
  AMD would mean a cross-adapter copy, ~+145 ms swap chain creation and no
  G-SYNC.

## DXGI + 10 s keep-alive as the default (2026-12-05; removed 2026-12-06)

With the Dell leaving, the plan is the panel (and later the 4K screen) at
240 Hz with G-SYNC on, so the presenter only VRR reaches became the default:
DXGI, keep-alive 10 s after input (KEEP_FOR, was 3 s). The composition
swapchain stays behind `SVPRESENTER=comp`. Before switching, the three
reasons it became the default on 2026-12-01 were measured again under G-SYNC,
DXGI + 10 s (bench SVKEEPFOR=10000) against comp, 2 rounds each, battery
(Wi-Fi at max performance) and mains, with `tools/latency/vrrtype.ps1`
(new: `-Covers 3, 10, 30` puts a repainting window, `gpuprobe occlude`,
in front for that long and switches back, then 4 keys; `-Scenario flood`).
Key → echo scan start, mean, unless noted:

| | battery DXGI | battery comp | mains DXGI | mains comp |
|---|---|---|---|---|
| typing | 10.0 / 10.5 | 12.1 / 12.1 | 8.8 / 8.6 | 8.5 / 8.7 |
| isolated keys (4-5 s apart) | 9.3 / 9.8 | 9.8 / 13.1 | 7.6 / 8.9 | 8.6 / 10.6 |
| first key after a switch back | 9.6 / 9.9 | 11.5 / 16.6 | 8.3 / 6.9 | 9.6 / 10.1 |
| flood, 60 keys | 12.6 / 13.9 | 18.7 / 18.2 | 12.9 / 11.7 | 11.5 / 12.3 |
| flood, echo presented → scan | 2.4 / 2.2 | 7.3 / 7.4 | 2.6 / 2.5 | 2.5 / 2.6 |
| process CPU, idle run (~75 s) | 4.9-5.0 s | 1.1-1.3 s | 3.5-4.1 s | 1.1-1.4 s |
| process CPU, flood run | 14.6-16.0 s | 12.7-13.3 s | 9.6-10.3 s | 8.7-9.1 s |

- **Switch back** (PresentMon per key): after a 3 s or 10 s cover DXGI's
  echoes were direct; after 30 s all four keys were composed, as on
  2026-12-01. They were still no slower than comp's direct echoes (mains
  5.6-9.6 ms vs 9.2-10.4), because comp waits for the fixed grid.
- **Flood tails:** 200 keys x 3 rounds on mains: mean 13.2 / 12.3 / 15.4
  (DXGI) vs 13.2 / 14.3 / 15.6 (comp), p90 16.4-19.0 vs 17.8-20.1, max
  162-197 vs 135-191. The tails are before the app sees the echo: SSH output
  stops for ~100 ms (tmux's `TTY_BLOCK_INTERVAL`: tmux stops writing to a
  client whose output backs up, then redraws) or longer (one 1.6 s gap),
  with the app idle. 2-8 such gaps per DXGI run, 4-6 per comp run. So the
  flood tails aren't the presenter. In the 60-key runs DXGI's `Present1`
  took p50 0.13 ms, a few 3-4 ms calls while typing (comp max 1.6 ms); its
  12-13 ms calls came right when the window was brought to the front.
- **Cost:** CPU. The keep-alive now runs through most typing (~24 presents/s,
  ~1550 per 65 s run), about 2.5 ms of process CPU per present. Battery
  drain not measured. Making a keep-alive present cheaper is open. (Later:
  most of that CPU was the present log's own threads; see below.)

## What the keep-alive costs, and coming back to the front (2026-12-05)

`tools/latency/kacost.ps1`: a test window in front, the keep-alive running
without input (bench SVKEEPALIVE=always), ~25 s a variant. It reads, without
admin, the app's CPU per thread (with the module each thread started in),
CPU package power (`\Energy Meter(rapl_package0_pkg)\Power`, mW), GPU power
(nvidia-smi) and, on battery, the system's (`\Power Meter(power meter (0))\Power`).

- **The present log costs more than the keep-alive.** With SVPRESENTLOG set,
  bench builds run a WaitForVBlank thread and, for DXGI, poll frame
  statistics every 0.5 ms. Every CPU figure from vrrtype runs includes that.
  Measure cost with the log off (kacost's default).
- **Cost of a keep-alive running nonstop** (battery, 10 s, 2 rounds):
  off 0-31 ms app CPU, CPU package 3.43 W, GPU 9.0 W at 185 MHz; on 484-531
  ms (UI thread ~1 ms and NVIDIA's driver thread ~1.3 ms a present, as
  GetThreadTimes charges whole 15.6 ms ticks), package 3.97-4.18 W, GPU
  9.65 W at 231 MHz. So about +0.5-0.7 W CPU package and +0.6 W GPU. Without
  the driver's threading (SVD3D11NOTHREADS=1) the work moves to the UI
  thread at the same power. Comp idle: 0 ms, 3.48 W, 9.2-9.4 W.
- **Per present there is little to trim:** a keep-alive draws no rows and
  presents a 1x1 dirty rect, ~0.28 ms on our side (draw mark → present
  done); the rest is the driver and the GPU waking up.
- **Fewer presents:** the window stays direct at 64 ms between presents
  (SVKEEPEVERY=60: 269/269 Hardware Composed) and is lost at ~81 ms (80: 274
  of 318 composed; 100: demoted and promoted over and over; 150: all
  composed). 48 vs 64 ms showed no power difference, so the 40 ms timer stays.
- **Covered:** with the keep-alive running throughout (bench `always`), a
  window under a full-size one stays on the overlay (2236/2236 presents
  Hardware Composed) and is direct right after a 30 s cover.
- **Minimized:** presents are composed, and promotion fails (then waits
  30 s). Before: after a restore all 4 keys were composed, even after 3 s.

So the keep-alive now also starts when the window comes back to the front
(focus, or restored from minimized): the 10 s run restarts, and the window
presents at the refresh rate until it is direct again, ignoring an earlier
failed promotion; nothing is presented while minimized. Bench SVRETURN=0
turns that off (`vrrtype.ps1 -Present dxgi, dxgi+noreturn -Covers 3, 10, 30
[-Minimize]`). Mains, 2 rounds, 4 keys from 0.5 s after the return:

| Away | Before | Now |
|---|---|---|
| covered 3 s / 10 s | direct | direct |
| covered 30 s | all composed | 1st key composed, the rest direct |
| minimized 3 s | 1st key composed | all direct |
| minimized 10 s / 30 s | all composed | 1st key (once the 2nd) composed |

Windows wants ~100 presents in a row before it promotes: after a 30 s cover
the first key came after 95; after a restore the window was direct 330-560
ms after it. Still open: presenting faster than the refresh rate to promote
sooner (if Windows counts presents), or keeping the keep-alive going while
covered (~1.2 W while it runs; the power test decides).

**Power test** (`kacost.ps1 -Variants none, off, always, off+covered,
always+covered -Seconds 15 -Rounds 3`, ~7 min, laptop left alone; "covered"
= gpuprobe occlude in front, which repaints, so compare covered with
covered). Means of 3 rounds:

| | mains: package / GPU | battery: package / GPU / system |
|---|---|---|
| no test window | 6.92 / 8.27 W | 3.83 / 8.45 / 21.7 W |
| in front, keep-alive off | 6.84 / 9.22 W | 3.49 / 8.76 / 22.1 W |
| in front, keep-alive on | 6.43 / 9.00 W | 4.05 / 9.47 / 23.4 W |
| covered, keep-alive off | 7.00 / 8.68 W | 3.68 / 8.76 / 23.0 W |
| covered, keep-alive on | 7.09 / 9.71 W | 3.84 / 9.24 / 23.8 W |

On mains the keep-alive is lost in the noise in front (the CPU idles at
~6.9 W there) and ~+1 W GPU while covered (8.8-10.5 W by round).
On battery it costs +1.3 W system in front (+0.56 package, +0.71 GPU) and
+0.8 W covered: ~6% of the ~22 W this machine draws idle in Ultimate mode.
Temperatures didn't move, but 15 s blocks are too short for heat.

## Getting back on the overlay sooner, and when Windows refuses (2026-12-05)

Battery, minimize returns unless said (`vrrtype.ps1 -Typing 0 -Isolated 0
-Covers 3, 10 -Minimize -PresentMon ... [-Diag]`, PresentMon's first
"Hardware Composed" present after the app's `back` mark):

- **Windows counts presents, not time.** Direct after ~60-66 presents in
  a row (3 s away) or ~100-109 (10 s or more), at any pace from 2.7 to 5 ms
  apart; not within 1.5 s at 1.7 ms or at 21 ms. Presents may come faster
  than the panel's refresh (2.7 ms on the 103 Hz battery panel).
- **So promotion presents every 2 ms** (PROMOTE_GAP; they come every ~2.75
  ms): direct 0.21-0.26 s after a 3 s minimize and 0.34-0.37 s after 10 s
  (24 + 24 returns over three runs, one exception below), instead of
  0.37-0.65 s at the refresh rate.
- **No keep-alive while another window has the keyboard** (bench
  SVKEEPBEHIND=1 keeps it): promotion on coming back is fast enough that
  the plane doesn't need holding behind someone else's window.
- **The whole burst goes out on coming back** (PROMOTE_SURE, 120 presents,
  bench SVPROMOTESURE=0): right after a 3 s cover `direct()` read true after
  one present and the first keys were composed (2 of 2 rounds). With and
  without it, 16/16 returns promoted in the same run, at the same times.
- **Windows sometimes refuses.** In two runs, many returns went 150-175
  presents without promotion: 4 of 8 minimize returns in one, 4 of 4
  minimize and 1 of 6 cover returns in the other. Those windows
  went direct on their own later with the keep-alive running: ~4 s (228-235
  presents) after a minimize, ~2.1 s (175-181) after a 3 s cover. The other
  three runs since had none in 48 returns. Nothing was stacked above
  the window. The Claude app, maximized behind, presented 0-3 frames in the
  600 ms after a return, refused or not. DWM composed about as often in
  both. Not explained; a 500-present burst (bench SVPROMOTEN) couldn't be
  tested because that run had no refusals.
- **The echo wait doesn't cost the plane.** Keep-alive and promotion
  presents wait up to ECHO_WINDOW (100 ms) for an echo on its way. Keys that
  draw nothing (`-Scenario silent`) left 57-60 gaps over 80 ms per window,
  and 100% of presents stayed direct. Capping the wait at 50 ms (2-3 gaps)
  changed nothing, so it wasn't kept. Single ~100 ms gaps are fine; only a
  steady pace slower than ~80 ms loses the plane (see above).
- **Once direct, half the burst's presents find no free buffer.** The bench
  `keep-notready` mark: ~100-125 per window, nearly all after the window went
  direct, where the swap chain holds a buffer until scanout. Our count
  treats them as presents (which is why `presents until promoted` reads
  ~80 where PresentMon counts ~63). Harmless as far as measured.
- **Seen once, unexplained:** after a restore, 433 ms without a single
  present or log mark (the swap chain wasn't stuck: the frame before was
  displayed 14 ms later); direct after 1.0 s. Not seen again in 16 returns
  with the `keep-notready` / `keep-dirty` marks in place.

## Sharing the overlay with another app (2026-12-05)

`tools/latency/frontback.ps1`: two test windows on the panel, battery.
A is "the other app": in front, presenting ~21/s (flip model, like the
Claude app's Chromium). B is the terminal, behind it or switched to.

- **Only one window gets the overlay, and it's the one that keeps
  presenting, not the one in front.** With B presenting behind (the
  keep-alive running unfocused), A in front had 0/315 presents on an
  overlay and the hidden B 315/315 (2 rounds). With B silent behind (as
  shipped since 7c0a78d) or absent, A had 100%.
- **The last holder keeps it ~3 s after its last present.** Switching from
  A (which presented until it lost the keyboard) to B: B's 150-present burst
  got nothing, and B went on the overlay 2.97-3.23 s after coming to the
  front, all 6 switches, carried there by its keep-alive. Switching back to
  A after B had been silent for ~10 s: A was direct after 0.33-0.41 s (or
  at once, 14 ms). Before that, switches every 3 s kept both windows
  composed for many seconds.
- So this is likely the "Windows sometimes refuses" above: the Claude app
  (behind the test windows, presenting while it streams) sometimes held the
  plane. In daily use: coming to svanterm from an app that just presented on
  the overlay, the first ~3 s of echoes are composed; that app keeps the
  plane for as long as it keeps presenting behind.
- **A whole-monitor window doesn't share; it hogs.** B as a borderless window
  over the whole monitor (bench SVWHOLE=1, or =mark: taskbar kept on top)
  still uses the overlay ("Hardware Composed: Independent Flip", not the
  primary plane), and keeps it while silent behind: A in front had 0/105
  presents on an overlay (4 runs, both kinds) and never got it back after
  a switch. B coming to the front was direct after 46-54 ms. So it would
  win every switch and leave the Claude app composed all the time.
  Maximized, as today, the two take turns.

## Back to the composition swapchain; DXGI removed (2026-12-06)

The 10 s keep-alive was there for the battery: on the 103 Hz grid a direct
echo waited 15-37 ms for the panel to switch to VRR once presents had
stopped. With the decoder held (src/videohold.rs, above) the panel stays at
240 Hz on battery, and that reason is gone. Measured with the decoder held,
G-SYNC on, battery: the panel follows a 143 fps app; echo presented -> scan
mean 1.17 ms (p50 0.77) through DXGI vs 2.17 ms through the composition
swapchain, so DXGI's lead under G-SYNC is ~1 ms, as on mains. Without its
keep-alive DXGI falls off the direct path after ~80 ms idle and is never
better than the composition swapchain; with it, it needs keep-alive presents,
promotion bursts, promotion on coming back to the front and a GPU wake per
key. So the composition swapchain is the only presenter again, and the DXGI
presenter was removed with all of those aids (bench knobs SVPRESENTER,
SVKEEPALIVE, SVKEEPEVERY, SVKEEPFOR, SVKEEPBEHIND, SVPROMOTE*, SVRETURN,
SVKICK, SVBENCHKICK, SVD3D11NOTHREADS; tools kacost.ps1 and frontback.ps1),
and with them the WARP renderer, which could only present through DXGI
(the composition swapchain on WARP: E_NOTIMPL). They're in git history
before that commit. Where the composition swapchain can't show a window
directly, and after three GPU losses in a row, GDI draws.
Checked after the removal: `--bench-features` 0 comparisons differ; SVLOSE
(lost every 3 s): made again twice, GDI on the third, the window kept
changing throughout; `ab.ps1 -Post`, 3 rounds x 40 keys, the commit before
with SVPRESENTER=comp vs after: mean 14.2 / 14.0 / 13.5 vs 14.7 / 14.9 /
12.8 ms key -> captured echo (the probe captures every ~5 ms), 1-2% of a
core either way.

## What svanterm already does for latency

D3D11 + the composition swapchain on an overlay plane (independent flip;
no VRR: G-SYNC only reaches DXGI swap chains here; from 2026-12-05 to
2026-12-06 a DXGI swap chain with keep-alive, see above), the panel held at
240 Hz on battery by a video decoder, echo drawn as soon as it arrives (the frame cap at the mode's refresh rate only
applies to floods), partial redraw, GPU init off the UI thread. Earlier measurements on the
panel at 240 Hz: keypress->screen mean ~8.7 ms, frame->screen ~2.3-2.6 ms;
4K GPU frames 0.4 ms typing, ~1.9 ms dense, so 240 Hz at 4K has headroom.

## What's left to do, in order

Done 2026-12-04: the panel on mains and battery, G-SYNC on and off for the
composition swapchain and DXGI (the 2x2 grid), NVIDIA's per-app profiles.
How to measure VRR here: `tools/gpuprobe/tearscan.ps1 -Variants comp-max,
d3d11-seq-max` then `python tools/gpuprobe/scanafter.py <tearscan .txt>`.
Don't use `gpuprobe vblank` (synthetic under VRR) or `vrrprobe.ps1`
(PresentMon's programmed flip times) to judge VRR.

1. **G-SYNC is on as the daily setting** (decided 2026-12-04, also for the
   video player): watch for OLED flicker in apps that get VRR (VS Code,
   Brave, games).
2. **A VRR presenter for svanterm:** the DXGI presenter (SVPRESENTER=dxgi;
   removed 2026-12-06, see above); the window must be in front (it is while typing). Measured
   above: it gets VRR for keys seconds apart (~2.5 ms sooner than today) but
   not while typing, because keep-alive presents put the panel into frame
   doubling. Tried (2026-12-04, table above): keep-alive only until direct
   (direct echoes ~2 ms sooner, but Windows demotes the window after ~6 s
   of echoes alone), and keep-alive every ~10-15 ms or 150 ms (no gain).
   Not solved: keeping a DXGI swap chain direct without presents that
   disturb VRR. (Later the same day: DXGI with a 10 s keep-alive measured at
   least as fast as the composition swapchain on battery and mains, and it
   is the default since 2026-12-05; see the section above.)
   From the probe: changed rows drawn 3.4 vs 5.2 ms on average with VRR
   (bottom rows 4.6 vs 6.5). The same window with guarded tearing instead
   (G-SYNC off) gets 3.1-4.0 ms, at the cost of the guard's rare cuts.
   Tried too: `IPresentationManager::SetPreferredPresentDuration` on the
   composition swapchain (gpuprobe `tearscan ... comp-max-dur<us>`, 150
   samples each, G-SYNC on, mains): accepted (S_OK) with 4167, 10000 and
   20000 us, but nothing changed. The panel stayed on fixed 4.17 ms cycles
   (p10-p90 4.13-4.20) and was waiting at 13-14 of 150 presents, the same
   as without the hint (11/150), while the DXGI control in the same run had
   VRR (145/150, cycles 4.3-7.3 ms). So the composition swapchain gets no
   VRR on this machine, hint or not.
   Why the window is demoted: DWM has a minimum frame rate for keeping a
   swap chain on an overlay plane. Microsoft documents a switch for it
   ([DWM registry values](https://learn.microsoft.com/en-us/windows/win32/dwm/registry-values)):
   `HKLM\Software\Microsoft\Windows\Dwm` `OverlayMinFPS` (DWORD) = 0
   "disables its minimum frame rate requirement for assigning DirectX swap
   chains to overlay planes" (Windows 11; "may be modified or removed").
   The default rate isn't documented; community posts say ~20 fps, which
   fits what we saw: 25-30 presents/s stayed direct, 5-12/s were demoted
   after a few seconds. Tested 2026-12-04: set to 0 (DWORD, read back),
   rebooted, mains, G-SYNC on, `vrrtype.ps1 -Present dxgi+promote, dxgi
   -Rounds 2`. No change. Typing at ~5 echoes/s, the window was direct
   for 4.9 and 5.1 s after promotion, then composed. About 2 s later it came
   back to direct on its own at the same rate, then dropped again. Isolated keys after
   that were composed (11 of 12) and re-promotion failed again. Normal
   keep-alive (dxgi) was unchanged: typing 8.15-8.16, isolated 6.8-7.1 ms.
   So on build 26300 either the value is ignored or the demotion is not
   this frame-rate minimum. Direct echoes in the run (46 of 60) were p50
   6.0 ms, the same ~2 ms gain as before, so the gain is there if the
   window could stay direct.
   Why presents between echoes cost: below the panel's minimum the driver
   repeats frames on its own (LFC) and, per Blur Busters, starts the
   repeats early so a new frame can still be shown in time; it times them
   from the recent frame intervals, so keep-alives shape when the panel is
   busy. Not documented by NVIDIA.
   Left: all of this again on the 4K screen, whose VRR range will differ
   from this panel's ~101-240 Hz.
3. **When the 4K 240 Hz screen arrives:**
   - Check the monitor is on the RTX (`gpuprobe outputs`); with G-SYNC off,
     `gpuprobe vblank DISPLAY2` should say ~4.17 ms.
   - Check PresentMon shows a maximized svanterm on "Hardware Composed:
     Independent Flip" there, and rerun the tearscan grid on it.
   - Run the typing runs (`screen.ps1`) on both screens.
   - With two 240 Hz screens, DWM no longer runs at the panel's rate while the
     terminal is on a 60 Hz screen. That limitation is gone.
4. **HDR:** the overlay plane worked with HDR on today. If HDR is ever turned
   off, or a different monitor gets HDR, check the plane again with PresentMon.

## Sources

- Microsoft: [DXGI flip model and DirectFlip/MPO](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/for-best-performance--use-dxgi-flip-model),
  [composition swapchain](https://learn.microsoft.com/en-us/windows/win32/comp_swapchain/comp-swapchain),
  [VRR displays](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/variable-refresh-rate-displays),
  [dynamic refresh rate](https://devblogs.microsoft.com/directx/dynamic-refresh-rate/),
  [OS VRR toggle](https://devblogs.microsoft.com/directx/os-variable-refresh-rate/).
- NVIDIA: [swap chain advice](https://developer.nvidia.com/blog/advanced-api-performance-swap-chains/),
  MPO support note (KB 5157: Blackwell supports MPO on all monitors from R610).
- [PresentMon columns](https://github.com/GameTechDev/PresentMon/blob/main/README-ConsoleApplication.md),
  [Blur Busters G-SYNC 101](https://www.blurbusters.com/gsync/gsync101-input-lag-tests-and-settings/10),
  [ASUS GA605 spec](https://rog.asus.com/laptops/rog-zephyrus/rog-zephyrus-g16-2025-ga605/spec/).
