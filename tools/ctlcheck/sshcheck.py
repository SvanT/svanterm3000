"""Live SSH regression checks and startup timings for a Windows bench build."""
import argparse
import ctypes
import hashlib
import json
import os
import re
import select
import shlex
import shutil
import socket
import socketserver
import statistics
import struct
import subprocess
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from ctypes import wintypes as w
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
USER = ctypes.WinDLL("user32", use_last_error=True)
USER.FindWindowExW.argtypes = [w.HWND, w.HWND, w.LPCWSTR, w.LPCWSTR]
USER.FindWindowExW.restype = w.HWND
USER.PostMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]
USER.SendMessageW.argtypes = USER.PostMessageW.argtypes
CLOSE, CHAR, NEW, SWITCH, DUMP, KEY = 0x10, 0x102, 0x8002, 0x8004, 0x8005, 0x8007


def post(hwnd, msg, key=0, mods=0):
    if not USER.PostMessageW(hwnd, msg, key, mods):
        raise ctypes.WinError(ctypes.get_last_error())


def wait(what, test, timeout=12):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := test():
            return result
        time.sleep(.02)
    raise TimeoutError(what)


def now():
    # Windows perf_counter and SVPRESENTLOG both use QueryPerformanceCounter.
    return time.perf_counter_ns() / 1e6


class Relay(socketserver.BaseRequestHandler):
    """Count actual TCP connections. Optionally hold the first before SSH."""
    def handle(self):
        client = self.request
        server = self.server
        server.attempts.append((now(), client))
        if server.offline:
            return
        if server.hold and len(server.attempts) == 1:
            server.release.wait(15)
            return
        try:
            with socket.create_connection(server.target, timeout=5) as peer:
                peer.settimeout(None)
                for sock in (client, peer):
                    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                while True:
                    for src in select.select([client, peer], [], [])[0]:
                        data = src.recv(65536)
                        if not data:
                            return
                        if server.stalled and client is server.attempts[0][1]:
                            server.release.wait(15)
                        if src is client and server.slow:
                            time.sleep(.005)
                        (peer if src is client else client).sendall(data)
        except OSError:
            pass  # The tests deliberately break connections.


