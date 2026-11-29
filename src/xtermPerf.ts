// Local performance overrides for xterm.js internals.
//
// When a tmux pane in a top/bottom split floods output, tmux scrolls that
// pane with a scroll region plus "CSI n S" (scroll up n lines, ~36 at a time
// when it falls behind) and clears each line's tail with "ESC [ K". Stock
// xterm.js (checked up to 6.1.0-beta.340 and master) handles both one line /
// one cell at a time:
//   - scrollUp: per line, two O(rows) splices plus a freshly allocated blank
//     line filled cell by cell (~half the CPU when replaying such a flood).
//   - replaceCells: a setCell() method call per cleared cell.
// Replaying 20 MB of recorded tmux output, these overrides took the
// top/bottom case from ~15 to ~58 MB/s with an identical final screen.
//
// These reach into private internals, so every patch checks the shape it
// depends on and is skipped (reported in `skipped`) if it doesn't match. The
// build runs test/xtermPerf.test.mts, which fails if any patch is skipped or
// if a patched terminal ends up in a different state than a stock one.

const IS_COMBINED_MASK = 0x200000; // Content.IS_COMBINED_MASK
const HAS_EXTENDED = 0x10000000; // BgFlags.HAS_EXTENDED
const PATCHED = Symbol.for("svanterm3000.xtermPerf");

export interface XtermPerfResult {
  applied: string[];
  skipped: string[];
}

// biome-ignore lint/suspicious/noExplicitAny: xterm.js internals are untyped
type Any = any;

const isFn = (v: unknown): boolean => typeof v === "function";

export function applyXtermPerfPatches(terminal: unknown): XtermPerfResult {
  const result: XtermPerfResult = { applied: [], skipped: [] };
  const core: Any = (terminal as Any)?._core;
  const inputHandler: Any = core?._inputHandler;
  const buffer: Any = core?.buffer;
  const firstLine: Any = buffer?.lines?.get?.(0);

  patch(result, "scrollUp", Object.getPrototypeOf(inputHandler ?? {}), () => {
    const lines = buffer?.lines;
    return (
      isFn(inputHandler?.scrollUp) &&
      isFn(inputHandler?._eraseAttrData) &&
      isFn(inputHandler?._dirtyRowTracker?.markRangeDirty) &&
      isFn(buffer?.getBlankLine) &&
      isFn(lines?.get) &&
      isFn(lines?.set) &&
      isFn(lines?.shiftElements) &&
      isFn(lines?.onDeleteEmitter?.fire) &&
      isFn(lines?.onInsertEmitter?.fire) &&
      isFn(firstLine?.copyFrom)
    );
  }, patchScrollUp);

  patch(result, "print", Object.getPrototypeOf(inputHandler ?? {}), () => (
    isFn(inputHandler?.print) &&
    // `charset` is only assigned once a charset is designated; a rename would
    // break DEC line drawing, which the tests cover.
    isFn(inputHandler?._charsetService?.setgCharset) &&
    typeof inputHandler?._optionsService?.rawOptions === "object" &&
    typeof inputHandler?._coreService?.modes?.insertMode === "boolean" &&
    typeof inputHandler?._curAttrData?.bg === "number" &&
    isFn(inputHandler?._unicodeService?.charProperties) &&
    typeof inputHandler?._parser?.precedingJoinState === "number" &&
    typeof core?._bufferService?.cols === "number" &&
    isFn(firstLine?.getWidth) &&
    isFn(firstLine?.hasContent) &&
    isFn(firstLine?.setCellFromCodepoint) &&
    firstLine?._data instanceof Uint32Array
  ), patchPrint);

  patch(result, "replaceCells", Object.getPrototypeOf(firstLine ?? {}), () => (
    isFn(firstLine?.replaceCells) &&
    isFn(firstLine?.setCell) &&
    isFn(firstLine?.getWidth) &&
    isFn(firstLine?.setCellFromCodepoint) &&
    firstLine?._data instanceof Uint32Array &&
    firstLine._data.length === firstLine.length * 3
  ), patchReplaceCells);

  return result;
}

function patch(
  result: XtermPerfResult,
  name: string,
  proto: Any,
  shapeOk: () => boolean,
  install: (proto: Any) => void,
): void {
  if (proto?.[PATCHED]?.has(name)) {
    result.applied.push(name);
    return;
  }
  if (!shapeOk()) {
    result.skipped.push(name);
    return;
  }
  install(proto);
  if (!Object.hasOwn(proto, PATCHED)) {
    Object.defineProperty(proto, PATCHED, { value: new Set<string>() });
  }
  proto[PATCHED].add(name);
  result.applied.push(name);
}

// CSI Ps S: shift the scroll region once by n lines and reuse the n lines that
// scroll off as the new blank lines, instead of n x (2 splices + a new line).
// Fires one delete and one insert event of n lines, which moves and disposes
// markers (e.g. OSC 8 link ranges) exactly like n single-line splices do.
function patchScrollUp(proto: Any): void {
  proto.scrollUp = function (this: Any, params: Any): boolean {
    const buffer = this._activeBuffer;
    const lines = buffer.lines;
    const top = buffer.ybase + buffer.scrollTop;
    const bottom = buffer.ybase + buffer.scrollBottom;
    const height = bottom - top + 1;
    const count = Math.min(params.params[0] || 1, height);
    const blank = buffer.getBlankLine(this._eraseAttrData());
    const scrolledOff = [];
    for (let i = 0; i < count; i++) {
      scrolledOff.push(lines.get(top + i));
    }
    if (height > count) {
      lines.shiftElements(top + count, height - count, -count);
    }
    lines.onDeleteEmitter.fire({ index: top, amount: count });
    const firstNew = bottom - count + 1;
    for (let i = 0; i < count; i++) {
      const line = scrolledOff[i];
      line.copyFrom(blank, true);
      lines.set(firstNew + i, line);
    }
    lines.onInsertEmitter.fire({ index: firstNew, amount: count });
    this._dirtyRowTracker.markRangeDirty(buffer.scrollTop, buffer.scrollBottom);
    return true;
  };
}

