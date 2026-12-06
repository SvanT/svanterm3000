# GPU renderer in the real app: plan

(Since written: D3D12, Vulkan and OpenGL removed 2026-12-02; the DXGI swap
chain, its keep-alive and WARP removed 2026-12-06. Today: D3D11 through the
composition swapchain, GDI as the fallback; see README "Renderer".)

Today the installed app draws with GDI: rows are rendered on the CPU into a
buffer and copied to the window, and the compositor (DWM) shows them. Bench
builds have a GPU renderer (`src/gpu/`): the CPU sends only what each cell
holds, and one pass on the GPU draws every pixel, pixel-exact against the
CPU renderer. This plan makes that renderer the default, on D3D12, with
D3D11 behind the same interface and GDI as the last fallback.

**Why** (measured 2026-12-01 on the 240 Hz laptop panel, NVIDIA, overlays
enabled; `tools/latency/screen.ps1`, `--bench-render`, `tools/gpuprobe`):

- **Keypresses reach the screen sooner.** A swap chain is shown straight on
  the screen (a hardware overlay) rather than composed by DWM, a frame
  sooner. Keypress to scan-out, idle echo pane, mean of two rounds: GDI
  11.25-11.27 ms, D3D12 7.99-8.53 ms, D3D11 8.39-8.90 ms; worst case ~14.8
  ms for GDI, ~11 ms for both GPU paths. Typing beside a flood: GDI
  13.3-18.2 ms, D3D12 11.4-12.2 ms, D3D11 10.5-12.8 ms, and frame to screen
  within one refresh (4.17 ms) on the GPU paths.
- **4K at 240 Hz fits.** A full 4K redraw of dense text takes ~1.7 ms on
  D3D12 (~1.9 ms on D3D11) against GDI's ~4 ms of CPU, and typing ~0.36 ms
  (frames 9 ms apart, so the GPU starts cold).
- **No tearing.** Each frame is shown whole (0 torn frames in tear.ps1;
  GDI tears 1-2 times per 60 background switches).
- **A third of the CPU in floods** (26-33% against GDI's 70-82% of a core).

**Why D3D12, with D3D11 kept:** with the cells in an upload heap and the
swap chain limited to one queued frame (it allowed three, which caused
96-225 ms stalls under a flood), D3D12 draws 10-14% faster than D3D11 at 4K
in every bench scenario and matches it on keypress latency: it hands a
frame over ~0.3-0.5 ms later (its explicit submit) but the frame reaches
the screen as soon or sooner. D3D11 stays behind the same interface: less
code, a little faster to start (~65 ms) and leaner (~75 MB less), and the
fallback when D3D12 can't start. Vulkan stalled 25-80 ms at idle and has no
screen timestamps on NVIDIA's present path. OpenGL is on par with full-redraw Vulkan. Direct2D,
Skia and Vello draw the same screen slower (2.35 / 6.2 / 5.6 ms dense at 4K)
and can't match today's pixels. Those backends stay in bench builds for
comparison.

## What moves out of bench builds

- `src/gpu/mod.rs` (the grid: cells, glyph atlas, blend tables, partial
  redraw), `src/gpu/d3d12.rs`, `src/gpu/d3d11.rs` and `src/gpu/grid.hlsl`.
- In `render.rs`: `draw_gpu`, the GPU fields, `kick`, `direct`,
  `keep_alive`, `ready`.
- In `main.rs`: the keep-alive timer, the refresh-rate presents that get the
  window onto an overlay (`PROMOTE_PRESENTS`), `echo_pending`, the GPU wake
  on keydown, and postponing a draw when no buffer is free.
- What stays bench-only: Vulkan, OpenGL, `presentlog.rs`, the sampler,
  `SVBENCHGAP`/`SVBENCHKICK` and the measuring marks.

## Steps

### 0. Commit what's done

The measuring tools (`gpuprobe lat`/`promote`, `screen.ps1`, `text2d`), the
bench backends, and the two fixes already in the real app (the hold timer
that stays armed across tmux redraws; the idle-time glyph warm-up), as
separate commits.

### 1. Gaps to measure first

- ~~**The 60 Hz 4K screen**~~ (DISPLAY2), measured 2026-12-01: the swap
  chain is shown directly there too (DXGI statistics for every frame,
  drawn -> screen ~10 ms, about half a 60 Hz frame), but typing is no
  faster than GDI: keypress -> screen mean GDI 15.7-17.3 ms (estimated),
  D3D12 16.1-16.7, D3D11 15.1-16.5, 20-26 of 30 echoes direct. DWM composes
  at the 240 Hz panel's rhythm even for the 60 Hz screen, so composing
  costs GDI at most ~4 ms there, not a 60 Hz frame, and that's within the
  noise. On a 60 Hz screen the GPU renderer brings tear-free frames and
  less CPU, not latency. (With the panel off or at 60 Hz, DWM would run at
  60 Hz and composing would cost a whole 16.7 ms frame: untested.)
- **Hybrid GPU mode** (not Ultimate): the panel is then driven by the AMD
  860M. Overlays, frame times and promotion there. The user switches modes;
  deferred (2026-12-01). Until measured, the renderer just uses the GPU
  that drives the window's monitor (`adapter_for`).
- ~~**A window with a redirection bitmap.**~~ Measured 2026-12-01
  (`gpuprobe lat ...-redir`, `gpuprobe handoff`): keeping the bitmap
  doesn't cost the direct path (240 of 240 frames direct, drawn to screen
  2.84-2.96 ms either way), and GDI can draw a window's first frames before
  a swap chain takes over. The reverse doesn't work: once a window has
  shown a swap chain, GDI never shows on it again, even with the swap chain
  and device released, a forced repaint, a frame change or a resize. So
  GDI is a startup choice only; a lost device is handled inside the GPU
  path (step 3).
