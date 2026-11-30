import { promises as fs } from "node:fs";
import path from "node:path";
import { BrowserWindow, app, clipboard, ipcMain } from "electron";
import started from "electron-squirrel-startup";
import open from "open";
import type { ClientChannel } from "ssh2";
import { SshConnection, parseSshTarget } from "./ssh";

const configPath = path.join(__dirname, "..", "..", "config.json");
// Start reading config immediately, in parallel with Electron init
const configPromise = fs.readFile(configPath, "utf-8").then(JSON.parse);
let config: {
  sshHost: string;
  forwardPorts?: number[];
  reverseForwardPorts?: number[];
};

// ssh starts as soon as a window is created, before the renderer has measured
// the terminal, so start it at the last size we saw. Windows are always
// maximized on the same screen, so this normally matches and tmux doesn't
// redraw at a wrong size first.
const sizePath = path.join(app.getPath("userData"), "terminal-size.json");
const savedSizePromise: Promise<{ cols: number; rows: number } | null> = fs
  .readFile(sizePath, "utf-8")
  .then(JSON.parse)
  .catch(() => null);
let lastSize = { cols: 80, rows: 24 };
let saveSizeTimer: NodeJS.Timeout | undefined;
const saveSize = (cols: number, rows: number): void => {
  lastSize = { cols, rows };
  clearTimeout(saveSizeTimer);
  saveSizeTimer = setTimeout(() => {
    fs.writeFile(sizePath, JSON.stringify(lastSize)).catch(() => {});
  }, 500);
};

// Keep timers running at full speed in hidden windows (minimized, or merely
// covered by another window: every window is maximized, so all but the top one
// count as hidden). xterm.js parses output behind setTimeout, and Chromium
// throttles those to ~1/s when hidden and ~1/min after 5 minutes. When ssh
// reconnects in a background window, tmux attaches and sends its terminal
// queries (DA1, DA2, XTVERSION, DECRQM 2026); if xterm.js answers them more than
// 5s later, tmux (TTY_QUERY_TIMEOUT, hard-coded) has stopped waiting and parses
// the replies as keystrokes, so "1;2c0;276;0c>|xterm.js(...)2026;2$y" lands
// in the shared session's active pane. escape-time cannot fix this. Painting
// (requestAnimationFrame) stays paused in hidden windows; only timers change.
app.commandLine.appendSwitch("disable-background-timer-throttling");

// Run Chromium's network service inside the main process instead of as its
// own utility process. The app only loads local files, so it's idle anyway:
// one process fewer and ~40 MB less working set per launch, no startup cost.
app.commandLine.appendSwitch("enable-features", "NetworkServiceInProcess2");

// Handle creating/removing shortcuts on Windows when installing/uninstalling.
if (started) {
  app.quit();
}

const createWindow = (): BrowserWindow => {
  // Create the browser window.
  const mainWindow = new BrowserWindow({
    show: false,
    backgroundColor: '#000000',
    backgroundMaterial: 'none',
    icon: path.join(__dirname, "../assets/icon-256.png"),
    webPreferences: {
      preload: path.join(__dirname, "preload.cjs"),
    },
  });

  mainWindow.removeMenu();
  mainWindow.maximize();

  // and load the index.html of the app.
  if (MAIN_WINDOW_VITE_DEV_SERVER_URL) {
    mainWindow.loadURL(MAIN_WINDOW_VITE_DEV_SERVER_URL);
  } else {
    mainWindow.loadFile(
      path.join(__dirname, `../renderer/${MAIN_WINDOW_VITE_NAME}/index.html`),
    );
  }

  mainWindow.show();
  //mainWindow.webContents.openDevTools();

  // Connect while the renderer is still loading (~0.5s) instead of after.
  startTerminalSession(mainWindow);
  return mainWindow;
};

// This method will be called when Electron has finished
// initialization and is ready to create browser windows.
// Some APIs can only be used after this event occurs.
app.on("ready", async () => {
  const [loadedConfig, savedSize] = await Promise.all([configPromise, savedSizePromise]);
  config = loadedConfig;
  if (savedSize && savedSize.cols > 0 && savedSize.rows > 0) {
    lastSize = { cols: savedSize.cols, rows: savedSize.rows };
  }
  createWindow();
});

app.on("window-all-closed", () => {
  app.quit();
});