// UnicodeService's packed char properties: width in bits 1-2, "joins with the
// preceding char" in bit 0 (UnicodeService.extractWidth/extractShouldJoin).
const WIDTH_SHIFT = 22; // Content.WIDTH_SHIFT
const MIN_RUN = 4;

// Printing: write runs of printable ASCII that fit on the current line
// straight into the cell array. Each char still goes through the active
// unicode provider (unicode11 in the app), and the run is only taken if every
// char is width 1 and doesn't join, so provider quirks fall back too. Charset
// mapping, insert mode, screen reader mode, hyperlinks and extended attrs
// (underline styles/colours) use the original code, as does everything after
// the run (wrapping, wide chars, combining chars).
function patchPrint(proto: Any): void {
  const original = proto.print;
  proto.print = function (this: Any, data: Uint32Array, start: number, end: number): void {
    const buffer = this._activeBuffer;
    const x = buffer.x;
    const room = this._bufferService.cols - x;
    let run = Math.min(end - start, room);
    if (
      run < MIN_RUN ||
      this._charsetService.charset ||
      this._coreService.modes.insertMode ||
      this._optionsService.rawOptions.screenReaderMode ||
      this._curAttrData.bg & HAS_EXTENDED ||
      this._curAttrData.extended?.urlId
    ) {
      original.call(this, data, start, end);
      return;
    }
    const row = buffer.lines.get(buffer.ybase + buffer.y);
    if (!row) {
      original.call(this, data, start, end);
      return;
    }
    const unicode = this._unicodeService;
    let joinState = this._parser.precedingJoinState;
    let n = 0;
    for (; n < run; n++) {
      const code = data[start + n];
      if (code < 0x20 || code > 0x7e) break;
      const props = unicode.charProperties(code, joinState);
      // width 1 (bits 1-2 == 1) and not joining (bit 0 == 0)
      if ((props & 7) !== 2) break;
      joinState = props;
    }
    if (n < MIN_RUN) {
      original.call(this, data, start, end);
      return;
    }
    run = n;

    this._dirtyRowTracker.markDirty(buffer.y);
    const attr = this._curAttrData;
    // Same wide-char fix-up as the original: don't leave half a wide char.
    if (x && row.getWidth(x - 1) === 2) {
      row.setCellFromCodepoint(x - 1, 0, 1, attr);
    }
    // First cell via the real method (invalidates the line's string cache).
    row.setCellFromCodepoint(x, data[start], 1, attr);
    const cells: Uint32Array = row._data;
    const fg = attr.fg;
    const bg = attr.bg;
    for (let i = 1, j = (x + 1) * 3; i < run; i++, j += 3) {
      cells[j] = data[start + i] | (1 << WIDTH_SHIFT);
      cells[j + 1] = fg;
      cells[j + 2] = bg;
    }
    buffer.x = x + run;
    this._parser.precedingJoinState = joinState;

    if (start + run < end) {
      original.call(this, data, start + run, end);
      return;
    }
    // Same end fix-up as the original: we may have overwritten the first half
    // of a wide char.
    const nx = buffer.x;
    if (nx < this._bufferService.cols && row.getWidth(nx) === 0 && !row.hasContent(nx)) {
      row.setCellFromCodepoint(nx, 0, 1, attr);
    }
    this._dirtyRowTracker.markDirty(buffer.y);
  };
}

// A run of identical (content, fg, bg) cells to copy from with
// Uint32Array.set, which is much faster than writing cell by cell.
let fillTemplate = new Uint32Array(0);
let fillKey = "";
function fillCells(data: Uint32Array, from: number, to: number, content: number, fg: number, bg: number): void {
  const len = (to - from) * 3;
  if (len <= 0) return;
  const key = `${content},${fg},${bg}`;
  if (key !== fillKey || fillTemplate.length < len) {
    fillTemplate = new Uint32Array(Math.max(len, fillTemplate.length, 3 * 512));
    for (let i = 0; i < fillTemplate.length; i += 3) {
      fillTemplate[i] = content;
      fillTemplate[i + 1] = fg;
      fillTemplate[i + 2] = bg;
    }
    fillKey = key;
  }
  data.set(fillTemplate.subarray(0, len), from * 3);
}

// Erasing (EL, ED, ECH, ...): write plain fill cells straight into the typed
// array. Protected-cell erases, combined/extended fill cells and short ranges
// keep the original code path.
function patchReplaceCells(proto: Any): void {
  const original = proto.replaceCells;
  proto.replaceCells = function (
    this: Any,
    start: number,
    end: number,
    fill: Any,
    respectProtect = false,
  ): void {
    const stop = Math.min(end, this.length);
    if (
      respectProtect ||
      stop - start < 8 ||
      fill.content & IS_COMBINED_MASK ||
      fill.bg & HAS_EXTENDED
    ) {
      original.call(this, start, end, fill, respectProtect);
      return;
    }
    // Same wide-char fix-ups as the original, in the same order.
    if (start && this.getWidth(start - 1) === 2) {
      this.setCellFromCodepoint(start - 1, 0, 1, fill);
    }
    if (end < this.length && this.getWidth(end - 1) === 2) {
      this.setCellFromCodepoint(end, 0, 1, fill);
    }
    // setCell invalidates the line's string cache whatever this version calls it.
    this.setCell(start, fill);
    fillCells(this._data, start + 1, stop, fill.content, fill.fg, fill.bg);
  };
}
