// The built-in SSH client: one connection to the server, shared by every
// window, each window a shell channel on it. Compared with ssh.exe in ConPTY
// per window (packaged build, dev.svant.se):
// - tmux on screen ~425 ms after launch instead of ~650 ms. tmux's screen
//   arrives at ~300 ms, so the renderer is now what we wait for; ConPTY held
//   all output until xterm.js had loaded and answered its cursor query.
// - a new window's shell opens on the existing connection in ~15 ms, and a
//   shell that exits is restarted the same way (ssh.exe: ~200 ms to connect);
// - 3 processes per window instead of 5 (no ssh.exe, no OpenConsole.exe),
//   ~26 MB less working set; private memory is about the same;
// - bytes go to and from the server untouched. ConPTY passed paste input to
//   ssh.exe in 96-byte chunks, which could split the bracketed-paste end
//   marker (tmux's escape-time covered for it).
// Typing latency is unchanged: echo at the network layer is ~1 ms faster
// (4.7 vs 5.7 ms), but keypress-to-pixels measures ~11 ms with either.
// Output floods run at ~105 MB/s either way, above what xterm.js parses.
//
// It covers what this app used from OpenSSH: the user's private keys, host
// keys checked against known_hosts, keepalives, -L/-R port forwards, and
// (instead of scp.exe) uploads of pasted and dropped files.
// Passphrase-protected keys and ssh_config are not supported; set
// "sshClient": "openssh" in config.json to use ssh.exe instead.
import { createHmac, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import type { AuthMethod, Client, ClientChannel, ConnectConfig, SFTPWrapper } from "ssh2";

export type SshTarget = { username: string; host: string; port: number };

// "user@host", "host" or "user@host:port".
export function parseSshTarget(spec: string): SshTarget {
  const at = spec.lastIndexOf("@");
  const username = at >= 0 ? spec.slice(0, at) : os.userInfo().username;
  const hostPort = at >= 0 ? spec.slice(at + 1) : spec;
  const match = /^([^:]+):(\d+)$/.exec(hostPort);
  return match
    ? { username, host: match[1], port: Number(match[2]) }
    : { username, host: hostPort, port: 22 };
}

const sshDir = path.join(os.homedir(), ".ssh");

function readLines(file: string): string[] {
  try {
    return readFileSync(file, "utf8").split(/\r?\n/);
  } catch {
    return [];
  }
}

// One known_hosts host pattern: plain (with * and ? wildcards) or hashed
// ("|1|salt|hash", HMAC-SHA1 of the name keyed with the salt).
function patternMatches(pattern: string, name: string): boolean {
  if (pattern.startsWith("|1|")) {
    const [, , salt, hash] = pattern.split("|");
    if (!salt || !hash) return false;
    const digest = createHmac("sha1", Buffer.from(salt, "base64")).update(name).digest("base64");
    return digest === hash;
  }
  const regex = new RegExp(
    `^${pattern.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".")}$`,
    "i",
  );
  return regex.test(name);
}

function hostFieldMatches(field: string, name: string): boolean {
  let matched = false;
  for (const pattern of field.split(",")) {
    if (pattern.startsWith("!")) {
      if (patternMatches(pattern.slice(1), name)) return false;
    } else if (patternMatches(pattern, name)) {
      matched = true;
    }
  }
  return matched;
}

// The host's keys (base64 key blobs) from the user's and the system's
// known_hosts files, the same files Windows' OpenSSH reads.
export function knownHostKeys(target: SshTarget): HostKeys {
  const systemFile = path.join(process.env.ProgramData ?? "C:\\ProgramData", "ssh", "ssh_known_hosts");
  return knownHostKeysFrom([...readLines(path.join(sshDir, "known_hosts")), ...readLines(systemFile)], target);
}

type HostKeys = { trusted: Set<string>; revoked: Set<string> };

export function knownHostKeysFrom(lines: string[], target: SshTarget): HostKeys {
  const name = target.port === 22 ? target.host : `[${target.host}]:${target.port}`;
  const trusted = new Set<string>();
  const revoked = new Set<string>();
  for (const line of lines) {
    const fields = line.trim().split(/\s+/);
    if (fields[0] === "" || fields[0].startsWith("#")) continue;
    const marker = fields[0].startsWith("@") ? fields.shift() : undefined;
    if (marker === "@cert-authority" || fields.length < 3) continue;
    if (!hostFieldMatches(fields[0], name)) continue;
    (marker === "@revoked" ? revoked : trusted).add(fields[2]);
  }
  return { trusted, revoked };
}

// The user's default keys, in OpenSSH's order. Keys that need a passphrase
// (or that ssh2 can't parse) are skipped.
function keyAuthMethods(username: string): AuthMethod[] {
  const { utils } = require("ssh2") as typeof import("ssh2");
  const methods: AuthMethod[] = [];
  for (const file of ["id_rsa", "id_ecdsa", "id_ed25519"]) {
    let data: Buffer;
    try {
      data = readFileSync(path.join(sshDir, file));
    } catch {
      continue;
    }
    const key = utils.parseKey(data);
    if (key instanceof Error) {
      console.error(`ssh: skipping ~/.ssh/${file}: ${key.message}`);
      continue;
    }
    methods.push({ type: "publickey", username, key } as AuthMethod);
  }
  return methods;
}

export type ForwardOptions = { forwardPorts: number[]; reverseForwardPorts: number[] };

export class SshConnection {
  private client: Client | null = null;
  private ready: Promise<Client> | null = null;
  private lastError: Error | null = null;
  private forwardServers: net.Server[] = [];
  private sftp: { client: Client; session: Promise<SFTPWrapper> } | null = null;
  private readonly target: SshTarget;
  private readonly forwards: ForwardOptions;

  constructor(target: SshTarget, forwards: ForwardOptions) {
    this.target = target;
    this.forwards = forwards;
    this.listenLocalForwards();
  }

  // Why the connection last failed or dropped, for the terminal message.
  get failure(): string {
    return this.lastError?.message ?? "connection closed";
  }

  isCurrent(client: Client): boolean {
    return this.client === client;
  }

  // The connected client, connecting first if needed. Concurrent callers
  // share one attempt; after a failure the next call tries again.
  connect(): Promise<Client> {
    if (this.ready) return this.ready;
    const { Client } = require("ssh2") as typeof import("ssh2");
    const client = new Client();
    this.client = client;
    this.lastError = null;
    let hostKeyProblem: string | null = null;

    const done = (): void => {
      if (this.client === client) {
        this.client = null;
        this.ready = null;
      }
    };

    const ready = new Promise<Client>((resolve, reject) => {
      // Nagle would hold a keystroke while the previous one is unacked.
      client.on("connect", () => client.setNoDelay(true));
      client.on("ready", () => {
        this.requestReverseForwards(client);
        resolve(client);
      });
      client.on("error", (error) => {
        // ssh2 only says "verification failed"; say why.
        this.lastError = hostKeyProblem ? new Error(hostKeyProblem) : error;
        done();
        reject(this.lastError);
      });
      client.on("close", () => {
        done();
        reject(this.lastError ?? new Error("connection closed"));
      });
      client.on("tcp connection", (info, accept, rejectForward) => {
        if (!this.forwards.reverseForwardPorts.includes(info.destPort)) {
          rejectForward();
          return;
        }
        // Like OpenSSH: accept, then connect locally; if that fails the
        // channel just closes.
        pipeBoth(net.connect(info.destPort, "127.0.0.1"), accept());
      });

      const { trusted, revoked } = knownHostKeys(this.target);
      const config: ConnectConfig = {
        host: this.target.host,
        port: this.target.port,
        username: this.target.username,
        authHandler: keyAuthMethods(this.target.username),
        // The same fast failure detection the app gave ssh.exe
        // (ConnectTimeout=2, ServerAliveInterval=1, ServerAliveCountMax=2):
        // a dead connection is noticed within ~3s and reconnected.
        readyTimeout: 4000,
        keepaliveInterval: 1000,
        keepaliveCountMax: 2,
        algorithms: {
          // Electron's BoringSSL has no chacha20, and ssh2 rejects the whole
          // list if any entry is unsupported. AES runs natively there.
          cipher: ["aes128-gcm@openssh.com", "aes256-gcm@openssh.com", "aes128-ctr", "aes256-ctr"],
        },
        hostVerifier: (key: Buffer): boolean => {
          const blob = key.toString("base64");
          if (revoked.has(blob)) {
            hostKeyProblem = `the host key of ${this.target.host} is marked @revoked in known_hosts`;
          } else if (trusted.size === 0) {
            hostKeyProblem = `${this.target.host} is not in ~/.ssh/known_hosts; connect once with ssh.exe to add it`;
          } else if (!trusted.has(blob)) {
            hostKeyProblem = `HOST KEY MISMATCH for ${this.target.host}: it doesn't match ~/.ssh/known_hosts. Refusing to connect`;
          }
          return hostKeyProblem === null;
        },
      };
      try {
        client.connect(config);
      } catch (error) {
        // e.g. an algorithm this Electron's crypto lacks. Don't keep the
        // failed attempt: the next connect() should try again.
        this.lastError = error as Error;
        done();
        reject(this.lastError);
      }
    });
    // Callers that don't await this (port forwards) must not leave an
    // unhandled rejection behind.
    ready.catch(() => {});
    // Unless it already failed (synchronously, above), share this attempt.
    if (this.client === client) this.ready = ready;
    return ready;
  }

  end(): void {
    for (const server of this.forwardServers) server.close();
    this.client?.end();
  }

  // Upload a pasted or dropped file to /tmp/upload-XXXXXX/<fileName> over
  // SFTP on this connection and return its path. scp.exe connected and
  // authenticated anew for every upload: a 300 KB screenshot took ~300-480
  // ms that way, and takes ~30 ms here (~80 ms for the first upload on a
  // connection, which opens the SFTP session). The folder keeps the file's
  // own name unique; it's private to the user (0700, file 0600).
  async uploadToTmp(fileName: string, data: Buffer): Promise<string> {
    const client = await this.connect();
    const sftp = await this.sftpFor(client);
    const call = <T = void>(fn: (cb: (error: Error | null | undefined, value?: T) => void) => void): Promise<T> =>
      new Promise((resolve, reject) => fn((error, value) => (error ? reject(error) : resolve(value as T))));

    let dir = "";
    for (let attempt = 0; ; attempt++) {
      dir = `/tmp/upload-${randomBytes(4).toString("hex")}`;
      try {
        await call((cb) => sftp.mkdir(dir, { mode: 0o700 }, cb));
        break;
      } catch (error) {
        // A taken name is the likely failure; anything else repeats.
        if (attempt >= 4) throw error;
      }
    }
    const remotePath = `${dir}/${fileName}`;
    const handle = await call<Buffer>((cb) => sftp.open(remotePath, "wx", { mode: 0o600 }, cb));
    try {
      // Many writes in flight, like OpenSSH's sftp: one 32 KB write per
      // round trip made a 50 MB file take 1.2 s instead of 0.7 s.
      const CHUNK = 32 * 1024;
      let next = 0;
      const writer = async (): Promise<void> => {
        while (next < data.length) {
          const offset = next;
          next += CHUNK;
          const length = Math.min(CHUNK, data.length - offset);
          await call((cb) => sftp.write(handle, data, offset, length, offset, cb));
        }
      };
      await Promise.all(Array.from({ length: 64 }, writer));
    } finally {
      await call((cb) => sftp.close(handle, cb)).catch(() => {});
    }
    return remotePath;
  }

  // One SFTP session per connection, opened on first use.
  private sftpFor(client: Client): Promise<SFTPWrapper> {
    if (this.sftp?.client !== client) {
      const session = new Promise<SFTPWrapper>((resolve, reject) => {
        client.sftp((error, sftp) => {
          if (error) {
            reject(error);
            return;
          }
          sftp.on("close", () => {
            if (this.sftp?.session === session) this.sftp = null;
          });
          resolve(sftp);
        });
      });
      session.catch(() => {
        if (this.sftp?.session === session) this.sftp = null;
      });
      this.sftp = { client, session };
    }
    return this.sftp.session;
  }

  // -L port:127.0.0.1:port, bound to localhost like OpenSSH does (both IPv4
  // and IPv6). A port another program (or another svanterm) already holds is
  // skipped, as ssh.exe did.
  private listenLocalForwards(): void {
    for (const port of this.forwards.forwardPorts) {
      for (const address of ["127.0.0.1", "::1"]) {
        const server = net.createServer((socket) => this.forwardOut(socket, port));
        server.on("error", (error: NodeJS.ErrnoException) => {
          if (error.code !== "EADDRNOTAVAIL") {
            console.error(`ssh: can't forward ${address} port ${port} (${error.code ?? error.message})`);
          }
        });
        server.listen(port, address);
        this.forwardServers.push(server);
      }
    }
  }

  private forwardOut(socket: net.Socket, port: number): void {
    socket.on("error", () => socket.destroy());
    // Until the channel opens, the socket isn't read, so nothing is lost.
    this.connect().then(
      (client) => {
        client.forwardOut(socket.remoteAddress ?? "127.0.0.1", socket.remotePort ?? 0, "127.0.0.1", port, (error, channel) => {
          if (error) {
            socket.destroy();
            return;
          }
          pipeBoth(socket, channel);
        });
      },
      () => socket.destroy(),
    );
  }

  // -R port:127.0.0.1:port. OpenSSH asks the server to listen on "localhost"
  // when no bind address is given.
  private requestReverseForwards(client: Client): void {
    for (const port of this.forwards.reverseForwardPorts) {
      client.forwardIn("localhost", port, (error) => {
        if (error) console.error(`ssh: remote port forwarding failed for port ${port}: ${error.message}`);
      });
    }
  }
}

function pipeBoth(socket: net.Socket, channel: ClientChannel): void {
  socket.on("error", () => socket.destroy());
  channel.on("error", () => socket.destroy());
  channel.on("close", () => socket.destroy());
  socket.on("close", () => channel.close());
  socket.pipe(channel).pipe(socket);
}
