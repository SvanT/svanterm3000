# Tearing presents for small updates: experiment (2026-12-02)

Idea: a 60 Hz screen draws top to bottom over 16.7 ms, so a change near the
bottom (Claude Code's prompt) appears up to a frame after the vblank it was
presented for. A tearing present switches buffers as soon as the frame is
ready: a changed row is drawn when the scan next reaches it, without waiting
for the vblank first. A tear is visible only where the old and new frames
differ, so tearing must never land inside a changed row: a guard reads the
scanline (D3DKMTGetScanLine) at the Present call and presents normally when
a changed row starts within the next 2 ms of scanlines. Big updates (scrolls,
redraws) would always present normally.

## Probe

`gpuprobe tearscan <monitor> <variant> [samples]` (tools/gpuprobe/src/lat.rs):
a thread polls the scanline with QPC times; each sample changes a 40-row
full-width band at a random moment of the refresh and presents it (with
`DXGI_PRESENT_ALLOW_TEARING` for `tear` variants); PresentMon 2.6
(`--qpc_time`) gives the time of each flip and the present mode.
`tools/gpuprobe/tearscan.ps1` runs both; `tearscan.py` joins them: the
scanline at the flip, whether it fell inside the band (a cut), and when
the band was drawn (the scan reaching it
with the new frame), against the same frame held to the next vblank as a
normal present is. Notes: the scanline counter runs through the blanking
first (picture row 0 = scanline 59 on the 4K, 18 on the panel); for normal
presents on an overlay PresentMon's time is when the flip was programmed,
not the vblank, hence the held-frame comparison.

## Results

DXGI flip-sequential swap chain, `ALLOW_TEARING`, 200 samples unless noted.

| | 4K 60 Hz, maximized (taskbar) | 4K, whole-screen + `MarkFullscreenWindow(FALSE)` | panel 240 Hz, maximized |
|---|---|---|---|
| present mode | Hardware Composed: Independent Flip, tearing | same | Hardware: Independent Flip, tearing |
| Present returned -> flip | p50 0.94, p99 1.40, max 2.88 ms | p50 0.95, p99 1.37, max 1.70 ms | p50 0.59, p99 1.25 ms |
| flips inside the band, no guard | 6 of 198 | 6 of 198 | 4 of 198 |
| with a 2 ms guard | 27 normal presents, 0 cuts | 22 normal, 0 cuts | 102 normal, 0 cuts |
| band drawn, mean: held to vblank / guarded tearing | 17.3 / 10.5 ms | 17.1 / 10.0 ms | 5.0 / 4.1 ms |
| band in the bottom third | 22.3 / 10.7 ms | 23.1 / 9.7 ms | 6.1 / 4.2 ms |

After 7 s without presents (6 samples, 4 matched): the maximized DXGI
window is composed (no tearing, as known: why the app uses the composition
swapchain), the whole-screen window still tears directly on both screens
(4K: Hardware Composed: Independent Flip, tearing; flip 0.74-1.2 ms).

The composition swapchain API (presentation.h) has no tearing: no present
flag, and the surface has nothing for it.

## What it would take in the app

- Maximized = a borderless window covering the whole monitor, marked not
  fullscreen (the taskbar stays on top), the grid sized to the work area
  (nothing under the taskbar), with its own handling of what the frame did
  (title, Win+arrow, snapping, restore).
- A DXGI presenter with `ALLOW_TEARING` for that window: small updates torn
  behind the scanline guard, everything else presented normally. Restored
  windows keep the composition swapchain.
- Unverified: whether the flip PresentMon reports is when the scan really
  switches (a 240 fps phone video of the screen would show cut characters),
  covered windows and switching back, and the cost in power.

Expected: keypress to the prompt row drawn on the 4K ~6.5 ms (network and
app) + 23 ms -> + 10 ms.

## Not pursued for now

A 240 Hz screen draws top to bottom in 4.17 ms, so most of the gain comes
with the refresh rate itself: on the 240 Hz panel the changed band was drawn
5.0 ms (normal) vs 4.1 ms (guarded tearing) after the call, bottom third
6.1 vs 4.2. With a 240 Hz 4K screen planned, a borderless whole-screen
window with its own window handling isn't worth ~1-2 ms.

Variable refresh rate would give about the same without tearing: an idle
screen starts drawing a new frame as soon as it arrives. In a window it
needs the same thing as tearing (a DXGI swap chain with `ALLOW_TEARING`,
shown directly), so these findings carry over: the maximized DXGI window
loses the direct path after a pause, the whole-screen one kept it. To check
whether VRR reaches a window here, run tearscan on a VRR screen: frames
would then start right after their flips (the scanline trace's blanking
stretches between rare presents).
