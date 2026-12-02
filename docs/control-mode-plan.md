# tmux control mode: plan

Today the app attaches to tmux like any terminal: tmux draws every pane,
border and the status line into one screen, and the app shows that screen.
In control mode (`tmux -C`) tmux instead sends each pane's output
separately, and the app draws the panes itself.

**Why** (measured 2026-11-30, `tools/latency/ccprobe.ps1` and
`ccexplore.ps1`):

- **No flood stalls.** When a pane floods, tmux in normal mode stops
  updating the whole window and throws output away; the echo of a key typed
  in another pane then took 88-94 ms at the median and up to 247 ms. In
  control mode with `pause-after=1`, tmux pauses only the flooding pane:
  10-13 ms median, 66 ms worst, nothing thrown away.
- **The app knows each pane.** Per-pane scrollback, search and copy that
  never mix in a neighbour's text or border characters; links that never
  run into the next pane; each pane's command, directory and title.
- **The UI is the app's.** Copy mode, search, hints, a command palette and
  layout handling can be designed rather than inherited.

**What tmux keeps doing:** sessions surviving disconnects, the layout,
key bindings (keys go through `send-keys -K`, so `C-hjkl` with its vim
check, `M-h`/`M-l`, `M-+`/`M-_`, `M-m` and prefix `M-b` work unchanged),
and every pane's history on the server.

**What tmux stops showing** (found with `ccexplore.ps1`): copy mode,
choose-tree, menus and popups draw nothing; the command prompt traps the
connection until the app takes those keys over; the status line, borders,
pane titles and active/inactive pane backgrounds must be drawn by the app
(tmux provides their contents and styles).

Normal mode stays available: `config.json` picks the mode, so the switch
is one setting either way until control mode has proven itself.

## Status (2026-12-02): layouts and keys built

The first part of phase 1 is in: `--control` (or `"tmux": { "mode":
"control" }` in `config.json`) runs the window as a control client and
draws what tmux describes, with nothing of our own design yet.

- **Protocol** (`src/tmux/proto.rs`): lines, reply blocks matched to the
  commands sent (only blocks flagged as this client's), notifications,
  `%output` unescaping, quoting for commands and text.
- **Layout** (`layout.rs`): the layout string's panes; with pane titles
  (`pane-border-status` top or bottom) the panes on that edge give a row
  to the title, as tmux does. Control clients get the classic layout
  string; in tmux 3.8 a normal client's `#{window_layout}` is JSON.
- **Panes** (`mod.rs`): a libghostty terminal per pane, replies off,
  seeded in one command line (both screens with `capture-pane -e -N`,
  then cursor and mouse modes) on attach, on resize and after a `%pause`
  (`pause-after=1`, continued at once).
- **Drawing** (`render.rs` `draw_scene`): the panes at their places with
  `window-style`/`window-active-style` backgrounds; borders with tmux 3.8's
  joins (checked against what tmux draws for a normal client, for titles
  off, top and bottom); pane titles from `#{T:pane-border-format}`; the
  status line from `#{T:status-format[0]}` (top, bottom or off, from
  `status`/`status-position`) with the style markup laid out like tmux's
  `format_draw`. Options are subscribed (`refresh-client -B`), so a
  `source-file` or `set` shows within tmux's one-second check.
- **Keys**: by tmux name with `send-keys -K`, so every binding runs as
  if typed; checked live: `C-hjkl` (the `if-shell` vim check),
  `M-h`/`M-l`, `M-+`/`M--`, prefix `M-b` + `c`. `command-prompt` and
  `confirm-before` bindings open a local prompt in the status line
  (labels and `-I` input expanded by tmux, `%%` templates); bindings for
  UI tmux doesn't show a control client (copy mode, choose-tree, menus,
  popups) say so in the status line instead.
- **Mouse and paste**: a click selects a pane; paste goes through a tmux
  buffer (`set-buffer` + `paste-buffer -p -d`, so bracketed paste follows
  the pane), with its quoting checked against tmux's own parser.

Not yet: scrollback, selection and copy, mouse events into panes (vim,
Claude Code), focus events, the wheel, multi-line status, and phase 2.

**Measured** (2026-12-02, `ab.ps1 -Modes normal, control -Post`, the same
build both ways, 3 rounds of 30 samples, keypress to screen on the 240 Hz
panel):

