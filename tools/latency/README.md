# Measuring svanterm3000

Tools for keypress latency, CPU and memory, run from PowerShell 7 against
the server in `config.json`. They copy their test scripts (`remote\`) to
`/tmp/svanterm-bench` there and run them in throwaway tmux servers
(`svbench-lat`, `svbench-flood`), never your own tmux session. Test windows
always run one of those scripts (`--exec`), never a login shell, under a
unique `SVTEST-*` title, and are closed by their own process.

## Control mode under load

From the repository root, run a bench build through a local relay with
40 ms added round-trip time and a 12 MB/s cap. The test posts keys to
a hidden window and measures time to the echo arriving in SvanTerm.
Use `multi` or `staggered` in place of `hidden` to exercise three splits.

```powershell
cargo build --release --locked --features bench
. .\tools\latency\shaper.ps1
$server = (Get-Content config.json -Raw | ConvertFrom-Json).sshHost.Split('@')[-1]
$env:SVCONNECT = "127.0.0.1:$([Shaper]::Start($server, 22, 40, 12))"
try {
    python -I tools\ctlcheck\check.py --pressure hidden
} finally {
    [Shaper]::Stop()
    Remove-Item Env:SVCONNECT
}
```

## Latency and CPU: `ab.ps1`

```
.\ab.ps1 -Exe ..\..\bin\release\svanterm3000.exe, ..\..\target\release\svanterm3000.exe -Scenario flood
```

Starts each build fresh per round (alternating order), types `,` into it
and times until the echo's pixels change (`Probe.cs`, a Typometer-style
probe), and reports CPU over the same time. Scenarios: `idle`, `flood` (a
base64 flood in the pane below) and `flood-beside` (a flood right beside a
narrow echo pane). A short warm-up run comes first.

It types into the windows and needs them in front: leave the keyboard and
mouse alone (and the screen unlocked) while it runs; it stops when focus is
lost.

What the probe can and can't tell:

- Each screen capture waits for a compositor frame (4.17 ms at 240 Hz), so
  results come in frame steps.
- Before typing it watches the capture area and ignores pixels that change
  on their own, and it aborts if the changed area is bigger than one echo.
- Under a flood the echo itself arrives later (it queues behind the flood
  in tmux and on the connection): measured 2026-11-30 at 4K, idle p50
  7.5 ms, with a pane flooding p50 ~13 ms.

`probe.ps1 -Title <title>` probes a window that's already showing an echo
pane.

`-Windows 0, 131072, 524288` (with `-Modes`, a bench build) runs each mode
once per SSH channel window (`SVWINDOW`, bytes; 0: the app's own adaptive
one). `-FlowLog <dir>` has each run log the window's pings there
(`SVFLOWLOG`) and prints the flood's rate, the window and the ping's round
trip. `-AddRtt 40 -RateMBps 12` connects through `shaper.ps1`, a local relay
that adds round-trip time and caps the rate both ways (a slow or far link,
from home; nothing changes on the server). For example:

```
.\ab.ps1 -Exe ..\..\target\release\svanterm3000.exe -Scenario flood -Modes control -Windows 0, 524288 -AddRtt 40 -FlowLog $env:TEMP\flow -Post
```

`-Modes normal, control` runs one build both ways in each scenario: attached
to tmux normally, and as a control-mode client (`--control`, the scenario
script started with `-C`). `-Post` posts the characters to the window
(`WM_CHAR`, Backspace as DEL) instead of typing them: no focus needed, so
the keyboard stays free, but the window must stay unobscured and the OS
input path is skipped. (A posted `WM_KEYDOWN` would pick up whatever
modifier is held on the real keyboard.)

## Losing the connection: `drop.ps1`

```
.\drop.ps1 -Exe ..\..\target\release\svanterm3000.exe -Mode hang -Seconds 3, 10, 30
```

Needs a bench build. The window connects through a relay on 127.0.0.1
(`SVCONNECT`; the real host key is still checked) and runs a throwaway tmux
pane printing `,` every 250 ms; the trace's wall-clock marks give when the
app said the connection was lost and when output came back. It doesn't
type, and needs no admin rights or server changes. `-Control` runs the
window as a tmux control-mode client (its connection events are marked in
the trace, and only `%output` counts as output). Modes:

- `hang`: the link goes silent (data stops both ways, sockets stay open, as
  on a dead Wi-Fi link), and new connections hang.
- `offline`: the same, but new connections fail at once (no network).
- `sleep`: the app is frozen while the link is silent (a laptop asleep),
  then thawed; the link comes back 5 s later, as Wi-Fi does after waking.
- `dns`: the host name doesn't resolve, from the start.

Measured 2026-11-30:

| Mode | Lost noticed | Output back after the link returns | While down |
|---|---|---|---|
| hang 3-30 s | 2.97-2.98 s | 0.15-0.18 s (1.1 s for 3 s) | a message every 5 s (4 s connect timeout + 1 s) |
| offline 30 s | 2.99 s | 0.41 s | a message every 1 s |
| sleep 10/60 s | 2.0 s after waking | 0.14 s | one message |
| dns 20 s | - | - | a message every 1 s; threads stay at 13 |

Keepalives go every 1 s and 2 missed end the connection.

## tmux normal vs control mode: `ccprobe.ps1`

```
.\ccprobe.ps1 -Mode normal, control, control-pause -Flood -Samples 40 -Rounds 3
```

No window and no typing: it talks to a throwaway tmux (`svbench-cc-*`, an
echo pane over a base64 flood) over OpenSSH's pipes, sends `,` to the echo
pane and times the echo. `normal` attaches through a pty (script(1) on the
server), as the app does; `control` attaches with `tmux -C` (each pane's
output arrives separately); `control-pause` adds `pause-after=1`. It also
reports how many bytes tmux discarded for a client that fell behind.
Measured 2026-11-30, flood below, p50 / p90 / max:

- normal, no discards: 8.0 / 16.6 / 25.7 ms
- normal, tmux discarding (2 of 3 rounds, 204-258 MB thrown away):
  88-94 / 164-170 / 179-247 ms
- control: 9.8-14.2 / 27-51 / 41-589 ms
- control with pause-after=1: 10.0-13.0 / 20-30 / 31-66 ms; never discards

Idle, both modes give ~5 ms.

`ccexplore.ps1` prints what tmux sends a control-mode client, step by step
(attach, split, zoom, history, your bindings via `send-keys -K`, copy mode,
prompts, menus, popups, status line), against a throwaway server running
your `~/.tmux.conf` minus its `run-shell` lines, with `/bin/sh` in every
pane. `-Only <step names>` runs some steps in a fresh session. Found
2026-11-30 with tmux 3.8:

- Attach sends only `%session-changed`. Pane contents come from
  `capture-pane -p -e` (history with `-S -`); layouts come as
  `%layout-change` with the tmux layout string, and zoom shows as a
  one-pane layout with the `Z` flag.
- `send-keys -K` runs your bindings: `M-+` splits, `M-m` zooms, prefix
  `M-b` then `c` makes a window, and `C-Enter`/`S-Enter` reach the pane as
  `\e[13;5u` / `\e[13;2u`. Raw input goes with `send-keys -H`.
- Copy mode and choose-tree only send `%pane-mode-changed`; nothing is
  drawn. `display-menu` and `display-popup` succeed and show nothing.
- The command prompt (`M-.`) traps the client: tmux then takes everything
  it sends as typing into the invisible prompt, and nothing gets a reply.
- `display-message` arrives as `%message`. The status line is available as
  `#{T:status-format[0]}` (tmux style markup) and pushed on change with
  `refresh-client -B`. Pane titles come from `#{T:pane-border-format}`.

## Torn frames: `tear.ps1`

```
.\tear.ps1 -Exe ..\..\bin\release\svanterm3000.exe, ..\..\target\release\svanterm3000.exe -Rounds 2
```

The window's whole background switches between #1a1a1a and #000000 four
times a second (`remote/tear.sh`, no tmux), while screen captures (each
waits for a compositor frame) sample a column of the window. A capture
showing both colors is a frame the compositor showed half-drawn; the
script prints where the color changes for the first few. Nothing is typed,
but keep the test window in front. Measured 2026-12-01 on the 4K monitor
(captures every ~4.2 ms), torn captures per 60 switches:

- rows copied to the window by each drawing thread as it finished them:
  57-63, in up to 15 bands per frame
- drawn into one buffer, then copied by one thread in one batch: 24-28,
  always a single split line (GDI copies to a window aren't atomic for the
  compositor; only a flip-model swap chain would be)

## Memory: `mem.ps1`, `mem-panes.ps1`, `regions.ps1`

```
.\mem.ps1 -Exe ..\..\bin\release\svanterm3000.exe
$env:SVMONITOR='DISPLAY1'; .\mem-panes.ps1 -Exe ..\..\target\release\svanterm3000.exe [-PanesOnly] [-Passes 3]
.\regions.ps1 -ProcessId <pid>
```

`mem.ps1` reports working set, private bytes, threads, handles and GDI
objects idle, after ~5 s of dense full-screen redraws, and during a pane
flood. It doesn't type, so the machine can be in use. `mem-panes.ps1`
compares normal and control mode: idle, a pane flood, and 6 windows of 3
panes with 12,000 lines of history each (`remote/many.sh`), where control
mode is also measured with the visible panes' history loaded (the wheel,
posted) and after scrolling back in every window in turn. `regions.ps1` breaks
a running process's memory down by region type and the files behind it.

For the renderer's own timings, see `--bench-render` in the main README.
