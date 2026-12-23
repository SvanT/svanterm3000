#!/usr/bin/env python3
# Output for one tools/ctlcheck scenario, run in a pane of the throwaway
# tmux server: gen.py <scenario> <seed> <cols> <rows>. The same seed gives
# the same bytes; they go out in writes of random sizes (and now and then
# a pause), so tmux's reads, and so its %output lines, cut them anywhere.
import os
import random
import sys
import time

ESC = "\x1b"
CSI = ESC + "["

WORDS = ["tmux", "control", "mode", "pane", "svanterm", "ghostty", "render", "flood", "x", "--", "|", "0123456789", "Hello,", "world."]
BOX = "─│┌┐└┘├┤┬┴┼═║╔╗╚╝╠╣╦╩╬━┃"
LATIN = "åäöÅÄÖéüßøæ"
CJK = "漢字日本語中文한국어表示"
EMOJI = ["🙂", "👍", "👍🏽", "👨‍👩‍👧", "🇸🇪", "❤️", "✔️", "⚡", "🚀", "✓", "☃"]
COMBINING = ["é", "ä", "ñ", "o̲", "x⃝"]


def sgr(r, bg=True, uc=True):
    """A random SGR sequence (several attributes at once sometimes); with
    bg=False no background colours (see wrap_bg()), with uc=False no
    underline colours (see acs_uc())."""
    parts = []
    for _ in range(r.choice([1, 1, 1, 2, 3])):
        k = r.randrange(13)
        while (not bg and k in (3, 4, 6, 8)) or (not uc and k == 10):
            k = r.randrange(13)
        if k == 0:
            parts.append(str(r.choice([0, 0, 1, 2, 3, 4, 5, 7, 8, 9, 53, 22, 23, 24, 25, 27, 28, 29, 55, 39, 49])))
        elif k == 1:
            parts.append(str(r.randrange(30, 38)))
        elif k == 2:
            parts.append(str(r.randrange(90, 98)))
        elif k == 3:
            parts.append(str(r.randrange(40, 48)))
        elif k == 4:
            parts.append(str(r.randrange(100, 108)))
        elif k == 5:
            parts.append(f"38;5;{r.randrange(256)}")
        elif k == 6:
            parts.append(f"48;5;{r.randrange(256)}")
        elif k == 7:
            parts.append(f"38;2;{r.randrange(256)};{r.randrange(256)};{r.randrange(256)}")
        elif k == 8:
            parts.append(f"48;2;{r.randrange(256)};{r.randrange(256)};{r.randrange(256)}")
        elif k == 9:
            parts.append(f"4:{r.randrange(6)}")
        elif k == 10:
            parts.append(f"58;5;{r.randrange(256)}")
        elif k == 11:
            parts.append("59")
        else:
            parts.append("21")
    return CSI + ";".join(parts) + "m"


def sgr_empty(r, cols, rows):
    # Empty SGR parameters (0): first, in the middle, last.
    out = []
    for i in range(300):
        p = f"3{i % 8};4{(i + 3) % 8}"
        out.append(r.choice([f"{CSI};{p}m", f"{CSI}{p};;1m", f"{CSI}{p};m", f"{CSI}1;m"]) + r.choice(WORDS) + " " + f"{CSI}{p}m" + r.choice(WORDS) + "\r\n")
    return "".join(out) + CSI + "0m"


def table(r, cols, rows):
    # ccusage-like: a coloured box-drawing table, fast.
    out = []
    widths = [8, 10, 22, 14, 14, 12, 16]
    while sum(widths) + len(widths) + 1 > cols:
        widths.pop()
    line = lambda a, m, b: a + m.join("─" * w for w in widths) + b
    out.append(CSI + "36m" + line("┌", "┬", "┐") + CSI + "0m\r\n")
    for i in range(1500):
        cells = []
        for w in widths:
            v = r.choice([f"{r.randrange(10**8):,}", r.choice(WORDS), "- " + r.choice(["opus-4-8", "fable-5-1", "gpt-5.6-luna"]), f"${r.random() * 9999:.2f}"])
            cells.append(v[:w].rjust(w) if v[0].isdigit() or v[0] == "$" else v[:w].ljust(w))
        colour = CSI + r.choice(["33m", "32m", "0m", "1m"])
        out.append("│" + "│".join(colour + c + CSI + "0m" for c in cells) + "│\r\n")
        if r.random() < 0.2:
            out.append(line("├", "┼", "┤") + "\r\n")
    out.append(line("└", "┴", "┘") + "\r\n")
    return "".join(out)