- **Remote Desktop.** Not testable from this machine: detect it
  (`SM_REMOTESESSION`) at startup and use GDI.

### 2. Make the renderer a runtime choice

Done 2026-12-01 except one device for all windows (moved to step 3): the
real build has D3D12 and D3D11 (`SVRENDERER=d3d12|d3d11`; GDI stays the
default until step 6), the shader is compiled at build time (fxc.exe;
D3DCompile at startup only without it), windows keep their GDI surface, and
the GPU renderer is made on a `gpu init` thread while GDI draws: first frame
3-4 ms after the renderer is created, GPU ready at ~170 ms (D3D11) / ~230 ms
(D3D12), every GPU frame shown directly, pixel-exact. The first-glyphs stall
is gone (the warm-up now runs while the GPU starts): in floods no draw makes
new glyphs, slowest draw 3.6-5.5 ms (was 9-11).

- One build: D3D12 by default, D3D11 when D3D12 can't start, GDI when
  neither can, in Remote Desktop, or when asked (`SVRENDERER=d3d11|gdi` for
  testing; a config switch if the user wants one).
- **Start the GPU off the UI thread.** Creating the device takes ~160 ms
  (D3D11) to ~230 ms (D3D12); do it on a thread started at process start
  while the UI thread makes the window and warms the glyph cache (today the
  warm-up finishes only after the first output on the GPU paths: one
  6-14 ms first-glyphs stall per session). Until it's ready, GDI draws
  (the window keeps its redirection bitmap for that); then the swap chain,
  created on the UI thread, takes over for good.
- **Compile the shader at build time** (`build.rs`), not with D3DCompile at
  startup.
- **One device for all windows** (each window keeps its own swap chain and
  cells): a device and atlas per window would add ~17 MB + the atlas each.

### 3. Robustness

Done 2026-12-01 except one device for all windows (deferred: memory only):
- **Lost device:** a backend notices it (Present's error, or the device's
  removed reason) and the renderer makes a new one for the same window on
  the init thread, drawing nothing meanwhile (GDI can't); a device that
  comes back already removed (D3D12 hands out one device per GPU while the
  old one is still referenced) is tried again 100 ms later, up to 5 times.
  After three losses within 30 s of each other: D3D11 on the CPU (WARP,
  pixel-exact but ~61-67 ms a full panel frame, ~10 ms typing). Tested with
  SVLOSE (bench: D3D12 really removes its device, D3D11 only says so): new
  device after ~280 ms (D3D12) / ~30 ms (D3D11), WARP after the third loss.
  Refresh-rate presents that don't get the window onto an overlay (WARP,
  or a screen without one) aren't tried again for 30 s (they ran on and on).
- **Atlas, layers or blend tables ⅞ full:** cleared and everything drawn
  again (before: glyphs drawn without pixels, colors past 1024 without
  their blend table). Pixel-exact through 1657 forced resets
  (SVATLASLIMIT, bench); no reset at the normal limits in the bench.
- **Another GPU's monitor:** on a monitor change the renderer compares the
  monitor's GPU with its device's and makes itself again there if they
  differ. Untested (both screens are on the NVIDIA GPU here); the check
  reports "same GPU" at takeover (bench log line `G`).
- **Resize, maximize, restore, 20 quick resizes:** text shown after each,
  no errors, ~91% of presents shown directly. DPI changes are untested
  (both screens use the same scale).
