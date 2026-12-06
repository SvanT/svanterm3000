# Joins vrrtype.ps1's keys (<base>.keys), svanterm's present log
# (<base>.present) and gpuprobe's scanline trace (<base>.scan), all QPC.
# Per key: the echo's present = the first present after it; on screen = the
# first scan start at least 0.5 ms after that present (on the fixed grid a
# composition swapchain frame needs that before the vblank, see
# tools/gpuprobe/bandtime.py; under VRR our flip starts the scan).
# Under a flood (third argument "flood") frames never stop, so the echo's
# present is the first one after the app's echo mark (M echo) after the key.
#   python vrrtype.py <base> <label> [idle|flood]
import sys, bisect, statistics as st

base, label = sys.argv[1], sys.argv[2]
flood = len(sys.argv) > 3 and sys.argv[3] == 'flood'
# <pattern> <qpc> [1 if the window was in front]; keys typed while it wasn't are left out.
rows = [l.split() for l in open(base + '.keys') if l.strip()]
keys = [(r[0], int(r[1])) for r in rows if len(r) < 3 or r[2] == '1']
print(f'  {len(keys)} of {len(rows)} keys with the window in front')
F, P, E = 10_000_000, [], []
for l in open(base + '.present'):
    t = l.split()
    if t[0] == 'Q':
        F = float(t[1])
    elif t[0] == 'P':
        P.append(int(t[1]))
    elif t[0] == 'M' and len(t) > 2 and t[1] == 'echo':
        E.append(int(t[2]))
P.sort(); E.sort()
trace = [tuple(map(int, l.split())) for l in open(base + '.scan')]
tt = [t for t, _, _ in trace]
starts = [tt[i] for i in range(1, len(trace)) if trace[i - 1][2] and not trace[i][2]]
ms = lambda d: d * 1000 / F
ready = 0.5 * F / 1000

def blank_at(t):
    j = bisect.bisect_right(tt, t) - 1
    return j >= 0 and trace[j][2]

def stats(v):
    if not v:
        return 'n=0'
    v = sorted(v)
    q = lambda p: v[min(len(v) - 1, int(p * len(v)))]
    return f'n={len(v)} p50 {q(.5):.2f} p90 {q(.9):.2f} max {v[-1]:.2f} mean {st.mean(v):.2f}'

for pattern in ('typing', 'isolated', 'switch-first', 'switch'):
    if not any(p_ == pattern for p_, _ in keys):
        continue
    app, scan, total = [], [], []
    waiting = midscan = 0
    for p_, k in keys:
        if p_ != pattern:
            continue
        frm = k
        if flood:
            e = bisect.bisect_right(E, k)
            if e >= len(E) or ms(E[e] - k) > 200:
                continue
            frm = E[e]
        i = bisect.bisect_right(P, frm)
        if i >= len(P) or ms(P[i] - k) > 200:
            continue
        pt = P[i]
        j = bisect.bisect_left(starts, pt + ready)
        if j >= len(starts):
            continue
        app.append(ms(pt - k))
        scan.append(ms(starts[j] - pt))
        total.append(ms(starts[j] - k))
        if blank_at(pt):
            waiting += 1
        else:
            midscan += 1
    span = (keys[-1][1] - keys[0][1]) / F if keys else 1
    print(f'  {label} {pattern}: key -> echo presented {stats(app)}')
    print(f'      echo presented -> its scan starts {stats(scan)}')
    print(f'      key -> scan starts (echo row near the top) {stats(total)}')
    print(f'      panel waiting at the echo present {waiting}/{waiting + midscan}; mid-scan {midscan}')
print(f'  presents: {len(P)}, in {span:.0f} s')
