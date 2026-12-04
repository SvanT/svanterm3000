# Without PresentMon: per tearscan sample, the time from the Present call
# returning (t1) to the panel's next scan start (blanking exit) in the
# scanline trace, and where the scan was at t1. If VRR answers our frame, the
# scan starts shortly after each present; at a fixed refresh the delay is
# spread over a whole refresh.
import sys, bisect, statistics as st
F = 10_000_000
for path in sys.argv[1:]:
    samples = [list(map(int, l.split())) for l in open(path) if not l.startswith('#')]
    trace = [tuple(map(int, l.split())) for l in open(path + '.scan')]
    tt = [t for t, _, _ in trace]
    starts = [tt[i] for i in range(1, len(trace)) if trace[i - 1][2] and not trace[i][2]]
    d, idle = [], 0
    for i, t0, s0, t1, s1, line in samples:
        k = bisect.bisect_left(starts, t1)
        if k < len(starts):
            d.append((starts[k] - t1) * 1000 / F)
        j = bisect.bisect_left(tt, t1)
        if j < len(trace) and trace[j][2]:
            idle += 1
    d.sort()
    q = lambda p: d[int((len(d) - 1) * p)]
    print(f"{path.split(chr(92))[-1]}: present returned -> next scan start ms: min {d[0]:.2f} p10 {q(.1):.2f} p50 {q(.5):.2f} p90 {q(.9):.2f} max {d[-1]:.2f} mean {st.mean(d):.2f}; panel in blanking at return: {idle}/{len(samples)}")
