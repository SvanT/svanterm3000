# Join gpuprobe tearscan samples with PresentMon (--qpc_time): per sample,
# when the flip happened after the Present call, at which scanline, and
# whether that scanline fell inside the changed band (a visible cut); when
# the band was drawn, against the same frame held to the next vblank; and
# what a scanline guard would leave. Run by tearscan.ps1:
#   python tearscan.py <samples.txt> <presentmon.csv> [guard lines]
# Assumes a 10 MHz QPC (as on this machine).
import sys, csv, bisect, statistics as st

samples_path, csv_path = sys.argv[1], sys.argv[2]
F = 10_000_000  # QPC ticks per second (10 MHz here)
ms = lambda t: t * 1000 / F

head = open(samples_path).readline().split()
meta = dict(zip(head[1::2], head[2::2]))
period, band = float(meta['period_qpc']), int(meta['band'])
samples = [list(map(int, l.split())) for l in open(samples_path) if not l.startswith('#')]

trace = [tuple(map(int, l.split())) for l in open(samples_path + '.scan')]
tt = [t for t, _, _ in trace]
lines_total = max(l for _, l, _ in trace)
# The scanline of the picture's first row: the counter runs through the
# blanking first (its readings flagged InVerticalBlank, lines 0..A-1 here).
A = max((l for _, l, v in trace if v and l < 500), default=-1) + 1

def scan_at(t):
    i = bisect.bisect_left(tt, t)
    cands = [j for j in (i - 1, i) if 0 <= j < len(trace)]
    j = min(cands, key=lambda j: abs(tt[j] - t))
    return trace[j][1], trace[j][2], abs(tt[j] - t)

rows = list(csv.DictReader(open(csv_path, encoding='utf-8-sig')))
start_col = next(c for c in rows[0] if c.startswith('CPUStart'))
pm = []
for r in rows:
    try:
        pm.append((int(float(r[start_col])), r))
    except ValueError:
        pass
pm.sort(key=lambda x: x[0])
pt = [p[0] for p in pm]

modes, delays, cuts, flip_lines, dist = {}, [], 0, [], []
unmatched = 0
samples = [[i, t0, s0, t1, s1, line + A] for i, t0, s0, t1, s1, line in samples]
for i, t0, s0, t1, s1, line in samples:
    k = bisect.bisect_left(pt, t0 - 20000)  # within 2 ms before
    match = None
    for j in range(k, min(k + 4, len(pm))):
        if abs(pm[j][0] - t0) < 20000:
            match = pm[j][1]
            break
    if not match:
        unmatched += 1
        continue
    key = (match['PresentMode'], match['AllowsTearing'])
    modes[key] = modes.get(key, 0) + 1
    u = match.get('MsUntilDisplayed', 'NA')
    if u in ('NA', ''):
        continue
    shown = int(float(match[start_col]) + float(u) * F / 1000)
    fl, vb, err = scan_at(shown)
    delays.append(ms(shown - t1))
    flip_lines.append(fl)
    # How far below the scanline at the Present call the flip landed (lines),
    # wrapping at the frame.
    dist.append((fl - s1) % (lines_total + 1))
    if not vb and line <= fl < line + band:
        cuts += 1

print(f'  {len(samples)} samples, {unmatched} unmatched; scanlines 0..{lines_total}, picture from scanline {A}, refresh {ms(period):.3f} ms')
for (m, t), n in sorted(modes.items(), key=lambda x: -x[1]):
    print(f'  {n:4} x {m}, AllowsTearing={t}')
if delays:
    q = lambda v, p: sorted(v)[min(len(v) - 1, int(p * len(v)))]
    print(f'  Present returned -> flip (ms): min {min(delays):.3f} p50 {q(delays, .5):.3f} p90 {q(delays, .9):.3f} p99 {q(delays, .99):.3f} max {max(delays):.3f}')
    print(f'  flip lines below the scanline at Present return: min {min(dist)} p50 {q(dist, .5)} p90 {q(dist, .9)} max {max(dist)}')
    print(f'  flips inside the changed band (would cut it): {cuts} of {len(delays)}')

