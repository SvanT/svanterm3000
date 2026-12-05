# frontback.ps1's analysis: <base>.marks + <base>.csv (PresentMon, --qpc_time).
import collections
import csv
import sys

base = sys.argv[1]
marks = {}
backs = []
bfronts = []
for line in open(base + '.marks'):
    k, *v = line.split()
    if k == 'a-back':
        backs.append(int(v[0]))
    elif k == 'b-front':
        bfronts.append(int(v[0]))
    else:
        marks[k] = [int(x) for x in v]
pid_a, pid_b = marks['pids']
rows = []
modes = []
for r in csv.DictReader(open(base + '.csv', encoding='utf-8-sig')):
    if r['TimeInQPC']:
        rows.append((int(r['TimeInQPC']), int(r['ProcessID']), r['PresentMode'].startswith('Hardware')))
        modes.append((int(r['TimeInQPC']), int(r['ProcessID']), r['PresentMode']))
rows.sort()
F = 1e7  # QPC ticks a second (10 MHz on this machine, as the present log's Q line)
name = base.replace('\\', '/').split('/')[-1]


def share(pid, t0, t1):
    p = [hw for t, q, hw in rows if q == pid and t0 <= t < t1]
    return len(p), sum(p)


s0, s1 = marks['steady'][0], marks['steady-end'][0]
n, hw = share(pid_a, s0, s1)
line = f'{name}: steady {(s1 - s0) / F:.0f} s, A {n} presents, {hw} on an overlay ({100 * hw / max(1, n):.0f}%)'
if pid_b:
    nb, hwb = share(pid_b, s0, s1)
    line += f'; B behind {nb} presents ({hwb} on an overlay)'
print(line)
for f, b in zip(bfronts, backs):
    first = next(((t - f) / F * 1000 for t, q, hw in rows if q == pid_b and f <= t < b and hw), None)
    n, hw = share(pid_b, f, b)
    kinds = collections.Counter(m for t, q, m in modes if q == pid_b and f <= t < b)
    print(f'  B in front {(b - f) / F:.0f} s: first overlay present {"never" if first is None else f"{first:.0f} ms"}; B {hw}/{n} on an overlay; ' + ', '.join(f'{m} x{k}' for m, k in kinds.items()))
for b in backs:
    first = next(((t - b) / F * 1000 for t, q, hw in rows if q == pid_a and t >= b and hw), None)
    n, hw = share(pid_a, b, b + int(3 * F))
    nb, hwb = share(pid_b, b, b + int(3 * F))
    print(f'  A back in front: first overlay present {"never" if first is None else f"{first:.0f} ms"}; 3 s: A {hw}/{n} on an overlay, B {nb} presents ({hwb} overlay)')
