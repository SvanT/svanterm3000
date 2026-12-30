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
- **Panes** (`pane.rs`): a libghostty terminal per pane, replies off,
  seeded in one command line (both screens with `capture-pane -e -N -F`,
  then the cursor and `#{pane_private_modes}`: mouse, focus, bracketed
  paste, cursor keys), insert mode and pane and cursor colors on attach,
  on resize and when continuing after a `%pause`.
  The same command line captures any unfinished escape with
  `capture-pane -pPC`. The app replays it last. tmux omits partial UTF-8
  characters, so a continuation byte at the start of fresh output
  triggers another capture of that pane.
- **Drawing** (`render.rs` `draw_scene`; what's around the panes is laid
  out in `decor.rs`): the panes at their places with
  `window-style`/`window-active-style` backgrounds; borders with tmux 3.8's
  joins (checked against what tmux draws for a normal client, for titles
  off, top and bottom); pane titles from `#{T:pane-border-format}`; the
  status line from `#{T:status-format[0]}` (top, bottom or off, from
  `status`/`status-position`) with the style markup laid out like tmux's
  `format_draw`. Options are subscribed (`refresh-client -B`), so a
  `source-file` or `set` shows within tmux's one-second check. A title
  change from an application refreshes its own pane immediately when
  titles are enabled and its window is visible. Window switches and
  layout changes refresh the current window's titles.
