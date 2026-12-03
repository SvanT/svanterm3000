# svanterm3000

A Windows terminal for one workflow: ssh to a server and work in tmux. Win32
window, a GPU renderer on Direct3D 11 shown through the composition
swapchain (GDI as the fallback), the libghostty-vt terminal core, and a
built-in SSH client (russh). All windows share one SSH connection.

The SSH key exchange is post-quantum only: mlkem768x25519 (OpenSSH 9.9 on)
or sntrup761x25519 (OpenSSH 8.5 on, e.g. Ubuntu 24.04). A server with
neither is refused, with that in the window.

## Prerequisites

- Rust: `winget install Rustlang.Rustup` (then open a new terminal)
- Visual Studio Build Tools with the C++ workload (the MSVC linker; the
  Windows SDK's rc.exe embeds the icon)
- `config.json` at the repo root:

  ```json
  { "sshHost": "user@host", "forwardPorts": [3000], "reverseForwardPorts": [9222] }
  ```

### Font

svanterm3000 uses **CaskaydiaMono Nerd Font Mono**, for powerline symbols and
devicons. Download **CaskaydiaMono Nerd Font** from
[nerdfonts.com/font-downloads](https://www.nerdfonts.com/font-downloads),
extract the zip, and install these `.ttf` files (right-click > **Install**):

- `CaskaydiaMono NerdFontMono-Regular.ttf`
- `CaskaydiaMono NerdFontMono-Bold.ttf`

Without it the terminal falls back to Cascadia Mono, then Consolas.

## Build and install

Run `build.cmd`. It:

1. fetches libghostty-vt (the official Windows build, checked against a
   pinned SHA-256) into `vendor\` if it's missing;
2. builds the release binary;
3. stages it with `ghostty-vt.dll` and your `config.json`;
4. runs `svanterm3000.exe --startup-check` (config, fonts, libghostty-vt; no
   window, no connection);
5. only then installs it at `bin\release\svanterm3000.exe`.

That is the copy to use day to day (pin it to the taskbar). Experiments run
from `target\` and never touch it. Close svanterm3000 before building: a running
installed copy is never stopped, and the build refuses instead. The two
previous builds are kept under `bin\previous-build-*`; older ones are
removed.

## Test

`test.cmd` (or `cargo test --release`) runs the unit tests: known_hosts
matching, URL detection, box drawing geometry and the worker pool.

For trying a build against the server without touching a real tmux session:

```
target\release\svanterm3000.exe --exec "sh /tmp/some-test.sh" --title SVTEST-x
```

`--exec` runs that command instead of a login shell, and `--title` gives the
window a unique title for test tools.

## tmux control mode (in progress)

With `"tmux": { "mode": "control", "session": "main" }` in `config.json`
(or `--control` on the command line), a window attaches as a tmux
control-mode client (`tmux -C new-session -A -s main`) and draws the panes,
borders, titles and status line itself, so a flooding pane can't stall the
others. Keys go to tmux by name and run its bindings. The mouse goes to
panes that ask for it (vim, Claude Code); elsewhere it selects within a
pane, opens links, and the wheel or Shift+PgUp/PgDn scroll the pane's
history (its last 10,000 lines), and Ctrl+Shift+F finds text in it (see
Find, below). Ctrl+Shift+M switches every window between normal and
control mode for this run, without editing `config.json`: the connection
is made again with the mode's channel window and each window attaches to
the same session the other way (content back after 124-158 ms, measured;
almost all of it the new connection). After a switch the title says which
mode is on. Copy mode, menus and popups aren't shown yet; see
`docs/control-mode-plan.md`. Keypress latency, CPU and memory are
measured with `tools\latency` (see its README).

## Find

Ctrl+Shift+F opens a find bar at the window's top right for the active
pane. Matches are highlighted as you type (black on light yellow, the
selected one on orange, Ghostty's colors); letters match either case.
Enter or F3 goes to the next older match and scrolls to it, Shift+Enter or
Shift+F3 to a newer one, Backspace (Ctrl: a word) and Ctrl+V edit the
query, Esc or Ctrl+Shift+F closes it. While it's open, keys go to the bar;
the mouse, Ctrl+C on a selection and Shift+PgUp/PgDn work as always. In
control mode it searches the pane's last 10,000 lines of history (loaded
when the bar opens); in normal mode tmux holds the history, so it searches
the screen. tmux's own copy mode (`C-f`, `prefix [`) is untouched.

Measured (`cargo test --release search_cost -- --ignored --nocapture`, a
200-column terminal with 10,000 lines): a new query takes 16-20 ms, then
each frame of new output 0.35 ms (0.7 ms at worst) to keep the matches
current; with the bar closed drawing is unchanged (render benchmark within
noise, 0 px differ).

## Renderer

The GPU draws with Direct3D 11: the same pixels as the CPU renderer. Frames
go to the screen through the composition swapchain API (Windows 11, WDDM 3
drivers): a maximized window is shown straight on the screen (a hardware
plane) rather than through the compositor, ~2.5 ms sooner on the 240 Hz
panel and tear-free, from the first key after a pause or after switching
back from another window, with one present per frame. Smaller windows are
composed (Windows only gives a plane to windows covering about half the
monitor). GDI draws the window's first frames while the GPU device is made
on another thread (~0.2 s).

`SVPRESENTER=dxgi` shows frames through a DXGI swap chain instead (also used
where the composition swapchain can't show frames directly, and on WARP);
it needs presents every ~47 ms after input to stay on the direct path
(the keep-alive) and still loses it after a pause. `SVRENDERER` picks
another renderer:

- `gdi`: CPU rendering presented with GDI (also the default in remote
  desktop sessions, and for any value it doesn't know);
- `warp`: Direct3D 11 on the CPU (used after a GPU is lost three times in
  a row, where GDI can't draw the window again: after a DXGI swap chain;
  after the composition swapchain GDI takes over).

Direct3D 12, Vulkan and OpenGL renderers were built and measured (git
history before 2026-12-02) and removed: none beat Direct3D 11 here.

See `docs\composition-swapchain-plan.md` and `docs\gpu-renderer-plan.md`
for the measurements.

## Benchmark the renderer

A bench build adds per-stage timers (they compile to nothing otherwise) and
measuring modes; none needs a connection:

```
cargo build --release --features bench
target\release\svanterm3000.exe --bench-render results.txt
target\release\svanterm3000.exe --bench-features features.txt
target\release\svanterm3000.exe --bench-present present.txt
target\release\svanterm3000.exe --bench-widths widths.txt
target\release\svanterm3000.exe --bench-fonts fonts.txt
```

`--bench-render` opens a maximized window and times each stage of a frame
(parsing, snapshot, reading cells, moves, drawing text, copying to the
window) for a full screen of dense text, a full screen of code, a one-line
scroll, a scrolling tmux pane and typing. After each it reads the window back
and compares it with a full redraw, which must differ by 0 pixels.
`--bench-features` checks the renderer (`SVRENDERER`) against the CPU
renderer, pixel for pixel, on screens of emoji, CJK, box drawing, every text
style, cursors, selection and link hover, each drawn in full and changed
twice, with the system's text rendering and forced grayscale, ClearType RGB
and BGR.
`--bench-present` times the pieces of showing a frame: copying it to the
window on one or several threads, scrolling the window, moving the DIB.
`--bench-widths` prints how many cells the terminal gives emoji and other
strings whose width terminals disagree on (grapheme clustering off, on, as
created, and after a reset), to compare with tmux's (`#{cursor_x}` after
printing the same string in a pane). `--bench-fonts` prints each monitor's
ClearType settings and the cost of building fonts. In a bench build,
`SVDUMP=<file>` also records everything the server sends, and
`SVTRACE=<folder>` writes a file per run when the window closes: for each
`,` typed (the latency probe's key), how long its echo took to arrive and
then to be drawn, and counts of how draws came about, plus MB parsed, parse
and draw time. Set it before running `tools\latency\ab.ps1` on bench builds.
`SVPRESENTLOG=<file>` logs frames, presents, when they reached the screen,
vblanks and every draw over 2.5 ms (`tools\latency\screen.ps1` reads it),
`SVBENCHGAP=<ms>` spaces `--bench-render`'s frames (a GPU that presents
straight to the screen waits for the vblank otherwise), and
`SVKEEPALIVE=0`, `SVPROMOTE=0`, `SVKICK=0` turn off the GPU renderer's
latency aids to compare, `SVKEEPEVERY=<ms>` and `SVKEEPFOR=<ms>` change how
often and how long after input the keep-alive presents,
`SVLOSE=<ms>` loses the GPU device that long after each start, and
`SVD3D11NOTHREADS=1` turns off the Direct3D 11 driver's internal threading,
`SVSHAREDEVICE=0` gives each window its own Direct3D 11 device,
`SVCOMPBUFS=<n>` sets the composition swapchain's buffers per window and
`SVATLASROWS=<rows>` the glyph atlas's first height.
`SVCONNECT=<addr:port>` connects through a test relay instead of the
server (the server's host key is still checked; see
`tools\latency\drop.ps1`). `SVPROFILE=<file>` samples the SSH thread's stack (or the window thread's,
with `SVPROFILETHREAD=ui`) ~1000 times a second
(no admin rights needed, unlike ETW profilers) and writes each function's
share of samples, self and total, resolved with the `.pdb` next to the exe.

## History

Until 2026-11-30 svanterm3000 was an Electron + xterm.js app; it lives in
git history before the commit that removed it. Every behavior it had fixed
was carried over (or no longer applies) first.
