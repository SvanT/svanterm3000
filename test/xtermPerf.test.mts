// Differential tests for src/xtermPerf.ts: a stock and a patched copy of
// xterm.js get identical input and must end in identical internal state.
// Runs before every `electron-forge package`/`make` (see forge.config.ts), so
// a build can't ship with a missing or misbehaving override.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { describe, test } from "node:test";
import { pathToFileURL } from "node:url";
import { applyXtermPerfPatches } from "../src/xtermPerf.ts";

const require = createRequire(import.meta.url);

// A fresh module instance each time, so patching one copy's prototypes
// doesn't leak into the stock copy used for comparison.
function loadXterm(): any {
  const path = require.resolve("@xterm/xterm");
  delete require.cache[path];
  return require(path);
}

// Vite bundles the ESM build (package.json "module") into the app, while
// require() gets the CommonJS build, so test both. A query string on the URL
// gives a fresh ESM module instance.
const esmUrl = pathToFileURL(require.resolve("@xterm/xterm").replace(/xterm\.js$/, "xterm.mjs")).href;
const builds: [string, any, any][] = [
  ["cjs", loadXterm().Terminal, loadXterm().Terminal],
  ["esm", (await import(`${esmUrl}?stock`)).Terminal, (await import(`${esmUrl}?patched`)).Terminal],
];
let Stock: any;
let Patched: any;

interface Opts {
  cols: number;
  rows: number;
  scrollback: number;
  unicode11?: boolean;
  screenReaderMode?: boolean;
}

// The app loads the unicode11 addon; print's fast path must agree with it too.
const { Unicode11Addon } = require("@xterm/addon-unicode11");

function makePair(opts: Opts): [any, any] {
  const { unicode11, ...termOpts } = opts;
  const stock = new Stock({ ...termOpts, allowProposedApi: true });
  const patched = new Patched({ ...termOpts, allowProposedApi: true });
  if (unicode11) {
    for (const t of [stock, patched]) {
      t.loadAddon(new Unicode11Addon());
      t.unicode.activeVersion = "11";
    }
  }
  const result = applyXtermPerfPatches(patched);
  assert.deepEqual(result.skipped, [], `patches skipped: ${result.skipped}`);
  return [stock, patched];
}

function write(term: any, data: string): void {
  term._core._writeBuffer.writeSync(data);
}

function snapshotBuffer(buffer: any): string[] {
  const out = [
    `cursor ${buffer.x},${buffer.y} ybase ${buffer.ybase} ydisp ${buffer.ydisp} region ${buffer.scrollTop}-${buffer.scrollBottom} lines ${buffer.lines.length}`,
  ];
  for (let i = 0; i < buffer.lines.length; i++) {
    const line = buffer.lines.get(i);
    const data: Uint32Array = line._data;
    const extras: string[] = [];
    for (let x = 0; x < line.length; x++) {
      const content = data[x * 3];
      const bg = data[x * 3 + 2];
      if (content & 0x200000) extras.push(`c${x}=${line._combined[x]}`);
      if (bg & 0x10000000) {
        const e = line._extendedAttrs[x];
        extras.push(`e${x}=${e?.underlineStyle}/${e?.underlineColor}/${e?.urlId}`);
      }
    }
    out.push(
      `${i} wrapped=${line.isWrapped} len=${line.length} ${Array.from(data).join(",")} ${extras.join(" ")} text=${line.translateToString(false)}`,
    );
  }
  return out;
}

function snapshot(term: any, markers: any[]): string[] {
  const core = term._core;
  const buffers = core._bufferService.buffers;
  return [
    `active=${core.buffer === buffers.alt ? "alt" : "normal"}`,
    ...snapshotBuffer(buffers.normal).map((l) => `N ${l}`),
    ...snapshotBuffer(buffers.alt).map((l) => `A ${l}`),
    ...markers.map((m, i) => `marker ${i} line=${m?.line} disposed=${m?.isDisposed}`),
  ];
}

