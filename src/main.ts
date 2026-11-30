import { exec } from "node:child_process";
import { existsSync, promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { BrowserWindow, app, clipboard, ipcMain } from "electron";
import started from "electron-squirrel-startup";
import open from "open";
import type { ClientChannel } from "ssh2";
import { SshConnection, parseSshTarget } from "./ssh";

const execAsync = promisify(exec);

// Always use Windows' own OpenSSH, not whatever `ssh.exe` comes first on the
// PATH. Started from Git Bash, the PATH puts Git's MSYS ssh.exe first, which
// made every keystroke echo ~10 ms slower (15.6 vs 4.8 ms through ConPTY)
// and capped output floods at ~0.5 MB/s. Falls back to the PATH if Windows'
// OpenSSH isn't installed.
const openSshDir = path.join(process.env.SystemRoot ?? "C:\\Windows", "System32", "OpenSSH");
const windowsOpenSsh = (exe: string): string => {
  const full = path.join(openSshDir, exe);
  return existsSync(full) ? full : exe;
};
const sshExe = windowsOpenSsh("ssh.exe");
const scpExe = windowsOpenSsh("scp.exe");

// Handle uncaught exceptions from node-pty resize race conditions
process.on("uncaughtException", (error) => {
  if (error.message?.includes("Cannot resize a pty that has already exited")) {
    // Ignore this specific error - it's a race condition in node-pty
    // that can occur when resize events arrive after the process exits
    return;
  }
  // Re-throw other errors to maintain default behavior
  throw error;
});

const configPath = path.join(__dirname, "..", "..", "config.json");
// Start reading config immediately, in parallel with Electron init
const configPromise = fs.readFile(configPath, "utf-8").then(JSON.parse);
let config: {
  sshHost: string;
  forwardPorts?: number[];
  reverseForwardPorts?: number[];
  // "builtin" (default): src/ssh.ts. "openssh": ssh.exe in ConPTY.
  sshClient?: "builtin" | "openssh";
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
  // Quick and dirty fix to avoid some node-pty error when closing the last window without exiting the shell
  setTimeout(() => {
    app.quit();
  }, 1000);
});

// A window's live connection to the server: ssh.exe in ConPTY, or a shell
// channel on the built-in client's shared connection (src/ssh.ts).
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

function startBuiltinSsh(cols: number, rows: number, events: TransportEvents): Transport {
  const ssh = getSharedSsh();
  let channel: ClientChannel | null = null;
  let closed = false;
  let ended = false;
  let paused = false;
  let size = { cols, rows };
  // Input that arrives before the shell is open (keys typed while
  // connecting, xterm.js answering the server) is sent once it is, as
  // ConPTY's input buffer did for ssh.exe.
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

function startOpenSsh(cols: number, rows: number, events: TransportEvents): Transport {
  // Lazy load node-pty only when it's used
  const pty: typeof import("node-pty") = require("node-pty");
  let exited = false;
  const proc = pty.spawn(sshExe, [
    '-o', 'ConnectTimeout=2',
    '-o', 'ServerAliveInterval=1',
    '-o', 'ServerAliveCountMax=2',
    '-o', 'TCPKeepAlive=no',
    '-o', 'LogLevel=ERROR',
    // OpenSSH 9.5+ holds keystrokes and sends them on a 20ms tick to hide
    // typing rhythm from network observers. That made every keypress echo
    // in 23-35ms instead of ~6ms on an idle session. IgnoreUnknown keeps
    // an older ssh.exe from rejecting the option.
    '-o', 'IgnoreUnknown=ObscureKeystrokeTiming',
    '-o', 'ObscureKeystrokeTiming=no',
    ...(config.forwardPorts ?? []).flatMap(port => ['-L', `${port}:127.0.0.1:${port}`]),
    ...(config.reverseForwardPorts ?? []).flatMap(port => ['-R', `${port}:127.0.0.1:${port}`]),
    config.sshHost
  ], {
    cols,
    rows,
    useConptyDll: true,
  });

  // node-pty writes input through a socket on the ConPTY input pipe and
  // never listens for its errors. Input written while ssh exits (a
  // keystroke, or xterm.js answering tmux's queries during a reconnect)
  // fails with EAGAIN, and with no listener that became an uncaught
  // exception, which crashes the app. Reproduced 6/6 by writing every 5ms
  // into a session that ends. The socket is unusable afterwards, so kill
  // the pty if it hasn't exited yet; onExit then reconnects as usual.
  const inSocket = (proc as unknown as { _agent?: { inSocket?: NodeJS.EventEmitter } })._agent?.inSocket;
  inSocket?.on("error", (error: NodeJS.ErrnoException) => {
    console.error(`pty input error (${error.code ?? error.message})`);
    if (!exited) {
      try {
        proc.kill();
      } catch {
        // already exited
      }
    }
  });

  try {
    proc.resize(cols, rows);
  } catch {
    // pty may have already exited
  }

  proc.onData(events.onData);
  proc.onExit(({ exitCode }) => {
    exited = true;
    events.onEnd(`ssh exited with code ${exitCode}`);
  });

  return {
    write: (data) => {
      if (!exited) proc.write(data);
    },
    resize: (newCols, newRows) => {
      if (exited) return;
      try {
        proc.resize(newCols, newRows);
      } catch {
        // pty may have already exited
      }
    },
    pause: () => proc.pause(),
    resume: () => proc.resume(),
    close: () => {
      if (!exited) proc.kill();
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
  // we stop reading the pty while too much is unparsed. Without this, a pane
  // spamming output in a top/bottom tmux split (tmux forwards every scrolled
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
    const start = config.sshClient === "openssh" ? startOpenSsh : startBuiltinSsh;
    const current: Transport = start(currentCols, currentRows, {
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

      if (config.sshClient !== "openssh") {
        return await getSharedSsh().uploadToTmp(safeFileName, buffer);
      }

      const baseTempDir = path.join(os.tmpdir(), "svanterm3000-uploads");
      await fs.mkdir(baseTempDir, { recursive: true });

      // Put the file in a unique folder so it keeps its original name
      const uniqueDir = await fs.mkdtemp(path.join(baseTempDir, "upload-"));
      const localFilePath = path.join(uniqueDir, safeFileName);
      await fs.writeFile(localFilePath, buffer);

      // scp -r copies the folder, creating /tmp/<unique>/<filename> on the remote
      const folderName = path.basename(uniqueDir);
      await execAsync(`"${scpExe}" -r "${uniqueDir}" ${config.sshHost}:/tmp/`);

      return `/tmp/${folderName}/${safeFileName}`;
    } catch (error) {
      console.error("Error uploading file:", error);
      throw error;
    }
  },
);
