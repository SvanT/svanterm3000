#!/usr/bin/env python3
# tmux's copy of the screen of every pane in session cc's current window,
# as JSON: cap.py <server name>. Run on the server by check.py.
import json
import subprocess
import sys

name = sys.argv[1]


def tmux(*args):
    return subprocess.run(["tmux", "-L", name, *args], capture_output=True, check=True).stdout


out = {}
fmt = "#{pane_id} #{pane_width} #{pane_height} #{cursor_x} #{cursor_y} #{alternate_on} #{pane_in_mode}"
for line in tmux("list-panes", "-t", "cc", "-F", fmt).decode().splitlines():
    pid, w, h, cx, cy, alt, mode = line.split()
    cap = tmux("capture-pane", "-p", "-e", "-N", "-t", pid)
    out[pid[1:]] = {
        "w": int(w),
        "h": int(h),
        "cursor": [int(cx), int(cy)],
        "alt": alt == "1",
        "in_mode": mode == "1",
        "capture": cap.decode("utf-8", "surrogateescape"),
    }
print(json.dumps(out, ensure_ascii=True))