function assertSame(stock: any, patched: any, stockMarkers: any[], patchedMarkers: any[], label: string): void {
  const a = snapshot(stock, stockMarkers);
  const b = snapshot(patched, patchedMarkers);
  if (a.length === b.length && a.every((l, i) => l === b[i])) return;
  const i = a.findIndex((l, j) => l !== b[j]);
  assert.fail(`${label}: state differs at entry ${i}\nstock:   ${a[i]?.slice(0, 400)}\npatched: ${b[i]?.slice(0, 400)}`);
}

// Feed the same chunks to both and compare after every chunk.
function run(opts: Opts, chunks: string[], label: string, markEvery = 0): void {
  const [stock, patched] = makePair(opts);
  const sm: any[] = [];
  const pm: any[] = [];
  chunks.forEach((chunk, i) => {
    write(stock, chunk);
    write(patched, chunk);
    if (markEvery && i % markEvery === 0) {
      sm.push(stock.registerMarker(0));
      pm.push(patched.registerMarker(0));
    }
    assertSame(stock, patched, sm, pm, `${label} after chunk ${i} ${JSON.stringify(chunk).slice(0, 80)}`);
  });
}

const E = "\x1b";
const small: Opts = { cols: 20, rows: 8, scrollback: 0 };
const withScrollback: Opts = { cols: 20, rows: 8, scrollback: 10 };
const fill = (rows: number, cols: number) =>
  Array.from({ length: rows }, (_, r) => `${E}[${r + 1};1H${String.fromCharCode(65 + r).repeat(cols)}`).join("");