| Scenario | normal p50 / max | control p50 / max | CPU normal / control |
|---|---|---|---|
| idle | 8.7-9.3 / 12.5 ms | 8.9-9.7 / 14.3 ms | 1% / 1% |
| base64 flood below | 10.9-12.2 / 28 ms | 11.0-12.2 / 27 ms | 27-34% / 37-41% |
| flood beside | 11.2-11.6 / 21 ms | 11.9-12.6 / 26 ms | 27-32% / 40-47% |

- Same latency. The flood stalls normal mode had in `ccprobe.ps1` (88-94
  ms) didn't show at these window sizes, so there's nothing to win back
  here yet; control mode costs ~10 points more CPU in a flood, since it
  parses the raw flood (~50 MB/s) rather than tmux's screen updates
  (parsing is ~20% of the UI thread).
- **The SSH window matters.** With russh's 2 MB channel window, half the
  control-mode flood runs had echoes taking 360-625 ms (p90 up to 137 ms):
  tmux passed the echo on at once (its age 0 ms), but it queued behind up
  to a window of flood in flight plus as much in sshd. A smaller window
  bounds that: 512 KB never went over 23 ms in 10 runs (the flood then
  arrives at ~50 MB/s instead of ~70), 256 KB the same at ~34 MB/s, 64 KB
  slower (p50 20 ms: the echo waits for window too). Normal mode needs the
  big window (with 512 KB tmux fell behind: p50 60-127 ms). The connection
  is shared by all windows, so it gets 512 KB when control mode is
  configured (`ssh::WINDOW_CONTROL`), 2 MB otherwise.
- Startup race in the tools, not the app: a test server killed while
  flooding takes seconds to exit, and a new one on its socket meanwhile
  ended with "server exited unexpectedly"; `Stop-RemoteTmux` now waits
  for the processes.

## Phase 1: the core (tmux integration, daily-use parity)

Goal: control mode does everything today's mode does for daily use, plus no
flood stalls. Nothing new to learn: same keys, same look.

### 1. Connection and protocol

- `config.json`: `"tmux": { "mode": "control", "session": "main" }`. The
  window runs `tmux -C new-session -A -s main` on an exec channel (no pty,
  no login shell), instead of a login shell whose `.zshrc` attaches.
- A protocol module (`src/tmux/`): read lines; `%begin`/`%end`/`%error`
  blocks matched to the commands sent, in order; notifications
  (`%output`, `%extended-output`, `%layout-change`, `%window-add`,
  `%window-close`, `%window-renamed`, `%window-pane-changed`,
  `%session-window-changed`, `%session-changed`, `%pane-mode-changed`,
  `%pause`, `%continue`, `%subscription-changed`, `%message`, `%exit`);
  `%output`'s octal escapes decoded to bytes.
- Unit tests from recorded transcripts (`ccexplore.ps1` output).

### 2. The model

- Session, windows (`@id`, name, index, active, zoomed) and panes (`%id`,
  rectangle, title, active, in a mode or not).
- A parser for tmux layout strings (`cf3a,200x50,0,0{100x50,0,0,0,...}`):
  the split tree with each pane's cell rectangle. Zoom arrives as a
  one-pane layout with the `Z` flag.
- On attach and reconnect, build it from `list-windows` / `list-panes`
  with formats; afterwards keep it current from notifications.

### 3. One terminal per pane

- A libghostty-vt terminal per pane, sized to the pane. Output goes to its
  pane's terminal only.
- **Seeding:** `capture-pane -p -e -S -<n>` fills history and screen on
  attach, reconnect and for new panes, plus the cursor position and modes
  (`alternate_on`, cursor and mouse flags, bracketed paste) from pane
  formats, so vim and Claude Code look right straight after attaching.
- **Queries:** tmux is each pane's terminal and answers programs' queries
  itself; the per-pane terminals must not answer too (their reply hook is
  switched off in control mode).
- **Widths:** both tmux and the app track each pane's screen, so they must
  agree on character widths (already matched for emoji). If they ever
  drift, re-seeding a pane from `capture-pane` fixes it.

### 4. Drawing

- The renderer draws a terminal into a rectangle instead of the whole
  window: per-pane row fingerprints, and `ScrollDC` limited to the pane's
  rectangle (so scrolling one pane stays cheap).
- Borders in the cells tmux leaves between panes, with
  `pane-border-style` / `pane-active-border-style`, and the top border
  lines with `#{T:pane-border-format}` (pane index and title).
- Pane backgrounds from `window-style` / `window-active-style`.
- The status line on top from `#{T:status-format[0]}`, subscribed with
  `refresh-client -B` so tmux pushes changes: a parser for the subset of
  tmux style markup it uses (`#[fg=..,bg=..]`, `align`, the window list).