- **Memory** (private, ~1700x1070 window, ticking): GDI 39 MB, D3D11 146
  MB, D3D12 223 MB.

- **One device for all windows** (from step 2): each window has its own
  device and glyph atlas today (D3D12 ~93 MB, D3D11 ~17 MB, plus the atlas,
  per window). Share the device, queue and glyph atlas; keep a swap chain and
  cells per window.
  2026-12-02, measured first (panel, a window filling the work area, GPU
  Process Memory counters): each D3D11 window held 127 MB of GPU memory,
  of which 64 MB was the 4096x4096 atlas allocated in full, ~47 MB the
  three composition buffers and ~13 MB the device itself. The atlas now
  starts 4096x256 (4 MB) and doubles in height when a glyph doesn't fit
  (a GPU copy; glyphs keep their places), back to 256 rows on a reset;
  `--bench-features` and `--bench-render` stayed pixel-exact, also from 8
  rows (grown 8, 16, 32: their screens fit in 32 rows). Private memory: one
  window 140 -> 82 MB, each further window +101 -> +43 MB (GPU memory 127
  -> 67 MB).
  Then one device for all windows on a GPU (d3d11::Device; each window
  keeps its presenter, cells, atlas and blend tables on it): a window made
  while another holds a working device for its monitor's GPU builds its
  renderer on that one, on the window thread, instead of a new device on
  the init thread. Measured: private memory per further window +43 -> +14.5
  MB (the driver's own memory per device is most of it), working set +20
  -> +1.3 MB, GPU memory +67 -> +56 MB; the window's GPU renderer takes
  over 6 ms after it's started instead of ~180 ms. A lost device is lost
  for all its windows (bench SVLOSE marks the shared device gone): each
  makes a new device as before, and two windows recovering at once make
  one each (shared again from the next window made). Tested with two
  windows losing it three times (each made a new device twice, then went
  back to GDI) and a second window drawn directly (131 of 143 presents).
  Bench `SVSHAREDEVICE=0` makes a device per window, to compare.
  Two composition buffers instead of three (bench `SVCOMPBUFS=2`) would
  save one buffer per window (16 MB on the panel, 32 MB at 4K) and stay
  pixel-exact, but a frame drawn while the last one waits for the screen
  must wait for a buffer: `--bench-render` frames took ~4 ms instead of
  ~1.2-2 (a 240 Hz refresh), and keypress-to-screen on the panel (2 x 40
  samples each) was the same typing idle (mean 8.9/8.5 vs 9.1/8.4 ms) but
  ~1 ms worse beside a flood (11.5/11.2 vs 10.9/9.7 ms; the handed-over
  frame 9.2/8.6 vs 8.8/7.8). At 60 Hz a wait is 4x as long. Kept at three.
- **Device lost** (driver update, TDR, GPU switch): `Present` returns
  `DXGI_ERROR_DEVICE_REMOVED`; recreate the device on the same window, and
  if no GPU device can be made, use D3D11's software rasterizer (WARP)
  through the same swap chain: GDI can't draw on a window that has had a
  swap chain.
- **Window moves to a monitor on another GPU** (hybrid mode): recreate on
  the new adapter (`adapter_for`), or accept the cross-adapter copy.
- **Atlas full:** today a glyph that doesn't fit is drawn without its
  pixels. Start smaller (2048², 16 MB instead of 64 MB) and grow; when full
  at the maximum, clear it and re-upload glyphs as they're drawn.
- **Resize, maximize, DPI change, ClearType setting change:** check for
  black or stretched frames while dragging, and that `fonts_changed`
  resets the atlas.
- **Memory:** measure idle and after floods against GDI; give back large
  upload buffers after a while, as GDI's renderer does (`trim`).

### 4. Correctness

Done 2026-12-01. `--bench-features` (bench builds) draws 13 screens (color
emoji, ZWJ sequences, skin tones, flags and combining marks; wide CJK
including at the last column; box drawing, shades and braille across a
scroll that changes their row parity; bold, italic, dim, single, double and
curly underline, colored underline, strikethrough, inverse, hidden, 256 and
truecolor, erased-cell backgrounds; wide symbols and powerline glyphs; 1500
truecolor foregrounds, past the blend tables; block, underline, bar, hidden
and unfocused cursors; selection; link hover) in full and after two
incremental changes each, comparing the frame the window got with a full
CPU redraw, with the system's text rendering and forced grayscale,
ClearType RGB and ClearType BGR: 0 pixels differ in all 156 comparisons on
D3D12, D3D11, WARP and GDI. (A focus change draws everything again, as the
app does.) Fixed behaviours from `git log` on the GPU path: the echo drawn
at once and one draw per refresh (typing and flood runs), synchronized
updates held (flood runs), shaped graphemes, emoji widths, box drawing,
ClearType, wide-symbol overflow, erased backgrounds, link hover, selection
and focus (the screens above), several windows on one connection (two GPU
windows: both draw, ~90% of presents direct, D3D12 371 MB / D3D11 246 MB
private for the pair), and whole frames (tear.ps1: 0 torn in 48 switches on
D3D12, D3D11 and GDI). Untested: DPI changes (both screens share a scale).

- Extend `--bench-render` with screens that check every feature against the
  CPU renderer, pixel for pixel, on the presented frame: color emoji and
  ZWJ sequences, box drawing and shades, wide CJK, bold, underline and
  strikethrough, every cursor style and the unfocused hollow cursor,
  selection, link hover underline, ClearType and grayscale, BGR panels.
- Go through the fixed behaviours in `git log` (the polish-don't-revert
  rule) and check each on the GPU path: echo drawn at once, paced drawing,
  synchronized-update holds, one-batch presents (no half-drawn frames),
  shaped graphemes, per-monitor ClearType, DPI changes, box drawing like
  xterm.js, erased-cell backgrounds, wide-symbol overflow, link hover.
- Tear test (`tear.ps1`) on both monitors.

### 5. Latency and power

Done 2026-12-01, on the 240 Hz panel (the 60 Hz 4K screen gains nothing:
DWM composes at the panel's rhythm). Keypress to screen (`screen.ps1`, 2
rounds of 40, mean ms):

| | idle | flood | frame -> screen |
|---|---|---|---|
| GDI | 11.0 / 12.0 | 14.2 / 16.3 | 4.5-5.7 |
| D3D12 | 9.0 / 8.7 | 15.1 / 13.8 | 2.3-2.9 |
| D3D11 | 9.3 / 9.2 | 12.1 / 14.2 | 2.8-3.1 |

Every GPU echo was shown directly. The renderer's own part (frame handed
over -> scan-out) is ~2.5 ms shorter on the GPU in every run; the flood
totals vary with when the echo arrives in the flood (no slow draws, ~240
frames/s in all). Keys posted to a test window 5 times a second for 10 s
(`PostMessage`, no focus): at rest a window presents nothing (1 present in
6 s), presents stop 2.8 s after the last key; typing costs 345-350 presents
against GDI's 50 draws, 0.5-0.8 s CPU against 0.08 s, and ~+1 W on the GPU
(16.1-16.6 against 15.3-15.5 W): the keep-alive. Startup: GDI's first frame
at ~45 ms in all three, the GPU takes over at ~220 ms (D3D11) / ~290 ms
(D3D12). Private memory: GDI 24, D3D11 144, D3D12 222 MB.