class App:
    def __init__(self, path, host):
        self.path = path
        self.host = host
        self.name = "svbench-ssh-" + uuid.uuid4().hex[:12]
        self.tm = "tmux -L " + self.name
        dest, sep, port = host.partition(":")
        self.target = (dest.split("@")[-1], int(port) if sep else 22)
        self.ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", str(self.target[1]), dest]
        self.log = path / "present.log"

    def remote(self, cmd):
        return subprocess.check_output(self.ssh + [cmd], stdin=subprocess.DEVNULL, timeout=20, text=True).strip()

    def windows(self):
        hwnd, result = None, []
        while hwnd := USER.FindWindowExW(None, hwnd, "svanterm", None):
            pid = w.DWORD()
            USER.GetWindowThreadProcessId(w.HWND(hwnd), ctypes.byref(pid))
            if pid.value == self.proc.pid:
                result.append(hwnd)
        return result

    def dump(self, hwnd):
        path = self.path / "panes.json"
        path.unlink(missing_ok=True)
        post(hwnd, DUMP)

        def read():
            try:
                return path.read_bytes()
            except (FileNotFoundError, PermissionError):
                return None  # still renaming the temporary file
        return json.loads(wait("pane dump", read))

    def panes(self, hwnd):
        return ["".join(cell[0] for row in p["rows"] for cell in row) for p in self.dump(hwnd)]

    def ready(self, count=2):
        def restored(hwnd):
            panes = self.panes(hwnd)
            return len(panes) == count and all("READY" in p for p in panes)
        windows = self.windows()
        wait(f"{count} panes per window", lambda: windows and all(map(restored, windows)))

    def events(self):
        try:
            lines = self.log.read_text().split("\n")[:-1]
        except (FileNotFoundError, PermissionError):
            return []
        if not lines:
            return []
        scale = 1000 / int(lines[0].split()[1])
        return [(x[1] if x[0] == "M" else "frame", int(x[2 if x[0] == "M" else 1]) * scale)
                for x in map(str.split, lines) if x and x[0] in ("M", "F")]

    def count(self, name):
        return sum(k == name for k, _ in self.events())

    def memory(self):
        mem = (ctypes.c_size_t * 10)()
        if not ctypes.windll.psapi.GetProcessMemoryInfo(w.HANDLE(self.proc._handle), mem, ctypes.sizeof(mem)):
            raise ctypes.WinError()
        return mem[-1] / (1 << 20)

    @contextmanager
    def launch(self, hold=False, direct=None, files=None, dib=None, **ports):
        self.log.unlink(missing_ok=True)
        (self.path / "config.json").write_text(json.dumps(dict(sshHost=self.host, **ports)), encoding="utf-8")
        with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Relay) as relay:
            relay.daemon_threads = True
            relay.target, relay.hold = self.target, hold
            relay.slow = relay.offline = relay.stalled = False
            relay.attempts, relay.release = [], threading.Event()
            threading.Thread(target=relay.serve_forever, args=(.05,), daemon=True).start()
            env = dict(os.environ, SVMONITOR="DISPLAY1", SVHIDDEN="1", SVNOCLIPBOARD="1",
                       SVSIZE="1600x960", SVCONNECT=f"127.0.0.1:{relay.server_address[1]}",
                       SVPANEDUMP=str(self.path / "panes.json"), SVPRESENTLOG=str(self.log))
            args = [self.path / "svanterm3000.exe", "--control", "--exec", self.tm + " -C attach -t e",
                    "--exec-other", self.tm + " attach -t e", "--title", "SVTEST-" + self.name]
            if direct:
                env["SVCLIPTEXTFILE"] = str(self.path / "paste.txt")
                args = [args[0], "--exec", direct, *args[-2:]]
            elif dib:
                env["SVCLIPDIB"] = str(dib)
            else:
                env["SVCLIPFILES"] = os.pathsep.join(map(str, files or [self.path / (self.name + ".bin")]))
            self.start = now()
            self.proc = subprocess.Popen(args, cwd=self.path, env=env)
            try:
                self.hwnd = wait("first window", self.windows)[0]
                wait("first connection", lambda: relay.attempts)
                yield relay
            finally:
                relay.release.set()
                for hwnd in self.windows():
                    post(hwnd, CLOSE)
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait()
                    raise
                finally:
                    relay.shutdown()


def check(condition, message):
    if not condition:
        raise AssertionError(message)
    print("ok", message, flush=True)


def checks(app):
    with app.launch(hold=True) as relay:
        for i in range(2, 5):
            post(app.hwnd, NEW)
            wait(f"{i} attached windows", lambda: len(app.windows()) == i)
        wait("four windows waiting on SSH", lambda: app.count("connection-start") == 4)
        failed = now()
        relay.release.set()
        app.ready()
        check(len(relay.attempts) == 2, "four windows share the failure and one retry")
        check(950 <= relay.attempts[1][0] - failed < 1750, "failed handshake respects the one-second retry")
        relay.attempts[-1][1].shutdown(socket.SHUT_RDWR)
        wait("four shells reconnecting", lambda: app.count("shell-ended") >= 8)
        post(next(h for h in app.windows() if h != app.hwnd), CLOSE)
        wait("one window closes", lambda: len(app.windows()) == 3)
        wait("three new shells", lambda: app.count("shell-started") >= 7)
        app.ready()
        check(len(relay.attempts) == 3, "one connection after a drop with a window closed")
        for hwnd in app.windows():
            post(hwnd, CHAR, ord("Z"))
        wait("input after reconnect", lambda: all("ZZZ" in "".join(app.panes(h)) for h in app.windows()))
        check(len(app.remote(app.tm + " list-clients").splitlines()) == 3, "three working clients, no stale client")

    with app.launch(hold=True) as relay:
        post(app.hwnd, NEW)
        wait("two shells waiting", lambda: app.count("connection-start") == 2)
        post(app.hwnd, SWITCH)
        wait("replacement handshake before the old one times out", lambda: len(relay.attempts) >= 2)
        check(relay.attempts[1][0] - relay.attempts[0][0] < 3000, "switch bypasses pending handshake")
        app.ready(1)
        check(len(relay.attempts) == 2, "switch replaces the stalled handshake in both windows")
        relay.release.set()
        for i in range(5):
            post(app.windows()[i % 2], KEY, ord("M"), 3)
        app.ready()
        check(len(app.remote(app.tm + " list-clients").splitlines()) == 2, "rapid toggles leave two control clients")

    forwarding(app)
    cancel_upload(app)


