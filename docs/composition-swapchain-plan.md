# Composition swapchain: plan

Goal: every GPU window is shown straight on the screen (independent flip)
from the first key after a pause, a switch back from another window or a
quiet spell, without presenting anything it doesn't need to. Today's DXGI
swap chain only gets there with the keep-alive (a present every ~47 ms
for 3 s after input) and promotion bursts (~110 presents), and not at all
after a pause while video plays on another screen.

## What was measured (2026-12-01)

gpuprobe on the 240 Hz panel and the 60 Hz 4K screen; present modes from
PresentMon 2.6 (`Hardware Composed: Independent Flip` = direct) and, for
the composition swapchain, also the API's own per-present statistics.
Scenario: presents at typing pace, then the window covered 10 s by a
full-size window that keeps repainting and brought back on top (switching
back to it), presents, 8 s idle, presents, then presents every 250 ms.

| maximized window | after covered 10 s | after 8 s idle | every 250 ms |
|---|---|---|---|
| DXGI swap chain (today) | composed | composed | composed |
| DXGI, 10-bit format | composed | composed | composed |
| DirectComposition swap chain | composed | composed | composed |
| composition swapchain API | direct | direct | direct |

The composition swapchain was direct for 128 of 131 presents (the first 3,
as the window appeared, composed), on both screens, in every run; present
to scan-out p50 2.5 ms on the panel, like a direct DXGI swap chain. A
borderless whole-monitor window also stays direct (the taskbar stays on top
with `ITaskbarList2::MarkFullscreenWindow(hwnd, FALSE)`), but only when
maximized and with our own window handling; the composition swapchain
needs neither. Every format reports the same overlay support (`scaling`),
so the format isn't what decides.

## What the API asks for (Microsoft's docs)

- Windows 11 (22000.194+), WDDM 2.0; direct scan-out needs WDDM 3.0
  (`IsPresentationSupportedWithIndependentFlip`). Otherwise: DXGI swap
  chain, as today.
- Buffers are ours: textures with `SHARED | SHARED_NTHANDLE |
  SHARED_DISPLAYABLE` (without DISPLAYABLE: composed only), up to 31 per
  manager. A buffer is reusable when its `IsAvailable` / available event
  says so; drawing into a shown buffer can stall or corrupt.
- A present is shown once the GPU work issued before it is done and its
  target time (optional, 100 ns system time) has come; newer ready presents
  replace older ones.
- Statistics per present ID: independent-flip frames (displayed time,
  duration), composition frames, and queued / skipped / canceled.
- No dirty rectangles; resizing = new buffers (all at once or one per
  present). A lost manager (`GetLostEvent`, `PRESENTATION_ERROR_LOST`) is
  made again.