// A window's live connection to the server: a shell channel on the SSH
// connection all windows share (src/ssh.ts).
interface Transport {
  write(data: string): void;
  resize(cols: number, rows: number): void;
  pause(): void;
  resume(): void;
  close(): void;
}
type TransportEvents = {
  onData(data: string): void;
  // The connection is gone; `reason` goes into the reconnect message.
  onEnd(reason: string): void;
};

let sharedSsh: SshConnection | undefined;
app.on("will-quit", () => sharedSsh?.end());

const getSharedSsh = (): SshConnection => {
  sharedSsh ??= new SshConnection(parseSshTarget(config.sshHost), {
    forwardPorts: config.forwardPorts ?? [],
    reverseForwardPorts: config.reverseForwardPorts ?? [],
  });
  return sharedSsh;
};

function startShell(cols: number, rows: number, events: TransportEvents): Transport {
  const ssh = getSharedSsh();
  let channel: ClientChannel | null = null;
  let closed = false;
  let ended = false;
  let paused = false;
  let size = { cols, rows };
  // Input that arrives before the shell is open (keys typed while
  // connecting, xterm.js answering the server) is sent once it is.
  let queued: string[] = [];

  const end = (reason: string): void => {
    if (ended || closed) return;
    ended = true;
    events.onEnd(reason);
  };

  ssh.connect().then(
    (client) => {
      if (closed) return;
      // The connection can drop before the shell opens.
      const lostBeforeOpen = (): void => end(`connection lost: ${ssh.failure}`);
      client.once("close", lostBeforeOpen);
      const requested = size;
      client.shell({ term: "xterm-256color", cols: requested.cols, rows: requested.rows }, (error, stream) => {
        client.removeListener("close", lostBeforeOpen);
        if (error) {
          end(`ssh: ${error.message}`);
          return;
        }
        if (closed) {
          stream.close();
          return;
        }
        channel = stream;
        let exitCode: number | null | undefined;
        stream.on("exit", (code: number | null) => {
          exitCode = code;
        });
        stream.setEncoding("utf8");
        stream.on("data", (data: string) => events.onData(data));
        stream.stderr.setEncoding("utf8");
        stream.stderr.on("data", (data: string) => events.onData(data));
        stream.on("error", (streamError: Error) => console.error("ssh channel error:", streamError.message));
        stream.on("close", () => {
          channel = null;
          // Let the connection's own close land first, so a dropped
          // connection reports why.
          setImmediate(() => {
            if (exitCode !== undefined) {
              end(`shell exited with code ${exitCode ?? "?"}`);
            } else {
              end(ssh.isCurrent(client) ? "shell closed" : `connection lost: ${ssh.failure}`);
            }
          });
        });
        if (size !== requested) stream.setWindow(size.rows, size.cols, 0, 0);
        if (paused) stream.pause();
        for (const data of queued) stream.write(data);
        queued = [];
      });
    },
    (error: Error) => end(`ssh: ${error.message}`),
  );

  return {
    write: (data) => {
      if (channel) channel.write(data);
      else if (!closed && !ended) queued.push(data);
    },
    resize: (newCols, newRows) => {
      size = { cols: newCols, rows: newRows };
      channel?.setWindow(newRows, newCols, 0, 0);
    },
    pause: () => {
      paused = true;
      channel?.pause();
    },
    resume: () => {
      paused = false;
      channel?.resume();
    },
    close: () => {
      closed = true;
      channel?.close();
    },
  };
}