- Keypress to screen (`screen.ps1`), idle and flood, GDI against the new
  default, on both monitors.
- **Keep-alive cost:** while typing the app presents an unchanged frame
  every ~47 ms (for 3 s after a key) and, after 2 s of quiet, at the refresh
  rate until Windows shows it directly (~0.4 s). Check that a window at rest
  presents nothing, and measure wake-ups and CPU while typing.
- Startup time and memory against GDI.

### 6. Ship

(Superseded the same day: D3D11 with the composition swapchain is the
default now, see docs/composition-swapchain-plan.md.)

Done 2026-12-01. D3D12 is the default (`gpu::backend_name`); D3D11 when
D3D12 can't be made (still before the window has a swap chain), then GDI;
GDI in remote desktop sessions (`SM_REMOTESESSION`) and for
`SVRENDERER=gdi` or an unknown value. Checked on the panel (bench log's G
line): no setting -> D3D12; bench `SVFAIL=d3d12` -> D3D11; `gdi`,
`SVPRESENT=gdi` (the latency tools) and a typo -> GDI. `--bench-features`
on the default: 0 of 156 comparisons differ. Untested: a real remote
desktop session.

Make D3D12 the default in `build.cmd`'s installed build, keep
`SVRENDERER=d3d11|gdi` as the way back, update the README and memory notes.

## Not in this plan

- Scrolling by copying pixels on the GPU (estimated 0.3-0.5 ms of a ~1.3 ms
  4K full-screen scroll frame; fits the budget without it).
- Variable refresh rate (could save ~2 ms more on average if the panel
  supports it); predicted local echo (hides the network part); a render
  thread (measured: under 0.1 ms on average on the GPU paths).
