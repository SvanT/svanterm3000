import "@xterm/xterm/css/xterm.css";
import {
  BrowserClipboardProvider,
  ClipboardAddon,
  type IBase64,
} from "@xterm/addon-clipboard";
import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import { Unicode11Addon } from '@xterm/addon-unicode11';
import { WebLinksAddon } from "@xterm/addon-web-links";
import { WebglAddon } from "@xterm/addon-webgl";
import { applyImmediateRendering, enableLowLatencyCanvas } from "./xtermLatency";
import { applyXtermPerfPatches } from "./xtermPerf";

const BRACKET_START = "\x1b[200~"; // ESC [ 200 ~
const BRACKET_END = "\x1b[201~"; // ESC [ 201 ~

// The addon's bundled Base64 helper uses btoa/atob, which operate on Latin-1
// "binary strings" — they do NOT round-trip UTF-8. So when an OSC 52 sequence
// carries the base64 of a multi-byte glyph (e.g. Claude Code's "⏺"/"…"/box
// chars), atob hands back each raw UTF-8 byte as its own char code, and that
// mojibake (e.g. "…" -> "â\x80¦") is what lands on the OS clipboard. Decode the
// base64 to bytes and run them through TextDecoder so the clipboard gets the
// real characters; encode symmetrically for clipboard reads (OSC 52 "?").
class Utf8Base64 implements IBase64 {
  public encodeText(data: string): string {
    const bytes = new TextEncoder().encode(data);
    let binary = "";
    for (const byte of bytes) {
      binary += String.fromCharCode(byte);
    }
    return btoa(binary);
  }

  public decodeText(data: string): string {
    const binary = atob(data);
    const bytes = Uint8Array.from(binary, (char) => char.charCodeAt(0));
    return new TextDecoder("utf-8").decode(bytes);
  }
}

class MyCustomClipboardProvider extends BrowserClipboardProvider {
  public override writeText(
    _selection: string,
    data: string,
  ): Promise<void> {
    window.api.clipboardWrite(data);
    return Promise.resolve();
  }
}

// Initialize xterm.js
const terminal = new Terminal({
  allowProposedApi: true,
  fontFamily: '"CaskaydiaMono NFM", "Cascadia Mono", Consolas, monospace',
  fontWeight: 400,
  fontWeightBold: 700,
  scrollback: 0,
  // Route OSC 8 hyperlinks through the same default-browser path as the
  // WebLinksAddon uses for auto-detected URLs (instead of xterm.js's built-in
  // handler, which opens them in an Electron window).
  linkHandler: {
    activate(_event, uri) {
      window.api.openLink(uri);
    },
  },
});

// Faster scrolling, erasing and printing for tmux floods (see xtermPerf.ts).
// The build refuses to package if any of these don't apply.
const perf = applyXtermPerfPatches(terminal);
if (perf.skipped.length > 0) {
  console.error("xterm.js perf patches skipped:", perf.skipped);
}

terminal.attachCustomKeyEventHandler((e) => {
  if (e.ctrlKey && e.code === "KeyV" && e.type === "keydown") {
    if (e.shiftKey) {
      e.preventDefault();
      window.api.sendInput("\x16");
    } else {
      return false;
    }
  } else if (e.ctrlKey && e.code === "KeyC" && e.type === "keydown") {
    const selection = terminal.getSelection();
    if (selection) {
      navigator.clipboard.writeText(selection);
      terminal.clearSelection();
      return false;
    }
  } else if (
    e.ctrlKey &&
    e.shiftKey &&
    e.code === "KeyN" &&
    e.type === "keydown"
  ) {
    window.api.newTerminal();
    return false;
  } else if (
    e.code === "Enter" &&
    e.type === "keydown" &&
    (e.ctrlKey || e.shiftKey)
  ) {
    // Send Ctrl-Enter/Shift-Enter as CSI u (kitty keyboard protocol)
    // so they survive through SSH + tmux to the inner application.
    // Requires tmux bindings: bind-key -n C-Enter/S-Enter send-keys -l
    e.preventDefault();
    const modifier = e.ctrlKey ? 5 : 2;
    window.api.sendInput(`\x1b[13;${modifier}u`);
    return false;
  }

  return true;
});

const fitAddon = new FitAddon();
terminal.loadAddon(fitAddon);

// Must run before terminal.open(), which is when the WebGL addon creates its
// context (see xtermLatency.ts).
enableLowLatencyCanvas();

const webglAddon = new WebglAddon();
webglAddon.onContextLoss(() => {
  webglAddon.dispose();
});
terminal.loadAddon(webglAddon);

const clipboardAddon = new ClipboardAddon(
  new Utf8Base64(),
  new MyCustomClipboardProvider(),
);
terminal.loadAddon(clipboardAddon);

