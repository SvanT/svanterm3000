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

1. builds the release binary with exactly the dependency versions in
   `Cargo.lock` (`--locked`) and the Rust version in `rust-toolchain.toml`
   (the first build also downloads libghostty-vt, see Dependencies);
2. stages it with `ghostty-vt.dll` and your `config.json`;
3. runs `svanterm3000.exe --startup-check` (config, fonts, libghostty-vt; no
   window, no connection);
4. only then installs it at `bin\release\svanterm3000.exe`.

That is the copy to use day to day (pin it to the taskbar). Experiments run
from `target\` and never touch it. Close svanterm3000 before building: a running
installed copy is never stopped, and the build refuses instead. The two
previous builds are kept under `bin\previous-build-*`; older ones are
removed.

## Dependencies

- `Cargo.toml` lists the direct dependencies as version ranges (`"1"`: any
  1.x; `"0.66.1"`: 0.66.1 up to, not including, 0.67). `Cargo.lock`, committed,
  pins every crate in the tree to an exact version and SHA-256. Builds use it
  as it is (`--locked`); `cargo update` moves versions on purpose (Renovate
  opens pull requests for that).
- `rust-toolchain.toml` pins the compiler; rustup installs that version on
  first use.
- libghostty-vt is the official Windows build of a pinned version
  (`VT_VERSION` in `build.rs`). Any build (`cargo build`, `test.cmd`,
  `build.cmd`) downloads it into `vendor\` the first time, with Windows' own
  `curl.exe`, checks it against the pinned SHA-256 (`VT_SHA256`) and links
  against it; `ghostty-vt.dll` goes next to the exe. To move to a new
  version, change both and delete `vendor\`.
- The R&D probes in `tools\gpuprobe` and `tools\text2d` are separate crates
  with their own `Cargo.lock`, also on `windows` 0.101 (text2d also pulls in
  0.62, the version skia-safe's D3D types use).
- russh pins `ssh-key`, `ssh-encoding` and `ssh-cipher` to exact release
  candidates (`=0.7.0-rc.13` etc.), so those move only when russh does.

## Test

`test.cmd` (or `cargo test --release --locked`) runs the unit tests: known_hosts
matching, URL detection, box drawing geometry and the worker pool.

For trying a build against the server without touching a real tmux session:

```
target\release\svanterm3000.exe --exec "sh /tmp/some-test.sh" --title SVTEST-x
```

`--exec` runs that command instead of a login shell, and `--title` gives the
window a unique title for test tools.

### SSH regression tests and timings

Build with `cargo build --release --locked --features bench`, then run

```
python -I tools\ctlcheck\sshcheck.py
python -I tools\ctlcheck\sshcheck.py --profile 8
```

Both use hidden test windows, a local TCP relay and a separate tmux server
on the `sshHost` in the repo's `config.json`. The host needs noninteractive
SSH access, tmux and Python 3. The regression checks also require port
forwarding and SFTP. They exercise four windows sharing a failed connection
and retry, closing a window during recovery, switching modes mid-handshake,
local and reverse forwards, and cancelling a file paste mid-upload. The
test uses a simulated clipboard and a uniquely named temporary file.

`--profile` reports milliseconds through the first submitted frame after
a visible pane is restored, then checks the contents of both panes. It
uses two temporary reverse forwards. `launch` starts before process creation.
`drop` includes the one-second retry after a broken connection. `online`
starts when the relay accepts connections again, half a second after
rejecting the second retry. The negotiation column includes the relay's
connection to the server. Compare medians over several runs since Windows
can take longer to launch a newly copied executable.

Use the local shaper to repeat the responsiveness checks on a slower link.
This example adds 20 ms of round-trip delay and caps each direction at
2 MB/s. Use 0 for an unlimited rate.

```powershell
. .\tools\latency\shaper.ps1
$target = (Get-Content config.json -Raw | ConvertFrom-Json).sshHost.Split('@')[-1].Split(':')
$port = if ($target.Count -gt 1) { [int]$target[1] } else { 22 }
$via = [Shaper]::Start($target[0], $port, 20, 2)
try {
    python -I tools\ctlcheck\sshcheck.py --pressure --via $via
    python -I tools\ctlcheck\sshcheck.py --tmux-latency --via $via
    python -I tools\ctlcheck\sshcheck.py --ordering --via $via
    python -I tools\ctlcheck\sshcheck.py --uploads --via $via
    python -I tools\ctlcheck\sshcheck.py --upload-profile --via $via
} finally { [Shaper]::Stop() }
```

`--pressure` pastes 4 MiB into a direct shell that pauses its reads while
printing progress. It checks ordered delivery, typing in another window
and recovery when the relay stops forwarding without closing the socket.
`--tmux-latency` times pane and window changes, resize, history and typing
beside a busy split. Times end when SvanTerm handles the reply or applies
the snapshot. `--ordering` compares rapid switches followed by copy mode,
rename and confirmation commands with a normal tmux client. Omit `--via`
to run these tests on the normal link.

`--uploads` checks overlapping screenshot pastes during pane switches,
cleanup after a missing file and reconnect during an upload. `--upload-profile`
times a 16 MiB file and twelve 4 KiB files, samples private memory and
keystroke echoes, and checks file contents and order with `sha256sum`.
Both use generated inputs and SFTP on the configured host. The bitmap
test reads a local file in place of the Windows clipboard. To time the
memory copy and PNG conversion alone, run
`cargo test --release --locked screenshot_cost -- --ignored --nocapture`.

Run `cargo test --release --locked text_paste_cost -- --ignored --nocapture`
to measure the UI work for a 4 MiB text paste. It decodes synthetic Windows
clipboard data and prepares output for direct and control mode without
touching the clipboard or sending anything over SSH.

## Pasting files and screenshots

Ctrl+V uploads files copied in Explorer or a screenshot over SFTP and
pastes the remote paths. Dropping files onto the window works too. Each
upload gets its own directory under `/tmp`. Names are sanitized for the
shell and duplicates get a suffix such as `-2` before the extension.

In tmux control mode, a switch immediately before a paste selects its
destination. Later switches leave it there. Overlapping uploads paste
their paths in the order you requested them, independently for each pane
in a window. A batch transfers up to four files at a time and keeps the
clipboard order. Closing the window or ending
its shell cancels outstanding transfers. SvanTerm tries to remove partial
uploads while the connection is available. If a file fails, it skips the
entire paste and shows the error in the title bar for six seconds.

For bench builds, set `SVNOCLIPBOARD=1` and supply test inputs with
`SVCLIPFILES` (semicolon-separated local paths), `SVCLIPDIB` (a packed
Windows bitmap) or `SVCLIPTEXT`. This leaves the Windows clipboard alone.
File and bitmap tests still upload to the configured SSH host.

## tmux control mode (in progress)

With `"tmux": { "mode": "control", "session": "main" }` in `config.json`
(or `--control` on the command line), a window attaches as a tmux
control-mode client (`tmux -C new-session -A -s main`) and draws the panes,
borders, titles and status line itself, so a flooding pane can't stall the
others. Keys go to tmux by name and run its bindings. The mouse goes to
panes that ask for it (vim, Claude Code); elsewhere a click opens a link,
and the wheel, a drag or a double or triple click goes into copy mode as
tmux's default mouse bindings do (see Copy mode, below; Shift keeps the
app's own selection, copied with Ctrl+C). Ctrl+Shift+M switches every window between normal and
control mode for this run, without editing `config.json`: the connection
is made again with the mode's channel window and each window attaches to
the same session the other way (content back after 124-158 ms, measured;
almost all of it the new connection). After a switch the title says which
mode is on. Menus, popups and choose-tree aren't shown yet; see
`docs/control-mode-plan.md`. Keypress latency, CPU and memory are
measured with `tools\latency` (see its README).

On attach and reconnect, control mode restores the current window first,
then the previous and next tabs in tmux's window list. Other panes load
when they produce output or come into view. The first visit to a quiet,
unloaded tab takes one extra round trip to capture its screen. Once
loaded, its terminal stays live across switches.

Plain HTTP and HTTPS links work across soft wraps, including rows in
loaded scrollback. Hover underlines the part on the current row. A real
line break ends the URL. Scanning stops at 16,384 cells per logical line
to bound hover work on large dumps. Explicit OSC 8 links take priority
over their label. Only HTTP and HTTPS destinations open, and the click
must end on the same cell and destination where it started.

In command and rename prompts, Left, Right, Home and End move the cursor.
Backspace and Delete edit on either side. Pasting inserts text up to the
first control character, so a multiline paste can't submit the prompt.
Confirmations require a keypress. When tmux switches the active pane,
window or session, SvanTerm cancels the old prompt and any paste still
waiting for the clipboard, including keys queued behind that paste.

With `synchronize-panes` on, text pastes go to the synchronized panes
in the window. Each application gets the paste brackets it requested.
Zoom limits the paste to the visible pane. Mouse and focus reports stay
with their target pane, as do paths from file uploads.

Around the panes the mouse manages them (`src/tmux/drag.rs`; tmux sends a
control client no mouse, so the app works out the drag and sends the
commands):

- **Tabs:** clicking one selects it. Dragging one onto another moves it
  there, and the tabs between shift over. When the list overflows, it
  scrolls to keep the current window visible. Even a partly visible tab
  selects its own window. If another client changes which windows the tabs
  refer to during a drag, SvanTerm cancels the drop.
- **Borders:** dragging one resizes the panes on either side, as tmux's
  own mouse resize would. The app works out the new layout and sends it
  whole with `select-layout`; unit tests check it against layouts tmux
  produced.
- **Pane titles:** drag a pane by its title onto a side of another pane,
  which is tinted where it would go, and let go to `join-pane` it there.
  Holding it over a tab shows that window, so it can go into one of its
  panes; letting go on the tab joins that window. Letting go on the empty
  status line gives it a window of its own (`break-pane`); letting go
  anywhere else does nothing.

The cursor shows what a drag will do: a hand on tabs, resize arrows on
borders, four arrows on titles.

### Checking the panes against tmux

`tools/ctlcheck/check.py` checks that control mode's panes end up showing
what tmux's own copy of them shows. It needs a bench build (`cargo build
--release --locked --features bench`) and ssh to the server; it starts a
throwaway tmux server (`svbench-ctl*`, `-f /dev/null`) with three panes,
attaches a window to it (`SVTEST-ctl*`, on DISPLAY1), runs a scenario in
every pane at once (`gen.py`: tables, SGR, wide and combining characters,
cursor movement, scroll regions, the alternate screen, a flood, a fuzz of
all of them, written in random chunk sizes so `%output` lines split
anywhere), then compares the app's screens (dumped as JSON on
`WM_APP+5`, bench builds only) with `capture-pane -e -N`: text, every
character's style, the cursor and the alternate screen. Where a pane
isn't as tmux has it, the same output goes straight into a pane terminal
of the app's (`--bench-vt`, no window or connection): if the app shows
exactly that, control mode delivered everything in order and only the two
terminals read it differently (KNOWN for the scenarios below, TMUX for
anything else, neither counted); otherwise it's a DIFF, a real fault.

```
python -I tools\ctlcheck\check.py                      # every scenario, ~5 min
python -I tools\ctlcheck\check.py --lifecycle          # layouts, sessions and reattaching
python -I tools\ctlcheck\check.py --protocol           # PTY dimensions and terminal query replies
python -I tools\ctlcheck\check.py --resize             # resize a hidden window with three live panes
python -I tools\ctlcheck\check.py --multi              # two client sizes on one tmux session
python -I tools\ctlcheck\check.py --tui                # Neovim, less, fzf, htop and Git
python -I tools\ctlcheck\check.py --editor             # profile drawing in Neovim
python -I tools\ctlcheck\check.py --keyboard           # Windows layout and held keys in both tmux modes
python -I tools\ctlcheck\check.py --mouse              # Neovim, Shift selection and interrupted drags
python -I tools\ctlcheck\check.py --pacing hidden      # two windows under GPU buffer pressure
python -I tools\ctlcheck\check.py --latency idle       # visible Neovim typing probe
python -I tools\ctlcheck\check.py --latency second     # flood a second SvanTerm window sharing SSH
python -I tools\ctlcheck\check.py --input              # keys, pastes, mouse reports and selection
python -I tools\ctlcheck\check.py --sync               # synchronized panes vs normal tmux
python -I tools\ctlcheck\check.py --clipboard          # tmux buffers, Neovim and OSC 52
python -I tools\ctlcheck\check.py --drag               # borders, pane titles and tabs
python -I tools\ctlcheck\check.py --bindings           # compare key sequences with normal tmux
python -I tools\ctlcheck\check.py --prompts            # editing, paste, rename and confirmation
python -I tools\ctlcheck\check.py --status             # window list layout and clicks
python -I tools\ctlcheck\check.py --titles             # pane titles and traffic across 20 windows
python -I tools\ctlcheck\check.py --pressure hidden    # type while another window floods
python -I tools\ctlcheck\check.py --restore 100        # launch and reattach with 100 windows
python -I tools\ctlcheck\check.py --soak 100           # repeat scrollback, window and session changes
python -I tools\ctlcheck\check.py --layouts 100        # burst layout changes with 100 windows
python -I tools\ctlcheck\check.py --scenarios fuzz --seeds 3
python -I tools\ctlcheck\check.py --replay             # no window: tmux and libghostty-vt only
python -I tools\ctlcheck\check.py --replay --scenarios unicode
python -I tools\ctlcheck\check.py --bisect "fuzz 0 97 53"
python -I tools\ctlcheck\check.py --probe "ab\r\x1b[3bX" --size 12x3
```

`--tui` runs the five programs on the SSH host in a temporary home. It
compares the pane with tmux after typing, resizing, reconnecting and
returning to the shell. Neovim checks include cursor shape, deleting and
restoring lines inside a split, and a combining mark at the right edge.
A Git diff with a green background exercises autowrap at the bottom of
the screen. The test replays the same bytes in libghostty-vt to identify
the known background difference. After reattachment, the captured pane
must match tmux exactly.

`--editor` drives a clean Neovim session in a hidden 2400×1400 window.
It sends cursor and scroll keys at 120 Hz and page keys at 60 Hz. Each
phase checks the final pane against tmux and reports process CPU time,
submitted frames, rows redrawn, glyph misses and local draw times in
`tools/ctlcheck/out/editor/report.txt`. A key can trigger multiple frames.
Draw times exclude the SSH round trip and the wait for display refresh.
The last two phases compare paging with and without Neovim's `showcmd`.
With it enabled, Neovim can draw `^F` before updating the page.

`--keyboard` uses Windows `TranslateMessage` on the test window's thread.
It compares raw input in normal tmux and control mode and also checks
expected bytes for keys where both modes share the same translation.
With a Swedish keyboard layout it includes AltGr, accents and dead keys.

`--mouse` checks Neovim's yank register after dragging across a split,
scrolls the editor and checks local Shift selections against the text on
screen. A 240-move drag reports frames, rows redrawn and drawing time.
It also checks tmux's copy buffer after double and triple clicks on
wrapped Unicode text and after losing focus or switching tabs mid-drag.

`--pacing` uses two GPU windows on one tmux session. Use `hidden` for two
cloaked windows, `visible` for side by side or `covered` for overlapping.
With one buffer on screen the test queues frames 350 and 400 ms ahead
in one window to keep all three of its buffers busy. It checks
that the other window can process input and submit the echo before the
first window resumes, including when a full redraw is pending. The report
includes busy buffer checks, process CPU time and frame submission times.

`--latency` opens a visible, topmost test window on DISPLAY1 without
taking focus. Leave the top left of its client area unobscured. It
posts 30 virtual keys to the test process and watches the echo pixels.
Use `ssh` for a plain PTY, `normal` for Neovim under regular tmux, and
`idle`, `hidden` or `split` for control mode with no load, a flooding
background window or a flooding visible split. With `second`, the load
runs in a separate SvanTerm window sharing the SSH connection. The report in
`tools/ctlcheck/out/latency-<mode>/` gives median and p95 in milliseconds.
The round trip runs from SSH write to recognizing the echoed comma,
including the server and part of the output batch. The screen estimate
uses the next refresh after the compositor shows the new pixels.
Hardware keyboard latency and panel response time are outside the test.

`--pressure` measures key-to-echo time, process CPU as a share of one core
and incoming tmux bytes. It checks every echo, each producer's final
screen and fresh output after the flood. Use `idle` as a baseline,
`hidden` to return after a background job finishes, or `switch` to
return while it's running. For visible splits, `single` runs one job,
`multi` runs three together and `staggered` ends them two seconds apart.
See [the latency tools](tools/latency/README.md) to simulate a slower link.

`--restore` creates 20, 50 or 100 windows with one screen of coloured
text each. It posts a key after the first frame with the active pane,
checks the echo and samples private memory. It repeats after detaching
and changing the screen offline. Reattach time includes the retry delay.
The test then switches between adjacent tabs and visits a background
writer and an untouched window. Switch timings include the screen dump.
Use `--exe` to compare bench builds with the same test.

`--soak N` runs N cycles in one process. Each cycle creates a split
window with 8,000 lines of output, scrolls back, opens and closes a
second SvanTerm window, removes the split window, switches sessions and
checks a typed echo. Every fifth cycle forces a reconnect. At each
checkpoint the test checks that one tmux client remains and samples
private memory, committed GPU memory, threads, handles and GDI and USER
objects. It uses PowerShell 7 and Windows GPU Process Memory counters.
Compare the later samples in `tools/ctlcheck/out/soak/report.txt` after
the first few cycles have warmed up the renderer.

`--layouts` runs with 20, 50 or 100 windows. It creates and closes 20
tabs, splits hidden and visible windows and resizes a split 120 times.
After each burst it checks the status line and compares every visible
pane with tmux. The report counts window lists, status requests, pane
snapshots and title requests. Counts can vary with SSH read boundaries.

The optional `unicode` replay puts 22 strings in the last and penultimate
columns. With one column left, tmux 3.8a and libghostty-vt disagree on
wrapping ❤️, 🇸🇪, 🏳️‍🌈, 1️⃣ and ⚠️. With two columns left, they disagree on
the width of ⚡︎ (text presentation). The probe reports these differences
even without the renderer or control mode.

`--lifecycle` checks the visible panes, their positions and focus as panes
move, windows change during heavy output, and clients switch sessions.
It detaches the test client during layout changes and continues writing
after reattachment to check saved cursors, tab stops, pending wraps,
scroll regions, insert mode and pane and cursor colors. It also checks
that new output keeps its text attributes across a resize. tmux exposes
the styles of cells already on screen but doesn't report the style for
the next character. SvanTerm can retain that style across a resize or
history load when it has seen all output. After a disconnect it waits
for the application to set the style again.

Both `--lifecycle` and `--resize` interrupt a color sequence, an OSC 8
hyperlink and a four-byte UTF-8 character in separate panes. They check
the completed text, styling, cursor positions and link destination.

`--lifecycle` also resizes a busy pane, cycles zoom, then uses the
mouse wheel to check that copy mode freezes output and catches up on exit.
It moves a flooding pane between windows, switches while zoomed and
checks fresh output after breaking out and rejoining a pane during detach.
See `tools/ctlcheck/out/lifecycle/report.txt`.

`--protocol` runs a raw-mode probe over direct SSH and inside tmux with
both types of client. It checks cursor position, device attributes, window
and cell sizes, bracketed paste and default colors across resizing, mode
switches and reattachment. Direct SSH and ordinary tmux use the font's
cell dimensions. In control mode, `refresh-client -C` takes only columns
and rows, so the probe checks tmux's replies against its pane PTY.

`--resize` shrinks and enlarges a cloaked Windows client in 80 steps each
way and repeats the drag with scrolling output. It compares three panes
with tmux, including wrapped text, an alternate screen and the shell
after leaving the editor. It moves the window to each attached display,
checks client pixels, DPI, grid size and mouse targeting, then times the
first frame submitted after restoring a minimized window. It also sends
resume and display change messages to the test window during a tmux
reconnect. The machine stays awake and display settings stay unchanged.

While a client size update is outstanding, SvanTerm follows output in
the resized panes locally. Once tmux acknowledges the latest size, it
captures each affected pane once to reconcile wrapping, visible panes
first. Scrollback requests and recovery after missing output take priority.

`tools/ctlcheck/out/resize/report.txt` gives process CPU time, incoming
tmux bytes, the delay from the last resize to the draw after the last
applied capture, and counts of GPU buffer allocations, font rebuilds,
tmux resizes, snapshots requested and snapshots applied. See
`present.log` in the same directory for individual events. Compare
`tmux-size`, `tmux-seed` and `pane-ready` for requested layouts, requested
snapshots and applied snapshots.

`--multi` opens two cloaked windows in one process on the same session.
It checks the sizes reported by tmux, the visible part of each split,
cursor tracking at odd and even widths, zoom, window switches and mouse
reports from a clipped pane. The report and frame log are in
`tools/ctlcheck/out/multi/`. The `app-draw`, `gpu-ready` and `gpu-lost`
markers include the window handle so the two clients can be distinguished.

`--drag` checks the resulting pane geometry and window order in tmux after
Windows mouse events, including a release beyond the last move, a cancelled
drag, a disconnect and a switch to another session with overlapping window
indices. It also swaps, renumbers and replaces windows during drags and
checks that removing a duplicate link keeps the active pane visible.

`--bindings` sends the same keys to a control client and a normal tmux
client and compares the bytes received by both panes. It covers the two
prefixes, repeatable keys and their timeout, custom key tables, switching
panes and reloading bindings. tmux decides whether a repeat is still active.
SvanTerm refreshes its key list after a binding or prompt in that client
runs `source-file`, `bind-key` or `unbind-key` directly. Changes made from
another client or a shell are picked up on reattach.

`--prompts` compares prompt edits and the bytes reaching the pane with
normal tmux, including edits sent before the initial window name arrives.
It also switches windows, panes and sessions from a second client and
checks that stale prompts cannot rename another window, run a confirmation
or keep capturing keys after the search pane closes.

`--titles` sends bursts of 40 title changes with 40 panes in 20 windows.
It counts title requests and reply bytes for visible and hidden windows
and with titles disabled. It checks window switches, external changes,
turning titles back on and reattaching.

`--status` compares the displayed row with normal tmux at several widths
and alignments, including long and wide-character names. It clicks a clipped
tab and both overflow markers, then drags onto a clipped tab and checks
the resulting order on the server.

`--sync` compares the bytes received in two panes with different cursor
and paste modes on control and normal clients. It tests typing, special
keys, paste, mouse clicks, zoom, copy mode and per-pane exclusions.

`--clipboard` uses a fake Windows clipboard and a clean, headless Neovim
on the test host with its tmux clipboard provider. It checks yanks and
pastes, named and unnamed buffers, prompt commands, copies from two
windows, OSC 52 with each `set-clipboard` setting and a reconnect.
It splits a clipboard write across a background pane's first capture
and across a resize, checking that only the complete text is copied.

`--input` sends character messages and virtual keys with explicit modifiers
to a hidden bench window using a fake clipboard. It checks the bytes received
in two raw panes, including typing across a pane switch, application cursor
keys, prefix bindings, Unicode, multi-chunk bracketed and plain paste, and
input during reconnect. It also checks rapid drags and focus reports with
pane synchronization on and off, legacy mouse coordinates, SGR reports
across a split, fractional wheel deltas, cancelled drags and the text copied to tmux when
button-up lands beyond the last mouse move. See `tools/ctlcheck/out/input/report.txt`.

`--replay` feeds each scenario's bytes straight into a tmux pane and into
a pane terminal made as control mode makes them (`--bench-vt`, no window
or connection): whether the two terminals mean the same by them. A live
difference that replays the same came from the way the output arrived (as
the dropped `%output` lines that split a UTF-8 character did). `--bisect`
finds the first byte after which they disagree, `--probe` tries a few
bytes. The report is `tools/ctlcheck/out/report.txt`.

Where tmux and libghostty-vt read the same bytes differently, a scenario
of its own shows it and the others steer clear of it, so that they stay
a check against tmux too (the fuzz still finds more now and then: TMUX).
Each is an edge case programs avoid:

- an empty SGR parameter (`CSI 1;;4m`): tmux reads 0, libghostty-vt skips it;
- a line scrolled in by an autowrap gets the current background in
  libghostty-vt, the default one in tmux. A long Git diff line with a
  background color can leave the rest of the wrapped row colored until
  the next pane capture. The resulting cells in libghostty-vt are identical
  to those from an explicit erase with that background;
- DECSTBM in origin mode homes the cursor to the region in libghostty-vt,
  to the screen in tmux;
- IL/DL move the cursor to column 1 in libghostty-vt, and do nothing with
  it outside the scroll region; tmux leaves it, and acts down to the bottom;
- CHT, HPR, VPR and mode 1048 aren't in tmux;
- REP past the line's end wraps in libghostty-vt, and repeats a character
  even after a control, a sequence or a string in between; tmux doesn't;
- the alternate screen left with another of 47/1047/1049 than it was
  entered with, or 1049 set again while set: tmux has one switch;
- the saved cursor: libghostty-vt keeps one per screen and saves a pending
  wrap with it (as xterm), tmux one for both and without;
- a sequence given more parameters than it takes (`CSI 1;2A`):
  libghostty-vt ignores it, tmux uses the first;
- a combining mark after a character in the last column with autowrap off
  goes on the cell before in tmux;
- a line-drawing character written over itself with only a new underline
  colour keeps the old cell in tmux (a tmux quirk).

## Copy mode (control mode)

tmux doesn't show a control client its copy mode, so the app has its own:
a port of tmux 3.8's (`src/copymode.rs`, from `window-copy.c` and
`grid-reader.c`) driven by your bindings. The `copy-mode-vi` (or
`copy-mode`) table comes from `list-keys`; `send-keys -X` commands run in
the app, anything else goes to tmux. Whatever binding runs `copy-mode`
enters it (`C-f`, `prefix [`), and so do tmux's default mouse bindings: the
wheel up (`copy-mode -e`, leaving at the bottom; 5 rows a notch), a drag
(selects, copies on release) and a double or triple click (a word or line,
copied 0.3 s later). The cursor, selection, position (`[0/99946]` at the
top right) and matches are drawn in tmux's styles (`mode-style`,
`copy-mode-match-style`, `copy-mode-current-match-style`). `/` and `?`
open their `command-prompt -P` over the pane's last row and show where the
search would go as you type, with the number of results; `n`/`N`, `*`/`#`
and the pane's last search carry on as in tmux. Copying puts the text on
the Windows clipboard and in a new tmux buffer (`copy-pipe` commands copy
but don't run their pipe). Output that comes while a pane is in copy mode
is held and shown when it leaves. In normal mode tmux draws its own copy
mode, as before.

Programs reach the Windows clipboard as they do in normal mode, so nvim's
own tmux clipboard works unchanged. tmux sends a normal client's terminal
what's loaded with `load-buffer -w` or `set-buffer -w` (nvim's yank), and
`refresh-client -l` asks the terminal for its clipboard, which comes back
as a new buffer (nvim's paste, which reads the newest buffer 50 ms later),
but tmux does neither for a control client. So on attaching the app adds
three hooks to the server (`after-refresh-client[3000]`,
`after-load-buffer[3000]`, `after-set-buffer[3000]`) that, for a control
client only, tell it with a message carrying a token kept in the server
(`@svanterm-clip`). The app then puts the clipboard in a new buffer, or the
`-w` buffer on the clipboard. The hooks stay in the server and do nothing
for normal clients. A program's own OSC 52 copy, which tmux passes to a
control client whatever `set-clipboard` says, reaches the clipboard only
with `set-clipboard on`, as for a normal client; its OSC 52 reads are left
to tmux. Measured (a throwaway server, nvim with its tmux clipboard, both
modes the same): `"+p` pastes the Windows clipboard, yanks and
`load-buffer -w` reach it, a plain `load-buffer` and an OSC 52 copy with
`set-clipboard external` don't; the answer to `refresh-client -l` is a
buffer 5-6 ms later.

Entering loads the pane's history and visible screen together. A drag
copies wrapped text as one line, even across the top of the screen.
SvanTerm uses the wrap flags from `capture-pane -F` where available
and `capture-pane -J` otherwise. While in copy mode, resizing reflows
the frozen view locally. If the pane was resized or paused, leaving
copy mode requests a fresh screen from tmux. Measured live
(`seq | sed`, a 195-column pane): from the key to the position shown, 52 ms
with 300 lines, 37-65 ms with 10,000 (+16 MB), 158-164 ms with 100,000
(+162 MB).

Run `cargo test --release --locked history_load_cost -- --ignored --nocapture`
to time local reply handling, preparing the replay, freeing the capture
and writing the terminal. The test feeds synthetic captures in 128 KiB
chunks and checks the resulting scrollback length. It excludes SSH and drawing.

For grids over 512 rows, search previews check the visible rows and
128 rows on either side first. While the indicator says `searching…`,
short batches between input messages fill in the remaining matches.
Editing replaces the pending search. Escape cancels it. Enter uses the
completed results or finishes the remaining scan immediately.

Run `cargo test --release --locked search_preview_cost -- --ignored --nocapture`
for a repeatable local comparison with 100,000 rows at 195 columns.
Across five runs, the median first preview took 0.6 ms and the full count
took 277 ms. These timings exclude SSH, drawing and message dispatch.

`tools/copymode/diff.py` runs the same commands in tmux's copy mode (a
throwaway server on the host) and in `src/copymode.rs` and compares the
cursor, scroll position and copied text: all 160 cases in `cases.txt`
match tmux 3.8. Known differences: search is plain text (tmux 3.8's
regular-expression search only differs for text with special characters),
the result count is exact (tmux stops counting after 200 ms), and the
pane's top line time isn't shown.

## Renderer

The GPU draws with Direct3D 11: the same pixels as the CPU renderer. Frames
go to the screen through the composition swapchain API (Windows 11, WDDM 3
drivers): a maximized window is shown straight on the screen (a hardware
plane, independent flip) rather than through the compositor, from the first
key after a pause or a switch back, with one present per frame. Smaller
windows are composed (Windows only gives a plane to windows covering about
half the monitor). GDI draws the window's first frames while the GPU device
is made on another thread (~0.2 s), where the composition swapchain can't
show the window directly, and after the GPU is lost three times in a row.
`SVRENDERER=gdi` uses CPU rendering presented with GDI (also the default in
remote desktop sessions, and for any value it doesn't know).

A DXGI flip swap chain was the default on 2026-12-05 (with G-SYNC it gets
variable refresh) and was removed on 2026-12-06, with the keep-alive and
promotion presents it needed to stay on the plane, and the WARP renderer
(Direct3D 11 on the CPU), which could only present through it: see git
history and docs/240hz-vrr-notes.md.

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
cargo test --release --locked glyph_cache_cost -- --ignored --nocapture
cargo test --release --locked mouse_pipeline_cost -- --ignored --test-threads=1 --nocapture
cargo test --release --locked link_hover_cost -- --ignored --nocapture
```

`--bench-render` opens a maximized window and times each stage of a frame
(parsing, snapshot, reading cells, moves, drawing text, copying to the
window) for a full screen of dense text, a full screen of code, a one-line
scroll, a scrolling tmux pane and typing. After each it reads the window back
and compares it with a full redraw, which must differ by 0 pixels. For
D3D11, `text` includes glyph lookup and cell uploads. `blit` covers the GPU
draw and present calls, including any wait for a free buffer.
`--bench-features` checks the renderer (`SVRENDERER`) against the CPU
renderer, pixel for pixel, on screens of emoji, CJK, box drawing, every text
style, cursors, selection and link hover, each drawn in full and changed
twice, with the system's text rendering and forced grayscale, ClearType RGB
and BGR. Set `SVBENCHDPI` to override the font DPI for this check.
The fallback case forces a glyph cache reset between changes.

`glyph_cache_cost` reports fallback faces, repeated lookup times, and cache
sizes for 20,000 CJK characters and 20,000 combining sequences at 96, 144
and 192 DPI. It measures two passes before checking the cache budget. In
the app, an estimated 64 MiB of cached glyphs triggers a reset before the
next frame. A full redraw repopulates the CPU cache and GPU atlas together.

`mouse_pipeline_cost` times pointer movement by pixel and by cell, with
and without links. It also measures copy-mode scrolling through 10,000
lines, timing wheel handling separately from CPU rendering into memory.
`link_hover_cost` measures movement across an unchanged row of ordinary
text, a long wrapped log or URL, and an OSC 8 label.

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
then until the draw call returns. This excludes the wait for the display
to show the frame. Control mode counts commas only in decoded pane output,
so captures and layout messages cannot look like echoes. For probes that
post keys, `input-qpc` records the
performance counter when the UI handles each comma. The trace also records
the largest queue seen at dispatch, batch size and duration, draw counts,
MB parsed, parse and draw time. Set it before running `tools\latency\ab.ps1`
on bench builds.
`SVPRESENTLOG=<file>` logs frames, presents, when they reached the screen,
vblanks and every draw over 2.5 ms (`tools\latency\screen.ps1` reads it).
For startup and reconnects, the same log marks font setup, SSH connection
and shell startup, the tmux window list and each restored pane. Look for
the first `F` after `M pane-ready <ticks> <pane id>` for the visible pane.
Earlier frames may still be blank. On reattach, measure from `M shell-ended`
to include the one-second retry delay.
`SVBENCHGAP=<ms>` spaces `--bench-render`'s frames (a GPU that presents
straight to the screen waits for the vblank otherwise), and
`SVLOSE=<ms>` simulates device loss on the first frame submitted after
that delay following each GPU start. Combine it with `SVFAILRECREATE=1`
to force both recovery attempts to fail. The log should show `gdi-back`
and a frame even if the shell has gone idle.
`SVSHAREDEVICE=0` gives each window its own Direct3D 11 device,
`SVCOMPBUFS=<n>` caps the composition swapchain's buffers per window and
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