for (const [buildName, StockBuild, PatchedBuild] of builds) {
describe(`xtermPerf patches (${buildName} build)`, () => {
  test("select build", () => {
    Stock = StockBuild;
    Patched = PatchedBuild;
  });

  test("every patch applies to the installed xterm.js", () => {
    const term = new Patched({ cols: 20, rows: 5, allowProposedApi: true });
    const result = applyXtermPerfPatches(term);
    assert.deepEqual(result.skipped, []);
    assert.deepEqual(result.applied.sort(), ["print", "replaceCells", "scrollUp"]);
    // Idempotent
    assert.deepEqual(applyXtermPerfPatches(term).skipped, []);
  });

  for (const opts of [small, withScrollback]) {
    const tag = `scrollback ${opts.scrollback}`;

    test(`scroll up inside a region (${tag})`, () => {
      for (const region of ["", `${E}[3;6r`, `${E}[1;5r`, `${E}[4;8r`, `${E}[5;5r`]) {
        for (const n of ["", "0", "1", "2", "3", "4", "7", "50"]) {
          run(opts, [fill(8, 20), region, `${E}[41m${E}[${n}S`, `${E}[0mx`], `region=${region} n=${n}`);
        }
      }
    });

    test(`markers move and dispose like stock (${tag})`, () => {
      const chunks = [fill(8, 20), `${E}[3;7r`];
      for (let r = 1; r <= 8; r++) chunks.push(`${E}[${r};1H`); // markers on every row
      chunks.push(`${E}[2S`, `${E}[S`, `${E}[9S`);
      run(opts, chunks, "markers", 1);
    });

    test(`erase in line / display / chars (${tag})`, () => {
      const wide = "あい漢字".repeat(3);
      const cases = [
        `${E}[1;5H${E}[K`, `${E}[1;5H${E}[1K`, `${E}[2;3H${E}[2K`, `${E}[3;2H${E}[J`, `${E}[3;2H${E}[1J`,
        `${E}[2J`, `${E}[4;4H${E}[12X`, `${E}[4;19H${E}[K`, `${E}[44m${E}[5;3H${E}[K`,
        `${E}[4:3m${E}[58:2::255:0:0m${E}[6;2H${E}[K`, // extended attrs -> original path
        `${E}[1"q${E}[2;2Hprotected${E}[0"q${E}[2;1H${E}[?K`, // DECSCA + DECSEL
      ];
      for (const c of cases) {
        run(opts, [fill(8, 20), c], `erase ${JSON.stringify(c)}`);
        // wide chars straddling the erase boundaries
        run(opts, [`${E}[1;1H${wide}${E}[2;1H${wide}`, `${E}[1;4H${E}[K`, `${E}[2;5H${E}[9X`, c], `wide ${JSON.stringify(c)}`);
      }
      // combining characters left behind in erased cells
      run(opts, [`${E}[1;1H${"é".repeat(18)}`, `${E}[1;3H${E}[K`, "z"], "combined");
    });

    test(`alternate screen (${tag})`, () => {
      run(opts, [fill(8, 20), `${E}[?1049h`, fill(8, 20), `${E}[2;7r${E}[3S${E}[3;3H${E}[K`, `${E}[?1049l`, `${E}[2S`], "alt");
    });
  }

  for (const unicode11 of [false, true]) {
    test(`printing ASCII runs (unicode11 ${unicode11})`, () => {
      const o: Opts = { cols: 20, rows: 6, scrollback: 0, unicode11 };
      const wide = "あい漢字あい漢字あい";
      const cases: [string, string[]][] = [
        ["plain run", ["hello world, plain"]],
        ["exactly fills the line", ["abcdefghijklmnopqrst"]],
        ["wraps after the run", ["abcdefghijklmnopqrstuvwxyz0123456789"]],
        ["pending wrap then more", ["abcdefghijklmnopqrst", "uvwxyz"]],
        ["wraparound off", [`${E}[?7l`, "abcdefghijklmnopqrstuvwxyz", "0123"]],
        ["over 2nd half of a wide char", [wide, `${E}[1;4H`, "abcdef"]],
        ["ends on 1st half of a wide char", [wide, `${E}[1;1H`, "abcde"]],
        ["combining char in next chunk", ["abcdef", "́", "ghij"]],
        ["emoji modifier after run", ["abcd", "\u{1F44D}\u{1F3FD}", "efgh"]],
        ["ZWJ before run", ["\u{1F468}‍", "abcdef"]],
        ["regional indicator then run", ["\u{1F1F8}", "abcdef"]],
        ["insert mode", ["0123456789", `${E}[1;3H${E}[4h`, "abcdefgh", `${E}[4l`, "ijklmn"]],
        ["DEC line drawing", [`${E}(0`, "lqqqqqqk xaaaa", `${E}(B`, "back to ascii"]],
        ["hyperlink", [`${E}]8;;https://example.com${E}\\`, "linked text here", `${E}]8;;${E}\\`, "plain after"]],
        ["underline style + colour", [`${E}[4:3m${E}[58:2::1:2:3m`, "curly underline", `${E}[0m`, "normal"]],
        ["colours", [`${E}[38;2;1;2;3m${E}[48;5;9m`, "coloured text", `${E}[0m`, "x"]],
        ["REP", ["abcd", `${E}[5b`, "efgh", `${E}[30b`]],
        ["protected", [`${E}[1"q`, "protected text", `${E}[0"q`, `${E}[1;1H${E}[?K`]],
        ["tabs and controls", ["ab\tcdefgh\rXYZW\x08\x08qrst\n\nlast line"]],
        ["soft hyphen", ["abc­defgh"]],
        ["short runs", ["abc", "x", "yz"]],
      ];
      for (const [name, chunks] of cases) {
        run(o, chunks, name, 2);
        run({ ...o, scrollback: 5 }, chunks.map((c) => `${E}[3;5r${E}[5;15H${c}`), `${name} in region`, 2);
      }
      run({ ...o, screenReaderMode: true }, ["screen reader mode", "abcdef"], "screen reader");
    });
  }

  test("seeded fuzz against stock", () => {
    let seed = 0x5eed;
    const rnd = (n: number) => {
      seed = (seed + 0x6d2b79f5) | 0;
      let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) % n;
    };
    const text = ["hello", "x", "あ", "漢字", "é", "😀", "─│", " ", "\t", "\r", "\n", "\x08"];
    const ops = [
      () => text[rnd(text.length)].repeat(1 + rnd(6)),
      () => `${E}[${1 + rnd(9)};${1 + rnd(22)}H`,
      () => `${E}[${rnd(10)};${rnd(10)}r`,
      () => `${E}[r`,
      () => `${E}[${rnd(12)}S`,
      () => `${E}[${rnd(12)}T`,
      () => `${E}[${rnd(3)}K`,
      () => `${E}[${rnd(3)}J`,
      () => `${E}[${rnd(25)}X`,
      () => `${E}[${rnd(4)}@`,
      () => `${E}[${rnd(4)}P`,
      () => `${E}[${rnd(3)}L`,
      () => `${E}[${rnd(3)}M`,
      () => `${E}M`,
      () => `${E}E`,
      () => `${E}D`,
      () => [`${E}[0m`, `${E}[41m`, `${E}[48;5;${rnd(256)}m`, `${E}[48;2;${rnd(256)};9;9m`, `${E}[1;4m`, `${E}[4:3m${E}[58:5:${rnd(256)}m`, `${E}[7m`][rnd(7)],
      () => (rnd(2) ? `${E}[1"q` : `${E}[0"q`),
      () => `${E}[?${rnd(3)}K`,
      () => `${E}[?${rnd(3)}J`,
      () => (rnd(4) ? "" : rnd(2) ? `${E}[?1049h` : `${E}[?1049l`),
      () => (rnd(2) ? `${E}[?7h` : `${E}[?7l`),
      () => "abcdefghijklmnopqrstuvwxyz0123456789".slice(rnd(30)),
      () => `${E}[${rnd(40)}b`,
      () => (rnd(2) ? `${E}[4h` : `${E}[4l`),
      () => (rnd(2) ? `${E}(0` : `${E}(B`),
      () => (rnd(2) ? `${E}]8;;https://x.test/${rnd(9)}${E}\\` : `${E}]8;;${E}\\`),
      () => ["́", "‍", "\u{1F3FD}", "\u{1F1F8}", "­", "\u{1F468}"][rnd(6)],
    ];
    for (let round = 0; round < 120; round++) {
      const opts = { cols: 8 + rnd(20), rows: 3 + rnd(10), scrollback: rnd(2) ? 0 : 5, unicode11: rnd(2) === 1 };
      const chunks: string[] = [];
      for (let i = 0; i < 120; i++) {
        let chunk = "";
        for (let k = 1 + rnd(4); k > 0; k--) chunk += ops[rnd(ops.length)]();
        chunks.push(chunk);
      }
      run(opts, chunks, `fuzz round ${round} ${JSON.stringify(opts)}`, 7);
    }
  });

  test("patches make a tmux-style flood faster", () => {
    // What tmux sends for a flooding bottom pane in a top/bottom split.
    const cols = 295;
    const rows = 76;
    let stream = `${E}[39;75r`;
    for (let i = 0; i < 3000; i++) {
      stream += `${E}[75;1H${E}[36S`;
      for (let j = 0; j < 36; j++) stream += `${E}[${40 + j};1H${"Ab3+/".repeat(15)}x${E}[K`;
    }
    const time = (Ctor: any, patch: boolean) => {
      let best = Number.POSITIVE_INFINITY;
      for (let r = 0; r < 3; r++) {
        const term = new Ctor({ cols, rows, scrollback: 0, allowProposedApi: true });
        if (patch) applyXtermPerfPatches(term);
        const t0 = performance.now();
        write(term, stream);
        best = Math.min(best, performance.now() - t0);
        term.dispose();
      }
      return best;
    };
    const stockMs = time(Stock, false);
    const patchedMs = time(Patched, true);
    const speedup = stockMs / patchedMs;
    console.log(`flood: stock ${stockMs.toFixed(0)} ms, patched ${patchedMs.toFixed(0)} ms, ${speedup.toFixed(1)}x`);
    assert.ok(speedup > 1.5, `expected the patches to be >1.5x faster, got ${speedup.toFixed(2)}x`);
  });
});
}
