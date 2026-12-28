"""Live SSH regression checks and startup timings for a Windows bench build."""
import argparse
import ctypes
import json
import os
import select
import shlex
import shutil
import socket
import socketserver
import statistics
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
CLOSE, CHAR, NEW, SWITCH, DUMP, KEY = 0x10, 0x102, 0x8002, 0x8004, 0x8005, 0x8007


def post(hwnd, msg, key=0, mods=0):
    if not USER.PostMessageW(hwnd, msg, key, mods):
        raise ctypes.WinError(ctypes.get_last_error())


def wait(what, test):
    end = time.monotonic() + 12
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

    def panes(self, hwnd):
        path = self.path / "panes.json"
        path.unlink(missing_ok=True)
        post(hwnd, DUMP)

        def read():
            try:
                return path.read_bytes()
            except (FileNotFoundError, PermissionError):
                return None  # still renaming the temporary file
        return ["".join(cell[0] for row in p["rows"] for cell in row)
                for p in json.loads(wait("pane dump", read))]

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

    @contextmanager
    def launch(self, hold=False, **ports):
        self.log.unlink(missing_ok=True)
        (self.path / "config.json").write_text(json.dumps(dict(sshHost=self.host, **ports)), encoding="utf-8")
        with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Relay) as relay:
            relay.daemon_threads = True
            relay.target, relay.hold = self.target, hold
            relay.slow = relay.offline = False
            relay.attempts, relay.release = [], threading.Event()
            threading.Thread(target=relay.serve_forever, args=(.05,), daemon=True).start()
            env = dict(os.environ, SVMONITOR="DISPLAY1", SVHIDDEN="1", SVNOCLIPBOARD="1",
                       SVSIZE="1600x960", SVCONNECT=f"127.0.0.1:{relay.server_address[1]}",
                       SVPANEDUMP=str(self.path / "panes.json"), SVPRESENTLOG=str(self.log),
                       SVCLIPFILES=str(self.path / (self.name + ".bin")))
            args = [self.path / "svanterm3000.exe", "--control", "--exec", self.tm + " -C attach -t e",
                    "--exec-other", self.tm + " attach -t e", "--title", "SVTEST-" + self.name]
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


def cancel_upload(app):
    path = app.path / (app.name + ".bin")
    length = 64 * 1024 * 1024
    with path.open("wb") as file:
        file.truncate(length)
    probe = f"stat -c %s /tmp/upload-????????/{path.name} 2>/dev/null || true"
    try:
        with app.launch() as relay:
            app.ready()
            relay.slow = True
            post(app.hwnd, KEY, ord("V"), 2)
            post(app.hwnd, CHAR, 22)
            size = wait("in-flight upload", lambda: int(app.remote(probe) or 0))
            check(0 < size < length, "partial SFTP file exists")
            post(app.hwnd, SWITCH)
            relay.slow = False
            app.ready(1)
            check(not app.remote(probe), "mode switch removes partial file")
            check(path.name not in "".join(app.panes(app.hwnd)), "no stale paste in new shell")
    finally:
        app.remote(f'for f in /tmp/upload-????????/{path.name}; do '
                   'd=$(dirname "$f"); if [ -f "$f" ] && [ ! -L "$d" ]; then '
                   'rm -f -- "$f" && rmdir -- "$d"; fi; done')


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
        cat = "'stty raw -echo; printf READY; exec cat'"
        try:
            app.remote(f"{app.tm} -f /dev/null new-session -d -s e {cat} && {app.tm} split-window -hd -t %0 {cat}")
            if args.profile:
                profile(app, args.profile)
            else:
                checks(app)
        finally:
            app.remote(app.tm + " kill-server 2>/dev/null || true")


if __name__ == "__main__":
    main()