# When the band is really drawn: the beam reaching the band's first line
# with the new frame, from the Present call. And a guard: a tearing present
# only when the band starts more than G lines below the scanline at the
# Present call (or lies above it), else (fallback) presented at the vblank.
L = lines_total + 1
rate = L / period  # lines per QPC tick
tear_mode = meta['tear'] == 'true'
vis, guarded, guard_cuts, fallbacks = [], [], 0, 0
G = int(sys.argv[3]) if len(sys.argv) > 3 else int(2.0 * F / 1000 * rate)  # 2 ms of lines
def next_vblank_after(t):
    # The first trace reading at or after t in vertical blank, then the
    # first one after it out of it (line 0 drawn).
    i = bisect.bisect_left(tt, t)
    while i < len(trace) and not trace[i][2]:
        i += 1
    while i < len(trace) and trace[i][2]:
        i += 1
    return tt[i] if i < len(trace) else None
for i, t0, s0, t1, s1, line in samples:
    kk = bisect.bisect_left(pt, t0 - 20000)
    match = next((pm[j][1] for j in range(kk, min(kk + 4, len(pm))) if abs(pm[j][0] - t0) < 20000), None)
    if not match or match.get('MsUntilDisplayed', 'NA') in ('NA', ''):
        continue
    tf = int(float(match[start_col]) + float(match['MsUntilDisplayed']) * F / 1000)
    fl, vb, _ = scan_at(tf)
    if tear_mode:
        ahead = (line - fl) % L  # lines from the flip line down to the band
        drawn = tf + ahead / rate
        cut = (not vb) and line <= fl < line + band
        # Guard decided at the call: band within G lines below s0 -> fallback.
        danger = (line - s0) % L < G or (s0 - (line + band)) % L < 8
        if danger:
            fallbacks += 1
            v0 = next_vblank_after(t0 + int(0.5 * F / 1000))  # a vsynced present needs ~0.5 ms before the vblank
            gdrawn = v0 + (line - A) / rate if v0 else None
        else:
            gdrawn = drawn
            guard_cuts += cut
        if gdrawn:
            guarded.append(ms(gdrawn - t0))
    else:
        # Programmed at tf (PresentMon's time), shown from the next vblank.
        v0 = next_vblank_after(tf)
        drawn = (v0 if v0 else tf) + (line - A) / rate
    vis.append(ms(drawn - t0))
if vis:
    q = lambda v, p: sorted(v)[min(len(v) - 1, int(p * len(v)))]
    print(f'  Present call -> band drawn (ms): p50 {q(vis, .5):.2f} p90 {q(vis, .9):.2f} max {max(vis):.2f} mean {st.mean(vis):.2f}')
if tear_mode and guarded:
    print(f'  with a {G}-line guard: {fallbacks} fallbacks to the vblank, {guard_cuts} cuts; band drawn p50 {q(guarded, .5):.2f} p90 {q(guarded, .9):.2f} mean {st.mean(guarded):.2f}')

# Per tearing sample: the same frame, ready at the same time (its flip),
# held to the next vblank as a normal present is (counterfactual), against
# when tearing actually drew it; and with the guard (fallback = held).
if tear_mode:
    gain, held_all, tear_all, guard_all, rows_band = [], [], [], [], []
    for i, t0, s0, t1, s1, line in samples:
        kk = bisect.bisect_left(pt, t0 - 20000)
        match = next((pm[j][1] for j in range(kk, min(kk + 4, len(pm))) if abs(pm[j][0] - t0) < 20000), None)
        if not match or match.get('MsUntilDisplayed', 'NA') in ('NA', ''):
            continue
        tf = int(float(match[start_col]) + float(match['MsUntilDisplayed']) * F / 1000)
        fl, vb, _ = scan_at(tf)
        torn = tf + ((line - fl) % L) / rate
        v0 = next_vblank_after(tf)
        if not v0:
            continue
        held = v0 + (line - A) / rate
        danger = (line - s0) % L < G or (s0 - (line + band)) % L < 8
        held_all.append(ms(held - t0)); tear_all.append(ms(torn - t0))
        guard_all.append(ms((held if danger else torn) - t0))
        rows_band.append(((line - A) / (L - A), ms(held - t0), ms((held if danger else torn) - t0)))
    m = lambda v: st.mean(v)
    print(f'  same frames, mean from the call: held to the vblank {m(held_all):.2f} ms, torn {m(tear_all):.2f} ms, guarded {m(guard_all):.2f} ms')
    for lo, hi, name in [(0, .33, 'top third'), (.33, .67, 'middle third'), (.67, 1.01, 'bottom third')]:
        sel = [r for r in rows_band if lo <= r[0] < hi]
        if sel:
            print(f'    band in the {name}: held {m([r[1] for r in sel]):.2f} ms, guarded tearing {m([r[2] for r in sel]):.2f} ms (n={len(sel)})')
