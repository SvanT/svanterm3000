"""Does control mode show what tmux has? Runs scenarios (gen.py) in the
panes of a throwaway tmux server on dev.svant.se, shown by a bench build of
the app in control mode on DISPLAY1, then compares every pane's screen as
the app has it (WM_APP_DUMP_PANES -> SVPANEDUMP) with tmux's own copy
(capture-pane -e): text, colours and attributes, cursor, size, alternate
screen.

    python tools/ctlcheck/check.py [--exe PATH] [--scenarios a,b] [--seeds N]
    python tools/ctlcheck/check.py --lifecycle
    python tools/ctlcheck/check.py --resize
    python tools/ctlcheck/check.py --multi
    python tools/ctlcheck/check.py --input
    python tools/ctlcheck/check.py --sync
    python tools/ctlcheck/check.py --clipboard
    python tools/ctlcheck/check.py --drag
    python tools/ctlcheck/check.py --bindings
    python tools/ctlcheck/check.py --status
    python tools/ctlcheck/check.py --titles
    python tools/ctlcheck/check.py --pressure hidden
    python tools/ctlcheck/check.py --restore 100
    python tools/ctlcheck/check.py --soak 40
    python tools/ctlcheck/check.py --layouts 100
    python tools/ctlcheck/check.py --tui
    python tools/ctlcheck/check.py --editor
    python tools/ctlcheck/check.py --keyboard
    python tools/ctlcheck/check.py --mouse
    python tools/ctlcheck/check.py --pacing hidden
    python tools/ctlcheck/check.py --latency idle
    python tools/ctlcheck/check.py --prompts

Writes a report and each difference's details to tools/ctlcheck/out/ (not
in git). No window takes focus; nothing touches tmux session main or the
user's tmux config (the server runs with -f /dev/null)."""

import argparse
import base64
import ctypes
import hashlib
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
import uuid
from ctypes import wintypes

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SSH = r"C:\Windows\System32\OpenSSH\ssh.exe"
SCP = r"C:\Windows\System32\OpenSSH\scp.exe"
HOST = "dev.svant.se"
SCENARIOS = ["table", "sgr", "sgrempty", "ilcolumn", "wrapbg", "originmargin", "notintmux", "repwrap", "repcontrol", "altmix", "acsuc", "nowrapcombine", "altagain", "scwrap", "scscreen", "extraparams", "iloutside", "wide", "cursor", "alt", "flood", "fuzz"]
# Differences that are libghostty-vt's reading of the output, not the app
# losing or misplacing it: reported as KNOWN, not counted.
KNOWN = {
    "notintmux": "CHT (CSI n I), HPR (CSI n a), VPR (CSI n e) and mode 1048 (save and restore the cursor): tmux doesn't implement them; libghostty-vt does",
    "repwrap": "REP (CSI n b) past the line's end: tmux stops at the last column; libghostty-vt wraps on, like any text",
    "repcontrol": "REP (CSI n b) after a control character, a sequence or a string: tmux has forgotten the character by then and does nothing; libghostty-vt repeats it",
    "altmix": "repeatedly mixing alternate-screen modes 47, 1047 and 1049 can restore different text or cursor positions in tmux and libghostty-vt",
    "acsuc": "a line-drawing character written again over itself with only the underline colour changed: tmux keeps the old cell (it doesn't count the underline colour as a change there); libghostty-vt takes the new one",
    "nowrapcombine": "autowrap off and a character in the last column: tmux puts a combining mark that follows on the cell before it; libghostty-vt on the character (as xterm)",
    "altagain": "mode 1049 set while set, or reset while reset: libghostty-vt clears the screen or restores the cursor again (as xterm), tmux does nothing",
    "scwrap": "the cursor saved (DECSC) with a wrap pending at the line's end: libghostty-vt saves the pending wrap too (as xterm), so the next character after the restore wraps; tmux doesn't, and it overwrites the last column",
    "scscreen": "the cursor saved on one screen (main or alternate) and restored on the other: libghostty-vt keeps one saved cursor per screen (as xterm), tmux one for both",
    "extraparams": "a sequence that takes one parameter given two (CSI 1;2 A and most others): libghostty-vt ignores it, tmux uses the first",
    "iloutside": "IL/DL with the cursor outside the scroll region: libghostty-vt does nothing (as xterm); tmux inserts or deletes from the cursor to the screen's bottom",
    "sgrempty": "libghostty-vt skips an empty SGR parameter; tmux (and ECMA-48) read it as 0, a reset",
    "wrapbg": "a line scrolled in by an autowrap: libghostty-vt fills it with the current background, tmux with the default one",
    "originmargin": "a scroll region set in origin mode: libghostty-vt homes the cursor to the region's top (as xterm does), tmux to the screen's",
    "ilcolumn":"IL/DL: libghostty-vt moves the cursor to column 1 (as the VT510 manual has it); tmux leaves it where it was",
}
WM_CLOSE = 0x0010
WM_APP_DUMP_PANES = 0x8000 + 5

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.FindWindowW.restype = wintypes.HWND
user32.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]


def remote(cmd, check=True):
    # No stdin (an inherited one can keep ssh open after the command ends),
    # and a limit, so a dropped connection fails the run instead of hanging.
    p = subprocess.run([SSH, "-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", HOST, cmd], capture_output=True, timeout=300)
    if check and p.returncode != 0:
        raise RuntimeError(f"ssh {cmd!r}: {p.stderr.decode(errors='replace')}")
    return p.stdout.decode("utf-8", "surrogateescape")


