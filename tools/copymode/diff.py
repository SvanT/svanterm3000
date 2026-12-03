"""Copy mode against tmux: the same commands in tmux's copy mode and in
src/copymode.rs, on the same text, and where they differ.

    python tools/copymode/diff.py [host]

Runs a throwaway tmux server on the host (-L svcopydiff -f /dev/null, killed
at the end; host default dev.svant.se) with one 40x10 pane that printed
content below, then for each case in cases.txt: copy mode afresh, the
commands (send-keys -X), and the cursor, scroll position and copied text
(what the case copied, else the selection). The same runs here through the
ignored test copymode::tests::tmux_differential.

A case is commands separated by " ; ", each "[count*]name [argument]".
"""
import os, subprocess, sys, tempfile, unicodedata

HOST = sys.argv[1] if len(sys.argv) > 1 else 'dev.svant.se'
SX, SY = 40, 10
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SEPARATORS = ' =,'

CONTENT = [
    '$ ls -la /usr/local/bin',
    'total 1234',
    'drwxr-xr-x  2 root root 4096 Dec  1 12:00 .',
    'foo bar=baz,qux  (paren [bracket {brace} end]) tail',
    '    indented line here',
    '',
    'second paragraph starts',
    'continues here',
    '',
    '中文字符 mixed with ascii text',
    'error: something failed at line 42',
    'warning: unused variable `x`',
    'a very long line that goes on and on and on past the edge of the pane and wraps twice over',
    'key=value,other=thing done',
] + [f'line {i:02}: the quick brown fox {"error " if i % 7 == 0 else ""}jumps' for i in range(30)] + [
    'Error: Mixed Case here',
    '  ( nested ( parens ) here )',
    'end of output',
]


def width(c):
    return 2 if unicodedata.east_asian_width(c) in 'WF' else 1


def layout(lines):
    """Rows as tmux lays out the lines at SX columns: (text, wrapped)."""
    rows = []
    for line in lines:
        cur, col = '', 0
        for c in line:
            w = width(c)
            if col + w > SX:
                rows.append((cur, True))
                cur, col = '', 0
            cur += c
            col += w
        rows.append((cur, False))
    return rows


def sh_quote(s):
    return "'" + s.replace("'", "'\\''") + "'"


def tmux_script(cases):
    t = 'tmux -L svcopydiff'
    out = [f'{t} kill-server 2>/dev/null', 'mkdir -p /tmp/svcopydiff',
           f"cat > /tmp/svcopydiff/content.txt <<'SVEOF'", *CONTENT, 'SVEOF',
           f"{t} -f /dev/null new-session -d -s t -x {SX} -y {SY} 'sleep 0.5; cat /tmp/svcopydiff/content.txt; exec sleep 100000'"
           f" \\; set -g status off \\; set -g mode-keys vi \\; set -g wrap-search on \\; set -g word-separators {sh_quote(SEPARATORS)}",
           'sleep 1.5',
           f"{t} display -p -t t '#{{pane_width}} #{{pane_height}} #{{cursor_x}} #{{cursor_y}}'",
           f'{t} capture-pane -p -t t -S - -E -', 'echo @@ROWS']
    for i, case in enumerate(cases):
        out.append(f'{t} copy-mode -q -t t; {t} set-buffer EMPTYMARK; {t} copy-mode -t t')
        for cmd in case.split(' ; '):
            n, rest = None, cmd
            if '*' in cmd and cmd.split('*', 1)[0].isdigit():
                n, rest = cmd.split('*', 1)
            name, _, arg = rest.partition(' ')
            count = f'-N {n} ' if n else ''
            out.append(f'{t} send-keys -t t {count}-X {name}' + (f' {sh_quote(arg)}' if arg else '') + ' 2>/dev/null')
        out.append(f"{t} display -p -t t '#{{pane_in_mode}} #{{copy_cursor_x}} #{{copy_cursor_y}} #{{scroll_position}}'")
        out.append(f'{t} send-keys -t t -X copy-selection-no-clear 2>/dev/null')
        out.append(f'echo "@@CASE {i}"; {t} show-buffer; echo; echo @@END')
    out.append(f'{t} kill-server; rm -rf /tmp/svcopydiff')
    return '\n'.join(out) + '\n'


def esc(s):
    return s.replace('\\', '\\\\').replace('\n', '\\n')


def main():
    cases = [l for l in open(os.path.join(HERE, 'cases.txt'), encoding='utf-8').read().splitlines() if l.strip() and not l.startswith('#')]
    r = subprocess.run(['ssh', HOST, 'sh -s'], input=tmux_script(cases).encode(), capture_output=True)
    text = r.stdout.decode('utf-8')
    head, _, rest = text.partition('@@ROWS\n')
    meta, _, captured = head.partition('\n')
    w, h, cx, cy = map(int, meta.split())
    assert (w, h) == (SX, SY), meta
    rows = layout(CONTENT) + [('', False)]
    got = captured.rstrip('\n').split('\n')
    want = [t.rstrip(' ') for t, _ in rows][:len(got)]
    if got != want[:len(got)] or len(got) < len(rows) - 1:
        sys.exit('tmux laid the text out differently:\n' + '\n'.join(f'{a!r} {b!r}' for a, b in zip(got, want) if a != b))
    # Pair each case's display line (just before its @@CASE marker).
    chunks = rest.split('@@END\n')
    tm = []
    for i, ch in enumerate(chunks[:len(cases)]):
        before, _, after = ch.partition(f'@@CASE {i}\n')
        state = before.strip().split('\n')[-1].split()
        state = '0' if state[0] == '0' else ' '.join(state)
        buf = after[:-1] if after.endswith('\n') else after
        tm.append((state, esc(buf)))
    d = tempfile.mkdtemp()
    with open(os.path.join(d, 'rows.txt'), 'w', encoding='utf-8', newline='\n') as f:
        f.write('\n'.join(t + ('\\' if wr else '') for t, wr in rows))
    with open(os.path.join(d, 'meta.txt'), 'w') as f:
        f.write(f'{SX} {SY} {cx} {cy} {SEPARATORS}')
    with open(os.path.join(d, 'cases.txt'), 'w', encoding='utf-8', newline='\n') as f:
        f.write('\n'.join(cases))
    env = dict(os.environ, SVCOPYDIFF=d)
    r = subprocess.run(['cargo', 'test', '--release', 'tmux_differential', '--', '--ignored', '--nocapture'], cwd=ROOT, env=env, capture_output=True)
    ours = {}
    for l in r.stdout.decode('utf-8').splitlines():
        if l.startswith('CASE '):
            num, state, buf = l[5:].split('\t')
            ours[int(num)] = (state, buf)
    if len(ours) != len(cases):
        sys.exit('the test failed:\n' + r.stdout.decode('utf-8')[-3000:] + r.stderr.decode('utf-8')[-3000:])
    bad = 0
    for i, case in enumerate(cases):
        if tm[i] != ours[i]:
            bad += 1
            print(f'case {i}: {case}\n  tmux: {tm[i]}\n  ours: {ours[i]}')
    print(f'{len(cases) - bad} of {len(cases)} cases the same')


if __name__ == '__main__':
    main()
