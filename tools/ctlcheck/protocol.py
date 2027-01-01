"""Run inside the test PTY. Save replies out of band so they can't echo."""
import fcntl
import json
import os
import select
import struct
import sys
import termios
import tty
from pathlib import Path

queries = {
    "cursor": b"\033[4;9H\033[6n",
    "attributes": b"\033[c\033[>c",
    "size": b"\033[14t\033[16t\033[18t",
    "modes": b"\033[?2004h\033[?2004$p\033[?2004l\033[?2004$p",
    "colors": b"\033]10;?\007\033]11;?\007",
}

os.chdir(Path(__file__).parent)
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    while os.read(0, 1) == b"q":
        result = {"pty": struct.unpack("HHHH", fcntl.ioctl(0, termios.TIOCGWINSZ, bytes(8)))}
        for label, query in queries.items():
            os.write(1, query)
            reply = b""
            while select.select([0], [], [], .12)[0]:
                part = os.read(0, 4096)
                if not part:
                    sys.exit()
                reply += part
            result[label] = reply.decode("ascii")
        Path("reply.tmp").write_text(json.dumps(result))
        os.replace("reply.tmp", "reply")
finally:
    termios.tcsetattr(0, termios.TCSANOW, old)
