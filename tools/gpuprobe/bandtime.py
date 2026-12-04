# One measure for every present mode, fixed refresh or VRR: from the Present
# call to the panel drawing the changed band (the scan reaching its first
# line with the new frame), by where the band is on the screen.
#   python bandtime.py <tearscan samples .txt> [presentmon .csv] [guard ms] [ready ms]
# Normal presents: the new frame starts at the first scan start (blanking
# exit) after Present returned, from the scanline trace alone, so this holds
# under VRR too (where PresentMon's displayed times sit on the nominal grid).
# Tearing presents need the flip time, from PresentMon (--qpc_time); for
# those it also prints the guard: tear only when the panel is in blanking or
# the band starts more than <guard ms> of lines below the scanline at the
# call, else present normally (drawn from the scan after the current one,
# which starts after the shortest blanking seen in the trace).
import sys, csv, bisect, statistics as st

F = 10_000_000  # QPC ticks per second here
ms = lambda t: t * 1000 / F
path = sys.argv[1]
head = open(path).readline().split()
meta = dict(zip(head[1::2], head[2::2]))
band, tear = int(meta['band']), meta['tear'] == 'true'
samples = [list(map(int, l.split())) for l in open(path) if not l.startswith('#')]
trace = [tuple(map(int, l.split())) for l in open(path + '.scan')]
tt = [t for t, _, _ in trace]
A = max((l for _, l, v in trace if v and l < 500), default=-1) + 1  # first picture scanline

# Scan starts (blanking exits) and blanking entries.
starts = [tt[i] for i in range(1, len(trace)) if trace[i - 1][2] and not trace[i][2]]
entries = [tt[i] for i in range(1, len(trace)) if not trace[i - 1][2] and trace[i][2]]
blanks = []
for e in entries:
    k = bisect.bisect_right(starts, e)
    if k < len(starts):
        blanks.append(starts[k] - e)
min_blank = sorted(blanks)[len(blanks) // 50]  # 2nd percentile: robust shortest blanking
# Line rate while scanning (lines per tick), from readings within one scan.
rates = []
for i in range(1, len(trace)):
    (ta, la, va), (tb, lb, vb) = trace[i - 1], trace[i]
    if not va and not vb and lb > la and tb > ta:
        rates.append((lb - la) / (tb - ta))
rate = st.median(rates)
cycle = st.median([b - a for a, b in zip(starts, starts[1:])])

def in_blank(t):
    j = bisect.bisect_left(tt, t)
    return j < len(trace) and trace[j][2]

def drawn_after_start(start, line):
    return start + (line - A) / rate

def next_start(t):
    k = bisect.bisect_left(starts, t)
    return starts[k] if k < len(starts) else None

def reach(t, line):
    # First reading at or after t with the scan inside the band.
    i = bisect.bisect_left(tt, t)
    while i < len(trace):
        _, l, v = trace[i]
        if not v and line <= l < line + band:
            return tt[i]
        i += 1
    return None

flips = {}
if tear:
    rows = list(csv.DictReader(open(sys.argv[2], encoding='utf-8-sig')))
    col = next(c for c in rows[0] if c.startswith('CPUStart'))
    pm = sorted((int(float(r[col])), r) for r in rows if r.get(col) not in (None, '', 'NA'))
    pt = [p[0] for p in pm]
    for i, t0, *_ in samples:
        k = bisect.bisect_left(pt, t0 - 20000)
        for j in range(k, min(k + 4, len(pm))):
            r = pm[j][1]
            if abs(pm[j][0] - t0) < 20000 and r['MsUntilDisplayed'] not in ('NA', ''):
                flips[i] = int(pm[j][0] + float(r['MsUntilDisplayed']) * F / 1000)
                break
guard_ms = float(sys.argv[3]) if len(sys.argv) > 3 else 2.0
G = guard_ms * F / 1000 * rate
L = max(l for _, l, _ in trace) + 1
H = max(l for _, l, v in trace if not v) + 1 - A  # picture lines
ready = float(sys.argv[4]) * F / 1000 if len(sys.argv) > 4 else 0.5 * F / 1000
# (normal presents: the frame is ready this long after Present returned; 0.5 ms
# reproduces PresentMon's flips at a fixed 240 Hz, and tearing flips came 0.59 ms p50)

res = {'normal': [], 'torn': [], 'guarded': []}
cuts = fallbacks = guard_cuts = 0
for i, t0, s0, t1, s1, line in samples:
    line += A
    pos = (line - A) / H
    if not tear:
        s = next_start(t1 + ready)
        if s:
            res['normal'].append((pos, ms(drawn_after_start(s, line) - t0)))
        continue
    tf = flips.get(i)
    if tf is None:
        continue
    d = reach(tf, line)
    if d is None:
        continue
    j = bisect.bisect_left(tt, tf)
    cut = j < len(trace) and not trace[j][2] and line <= trace[j][1] < line + band
    cuts += cut
    res['torn'].append((pos, ms(d - t0)))
    # In blanking at the call, the scan may start before the flip: count it as the top.
    s0 = A if in_blank(t0) else s0
    danger = (line - s0) % L < G or (s0 - (line + band)) % L < 8
    if danger:
        fallbacks += 1
        # Shown from the next scan start: right away from blanking, else after the
        # current scan and the shortest blanking (VRR; at a fixed refresh the same).
        k = bisect.bisect_left(entries, t1 + ready)
        s = next_start(t1 + ready) if in_blank(t1 + ready) else (entries[k] + min_blank if k < len(entries) else None)
        if s is None:
            continue
        g = drawn_after_start(s, line)
    else:
        g = d
        guard_cuts += cut
    res['guarded'].append((pos, ms(g - t0)))

print(f"{path.split(chr(92))[-1]}: scan cycle p50 {ms(cycle):.2f} ms, shortest blanking {ms(min_blank):.2f} ms, "
      f"scan 0..{L - 1} lines (picture from {A}), {len(samples)} samples, panel in blanking at the call {sum(in_blank(s[1]) for s in samples)}")
for name, v in res.items():
    if not v:
        continue
    d = sorted(x for _, x in v)
    thirds = []
    for lo, hi in [(0, 1 / 3), (1 / 3, 2 / 3), (2 / 3, 1.01)]:
        sel = [x for p, x in v if lo <= p < hi]
        thirds.append(f"{st.mean(sel):.2f}" if sel else '-')
    extra = ''
    if name == 'torn':
        extra = f", cuts {cuts}"
    if name == 'guarded':
        extra = f", {guard_ms} ms guard: {fallbacks} normal presents, {guard_cuts} cuts"
    print(f"  {name:8} call -> band drawn ms: mean {st.mean(d):.2f} p50 {d[len(d) // 2]:.2f} p90 {d[int(len(d) * .9)]:.2f}; "
          f"top/middle/bottom third {'/'.join(thirds)} (n={len(d)}{extra})")
