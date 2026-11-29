// Lower keypress-to-screen latency.
//
// xterm.js draws new output on the next requestAnimationFrame, and Chromium
// then puts the frame through its compositor, so an echoed keystroke waits
// up to a frame (16.7 ms at 60 Hz) plus the compositor before it's visible.
// Measured keypress-to-screen: svanterm and Windows Terminal ~25 ms,
// Alacritty ~10 ms, over the same ssh/tmux.
//
// - enableLowLatencyCanvas(): ask for `desynchronized` WebGL2 contexts, which
//   Chromium presents without waiting for its compositor.
// - applyImmediateRendering(): when the terminal is visible and hasn't drawn
//   in the last 8 ms, draw right after the current task instead of on the
//   next animation frame. Floods still draw at most about once per frame,
//   and hidden windows keep using requestAnimationFrame (which pauses).

// biome-ignore lint/suspicious/noExplicitAny: xterm.js internals are untyped
type Any = any;

const MIN_INTERVAL_MS = 8;

let canvasPatched = false;

export function enableLowLatencyCanvas(): void {
  if (canvasPatched) return;
  canvasPatched = true;
  const original = HTMLCanvasElement.prototype.getContext;
  (HTMLCanvasElement.prototype as Any).getContext = function (
    this: HTMLCanvasElement,
    type: string,
    attributes?: Any,
  ) {
    const attrs = type === "webgl2" ? { ...attributes, desynchronized: true } : attributes;
    return (original as Any).call(this, type, attrs);
  };
}

// Returns false (and changes nothing) if xterm.js's internals don't look as
// expected, so the terminal falls back to normal frame-based rendering.
export function applyImmediateRendering(terminal: unknown): boolean {
  const debouncer: Any = (terminal as Any)?._core?._renderService?._renderDebouncer;
  const browserService: Any = debouncer?._coreBrowserService;
  const win: Any = browserService?.window;
  if (
    !debouncer ||
    typeof debouncer.refresh !== "function" ||
    typeof win?.requestAnimationFrame !== "function"
  ) {
    return false;
  }

  const channel = new MessageChannel();
  const pending = new Map<number, FrameRequestCallback>();
  let nextId = -1; // negative ids never collide with real animation frame ids
  let lastRun = 0;
  channel.port1.onmessage = (event: MessageEvent<number>) => {
    const callback = pending.get(event.data);
    if (!callback) return; // cancelled
    pending.delete(event.data);
    lastRun = performance.now();
    callback(lastRun);
  };

  const scheduler = {
    requestAnimationFrame(callback: FrameRequestCallback): number {
      const window = browserService.window;
      const now = performance.now();
      if (window.document.visibilityState !== "visible" || now - lastRun < MIN_INTERVAL_MS) {
        return window.requestAnimationFrame((t: number) => {
          lastRun = performance.now();
          callback(t);
        });
      }
      const id = nextId--;
      pending.set(id, callback);
      channel.port2.postMessage(id);
      return id;
    },
    cancelAnimationFrame(id: number): void {
      if (id < 0) {
        pending.delete(id);
      } else {
        browserService.window.cancelAnimationFrame(id);
      }
    },
  };

  // RenderDebouncer only uses `_coreBrowserService.window` for these two calls.
  debouncer._coreBrowserService = { window: scheduler };
  return true;
}
