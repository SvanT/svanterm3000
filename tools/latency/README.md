# Measuring svanterm3000

Tools for keypress latency, CPU and memory, run from PowerShell 7 against
the server in `config.json`. They copy their test scripts (`remote\`) to
`/tmp/svanterm-bench` there and run them in throwaway tmux servers
(`svbench-lat`, `svbench-flood`), never your own tmux session. Test windows
always run one of those scripts (`--exec`), never a login shell, under a
unique `SVTEST-*` title, and are closed by their own process.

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

## Losing the connection: `drop.ps1`

```
.\drop.ps1 -Exe ..\..\target\release\svanterm3000.exe -Mode hang -Seconds 3, 10, 30
```

Needs a bench build. The window connects through a relay on 127.0.0.1
(`SVCONNECT`; the real host key is still checked) and runs a throwaway tmux
pane printing `,` every 250 ms; the trace's wall-clock marks give when the
app said the connection was lost and when output came back. It doesn't
type, and needs no admin rights or server changes. Modes:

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

## Memory: `mem.ps1`, `regions.ps1`

```
.\mem.ps1 -Exe ..\..\bin\release\svanterm3000.exe
.\regions.ps1 -ProcessId <pid>
```

`mem.ps1` reports working set, private bytes, threads, handles and GDI
objects idle, after ~5 s of dense full-screen redraws, and during a pane
flood. It doesn't type, so the machine can be in use. `regions.ps1` breaks
a running process's memory down by region type and the files behind it.

For the renderer's own timings, see `--bench-render` in the main README.
