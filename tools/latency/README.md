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

## Network drops: `drop.ps1`

```
.\drop.ps1 -Exe ..\..\target\release\svanterm3000.exe -Drops 3, 10, 30
```

Needs a bench build. The window connects through a relay on 127.0.0.1
(`SVCONNECT`; the real host key is still checked), and the relay silently
stops passing data both ways for each drop's length, as a dead Wi-Fi link
would. A throwaway tmux pane prints `,` every 250 ms; the trace's
wall-clock marks give when the app said the connection was lost and when
output came back. It doesn't type, and needs no admin rights or server
changes. Measured 2026-11-30: lost noticed after ~3.0 s (keepalives every
1 s, 2 missed), output back 0.2 s after the link returns (1.1 s for drops
shorter than the 1 s reconnect wait plus connect). During a long drop it
retries every 5 s (4 s connect timeout, 1 s wait), with a message each time.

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