- The docs' example creates the D3D11 device with `SINGLETHREADED |
  PREVENT_INTERNAL_THREADING_OPTIMIZATIONS` and says the factory fails
  without the latter; the probe worked without it. Check, and measure its
  CPU cost.
- D3D12 isn't documented. Checked: `CreatePresentationFactory` takes our
  `ID3D12Device` (not a command queue) and `AddBufferFromResource` takes
  shared D3D12 textures. Unknown: whether a present waits for D3D12 GPU
  work.

## Steps

### 0. Spike (gpuprobe), before touching the app

- **D3D12:** present a D3D12-drawn buffer two ways and check every frame
  arrives whole (deliberately slow GPU work, then read the shown frame
  back): (a) the factory on the D3D12 device; (b) a D3D11 device owns the
  presentation and waits on the D3D12 fence (`ID3D11DeviceContext4::Wait`
  on a shared `ID3D12Fence`) before `Present`. Pick the one that is whole
  every time and costs least.
- **Latency:** keypress-free present -> scan-out (API statistics) and the
  CPU time of `SetBuffer` + `Present`, against today's DXGI path, with and
  without `PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`.
- **GDI first frames:** a window GDI drew first, then the composition
  surface on top (today GDI draws ~0.2-0.3 s until the GPU is ready).
- **Resizing** through several sizes and a drag; **two windows**; a
  window moved between monitors.

Done when each has a measured answer; if D3D12 can't present safely, the
D3D11 backend goes first (its keypress latency was within ~0.3 ms of
D3D12's; its 4K frames ~10-14% slower).

**Results (2026-12-01, gpuprobe `cs12present`, `handoff2`, `csmulti`,
`cssize`; PresentMon for present -> screen):**

- **D3D12 can't present by itself:** with the factory on the D3D12 device,
  `Present` returns E_NOTIMPL. **(b) works:** a D3D11 device owns the
  presentation, the buffers are D3D12 textures (`SHARED | ALLOW_DISPLAY`)
  opened in D3D11, and the D3D11 context waits on D3D12's shared fence
  before `SetBuffer` + `Present`. 0 of 180 frames shown before the GPU
  finished them, with 0, 10 and 20 ms of GPU work per frame.
- **The documented D3D11 flags matter** (`SINGLETHREADED |
  PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`, not required on this build):
  GPU done -> scan-out p50 2.1-2.4 ms, max ~4.2 (one 240 Hz refresh)
  against 3.0-3.3 / 6.4 without; CPU in `SetBuffer` + `Present` 204-246
  µs against 400-590 (DXGI `Present1` today: ~310). Same for D3D11 alone
  and D3D12 through D3D11.
- **Latency against DXGI** (present every 33 ms, PresentMon present ->
  screen p50): DXGI swap chain 3.8 ms; composition, D3D11 2.8-3.2; D3D12
  through D3D11 3.0-3.3 (without the flags).
- **The statistics' displayed time is in QPC ticks** (10 MHz here), not
  interrupt time as the type's name suggests: compare with QPC.
- **GDI hands over both ways:** GDI's frame, then the surface on top, then
  (visual removed) GDI's frames again. Unlike a DXGI swap chain, so GDI
  could be the last fallback after a lost device, not only at startup.
- **Resizing:** remaking 3 buffers takes ~0.7 ms (max 0.95 in a 25-step
  drag); the screen showed the new frame to the far corner every time.
  A window moved to the other monitor and back kept drawing.
- **Only big windows get a plane:** presenting at 60 Hz for 4 s, a
  maximized window (both screens) and a 1898x1144 one on the panel were
  direct after 6-8 frames; 1678x1044, a half-screen (snapped) window,
  2/3 x 2/3 and smaller stayed composed every frame, on both screens. Two
  half-screen windows side by side were both direct (after ~15 frames).
  So the gain is for maximized windows (daily use); restored and snapped
  ones stay composed, as with DXGI. The keep-alive question for those is
  moot: they weren't direct anyway.

- **D3D11 drawing with `PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`** (bench
  `SVD3D11NOTHREADS=1`; the device was already `SINGLETHREADED`), 3 rounds
  each. 4K `--bench-render` (gap 9): frames until the GPU is done unchanged
  (typing 529-575 vs 596-694 µs), the driver's work moves onto our thread
  (+0.1-0.23 ms of CPU there per frame). Real app on the panel, keys posted
  5/s for 10 s: draw -> frame handed over p50 0.47-0.49 vs 0.29-0.41 ms,
  process CPU 422-516 vs 484-672 ms. tmux pane flood, 10 s: process CPU
  3.2-3.5 vs 4.1-4.8 s, draw -> handed over p50 0.42 vs 0.53-0.55 ms,
  p90 0.64-0.72 vs 1.6-2.2, max 1.7-2.2 vs 6.5-7.7 ms, frames 2172-2218 vs
  2067-2177. All pixel-exact.

Design that follows: the composition presenter on the D3D11 backend, one
device (with the flag) drawing and presenting; D3D12 + a presenting D3D11
device would add a second device, shared textures and a fence for ~10%
faster GPU frames at 4K and no measured latency gain, so it waits until
step 4 shows a reason.

### 1. A presenter behind the backends

Split "where a frame goes" from drawing in `src/gpu`: today each backend
owns a DXGI swap chain (flip-sequential, 2 buffers, waitable object,
`Present1` with dirty rects, frame statistics for `direct()` and the
present log). A presenter gives the backend a buffer to draw into, takes
it back with the changed rows, and answers `ready()` (a buffer is free),
`lost()` and when frames were shown. Two presenters: the DXGI swap chain
(as today, the fallback) and the composition swapchain. Partial redraw
needs the rows changed since that buffer was last drawn: generalize
today's "this frame or the last" (2 buffers) to N buffers, as the Vulkan
backend does (per-image history).

Done when the D3D11 and D3D12 backends draw through the presenter with the
DXGI presenter, and `--bench-render` / `--bench-features` are pixel-exact
with no slower frames.

Done 2026-12-01 for D3D11 (D3D12 keeps its swap chain: the composition
presenter goes on D3D11, see step 0). `src/gpu/present11.rs`: a
`Presenter` (target buffer + how many frames old it is, present with
changed rows, ready, direct, resize) and the DXGI swap chain behind it;
the backend keeps 8 frames of change history and redraws what the buffer
missed. `--bench-features` on D3D11: 0 of 156 differ; `--bench-render`
4K: 0 px differ, and the previous build run alternately gives the same
frame times (both slower than earlier in the day, same conditions);
keep-alive / promotion behave the same in both builds (posted-key run;
neither got a plane at that moment, GPU at ~38 W, while a composition
swapchain probe right after was direct 171 of 179).

### 2. The composition presenter

Buffers (3 to start; measure 2-4), DirectComposition target + visual with
the presentation surface, `SetBuffer` + `Present` per frame, `ready()`
from buffer availability (no blocking: the app draws later, as with the
waitable swap chain), resize by remaking the buffers, lost manager ->
`recover()` as for a lost device, WARP stays on DXGI. Chosen when
`IsPresentationSupportedWithIndependentFlip` (and the spike's D3D12
method) holds; `SVPRESENTER=dxgi|comp` to compare.

Done when pixel-exact on both backends (window read back) and the bench
present log has every frame's shown time from the API's statistics.

Done 2026-12-01 on D3D11 (`Comp` in `src/gpu/present11.rs`, opt-in with
`SVPRESENTER=comp`; the device then drops the driver's threading): 3
displayable buffers, the free one drawn most recently is drawn next; the
statistics give the present log its S lines (QPC) and `direct()`; lost
manager -> lost device; dropping the presenter takes the visual off the
window. Two things the probe didn't show: the buffer must be unbound as
the render target and the context flushed before `Present` (else the
present waits for the next draw, which waits for a free buffer: the real
app stalled after 3 frames). `--bench-features`: 0 of 156 differ; 4K
`--bench-render` pixel-exact, frames until the GPU is done like DXGI
without driver threads (code 1152-1168 vs DXGI 1446-1522 µs, typing
259 vs 470-491); resizing through sizes, maximize and 20 quick resizes
fine (142 MB). Keys posted after pauses of 0.3-20 s (2 rounds, the
display kept awake): composition **without any keep-alive or promotion**
157/160 echoes direct, every first key after every pause direct, process
CPU 1.36-1.58 s / 67 s; DXGI with today's aids 130/160, composed after
pauses of 6 s or more, 1064-1140 keep-alive presents, CPU 1.75-2.95 s.

### 3. Latency aids

With the composition presenter: no keep-alive, no promotion bursts (keep
both for the DXGI presenter until it's only a fallback). Keep the GPU
wake-up on keydown if it still measures as a gain. `direct()` and the
present log's S lines come from the API's statistics; `screen.ps1` keeps
working.

Done 2026-12-01: `Backend::latency_aids()` (false for the composition
presenter) gates the keep-alive, promotion and the GPU wake-up. Posted
keys after 0.3-20 s pauses, 2 rounds each, composition presenter: with
the wake-up 157/160 direct, key -> shown p50 8.54 / 9.40 ms (one 64 ms
outlier from the server side: key -> present); without it 156/160,
key -> shown p50 8.16 / 7.95, present -> shown p50 1.9-2.4 ms either way:
no gain, so it's off with this presenter. No keep-alive or promotion
presents at all; process CPU 1.1-1.2 s per 67 s run (DXGI with its aids:
1.75-2.95 s). Every direct echo has its S line in the present log.

### 4. Measure

On the panel, and the 4K with permission; all GPU windows maximized like
daily use; no video playing unless noted.
- Typing latency, idle and flood (`screen.ps1`): composition vs DXGI vs
  GDI. Target: idle mean <= today's direct ~8.0-9.0 ms, no worse max.
- The scenario above in the real app: keys posted after the window was
  covered 3/10/30 s, after 8 s idle, and with video on the other screen:
  every first echo direct (present log + PresentMon).
- Presents, CPU and GPU power while typing and at rest: target GDI's level
  (today: ~350 presents / 10 s, +0.5 s CPU, ~+1 W).
- Startup to first GPU frame, memory, `--bench-features`, tear test.

Done 2026-12-01 (panel, nothing else running; the display kept awake):

| | GDI | D3D11 DXGI + aids | D3D11 composition | D3D12 DXGI + aids |
|---|---|---|---|---|
| typing idle, key -> screen mean / max (ms) | 11.10 / 14.34, 11.05 / 14.67 | 9.03 / 14.71, 8.81 / 10.87 | 8.72 / 10.91, 9.15 / 10.67 | 8.91 / 10.88, 8.75 / 10.98 |
| frame handed over -> screen mean | 5.40, 5.25 | 2.92, 2.93 | 2.34, 2.62 | 2.58, 2.46 |
| tmux flood, key -> screen mean / max | 17.46 / 73.3, 15.41 / 27.0 | 13.67 / 36.3, 14.23 / 36.3 | 13.25 / 23.6, 11.58 / 19.4 | 17.54 / 89.7 (5 lost), 11.42 / 19.6 |
| switch back after 3/10/30 s covered, first 4 echoes | | `...D` every time | `DDDD` (see below) | |
| presents / CPU while typing 10 s | 50 / 125-453 ms | ~348 / 391-516 ms | 50 / 141-281 ms | ~348 / 406-469 ms |
| memory, first frame, GPU ready | 24 MB, 40 ms | 144 MB, 41 ms, ~205 ms | 140 MB, 43 ms, ~207 ms | 224 MB, 42 ms, ~283 ms |

(`screen.ps1`, 2 x 40 keypresses each; the probe types without pauses, so
the DXGI paths' keep-alive keeps them direct there.) Composition hands a
frame over ~0.3-0.5 ms later (no driver threads, no GPU wake-up) and gets
it to the screen ~0.3-0.6 ms sooner: even on continuous typing, with the
tightest maxima idle and in floods. Its gain is after pauses and switching
back, where DXGI composes the first keys (+~2.5 ms each). Its only
non-direct echoes were a new window's first presents and, before the
present log read the statistics on close, a run's last echo (unreported,
not composed). Tear test: 0 torn of 3778 captures (DXGI 0 of 3600).
`--bench-features` 0 of 156 differ. GPU power at rest read 16.0-16.1 W vs
~15.4 W for the others: within the noise seen so far, unconfirmed.

### 5. Ship

Done 2026-12-01: the default renderer is D3D11 (was D3D12 since the GPU
plan's step 6) presenting through the composition swapchain where it can
show frames directly; a DXGI swap chain (with the keep-alive, promotion
and GPU wake-up) where it can't, on WARP and with `SVPRESENTER=dxgi`;
`SVRENDERER=d3d12` keeps the D3D12 path (DXGI, falls back to D3D11).
Checked per setting on the panel (present log): default -> D3D11 +
composition, 13 of 16 presents direct on a slowly ticking window (DXGI
paths 1-2 of 16-17); D3D12 failing -> D3D11 + composition; gdi, warp as
before. `--bench-features` on the default: 0 of 156 differ. The keep-alive
stays for the DXGI fallback; removing it can wait until that path is rare.

(2026-12-05: the default is the DXGI swap chain again, with a 10 s
keep-alive, because under G-SYNC only DXGI gets VRR; the composition
presenter is `SVPRESENTER=comp`. See docs/240hz-vrr-notes.md.)

The composition presenter the default where supported, DXGI swap chain
where not (and `SVPRESENTER=dxgi` as the way back); remove the keep-alive
and promotion if the DXGI path is only a fallback by then (decide from step
4's numbers); README, memory notes.

### Robustness of the default (2026-12-02)

Test windows on the panel, ticks.sh (a comma every 250 ms), the screen
read back every second, the present log:
- **Lost device** (bench `SVLOSE=3000`: lost 3 s after each start): made
  again with the composition presenter twice, then (third loss) **GDI**
  instead of WARP: GDI can draw the window again after a composition
  swapchain (`Backend::gdi_can_return`), faster than WARP (61-67 ms a
  full frame) and 31 MB instead of ~100. Found on the way: the presenter
  must wait for DirectComposition's commit (`WaitForCommitCompletion`)
  when it takes its visual off the window, or the visual stays and GDI's
  frames don't show. The screen kept changing through all three losses.
- **5 minimize/restore, 400 resizes, maximize:** drawn after each; handles
  390-394 and private memory 141-142 MB throughout (no leaks).
- **Moved to the 4K, maximized there, moved back:** drawn everywhere, 121
  of 140 presents direct.
- **A second window** (same process): both made with the composition
  presenter, 129 of 141 presents direct; +100 MB for the second window
  (one device per window; +43 MB since the atlas grows as needed, see
  gpu-renderer-plan.md).
- Not tested here (need the user or another machine): sleep/resume and
  the display turning off and on, a DPI change (both screens are at 150%,
  so moving doesn't change it), Remote Desktop, hybrid GPU mode.

### Power (2026-12-02)

GPU power (nvidia-smi, 250 ms samples), 20 s at rest and 10 s of posted
typing, 3 rounds alternating, the display kept awake, a maximized test
window on the panel: GDI 15.4-15.6 W at rest / 15.4 typing; D3D11 DXGI
15.5 / 16.1-16.4; composition 15.8-16.2 / 16.1-16.6 (no test window:
16.4-16.8). Graphics clock the same (~215-230 MHz) for all, so the
composition window's ~0.4-0.6 W at rest is the display plane Windows keeps
for it (a DXGI window is composed again when idle), the same cost both GPU
paths pay while typing. Process CPU typing 10 s: GDI 47-109 ms, DXGI
281-578, composition 47-141.

### The only presenter (2026-12-06)

A DXGI swap chain was the default on 2026-12-05 for G-SYNC's variable
refresh, then removed on 2026-12-06 with its keep-alive and promotion aids
and the WARP renderer (docs/240hz-vrr-notes.md, "Back to the composition
swapchain"). `Backend::gdi_can_return` went with it: after a composition
swapchain GDI can always draw the window again.

## Not in this plan

- Present target times (the API can show a frame at a chosen time; could
  replace the pacer's timer later).
- The whole-monitor "maximized" window (not needed if step 4 holds).
- `OverlayMinFPS` (a system-wide registry value; ruled out).