def sgr_lines(r, cols, rows):
    out = []
    for _ in range(3000):
        n = r.randrange(0, cols * 2)
        s = ""
        while len(s) < n:
            s += sgr(r) + r.choice(WORDS) + " "
        out.append(s)
        out.append(r.choice([CSI + "0m\r\n", "\r\n", "\r\n", CSI + "0m\r\n"]))
    return "".join(out) + CSI + "0m"


def unicode_edges(_r, cols, rows):
    # Put the same string at the margin with one and two columns left.
    # The marker makes a wrap or cell-width difference visible in capture-pane.
    cases = ["e\u0301", "a\u0308\u0301", "漢", "한", "ａ", "❤️", "❤︎", "⚡︎", "☕️", "👍🏽", "🇸🇪", "👩‍💻",
             "🏳️‍🌈", "1️⃣", "👨‍👩‍👧‍👦", "⏺", "✻", "⎿", "\ue0b0", "\uf07b", "\U000f0004", "⚠️"]
    out = []
    for i, s in enumerate(cases[:rows // 4]):
        for offset in range(2):
            y = 4 * i + 2 * offset + 1
            out.append(f"{CSI}{y};1H{i}: {s}|{CSI}{y};{cols-offset}H{s}!")
    return "".join(out)


def wide(r, cols, rows):
    out = []
    for _ in range(1500):
        n = r.randrange(0, cols * 2)
        k = 0
        s = ""
        while k < n:
            t = r.randrange(8)
            if t == 0:
                w = r.choice(WORDS) + " "
            elif t == 1:
                w = r.choice(CJK)
            elif t == 2:
                w = r.choice(EMOJI)
            elif t == 3:
                w = r.choice(COMBINING)
            elif t == 4:
                w = r.choice(BOX) * r.randrange(1, 6)
            elif t == 5:
                w = r.choice(LATIN)
            elif t == 6:
                w = sgr(r, bg=False)
            else:
                w = " "
            s += w
            k += len(w)
        out.append(s + CSI + "0m\r\n")
    return "".join(out)


def cursor_ops(r, cols, rows):
    out = [CSI + "H" + CSI + "2J"]
    text = lambda: "".join(r.choice("abcdefghij0123456789 åö─┼漢") for _ in range(r.randrange(1, 20)))
    top, bot = 1, rows  # the scroll region
    for _ in range(6000):
        k = r.randrange(30)
        n = r.randrange(1, 8)
        if k == 0:
            out.append(f"{CSI}{r.randrange(1, rows + 3)};{r.randrange(1, cols + 3)}H")
        elif k in (1, 2, 3):
            out.append(text())
        elif k == 4:
            out.append(f"{CSI}{r.choice(['', '0', '1', '2'])}K")
        elif k == 5:
            out.append(f"{CSI}{r.choice(['', '0', '1', '2', '0', '1'])}J")
        elif k == 6:
            out.append(f"{CSI}{n}{r.choice('@PX')}")
        elif k == 7:
            # From column 1 (see il_column()) of a row in the scroll region
            # (see il_outside()); origin mode off so the row is the screen's.
            out.append(f"{CSI}?6l{CSI}{r.randrange(top, bot + 1)}H{CSI}{n}{r.choice('LM')}")
        elif k == 8:
            out.append(f"{CSI}{n}{r.choice('ST')}")
        elif k == 9:
            top = r.randrange(1, rows)
            bot = r.randrange(top + 1, rows + 1)
            # Origin mode off first: see origin_margin().
            out.append(f"{CSI}?6l{CSI}{top};{bot}r")
        elif k == 10:
            top, bot = 1, rows
            out.append(CSI + "?6l" + CSI + "r")
        elif k == 11:
            out.append(r.choice(["\n", ESC + "M", ESC + "D", ESC + "E", "\r", "\b", "\t", "\x0b", "\x0c"]))
        elif k == 12:
            # (No CHT, CSI I: see not_in_tmux().)
            out.append(r.choice([f"{CSI}{n}Z", ESC + "H", CSI + "g", CSI + "3g"]))
        elif k == 13:
            # (Saved from column 1, never with a wrap pending: see sc_wrap().)
            out.append(r.choice(["\r" + ESC + "7", ESC + "8"]))
        elif k == 14:
            out.append(r.choice([CSI + "4h", CSI + "4l"]))
        elif k == 15:
            out.append(r.choice([CSI + "?7l", CSI + "?7h", CSI + "?7h"]))
        elif k == 16:
            out.append(f"\rx{CSI}{n}b")  # from column 1: see rep_wrap()
        elif k == 17:
            out.append(f"{CSI}{n}{r.choice('ABCDEFG')}")
        elif k == 18:
            out.append(f"{CSI}{r.randrange(1, rows + 1)}d")
        elif k == 19:
            out.append(r.choice([CSI + "?6h", CSI + "?6l", CSI + "?6l"]))
        elif k == 20:
            out.append(r.choice([ESC + "(0", ESC + "(B", ESC + "(B", ESC + ")0", "\x0e", "\x0f"]))
        elif k in (21, 22, 23):
            # (No background: text wraps at the bottom here; see wrap_bg().)
            out.append(sgr(r, bg=False, uc=False))
        else:
            out.append(text())
    out.append(CSI + "r" + CSI + "?6l" + CSI + "4l" + CSI + "?7h" + ESC + "(B\x0f" + CSI + "0m")
    return "".join(out)


def alt(r, cols, rows):
    # vim-like: the alternate screen, a scroll region, a status line, back
    # out, and in again to stay.
    def screenful():
        s = CSI + "?1049h" + CSI + "H" + CSI + "2J"
        for y in range(1, rows):
            s += f"{CSI}{y};1H{CSI}38;5;{r.randrange(256)}m{y:4} {CSI}0m" + " ".join(r.choice(WORDS) for _ in range(r.randrange(cols // 6)))[: cols - 5]
        s += f"{CSI}{rows};1H{CSI}7m" + " NORMAL ".ljust(cols) + CSI + "0m"
        s += f"{CSI}1;{rows - 1}r"
        for _ in range(200):
            s += f"{CSI}{rows - 1};1H\n" + CSI + "K" + sgr(r) + " ".join(r.choice(WORDS) for _ in range(r.randrange(cols // 6)))[:cols] + CSI + "0m"
            if r.random() < 0.3:
                s += f"{CSI}1;1H" + ESC + "M" + CSI + "2K" + "top " + r.choice(WORDS)
        return s + CSI + "r" + f"{CSI}{r.randrange(1, rows)};{r.randrange(1, cols)}H"
    s = "".join(f"before {i}\r\n" for i in range(rows // 2))
    s += screenful() + CSI + "?1049l" + "".join(f"after {i}\r\n" for i in range(5))
    return s + screenful()


def flood(r, cols, rows):
    out = []
    for i in range(60000):
        n = r.randrange(0, cols + cols // 2)
        out.append(f"{CSI}3{i % 8}m{i:6}{CSI}0m " + "".join(r.choice("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/") for _ in range(n)) + "\r\n")
    return "".join(out)


def fuzz(r, cols, rows):
    # Random text and sequences; no queries, mouse modes, clipboard, bell
    # or colour changes (they'd act on the app or tmux, not the screen).
    out = []
    finals = "@ABCDEFGHJKLMPSTXZ`bdfgmr"  # not I, a or e: see not_in_tmux()
    # One alternate screen mode per run, set and reset as programs do (see
    # alt_mix()).
    # Only ever switched, not set again while set (see alt_again()). (No
    # 1048: tmux hasn't got it, see not_in_tmux().)
    alt_mode = r.choice([47, 1047, 1049])
    alt_on = False
    wrap_on = True
    modes = [1, 6, 7, 25, alt_mode, 2004, 12]
    for _ in range(20000):
        k = r.randrange(16)
        if k < 5:
            out.append("".join(r.choice("abcdefgh ijklmnop0123456789") for _ in range(r.randrange(1, 30))))
        elif k == 5:
            # (Nothing that combines while autowrap is off: see
            # nowrap_combine().)
            out.append(r.choice(LATIN + CJK + BOX) + (r.choice(EMOJI + COMBINING + [""]) if wrap_on else ""))
        elif k == 6:
            out.append(r.choice(["\r", "\n", "\b", "\t", "\x0b", "\x0c", "\x0e", "\x0f", "\r\n"]))
        elif k == 7:
            final = r.choice(finals)
            # Two parameters only where two are taken (see extra_params()).
            params = ";".join(str(r.randrange(0, rows + 2)) for _ in range(r.randrange(0, 3 if final in "Hfr" else 2)))
            # IL/DL from column 1 with no scroll region (see il_column(),
            # il_outside()); scroll regions with origin mode off (see
            # origin_margin()); REP from column 1, a few at most (see
            # rep_wrap()).
            if final in "LM":
                pre = "\r" + CSI + "?6l" + CSI + "r"
            elif final == "r":
                pre = CSI + "?6l"
            elif final == "b":
                # (Right after a character: see rep_control().)
                pre, params = "\r" + r.choice("xyz─"), str(r.randrange(1, 20))
            else:
                pre = ""
            out.append(pre + CSI + params + final)
        elif k == 8:
            m, hl = r.choice(modes), r.choice("hl")
            if m == alt_mode:
                hl = "l" if alt_on else "h"
                alt_on = not alt_on
            if m == 7:
                wrap_on = hl == "h"
            # (1049 saves the cursor: see sc_wrap().)
            out.append(("\r" if m == 1049 and hl == "h" else "") + CSI + "?" + str(m) + hl)
            if m == alt_mode:
                # A fresh saved cursor on the screen switched to, so that a
                # restore finds the same one in both (see sc_screen()).
                out.append("\r" + ESC + "7")
        elif k == 9:
            out.append(sgr(r, bg=False, uc=False))
        elif k == 10:
            e = r.choice(["7", "8", "D", "E", "H", "M", "(0", "(B", ")0", "c" if r.random() < 0.02 else "8", "=", ">"])
            out.append(("\r" if e == "7" else "") + ESC + e)
            if e == "c":
                alt_on, wrap_on = False, True
        elif k == 11:
            out.append(ESC + "]2;" + r.choice(WORDS) + r.choice(["\x07", ESC + "\\"]))
        elif k == 12:
            out.append(ESC + "]8;;https://example.com/" + r.choice(WORDS) + ESC + "\\" + r.choice(WORDS) + ESC + "]8;;" + ESC + "\\")
        elif k == 13:
            # Cut short: a sequence cancelled (CAN, SUB) or restarted. (Not
            # left open: the text after it could make a query, and tmux's
            # reply would be echoed into the pane.)
            out.append(CSI + str(r.randrange(10)) + r.choice(["\x18", "\x1a", ESC + "[0m"]))
        elif k == 14:
            out.append(f"{CSI}{r.randrange(1, rows + 1)};{r.randrange(1, cols + 1)}H")
        else:
            out.append(f"{CSI}?6l{CSI}{r.randrange(1, rows)};{r.randrange(2, rows + 1)}r")
    out.append(CSI + "r" + CSI + "?6l" + CSI + "4l" + CSI + "?7h" + (CSI + f"?{alt_mode}l" if alt_on else "") + ESC + "(B\x0f" + CSI + "0m")
    return "".join(out)


def wrap_bg(r, cols, rows):
    # Lines with a background colour, longer than the pane, at its bottom:
    # what colour is the line a wrap scrolls in?
    out = []
    for i in range(rows + 5):
        out.append(f"{CSI}4{i % 8}m" + (r.choice(WORDS) + " ") * (cols // 3) + CSI + "0m\r\n")
    return "".join(out)


def origin_margin(r, cols, rows):
    # A scroll region set in origin mode, then text: where does it go?
    out = [CSI + "H" + CSI + "2J" + CSI + "?6h"]
    for i in range(rows // 2):
        top = r.randrange(1, rows // 2)
        out.append(f"{CSI}{top};{r.randrange(top + 2, rows + 1)}r{i}:{r.choice(WORDS)}")
    return "".join(out) + CSI + "?6l" + CSI + "r"


def il_outside(r, cols, rows):
    # IL and DL with the cursor above or below the scroll region.
    out = [CSI + "H" + CSI + "2J"]
    for y in range(1, rows + 1):
        out.append(f"{CSI}{y}H{y}:{r.choice(WORDS)}")
    third = rows // 3
    out.append(f"{CSI}{third + 1};{2 * third}r")
    for _ in range(rows // 2):
        y = r.choice([r.randrange(1, third + 1), r.randrange(2 * third + 1, rows + 1)])
        out.append(f"{CSI}{y}H{CSI}{r.randrange(1, 3)}{r.choice('LM')}")
    return "".join(out) + CSI + "r"


def not_in_tmux(r, cols, rows):
    # CHT (CSI n I: forward n tab stops), HPR (CSI n a: right n columns),
    # VPR (CSI n e: down n rows), mode 1048 (save the cursor, restore it).
    out = []
    for i in range(rows // 3):
        if i % 2:
            out.append(f"{i}:{CSI}{r.randrange(1, 4)}{r.choice('Iae')}{r.choice(WORDS)}\r\n")
        else:
            out.append(f"{i}:{CSI}?1048h{CSI}{rows};{r.randrange(1, cols)}H{r.choice(WORDS)}{CSI}?1048l{r.choice(WORDS)}\r\n")
    return "".join(out)


def alt_again(r, cols, rows):
    # Mode 1049 set while set, or reset while reset: libghostty-vt clears
    # the screen again or restores the cursor again; tmux does nothing.
    out = []
    for i in range(rows // 3):
        out.append(f"{CSI}{r.randrange(1, rows)};{r.randrange(1, cols)}H{i}:{r.choice(WORDS)}{CSI}?1049{r.choice('hl')}{r.choice(WORDS)}")
    return "".join(out)


def nowrap_combine(r, cols, rows):
    # Autowrap off, text past the line's end, then a character and a
    # combining mark in the last column: tmux puts the mark on the cell
    # before.
    out = [CSI + "?7l"]
    for i in range(rows // 3):
        out.append(f"{CSI}{i + 1};{cols - 5}H{r.choice(WORDS)}{r.choice(WORDS)}\b{r.choice('ab─')}{r.choice(COMBINING)}")
    return "".join(out) + CSI + "?7h"


def acs_uc(r, cols, rows):
    # A line-drawing character written again over itself with only the
    # underline colour changed: tmux keeps the old cell.
    out = [ESC + "(0"]
    for i in range(rows // 3):
        c = r.choice("lqkxjmotn")
        out.append(f"{CSI}{i + 1};1H{c * 5}{CSI}{i + 1};2H{CSI}58;5;{r.randrange(256)}m{c * 3}{CSI}59m")
    return "".join(out) + ESC + "(B"


def sc_screen(r, cols, rows):
    # The cursor saved on one screen (main or alternate) and restored on
    # the other.
    out = []
    for i in range(rows // 3):
        on, off = (CSI + "?1047h", CSI + "?1047l") if i % 2 else (CSI + "?1047l", CSI + "?1047h")
        out.append(f"{on}{CSI}{r.randrange(1, rows)};{r.randrange(1, cols)}H{sgr(r, bg=False)}{ESC}7{CSI}0m{off}{ESC}8{i}:{r.choice(WORDS)}")
    return "".join(out)


def extra_params(r, cols, rows):
    # Sequences that take one parameter given two: tmux uses the first;
    # libghostty-vt ignores the sequence.
    out = []
    for i in range(rows // 3):
        out.append(f"{CSI}{i + 1};1H{i}:{r.choice(WORDS)}{CSI}{r.randrange(1, 4)};{r.randrange(1, 4)}{r.choice('@ACEGKLPSTXZ`b')}{r.choice(WORDS)}")
    return "".join(out)


def alt_mix(r, cols, rows):
    # The alternate screen entered with one of modes 47, 1047, 1049 and
    # left with another.
    out = []
    for i in range(rows // 3):
        on, off = r.sample([47, 1047, 1049], 2)
        out.append(f"{CSI}?{on}h{CSI}H{CSI}2Jalt {i}{CSI}?{off}lnormal {i}\r\n")
    return "".join(out)


def sc_wrap(r, cols, rows):
    # The cursor saved (DECSC) with a wrap pending at the line's end,
    # restored elsewhere, then text.
    return "".join(f"{CSI}{i * 2 + 1};{cols}H{r.choice('xy')}{ESC}7{CSI}{rows};1H{ESC}8{i}\r\n" for i in range(rows // 3))


def rep_control(r, cols, rows):
    # REP (CSI n b) with a control character, a sequence or a string
    # between it and the character it repeats.
    gaps = ["\r", "\b", CSI + "C", CSI + "1m", ESC + "]2;t\x07"]
    return "".join(f"{i}:{r.choice(WORDS)}{r.choice(gaps)}{CSI}{r.randrange(2, 6)}b\r\n" for i in range(rows // 3))


def rep_wrap(r, cols, rows):
    # REP (CSI n b) past the end of the line.
    return "".join(f"{i}:{CSI}{rows};{cols - r.randrange(0, 4)}H{r.choice('xy─漢')}{CSI}{r.randrange(2, 9)}b\r\n" for i in range(rows // 3))


def il_column(r, cols, rows):
    # IL and DL with the cursor past column 1, then text: where does it go?
    out = [CSI + "H" + CSI + "2J"]
    for i in range(rows // 2):
        out.append(f"{CSI}{r.randrange(1, rows)};{r.randrange(2, cols // 2)}H{CSI}{r.randrange(1, 3)}{r.choice('LM')}{i}:{r.choice(WORDS)}")
    return "".join(out)


SCENARIOS = {"table": table, "sgr": sgr_lines, "sgrempty": sgr_empty, "ilcolumn": il_column, "wrapbg": wrap_bg, "originmargin": origin_margin, "notintmux": not_in_tmux, "repwrap": rep_wrap, "repcontrol": rep_control, "altmix": alt_mix, "acsuc": acs_uc, "nowrapcombine": nowrap_combine, "altagain": alt_again, "scscreen": sc_screen, "extraparams": extra_params, "scwrap": sc_wrap, "iloutside": il_outside, "wide": wide, "unicode": unicode_edges, "cursor": cursor_ops, "alt": alt, "flood": flood, "fuzz": fuzz}


def main():
    name, seed, cols, rows = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
    r = random.Random(f"{name}:{seed}")
    data = (ESC + "c" + SCENARIOS[name](r, cols, rows)).encode()
    i = 0
    while i < len(data):
        n = r.choice([1, 3, 17, 200, 1000, 4096, 4096, 16384, 65536])
        end = min(i + n, len(data))
        while i < end:
            i += os.write(1, data[i:end])
        if r.random() < 0.005:
            time.sleep(0.01)


if __name__ == "__main__":
    main()