def scp(*paths):
    subprocess.run([SCP, "-q", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", *paths], check=True, stdin=subprocess.DEVNULL, timeout=300)


# --- tmux's capture-pane -e, as cells -----------------------------------

BASIC = {**{30 + i: f"p{i}" for i in range(8)}, **{90 + i: f"p{8 + i}" for i in range(8)}}
FLAGS = {1: "bold", 2: "dim", 3: "italic", 5: "blink", 7: "reverse", 8: "hidden", 9: "strike", 53: "overline"}
OFF = {22: ("bold", "dim"), 23: ("italic",), 25: ("blink",), 27: ("reverse",), 28: ("hidden",), 29: ("strike",), 55: ("overline",)}
ORDER = ["bold", "italic", "dim", "blink", "reverse", "hidden", "strike", "overline"]
# The DEC special graphics set (ESC ( 0), as xterm draws it.
DEC_GRAPHICS = dict(zip("`abcdefghijklmnopqrstuvwxyz{|}~", "◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·"))


class Pen:
    def __init__(self):
        self.fg = self.bg = self.uc = None
        self.flags = set()
        self.us = 0

    def key(self):
        w = []
        if self.fg:
            w.append(f"fg={self.fg}")
        if self.bg:
            w.append(f"bg={self.bg}")
        w += [f for f in ORDER if f in self.flags]
        if self.us:
            w.append(f"us={self.us}")
        if self.uc:
            w.append(f"uc={self.uc}")
        return " ".join(w)

    def sgr(self, params):
        # params: a list of lists (colon sub-parameters).
        if not params:
            params = [[0]]
        i = 0

        def colour(j):
            # 38;5;n / 38;2;r;g;b, or with colons: 38:5:n / 38:2::r:g:b.
            p = params[j]
            if len(p) > 1:
                sub = p[1:]
                if sub[0] == 5 and len(sub) >= 2:
                    return f"p{sub[1]}", 0
                if sub[0] == 2 and len(sub) >= 4:
                    rgb = sub[-3:]
                    return "#%02x%02x%02x" % tuple(rgb), 0
                return None, 0
            if j + 1 < len(params) and params[j + 1][0] == 5 and j + 2 < len(params):
                return f"p{params[j + 2][0]}", 2
            if j + 1 < len(params) and params[j + 1][0] == 2 and j + 4 < len(params):
                return "#%02x%02x%02x" % (params[j + 2][0], params[j + 3][0], params[j + 4][0]), 4
            return None, 0

        while i < len(params):
            p = params[i]
            n = p[0]
            if n == 0:
                self.__init__()
            elif n == 5 and p[1:] == [3]:
                # tmux's capture-pane writes overline (53) as 5:3.
                self.flags.add("overline")
            elif n in FLAGS:
                self.flags.add(FLAGS[n])
            elif n in OFF:
                self.flags.difference_update(OFF[n])
            elif n == 4:
                self.us = p[1] if len(p) > 1 else 1
            elif n == 21:
                self.us = 2
            elif n == 24:
                self.us = 0
            elif n in BASIC:
                self.fg = BASIC[n]
            elif 40 <= n <= 47 or 100 <= n <= 107:
                self.bg = BASIC[n - 10]
            elif n == 39:
                self.fg = None
            elif n == 49:
                self.bg = None
            elif n == 59:
                self.uc = None
            elif n in (38, 48, 58):
                c, skip = colour(i)
                if n == 38:
                    self.fg = c
                elif n == 48:
                    self.bg = c
                else:
                    self.uc = c
                i += skip
            i += 1


def parse_capture(text, h):
    """Rows of (codepoint, style) from capture-pane -p -e -N output. Its
    SGR runs on from line to line: a line starts with the pen the last one
    left."""
    rows = []
    pen = Pen()
    acs = False
    for line in text.split("\n")[:h]:
        row = []
        i = 0
        while i < len(line):
            c = line[i]
            if c in "\x0e\x0f":
                # Line drawing: tmux keeps such cells as the ASCII they were
                # written as, and capture-pane -e brackets them in SO/SI.
                acs = c == "\x0e"
                i += 1
            elif c == "\x1b" and i + 1 < len(line) and line[i + 1] == "[":
                j = i + 2
                while j < len(line) and not ("\x40" <= line[j] <= "\x7e"):
                    j += 1
                if j < len(line) and line[j] == "m":
                    body = line[i + 2 : j]
                    params = [[int(x) if x.isdigit() else 0 for x in part.split(":")] for part in body.split(";")] if body else []
                    pen.sgr(params)
                i = j + 1
            elif c == "\x1b" and i + 1 < len(line) and line[i + 1] == "]":
                # OSC (hyperlinks): up to BEL or ST.
                j = i + 2
                while j < len(line) and line[j] != "\x07" and not (line[j] == "\x1b" and j + 1 < len(line) and line[j + 1] == "\\"):
                    j += 1
                i = j + (1 if j < len(line) and line[j] == "\x07" else 2)
            else:
                row.append((DEC_GRAPHICS.get(c, c) if acs else c, pen.key()))
                i += 1
        rows.append(row)
    while len(rows) < h:
        rows.append([])
    return rows


def app_rows(pane):
    """The app's rows as (codepoint, style): a cell's text, codepoint by
    codepoint, the right halves of wide characters left out (tmux's capture
    leaves them out too)."""
    rows = []
    for row in pane["rows"]:
        out = []
        for text, style in row:
            for c in text:
                out.append((c, style))
        rows.append(out)
    return rows


def app_cols(pane):
    """Each of app_rows()'s codepoints' column."""
    return [[x for x, (text, _) in enumerate(row) for _ in text] for row in pane["rows"]]


def expand_tabs(t, cols, w, stops):
    """tmux keeps the blank cells a tab moved over as one tab, and its
    capture prints a \\t: as the blank cells, up to the next tab stop
    from the column the app has there."""
    out = []
    for c, s in t:
        if c == "\t":
            i = len(out)
            col = cols[i] if i < len(cols) else (cols[-1] + 1 if cols else 0)
            stop = next((x for x in stops if x > col), w - 1)
            out += [(" ", "")] * max(1, stop - col)
        else:
            out.append((c, s))
    return out


def show(row):
    return "".join(c for c, _ in row)


def compare(tm, app):
    """Differences between tmux's pane and the app's, as text lines."""
    diffs = []
    if (tm["w"], tm["h"]) != (app["w"], app["h"]):
        diffs.append(f"size: tmux {tm['w']}x{tm['h']}, app {app['w']}x{app['h']}")
    # With a wrap pending (the last column just written) tmux has the
    # cursor one past the edge; libghostty-vt keeps it on the last column.
    cursor = [min(tm["cursor"][0], tm["w"] - 1), tm["cursor"][1]]
    if cursor != app["cursor"]:
        diffs.append(f"cursor: tmux {tm['cursor']}, app {app['cursor']}")
    if tm["alt"] != app["alt"]:
        diffs.append(f"alternate screen: tmux {tm['alt']}, app {app['alt']}")
    t_rows = parse_capture(tm["capture"], tm["h"])
    a_rows, a_cols = app_rows(app), app_cols(app)
    text_rows = style_rows = 0
    for y, (t, a) in enumerate(zip(t_rows, a_rows)):
        t = expand_tabs(t, a_cols[y], tm["w"], tm.get("tabs", range(8, tm["w"], 8)))
        # tmux leaves trailing default cells out at times; compare to the
        # last cell either shows.
        def trim(row):
            n = len(row)
            while n and row[n - 1] == (" ", ""):
                n -= 1
            return row[:n]

        t, a = trim(t), trim(a)
        if show(t) != show(a):
            text_rows += 1
            if text_rows <= 16:
                diffs.append(f"row {y} text:\n    tmux {show(t)!r}\n    app  {show(a)!r}")
            continue
        bad = [(x, tc, ts, as_) for x, ((tc, ts), (_, as_)) in enumerate(zip(t, a)) if ts != as_]
        if bad:
            style_rows += 1
            if style_rows <= 8:
                x, c, ts, as_ = bad[0]
                diffs.append(f"row {y} style ({len(bad)} chars), first at char {x} {c!r}:\n    tmux {ts!r}\n    app  {as_!r}")
    if text_rows > 16:
        diffs.append(f"... {text_rows} rows with different text in all")
    if style_rows > 8:
        diffs.append(f"... {style_rows} rows with different styles in all")
    return diffs


def compare_vt(want, app):
    """Differences between two of the app's pane dumps: what libghostty-vt
    makes of the output given straight to it, and what the app shows."""
    diffs = []
    for what in ("w", "h", "cursor", "alt"):
        if want[what] != app[what]:
            diffs.append(f"{what}: libghostty-vt {want[what]}, app {app[what]}")
    rows = 0
    for y, (w, a) in enumerate(zip(want["rows"], app["rows"])):
        if w != a:
            rows += 1
            if rows <= 8:
                x = next(x for x, (c, d) in enumerate(zip(w, a)) if c != d)
                diffs.append(f"row {y}, first at column {x}: libghostty-vt {w[x]}, app {a[x]}\n    libghostty-vt {show(w)!r}\n    app           {show(a)!r}")
    if rows > 8:
        diffs.append(f"... {rows} rows differ in all")
    return diffs


# --- replaying output without the window -----------------------------------


def vt(exe, data, cols, rows, work):
    """The app's pane terminal (made as control mode makes them) given the
    bytes straight, no window or connection: its screen as the app dumps
    it."""
    # The pane's tty turns \n into \r\n (onlcr) before tmux, and so the
    # app, gets it.
    tty = os.path.join(work, "in-tty")
    with open(tty, "wb") as f:
        f.write(data.replace(b"\n", b"\r\n"))
    out = os.path.join(work, "app.json")
    if os.path.exists(out):
        os.remove(out)
    subprocess.run([exe, "--bench-vt", tty, f"{cols}x{rows}", out], check=True, stdin=subprocess.DEVNULL, timeout=60)
    with open(out, encoding="utf-8") as f:
        return json.load(f)[0]


class Replay:
    """The same bytes into a fresh tmux pane (on the server) and into the
    app's pane terminal (--bench-vt, no window or connection)."""

    def __init__(self, exe, cols, rows):
        self.exe, self.cols, self.rows = exe, cols, rows
        # (Its own directory: two runs at once mustn't share files.)
        self.work = os.path.join(HERE, "out", "replay", str(os.getpid()))
        os.makedirs(self.work, exist_ok=True)
        self.name = f"svbench-ctlb{os.getpid()}"
        self.rdir = f"/tmp/svanterm-bench/{self.name}"
        remote(f"mkdir -p {self.rdir}")
        scp(os.path.join(HERE, "cap.py"), f"{HOST}:{self.rdir}/")

    def run(self, data):
        """(differences, tmux's pane, the app's pane)."""
        r, name = self.rdir, self.name
        path = os.path.join(self.work, "in")
        with open(path, "wb") as f:
            f.write(data)
        scp(path, f"{HOST}:{r}/in")
        # (A session no client is attached to has no status line: the pane
        # is the whole -x by -y.)
        tm = next(iter(json.loads(remote(
            f"rm -f {r}/done; tmux -L {name} kill-server 2>/dev/null; "
            f"tmux -L {name} -f /dev/null new-session -d -s cc -x {self.cols} -y {self.rows} 'cat {r}/in; touch {r}/done; exec sleep 1000000'; "
            f"while [ ! -f {r}/done ]; do sleep 0.05; done; sleep 0.2; python3 {r}/cap.py {name}; tmux -L {name} kill-server"
        )).values()))
        app = vt(self.exe, data, self.cols, self.rows, self.work)
        return compare(tm, app), tm, app

    def close(self):
        remote(f"tmux -L {self.name} kill-server 2>/dev/null; rm -rf {self.rdir}", check=False)
        shutil.rmtree(self.work, ignore_errors=True)


def bisect(exe, spec):
    """The first byte of a scenario's output after which tmux and
    libghostty-vt disagree."""
    scen, seed, cols, rows = spec.split()
    data = subprocess.run([sys.executable, "-I", os.path.join(HERE, "gen.py"), scen, seed, cols, rows], capture_output=True, check=True).stdout
    rp = Replay(exe, cols, rows)
    cache = {}

    def differs(n):
        if n not in cache:
            cache[n] = rp.run(data[:n])[0]
            print(f"  {n:8} bytes: {'differ' if cache[n] else 'same'}", flush=True)
        return cache[n]

    try:
        if differs(0):
            print("with no output at all they differ already: " + "; ".join(differs(0)))
            return
        if not differs(len(data)):
            print("replayed whole, tmux and the app agree: the live difference came from the way the output arrived")
            return
        lo, hi = 0, len(data)
        while hi - lo > 1:
            mid = (lo + hi) // 2
            if differs(mid):
                hi = mid
            else:
                lo = mid
        print(f"\nfirst difference after byte {hi} of {len(data)}; the bytes before and the one that tips it:")
        print(f"  {data[max(0, hi - 160):hi - 1]!r}")
        print(f"  >>> {data[hi - 1:hi]!r} <<<  then {data[hi:hi + 40]!r}")
        print("\n  " + "\n  ".join(differs(hi)))
    finally:
        rp.close()


def probe(exe, text, size):
    """Bytes (a Python string literal's escapes: \\x1b[3g) into both; what
    each makes of them."""
    cols, rows = size.split("x")
    data = text.encode("latin-1", "backslashreplace").decode("unicode_escape").encode("utf-8")
    rp = Replay(exe, cols, rows)
    try:
        diffs, tm, app = rp.run(data)
        print(f"tmux cursor {tm['cursor']} alt {tm['alt']}; app cursor {app['cursor']} alt {app['alt']}")
        t_rows, a_rows = parse_capture(tm["capture"], tm["h"]), app_rows(app)
        for y in range(min(int(rows), 6)):
            print(f"  row {y}: tmux {show(t_rows[y])!r}\n         app  {show(a_rows[y])!r}")
        print("same" if not diffs else "differ:\n  " + "\n  ".join(diffs))
    finally:
        rp.close()


# --- running it ----------------------------------------------------------


def second_window(hwnd, title):
    user32.FindWindowExW.argtypes = [wintypes.HWND, wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR]
    user32.FindWindowExW.restype = wintypes.HWND
    user32.PostMessageW(hwnd, 0x8002, 0, 0)
    for _ in range(1000):
        other = user32.FindWindowExW(None, None, "svanterm", title)
        if other == hwnd:
            other = user32.FindWindowExW(None, hwnd, "svanterm", title)
        if other:
            return other
        time.sleep(0.005)
    raise RuntimeError("no second window")


def protocol_checks(t, rdir, hwnd, app_dump, report):
    actual, expected = {}, {}

    def probe(label, mode):
        p = next(iter(app_dump().values()))
        type_keys(hwnd, "q")
        raw = remote(f"cd {rdir}; for i in $(seq 1 60); do if test -f reply; then cat reply; rm reply; break; fi; sleep .05; done")
        if not raw:
            raise RuntimeError(f"no replies from {label}")
        result = json.loads(raw)
        cols, rows = p["grid"]
        cw, ch = p["cell"]
        if mode != "direct":
            rows -= 1  # tmux status
        if mode == "control":
            # refresh-client -C takes a grid only. tmux supplies its virtual
            # cell size, which must agree with the pane PTY and CSI replies.
            cw, ch = result["pty"][2] // cols, result["pty"][3] // rows
            if not cw or not ch:
                raise RuntimeError(f"missing tmux pixel dimensions: {result}")
        w, h = cols*cw, rows*ch
        want = {
            "pty": [rows, cols, w, h],
            "cursor": "\033[4;9R",
            "attributes": "\033[?62;22c\033[>1;0;0c" if mode == "direct" else "\033[?1;2;4c\033[>84;0;0c",
            "size": f"\033[4;{h};{w}t\033[6;{ch};{cw}t\033[8;{rows};{cols}t",
            "modes": "\033[?2004;1$y\033[?2004;2$y",
            "colors": "\033]10;rgb:ffff/ffff/ffff\007\033]11;rgb:0000/0000/0000\007",
        }
        for key, value in want.items():
            actual[label + " " + key] = result[key]
            expected[label + " " + key] = value

    def resize(w, h):
        if not user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, w, h, 0x16):
            raise ctypes.WinError()
        time.sleep(.25)

    probe("direct", "direct")
    resize(1230, 760)
    probe("resized", "direct")
    user32.PostMessageW(hwnd, 0x8004, 0, 0)
    time.sleep(1)
    probe("control", "control")
    resize(1100, 700)
    probe("control resized", "control")
    remote(f"{t} detach-client -s cc")
    time.sleep(1.8)
    probe("reattached", "control")
    user32.PostMessageW(hwnd, 0x8004, 0, 0)
    time.sleep(1)
    probe("back to direct", "direct")
    type_keys(hwnd, "n")
    time.sleep(.8)
    resize(1230, 760)
    probe("normal tmux", "normal")
    return compare_cases(actual, expected, report)


def pacing(mode, app, hwnd, other, app_dump, report, out):
    """Keep a real presentation buffer queued while the other window types."""
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    frame = 0x8009  # WM_APP_TEST_FRAME
    path = os.path.join(out, "present.log")
    time.sleep(1)
    if mode == "visible":
        rect = wintypes.RECT()
        user32.GetWindowRect(wintypes.HWND(hwnd), ctypes.byref(rect))
        if not user32.SetWindowPos(wintypes.HWND(other), None, rect.left-720, rect.top, 0, 0, 0x15):
            raise ctypes.WinError()
        time.sleep(.3)
    with open(path) as log:
        freq = int(log.readline().split()[1])
        if sum(line.startswith("M gpu-ready ") for line in log) != 2:
            raise RuntimeError("pacing test needs two GPU windows")

    rows = app_dump(hwnd)["0"]["grid"][1]

    def run(label, delay, full):
        cpu = cpu_seconds(app)
        target = ctypes.c_ulonglong()
        ctypes.windll.kernelbase.QueryInterruptTimePrecise(ctypes.byref(target))
        # One buffer on screen, two queued for distinct future refreshes.
        if delay:
            send(hwnd, frame, target.value + delay*10000, 0)
        offset = os.path.getsize(path)
        send(hwnd, frame, target.value + (delay+50)*10000 if delay else 0, 0)
        if full:
            user32.PostMessageW(hwnd, frame, 0, 0)
            time.sleep(.015)
        start = time.perf_counter()
        send(other, 0x200, 0, 10 | (10 << 16))
        send(other, 0x102, ord("x"), 0)
        dispatch = (time.perf_counter()-start)*1000
        time.sleep(.58)
        used = (cpu_seconds(app) - cpu)*1000
        frames = {hwnd: [], other: []}
        redrawn = []
        drawing = None
        retries = 0
        with open(path) as log:
            log.seek(offset)
            for line in log:
                if line.startswith("M app-draw "):
                    drawing = int(line.split()[3])
                elif line.startswith("F ") and drawing in frames:
                    frames[drawing].append(int(line.split()[1]))
                elif line.startswith("DRAW ") and drawing == hwnd:
                    redrawn.append(int(line.split()[2]))
                elif line.startswith("M no-free-buffer"):
                    retries += 1
        if len(frames[hwnd]) < 2 or not frames[other]:
            raise RuntimeError(f"missing frames: {frames}")
        def ms(t):
            return (t-frames[hwnd][0])*1000/freq
        report.append(f"{label}: {retries} busy checks, {used:.1f} ms CPU, input {dispatch:.1f} ms, "
                      f"other frame {ms(frames[other][0]):.1f} ms, last frame {ms(frames[hwnd][-1]):.1f} ms")
        print(report[-1], flush=True)
        if delay:
            if ms(frames[hwnd][1]) < delay/2:
                raise RuntimeError("test did not hold the presentation buffers")
            if frames[other][0] >= frames[hwnd][1]:
                raise RuntimeError("the second window waited for the first")
            if full and rows not in redrawn[1:]:
                raise RuntimeError(f"lost full redraw: {redrawn} rows")
        report.append("same " + label)

    run("normal", 0, False)
    run("delayed", 350, False)
    run("full redraw", 350, True)
    for window in (hwnd, other):
        if not show(app_dump(window)["0"]["rows"][0]).startswith("xxx"):
            raise RuntimeError("input lost during delayed presentation")
    return 0


def multi(name, rdir, small, large, app_dump, report):
    """Two clients on one session, including a view smaller than the layout."""
    t = f"tmux -L {name}"
    cw, ch = next(iter(app_dump(small).values()))["cell"]
    failed = 0

    def size(hwnd, cols, rows):
        # Borderless test windows. Leave one extra row for the status line.
        if not user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, cols * cw, (rows + 1) * ch, 0x16):
            raise ctypes.WinError(ctypes.get_last_error())
        time.sleep(0.2)

    def check(label, *commands):
        nonlocal failed
        cmd = " && ".join(f"{t} {c}" for c in commands)
        tm = json.loads(remote(f"{cmd} && sleep .2 && python3 {rdir}/cap.py {name} cc"))
        active = next(p for p in tm.values() if p["active"])
        width = max(p["left"] + p["w"] for p in tm.values())
        height = max(p["top"] + p["h"] for p in tm.values())
        diffs = []
        for hwnd in (large, small):
            panes = app_dump(hwnd)
            if not panes:
                diffs.append("empty view")
                continue
            cols, rows = next(iter(panes.values()))["grid"]
            rows -= 1
            cx, cy = active["cursor"]
            dx = max(0, min(width - cols, active["left"] + cx - cols // 2))
            dy = max(0, min(height - rows, active["top"] + cy - rows // 2))
            for pid, p in tm.items():
                x, y = p["left"] - dx, p["top"] - dy
                left, top = max(x, 0), max(y, 0)
                w, h = min(cols, x + p["w"]) - left, min(rows, y + p["h"]) - top
                if w <= 0 or h <= 0:
                    if pid in panes:
                        diffs.append(f"%{pid} should be clipped out")
                    continue
                a = panes.get(pid)
                if not a:
                    diffs.append(f"%{pid} missing")
                    continue
                want = (x, y, [left, top, w, h], p["active"])
                got = (a["left"], a["top"], a["view"], a["active"])
                if got != want:
                    diffs.append(f"%{pid} expected {want}, got {got}")
                diffs.extend(compare(p, a)[:2])
            if panes.keys() - tm.keys():
                diffs.append("unexpected pane")
        failed += bool(diffs)
        report.append(("DIFF " if diffs else "same ") + label + "".join("\n  " + d for d in diffs))
        print(report[-1], flush=True)

    size(small, 51, 15)
    size(large, 120, 40)
    # tmux does not expose client_height on all control clients. Check
    # both dimensions by asking it to fit the smallest and largest clients.
    for flag, expected in [("-a", "51x15"), ("-A", "120x40")]:
        actual = remote(f"{t} resize-window -t cc {flag} && {t} display -pt cc '#{{window_width}}x#{{window_height}}'").strip()
        if actual != expected:
            raise RuntimeError(f"expected {expected}, tmux sized window to {actual}")
    check("two sizes", "set-window-option -t cc window-size latest", "select-pane -t %0")
    # Pin the layout so client activity can't change the edge cases below.
    remote(f"{t} resize-window -t cc -x 120 -y 40")
    check("zoom", "resize-pane -Z -t %0")
    for x, y in [(1, 1), (64, 18), (96, 34), (120, 40)]:
        data = f"\x1b[{y};{x}H".encode().hex(" ")
        check(f"cursor {x},{y}", f"send-keys -t %0 -H {data}")
    check("unzoom and focus", "resize-pane -Z -t %0", "select-pane -t %2")
    check("switch window", "new-window -n other 'exec sleep 120'")
    size(small, 50, 16)
    check("switch back", "select-window -t cc:0", "select-pane -t %1")
    check("mouse target", f"""respawn-pane -k -t %1 'stty raw -echo; printf "\\033[?1000h\\033[?1006h\\033[8;40H"; exec cat > {rdir}/mouse'""")
    pane = app_dump(small)["1"]
    x, y = pane["view"][:2]
    point = ((y * ch + 1) << 16) | (x * cw + 1)
    user32.PostMessageW(small, 0x201, 1, point)
    user32.PostMessageW(small, 0x202, 0, point)
    got = remote(f"sleep .3; cat {rdir}/mouse")
    pos = f"\x1b[<0;{x - pane['left'] + 1};{y - pane['top'] + 1}"
    ok = got == pos + "M" + pos + "m"
    failed += not ok
    report.append("same clipped mouse" if ok else f"DIFF mouse expected {pos!r}, got {got!r}")
    print(report[-1], flush=True)
    return failed


def scroll_wheel(hwnd, notches):
    point = wintypes.POINT(60, 60)
    if not user32.ClientToScreen(wintypes.HWND(hwnd), ctypes.byref(point)):
        raise ctypes.WinError()
    if not user32.PostMessageW(hwnd, 0x020A, (120 * notches & 0xffff) << 16,
                               (point.y & 0xffff) << 16 | (point.x & 0xffff)):
        raise ctypes.WinError()


def tui_program(rdir, command):
    # Keep application settings, histories and temporary files off the user's home.
    return shlex.quote(f"cd {rdir} || exit 1; export HOME={rdir} XDG_CONFIG_HOME={rdir} XDG_STATE_HOME={rdir} "
                       f"XDG_DATA_HOME={rdir} XDG_CACHE_HOME={rdir} LESSHISTFILE=- FZF_DEFAULT_OPTS=; "
                       f"printf 'SHELL\\r\\n'; {command}; printf 'RETURNED'; stty raw -echo; exec cat")


def type_keys(hwnd, text):
    for ch in text:
        if not user32.PostMessageW(hwnd, 0x102, ord(ch), 0):
            raise ctypes.WinError()


def tui_checks(name, rdir, hwnd, app_dump, report, exe, work):
    t = f"tmux -L {name}"
    failed = 0

    def check(label, keys="", contains="", shape=None, alt=True):
        nonlocal failed
        type_keys(hwnd, keys)
        time.sleep(.25)
        tm = json.loads(remote(f"python3 {rdir}/cap.py {name} cc"))
        pid, want = next(iter(tm.items()))
        deadline = time.monotonic() + 2
        while True:
            got = app_dump().get(pid)
            diffs = ["missing pane"] if not got else compare(want, got)[:2]
            if got:
                # 2031 is a colour scheme notification subscription, not a display mode.
                modes = [m for m in want["modes"] if m != 2031]
                # fzf enables 1000 then 1002. Ghostty remembers both flags,
                # tmux reports just the active tracking mode (button motion).
                actual = [m for m in got["modes"] if m != 1000 or 1002 not in got["modes"]]
                if modes != actual:
                    diffs.append(f"modes: {modes} vs {actual}")
                if got["alt"] != alt or contains not in "\n".join(show(r) for r in got["rows"]):
                    diffs.append(f"expected alternate={alt}, text={contains!r}")
                if shape and (got["shape"] != shape or want["shape"] != shape):
                    diffs.append(f"cursor: expected {shape}, tmux {want['shape']}, app {got['shape']}")
            if not diffs or time.monotonic() >= deadline:
                break
            time.sleep(.05)
        failed += bool(diffs)
        report.append(("DIFF " if diffs else "same ") + label + "".join("\n  " + d for d in diffs))
        print(report[-1], flush=True)
        return want

    def size(w, h):
        if not user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, w, h, 0x16):
            raise ctypes.WinError()

    def reconnect():
        remote(f"{t} detach-client -s cc")
        time.sleep(1.6)

    check("Neovim normal", contains="value_0001", shape="block")
    check("Neovim insert", "i# hello ", "# hello", "bar")
    reconnect()
    check("reattach in insert", contains="# hello", shape="bar")
    check("edit after reattach", "world\x1b", "# hello world", "block")
    editor = check("visual lines", "V4j", "VISUAL")
    check("page down", "\x1b\x06", f"value_{editor['h']:04d}")
    check("vertical split", ":vsplit\r", "│")
    size(1290, 815)
    check("grow split editor", "10j")
    size(890, 560)
    check("shrink split editor")
    check("delete lines inside a split", "0ww4dd")
    check("restore lines inside a split", "u")
    remote(f"{t} new-window -n away 'exec sleep 180'")
    check("switch back to editor", "\x02p")
    check("replace mode", "R", shape="underline")
    check("combined character in last column",
          '\x1b:only\r:set nonumber noruler\r:call setline(1, repeat("x", winwidth(0)-1) . "e\\u0301")\rgg0', "e\u0301")
    reconnect()
    check("reattach with combined character at edge", contains="e\u0301")
    check("return from Neovim", ":qa!\r", "RETURNED", alt=False)
    size(960, 640)
    for app, command, keys, text, quit_keys in [
        ("less", "less -+F demo.py", "/value_0321\r", "value_0321", "q"),
        ("fzf", "fzf < demo.py", "value_0321", "value_0321", "\x1b"),
        ("htop", "htop --readonly -d 100 -p $$", "h", "Process state", "qq"),
    ]:
        remote(f"{t} new-window -n {app} {tui_program(rdir, command)}")
        time.sleep(.5)
        check(app, keys, text)
        if app == "htop":
            # Resizing dismisses help. Reopen it for a stable screen.
            type_keys(hwnd, "q")
            time.sleep(.2)
        size(1200, 760)
        if app == "htop":
            time.sleep(.2)
        check(f"grow {app}", "h" if app == "htop" else "", text)
        reconnect()
        check(f"reattach {app}", contains=text)
        check(f"return from {app}", quit_keys, "RETURNED", alt=False)
        size(960, 640)
    # Compare live output against both terminals, as in --scenarios.
    # After reattach the snapshot must match tmux even on wrapped rows.
    command = ("read go; awk 'BEGIN {for (i=0;i<32;i++) printf \"line %03d %0100d\\n\",i,i}' >long.txt; "
               "git -c color.diff.new='black green' --no-pager diff --color=always --no-index /dev/null long.txt >diff; cat diff")
    remote(f"{t} new-window -n git {tui_program(rdir, command)}")
    time.sleep(.5)
    type_keys(hwnd, "\r")
    time.sleep(.5)
    data = base64.b64decode(remote(f"base64 -w0 {rdir}/diff"))
    if b"line 031" not in data:
        raise RuntimeError("missing Git diff")
    pid, want = next(iter(json.loads(remote(f"python3 {rdir}/cap.py {name} cc")).items()))
    got = app_dump()[pid]
    if compare(want, got):
        direct = vt(exe, data + b"RETURNED", want["w"], want["h"], work)
        diffs = compare_vt(direct, got)
        if diffs:
            raise RuntimeError(f"Git diff differs from both terminals: {diffs[:2]}")
        report.append("KNOWN colored Git diff: " + KNOWN["wrapbg"])
    else:
        report.append("same colored Git diff")
    print(report[-1], flush=True)
    reconnect()
    check("reattach with wrapped Git diff", contains="line 031", alt=False)
    return failed


def mouse_checks(t, rdir, hwnd, app_dump, report, out):
    """Check editor yanks, Shift selections and actual tmux copy buffers."""
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    editor = app_dump()["0"]
    cw, ch = editor["cell"]
    failed = 0

    def check(label, got, want):
        nonlocal failed
        failed += got != want
        report.append("same " + label if got == want else f"DIFF {label}: expected {want!r}, got {got!r}")
        print(report[-1], flush=True)

    def mouse(msg, col, row, shift=False, end=False):
        x = col*cw + (cw-1 if end else 1)
        flags = int(msg != 0x202) | (4 if shift else 0)
        send(hwnd, msg, flags, ((row*ch + ch//2) << 16) | x)

    def drag(row, start, via, end, shift=False):
        mouse(0x201, start, row, shift)
        if via is not None:
            time.sleep(.05)
            mouse(0x200, via, row)
            time.sleep(.05)
        mouse(0x202, end, row, end=True)

    def yank():
        time.sleep(.1)
        type_keys(hwnd, 'y:call writefile([@0], "yank")\r')
        return remote(f"sleep .2; cat {rdir}/yank; : > {rdir}/yank").rstrip("\n")

    check("Neovim mouse enabled", 1002 in editor["modes"], True)
    drag(1, 7, 11, 11)
    check("Neovim visual drag", yank(), "alpha")
    drag(2, 7, 9, 11)
    check("Neovim release beyond last move", yank(), "alpha")
    drag(3, 7, 11, editor["w"]+5)
    # A drag beyond EOL can include the newline (writefile encodes it as NUL).
    check("Neovim drag across pane border", yank().removesuffix("\0"), "alpha 漢字 omega")
    check("neighbor receives no drag", remote(f"cat {rdir}/neighbor"), "")
    before = app_dump()["0"]["cursor"]
    drag(4, 7, 9, 11, True)
    check("Shift selection ends at release", app_dump()["0"]["selection"], "alpha")
    drag(5, 13, None, 16, True)
    check("Shift selects wide text without motion", app_dump()["0"]["selection"], "漢字")
    check("Shift leaves editor cursor alone", app_dump()["0"]["cursor"], before)
    # A fast mouse reports many positions within a cell. Check the final
    # selection and count actual frames and rows submitted during the drag.
    with open(os.path.join(out, "present.log")) as log:
        log.seek(0, os.SEEK_END)
        mouse(0x201, 0, 6, True)
        y = 6*ch + ch//2
        start = time.perf_counter()
        for i in range(240):
            send(hwnd, 0x200, 1, (y << 16) | (1 + i*12*cw//240))
            time.sleep(.001)
        mouse(0x202, 11, 6, end=True)
        elapsed = time.perf_counter() - start
        time.sleep(.1)
        lines = log.readlines()
    draws = [line.split() for line in lines if line.startswith("DRAW ")]
    frames = sum(line.startswith("F ") for line in lines)
    report.append(f"240 moves in {elapsed*1000:.0f} ms, {frames} frames, {sum(int(d[2]) for d in draws)} rows, "
                  f"{sum(int(d[1]) for d in draws)/1000:.1f} ms drawing")
    print(report[-1], flush=True)
    check("fast local drag", app_dump()["0"]["selection"], "row007 alpha")
    scroll_wheel(hwnd, -2)
    time.sleep(.25)
    after = app_dump()["0"]
    check("wheel scrolls editor", show(after["rows"][0]).startswith("row007"), True)
    check("wheel stays outside copy mode", after["copy"], False)
    scroll_wheel(hwnd, 2)
    time.sleep(.25)
    check("wheel returns to first line", show(app_dump()["0"]["rows"][0]).startswith("row001"), True)

    remote(f"{t} new-window -n text 'stty raw -echo; exec cat'")
    time.sleep(.4)
    pid, pane = next(iter(app_dump().items()))
    word = "a"*(pane["w"]-4) + "漢字xyz"
    gap = "b"*(pane["w"]-3) + "漢"
    text = f"\r\none 漢字 two\r\n{word}\r\nlast line\r\n{gap}字xyz\r\n{gap} 字xyz\r\n".encode()
    remote(f"{t} send-keys -t %{pid} -H {text.hex(' ')}")
    time.sleep(.2)
    for label, clicks, x, y, expected in [
        ("Unicode word", 2, 4, 1, "漢字"),
        ("wrapped word", 2, 1, 3, word),
        ("wrapped line", 3, 2, 2, word + "\n"),
        # Native tmux includes the spare cell when a wide glyph wraps.
        ("wide glyph at edge", 3, 2, 5, gap + " 字xyz\n"),
        ("literal space at edge", 3, 2, 7, gap + " 字xyz\n"),
    ]:
        remote(f"{t} set-buffer untouched")
        for _ in range(clicks):
            mouse(0x201, x, y)
            mouse(0x202, x, y)
        check(label, remote(f"sleep .45; {t} show-buffer"), expected)

    for label, switch in [("focus loss", False), ("tab switch", True)]:
        remote(f"{t} set-buffer untouched")
        mouse(0x201, 0, 4)
        mouse(0x200, 3, 4)
        time.sleep(.15)
        if switch:
            remote(f"{t} select-window -t @0; sleep .2; {t} select-window -t text")
            time.sleep(.2)
        else:
            send(hwnd, 8, 0, 0)
            send(hwnd, 7, 0, 0)
        mouse(0x202, 7, 4)
        check(f"{label} cancels selection", remote(f"sleep .2; {t} show-buffer"), "untouched")
        check(f"{label} releases copy mode", app_dump()[pid]["copy"], False)
    remote(f"{t} select-window -t @0")
    time.sleep(.3)
    neighbor = app_dump()["1"]
    mouse(0x201, neighbor["left"]+1, 2)
    remote(f"sleep .2; {t} select-window -t text; sleep .2; {t} select-window -t @0")
    time.sleep(.2)
    mouse(0x202, neighbor["left"]+5, 2)
    check("hidden application gets one release", remote(f"sleep .2; cat {rdir}/neighbor"), "\x1b[<0;2;3M\x1b[<0;2;3m")
    return failed


def editor_checks(name, rdir, app, hwnd, app_dump, report, out):
    """Pace real keystrokes, measure local drawing, then check the settled screen."""
    failed = 0
    path = os.path.join(out, "present.log")
    for label, keys, hz in [("cursor", "lh"*120, 120), ("scroll", "\x05"*240, 120),
                            ("pages", "\x06"*80, 60), ("pages-noshowcmd", "\x06"*80, 60)]:
        if label == "pages-noshowcmd":
            type_keys(hwnd, ":set noshowcmd\r")
        type_keys(hwnd, "1000Gzt0")
        time.sleep(.4)
        before = app_dump()["0"]
        if "value_1000" not in show(before["rows"][0]):
            raise RuntimeError("Neovim failed to position the viewport")
        with open(path) as log:
            log.seek(0, os.SEEK_END)
            cpu = cpu_seconds(app)
            start = time.perf_counter()
            for i, key in enumerate(keys):
                time.sleep(max(0, start + i/hz - time.perf_counter()))
                type_keys(hwnd, key)
            time.sleep(.3)
            used = cpu_seconds(app) - cpu
            lines = log.readlines()
        draws = [list(map(int, line.split()[1:])) for line in lines if line.startswith("DRAW ")]
        frames = sum(line.startswith("F ") for line in lines)
        if not frames or not draws:
            raise RuntimeError(f"no frames for {label}")
        draw, rows, update, cells, text, blit, misses = zip(*draws)
        want = json.loads(remote(f"python3 {rdir}/cap.py {name} cc"))["0"]
        got = app_dump()["0"]
        diffs = compare(want, got)
        if label == "cursor" and got["cursor"] != before["cursor"]:
            diffs.append("cursor did not return")
        if label != "cursor" and got["rows"][0] == before["rows"][0]:
            diffs.append("viewport did not scroll")
        failed += bool(diffs)
        stats = (f"{len(keys)} keys, {frames} frames, {used*1000:.0f} ms CPU, "
                 f"{sum(rows)/frames:.1f} rows/frame, {sum(misses)} glyph misses, "
                 f"draw p50/p95 {sorted(draw)[len(draw)//2]}/{sorted(draw)[int(len(draw)*.95)]} us, "
                 f"avg update/cells/text/blit us " + "/".join(f"{sum(s)/frames:.0f}" for s in (update, cells, text, blit)))
        report.append(("DIFF " if diffs else "same ") + label + " " + stats + "".join("\n  " + d for d in diffs[:2]))
        print(report[-1], flush=True)
    return failed


def editor_latency(mode, t, rdir, hwnd, title, app_dump, report, out):
    """Time one translated key at a time through the echo and desktop pixels."""
    from bisect import bisect_right
    from collections import defaultdict
    if mode == "normal":
        normal_client(t, hwnd, app_dump)
    if not user32.SetWindowPos(wintypes.HWND(hwnd), wintypes.HWND(-1), 0, 0, 0, 0, 0x13):
        raise ctypes.WinError()
    if mode != "ssh":
        translated_key(hwnd, ord("I"))
    time.sleep(.4)
    if mode in ("hidden", "split", "second"):
        remote(f"touch {rdir}/go")
    count = 30
    cmd = f"""
$ErrorActionPreference = 'Stop'
Add-Type -Path ./Probe.cs -ReferencedAssemblies System.Runtime.InteropServices, System.Collections, System.Threading, System.Threading.Thread, System.Diagnostics.Process, System.Console
[void][LatencyProbe]::Run('{title}', {count}, $true, $true)
[LatencyProbe]::Log
"""
    probe = subprocess.check_output(["pwsh", "-NoProfile", "-Command", cmd], text=True,
                                    cwd=os.path.join(ROOT, "tools", "latency"), timeout=60)
    with open(os.path.join(out, "probe.txt"), "w") as f:
        f.write(probe)
    samples = [tuple(map(int, line.split()[2:4])) for line in probe.splitlines() if line.startswith("QPC ")]
    if len(samples) != count:
        raise RuntimeError(f"expected {count} echoes, got {len(samples)}\n{probe[:400]}")
    times = defaultdict(list)
    drawing = None
    other_frames = 0
    with open(os.path.join(out, "present.log")) as log:
        for line in log:
            parts = line.split()
            if parts[0] == "M":
                if parts[1] == "app-draw":
                    drawing = int(parts[3])
                    if drawing != hwnd:
                        continue
                times[parts[1]].append(int(parts[2]))
            elif parts[0] == "F" and drawing != hwnd:
                other_frames += 1
            elif parts[0] in ("F", "Q", "V"):
                times[parts[0]].append(int(parts[1]))
    freq = times["Q"][0]
    refresh = times["V"]
    if len(refresh) < 2:
        raise RuntimeError("no usable refresh timing from the test display")
    hz = (len(refresh)-1) * freq / (refresh[-1]-refresh[0])
    stages = defaultdict(list)
    for start, seen in samples:
        prev = start
        marks = []
        # A flooding pane also submits frames. Wait for the comma from
        # Neovim before counting the next draw, as in screen.ps1.
        for name in ("key", "ssh-write", "arrived", "parsed", "app-draw", "F"):
            i = bisect_right(times[name], prev)
            if i == len(times[name]) or times[name][i] > seen:
                break
            prev = times[name][i]
            marks.append(prev)
        else:
            key, sent, echo, parsed, draw, frame = marks
            output = times["output"][bisect_right(times["output"], echo)-1]
            for label, ticks in [("dispatch", key-start), ("input", sent-key), ("round trip", echo-sent),
                                 ("output batch", parsed-output), ("schedule", draw-parsed), ("draw", frame-draw),
                                 ("frame", frame-start), ("pixels", seen-start),
                                 ("screen estimate", refresh[bisect_right(refresh, seen)]-start)]:
                stages[label].append(ticks*1000/freq)
    matched = len(stages["frame"])
    if mode == "second":
        if other_frames < count:
            raise RuntimeError(f"second window submitted only {other_frames} frames")
        report.append(f"second window submitted {other_frames} frames")
    report.append(f"{mode} {hz:.1f} Hz, {matched}/{count} echoes matched, p50/p95 ms")
    for label, values in stages.items():
        if values:
            values.sort()
            report.append(f"{label} {values[len(values)//2]:.2f}/{values[int(len(values)*.95)]:.2f}")
    print("\n".join(report), flush=True)
    return int(matched != count)


def lifecycle(name, rdir, hwnd, app_dump, report, process, resize_log=None):
    """Compare live layouts, then keep writing after a fresh attach."""
    t = f"tmux -L {name}"
    failed = 0

    def write(pid, data):
        # A raw cat in each pane sends these exact bytes back to tmux.
        return f"send-keys -t %{pid} -H {data.hex(' ')}"

    def check(label, *commands, session="cc", link=None):
        nonlocal failed
        cmd = " && ".join(f"{t} {c}" for c in commands)
        tm = json.loads(remote(f"{cmd} && sleep 0.15 && python3 {rdir}/cap.py {name} {session}"))
        deadline = time.monotonic() + 4
        while True:
            app = app_dump()
            diffs = []
            if tm.keys() != app.keys():
                diffs.append(f"visible panes: tmux {sorted(tm)}, app {sorted(app)}")
            if link and "1" in app and app["1"]["first_link"] != link:
                diffs.append(f"wrong OSC 8 link: {app['1']['first_link']!r}")
            for pid in sorted(tm.keys() & app.keys()):
                a, b = tm[pid], app[pid]
                if b["copy"]:
                    diffs.append(f"%{pid} still in copy mode")
                if a["modes"] != b["modes"]:
                    diffs.append(f"%{pid} modes: tmux {a['modes']}, app {b['modes']}")
                for key, want, got in zip(("foreground", "background", "cursor color"), a["colors"], b["colors"]):
                    if want.startswith("#") and want != got:
                        diffs.append(f"%{pid} {key}: tmux {want}, app {got}")
                for key in ("active", "left", "top"):
                    if a[key] != b[key]:
                        diffs.append(f"%{pid} {key}: tmux {a[key]}, app {b[key]}")
                diffs.extend(f"%{pid} {d}" for d in compare(a, b)[:3])
            if not diffs or time.monotonic() >= deadline:
                break
            time.sleep(0.1)
        failed += bool(diffs)
        report.append(("DIFF " if diffs else "same ") + label + "".join("\n  " + d for d in diffs))
        print(report[-1], flush=True)
        return tm

    def interrupted(event):
        # Stop inside an SGR, a hyperlink and a four-byte character.
        commands = [write(0, b"\x1bcSTART\x1b[1;38;2;123;"),
                    write(1, b"\x1bc\x1b]8;;https://example.com/"),
                    write(2, b"\x1bcicon:\xf0\x9f")]
        if event == "reattach":
            commands.insert(0, "detach-client -s cc")
        check(f"partial output before {event}", *commands)
        if event == "resize":
            size(1320, 800)
            time.sleep(.4)
        check(f"complete split output after {event}", write(0, b"45;67mCOLOR\x1b[m"),
              write(1, b"path\x1b\\LINK\x1b]8;;\x1b\\"), write(2, b"\x8c\x8d!"),
              link="https://example.com/path")

    if resize_log:
        # Resize the actual hidden Windows client, not just the remote panes.
        def size(w, h):
            if not user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, w, h, 0x16):  # no move, z-order or activation
                raise ctypes.WinError(ctypes.get_last_error())

        def grid(panes):
            return (max(p["left"] + p["w"] for p in panes.values()),
                    max(p["top"] + p["h"] for p in panes.values()))

        original = grid(check("wrapped text and editor", write(0, b"\x1b[32m" + b"0123456789" * 25 + b"\x1b[m"),
                              write(1, b"shell\x1b[?1049h\x1b[Heditor\x1b[3;6H>"), write(2, b"BOTTOM")))
        def drag(label, sizes, busy=False):
            if busy:
                # The bottom-right pane scrolls while the other two reflow.
                remote(f"{t} respawn-pane -kt %2 'stty raw -echo; i=0; "
                       f'while ! test -f {rdir}/done; do printf "line %s\\r\\n" "$i"; '
                       "i=$((i+1)); sleep .005; done; exec cat'")
            offset = os.path.getsize(resize_log)
            cpu = cpu_seconds(process)
            start = time.perf_counter()
            for w, h in sizes:
                size(w, h)
            elapsed = time.perf_counter() - start
            end = ctypes.c_longlong()
            ctypes.windll.kernel32.QueryPerformanceCounter(ctypes.byref(end))
            if busy:
                remote(f"touch {rdir}/done")
            time.sleep(0.35)
            cpu = cpu_seconds(process) - cpu
            with open(resize_log) as f:
                freq = int(f.readline().split()[1])
                f.seek(offset)
                lines = f.readlines()
            counts = {k: sum(line.startswith("M " + k + " ") for line in lines)
                      for k in ("gpu-buffer", "fonts-rebuilt", "tmux-size", "tmux-seed", "pane-ready")}
            received = sum(int(line.split()[3]) for line in lines if line.startswith("M tmux-read "))
            ready = max((int(line.split()[2]) for line in lines if line.startswith("M pane-ready ")), default=0)
            # A matching capture needs a draw check but may change no pixels.
            draw = next((int(line.split()[2]) for line in lines if line.startswith("M app-draw ") and int(line.split()[2]) >= ready), None)
            settle = f"{max(0, draw-end.value)*1000/freq:.1f} ms" if ready and draw else "n/a"
            draws = [int(line.split()[1]) for line in lines if line.startswith("DRAW ")]
            report.append(f"{label}: {len(sizes)} resizes in {elapsed*1000:.1f} ms, "
                          f"{cpu*1000:.1f} ms CPU, {received} bytes in, final draw +{settle}, "
                          f"{len(draws)} draws in {sum(draws)/1000:.1f} ms, {counts}")
            print(report[-1], flush=True)
            return grid(check(label, write(2, b".")))

        large = drag("grow", [(1680, 990)])
        small = drag("drag smaller", [(1680 - i * 10, 990 - i * 5) for i in range(1, 81)])
        larger = drag("drag larger", [(880 + i * 10, 590 + i * 5) for i in range(1, 81)])
        restored = drag("restore", [(960, 640)])
        if restored != original or larger != large or not all(a < b < c for a, b, c in zip(small, original, large)):
            raise RuntimeError(f"unexpected grid sizes {original}, {large}, {small}, {larger}, {restored}")
        check("shrink editor pane", "resize-pane -t %1 -y 4")
        check("continue after resizing", write(0, b"-end"), write(1, b"\x1b[?1049l!"), write(2, b"-end"))
        interrupted("resize")
        drag("drag with scrolling output", [(1320 + i*10, 800 + i*5) for i in range(1, 81)], busy=True)

        # Move the cloaked window across actual displays. Compare client
        # pixels and Windows DPI with the renderer and the remote panes.
        screens = []
        @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HANDLE, wintypes.HDC, ctypes.POINTER(wintypes.RECT), wintypes.LPARAM)
        def screen(mon, dc, rect, data):
            r = rect.contents
            screens.append((r.left, r.top, r.right - r.left, r.bottom - r.top))
            return True

        if not user32.EnumDisplayMonitors(None, None, screen, 0):
            raise ctypes.WinError()
        window = wintypes.HWND(hwnd)
        def move(rect):
            x, y, w, h = rect
            if not user32.SetWindowPos(window, None, x, y, w, h, 0x14):
                raise ctypes.WinError()

        def geometry(label):
            tm = check(label, "select-pane -t %0", write(0, b"."))
            p = app_dump()["0"]
            rc = wintypes.RECT()
            if not user32.GetClientRect(window, ctypes.byref(rc)):
                raise ctypes.WinError()
            cw, ch = p["cell"]
            cols, rows = rc.right//cw, rc.bottom//ch
            pixels = [rc.right, rc.bottom, user32.GetDpiForWindow(window)]
            if p["display"][:3] != pixels or p["grid"] != [cols, rows] or grid(tm) != (cols, rows-1):
                raise RuntimeError(f"{label}: Windows {pixels}, renderer {p['display']}, cell {p['cell']}, "
                                   f"grid {p['grid']}, tmux {grid(tm)}")
            print(f"{label}: {p['display']}, cell {cw}x{ch}, grid {cols}x{rows}", flush=True)
            # Last cell of the bottom-right pane, just above the status.
            point = ((rows-2)*ch + ch//2) << 16 | ((cols-1)*cw + cw//2)
            user32.SendMessageW(window, 0x201, 1, point)
            user32.SendMessageW(window, 0x202, 0, point)
            clicked = check("mouse after " + label, write(2, b"."))
            if not clicked["2"]["active"]:
                raise RuntimeError("click missed the bottom-right pane")

        for i, rect in enumerate(screens):
            move(rect)
            time.sleep(.4)
            geometry(f"display {i+1}")
        # With output already parsed in the minimized window, time the
        # first frame submitted on restore separately from SSH latency.
        user32.ShowWindow(window, 7)  # SW_SHOWMINNOACTIVE
        with open(resize_log) as log:
            freq = int(log.readline().split()[1])
            log.seek(0, os.SEEK_END)
            check("live output while minimized", write(0, b"MINIMIZED"))
            if any(line.startswith("F ") for line in log):
                raise RuntimeError("drew while minimized")
            start = ctypes.c_longlong()
            ctypes.windll.kernel32.QueryPerformanceCounter(ctypes.byref(start))
            user32.ShowWindow(window, 4)  # SW_SHOWNOACTIVATE
            time.sleep(.3)
            first = next(int(line.split()[1]) for line in log if line.startswith("F "))
            report.append(f"restore to first frame: {(first-start.value)*1000/freq:.2f} ms")
            print(report[-1], flush=True)
        geometry("restore with fresh output")
        user32.ShowWindow(window, 7)  # SW_SHOWMINNOACTIVE
        if not user32.IsIconic(window):
            raise RuntimeError("test window didn't minimize")
        remote(f"{t} detach-client -s cc && {t} {write(0, b'ASLEEP')}")
        user32.SendMessageW(window, 0x218, 18, 0)  # PBT_APMRESUMEAUTOMATIC
        user32.SendMessageW(window, 0x7e, 32, 0)   # WM_DISPLAYCHANGE
        time.sleep(.7)  # let the delayed display check run while minimized
        user32.ShowWindow(window, 4)  # SW_SHOWNOACTIVATE
        move(screens[0])
        size(1100, 710)
        time.sleep(1.7)
        geometry("restore during reconnect")
        with open(resize_log) as log:
            transitions = [line.split()[1] for line in log if line.startswith(("M shell-ended ", "M shell-started "))]
            if transitions != ["shell-started", "shell-ended", "shell-started"]:
                raise RuntimeError(f"unexpected shell transitions: {transitions}")
        return failed

    check("initial panes", write(0, b"LEFT"), write(1, b"TOP"), write(2, b"BOTTOM"))
    check("resize and focus", "resize-pane -t %0 -x 35", "select-pane -t %1")
    check("swap", "swap-pane -s %1 -t %2")
    check("zoom", "resize-pane -Z -t %1")
    check("unzoom after hidden output", write(0, b"-hidden"), "resize-pane -Z -t %1")
    check("break out", "break-pane -s %2 -n split")
    check("join", "join-pane -s %2 -t %0")
    check("rapid splits", *["split-window -h -t %0 'exec sleep 60'", "kill-pane -t cc"] * 5, write(0, b"-after"))
    check("switch during output", f"new-window -n flood 'seq 1 80000; printf DONE; touch {rdir}/done; exec sleep 120'", "select-window -t cc:0")
    remote(f"for i in $(seq 100); do test -f {rdir}/done && exit 0; sleep 0.1; done; exit 1")
    check("return to busy window", "select-window -t cc:flood")
    check("close window", "kill-window -t cc:flood")
    check("other session", "new-session -d -s other 'exec sleep 120'", "new-window -t other 'exec sleep 120'", write(0, b"-cc"))
    check("switch session", "switch-client -t other", session="other")
    tm = check("switch back", "switch-client -t cc")

    # Each pane carries different state across the same disconnect. Change
    # the visible text while detached so an old screen can't pass the check.
    check("before detach", write(0, b"\x1bcNORMAL\x1b[3;6H\x1b[?1049h\x1b[HEDITOR\x1b[?1;1002;1006;2004h\x1b[?25l"),
          write(1, b"\x1bc\x1b[3g\x1b[5G\x1bH\r"), write(2, b"\x1bc\x1b[31mred\r\n" + b"a" * tm["2"]["w"] + b"\x1b[m"))
    check("reattach", "detach-client -s cc", write(0, b"-offline"))
    check("exit editor, tab, wrap", write(0, b"\x1b[?1;1002;1006;2004l\x1b[?25h\x1b[?1049l!"), write(1, b"\tT"), write(2, b"X"))
    check("scroll region", write(0, b"\x1bc\x1b[2;4r\x1b[?6h\x1b[3;3Hbottom"))
    check("reattach with scroll region", "detach-client -s cc", write(1, b"-offline"))
    check("scroll after attach", write(0, b"\r\nnext"))

    check("insert mode and colors", write(0, b"\x1bcABCD\r\x1b[4h"),
          write(1, b"\x1bc\x1b]10;#123456\a\x1b]11;#254109\a\x1b]12;#fa8500\aFG"),
          write(2, b"\x1bc\x1b[1;3;4;53;38;2;123;45;67;48;5;99mstyled"))
    check("resize with insert mode and colors", "resize-pane -t %0 -x 29")
    check("write after resize", write(0, b"X"), write(2, b"+\x1b[m"))
    check("reattach with insert mode and colors", "detach-client -s cc", write(1, b"-offline"))
    check("write after reattach", write(0, b"Y\x1b[4l"), write(1, b"\x1b]110\a\x1b]111\a\x1b]112\a"))

    interrupted("reattach")
    check("detach during split", "split-window -h -t %0 'exec sleep 120'", "detach-client -s cc",
          "resize-pane -t %0 -x 24", "select-pane -t %1", write(1, b"-split"))
    check("detach during removal", "kill-pane -t %2", "detach-client -s cc",
          "select-layout -t cc even-horizontal", write(1, b"-removed"))

    # Keep writing across multiple layout notifications and window switches.
    busy = f'for i in $(seq 30); do seq 1 8000; sleep 0.02; done; printf END; touch {rdir}/end; stty raw -echo; exec cat'
    check("switch with captures pending", f"new-window -t cc -n busy '{busy}'",
          "split-window -hd -t cc:busy 'exec sleep 120'",
          *(f"resize-pane -t cc:busy -x {width}" for width in [30, 45, 37, 51] * 4),
          "select-window -t cc:0", write(1, b"-switched"))
    remote(f"for i in $(seq 100); do test -f {rdir}/end && exit 0; sleep 0.1; done; exit 1")
    tm = check("resized during flood", "select-window -t cc:busy")
    pid = next(p for p, pane in tm.items() if pane["active"])
    check("rapid zoom and unzoom", *[f"resize-pane -Z -t %{pid}"] * 8, write(pid, b"-zoom"))

    def scroll_back():
        scroll_wheel(hwnd, 2)
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            pane = app_dump()[pid]
            if pane["copy"] and pane["scrolled"] == 5:
                return pane["rows"]
        raise RuntimeError("failed to scroll back five rows")

    frozen = scroll_back()
    remote(f"{t} {write(pid, b'-during-copy')}")
    time.sleep(0.2)
    if app_dump()[pid]["rows"] != frozen:
        raise RuntimeError("live output changed the frozen copy-mode screen")
    scroll_wheel(hwnd, -10)
    check("output on leaving copy mode", write(pid, b"-live"))
    scroll_back()
    remote(f"{t} resize-pane -t %{pid} -x 40 && {t} {write(pid, b'-resized')}")
    time.sleep(0.2)
    scroll_wheel(hwnd, -10)
    check("resize and output in copy mode", write(pid, b"-again"))

    # Keep one producer busy in the background while its window changes.
    # Use a gate so the comparison sees deterministic output after each move.
    job = (f'for i in $(seq 1 300); do seq 1 6000; test -f {rdir}/stop && break; sleep .03; done; '
           'printf "\\033cFINISHED"; stty raw -echo; exec cat')
    worker = remote(f"{t} new-window -dP -F '#{{pane_id}}' -n worker '{job}'").strip()[1:]
    check("hidden flood during zoom", f"resize-pane -Z -t %{pid}", write(pid, b"-solo"))
    check("change active pane while zoomed", "select-pane -Z -R")
    check("rapid switches while zoomed", *["select-window -t cc:worker", "select-window -t cc:busy"] * 4)
    remote(f"{t} resize-pane -Z -t cc:busy && {t} join-pane -dh -s %{worker} -t %{pid} && "
           f"{t} swap-pane -s %{worker} -t %0 && {t} select-window -t cc:0 && touch {rdir}/stop")
    check("move flooding pane between windows", f"select-pane -t %{worker}")
    check("new output after move", write(worker, b"-moved"))
    check("detach during break and join", f"break-pane -s %{worker} -n detached", "detach-client -s cc",
          f"join-pane -s %{worker} -t %{pid}", f"resize-pane -Z -t %{worker}", write(worker, b"-offline"))
    check("unzoom after reconnect", f"resize-pane -Z -t %{worker}", write(worker, b"-live"))
    check("return to swapped pane", "select-window -t cc:0", write(1, b"-returned"))
    return failed


PASTE = "a" * 4095 + "🌍" + "å漢字\t'\"\\$HOME; #{pane_id}\r\nnext\n" * 250 + "end;"


def clipboard_checks(t, rdir, hwnd, title, env, report):
    """Run real tmux and Neovim clipboard commands against the bench clipboard."""
    got, want = {}, {}
    log = env["SVCLIPLOG"]

    def copies():
        if not os.path.exists(log):
            return []
        with open(log, encoding="utf-8") as f:
            return [json.loads(line) for line in f]

    def check(label, expected, action, unordered=False):
        start = len(copies())
        action()
        time.sleep(.25)
        actual = copies()[start:]
        got[label] = sorted(actual) if unordered else actual
        want[label] = sorted(expected) if unordered else expected

    def command(window, cmd):
        for ch in "\x02:" + cmd + "\r":
            user32.SendMessageW(wintypes.HWND(window), 0x102, ord(ch), 0)

    def run_in_pane(cmd):
        remote(f"{t} respawn-pane -kt %0 {shlex.quote(cmd + '; exec sleep 300')}")

    check("plain buffer stays in tmux", [], lambda: remote(f"{t} set-buffer private"))
    check("unnamed copy before plain buffer", ["first"], lambda: remote(f"{t} set-buffer -w first \\; set-buffer plain"))
    check("named buffer with spaces", ["named"], lambda: remote(
        f"{t} set-buffer -b two unrelated; {t} set-buffer -b 'two words' -w named"))
    check("multiline Unicode and trailing newline", ["漢字\nline\\two\n"], lambda: remote(
        f"printf '%s\\n' 漢字 'line\\two' | {t} load-buffer -w -"))
    check("copy from command prompt", ["prompt"], lambda: command(hwnd, "set-buffer -w prompt"))
    check("untrusted display message", [], lambda: remote(f"{t} display-message 'svclip invalid write %0 two'"))

    with open(env["SVCLIPTEXTFILE"], "wb") as f:
        f.write("pasted 漢字".encode())
    command(hwnd, "refresh-client -l")
    got["paste from command prompt"] = remote(f"sleep .15; {t} save-buffer -")
    want["paste from command prompt"] = "pasted 漢字"
    remote(f"{t} set-buffer previous")
    # Use the installed provider, including its 50 ms refresh-client wait.
    script = f"""call setreg('+', 'yanked 漢字')
sleep 200m
call writefile([getreg('+')], '{rdir}/pasted')
qa!
"""
    remote(f"printf %s {shlex.quote(script)} > {rdir}/clip.vim")

    def nvim():
        run_in_pane(f"nvim --clean -i NONE --headless --cmd \"let g:clipboard='tmux'\" -S {rdir}/clip.vim")
        for _ in range(10):
            value = remote(f"cat {rdir}/pasted 2>/dev/null || true")
            if value:
                break
            time.sleep(.1)
        got["Neovim paste"] = value
        want["Neovim paste"] = "pasted 漢字\n"

    check("Neovim yank", ["yanked 漢字"], nvim)
    for mode in ["external", "on", "off"]:
        remote(f"{t} set -s set-clipboard {mode}")
        time.sleep(1.2)  # tmux checks format subscriptions once a second
        data = base64.b64encode(mode.encode()).decode()
        check(f"OSC 52 with set-clipboard {mode}", [mode] if mode == "on" else [],
              lambda: run_in_pane(f"printf '\\033]52;c;{data}\\007'"))
        if mode == "on":
            # The middle window has never been displayed. A split copy can
            # arrive before, during or after its first screen capture.
            remote(f"for i in 1 2 3; do {t} new-window -d 'stty raw -echo; exec cat'; done")
            time.sleep(.25)

            def split_copy(text, between):
                data = base64.b64encode(text.encode())
                first = b"\x1b]52;c;" + data[:4]
                rest = data[4:] + b"\x07"
                remote(f"{t} send-keys -t cc:2 -H {first.hex(' ')} && {between} && "
                       f"{t} send-keys -t cc:2 -H {rest.hex(' ')}")

            check("split OSC 52 from untouched window", ["hidden"], lambda: split_copy("hidden", "sleep .01"))
            check("split OSC 52 across resize", ["resize"], lambda: split_copy(
                "resize", f"sleep .1 && {t} split-window -dh -t cc:2 'exec sleep 300' && sleep .2"))

    other = second_window(hwnd, title)
    try:
        time.sleep(1)

        def both():
            command(hwnd, "set-buffer -w -b left L")
            command(other, "set-buffer -w -b right R")

        check("two clients copying concurrently", ["L", "R"], both, unordered=True)
    finally:
        user32.PostMessageW(other, WM_CLOSE, 0, 0)
    time.sleep(.25)
    remote(f"{t} detach-client -s cc")
    time.sleep(2)
    check("copy after reconnect", ["new"], lambda: remote(f"{t} set-buffer -w new"))
    return compare_cases(got, want, report)


def input_checks(name, rdir, hwnd, app_dump, report, env):
    """Read what each raw PTY received, including escapes invisible in a screenshot."""
    user32.SetThreadDpiAwarenessContext(ctypes.c_void_p(-4))
    t = f"tmux -L {name}"
    failed = 0
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]

    def key(vk, mods=0):
        send(hwnd, 0x8007, vk, mods)

    def text(s, alt=False):
        raw = s.encode("utf-16-le")
        for i in range(0, len(raw), 2):
            send(hwnd, 0x106 if alt else 0x102, int.from_bytes(raw[i:i + 2], "little"), 0)

    def check(label, left=b"", right=b""):
        nonlocal failed
        # Drain the two test panes between cases.
        data = remote("sleep 0.2; " + "; ".join(
            f"od -An -v -tx1 {rdir}/keys{i}; echo END; : > {rdir}/keys{i}" for i in (0, 1)))
        diffs = []
        for i, want in enumerate((left, right)):
            got = bytes.fromhex(data.split("END")[i])
            if got != want:
                pos = next((j for j, (a, b) in enumerate(zip(want, got)) if a != b), min(len(want), len(got)))
                diffs.append(f"%{i} at {pos}: want {want[pos:pos+28]!r} ({len(want)}), got {got[pos:pos+28]!r} ({len(got)})")
        failed += bool(diffs)
        report.append(("DIFF " if diffs else "same ") + label + "".join("\n  " + d for d in diffs))
        print(report[-1], flush=True)

    chars = "".join(map(chr, range(32, 127))) + "åß漢字🌍e\u0301"
    text(chars)
    check("printable ASCII and Unicode", chars.encode())
    burst = "0123456789abcdef" * 64
    text(burst)
    check("rapid typing in order", burst.encode())
    text("\r\t\x1b\x01\x08\n\x1c\x1d\x1e\x1f")
    text("a", alt=True)
    check("control and Meta", b"\r\t\x1b\x01\x08\n\x1c\x1d\x1e\x1f\x1ba")
    for vk, mods in [(0x26, 0), (0x25, 2), (0x28, 1), (0x27, 4), (9, 1), (0x74, 0), (0x2e, 0), (8, 0)]:
        key(vk, mods)
        if vk in (8, 9):
            text(chr(vk))
    check("arrows, modifiers, Shift+Tab, F5, Delete, Backspace", b"\x1b[A\x1b[1;5D\x1b[1;2B\x1b[1;3C\x1b[Z\x1b[15~\x1b[3~\x7f")
    key(9, 2)  # Ctrl+Tab does not produce WM_CHAR
    key(ord("A"))
    text("a")
    key(13, 1)
    text("\r")
    key(13, 2)
    text("\n")
    check("bound Ctrl+Tab followed by a letter, Shift+Enter and Ctrl+Enter", b"TABaSHIFTCTRL")
    paste = PASTE.replace("\r\n", "\n").replace("\n", "\r").encode()
    key(ord("V"), 2)
    text("\x16")
    check("multiline paste", paste)
    # Simulate another app briefly holding the clipboard, including a key
    # typed before it releases the lock. The paste must still come first.
    busy = env["SVCLIPBUSY"]
    open(busy, "wb").close()
    try:
        key(ord("V"), 2)
        text("\x16")
        key(ord("A"))
        text("a")
    finally:
        os.remove(busy)
    check("busy clipboard followed by typing", paste + b"a")

    # More than the SSH channel window. A per-chunk reply can stall both
    # directions. Compare on the server to avoid dumping megabytes of hex.
    with open(env["SVCLIPTEXTFILE"], "wb") as f:
        f.write(PASTE.encode() * 320)
    key(ord("V"), 2)
    text("\x16!")
    with open(env["SVCLIPTEXTFILE"], "wb") as f:
        f.write(PASTE.encode())
    expected = paste * 320 + b"!"
    got = remote(f"for i in $(seq 1 100); do [ $(wc -c < {rdir}/keys0) -ge {len(expected)} ] && break; "
                 f"sleep .1; done; sha256sum {rdir}/keys0; : > {rdir}/keys0")
    if got.split()[0] != hashlib.sha256(expected).hexdigest():
        raise RuntimeError("large paste or following key stalled or differed")
    report.append("same large paste followed by typing")
    print(report[-1], flush=True)

    text("\x02x")
    key(0x26)
    text("next")
    key(ord("V"), 2)
    text("\x16")
    check("prefix switch immediately followed by application Up, text and paste",
          right=b"\x1bOAnext\x1b[200~" + paste + b"\x1b[201~")
    key(ord("V"), 2)
    text("\x16")
    check("bracketed paste", right=b"\x1b[200~" + paste + b"\x1b[201~")
    kept = remote(f"{t} show-buffer -b svpaste 2>/dev/null || true").strip() == "keep"
    failed += not kept
    report.append(("same " if kept else "DIFF ") + "unrelated named buffer preserved")
    print(report[-1], flush=True)
    remote(f"{t} detach-client -s cc")
    text("offline")
    time.sleep(2)
    text("online")
    check("reconnect drops stale input", right=b"online")
    key(0x26)
    key(ord("V"), 2)
    text("\x16")
    check("application Up and bracketed paste after reattach", right=b"\x1bOA\x1b[200~" + paste + b"\x1b[201~")

    # SGR mouse reporting with button motion, enabled as in fzf. Read
    # the pane-relative bytes, including a drag across the split.
    for pid in (0, 1):
        remote(f"{t} respawn-pane -k -t %{pid} 'stty raw -echo; printf \"\\033[?1000h\\033[?1002h\\033[?1006h\"; exec cat >> {rdir}/keys{pid}'")
    time.sleep(0.5)
    panes = app_dump()
    rect = wintypes.RECT()
    if not user32.GetClientRect(hwnd, ctypes.byref(rect)):
        raise ctypes.WinError()
    left = 1 | (1 << 16)
    right = (rect.right - 1) | (1 << 16)
    last = panes["0"]["w"]
    send(hwnd, 0x201, 1, left)
    send(hwnd, 0x200, 1, right)
    send(hwnd, 0x200, 1, right)
    send(hwnd, 0x202, 0, right)
    check("drag stays in original pane, once per cell", f"\x1b[<0;1;1M\x1b[<32;{last};1M\x1b[<0;{last};1m".encode())
    send(hwnd, 0x204, 2, right)
    send(hwnd, 0x205, 0, right)
    last = panes["1"]["w"]
    check("right button in second pane", right=f"\x1b[<2;{last};1M\x1b[<2;{last};1m".encode())

    pt = wintypes.POINT(1, 1)
    if not user32.ClientToScreen(hwnd, ctypes.byref(pt)):
        raise ctypes.WinError()
    for delta in [30, 30, 30, 30, -240, 60, -60]:
        send(hwnd, 0x20A, (delta & 0xffff) << 16, (pt.y & 0xffff) << 16 | (pt.x & 0xffff))
    check("fractional and multi-notch wheel", b"\x1b[<64;1;1M" + b"\x1b[<65;1;1M" * 2)

    send(hwnd, 0x201, 1, left)
    send(hwnd, 0x001f, 0, 0)  # WM_CANCELMODE
    send(hwnd, 0x200, 0, right)
    send(hwnd, 0x202, 0, right)
    check("cancel releases the original button exactly once", b"\x1b[<0;1;1M\x1b[<0;1;1m")

    # Lose the client mid-drag. The old press mustn't pin motion to pane 0
    # or send a stray release into the newly attached client.
    send(hwnd, 0x201, 1, left)
    check("press before disconnect", b"\x1b[<0;1;1M")
    remote(f"{t} detach-client -s cc")
    time.sleep(2)
    send(hwnd, 0x200, 1, right)
    send(hwnd, 0x202, 0, right)
    check("old drag discarded on reattach")
    send(hwnd, 0x201, 1, left)
    send(hwnd, 0x202, 0, left)
    check("SGR mouse after reattach", b"\x1b[<0;1;1M\x1b[<0;1;1m")

    # A burst of cell changes with no pause between reports, then a key.
    cw, _ = panes["0"]["cell"]
    for sync in ("on", "off"):
        remote(f"{t} setw synchronize-panes {sync}")
        send(hwnd, 0x201, 1, left)
        for x in [1, 0] * 64:
            send(hwnd, 0x200, 1, left + x * cw)
        send(hwnd, 0x202, 0, left)
        text("Z")
        drag = b"\x1b[<0;1;1M" + b"\x1b[<32;2;1M\x1b[<32;1;1M" * 64 + b"\x1b[<0;1;1m"
        check(f"rapid drag then type with sync {sync}", drag + b"Z", b"Z" if sync == "on" else b"")

    # Legacy mouse coordinates can contain tmux quoting characters.
    remote(f"{t} respawn-pane -k -t %0 'stty raw -echo; printf \"\\033[?1002h\\033[?1006l\"; exec cat >> {rdir}/keys0'")
    time.sleep(.3)
    for x in (1, 3, 6):
        send(hwnd, 0x201, 1, left + x * cw)
        send(hwnd, 0x202, 0, left + x * cw)
    check("legacy mouse coordinates", b"".join(b"\x1b[M" + bytes([button, col, 33]) for col in b"\"$'" for button in (32, 35)))

    # No mouse tracking. Release beyond the last move, as happens when
    # Windows coalesces motion. Check the tmux buffer, leaving Windows alone.
    sample = "abc漢字e\u0301xyz"
    remote(f"{t} respawn-pane -k -t %0 'stty raw -echo; printf \"\\033[?1002l\\033[?1006l\\033[H{sample}\"; exec cat' && {t} set-buffer untouched")
    time.sleep(0.5)
    for cancel in (True, False):
        send(hwnd, 0x201, 1, left)
        send(hwnd, 0x200, 1, left + 24)
        if cancel:
            send(hwnd, 0x001f, 0, 0)
        open(busy, "wb").close()
        try:
            send(hwnd, 0x202, 0, left + 220)
        finally:
            os.remove(busy)
        got = remote(f"sleep 0.3; {t} show-buffer").rstrip()
        want = "untouched" if cancel else sample
        ok = got == want and not app_dump()["0"]["copy"]
        failed += not ok
        label = "cancel selection" if cancel else "wide selection through button release"
        report.append(("same " if ok else f"DIFF expected {want!r}, got {got!r} ") + label)
        print(report[-1], flush=True)
    with open(env["SVCLIPLOG"], encoding="utf-8") as f:
        copies = f.read().splitlines()
    if len(copies) != 1 or "abc漢字" not in copies[0]:
        raise RuntimeError(f"expected a single copy after clipboard release, got {copies!r}")
    report.append("same copy after clipboard release")
    print(report[-1], flush=True)

    # Read actual CSI I/O reports. tmux sends focus-in on pane switches
    # and attachment even when the control window is in the background.
    send(hwnd, 7, 0, 0)  # WM_SETFOCUS
    remote(f"{t} select-pane -t %0 && " + " && ".join(
        f"{t} respawn-pane -k -t %{i} 'stty raw -echo; printf \"\\033[?1004h\"; exec cat >> {rdir}/keys{i}'"
        for i in (0, 1)))
    time.sleep(0.5)
    remote(f": > {rdir}/keys0; : > {rdir}/keys1")
    gained, lost = b"\x1b[I", b"\x1b[O"
    send(hwnd, 8, 0, 0)  # WM_KILLFOCUS
    check("window loses focus", lost)
    remote(f"{t} select-pane -t %1")
    check("background pane switch ends unfocused", lost, gained + lost)
    send(hwnd, 7, 0, 0)
    check("window regains focus in new pane", right=gained)
    remote(f"{t} select-pane -t %0")
    check("foreground pane switch reported once", gained, lost)
    send(hwnd, 8, 0, 0)
    check("background before reattach", lost)
    remote(f"{t} detach-client -s cc")
    time.sleep(2)
    check("reattach in background ends unfocused", lost + gained + lost)
    send(hwnd, 7, 0, 0)
    check("focus after reattach", gained)
    remote(f"{t} setw synchronize-panes on")
    send(hwnd, 8, 0, 0)
    send(hwnd, 7, 0, 0)
    check("focus stays in the target pane with sync on", lost + gained)
    return failed


def drag_checks(t, hwnd, app_dump, report):
    """Drive the Windows mouse path. Check both the server and the displayed layout."""
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    panes = app_dump()
    cw, ch = panes["0"]["cell"]
    cols, rows = panes["0"]["grid"]
    tabs = [(x, rows-1) for x in (1, 7, 12)]
    failed = 0

    def mouse(msg, point):
        x, y = point
        send(hwnd, msg, int(msg in (0x201, 0x200)), ((y * ch + 1) << 16) | (x * cw + 1))

    def drag(start, end, via=None):
        mouse(0x201, start)
        if via:
            mouse(0x200, via)
        mouse(0x202, end)

    def title(pid):
        p = panes[pid]
        return p["left"] + 3, p["top"] - 1

    def check(label, ids, test=lambda p: True, order=None):
        nonlocal failed, panes
        lines = remote(f"sleep .15; {t} list-windows -F '#{{window_id}}'; "
                       f"{t} list-panes -F '#{{pane_id}} #{{pane_left}} #{{pane_top}} #{{pane_width}} #{{pane_height}}'").splitlines()
        windows = [s for s in lines if s.startswith("@")]
        layout = {s[1:].split()[0]: list(map(int, s.split()[1:])) for s in lines if s.startswith("%")}
        panes = app_dump()
        shown = {i: [p["left"], p["top"], p["w"], p["h"]] for i, p in panes.items()}
        ok = layout == shown and set(ids) == set(shown) and test(panes) and (order is None or order == windows)
        failed += not ok
        report.append(("same " if ok else "DIFF ") + label + ("" if ok else f": {layout=} {shown=} {windows=}"))
        print(report[-1], flush=True)

    check("initial panes", "012")
    drag(tabs[0], tabs[2], tabs[1])
    check("reorder across sparse indices", "012", order=["@1", "@2", "@0"])
    drag(tabs[2], tabs[0], tabs[0])
    check("restore tab order", "012", order=["@0", "@1", "@2"])
    x = panes["0"]["w"]
    drag((x, 4), (x+4, 4), (x+2, 4))
    check("border ends at release cell", "012", lambda p: p["0"]["w"] == x+4)
    x = panes["0"]["w"]
    y = panes["2"]["top"] - 1
    drag((x, y), (x-2, y+1), (x-2, y+1))
    check("corner moves both borders", "012", lambda p: p["0"]["w"] == x-2 and p["2"]["top"] == y+2)
    for action in ("cancel", "detach"):
        mouse(0x201, title("2"))
        mouse(0x200, (4, 3))
        if action == "cancel":
            send(hwnd, 0x1f, 0, 0)
        else:
            remote(f"{t} detach-client -s cc")
            time.sleep(2)
        mouse(0x202, (4, 3))
        check(action + " discards pane drop", "012", lambda p: p["2"]["left"] > 0)

    drag(title("2"), (8, 1))
    check("move pane above left pane", "012", lambda p: p["2"]["left"] == 0 and p["2"]["top"] < p["0"]["top"])
    mouse(0x201, title("2"))
    mouse(0x200, tabs[1])
    remote(f"sleep .15; {t} swap-window -d -s :2 -t :5")
    mouse(0x202, tabs[1])
    remote(f"sleep .15; {t} swap-window -d -s :2 -t :5; {t} select-window -t :0")
    check("external swap cancels pane drop onto tab", "012", order=["@0", "@1", "@2"])
    drag(title("2"), tabs[1], tabs[1])
    check("move pane to tab", "23")
    drag(title("2"), (cols-1, rows-1), (cols-1, rows-1))
    check("break pane into a window", "2")
    drag(tabs[0], tabs[0])
    check("select tab", "01")
    # Window indices are local to the session. A pending drag must not
    # reorder unrelated windows with the same indices in the new session.
    remote(f"{t} new-session -ds other 'exec sleep 300' && {t} new-window -dt other:2 'exec sleep 300'")
    mouse(0x201, tabs[0])
    mouse(0x200, tabs[1])
    remote(f"sleep .1; {t} switch-client -t other")
    time.sleep(.25)
    mouse(0x202, tabs[1])
    check("session switch cancels tab drag", "5", order=["@4", "@5"])

    # The tab labels stay identical even when the underlying windows move.
    remote(f"{t} new-window -dt other:5 'exec sleep 300'")
    time.sleep(1.2)
    mouse(0x201, tabs[0])
    mouse(0x200, tabs[1])
    selected = remote(f"sleep .1; {t} swap-window -d -s other:2 -t other:5; "
                      f"{t} display -p '#{{pane_id}}'").strip().removeprefix("%")
    mouse(0x202, tabs[1])
    check("external swap cancels stale tab drag", selected, order=["@4", "@6", "@5"])
    # Restore by ID even if the stale drag ran.
    remote(f"{t} swap-window -d -s @4 -t other:0; {t} select-window -t other:0; "
           f"{t} link-window -d -s other:0 -t other:8")
    time.sleep(.2)
    remote(f"{t} unlink-window -t other:8")
    check("unlinking another tab preserves the active window", "5", order=["@4", "@6", "@5"])
    remote(f"{t} select-window -t other:2; {t} select-window -t other:0")
    time.sleep(.25)
    mouse(0x201, tabs[0])
    mouse(0x200, tabs[1])
    remote(f"sleep .1; {t} kill-window -t other:2; {t} new-window -dt other:2 'exec sleep 300'")
    time.sleep(.25)
    mouse(0x202, tabs[1])
    check("reused window index cancels stale tab drag", "5", order=["@4", "@7", "@5"])
    mouse(0x201, tabs[0])
    mouse(0x200, tabs[1])
    remote(f"sleep .1; {t} move-window -r -t other")
    mouse(0x202, tabs[1])
    check("renumbering cancels stale tab drag", "5", order=["@4", "@7", "@5"])
    return failed


def sync_checks(t, rdir, hwnd, app_dump, report, clipboard):
    """Compare the bytes at both PTYs with different cursor and paste modes."""
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    with open(clipboard, "wb") as f:
        f.write("pasted 漢字\r\nline 2".encode())

    def run():
        results = {}

        def capture(label):
            output = remote("sleep .15; " + "; ".join(
                f"od -An -v -tx1 {rdir}/keys{i}; echo END; : > {rdir}/keys{i}" for i in (0, 1)))
            results[label] = tuple(bytes.fromhex(s) for s in output.split("END")[:2])

        def text(s):
            for c in s:
                send(hwnd, 0x102, ord(c), 0)

        def paste():
            send(hwnd, 0x8007, ord("V"), 2)
            text("\x16")

        remote(f"{t} setw synchronize-panes on; {t} select-pane -t %0")
        time.sleep(.2)
        text("abc漢字\x01")
        capture("synchronized typing")
        for vk in (0x26, 0x25, 0x74):
            send(hwnd, 0x8007, vk, 0)
        capture("synchronized special keys")
        for i in (0, 1):
            remote(f"{t} select-pane -t %{i}")
            time.sleep(.15)
            paste()
            text("after")
            capture(f"synchronized paste from %{i}")
        send(hwnd, 0x201, 1, (1 << 16) | 1)
        send(hwnd, 0x202, 0, (1 << 16) | 1)
        capture("mouse click across split")
        remote(f"{t} select-pane -t %0; {t} set -pt %1 synchronize-panes off")
        time.sleep(.15)
        text("solo")
        send(hwnd, 0x8007, 0x26, 0)
        paste()
        capture("pane excluded from synchronization")
        remote(f"{t} set -put %1 synchronize-panes; {t} select-pane -dt %1")
        paste()
        capture("peer with input disabled")
        remote(f"{t} select-pane -et %1; {t} copy-mode -t %1")
        paste()
        capture("peer in copy mode")
        remote(f"{t} send-keys -t %1 -X cancel; {t} resize-pane -Z -t %0")
        time.sleep(.15)
        paste()
        text("after")
        capture("paste then type while zoomed")
        remote(f"{t} resize-pane -Z -t %0; {t} setw synchronize-panes off")
        time.sleep(.15)
        paste()
        capture("synchronization off again")
        if remote(f"{t} list-buffers -F '#{{buffer_name}}' | grep -E '^sv(paste|report)-' || true"):
            raise RuntimeError("temporary input buffer left on the server")
        return results

    control = run()
    normal_client(t, hwnd, app_dump)
    normal = run()
    if not all(normal["synchronized typing"]) or not normal["mouse click across split"][0]:
        raise RuntimeError(f"unexpected native tmux input: {normal!r}")
    return compare_cases(control, normal, report)


def translated_key(hwnd, vk, mods=0, repeat=1):
    if not user32.SendMessageW(wintypes.HWND(hwnd), 0x8008, vk, mods | repeat << 8):
        raise RuntimeError("could not translate key in the test window")


def keyboard_checks(t, rdir, hwnd, app_dump, report):
    """Translate virtual keys on the test UI thread and compare raw pane input."""
    shift, ctrl, alt, altgr = 1, 2, 4, 6
    cases = [
        ("modifier changes", b"aAa\x01\x1baA", 65, (65, shift), 65, (65, ctrl), (65, alt), (65, shift)),
        ("repeated letter", b"aaaa", (65, 0, 4)),
        ("repeated backspace", b"\x7f"*3, (8, 0, 3)),
        ("repeated left", b"\x1b[D"*3, (0x25, 0, 3)),
        ("shift tab then tab", b"\x1b[Z\t", (9, shift), 9),
        ("control space", b"\x00", (32, ctrl)),
        ("control backspace", b"\x08", (8, ctrl)),
        ("shift backspace", None, (8, shift)),
        ("control shift backspace", None, (8, ctrl | shift)),
        ("control tab binding", b"tab", (9, ctrl)),
        ("control shift tab binding", b"prev", (9, ctrl | shift)),
        ("alt letter repeat", b"\x1ba"*3, (65, alt, 3)),
        ("repeated shift tab", b"\x1b[Z"*3, (9, shift, 3)),
        ("repeated enter", b"\r"*3, (13, 0, 3)),
        ("alt backspace", None, (8, alt)),
        ("control arrows", None, (0x25, ctrl), (0x27, ctrl)),
        ("shift arrows", None, (0x26, shift), (0x28, shift)),
        ("alt arrows", None, (0x26, alt), (0x28, alt)),
        ("control shift arrows", None, (0x26, 3), (0x28, 3)),
        ("shift enter", None, (13, shift)),
        ("control enter", None, (13, ctrl)),
        ("alt enter", None, (13, alt)),
        ("escape then text", b"\x1bx", 27, 88),
        ("focus during shortcut", b"\x7fa", 8, "focus", 65),
    ]
    thread = user32.GetWindowThreadProcessId(wintypes.HWND(hwnd), None)
    if user32.GetKeyboardLayout(thread) >> 16 == 0x041d:
        cases.extend([
            ("Swedish letters", "åäöÅÄÖ".encode(), 0xdd, 0xde, 0xc0, (0xdd, 1), (0xde, 1), (0xc0, 1)),
            ("AltGr symbols", "@£$€{[]}\\|".encode(), *[(k, altgr) for k in [50, 51, 52, 53, 55, 56, 57, 48, 0xbb, 0xe2]]),
            ("acute and diaeresis", "éü".encode(), 0xdb, 69, 0xba, 85),
            ("dead key then space", b"^~", (0xba, shift), 32, (0xba, altgr), 32),
            ("uncombined accent", "´x".encode(), 0xdb, 88),
            ("AltGr then control", b"@\x01a", (50, altgr), (65, ctrl), 65),
        ])

    def run():
        for _, _, *keys in cases:
            for key in keys:
                if key == "focus":
                    for msg in (8, 7):
                        user32.SendMessageW(wintypes.HWND(hwnd), msg, 0, 0)
                else:
                    translated_key(hwnd, *(key if isinstance(key, tuple) else (key,)))
            for c in "ZXZ":
                translated_key(hwnd, ord(c))
        chunks = bytes.fromhex(remote(f"sleep .4; od -An -v -tx1 {rdir}/keys; : > {rdir}/keys")).split(b"zxz")
        if len(chunks) != len(cases)+1 or chunks[-1]:
            raise RuntimeError(f"lost an input delimiter: {chunks!r}")
        return {case[0]: data for case, data in zip(cases, chunks)}

    control = run()
    normal_client(t, hwnd, app_dump)
    normal = run()
    expected = {label: data for label, data, *_ in cases if data is not None}
    failed = compare_cases(control, normal, report)
    for label, want in expected.items():
        got = normal[label]
        failed += got != want
        report.append(("same " if got == want else f"DIFF expected {want!r}, normal {got!r} ") + "bytes " + label)
        print(report[-1], flush=True)
    return failed


def binding_checks(t, rdir, hwnd, app_dump, report):
    """Send identical keys to control and normal tmux. Compare both raw PTYs."""
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    prefix, second = "\x02", "\x01"
    up, down, left, right, f1, f4, f5 = 0x26, 0x28, 0x25, 0x27, 0x70, 0x73, 0x74
    cases = [
        ("prefix twice", prefix, prefix),
        ("repeated arrows", prefix, up, up, down),
        ("second prefix and mixed repeats", second, "zz", up),
        ("unbound function key ends repeat", prefix, up, f5, "z", down),
        ("repeat expires", prefix, up, .65, up),
        ("custom table", prefix, "p", f1),
        ("repeat in custom table", prefix, "p", up, down, up),
        ("unbound custom key", prefix, "p", f5, up),
        ("rapid pane switch", prefix, "px", up, "right", prefix, left, "left"),
        ("repeat pane switch", prefix, right, left, "back"),
        ("reload binding", prefix, "r", .35, f4),
        ("unbind from prompt", prefix, ":unbind -n F4\r", .35, f4),
        ("bind from prompt template", prefix, "vQ\r", .35, f4),
    ]

    def run():
        for _, *keys in cases:
            for key in [*keys, "|"]:
                if isinstance(key, float):
                    time.sleep(key)
                elif isinstance(key, int):
                    send(hwnd, 0x8007, key, 0)
                else:
                    for c in key:
                        send(hwnd, 0x102, ord(c), 0)
        data = remote("sleep .3; " + "; ".join(
            f"od -An -v -tx1 {rdir}/keys{i}; echo END; : > {rdir}/keys{i}" for i in (0, 1)))
        left_bytes, right_bytes = (bytes.fromhex(s) for s in data.split("END")[:2])
        chunks = left_bytes.split(b"|")
        if len(chunks) != len(cases) + 1 or chunks[-1]:
            raise RuntimeError(f"lost an input delimiter: {left_bytes=}, {right_bytes=}")
        return chunks[:-1] + [right_bytes]

    control = run()
    remote(f"{t} unbind -qn F4; {t} select-pane -t %0")
    normal_client(t, hwnd, app_dump)
    normal = run()
    if normal[1] != b"UUD" or normal[-2:] != [b"Q", b"\x1b[Aright"]:
        raise RuntimeError(f"unexpected native tmux input: {normal!r}")
    labels = [c[0] for c in cases] + ["other pane input"]
    return compare_cases(dict(zip(labels, control)), dict(zip(labels, normal)), report)


def normal_client(t, hwnd, app_dump):
    user32.PostMessageW(hwnd, 0x8004, 0, 0)
    for _ in range(30):
        if len(app_dump()) == 1 and remote(f"{t} list-clients -F '#{{client_control_mode}}'").strip() == "0":
            return
        time.sleep(.15)
    raise RuntimeError("normal tmux client did not attach")


def compare_cases(control, normal, report):
    failed = 0
    for label, want in normal.items():
        got = control[label]
        failed += got != want
        report.append("same " + label if got == want else f"DIFF {label}: expected {want!r}, control {got!r}")
        print(report[-1], flush=True)
    return failed


def status_row(p):
    return p["status"] if "status" in p else "".join(cell[0] for cell in p["rows"][-1])


def soak_checks(t, cycles, app, hwnd, title, app_dump, report):
    """Return to the same single-window state before sampling resources."""
    def wait_for(ready, label):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            if ready():
                return
            time.sleep(.025)
        raise RuntimeError(f"cycle {i}: timed out waiting for {label}")

    def sample():
        clients = remote(f"{t} list-clients -F '#{{session_name}}'").split()
        if clients != ["cc"]:
            raise RuntimeError(f"cycle {i}: remaining clients {clients}")
        ps = r"""
$p = Get-Process -Id PROCESSID
$m = [System.Diagnostics.PerformanceCounterCategory]::new('GPU Process Memory').ReadCategory()['Total Committed']
$gpu = ($m.Values | Where-Object { $_.InstanceName -like "pid_$($p.Id)_*" } | Measure-Object -Property RawValue -Sum).Sum
Write-Output "$($p.PrivateMemorySize64) $($p.Threads.Count) $($p.HandleCount) $gpu"
""".replace("PROCESSID", str(app.pid))
        mem, threads, handles, gpu = map(int, subprocess.check_output(
            ["pwsh", "-NoProfile", "-NonInteractive", "-Command", ps], timeout=15).split())
        gdi, user = (user32.GetGuiResources(wintypes.HANDLE(app._handle), k) for k in (0, 1))
        report.append(f"cycle {i}: private {mem/2**20:.1f} MiB, GPU committed {gpu/2**20:.1f} MiB, "
                      f"{threads} threads, {handles} handles, {gdi} GDI, {user} USER")
        print(report[-1], flush=True)

    i = 0
    sample()
    for i in range(1, cycles + 1):
        pid = remote(f"{t} new-window -Pn work -F '#{{pane_id}}' 'seq 1 8000; printf READY; exec sleep 120' && "
                     f"{t} split-window -hd -t cc:work 'exec sleep 120'").strip()[1:]
        wait_for(lambda: any(show(row).startswith("READY") for row in app_dump().get(pid, {}).get("rows", [])), "history")
        scroll_wheel(hwnd, 2)
        wait_for(lambda: app_dump().get(pid, {}).get("scrolled", 0) >= 5, "scrollback")
        other = second_window(hwnd, title)
        try:
            wait_for(lambda: len(app_dump(other)) == 2, "second window")
        finally:
            user32.PostMessageW(other, WM_CLOSE, 0, 0)
        wait_for(lambda: not user32.IsWindow(wintypes.HWND(other)), "window close")
        remote(f"{t} kill-window -t cc:work && {t} switch-client -t other")
        wait_for(lambda: "1" in app_dump(), "session switch")
        detach = f"{t} detach-client -s cc && " if i % 5 == 0 else ""
        marker = f"cycle{i}"
        data = b"\x1bc" + marker.encode()
        remote(f"{t} switch-client -t cc && {detach}{t} send-keys -t %0 -H {data.hex(' ')}")
        wait_for(lambda: "0" in (d := app_dump()) and show(d["0"]["rows"][0]).strip() == marker, "return")
        user32.PostMessageW(hwnd, 0x102, ord(","), 0)
        wait_for(lambda: show(app_dump()["0"]["rows"][0]).startswith(marker + ","), "echo")
        if i % 5 == 0 or i == cycles:
            time.sleep(.5)
            sample()
    report.append(f"same {cycles} soak cycles")
    return 0


def layout_checks(name, rdir, count, app_dump, report, out):
    """Burst window and layout notifications, checking the last state in each burst."""
    t = f"tmux -L {name}"

    def burst(label, commands, panes, width=None):
        with open(os.path.join(out, "present.log")) as log:
            log.seek(0, 2)
            commands.append(f"rename-window -t cc:0 {label}")
            remote(t + " " + r" \; ".join(commands))
            deadline = time.perf_counter() + 5
            while time.perf_counter() < deadline:
                d = app_dump()
                p = d.get("0", {})
                if (len(d) == panes and p.get("active") and (width is None or p["w"] == width)
                        and status_row(p).strip() == f"{count}/{label}"):
                    break
                time.sleep(.02)
            else:
                raise RuntimeError(f"{label}: panes {list(d)}, width {p.get('w')}, status {p.get('status')}")
            time.sleep(.3)
            events = log.read()
        tm = json.loads(remote(f"python3 {rdir}/cap.py {name} cc"))
        d = app_dump()
        if tm.keys() != d.keys():
            raise RuntimeError(f"{label}: expected {list(tm)}, got {list(d)}")
        for pid in tm:
            diffs = compare(tm[pid], d[pid])
            if diffs:
                raise RuntimeError(f"{label} %{pid}: {diffs[:3]}")
        counts = " ".join(f"{key}={events.count('M tmux-' + key + ' ')}" for key in ("windows", "status", "seed", "titles"))
        report.append(f"same {label} {counts}")
        print(report[-1], flush=True)

    burst("tabs", [f"new-window -dt cc:{i} 'exec sleep 300'" for i in range(200, 220)] +
          [f"kill-window -t cc:{i}" for i in range(200, 220)], 1)
    hidden = count // 2
    burst("hidden", [f"split-window -hd -t cc:{hidden} 'exec sleep 300'",
                     f"kill-pane -t cc:{hidden}.1"] * 15, 1)
    split = "split-window -hd -t %0 'exec sleep 300'"
    burst("splits", [split, "kill-pane -t cc:0.1"] * 15 + [split], 2)
    burst("resize", [f"resize-pane -t %0 -x {width}" for width in [24, 35, 29, 42] * 30], 2, 42)
    burst("restore", ["kill-pane -t cc:0.1"], 1)
    return 0


def restore_checks(t, count, app, hwnd, app_dump, report, out):
    """Press a key at the first frame with the active pane, including on reattach."""
    with open(os.path.join(out, "present.log")) as log:
        freq = int(log.readline().split()[1])

        def wait(prefix, pane=None):
            deadline = time.perf_counter() + 8
            line = ""
            while time.perf_counter() < deadline:
                line += log.readline()
                if not line.endswith("\n"):
                    time.sleep(.001)
                    continue
                if line.startswith(prefix) and (pane is None or line.rstrip().endswith(f" {pane}")):
                    return int(line.split()[1 if prefix == "F " else 2])
                line = ""
            raise RuntimeError(f"timeout waiting for {prefix} {pane}")

        def verify(pid, text):
            deadline = time.perf_counter() + 3
            while time.perf_counter() < deadline:
                pane = app_dump().get(str(pid))
                if pane and any(show(row).startswith(text) for row in pane["rows"]):
                    return
                time.sleep(.005)
            raise RuntimeError(f"missing {text!r} in pane {pid}")

        for label, expected in [("launch", "READY,"), ("reattach", "READY,R,")]:
            if label == "reattach":
                remote(f"{t} detach-client -s cc && {t} send-keys -t %0 -l R")
            start = wait("M ssh-start " if label == "launch" else "M shell-ended ")
            shell = wait("M shell-started ")
            wait("M pane-ready ", 0)
            frame = wait("F ")
            if not user32.PostMessageW(hwnd, 0x102, ord(","), 0):
                raise ctypes.WinError()
            echo = wait("M arrived ")
            wait("F ")
            verify(0, expected)
            # PROCESS_MEMORY_COUNTERS_EX ends in PrivateUsage after two
            # DWORDs and eight SIZE_T counters.
            mem = (ctypes.c_size_t * 10)()
            if not ctypes.windll.psapi.GetProcessMemoryInfo(wintypes.HANDLE(app._handle), mem, ctypes.sizeof(mem)):
                raise ctypes.WinError()
            report.append(f"same {count} windows {label}, first frame {(frame-start)*1000/freq:.1f} ms "
                          f"({(frame-shell)*1000/freq:.1f} ms from shell), echo after frame {(echo-frame)*1000/freq:.1f} ms, "
                          f"private {mem[-1]/2**20:.1f} MiB")
            print(report[-1], flush=True)

        def switch(pid, key, expected):
            start = time.perf_counter()
            for ch in ("\x02", key):
                if not user32.PostMessageW(hwnd, 0x102, ord(ch), 0):
                    raise ctypes.WinError()
            verify(pid, expected)
            print(f"switch to %{pid} including dump: {(time.perf_counter()-start)*1000:.1f} ms", flush=True)

        switch(1, "n", "READY")
        switch(0, "p", "READY,R,")
        mid = count // 2
        remote(f"{t} send-keys -t %{mid} -l background && {t} select-window -t cc:{mid}")
        verify(mid, "READYbackground")
        report.append("same hidden output on first switch")
        switch(mid + 1, "n", "READY")
        report.append("same untouched window on first switch")
        log.seek(0)
        print("snapshots including switches:", sum(line.startswith("M tmux-seed ") for line in log))
    return 0


PRODUCERS = {"idle": 0, "hidden": 1, "switch": 1, "single": 1, "multi": 3, "staggered": 3}


def cpu_seconds(app):
    times = [ctypes.c_ulonglong() for _ in range(4)]
    if not ctypes.windll.kernel32.GetProcessTimes(wintypes.HANDLE(app._handle), *map(ctypes.byref, times)):
        raise ctypes.WinError()
    return (times[2].value + times[3].value) / 1e7


def pressure_checks(t, rdir, mode, app, hwnd, app_dump, report, out):
    """Time isolated echoes and check every producer's final screen."""

    def send(ch):
        if not user32.PostMessageW(hwnd, 0x102, ord(ch), 0):
            raise ctypes.WinError()

    # One outstanding comma at most. The flood alphabet contains no comma.
    remote(f"touch {rdir}/go")
    start = time.perf_counter()
    time.sleep(.6)
    before = cpu_seconds(app)
    probe = time.perf_counter()
    count = 0
    with open(os.path.join(out, "present.log"), "rb") as log:
        log.seek(0, 2)
        while time.perf_counter() - probe < 4.5:
            pressed = time.perf_counter()
            send(",")
            count += 1
            events = log.read()
            while b"M arrived " not in events:
                if time.perf_counter() - pressed > 3:
                    raise RuntimeError("no echo for three seconds")
                time.sleep(.002)
                events += log.read()
            time.sleep(max(0, .125 - (time.perf_counter() - pressed)))
    usage = (cpu_seconds(app) - before) / (time.perf_counter() - probe)
    print(f"{mode}: {100*usage:.1f}% of one core, {count} echoes", flush=True)

    def wait_for(pid, text):
        deadline = time.perf_counter() + 4
        while time.perf_counter() < deadline:
            pane = app_dump().get(str(pid))
            if pane and show(pane["rows"][0]).startswith(text):
                return
            time.sleep(.005)
        raise RuntimeError(f"pane %{pid} did not reach {text!r}")

    wait_for(0, "," * count)
    if mode in ("hidden", "switch"):
        if mode == "hidden":
            # Give tmux's one-second subscription two ticks to notice quiet.
            time.sleep(max(0, 8.3 - (time.perf_counter() - start)))
        with open(os.path.join(out, "present.log")) as log:
            snapshots = sum(line.startswith("M pane-ready ") and line.rstrip().endswith(" 1") for line in log)
        print(f"background snapshots before switch (including attach): {snapshots}", flush=True)
        switch = time.perf_counter()
        send("\x02")
        send("n")
        if mode == "hidden":
            wait_for(1, "DONE1")
            print(f"switch to completed window: {(time.perf_counter()-switch)*1000:.1f} ms including dump", flush=True)
    time.sleep(max(0, 6.3 - (time.perf_counter() - start)))
    for pid in range(1, 1 + PRODUCERS[mode]):
        wait_for(pid, f"DONE{pid}")
        remote(f"{t} send-keys -t %{pid} -l alive")
        wait_for(pid, f"DONE{pid}alive")
    report.append(f"same {mode} echoes and producer recovery")
    return 0


def title_checks(t, app_dump, report, log):
    """Measure title refreshes with two panes per window and 20 windows."""
    failed = 0

    def check(label, pid, title):
        nonlocal failed
        deadline = time.monotonic() + 2
        while True:
            got = app_dump().get(str(pid), {}).get("title")
            if got == "T:" + title or time.monotonic() >= deadline:
                break
        failed += got != "T:" + title
        report.append(("same " if got == "T:" + title else f"DIFF got {got!r} ") + label)
        print(report[-1], flush=True)

    def burst(label, pid):
        nonlocal failed
        start = os.path.getsize(log)
        # Send OSC 2 through the same raw cat as the lifecycle tests.
        commands = []
        for i in range(40):
            data = f"\x1b]2;{label}-{i}\x07".encode()
            commands.append(f"{t} send-keys -t %{pid} -H {data.hex(' ')} && sleep .02")
        remote(" && ".join(commands))
        time.sleep(.2)
        with open(log, "rb") as f:
            f.seek(start)
            lines = f.read().splitlines()
        requests = sum(b"#{T:pane-border-format}" in line for line in lines)
        # Count direct replies only. A subscription may independently push
        # the latest title on tmux's one-second timer.
        rows = [line.split(b" < ", 1)[1] for line in lines
                if b" < %" in line and b" T:" in line and b"%subscription-changed" not in line]
        # A coalesced update can return both panes of the visible window.
        ok = 0 < len(rows) <= 2 * requests if label == "visible" else not requests and not rows
        failed += not ok
        report.append(("same " if ok else "DIFF ") +
                      f"{label} title traffic: {requests} requests, {len(rows)} rows, {sum(map(len, rows))} payload bytes")
        print(report[-1], flush=True)

    burst("visible", 0)
    check("visible title after burst", 0, "visible-39")
    burst("hidden", 2)
    remote(f"{t} select-window -t cc:1")
    check("updated title on window switch", 2, "hidden-39")
    remote(f"{t} setw -g pane-border-status off")
    time.sleep(1.2)
    burst("disabled", 2)
    remote(f"{t} setw -g pane-border-status bottom")
    check("title after enabling borders", 2, "disabled-39")
    remote(f"{t} select-pane -t %3 -T external")
    check("external title change", 3, "external")
    remote(f"{t} detach-client -s cc && {t} select-pane -t %2 -T offline")
    check("title on reattach", 2, "offline")
    remote(f"{t} select-pane -t %2 -T attached")
    check("title subscription after reattach", 2, "attached")
    return failed


def status_checks(t, hwnd, app_dump, report):
    cw, ch = app_dump()["0"]["cell"]

    def run():
        results = {}
        for cols, indices in [(72, (0, 6, 11)), (41, (2, 5, 10)), (30, (0, 5, 11)), (26, (1, 9)), (15, (0, 5, 11)), (120, (0,))]:
            if not user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, cols * cw, 16 * ch, 0x16):
                raise ctypes.WinError(ctypes.get_last_error())
            for index in indices:
                remote(f"{t} select-window -t :{index}")
                time.sleep(.12)
                p = next(iter(app_dump().values()))
                if p["grid"][0] != cols:
                    raise RuntimeError(f"wrong width {p['grid']}")
                results[f"{cols} cols, active {index}"] = status_row(p)
        for justify, index in [("centre", 2), ("right", 3)]:
            remote(f"{t} set -g status-justify {justify}; {t} select-window -t :{index}")
            time.sleep(.2)
            results[justify] = status_row(next(iter(app_dump().values())))
        remote(f"{t} set -g status-justify left")
        user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, 15 * cw, 16 * ch, 0x16)
        for name in ["long-window-title-for-testing", "漢字資料", "emoji🌍"]:
            remote(f"{t} rename-window -t :5 '{name}'; {t} select-window -t :0; {t} select-window -t :5")
            time.sleep(.2)
            results[name] = status_row(next(iter(app_dump().values())))
        remote(f"{t} rename-window -t :5 foxtrot")
        return results

    control = run()
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    user32.SetWindowPos(wintypes.HWND(hwnd), None, 0, 0, 41 * cw, 16 * ch, 0x16)
    remote(f"{t} select-window -t :0; {t} select-window -t :5")
    time.sleep(.2)
    clicks = {}
    for label, x, want in [("left marker", 2, "5"), ("right marker", 36, "5"), ("clipped tab", 3, "3")]:
        point = ((15 * ch + 1) << 16) | (x * cw + 1)
        send(hwnd, 0x201, 1, point)
        send(hwnd, 0x202, 0, point)
        clicks[label] = want
        control[label] = remote(f"sleep .15; {t} display-message -p '#{{window_index}}'").strip()
    remote(f"{t} select-window -t :5")
    time.sleep(.2)
    row = status_row(app_dump()["5"])
    start = ((15 * ch + 1) << 16) | (row.index("5:foxtrot") * cw + 1)
    end = ((15 * ch + 1) << 16) | (3 * cw + 1)
    send(hwnd, 0x201, 1, start)
    send(hwnd, 0x200, 1, end)
    send(hwnd, 0x202, 0, end)
    control["drag to clipped tab"] = remote(f"sleep .2; {t} list-windows -F '#{{window_id}}'").split()
    clicks["drag to clipped tab"] = [f"@{i}" for i in [0, 1, 2, 5, 3, 4, 6, 7, 8, 9, 10, 11]]
    remote(f"{t} swap-window -d -s @3 -t :3; {t} swap-window -d -s @4 -t :4")
    normal_client(t, hwnd, app_dump)
    return compare_cases(control, run() | clicks, report)


def prompt_checks(t, rdir, hwnd, app_dump, report, clipboard):
    """Compare the effects of rename prompts, editing and confirmation on tmux."""
    send = user32.SendMessageW
    send.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]

    def text(s):
        raw = s.encode("utf-16-le")
        for i in range(0, len(raw), 2):
            send(hwnd, 0x102, int.from_bytes(raw[i:i + 2], "little"), 0)

    def paste(s):
        with open(clipboard, "wb") as f:
            f.write(s.encode())
        send(hwnd, 0x8007, ord("V"), 2)
        text("\x16")

    def run():
        results = {}

        def check(label):
            output = remote(f"sleep .15; {t} display-message -p '#{{window_name}}'; "
                            f"od -An -v -tx1 {rdir}/keys; : > {rdir}/keys")
            name, _, data = output.partition("\n")
            results[label] = name, bytes.fromhex(data)

        for label, keys in [
            ("edit rename", ["abc", 0x25, "Z"]),
            ("delete and home", ["漢字cd", 0x24, 0x2e, 0x23, "!"]),
            ("clear from middle", ["abc", 0x25, "\x15Z"]),
            ("paste into prompt", ["paste"]),
            ("quote rename", ['a "two" $HOME \\ # %1']),
            ("cancel", ["cancel"]),
        ]:
            text("\x02,")
            time.sleep(.15)
            text("\x15")
            for key in keys:
                if isinstance(key, int):
                    send(hwnd, 0x8007, key, 0)
                elif key == "paste":
                    paste("pasted 漢字")
                else:
                    text(key)
            text("\x03" if label == "cancel" else "\r")
            check(label)
        text("\x02,\x15fast")
        time.sleep(.15)
        text("\r")
        check("type before initial value arrives")
        text("\x02,more\r")
        check("append before initial value arrives")
        text("\x02,\x15")
        time.sleep(.15)
        text("\x15" + "0123456789"*9)
        time.sleep(.15)
        results["long input"] = status_row(next(iter(app_dump().values())))
        text("\x03")
        text("\x02:rename-window command\r")
        check("command prompt")
        text("\x02yn")
        check("decline confirmation")
        text("\x02yk")
        check("accept custom confirmation")
        return results

    control = run()
    # A second client can change the active window or pane while a local
    # prompt is open. Use harmless renames and raw test panes throughout.
    expected = {}
    remote(f"{t} rename-window original; {t} new-window -d -n safe 'exec sleep 300'; "
           f"{t} split-window -hd -t %0 'stty raw -echo; exec cat >> {rdir}/other'")
    time.sleep(.3)

    def switch(command, active):
        remote(f"{t} {command}")
        for _ in range(30):
            p = app_dump().get(str(active))
            if p and p["active"]:
                return p
        raise RuntimeError(f"pane %{active} did not become active after {command}")

    text("\x02,\x15wrong")
    time.sleep(.15)
    if "wrong" not in app_dump()["0"]["status"]:
        raise RuntimeError("rename prompt did not open")
    switch("select-window -t :1", 1)
    text("\r")
    control["rename cancelled on window switch"] = remote(f"sleep .15; {t} display -p '#{{window_name}}'").strip()
    expected["rename cancelled on window switch"] = "safe"
    switch("select-window -t :0", 0)
    text("\x02y")
    if "apply?" not in app_dump()["0"]["status"]:
        raise RuntimeError("confirmation did not open")
    switch("select-pane -t %2", 2)
    text("k")
    control["confirmation cancelled on pane switch"] = remote(f"sleep .15; {t} display -p '#{{window_name}}'").strip()
    expected["confirmation cancelled on pane switch"] = "original"

    for label, command in [("switch", "select-pane -t %0"), ("close", "kill-pane -t %2")]:
        if label == "close":
            switch("select-pane -t %2", 2)
            text("q")
        text("\x02[/needle")
        time.sleep(.15)
        if not app_dump()["2"]["copy"]:
            raise RuntimeError("copy mode did not open")
        switch(command, 0)
        text("live")
        control[f"input after search pane {label}"] = remote(f"sleep .15; cat {rdir}/keys; : > {rdir}/keys")
        expected[f"input after search pane {label}"] = "live"
        text("\x03")  # also recover if the prompt was left open
        remote(f"sleep .1; : > {rdir}/keys")

    text("\x02y")
    remote(f"sleep .1; {t} new-session -ds other -n safe 'exec sleep 300'; {t} switch-client -t other")
    time.sleep(.35)
    text("k")
    control["confirmation cancelled on session switch"] = remote(
        f"sleep .15; {t} display-message -t other: -p '#{{window_name}}'; {t} switch-client -t cc").strip()
    time.sleep(.2)
    remote(f"{t} rename-window original; {t} kill-window -t :1")
    normal_client(t, hwnd, app_dump)
    normal = run()
    normal["confirmation cancelled on session switch"] = "safe"
    return compare_cases(control, normal | expected, report)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default=os.path.join(ROOT, "target", "release", "svanterm3000.exe"))
    ap.add_argument("--scenarios", default=",".join(SCENARIOS))
    ap.add_argument("--seeds", type=int, default=1, help="runs of each scenario, each with new random output")
    ap.add_argument("--keep", action="store_true", help="leave the window and server when done")
    ap.add_argument("--lifecycle", action="store_true", help="change panes and windows, reconnect, then continue output")
    ap.add_argument("--tui", action="store_true", help="compare Neovim, less, fzf, htop and Git with tmux")
    ap.add_argument("--editor", action="store_true", help="time Neovim cursor motion, scrolling and paging")
    ap.add_argument("--latency", choices=("idle", "hidden", "split", "second", "normal", "ssh"), help="measure typing in a visible test window")
    ap.add_argument("--resize", action="store_true", help="resize the Windows client with three live panes")
    ap.add_argument("--multi", action="store_true", help="check two differently sized clients on one session")
    ap.add_argument("--protocol", action="store_true", help="check PTY size and terminal query replies")
    ap.add_argument("--pacing", choices=("hidden", "visible", "covered"), help="test input with GPU buffers busy")
    ap.add_argument("--input", action="store_true", help="check keys, pastes, mouse reports and selection in tmux panes")
    ap.add_argument("--sync", action="store_true", help="compare synchronized panes with native tmux")
    ap.add_argument("--clipboard", action="store_true", help="check tmux buffers, Neovim and OSC 52 with a fake clipboard")
    ap.add_argument("--drag", action="store_true", help="drag borders, pane titles and tabs")
    ap.add_argument("--bindings", action="store_true", help="compare control-mode bindings with a normal tmux client")
    ap.add_argument("--keyboard", action="store_true", help="compare Windows keyboard translation in both tmux modes")
    ap.add_argument("--mouse", action="store_true", help="test Neovim mouse input, Shift selection and click gestures")
    ap.add_argument("--status", action="store_true", help="compare window list overflow and tab targets")
    ap.add_argument("--titles", action="store_true", help="check and measure pane title updates across 20 windows")
    ap.add_argument("--pressure", choices=PRODUCERS, help="measure echo latency under output load")
    ap.add_argument("--restore", type=int, choices=[20, 50, 100], help="measure attach and reattach with N windows")
    ap.add_argument("--soak", type=int, metavar="N", help="repeat window, history and session changes N times")
    ap.add_argument("--layouts", type=int, choices=[20, 50, 100], help="measure layout bursts with N windows")
    ap.add_argument("--prompts", action="store_true", help="compare command prompts and confirmations")
    ap.add_argument("--recheck", action="store_true", help="compare the saved differences in out/ again (after changing this script)")
    ap.add_argument("--replay", action="store_true", help="the scenarios straight into tmux and libghostty-vt, no window: do they mean the same?")
    ap.add_argument("--probe", metavar="BYTES", help="what tmux and the app each make of these bytes (escapes as in Python: \x1b[3g)")
    ap.add_argument("--size", default="40x6", help="the pane for --probe, COLSxROWS")
    ap.add_argument("--bisect", metavar="'SCENARIO SEED COLS ROWS'", help="find the byte where a difference starts (a DIFF line gives these)")
    args = ap.parse_args()
    if args.soak is not None and args.soak < 1:
        ap.error("--soak needs a positive cycle count")
    sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace")
    if args.recheck:
        import glob

        for path in sorted(glob.glob(os.path.join(HERE, "out", "*-*-*.json"))):
            with open(path, encoding="utf-8") as f:
                d = json.load(f)
            diffs = compare(d["tmux"], d["app"]) if d["app"] else ["the app doesn't show this pane"]
            print(f"{'DIFF' if diffs else 'same'} {os.path.basename(path)}" + "".join("\n  " + x for x in diffs))
        return
    # A build without the bench feature would take neither --bench-vt nor
    # SVMONITOR, and start a normal session on the configured host.
    with open(args.exe, "rb") as f:
        if b"SVMONITOR" not in f.read():
            sys.exit("not a bench build (cargo build --release --features bench): refusing to launch")
    if args.bisect:
        bisect(args.exe, args.bisect)
        return
    if args.probe:
        probe(args.exe, args.probe, args.size)
        return
    if args.replay:
        # Each scenario whole, at the live run's pane sizes, with no window:
        # whether tmux and libghostty-vt agree on what it means.
        for scen in args.scenarios.split(","):
            # The Unicode probe needs four rows per case for both margins.
            sizes = [(40, 90)] if scen == "unicode" else [(97, 53), (97, 27), (97, 25)]
            for seed, (cols, rows) in enumerate(sizes):
                data = subprocess.run([sys.executable, "-I", os.path.join(HERE, "gen.py"), scen, str(seed), str(cols), str(rows)], capture_output=True, check=True).stdout
                rp = Replay(args.exe, cols, rows)
                try:
                    diffs = rp.run(data)[0]
                finally:
                    rp.close()
                state = "same" if not diffs else "KNOWN" if scen in KNOWN else "DIFF"
                detail = diffs if scen == "unicode" else diffs[:4]
                print(f"{state} {scen} {seed} {cols}x{rows}" + ("".join("\n  " + d for d in detail) if state == "DIFF" else ""), flush=True)
        return
    name = f"svbench-ctl{uuid.uuid4().hex[:12]}"
    mode = next((k for k in ("multi", "input", "sync", "clipboard", "resize", "lifecycle", "drag", "bindings", "status", "titles", "prompts", "tui", "editor", "keyboard", "mouse") if getattr(args, k)), "")
    if args.pressure:
        mode = "pressure-" + args.pressure
    if args.latency:
        mode = "latency-" + args.latency
    if args.pacing:
        mode = "pacing-" + args.pacing
    if args.protocol:
        mode = "protocol"
    if args.restore:
        mode = f"restore-{args.restore}"
    if args.soak:
        mode = "soak"
    if args.layouts:
        mode = f"layouts-{args.layouts}"
    traced = args.pressure or args.restore or args.layouts or args.soak or args.editor
    out = os.path.join(HERE, "out", mode)
    os.makedirs(out, exist_ok=True)
    for f in os.listdir(out):
        if os.path.isfile(os.path.join(out, f)):
            os.remove(os.path.join(out, f))
    rdir = f"/tmp/svanterm-bench/{name}"
    dump = os.path.join(out, "panes.json")
    work = os.path.join(out, "vt")
    os.makedirs(work, exist_ok=True)

    remote(f"mkdir -p {rdir}")
    scp(os.path.join(HERE, "gen.py"), os.path.join(HERE, "cap.py"), f"{HOST}:{rdir}/")
    t = f"tmux -L {name}"
    if args.latency == "ssh":
        # A plain SSH PTY with the kernel echoing and erasing our test character.
        job = "stty sane echo echoe erase '^?' -echonl; exec sleep 120"
    elif args.latency:
        job = tui_program(rdir, "nvim --clean -i NONE -n")
        remote(f"{t} -f /dev/null new-session -ds cc {job}")
        if args.latency in ("hidden", "split", "second"):
            create = {"hidden": "new-window -d", "split": "split-window -dv", "second": "new-session -ds load"}[args.latency]
            remote(f"{t} {create} 'while ! test -f {rdir}/go; do sleep .02; done; timeout 18 base64 /dev/urandom; sleep 60'")
    elif args.protocol:
        scp(os.path.join(HERE, "protocol.py"), f"{HOST}:{rdir}/")
        job = f"python3 {rdir}/protocol.py"
        remote(f"{t} -f /dev/null new-session -ds cc '{job}'")
    elif args.pacing:
        remote(f"{t} -f /dev/null new-session -ds cc 'stty raw -echo; exec cat'")
    elif args.mouse:
        job = tui_program(rdir, "nvim --clean -i NONE -n -c 'set mouse=a nowrap scrolloff=0' mouse.txt")
        remote(f"""awk 'BEGIN {{for (i=1;i<=200;i++) printf "row%03d alpha 漢字 omega\\n",i}}' > {rdir}/mouse.txt &&
{t} -f /dev/null new-session -ds cc {job} && {t} set -g assume-paste-time 0 &&
{t} split-window -hd -t cc 'stty raw -echo; printf "\\033[?1002h\\033[?1006h"; exec cat > {rdir}/neighbor'""")
    elif args.tui or args.editor:
        job = tui_program(rdir, "nvim --clean -i NONE -n -c 'set number nowrap' demo.py")
        remote(f"""awk 'BEGIN {{for (i=1;i<=5000;i++) printf "value_%04d = (%d + 42) * 3  # example line %d\\n",i,i,i}}' > {rdir}/demo.py &&
{t} -f /dev/null new-session -ds cc {job} && {t} set -g assume-paste-time 0""")
    elif args.soak:
        remote(f"{t} -f /dev/null new-session -ds cc 'stty raw -echo; exec cat' && "
               f"{t} set -g history-limit 10000 && {t} new-session -ds other 'exec sleep infinity'")
    elif args.restore or args.layouts:
        count = args.restore or args.layouts
        # A screen of coloured text, with space to echo input at the bottom.
        job = r'stty raw -echo; for i in $(seq 1 28); do printf "\033[3%dm%0100d\033[0m\r\n" $((i%8)) $i; done; printf READY; exec cat'
        remote(f"{t} -f /dev/null new-session -ds cc -x 120 -y 32 '{job}' && {t} set -g assume-paste-time 0 && "
               f"for i in $(seq 1 {count-1}); do {t} new-window -d '{job}' || exit 1; done")
        if args.layouts:
            remote(f"{t} set -g 'status-format[0]' '#{{session_windows}}/#{{window_name}}' && "
                   f"{t} set -g pane-border-status top")
    elif args.pressure:
        commands = [f"{t} -f /dev/null new-session -ds cc 'stty raw -echo; exec cat'",
                    f"{t} set -g assume-paste-time 0"]
        for i in range(1, 1 + PRODUCERS[args.pressure]):
            create = "new-window -d" if args.pressure in ("hidden", "switch") else "split-window -dv -t %0"
            seconds = i * 2 if args.pressure == "staggered" else 6
            commands.append(f"{t} {create} 'while ! test -f {rdir}/go; do sleep .02; done; "
                            f"timeout {seconds} base64 /dev/urandom; printf \"\\033cDONE{i}\"; stty raw -echo; exec cat'")
            if PRODUCERS[args.pressure] > 1:
                commands.append(f"{t} select-layout even-vertical")
        remote(" && ".join(commands))
    elif args.clipboard:
        remote(f"{t} -f /dev/null new-session -d -s cc 'exec sleep 300' && {t} set -g assume-paste-time 0")
    elif args.titles:
        cat = "'stty raw -echo; exec cat'"
        remote(f"{t} -f /dev/null new-session -d -s cc {cat} && "
               f"{t} setw -g pane-border-status top && {t} setw -g pane-border-format 'T:#{{pane_title}}' && "
               f"{t} split-window -hd -t cc:0 {cat} && " +
               " && ".join(f"{t} new-window -dt cc:{i} {cat} && {t} split-window -hd -t cc:{i} {cat}" for i in range(1, 20)))
    elif args.status:
        remote(f"{t} -f /dev/null new-session -d -s cc -n alpha 'exec sleep 300' && "
               f"{t} set -g status-left 'L:' && {t} set -g status-right ':END' && "
               f"{t} setw -g window-status-format '#I:#W' && {t} setw -g window-status-current-format '#I:#W*' && "
               + " && ".join(f"{t} new-window -d -n {s} 'exec sleep 300'" for s in
                           ["bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet", "kilo", "lima"]))
    elif args.prompts:
        remote(f"{t} -f /dev/null new-session -d -s cc -n original 'stty raw -echo; exec cat >> {rdir}/keys' && "
               f"{t} setw -g mode-keys vi && "
               f"{t} set -g status-keys emacs && {t} set -g assume-paste-time 0 && "
               f"{t} bind y confirm-before -c k -p 'apply?' 'rename-window confirmed'")
    elif args.keyboard:
        remote(f"{t} -f /dev/null new-session -d -s cc 'stty raw -echo; exec cat >> {rdir}/keys' && "
               f"{t} set -g assume-paste-time 0 && {t} bind -n C-Tab send-keys -l tab && "
               f"{t} bind -n C-S-Tab send-keys -l prev")
    elif args.bindings:
        remote(f"{t} -f /dev/null new-session -d -s cc 'stty raw -echo; exec cat >> {rdir}/keys0' && "
               f"{t} split-window -hd -t cc 'stty raw -echo; exec cat >> {rdir}/keys1' && "
               f"{t} set -g assume-paste-time 0 && {t} set -g repeat-time 400 && {t} set -g prefix2 C-a && "
               f"{t} bind -r Up send-keys -l U && {t} bind -r Down send-keys -l D && "
               f"{t} bind -r z send-keys -l Z && {t} bind p switch-client -T other && "
               f"{t} bind v command-prompt 'bind-key -n F4 send-keys -l \"%%\"' && "
               f"{t} bind -T other F1 send-keys -l F && {t} bind -T other x select-pane -R && "
               f"{t} bind -r -T other Up send-keys -l A && {t} bind -r -T other Down send-keys -l B && "
               f"echo 'bind-key -n F4 send-keys -l R' > {rdir}/reload && {t} bind r source-file {rdir}/reload")
    elif args.sync:
        remote(f"{t} -f /dev/null new-session -d -s cc "
               f"'stty raw -echo; printf \"\\033[?1002h\\033[?1006h\"; exec cat >> {rdir}/keys0' && "
               f"{t} split-window -hd -t cc "
               f"'stty raw -echo; printf \"\\033[?1h\\033[?2004h\\033[?1002h\\033[?1006h\"; exec cat >> {rdir}/keys1' && "
               f"{t} set -g mouse on && {t} set -g assume-paste-time 0")
    elif args.input:
        remote(f"{t} -f /dev/null new-session -d -s cc 'stty raw -echo; exec cat >> {rdir}/keys0' && "
               f"{t} split-window -hd -t cc 'stty raw -echo; printf \"\\033[?1h\\033[?2004h\"; exec cat >> {rdir}/keys1' && "
               f"{t} set -g focus-events on && {t} bind-key x select-pane -t %1 && {t} set-buffer -b svpaste keep && "
               f"{t} bind-key -n C-Tab send-keys -l TAB && {t} bind-key -n S-Enter send-keys -l SHIFT && "
               f"{t} bind-key -n C-Enter send-keys -l CTRL")
    else:
        # Three panes: one wide on the left, two on the right.
        program = "stty raw -echo; exec cat" if mode else "exec sleep 1000000"
        remote(f"{t} -f /dev/null new-session -d -s cc -x 200 -y 50 '{program}' && "
               f"{t} split-window -h -t cc '{program}' && {t} split-window -v -t cc '{program}'")
    if args.drag:
        remote(f"{t} set -g pane-border-status top && {t} set -g pane-border-format 'PANE #P' && "
               f"{t} new-window -dt cc:2 'exec sleep 300' && {t} new-window -dt cc:5 'exec sleep 300' && "
               f"""{t} set -g 'status-format[0]' '#[range=window|0]ZERO#[norange]  #[range=window|2]TWO#[norange]  #[range=window|5]FIVE#[norange]'""")
    title = "SVTEST-" + name.removeprefix("svbench-")
    env = dict(os.environ, SVMONITOR="DISPLAY1", SVPANEDUMP=dump, SVNOCLIPBOARD="1")
    si = subprocess.STARTUPINFO()
    if args.input or args.clipboard:
        env["SVCLIPBUSY"] = os.path.join(out, "clipboard-busy")
        env["SVCLIPLOG"] = os.path.join(out, "copies.txt")
        env["SVCLIPTEXTFILE"] = os.path.join(out, "paste.txt")
        with open(env["SVCLIPTEXTFILE"], "wb") as f:
            f.write(PASTE.encode())
    if mode:
        env["SVSIZE"] = "960x640"
        if args.multi or args.status or args.soak:
            env.update(SVWHOLE="1", SVHIDDEN="1")
        if args.resize or args.multi or args.drag or args.status or args.soak or args.tui or args.editor or args.latency or args.mouse or args.pacing:
            user32.SetThreadDpiAwarenessContext(ctypes.c_void_p(-4))
            env["SVPRESENTLOG"] = os.path.join(out, "present.log")
        else:
            env["SVRENDERER"] = "gdi"
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = 4 if args.latency else subprocess.SW_HIDE  # SW_SHOWNOACTIVATE
        if args.pacing:
            env.update(SVCOMPBUFS="3", SVSIZE="720x400", SVALLDRAWS="1")
            if args.pacing == "hidden":
                env["SVHIDDEN"] = "1"
            else:
                si.wShowWindow = 4
    with open(os.path.join(ROOT, "config.json"), encoding="utf-8") as f:
        host = json.load(f)["sshHost"]
    with open(os.path.join(out, "config.json"), "w", encoding="utf-8") as f:
        json.dump({"sshHost": host}, f)
    if args.prompts or args.sync:
        env["SVCLIPTEXTFILE"] = os.path.join(out, "paste.txt")
    if traced:
        env.update(SVHIDDEN="1", SVTRACE=out, SVPRESENTLOG=os.path.join(out, "present.log"))
    if args.restore:
        env["SVSIZE"] = "1600x940"
    if args.editor:
        env.update(SVSIZE="2400x1400", SVALLDRAWS="1")
    if args.mouse or args.resize:
        env["SVHIDDEN"] = "1"
        env["SVALLDRAWS"] = "1"
    if args.drag or args.bindings or args.status or args.prompts or args.clipboard or args.sync or args.titles or args.tui or args.keyboard or args.mouse:
        env.update(SVHIDDEN="1", SVTMUXLOG=os.path.join(out, "tmux.log"))
    command = ["--exec", job] if args.latency == "ssh" else ["--exec", f"{t} -C attach -t cc", "--exec-other", f"{t} attach -t cc", "--control"]
    if args.protocol:
        user32.SetThreadDpiAwarenessContext(ctypes.c_void_p(-4))
        env["SVHIDDEN"] = "1"
        command = ["--exec", f"{job}; exec {t} attach -t cc", "--exec-other", f"{t} -C attach -t cc"]
    app = subprocess.Popen([os.path.abspath(args.exe), *command, "--title", title], env=env, cwd=out, startupinfo=si)
    report = []
    failed = 0
    try:
        hwnd = None
        for _ in range(100):
            hwnd = user32.FindWindowW("svanterm", title)
            if hwnd:
                break
            time.sleep(0.1)
        if not hwnd:
            raise RuntimeError("no window")
        if not args.restore:
            time.sleep(3)  # attach, resize, seed

        def app_dump(window=hwnd):
            if os.path.exists(dump):
                os.remove(dump)
            if traced or args.tui or args.mouse:
                # Read only after Windows has finished replacing the file.
                user32.SendMessageW(wintypes.HWND(window), WM_APP_DUMP_PANES, 0, 0)
            else:
                user32.PostMessageW(window, WM_APP_DUMP_PANES, 0, 0)
            for _ in range(100):
                if os.path.exists(dump):
                    with open(dump, encoding="utf-8") as f:
                        return {str(p["id"]): p for p in json.load(f)}
                time.sleep(0.05)
            raise RuntimeError("no dump from the app")

        if args.tui:
            failed = tui_checks(name, rdir, hwnd, app_dump, report, args.exe, work)
        elif args.protocol:
            failed = protocol_checks(t, rdir, hwnd, app_dump, report)
        elif args.pacing:
            other = second_window(hwnd, title)
            try:
                failed = pacing(args.pacing, app, hwnd, other, app_dump, report, out)
            finally:
                user32.PostMessageW(other, WM_CLOSE, 0, 0)
        elif args.mouse:
            failed = mouse_checks(t, rdir, hwnd, app_dump, report, out)
        elif args.editor:
            failed = editor_checks(name, rdir, app, hwnd, app_dump, report, out)
        elif args.latency:
            other = None
            try:
                if args.latency == "second":
                    clients = f"{t} list-clients -F '#{{client_name}}'"
                    first = remote(clients).strip()
                    other = second_window(hwnd, title)
                    for _ in range(20):
                        added = set(remote(clients).splitlines()) - {first}
                        if added:
                            break
                        time.sleep(.1)
                    second, = added
                    remote(f"{t} switch-client -c {shlex.quote(second)} -t load")
                    time.sleep(.4)
                    if "1" not in app_dump(other) or "0" not in app_dump():
                        raise RuntimeError("test windows did not attach to separate sessions")
                    # The probe finds its target by title. Both windows start
                    # with the same title and position, so separate them.
                    rect = wintypes.RECT()
                    user32.GetWindowRect(wintypes.HWND(hwnd), ctypes.byref(rect))
                    if not user32.SetWindowPos(wintypes.HWND(other), None, rect.left-960, rect.top, 0, 0, 0x15):
                        raise ctypes.WinError()
                    title += "-editor"
                    if not user32.SetWindowTextW(wintypes.HWND(hwnd), title):
                        raise ctypes.WinError()
                failed = editor_latency(args.latency, t, rdir, hwnd, title, app_dump, report, out)
            finally:
                if other:
                    user32.PostMessageW(other, WM_CLOSE, 0, 0)
        elif args.soak:
            failed = soak_checks(t, args.soak, app, hwnd, title, app_dump, report)
        elif args.layouts:
            failed = layout_checks(name, rdir, args.layouts, app_dump, report, out)
        elif args.restore:
            failed = restore_checks(t, args.restore, app, hwnd, app_dump, report, out)
        elif args.pressure:
            failed = pressure_checks(t, rdir, args.pressure, app, hwnd, app_dump, report, out)
        elif args.multi:
            # Close during SSH channel setup, then exercise a fully attached
            # window on the same connection. Neither should leave a client.
            for _ in range(3):
                other = second_window(hwnd, title)
                user32.PostMessageW(other, WM_CLOSE, 0, 0)
                for _ in range(100):
                    if not user32.IsWindow(wintypes.HWND(other)):
                        break
                    time.sleep(0.05)
                else:
                    raise RuntimeError("second window did not close")
            other = second_window(hwnd, title)
            try:
                failed = multi(name, rdir, hwnd, other, app_dump, report)
            finally:
                user32.PostMessageW(other, WM_CLOSE, 0, 0)
            for _ in range(5):
                clients = remote(f"{t} list-clients -F '#{{client_pid}}'").split()
                if len(clients) == 1:
                    break
                time.sleep(0.2)
            else:
                raise RuntimeError(f"expected one tmux client after closing windows, got {clients}")
            report.append("same one remaining tmux client")
            print(report[-1], flush=True)
        elif args.drag:
            failed = drag_checks(t, hwnd, app_dump, report)
        elif args.keyboard:
            failed = keyboard_checks(t, rdir, hwnd, app_dump, report)
        elif args.bindings:
            failed = binding_checks(t, rdir, hwnd, app_dump, report)
        elif args.sync:
            failed = sync_checks(t, rdir, hwnd, app_dump, report, env["SVCLIPTEXTFILE"])
        elif args.status:
            failed = status_checks(t, hwnd, app_dump, report)
        elif args.titles:
            failed = title_checks(t, app_dump, report, env["SVTMUXLOG"])
        elif args.prompts:
            failed = prompt_checks(t, rdir, hwnd, app_dump, report, env["SVCLIPTEXTFILE"])
        elif args.clipboard:
            failed = clipboard_checks(t, rdir, hwnd, title, env, report)
        elif args.input:
            failed = input_checks(name, rdir, hwnd, app_dump, report, env)
        elif args.lifecycle or args.resize:
            failed = lifecycle(name, rdir, hwnd, app_dump, report, app, env.get("SVPRESENTLOG") if args.resize else None)
        for scen in [] if mode else args.scenarios.split(","):
            for seed in range(args.seeds):
                panes = [l.split() for l in remote(f"tmux -L {name} list-panes -t cc -F '#{{pane_id}} #{{pane_width}} #{{pane_height}}'").split("\n") if l]
                remote(f"rm -f {rdir}/done-*")
                gens = {pid[1:]: f"{scen} {seed * 10 + k} {w} {h}" for k, (pid, w, h) in enumerate(panes)}
                for k, (pid, w, h) in enumerate(panes):
                    cmd = f"python3 {rdir}/gen.py {scen} {seed * 10 + k} {w} {h}; touch {rdir}/done-{pid[1:]}; exec sleep 1000000"
                    remote(f"tmux -L {name} respawn-pane -k -t {pid} {json.dumps(cmd)}")
                t0 = time.time()
                while len([l for l in remote(f"ls {rdir} | grep '^done-' || true").split("\n") if l]) < len(panes):
                    if time.time() - t0 > 180:
                        raise RuntimeError(f"{scen}: scenario didn't finish")
                    time.sleep(0.5)
                ran = time.time() - t0
                # The app has it all once two dumps a second apart agree.
                prev = app_dump()
                for _ in range(30):
                    time.sleep(1)
                    cur = app_dump()
                    if cur == prev:
                        break
                    prev = cur
                tm = json.loads(remote(f"python3 {rdir}/cap.py {name}"))
                for pid, t in sorted(tm.items(), key=lambda kv: int(kv[0])):
                    a = cur.get(pid)
                    diffs = ["the app doesn't show this pane"] if a is None else compare(t, a)
                    tag = f"{scen} seed {seed} pane %{pid} ({t['w']}x{t['h']})"
                    vdiffs = None
                    if diffs and a is not None and pid in gens:
                        # Not as tmux has it: is it what libghostty-vt makes
                        # of the same output given straight? Then control
                        # mode delivered it all, in order, and the two
                        # terminals just read it differently.
                        g = gens[pid].split()
                        data = subprocess.run([sys.executable, "-I", os.path.join(HERE, "gen.py"), *g], capture_output=True, check=True).stdout
                        vdiffs = compare_vt(vt(args.exe, data, int(g[2]), int(g[3]), work), a)
                    if not diffs:
                        report.append(f"same {tag}")
                    elif vdiffs == []:
                        report.append(f"KNOWN {tag}: {KNOWN[scen]}" if scen in KNOWN else f"TMUX {tag}: the app shows what libghostty-vt makes of the output; tmux reads it differently (--bisect '{gens[pid]}'):\n  " + "\n  ".join(diffs[:3]))
                    else:
                        failed += 1
                        report.append(f"DIFF {tag} (--bisect '{gens.get(pid, '?')}'):\n  " + "\n  ".join(diffs) + ("\n against libghostty-vt given the output straight:\n  " + "\n  ".join(vdiffs) if vdiffs else ""))
                        with open(os.path.join(out, f"{scen}-{seed}-{pid}.json"), "w", encoding="utf-8") as f:
                            json.dump({"tmux": t, "app": a}, f, ensure_ascii=False)
                    print(report[-1], flush=True)
                print(f"  ({scen} seed {seed}: output took {ran:.1f} s)", flush=True)
    finally:
        with open(os.path.join(out, "report.txt"), "w", encoding="utf-8") as f:
            f.write("\n".join(report) + "\n")
        if not args.keep:
            if hwnd and app.poll() is None:
                user32.PostMessageW(hwnd, WM_CLOSE, 0, 0)
            try:
                app.wait(5)
            except subprocess.TimeoutExpired:
                app.kill()
            remote(f"tmux -L {name} kill-server; rm -rf {rdir}", check=False)
    if traced and not args.keep:
        path = os.path.join(out, f"{os.path.basename(os.path.dirname(os.path.abspath(args.exe)))}-{app.pid}.txt")
        with open(path) as f:
            lines = f.readlines()
        echoes = [float(l.split()[0]) for l in lines if l[0].isdigit()]
        print(next(l for l in lines if l.startswith("# output:")).strip())
        if args.restore:
            print("launch / reattach key to echo ms:", echoes)
        elif args.soak:
            if len(echoes) != args.soak:
                raise RuntimeError(f"expected {args.soak} timed echoes, got {len(echoes)}")
            for label, samples in [("first", echoes[:10]), ("last", echoes[-10:])]:
                print(f"{label} {len(samples)} echoes: p50 {sorted(samples)[len(samples)//2]} ms")
        elif args.pressure:
            echoes.sort()
            print(f"key to echo ms: p50 {echoes[len(echoes)//2]}, p90 {echoes[int(len(echoes)*.9)]}, max {echoes[-1]}")
    engine_diffs = sum(line.startswith(("KNOWN ", "TMUX ")) for line in report)
    if engine_diffs:
        print(f"{engine_diffs} terminal engine difference(s), {failed} other failure(s)")
    else:
        print(f"{failed} comparison(s) differ" if failed else "all panes the same")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
