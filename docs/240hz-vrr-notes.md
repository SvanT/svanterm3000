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
  all of them except the composition swapchain need a DXGI swap chain in
  a whole-monitor window.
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
- **Rendering under the taskbar:** not needed for the overlay plane itself,
  which works in a plain maximized window with the taskbar on top. But VRR
  only reaches a DXGI swap chain (above), and a maximized DXGI window falls
  back to composition after pauses; a borderless window over the whole
  monitor with `MarkFullscreenWindow(false)` kept DXGI direct (taskbar still
  on top, grid in the work area). So with G-SYNC, the whole-monitor window
  becomes the way to get VRR robustly (docs/tearing-experiment.md has the
  window-handling cost).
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
- **"Variable refresh rate" (Windows graphics settings)** and **"Optimizations
  for windowed games"** are for games without VRR support or without flip
  model. They don't matter for svanterm.
- **4K 240 Hz bandwidth:** 4K 240 Hz needs DSC over HDMI 2.1 FRL, and over DP alt
  mode unless the port does DP 2.1 UHBR. Check that the monitor shows up
  under the RTX: `gpuprobe outputs` lists outputs per adapter. A monitor on the
  AMD would mean a cross-adapter copy, ~+145 ms swap chain creation and no
  G-SYNC.

## What svanterm already does for latency

D3D11 + composition swapchain on an overlay plane (no keep-alive needed),
echo drawn as soon as it arrives (the frame cap at the mode's refresh rate only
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
2. **A VRR presenter for svanterm:** a DXGI flip swap chain in a
   borderless window over the whole monitor, `MarkFullscreenWindow(false)` so
   the taskbar stays on top, the grid in the work area, own handling of
   title/snapping/restore (docs/tearing-experiment.md). Echoes already
   present at once; keep the flood cap at the max refresh. Check with
   tearscan that the panel waits for our frames, that the window stays direct
   after pauses, and typing runs (`tools/latency/screen.ps1`) G-SYNC on/off.
   Gain over today, measured: changed rows drawn 3.4 vs 5.2 ms on average
   (bottom rows 4.6 vs 6.5). The same window with guarded tearing instead
   (G-SYNC off) gets 3.1-4.0 ms, at the cost of the guard's rare cuts.
   Also untested: `IPresentationManager::SetPreferredPresentDuration`, the
   composition swapchain's present-duration hint, in case it brings VRR
   to the current path.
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
