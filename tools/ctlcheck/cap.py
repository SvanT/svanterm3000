#!/usr/bin/env python3
# tmux's copy of the screen of every pane in the current window,
# as JSON: cap.py <server name> [session]. Run on the server by check.py.
import json
import re
import subprocess
import sys

name = sys.argv[1]


def tmux(*args):
    return subprocess.run(["tmux", "-L", name, *args], capture_output=True, check=True).stdout


out = {}
fmt = "#{pane_id} #{pane_width} #{pane_height} #{cursor_x} #{cursor_y} #{alternate_on} #{pane_in_mode}"
fmt += " #{pane_active} #{pane_left} #{pane_top} #{window_zoomed_flag} #{pane_tabs} #{pane_private_modes}"
fmt += " #{pane_fg} #{pane_bg} #{cursor_colour} #{cursor_shape}"
session = sys.argv[2] if len(sys.argv) > 2 else "cc"
for line in tmux("list-panes", "-t", session, "-F", fmt).decode().splitlines():
    pid, w, h, cx, cy, alt, mode, active, left, top, zoom, tabs, modes, *colors = line.split(" ")
    if zoom == "1" and active == "0":
        continue
    cap = tmux("capture-pane", "-p", "-e", "-N", "-t", pid)
    if len(sys.argv) > 2 and b"\t" in cap:
        # Lifecycle tests resize panes with custom tabs. The current stops
        # needn't match the widths already stored in the grid.
        grid = tmux("capture-pane", "-pR", "-t", pid)
        widths = re.findall(rb"data=\((\d+),\d+, *\) flags=TAB\[", grid)
        if len(widths) == cap.count(b"\t"):
            sizes = iter(widths)
            cap = re.sub(rb"\t", lambda _: b" " * int(next(sizes)), cap)
    out[pid[1:]] = {
        "active": active == "1",
        "colors": colors[:3],
        "shape": colors[3] if len(colors) > 3 else "",
        "tabs": [int(x) for x in tabs.split(",") if x],
        "modes": [int(x) for x in modes.split(",") if x],
        "left": int(left),
        "top": int(top),
        "w": int(w),
        "h": int(h),
        "cursor": [int(cx), int(cy)],
        "alt": alt == "1",
        "in_mode": mode == "1",
        "capture": cap.decode("utf-8", "surrogateescape"),
    }
print(json.dumps(out, ensure_ascii=True))
