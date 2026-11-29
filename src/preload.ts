import type { IpcRenderer, IpcRendererEvent } from "electron";

const { contextBridge, ipcRenderer } = require("electron") as typeof import("electron");

const api = {
  startTerminal: (): void => ipcRenderer.send("start-terminal"),
  newTerminal: (): void => ipcRenderer.send("new-terminal"),
  onTerminalOutput: (callback: (data: string) => void): IpcRenderer =>
    ipcRenderer.on("terminal-output", (_: IpcRendererEvent, data: string): void => callback(data)),
  sendInput: (input: string): void => ipcRenderer.send("terminal-input", input),
  ackOutput: (processed: number): void =>
    ipcRenderer.send("terminal-output-ack", processed),
  resizeTerminal: (cols: number, rows: number): void =>
    ipcRenderer.send("resize-terminal", cols, rows),
  clipboardWrite: (text: string): void => ipcRenderer.send("clipboard-write", text),
  openLink: (uri: string): void => ipcRenderer.send("open-link", uri),
  uploadFile: (fileName: string, fileData: ArrayBuffer): Promise<string> =>
    ipcRenderer.invoke("upload-file", fileName, fileData),
};

contextBridge.exposeInMainWorld("api", api);

// The renderer's `window.api` is typed from this (see src/globals.d.ts).
export type Api = typeof api;
