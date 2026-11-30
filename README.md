# svanterm3000

A Windows terminal for one workflow: ssh to a server and work in tmux. Win32
window, CPU rendering presented with GDI, the libghostty-vt terminal core,
and a built-in SSH client (russh). All windows share one SSH connection.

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
window a unique title for test tools. Keypress latency, CPU and memory are
measured with `tools\latency` (see its README).

## Benchmark the renderer

A bench build adds per-stage timers (they compile to nothing otherwise) and
measuring modes; none needs a connection:

```
cargo build --release --features bench
target\release\svanterm3000.exe --bench-render results.txt
target\release\svanterm3000.exe --bench-present present.txt
target\release\svanterm3000.exe --bench-widths widths.txt
target\release\svanterm3000.exe --bench-fonts fonts.txt
```

`--bench-render` opens a maximized window and times each stage of a frame
(parsing, snapshot, reading cells, moves, drawing text, copying to the
window) for a full screen of dense text, a full screen of code, a one-line
scroll, a scrolling tmux pane and typing. After each it reads the window back
and compares it with a full redraw, which must differ by 0 pixels.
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
`SVCONNECT=<addr:port>` connects through a test relay instead of the
server (the server's host key is still checked; see
`tools\latency\drop.ps1`). `SVPROFILE=<file>` samples the SSH thread's stack ~1000 times a second
(no admin rights needed, unlike ETW profilers) and writes each function's
share of samples, self and total, resolved with the `.pdb` next to the exe.

## History

Until 2026-11-30 svanterm3000 was an Electron + xterm.js app; it lives in
git history before the commit that removed it. Every behavior it had fixed
was carried over (or no longer applies) first.