const weblinksAddon = new WebLinksAddon((_event, uri) => {
  window.api.openLink(uri);
});
terminal.loadAddon(weblinksAddon);

const unicode11Addon = new Unicode11Addon();
terminal.loadAddon(unicode11Addon);
terminal.unicode.activeVersion = '11';

const container = document.getElementById("xterm");
if (!container) {
  throw new Error("index.html has no #xterm element");
}
terminal.open(container);
if (!applyImmediateRendering(terminal)) {
  console.error("xterm.js immediate rendering not applied; using frame-based rendering");
}
terminal.focus();

// Add drag and drop support for file paths
container.addEventListener("dragover", (event) => {
  event.preventDefault();
  event.stopPropagation();
});

container.addEventListener("dragenter", (event) => {
  event.preventDefault();
  event.stopPropagation();
});

container.addEventListener("drop", async (event) => {
  event.preventDefault();
  event.stopPropagation();

  // Since it seems like we cannot get the full paths directly (only file names)
  // we handle it as an upload and paste the full path of the uploaded temporary files
  const files = Array.from(event.dataTransfer?.files || []);
  if (files.length > 0) {
    try {
      // Upload each file and collect the temporary paths
      const uploadPromises = files.map(async (file) => {
        const arrayBuffer = await file.arrayBuffer();
        const tempPath = await window.api.uploadFile(file.name, arrayBuffer);
        // Quote the path if it contains spaces
        return tempPath.includes(" ") ? `"${tempPath}"` : tempPath;
      });

      const filePaths = await Promise.all(uploadPromises);
      window.api.sendInput(
        `${BRACKET_START}${filePaths.join(" ")} ${BRACKET_END}`,
      );
    } catch (error) {
      console.error("Error handling dropped files:", error);
    }
  }
});

// Add paste support for images
// Use document-level paste handler to intercept before terminal
document.addEventListener(
  "paste",
  async (event) => {
    // Only handle if terminal is focused
    if (!document.activeElement?.closest("#xterm")) return;

    const items = Array.from(event.clipboardData?.items || []);
    const fileItems = items.filter((item) => item.kind === "file");

    if (fileItems.length > 0) {
      // Prevent default paste behavior only when there are files
      event.preventDefault();
      event.stopPropagation();

      try {
        const uploadPromises = fileItems.map(async (item, index) => {
          const blob = item.getAsFile();
          if (!blob) return null;

          // Images from screenshots have no name; synthesize one.
          // Real files (e.g. copied in Explorer) keep their original name.
          let fileName = blob.name;
          if (!fileName) {
            const extension = blob.type.split("/")[1] || "bin";
            fileName = `pasted-${Date.now()}-${index}.${extension}`;
          }

          const arrayBuffer = await blob.arrayBuffer();
          const tempPath = await window.api.uploadFile(fileName, arrayBuffer);
          // Quote the path if it contains spaces
          return tempPath.includes(" ") ? `"${tempPath}"` : tempPath;
        });

        const filePaths = (await Promise.all(uploadPromises)).filter(Boolean);
        if (filePaths.length > 0) {
          window.api.sendInput(
            `${BRACKET_START}${filePaths.join(" ")} ${BRACKET_END}`,
          );
        }
      } catch (error) {
        console.error("Error handling pasted files:", error);
      }
    }
    // If no files, let the default paste behavior happen
  },
  true,
); // Use capture phase to intercept before terminal

const resizeObserver = new ResizeObserver(() => {
  fitAddon.fit();
});
resizeObserver.observe(container);

terminal.onResize(({ cols, rows }) => {
  window.api.resizeTerminal(cols, rows);
});

// ssh is already connecting (main.ts starts it with the window). Fit now so
// our real size reaches it before the output buffered so far, then ask for
// that output. Always send the size: fit() only fires onResize if it changed.
fitAddon.fit();
window.api.resizeTerminal(terminal.cols, terminal.rows);
window.api.startTerminal();

// Listen to terminal output. Ack parsed output so the main process can pause
// the SSH channel when we fall behind (flow control, see main.ts). Acking every 16K
// units keeps IPC cheap; the remainder stays well under the low watermark.
const ACK_STEP = 16 * 1024;
let outputProcessed = 0;
let outputAcked = 0;
window.api.onTerminalOutput((data) => {
  terminal.write(data, () => {
    outputProcessed += data.length;
    if (outputProcessed - outputAcked >= ACK_STEP) {
      outputAcked = outputProcessed;
      window.api.ackOutput(outputProcessed);
    }
  });
});

// Send terminal input to main process
terminal.onData((input) => {
  window.api.sendInput(input);
});