function startTerminalSession(window: BrowserWindow): void {
  const contents = window.webContents;

  let transport: Transport | null = null;
  let isWindowClosing = false;
  let currentCols = lastSize.cols;
  let currentRows = lastSize.rows;

  // Output that arrives before the renderer has loaded xterm.js is held here
  // and sent in one go when it signals "start-terminal".
  let rendererReady = false;
  let pending: string[] = [];

  // Flow control. The renderer acks how much output xterm.js has parsed, and
  // we stop reading the shell channel while too much is unparsed (the server
  // then stops sending: SSH flow control). Without this, a pane spamming
  // output in a top/bottom tmux split (tmux forwards every scrolled
  // line, xterm.js parses that at ~14 MB/s) queued up to ~720 MB in the
  // renderer and typed keys took ~3.4s to appear. With it: ~110ms, ~0.3 MB.
  // Backpressure reaches tmux, which then skips frames. Counts are UTF-16
  // units of the strings sent, cumulative for the window's lifetime (so they
  // need no reset on reconnect).
  const FLOW_HIGH_WATERMARK = 256 * 1024;
  const FLOW_LOW_WATERMARK = 64 * 1024;
  let outputSent = 0;
  let outputAcked = 0;
  let outputPaused = false;

  const sendOutput = (data: string): void => {
    outputSent += data.length;
    if (rendererReady) {
      contents.send("terminal-output", data);
    } else {
      pending.push(data);
    }
  };

  // The renderer has xterm.js ready (and has sent its real size). A second
  // one means the page reloaded (dev mode): the new page starts counting acks
  // from zero, so reset flow control instead of starting another ssh.
  const startHandler = (e: Electron.IpcMainEvent): void => {
    if (e.sender !== contents) return;
    const held = pending.join("");
    pending = [];
    rendererReady = true;
    outputSent = 0;
    outputAcked = 0;
    if (held) {
      sendOutput(held);
    }
    if (outputPaused && outputSent - outputAcked < FLOW_LOW_WATERMARK) {
      outputPaused = false;
      transport?.resume();
    }
  };
  ipcMain.on("start-terminal", startHandler);

  const connect = (): void => {
    if (isWindowClosing || window.isDestroyed()) return;
    outputPaused = false;
    const current: Transport = startShell(currentCols, currentRows, {
      // Listen to terminal output and send to renderer
      onData: (data) => {
        if (transport !== current || window.isDestroyed()) return;
        sendOutput(data);
        if (!outputPaused && outputSent - outputAcked > FLOW_HIGH_WATERMARK) {
          outputPaused = true;
          current.pause();
        }
      },
      onEnd: (reason) => {
        if (transport !== current) return;
        transport = null;
        if (!isWindowClosing && !window.isDestroyed()) {
          sendOutput(`\r\n\x1b[33m[${reason}, reconnecting in 1s...]\x1b[0m\r\n`);
          setTimeout(connect, 1000);
        }
      },
    });
    transport = current;
  };

  connect();

  // Listen to input from renderer
  const inputHandler = (e: Electron.IpcMainEvent, input: string): void => {
    if (e.sender === contents) {
      transport?.write(input);
    }
  };
  ipcMain.on("terminal-input", inputHandler);

  // xterm.js has parsed `processed` units of output in total
  const ackHandler = (e: Electron.IpcMainEvent, processed: number): void => {
    if (e.sender !== contents) return;
    outputAcked = processed;
    if (outputPaused && outputSent - outputAcked < FLOW_LOW_WATERMARK) {
      outputPaused = false;
      transport?.resume();
    }
  };
  ipcMain.on("terminal-output-ack", ackHandler);

  // Resize terminal
  const resizeHandler = (
    e: Electron.IpcMainEvent,
    cols: number,
    rows: number,
  ): void => {
    if (e.sender === contents) {
      currentCols = cols;
      currentRows = rows;
      saveSize(cols, rows);
      transport?.resize(cols, rows);
    }
  };
  ipcMain.on("resize-terminal", resizeHandler);

  // Clean up handlers when window is closed
  window.on("closed", () => {
    isWindowClosing = true;
    ipcMain.removeListener("terminal-input", inputHandler);
    ipcMain.removeListener("resize-terminal", resizeHandler);
    ipcMain.removeListener("terminal-output-ack", ackHandler);
    ipcMain.removeListener("start-terminal", startHandler);
    transport?.close();
  });
}

// Handle new window creation
ipcMain.on("new-terminal", () => {
  createWindow();
});

ipcMain.on("clipboard-write", (_event, text) => {
  clipboard.writeText(text);
});

ipcMain.on("open-link", (_event, uri) => {
  open(uri);
});

// Handle file uploads (pasted or dropped files): copy to the server and
// return the remote path, /tmp/upload-XXXXXX/<name>.
ipcMain.handle(
  "upload-file",
  async (_event, fileName: string, fileData: ArrayBuffer) => {
    try {
      let safeFileName = fileName.replace(/[^a-zA-Z0-9._-]/g, "_");
      if (/^\.*$/.test(safeFileName)) safeFileName = "file"; // "", ".", ".."
      const buffer = Buffer.from(fileData);

      return await getSharedSsh().uploadToTmp(safeFileName, buffer);
    } catch (error) {
      console.error("Error uploading file:", error);
      throw error;
    }
  },
);