- Sizes: the window's cells minus the status line go to
  `refresh-client -C <cols>x<rows>` on every resize.

### 5. Input

- Keys go as `send-keys -K <name>`: tmux runs bindings as if typed, so
  every existing binding keeps working. Echo measured at ~5 ms idle this
  way, like today.
- Text and paste: `send-keys -l` (paste through tmux's buffer so bracketed
  paste matches what the pane asked for); uploads of pasted and dropped
  files stay as they are.
- **Keys that would open tmux UI** (found from `list-keys` at attach):
  bindings running `command-prompt` or `confirm-before` trap the
  connection, so the app handles them. In phase 1, a minimal prompt line
  that sends the typed command (enough for `M-.`); `copy-mode` bindings
  (`C-f`) enter the app's scrollback view (6).
- Mouse: a click selects the pane (`select-pane`); in a pane that asked for
  mouse events (vim, Claude Code) events are encoded relative to the pane
  and sent raw (`send-keys -H`); otherwise the wheel scrolls (6) and a
  drag selects (6).
- Focus: the active pane gets focus in/out (Claude Code and `cc-unstick`
  use them); how to deliver them to a pane from a control client is the
  first thing to check (see "Check first").

### 6. Scrolling and copying, phase 1 level

Parity with today, not the new design:

- Mouse wheel and Shift+PageUp/PageDown scroll the pane under the mouse or
  the active pane through its own scrollback.
- Mouse drag selects within one pane; Ctrl+C copies, as today; links open
  as today.

### 7. Floods and connection loss

- `refresh-client -f pause-after=1`; on `%pause` the app continues the
  pane (`refresh-client -A '%N:continue'`) and re-seeds its screen from
  `capture-pane`, since output produced while paused isn't sent.
- Reconnect: rebuild the model and all panes from scratch on reattach.
- tmux detaches a control client that falls too far behind; that's
  handled as a reconnect.

### 8. Multiple app windows

Each app window is its own control client of `main` (as each is its own
client today), sharing tmux's current window and active pane.

### Phase 1 done when

- Shells, vim and Claude Code work in splits; `C-hjkl`, `M-h`/`M-l`,
  `M-+`/`M-_`, `M-m`, prefix bindings and `M-.` work.
- The look matches today: status line, borders with titles, active and
  inactive backgrounds.
- Scrolling, mouse selection, copy, links, paste and uploads work.
- Measured (same tools as so far): idle echo no slower than today; with a
  flood in another pane no stalls (ccprobe-style, in the app); CPU and
  memory per flood MB; reconnect (`drop.ps1` modes) as good as today.

## Phase 2: the designed parts

These need design choices and can come one at a time:

- **Copy mode:** keyboard-first and modal, vi keys (`hjkl`, `w`/`b`,
  `v`/`V`, `y`, `/`), per pane, instant on the app's own scrollback.
  Faithful to tmux's copy mode as the baseline, then better.
- **Search:** incremental, every match highlighted in the pane's
  scrollback, `n`/`N`, optional regex.
- **Hints:** one key labels URLs, paths, git hashes and IPs in the visible
  pane; typing a label copies or opens it.
- **Prompt jumps:** with zsh marking prompts (OSC 133), jump between
  commands and copy one command's whole output.
- **Command palette:** fuzzy-searched tmux actions (break out, join, swap,
  rename, layouts, synchronize panes), each showing its existing key
  binding read from tmux, to learn the keys.
- **Native prompt** and confirmations, replacing the phase 1 minimal one.
- **Window and session picker**, replacing choose-tree.
- **Layout by hand:** drag a pane onto another's edge (`join-pane`), onto
  another pane (`swap-pane`), smooth border resizing, window tabs.
- **Per-pane notices:** a pane's bell or activity, "Claude Code is waiting"
  in a background pane.
- Retry backoff while offline.

## Check first (before phase 1 code)

Quick experiments with the probe tools, a throwaway tmux and no real
session:

- **Focus events:** how a control client gives the active pane focus
  in/out.
- **Seeding:** `capture-pane` for a pane in the alternate screen (vim,
  Claude Code), and which pane formats restore cursor and modes.
- **Keys:** `send-keys -K` for every key, including plain text, versus
  `-l` for text (which bypasses bindings); Alt and Ctrl combinations,
  function keys, keypad.
- **Size policy:** with another client (e.g. a phone) attached in normal
  mode, which size wins (`window-size`), and what a control client of a
  different size sees.
- **Raw output:** confirm 24-bit colour, hyperlinks (OSC 8) and OSC 52
  arrive in `%output` untouched.