- **Keys** (`keys.rs`, prompts in `prompt.rs`, copy mode's glue in
  `copy.rs`): by tmux name with `send-keys -K`, so every binding runs as
  if typed; checked live: `C-hjkl` (the `if-shell` vim check),
  `M-h`/`M-l`, `M-+`/`M--`, prefix `M-b` + `c`. `command-prompt` and
  `confirm-before` bindings open a local prompt in the status line
  (labels and `-I` input expanded by tmux, `%%` templates; `-P` over the
  pane's last row); `copy-mode` bindings open the app's copy mode (see
  Copy mode below); bindings for other UI tmux doesn't show a control
  client (choose-tree, menus, popups) say so in the status line instead.
- **Paste** goes through a temporary named tmux buffer. tmux expands the
  recipient list at paste time and runs `paste-buffer -p` for each pane
  so synchronized panes can use different bracketed paste modes.
- **Mouse** (per pane, as tmux's default mouse bindings do it): any button
  selects the pane under it. A pane whose program asked for the mouse (vim,
  Claude Code) gets its events, encoded for the pane's own cells and sent
  with `send-keys -l` or, for synchronized panes, a targeted raw
  `paste-buffer` to avoid broadcasting the report. tmux checks synchronization
  at delivery and parses only the chosen command. Motion is sent once per
  cell. Otherwise, as tmux's default mouse bindings, the wheel, a drag and
  a double or triple click go into copy mode, and a click opens a link
  (hovering underlines it); Shift keeps the mouse local: the app's own
  selection, copied with Ctrl+C.
- **Scrollback** is copy mode's: the wheel up and Shift+PgUp enter it
  (`copy-mode -e`); in an alternate screen without the mouse (less, man)
  the wheel sends Up/Down as normal mode does. Entering loads all of
  tmux's history in the same capture as the screen. The `W` flag on a
  row lets the terminal wrap onto the next row. Older tmux versions
  join wrapped rows with `capture-pane -J`.
  Until then panes keep no scrollback: it would go unused, and keeping it
  cost ~25% more parse time in a flood. Only the shown window's panes keep
  it: a window going out of view drops its panes' history (unless in copy
  mode), so memory stays at one window's worth.
- **Focus**. With `focus-events` on, tmux treats a control client as
  focused and sends focus reports to programs that enabled mode 1004.
  SvanTerm reports Windows focus changes and corrects tmux's focus-in
  after a background attach or pane switch. While several clients share
  a session, SvanTerm assumes another client may be focused.
- **One path for both modes** (`src/panes.rs`): the window deals only in
  panes. Normal mode is one pane covering the window (`src/direct.rs`:
  its terminal, bytes straight to the connection); control mode is
  tmux's panes (`tmux::Client`). main.rs's drawing, keys, paste, focus
  and mouse (selection, links, reports, wheel, Shift+PgUp) are the same
  code for both; `render.rs` draws both through `draw_scene`. A
  direct terminal keeps no history, so the wheel and Shift+PgUp go to
  the program as before.
- **Reconnect** (`drop.ps1 -Control`, a throwaway pane printing `,` every
  250 ms) is as normal mode's: a silent link is noticed after 2.9 s, and
  output is back 146-153 ms after the link returns from 10 and 30 s
  drops (1.06 s from a 3 s drop: the 1 s wait before retrying). Reattach
  and reseed take ~20 ms of that. Offline 10 s: a retry every 1 s, back
  209 ms after; a frozen app (sleep 10 s): noticed 2.0 s after waking,
  back 157 ms after the link.
- **Several app windows** are several control clients of the session:
  input from either reaches the panes, a window switch in one moves the
  other, and closing one leaves the other attached (checked live, two
  windows of different sizes). tmux sizes the window to the client used
  last (`window-size latest`, the user's setting), as in normal mode. A
  bigger app window then draws the smaller layout at its top left; a
  smaller one pans, as tmux does for a normal client: its view of the
  layout is centred on the active pane's cursor, kept inside the layout
  (`view_offset`, tmux's `tty_window_offset1`). Panes cut by the view's
  edges are drawn from their first column and row in view (`PaneView`
  `sx`/`sy`); mouse and links work in pane cells (`panes::Place`).
  Checked live: the right pane's cursor at its bottom shows in the small
  window, and a click in its left part selects the left pane.
- **Memory** (`mem-panes.ps1`, DISPLAY1-sized window, private MB):
  idle 80.5 normal / 80.1 control; flood 84.1 / 81.1; 6 windows of 3
  panes 82-84 / 86-88 (a terminal per pane: ~0.1 MB each). With the
  visible 3 panes' history loaded (10,000 lines each) 103; after
  scrolling back in all 6 windows in turn 130-132, the same after three
  passes (working set 89 MB). Before windows dropped their history when
  hidden, that came to 186 MB and grew with every window scrolled.

- **Copy mode** (2026-12-03, replacing the Ctrl+Shift+F find bar): a port
  of tmux 3.8's copy mode (`src/copymode.rs`) run by the user's
  `copy-mode-vi` bindings, drawn in tmux's styles, copying to the
  clipboard and a tmux buffer; checked against tmux with
  `tools/copymode/diff.py` (160 cases the same). See the README's Copy
  mode.

- **Checked against tmux** (2026-12-06, `tools/ctlcheck`, see the
  README): three panes of a throwaway server run the same scenarios at
  once, written in random chunk sizes; the app's screens (text, every
  character's style, cursor, alternate screen) are compared with
  `capture-pane -e -N`. Its first run found the garbled fast output
  (`%output` lines that split a UTF-8 character were dropped, fixed in
  2034d54). Every difference since came from libghostty-vt and tmux
  reading the same bytes differently (`--replay` gives the same without
  the window), each an edge case with a KNOWN scenario of its own:
  empty SGR parameters, the background of a line scrolled in by an
  autowrap, DECSTBM in origin mode, IL/DL's cursor and outside the scroll
  region, CHT/HPR/VPR/mode 1048 (not in tmux), REP past the line's end
  or after a control, mixed or repeated alternate-screen modes, the saved
  cursor (per screen and with a pending wrap in libghostty-vt), extra
  parameters, and one tmux quirk (a line-drawing cell rewritten with only
  a new underline colour keeps the old one; another puts a combining mark
  in the last column, autowrap off, on the cell before). Of these, the wrapped
  line's background is the one likely to show: coloured lines wrapping
  at the bottom of a pane (a diff, say) get a full-width background in
  the app and not in tmux.

Not yet: tmux's right-click menus and middle-click
paste, multi-line status, regular-expression search, and phase 2.

Checked live (mouse input posted to the window, a throwaway tmux server):
reports arrive in the pane with its own coordinates (cell 5,3 as SGR
`6;4`), wheel and focus reports too; the wheel moves `less` by 3 rows a
notch; history loads on the first notch and shows `[6/2953]`, scrolls to
its top and back; selections stay in their pane, scrolled or not. Not
checked live: hover (a posted mouse move gets an immediate
WM_MOUSELEAVE), Ctrl+C (the clipboard), Shift+PgUp (posted keys don't
carry Shift).

**Measured** (2026-12-02, `ab.ps1 -Modes normal, control -Post`, the same
build both ways, 3 rounds of 30 samples, keypress to screen on the 240 Hz
panel):

| Scenario | normal p50 / max | control p50 / max | CPU normal / control |
|---|---|---|---|
| idle | 8.7-9.3 / 12.5 ms | 8.9-9.7 / 14.3 ms | 1% / 1% |
| base64 flood below | 10.9-12.2 / 28 ms | 11.0-12.2 / 27 ms | 27-34% / 37-41% |
| flood beside | 11.2-11.6 / 21 ms | 11.9-12.6 / 26 ms | 27-32% / 40-47% |

- Mouse and scrollback (A/B against the build before them, control mode,
  base64 flood, 3 rounds): p50 17.5-20.1 vs 16.8-20.9 ms, CPU 21-22% both.
- One path for both modes (A/B against the build before it, 3 rounds,
  DISPLAY1 at ~17 ms that day for both builds): idle p50 normal 16.6-19.8
  -> 16.6-17.8, control 17.2-17.4 -> 17.7-19.3 ms; flood normal
  18.6-20.2 -> 18.1-21.9 (CPU 18-20 -> 15-19%), control 17.0-21.2 ->
  16.3-20.8 (CPU 22-24 -> 21-25%). `--bench-render` (GDI, the steady
  one): every scenario within 2-3% and 0 px differ. Normal-mode selection
  draws pixel-identical to before. One change: mouse motion reports
  now come once per cell (per pixel in mode 1016) in normal mode too, as
  xterm and tmux send them; before, every WM_MOUSEMOVE sent one.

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
- On the 4K (60 Hz, so results come in ~16.7 ms frames), same runs:
  idle 16.4-19.9 vs 16.3-16.6 ms p50; flood below normal 20.6-22.2 p50,
  max 30-42 ms, control 16.5-18.1 p50, max 27-28 ms; flood beside
  17.6-18.1 vs 16.2-19.1 p50, max 23-30 vs 23-29 ms. No stalls in either
  mode: normal mode's tmux never fell behind in the app (it did in
  `ccprobe.ps1`'s raw pipes). So control mode's case is the per-pane
  features, not latency.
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
- In one read, combine window additions and removals into one window
  list request and one status request. Apply consecutive layout changes
  together before the next output, reply or other notification, or at
  the end of the read. A pane that shrank and grew back still needs a
  snapshot because tmux may have rewrapped it.

### 3. One terminal per pane

- A libghostty-vt terminal per pane, sized to the pane. Output goes to its
  pane's terminal only.
- On attach and reconnect, capture the active window first, then its
  neighbours in tab order. Keep only the layout for other quiet panes
  until they produce output or become visible. Restore cursor position
  and modes from pane formats alongside the screen. Load history on
  demand when entering copy mode.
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
  and sent to that pane. Otherwise the wheel scrolls (6) and a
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

- Keep `pause-after=1` as a fallback. Ask tmux to pause a busy pane
  early if its own output is late, or if a hidden pane is flooding.
  The program keeps running and tmux keeps its history.
- Continue visible panes immediately. For hidden panes, subscribe to
  `pane_output_generation` once a second and continue when two samples
  match or the pane comes into view. Capture the screen again because
  tmux skips output while paused. A frozen copy view waits until exit.
- Rebuild the window list on reattach and restore panes as above.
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
  Faithful to tmux's copy mode as the baseline, then better. Baseline
  done (2026-12-03, in control mode).
- **Search:** incremental, every match highlighted in the pane's
  scrollback, `n`/`N`, optional regex. Done in copy mode as tmux does it;
  left: regex, all panes.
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