class Echo(socketserver.StreamRequestHandler):
    def handle(self):
        self.request.settimeout(8)
        self.wfile.write(self.rfile.read() + b"!")


def forwarding(app):
    # Pick fresh loopback ports at both ends. The remote echo server exits
    # when its SSH stdin closes, including on an assertion failure.
    echo = """
import socketserver, sys, threading
class Echo(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(b"ready")
        self.wfile.write(self.rfile.read() + b"!")
server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Echo)
print(server.server_address[1], flush=True)
threading.Thread(target=server.serve_forever, daemon=True).start()
sys.stdin.read()
"""
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Echo) as local, subprocess.Popen(
        app.ssh + ["python3 -u -c " + shlex.quote(echo)], stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as remote:
        local.daemon_threads = True
        threading.Thread(target=local.serve_forever, daemon=True).start()
        try:
            forward = int(remote.stdout.readline())
            reverse = local.server_address[1]
            probe = f"""
import socket
s = socket.create_connection(('127.0.0.1', {reverse}), 4)
s.sendall(b'reverse')
s.shutdown(socket.SHUT_WR)
print(s.makefile('rb').read().decode())
"""
            with app.launch(forwardPorts=[forward], reverseForwardPorts=[reverse]) as relay:
                for stage in ("initial", "switch", "drop"):
                    if stage == "switch":
                        with socket.create_connection(("127.0.0.1", forward), timeout=4) as old:
                            with old.makefile("rb") as stream:
                                check(stream.read(5) == b"ready", "forward connected before switch")
                                post(app.hwnd, SWITCH)
                                try:
                                    closed = not stream.read(1)
                                except ConnectionResetError:
                                    closed = True
                                check(closed, "switch closes the old forwarded channel")
                    elif stage == "drop":
                        relay.attempts[-1][1].shutdown(socket.SHUT_RDWR)
                        wait("reconnected shell", lambda: app.count("shell-started") >= 3)
                    app.ready(2 if stage == "initial" else 1)
                    with socket.create_connection(("127.0.0.1", forward), timeout=4) as client:
                        client.sendall(b"forward")
                        client.shutdown(socket.SHUT_WR)
                        with client.makefile("rb") as stream:
                            check(stream.read() == b"readyforward!", f"{stage} local forward half-close")
                    check(app.remote("python3 -c " + shlex.quote(probe)) == "reverse!", f"{stage} reverse forward half-close")
        finally:
            local.shutdown()
            remote.stdin.close()
            try:
                remote.wait(5)
            except subprocess.TimeoutExpired:
                remote.kill()


def cancel_upload(app, disconnect=False):
    path = app.path / (app.name + ".bin")
    length = 64 * 1024 * 1024
    with path.open("wb") as file:
        file.truncate(length)
    probe = f"stat -c %s /tmp/upload-????????/{path.name} 2>/dev/null || true"
    try:
        with app.launch() as relay:
            app.ready()
            relay.slow = True
            upload_paste(app)
            size = wait("in-flight upload", lambda: int(app.remote(probe) or 0))
            check(0 < size < length, "partial SFTP file exists")
            if disconnect:
                relay.attempts[-1][1].shutdown(socket.SHUT_RDWR)
            else:
                post(app.hwnd, SWITCH)
            relay.slow = False
            wait("new shell during upload", lambda: app.count("shell-started") == 2)
            app.ready(2 if disconnect else 1)
            if not disconnect:
                check(not app.remote(probe), "mode switch removes partial file")
            post(app.hwnd, CHAR, ord("!"))
            wait("working shell after upload interruption", lambda: "!" in "".join(app.panes(app.hwnd)))
            check(path.name not in "".join(app.panes(app.hwnd)), "no stale paste in new shell")
    finally:
        app.remote(f'for f in /tmp/upload-????????/{path.name}; do '
                   'd=$(dirname "$f"); if [ -f "$f" ] && [ ! -L "$d" ]; then '
                   'rm -f -- "$f" && rmdir -- "$d"; fi; done')


def upload_paste(app):
    start = now()
    USER.SendMessageW(app.hwnd, KEY, ord("V"), 2)
    USER.SendMessageW(app.hwnd, CHAR, 22, 0)
    return now() - start


def screenshot(path, w, h):
    # Opaque 32-bit Windows bitmap with blocks of colour, like screenshot_cost.
    with path.open("wb") as file:
        file.write(struct.pack("<IiiHH24x", 40, w, h, 1, 32))
        for y in range(0, h, 16):
            row = b"".join(bytes((v, v // 2, v, 0)) * 16
                           for v in ((x // 16 ^ y // 8) % 256 for x in range(0, w, 16)))
            file.write(row[:4*w] * min(16, h-y))


def upload_screenshots(app):
    dib = app.path / "shot.dib"
    screenshot(dib, 3840, 2160)
    paths = {}
    with app.launch(dib=dib):
        app.ready()
        def switch():
            for c in "\x02o":
                USER.SendMessageW(app.hwnd, CHAR, ord(c), 0)

        def received():
            for pane in app.dump(app.hwnd):
                text = "".join(cell[0] for row in pane["rows"] for cell in row)
                for path in re.findall(r"/tmp/upload-[0-9a-f]{8}/pasted-\d+-0\.png", text):
                    paths[path] = pane["id"]
            return len(paths) == 2

        try:
            switch()
            start = now()
            blocked = upload_paste(app)
            screenshot(dib, 2, 2)
            upload_paste(app)
            switch()
            wait("both screenshot paths", received)
            print(f"4K + tiny screenshot: UI {blocked:.1f} ms, both pasted {now()-start:.0f} ms", flush=True)
            sizes = app.remote("python3 -c " + shlex.quote(
                "import sys,struct\nfor p in sys.argv[1:]: print(*struct.unpack('>II',open(p,'rb').read(24)[16:24]))")
                + " " + " ".join(paths)).splitlines()
            print("pane ids", list(paths.values()), "PNG dimensions", sizes, flush=True)
            check(list(paths.values()) == [1, 1], "uploads target the pane selected at paste time")
            check(sizes == ["3840 2160", "2 2"], "screenshot paths arrive in paste order")
        finally:
            if paths:
                app.remote(" && ".join(f"rm -f -- {p} && rmdir -- {p.rsplit('/',1)[0]}" for p in paths))


def failed_batch(app):
    files = [app.path / f"{app.name}-{i}.bin" for i in range(3)]
    files[0].write_bytes(b"first")
    files[2].write_bytes(b"last")
    with app.launch(files=files):
        app.ready()
        upload_paste(app)
        def failed():
            title = ctypes.create_unicode_buffer(512)
            USER.GetWindowTextW(w.HWND(app.hwnd), title, len(title))
            return files[1].name in title.value
        wait("missing file reported", failed)
        check(app.name not in "".join(app.panes(app.hwnd)), "failed batch pastes no paths")
        probe = f"stat -c %s /tmp/upload-????????/{app.name}-?.bin 2>/dev/null || true"
        check(not app.remote(probe), "failed batch removes files created by its other transfers")


def upload_profile(app):
    for count, size in [(1, 16 << 20), (12, 4096)]:
        token = app.name[-12:] + f"-{count}-"
        files = [app.path / f"{token}{i}.bin" for i in range(count)]
        for path in files:
            path.write_bytes(os.urandom(size))
        with app.launch(files=files):
            app.ready()
            time.sleep(3)  # let the renderer warm up before sampling memory
            before = peak = app.memory()
            echoes = []
            start = now()
            blocked = upload_paste(app)

            def received():
                nonlocal peak
                peak = max(peak, app.memory())
                text = "".join(app.panes(app.hwnd))
                paths = re.findall(r"/tmp/upload-[0-9a-f]{8}/" + token + r"\d+\.bin", text)
                if len(paths) == count:
                    return paths
                t = now()
                post(app.hwnd, CHAR, ord(","))
                tick = wait("typing during upload", lambda: next(
                    (at for k, at in app.events() if k == "arrived" and at >= t), None))
                echoes.append(tick - t)

            paths = wait("uploaded file paths", received, 45)
            elapsed = now() - start
            print(f"{count} x {size} bytes: UI {blocked:.1f} ms, paths {elapsed:.0f} ms, "
                  f"{count*size/elapsed/1000:.2f} MB/s, private +{peak-before:.1f} MiB, "
                  f"echo median/max {statistics.median(echoes):.1f}/{max(echoes):.1f} ms", flush=True)
            names = " ".join(paths)
            try:
                hashes = app.remote("sha256sum -- " + names)
                check([line.split()[0] for line in hashes.splitlines()] ==
                      [hashlib.sha256(p.read_bytes()).hexdigest() for p in files], "file contents and path order")
            finally:
                app.remote(f"rm -f -- {names} && rmdir -- {paths[0].rsplit('/',1)[0]}")


def pressure(app):
    """A PTY that stops consuming input, then a link that stops carrying traffic."""
    size = 4 << 20
    (app.path / "paste.txt").write_bytes(b"x" * size)
    job = f"""
import os, time, tty
tty.setraw(0)
os.write(1, b'READY')
while c := os.read(0, 1):
    if c != b'x':
        os.write(1, c)
        continue
    time.sleep(.25)
    os.write(1, b'PROGRESS')
    time.sleep(1.5)
    left = {size} - 1
    while left:
        part = os.read(0, min(left, 65536))
        assert part and part == b'x' * len(part)
        left -= len(part)
    assert os.read(0, 1) == b'!'
    os.write(1, b'COMPLETE')
"""
    def paste():
        # A posted WM_CHAR can overtake a posted bench key.
        USER.SendMessageW(app.hwnd, KEY, ord("V"), 2)
        post(app.hwnd, CHAR, 22)
        post(app.hwnd, CHAR, ord("!"))

    def seen(hwnd, text):
        return text in "".join(app.panes(hwnd))

    with app.launch(direct="exec python3 -c " + shlex.quote(job)) as relay:
        post(app.hwnd, NEW)
        wait("two windows", lambda: len(app.windows()) == 2)
        app.ready(1)
        other = next(h for h in app.windows() if h != app.hwnd)
        for hwnd in (other, app.hwnd):
            post(hwnd, CHAR, ord("w"))
            wait("warm echo", lambda: seen(hwnd, "w"))
        time.sleep(3)
        before = app.memory()
        start = now()
        paste()
        time.sleep(.12)
        during = app.memory()
        echoes = []
        progress = None
        for _ in range(8):
            t = now()
            post(other, CHAR, ord(","))
            def echo():
                nonlocal progress
                if progress is None and seen(app.hwnd, "PROGRESS"):
                    progress = now()-start
                return next((tick for k, tick in app.events() if k == "arrived" and tick > t), None)
            arrived = wait("second window echo", echo)
            echoes.append(round(arrived-t))
            time.sleep(.05)
        if progress is None:
            wait("progress message", lambda: seen(app.hwnd, "PROGRESS"))
            progress = now()-start
        wait("complete paste and following key", lambda: seen(app.hwnd, "COMPLETE"))
        complete = now() - start
        time.sleep(.5)
        print(f"4 MiB paste: progress {progress:.0f} ms, complete {complete:.0f} ms, "
              f"other window echo ms {echoes}, private MiB {before:.1f} -> {during:.1f} -> {app.memory():.1f}", flush=True)
        check(len(relay.attempts) == 1, "two windows share one connection through a large paste")
        check(seen(other, "," * 8), "typing during paste arrives in the other window")
        for i in range(2, 5):
            paste()
            wait("repeat paste", lambda: "".join(app.panes(app.hwnd)).count("COMPLETE") == i)
            time.sleep(.3)
            print(f"paste {i}: {app.memory():.1f} MiB", flush=True)
        relay.stalled = True
        stalled = now()
        paste()
        post(app.hwnd, CHAR, ord("z"))
        wait("keepalive recovery without a TCP close", lambda: len(relay.attempts) > 1)
        wait("both shells restarted", lambda: app.count("shell-started") == 4)
        app.ready(1)
        print(f"Recovered in {now() - stalled:.0f} ms")
        check(len(relay.attempts) == 2 and not seen(app.hwnd, "z") and not seen(app.hwnd, "PROGRESS"),
              "stalled link reconnects both windows without replay")
        post(app.hwnd, CHAR, ord("?"))
        wait("fresh echo", lambda: seen(app.hwnd, "?"))
        check(progress < 1500, "shell output arrives before the remote program resumes reading")


def ordering(app):
    """Run the same bursts on a normal client and a control client."""
    tm = app.tm

    def keys(text):
        for ch in text:
            post(app.hwnd, CHAR, ord(ch))

    def run(native):
        def copies():
            if native:
                copy = app.remote(tm + " list-panes -a -F '#{pane_id} #{pane_in_mode}'")
                return [line.split()[0] for line in copy.splitlines() if line.endswith(" 1")]
            return ["%" + str(p["id"]) for p in app.dump(app.hwnd) if p["copy"]]

        app.remote(f"{tm} select-window -t e:0 && {tm} select-pane -t %0 && "
                   f"{tm} rename-window -t e:0 first && {tm} rename-window -t e:1 second")
        results = {}
        with app.launch(direct=tm + " attach -t e" if native else None):
            app.ready(1 if native else 2)
            time.sleep(.3)
            for label, switch in [("pane", "o"), ("window", "n")]:
                keys("\x02" + switch + "\x02[")
                time.sleep(.45)
                results[label + " then copy"] = copies()
                if label == "pane":
                    keys("\x02o")
                    time.sleep(.25)
                    keys("\x02oq")
                    time.sleep(.3)
                    results["return then quit copy"] = copies()
                else:
                    keys("q")
                    time.sleep(.2)
            keys("\x02p\x02,\x15renamed")
            time.sleep(.45)
            keys("\r")
            time.sleep(.3)
            results["switch then rename"] = app.remote(tm + " display -p '#{window_name}'")
            keys("\x02n\x02y")
            time.sleep(.45)
            keys("y")
            time.sleep(.3)
            results["switch then confirm"] = app.remote(tm + " display -p '#{window_name}'")
            keys("\x02j\x02,\x15fresh\r")
            time.sleep(.6)
            results["create then rename"] = app.remote(tm + " display -p '#{window_name}'")
        return results

    app.remote(f"{tm} set -g assume-paste-time 0 && {tm} set -g status-keys emacs && "
               f"{tm} bind y confirm-before -p apply 'rename-window confirmed' && "
               f"{tm} bind j new-window -n extra 'exec sleep 20' && "
               f"{tm} new-window -dt e:1 'stty raw -echo; printf READY; exec cat'")
    native = run(True)
    app.remote(tm + " kill-window -t e:2")
    control = run(False)
    print("native", native, "\ncontrol", control, flush=True)
    check(native == control, "switch immediately followed by copy, rename or confirmation")


def tmux_latency(app):
    """Time the client handling the server's reply, independent of dump polling."""
    tm = app.tm
    app.remote(f"{tm} respawn-pane -kt %0 'stty raw -echo; seq 1 2000; printf READY; exec cat' && " +
               " && ".join(f"{tm} new-window -dt e:{i} 'stty raw -echo; printf WIN{i}; exec cat'" for i in range(1, 6)))

    def elapsed(start, name, n=1):
        def find():
            ticks = [t for k, t in app.events() if k == name and t >= start]
            return ticks[n-1] - start if len(ticks) >= n else None
        return wait(name, find)

    def prefix(key):
        start = now()
        post(app.hwnd, CHAR, 2)
        post(app.hwnd, CHAR, ord(key))
        return start

    def echoes(label):
        samples = []
        for _ in range(10):
            start = now()
            post(app.hwnd, CHAR, ord(","))
            samples.append(elapsed(start, "arrived"))
        print(f"{label} echo ms: median {statistics.median(samples):.1f}, max {max(samples):.1f}", flush=True)

    with app.launch() as relay:
        app.ready()
        time.sleep(.5)
        echoes("idle")
        for key, pid in [("o", 1), ("o", 0), ("1", 2), ("3", 4), ("0", 0), ("3", 4), ("0", 0)]:
            start = prefix(key)
            reply = elapsed(start, "tmux-focus" if key == "o" else "tmux-switch")
            wait(f"active %{pid}", lambda: any(p["active"] and p["id"] == pid for p in app.dump(app.hwnd)))
            if key not in ("o", "0"):
                wait(f"window {key}", lambda: f"WIN{key}" in "".join(app.panes(app.hwnd)))
            seeded = any(k == "tmux-seed" and t >= start for k, t in app.events())
            ready = elapsed(start, "pane-ready") if seeded else reply
            print(f"prefix {key}: reply {reply:.1f} ms, ready {ready:.1f} ms", flush=True)

        start = now()
        if not USER.SetWindowPos(w.HWND(app.hwnd), None, 0, 0, 1200, 820, 0x16):
            raise ctypes.WinError()
        print(f"resize, two visible panes ready {elapsed(start, 'pane-ready', 2):.1f} ms", flush=True)
        app.ready()
        time.sleep(.3)
        start = prefix("[")
        print(f"history ready {elapsed(start, 'pane-ready'):.1f} ms", flush=True)
        post(app.hwnd, KEY, 0x21)  # Page Up
        wait("history scrolled", lambda: any(p["copy"] and p["scrolled"] for p in app.dump(app.hwnd)))
        post(app.hwnd, CHAR, ord("q"))
        wait("copy mode closed", lambda: not any(p["copy"] for p in app.dump(app.hwnd)))

        job = "import os,time\nfor _ in range(400):\n os.write(1,b'output\\r\\n'*4096); time.sleep(.01)"
        app.remote(f"{tm} respawn-pane -kt %1 " + shlex.quote("python3 -c " + shlex.quote(job) + "; exec sleep 15"))
        wait("busy split", lambda: "output" in "".join(app.panes(app.hwnd)))
        echoes("busy split")
        check(len(relay.attempts) == 1 and "," * 20 in "".join(app.panes(app.hwnd)),
              "tmux switching, resize, history and typing under load")


def profile(app, runs):
    samples = {"launch": [], "drop": [], "online": []}
    stages = ["ssh-start", "tcp-connected", "ssh-negotiated", "ssh-authenticated",
              "connection-ready", "shell-started", "tmux-windows", "pane-ready", "frame"]
    for _ in range(runs):
        # Include two reverse forwards like the installed configuration.
        with socket.socket() as a, socket.socket() as b:
            for sock in (a, b):
                sock.bind(("127.0.0.1", 0))
            ports = [sock.getsockname()[1] for sock in (a, b)]
        with app.launch(reverseForwardPorts=ports) as relay:
            for kind in samples:
                start = app.start
                if kind == "drop":
                    start = now()
                    relay.attempts[-1][1].shutdown(socket.SHUT_RDWR)
                elif kind == "online":
                    # Reject two retries, then restore the link halfway to
                    # the next retry. Time only from network availability.
                    relay.offline = True
                    attempts = len(relay.attempts)
                    relay.attempts[-1][1].shutdown(socket.SHUT_RDWR)
                    wait("two offline retries", lambda: len(relay.attempts) >= attempts + 2)
                    time.sleep(.5)
                    start = now()
                    relay.offline = False

                def timings():
                    ticks = [start]
                    for name, tick in app.events():
                        if tick >= ticks[-1] and name == stages[len(ticks)-1]:
                            ticks.append(tick)
                            if len(ticks) > len(stages):
                                return [ticks[-1] - start] + [b-a for a, b in zip(ticks, ticks[1:])]

                row = wait("first populated frame", timings)
                app.ready()
                samples[kind].append(row)
                print(kind, " ".join(f"{n:.1f}" for n in row), flush=True)
    print("median ms: total, before SSH, relay TCP, negotiation incl. server TCP, auth, forwards, "
          "channel, tmux layout, first pane, frame")
    for kind, rows in samples.items():
        print(kind, " ".join(f"{statistics.median(c):.1f}" for c in zip(*rows)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, default=ROOT / "target/release/svanterm3000.exe")
    parser.add_argument("--profile", type=int, metavar="RUNS", help="time launch, a forced drop and network recovery instead")
    parser.add_argument("--pressure", action="store_true", help="test a blocked paste, another window and a stalled link")
    parser.add_argument("--tmux-latency", action="store_true", help="time pane and window switches, resize, history and typing")
    parser.add_argument("--ordering", action="store_true", help="compare rapid switch and command sequences with native tmux")
    parser.add_argument("--uploads", action="store_true", help="check upload targets, order and contents")
    parser.add_argument("--upload-profile", action="store_true", help="time single and multi-file uploads and typing")
    parser.add_argument("--via", type=int, help="forward the test SSH connection through a localhost shaper port")
    args = parser.parse_args()
    if args.profile is not None and args.profile < 1:
        parser.error("--profile needs at least one run")
    if b"SVCONNECT" not in args.exe.read_bytes():
        parser.error("build with cargo build --release --locked --features bench first")
    host = json.loads((ROOT / "config.json").read_text(encoding="utf-8-sig"))["sshHost"]
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
        app = App(Path(tmp), host)
        shutil.copy2(args.exe, app.path / "svanterm3000.exe")
        shutil.copy2(args.exe.with_name("ghostty-vt.dll"), app.path)
        if args.via:
            app.target = ("127.0.0.1", args.via)
        if args.pressure:
            pressure(app)
            return
        cat = "'stty raw -echo; printf READY; exec cat'"
        try:
            app.remote(f"{app.tm} -f /dev/null new-session -d -s e {cat} && {app.tm} split-window -hd -t %0 {cat}")
            if args.uploads:
                upload_screenshots(app)
                failed_batch(app)
                cancel_upload(app, disconnect=True)
            elif args.upload_profile:
                upload_profile(app)
            elif args.ordering:
                ordering(app)
            elif args.tmux_latency:
                tmux_latency(app)
            elif args.profile:
                profile(app, args.profile)
            else:
                checks(app)
        finally:
            app.remote(app.tm + " kill-server 2>/dev/null || true")


if __name__ == "__main__":
    main()
